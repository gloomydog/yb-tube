//! yb-tube — 軽量 YouTube / bilibili TUI (curl で検索 / chafa でサムネ / mpv で再生)

mod bili;
mod download;
mod fetch;
mod kitty;
mod lang;
mod sandbox;
mod textfield;

use std::{
    collections::{HashMap, HashSet},
    env,
    io::{self, BufRead, BufReader, Write},
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::mpsc::{self, Receiver, Sender},
    thread,
    time::{Duration, Instant},
};

use anyhow::Result;
use crossterm::{
    event::{self, Event, KeyCode, KeyEventKind, KeyModifiers},
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use ratatui::{
    prelude::*,
    widgets::{Block, Borders, Gauge, List, ListItem, ListState, Paragraph},
    DefaultTerminal,
};
use serde_json::{json, Value};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use lang::t;
use textfield::TextField;
use fetch::{Art, ArtItem, ArtReq, Gfx, SIXEL_UNIT};

// ---------------------------------------------------------------- data

#[derive(Clone, Debug)]
struct Video {
    id: String,
    title: String,
    channel: String,
    duration: Option<f64>,
    views: Option<u64>,
    live: bool,
    /// サムネの元 URL (YouTube は ID から作れるので None)
    thumb: Option<String>,
}

#[derive(Clone, Copy, PartialEq)]
enum Site {
    YouTube,
    Bilibili,
}

impl Site {
    fn name(self) -> &'static str {
        match self {
            Site::YouTube => "YouTube",
            Site::Bilibili => "bilibili",
        }
    }
}

/// yt-dlp を通さず mpv に直接渡す URL
struct Stream {
    video: String,
    audio: Option<String>,
}

impl Video {
    fn url(&self) -> String {
        if self.id.starts_with("http") {
            self.id.clone()
        } else if self.is_bili() {
            format!("https://www.bilibili.com/video/{}", self.id)
        } else {
            format!("https://www.youtube.com/watch?v={}", self.id)
        }
    }

    fn is_bili(&self) -> bool {
        bili::is_bvid(&self.id)
    }

    /// サムネの URL。`hq` は画像表示用の 1280x720、そうでなければ 320x180
    fn thumb_url(&self, hq: bool) -> Option<String> {
        if let Some(t) = &self.thumb {
            let size = if hq { "1280w_720h" } else { "320w_180h" };
            return Some(format!("{t}@{size}_1c.jpg"));
        }
        let file = if hq { "hq720" } else { "mqdefault" };
        fetch::is_video_id(&self.id)
            .then(|| format!("https://i.ytimg.com/vi/{}/{file}.jpg", self.id))
    }

    fn from_json(v: &Value) -> Option<Self> {
        let s = |k: &str| v.get(k).and_then(|x| x.as_str()).map(str::to_string);
        // どちらのサイトの ID でもなければ URL をそのまま ID にする
        let id = s("id")
            .filter(|id| fetch::is_video_id(id) || bili::is_bvid(id))
            .or_else(|| s("webpage_url"))
            .or_else(|| s("url"))
            .or_else(|| s("id"))?;
        Some(Video {
            title: s("title").unwrap_or_else(|| id.clone()),
            channel: s("channel").or_else(|| s("uploader")).unwrap_or_default(),
            duration: v.get("duration").and_then(|x| x.as_f64()),
            views: v.get("view_count").and_then(|x| x.as_u64()),
            live: matches!(s("live_status").as_deref(), Some("is_live")),
            thumb: None,
            id,
        })
    }
}

/// 裏のスレッドから UI への通知
enum Msg {
    Results { gen: u64, res: Result<Vec<Video>, String> },
    More { gen: u64, videos: Vec<Video> },
    Thumb(String),
    /// bilibili の再生 URL。None なら取得失敗
    Stream { gen: u64, video: Video, mode: PlayMode, stream: Option<Stream> },
    Art { id: String, size: (u16, u16), art: Art },
    Download { id: u64, event: download::Event },
}

#[derive(Clone, Copy, PartialEq)]
enum PlayMode {
    Window,
    Audio,
}

#[derive(Clone, Copy, PartialEq)]
enum Input {
    Normal,
    Search,
    /// ダウンロードの形式を選んでいるところ
    Download,
    /// ダウンロード先のフォルダを入力しているところ
    DownloadDir,
    /// 保存するファイルの名前を入力しているところ
    DownloadName,
}

const QUALITIES: [u32; 4] = [360, 480, 720, 1080];
/// 高速設定は時々 403 になるので、この回数まで試してから標準設定に落とす
const FAST_TRIES: u32 = 2;
/// メモリに持つ描画済みサムネの上限
const ART_CACHE: usize = 32;
/// 画像は1枚数百KB〜1MBほどあるので少なめ
const SIXEL_CACHE: usize = 8;

struct Player {
    child: Child,
    video: Video,
    mode: PlayMode,
    /// 何回目の起動か (0 始まり)
    attempt: u32,
    since: Instant,
    /// 実際に再生が始まったか
    started: bool,
    sock: PathBuf,
    pos: f64,
    dur: f64,
    paused: bool,
    last_poll: Instant,
}

struct Download {
    id: u64,
    child: Child,
    title: String,
    /// 保存先のファイル (同じファイルへの二重ダウンロードを防ぐ)
    target: PathBuf,
    kind: download::Kind,
    pct: f64,
    path: Option<String>,
    err: Option<String>,
}

struct App {
    site: Site,
    input: Input,
    query: TextField,
    videos: Vec<Video>,
    list: ListState,
    status: String,
    searching: bool,
    /// 検索の世代。古い検索の結果が後から届いても無視する
    gen: u64,
    tx: Sender<Msg>,
    rx: Receiver<Msg>,
    has_chafa: bool,
    preview: bool,
    thumb_dir: PathBuf,
    /// ダウンロード済みサムネの動画ID
    thumbs: HashSet<String>,
    art: HashMap<String, Art>,
    /// 本物の画像を出す方法 (端末が対応していなければ None)
    gfx: Option<Gfx>,
    /// kitty 画像として端末に送り済みのもの: 動画ID → 画像の番号
    kitty_ids: HashMap<String, u8>,
    kitty_next: u8,
    /// 端末に送った kitty 画像を消す必要がある
    kitty_purge: bool,
    /// 画像を使うときの1セルのピクセル数。None なら文字で描く
    cell: Option<(u16, u16)>,
    /// sixel 画像を置く場所 (プレビューが無ければ None)
    img_area: Option<Rect>,
    /// 今画面に出ている sixel 画像
    shown: Option<(String, Rect)>,
    art_size: (u16, u16),
    art_tx: Sender<ArtReq>,
    art_req: Option<ArtReq>,
    /// 高速な再生設定を使うか
    fast: bool,
    /// 高速設定では駄目で標準設定なら再生できた、が続いた回数 (2回で高速設定を切る)
    fast_misses: u32,
    player: Option<Player>,
    /// 再生要求の世代。URL 取得中に別の操作をしたら結果を捨てる
    play_gen: u64,
    quality: usize,
    results: usize,
    downloads: Vec<Download>,
    dl_seq: u64,
    /// 保存先フォルダの入力欄
    dir_input: TextField,
    /// ファイル名の入力欄と、選んだ形式
    name_input: TextField,
    name_kind: download::Kind,
    /// 同じ名前のファイルがあると伝えた (もう一度 Enter で上書き)
    overwrite_armed: bool,
    /// 保存先を入力する前の状態 (形式選びから来たらそこへ戻る)
    dir_from: Input,
    /// ダウンロード中に q を1回押した (もう1回で中止して終了)
    quit_armed: bool,
    quit: bool,
}

// ---------------------------------------------------------------- helpers

fn fmt_time(secs: f64) -> String {
    let s = secs.max(0.0) as u64;
    let (h, m, s) = (s / 3600, (s % 3600) / 60, s % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

fn fmt_views(n: u64) -> String {
    if lang::english() {
        return match n {
            0..=999 => n.to_string(),
            1_000..=999_999 => format!("{:.1}K", n as f64 / 1e3),
            1_000_000..=999_999_999 => format!("{:.1}M", n as f64 / 1e6),
            _ => format!("{:.1}B", n as f64 / 1e9),
        };
    }
    match n {
        0..=9_999 => format!("{n}回"),
        10_000..=99_999_999 => format!("{:.1}万回", n as f64 / 1e4),
        _ => format!("{:.1}億回", n as f64 / 1e8),
    }
}

fn count_text(n: usize) -> String {
    format!("{n}{}", t(" 件", if n == 1 { " result" } else { " results" }))
}

/// 表示幅で切り詰め / パディング (全角対応)
fn fit(s: &str, width: usize) -> String {
    let mut out = String::new();
    let mut w = 0;
    for c in s.chars() {
        let cw = c.width().unwrap_or(0);
        if w + cw > width.saturating_sub(1) && s.width() > width {
            out.push('…');
            w += 1;
            break;
        }
        out.push(c);
        w += cw;
    }
    out.extend(std::iter::repeat(' ').take(width.saturating_sub(w)));
    out
}

fn sock_path() -> PathBuf {
    // このソケットに書ける人は mpv を自由に操作できるので、本人専用のフォルダに置く
    let dir = fetch::runtime_dir();
    let _ = fetch::make_private_dir(&dir);
    dir.join(format!("mpv-{}.sock", std::process::id()))
}

/// mpv の JSON IPC に1接続でまとめてコマンドを投げ、それぞれの data を返す
fn ipc(sock: &Path, cmds: &[Value]) -> Option<Vec<Option<Value>>> {
    let mut s = UnixStream::connect(sock).ok()?;
    s.set_read_timeout(Some(Duration::from_millis(150))).ok()?;
    let req: String = cmds
        .iter()
        .enumerate()
        .map(|(i, c)| format!("{}\n", json!({ "command": c, "request_id": i + 1 })))
        .collect();
    s.write_all(req.as_bytes()).ok()?;
    let mut r = BufReader::new(s);
    let mut out = vec![None; cmds.len()];
    let mut left = cmds.len();
    let mut line = String::new();
    while left > 0 {
        line.clear();
        if r.read_line(&mut line).ok()? == 0 {
            return None;
        }
        let Ok(v) = serde_json::from_str::<Value>(&line) else { continue };
        let Some(id) = v.get("request_id").and_then(Value::as_u64) else { continue };
        if let Some(slot) = (id as usize).checked_sub(1).and_then(|i| out.get_mut(i)) {
            *slot = v.get("data").cloned();
            left -= 1;
        }
    }
    Some(out)
}

fn mpv_common(v: &Video, quality: u32, audio: bool, fast: bool) -> Vec<String> {
    let fmt = if audio {
        "bestaudio/best".to_string()
    } else {
        format!("bestvideo[height<=?{quality}]+bestaudio/best[height<=?{quality}]/best")
    };
    let mut args = vec![
        format!("--ytdl-format={fmt}"),
        // mpv が URL を直接開こうとする無駄な1往復を省く
        "--script-opts-append=ytdl_hook-try_ytdl_first=yes".into(),
        // メモリ節約: デマルチプレクサのキャッシュを小さめに
        "--demuxer-max-bytes=50MiB".into(),
        "--demuxer-max-back-bytes=10MiB".into(),
        "--hwdec=auto-safe".into(),
    ];
    if fast {
        // 既定のクライアント構成は JS チャレンジを解くので開始まで約20秒かかる。
        // visionos だけなら不要で、同じ画質のまま半分以下になる。
        // 通常の動画は HLS の一覧取得も省く (ライブは HLS が必要)
        let skip = if v.duration.is_some() && !v.live { ";skip=hls" } else { "" };
        args.push(format!(
            "--ytdl-raw-options-append=extractor-args=youtube:player_client=visionos{skip}"
        ));
    }
    args
}

/// 取得済みの URL を yt-dlp なしで開く引数
fn stream_args(s: &Stream, audio_only: bool) -> Vec<String> {
    let mut args = vec![
        "--ytdl=no".into(),
        format!("--user-agent={}", bili::UA),
        format!("--referrer={}", bili::REFERER),
    ];
    match &s.audio {
        Some(a) if audio_only => args.push(a.clone()),
        Some(a) => args.extend([format!("--audio-file={a}"), s.video.clone()]),
        None => args.push(s.video.clone()),
    }
    args
}

// ---------------------------------------------------------------- app

impl App {
    fn new() -> Self {
        let (tx, rx) = mpsc::channel();
        let (art_tx, art_rx) = mpsc::channel();
        fetch::set_private(env::var("YBTUBE_PRIVATE").is_ok_and(|v| !v.is_empty() && v != "0"));
        let has_chafa = fetch::has_bin("chafa");
        let thumb_dir = fetch::thumb_dir();
        // 以前の版が広い権限で作ったフォルダを直し、残していた bilibili の訪問者 ID を消す
        if let Some(cache) = thumb_dir.parent().filter(|d| d.is_dir()) {
            let _ = fetch::make_private_dir(cache);
            let _ = std::fs::remove_file(cache.join("buvid3"));
        }
        if has_chafa {
            fetch::prune_thumbs(thumb_dir.clone());
            fetch::art_worker(art_rx, tx.clone());
        }
        App {
            site: if env::var("YBTUBE_SITE").is_ok_and(|s| s.eq_ignore_ascii_case("bilibili")) {
                Site::Bilibili
            } else {
                Site::YouTube
            },
            input: Input::Search,
            query: TextField::default(),
            videos: vec![],
            list: ListState::default(),
            status: t("検索ワードかURLを入力して Enter", "Type a search or URL, then press Enter").into(),
            searching: false,
            gen: 0,
            tx,
            rx,
            has_chafa,
            preview: true,
            thumb_dir,
            thumbs: HashSet::new(),
            art: HashMap::new(),
            gfx: None,
            kitty_ids: HashMap::new(),
            kitty_next: 1,
            kitty_purge: false,
            cell: None,
            img_area: None,
            shown: None,
            art_size: (0, 0),
            art_tx,
            art_req: None,
            fast: true,
            fast_misses: 0,
            player: None,
            play_gen: 0,
            quality: env::var("YBTUBE_QUALITY")
                .ok()
                .and_then(|q| q.parse::<u32>().ok())
                .and_then(|q| QUALITIES.iter().position(|&x| x == q))
                .unwrap_or(2),
            results: env::var("YBTUBE_RESULTS")
                .ok()
                .and_then(|n| n.parse().ok())
                .unwrap_or(30),
            downloads: vec![],
            dl_seq: 0,
            dir_input: TextField::default(),
            name_input: TextField::default(),
            name_kind: download::Kind::Mp3,
            overwrite_armed: false,
            dir_from: Input::Normal,
            quit_armed: false,
            quit: false,
        }
    }

    fn selected(&self) -> Option<&Video> {
        self.list.selected().and_then(|i| self.videos.get(i))
    }

    fn start_search(&mut self) {
        let q = self.query.as_str().trim().to_string();
        if q.is_empty() {
            return;
        }
        self.gen += 1;
        self.searching = true;
        self.status = format!("{}: {q}", t("検索中", "Searching"));
        fetch::search(self.site, q, self.results, self.gen, self.tx.clone());
    }

    fn toggle_private(&mut self) {
        let on = !fetch::private_mode();
        fetch::set_private(on);
        self.thumb_dir = fetch::thumb_dir();
        self.art_req = None;
        if on {
            self.status = t(
                "プライベートモード: オン (ここからはディスクに残しません)",
                "Private mode: on (nothing is kept on disk from here)",
            )
            .into();
            return;
        }
        // 見ていた一覧を残すと、次に表示したときサムネが普通に保存されてしまうので、まとめて消す
        self.gen += 1; // 検索中の結果も捨てる
        self.searching = false;
        self.query.clear();
        self.videos.clear();
        self.list = ListState::default();
        self.thumbs.clear();
        self.reset_art(self.art_size);
        let _ = std::fs::remove_dir_all(fetch::private_dir());
        self.status = t(
            "プライベートモード: オフ (検索結果とサムネを消しました)",
            "Private mode: off (results and thumbnails cleared)",
        )
        .into();
    }

    fn fetch_thumbs(&mut self, videos: &[Video]) {
        if self.cell.is_some() {
            // 画像表示は高解像度版しか使わないので、見る分だけワーカーが取得する
            let ids = videos.iter().filter(|v| v.thumb_url(true).is_some()).map(|v| v.id.clone());
            self.thumbs.extend(ids);
        } else if self.has_chafa {
            fetch::fetch_thumbs(self.thumb_dir.clone(), videos, self.tx.clone());
        }
    }

    /// 選択中、次、前の動画
    fn nearby(&self) -> Vec<&Video> {
        let Some(i) = self.list.selected() else { return vec![] };
        [Some(i), i.checked_add(1), i.checked_sub(1)]
            .into_iter()
            .flatten()
            .filter_map(|i| self.videos.get(i))
            .collect()
    }

    /// 端末の画像対応とセルの大きさを調べ直す (起動時とサイズ変更時)
    fn detect_graphics(&mut self) {
        self.gfx = if self.has_chafa { fetch::graphics() } else { None };
        self.cell = self
            .gfx
            .and_then(|_| crossterm::terminal::window_size().ok())
            .filter(|w| w.columns > 0 && w.rows > 0)
            .map(|w| (w.width / w.columns, w.height / w.rows))
            .filter(|c| c.0 > 0 && c.1 > 0);
        self.reset_art((0, 0));
    }

    fn reset_art(&mut self, size: (u16, u16)) {
        self.art_size = size;
        self.art.clear();
        self.art_req = None;
        if !self.kitty_ids.is_empty() {
            self.kitty_ids.clear();
            self.kitty_purge = true;
        }
    }

    /// kitty 画像を端末に送る / 消すエスケープ列を書く
    fn kitty_write(&self, seq: &str) -> Result<()> {
        let mut out = io::stdout().lock();
        out.write_all(seq.as_bytes())?;
        out.flush()?;
        Ok(())
    }

    /// 選択中の kitty 画像をまだ送っていなければ送る。送ったら true
    fn kitty_send(&mut self) -> Result<bool> {
        let Some(Gfx::Kitty { tmux }) = self.gfx else { return Ok(false) };
        if std::mem::take(&mut self.kitty_purge) {
            self.kitty_write(&kitty::delete_all(tmux))?;
        }
        let (Some(id), Some(area)) = (self.selected().map(|v| v.id.clone()), self.img_area) else {
            return Ok(false);
        };
        if self.kitty_ids.contains_key(&id) {
            return Ok(false);
        }
        let Some(Art::Kitty(Some(img))) = self.art.get(&id) else { return Ok(false) };
        // 番号は 1〜255 を使い回す (同じ番号で送り直すと端末側で置き換わる)
        let n = self.kitty_next;
        self.kitty_next = n.checked_add(1).unwrap_or(1);
        self.kitty_ids.retain(|_, v| *v != n);
        let (cols, rows) = (area.width.min(kitty::MAX_CELLS), area.height.min(kitty::MAX_CELLS));
        let seq = kitty::transmit(img, n, cols, rows, tmux);
        self.kitty_write(&seq)?;
        drop(seq);
        fetch::release_memory();
        self.kitty_ids.insert(id, n);
        Ok(true)
    }

    /// 選択中と前後のサムネのうち、未描画のものを chafa に頼む
    fn request_art(&mut self) {
        if !self.has_chafa || self.art_size.0 == 0 || self.art_size.1 == 0 {
            return;
        }
        let items: Vec<ArtItem> = self
            .nearby()
            .into_iter()
            .filter(|v| self.thumbs.contains(&v.id) && !self.art.contains_key(&v.id))
            .filter_map(|v| {
                let (url, hq_url) = (v.thumb_url(false)?, v.thumb_url(true)?);
                Some(ArtItem { id: v.id.clone(), url, hq_url })
            })
            .collect();
        if items.is_empty() {
            return;
        }
        let gfx = self.cell.and(self.gfx);
        let req = Some(ArtReq { items, dir: self.thumb_dir.clone(), size: self.art_size, gfx });
        if req != self.art_req {
            self.art_req = req.clone();
            let _ = self.art_tx.send(req.unwrap());
        }
    }

    fn stop(&mut self) {
        self.play_gen += 1;
        if let Some(mut p) = self.player.take() {
            let _ = ipc(&p.sock, &[json!(["quit"])]);
            // 終わり次第すぐ進む (最大50ms)
            for _ in 0..10 {
                if !matches!(p.child.try_wait(), Ok(None)) {
                    break;
                }
                thread::sleep(Duration::from_millis(5));
            }
            let _ = p.child.kill();
            let _ = p.child.wait();
            let _ = std::fs::remove_file(&p.sock);
        }
    }

    fn play(&mut self, mode: PlayMode) {
        let Some(v) = self.selected().cloned() else { return };
        self.stop();
        if v.is_bili() {
            self.status = format!("{}: {}", t("読み込み中", "Loading"), v.title);
            let (gen, quality, tx) = (self.play_gen, QUALITIES[self.quality], self.tx.clone());
            thread::spawn(move || {
                let stream = bili::stream(&v.id, quality);
                let _ = tx.send(Msg::Stream { gen, video: v, mode, stream });
            });
        } else {
            self.spawn_mpv(v, mode, 0, None);
        }
    }

    fn spawn_mpv(&mut self, v: Video, mode: PlayMode, attempt: u32, stream: Option<Stream>) {
        let sock = sock_path();
        let fast = self.fast && attempt < FAST_TRIES && !v.is_bili();
        let audio = mode == PlayMode::Audio;
        let mut args = mpv_common(&v, QUALITIES[self.quality], audio, fast);
        args.push(format!("--input-ipc-server={}", sock.display()));
        match mode {
            PlayMode::Audio => args.push("--no-video".into()),
            PlayMode::Window => {
                args.push("--force-window=immediate".into());
                // $> 以降は、題名に ${...} があっても mpv が展開しない
                args.push(format!("--title=yb-tube: $>{}", v.title));
            }
        }
        match &stream {
            Some(s) => args.extend(stream_args(s, audio)),
            None => args.push(v.url()),
        }
        match Command::new("mpv")
            .args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(child) => {
                self.status = format!(
                    "{}: {}",
                    if mode == PlayMode::Audio {
                        t("♪ 音声 再生", "♪ Playing audio")
                    } else {
                        t("▶ 動画 再生", "▶ Playing video")
                    },
                    v.title
                );
                self.player = Some(Player {
                    child,
                    mode,
                    attempt,
                    since: Instant::now(),
                    started: false,
                    sock,
                    pos: 0.0,
                    dur: v.duration.unwrap_or(0.0),
                    video: v,
                    paused: false,
                    last_poll: Instant::now(),
                });
            }
            Err(e) => self.status = format!("{}: {e}", t("mpv 起動失敗", "Failed to start mpv")),
        }
    }

    /// TUI を一時停止してターミナル内で動画再生 (終了で戻る)
    fn play_in_terminal(&mut self, term: &mut DefaultTerminal) -> Result<()> {
        let Some(v) = self.selected().cloned() else { return Ok(()) };
        self.stop();
        let vo = env::var("YBTUBE_TERM_VO").unwrap_or_else(|_| "tct".into());
        disable_raw_mode()?;
        execute!(io::stdout(), LeaveAlternateScreen, crossterm::cursor::Show)?;
        println!(
            "{}: {} {}",
            t("読み込み中", "Loading"),
            v.title,
            t("(Ctrl-C で中止)", "(Ctrl-C to cancel)")
        );
        let quality = QUALITIES[self.quality].min(480);
        let bili = v.is_bili();
        let mut stream = if bili { bili::stream(&v.id, quality) } else { None };
        let direct = if bili { stream.is_some() } else { self.fast };
        let mut attempt = if direct { 0 } else { FAST_TRIES };
        let r = loop {
            let mut args = mpv_common(&v, quality, false, !bili && attempt < FAST_TRIES);
            args.push(format!("--vo={vo}"));
            args.push("--really-quiet".into());
            match stream.take() {
                Some(s) => args.extend(stream_args(&s, false)),
                None => args.push(v.url()),
            }
            let r = Command::new("mpv").args(&args).status();
            // 終了コード 2 = 再生できなかった
            if attempt >= FAST_TRIES || !matches!(&r, Ok(s) if s.code() == Some(2)) {
                break r;
            }
            attempt = if bili { FAST_TRIES } else { attempt + 1 };
        };
        enable_raw_mode()?;
        execute!(io::stdout(), EnterAlternateScreen)?;
        term.clear()?;
        self.shown = None;
        self.status = match r {
            Ok(s) if s.code() == Some(2) => format!("{}: {}", t("再生失敗", "Playback failed"), v.title),
            Ok(_) => format!("{}: {}", t("終了", "Finished"), v.title),
            Err(e) => format!("{}: {e}", t("mpv 起動失敗", "Failed to start mpv")),
        };
        Ok(())
    }

    /// 形式選びに入る
    fn ask_download(&mut self) {
        let Some(v) = self.selected() else { return };
        if v.live {
            self.status = t("ライブ配信はダウンロードできません", "Live streams can't be downloaded").into();
            return;
        }
        if !fetch::has_bin("ffmpeg") {
            self.status = t(
                "ダウンロードには ffmpeg が必要です: sudo pacman -S ffmpeg",
                "Downloading needs ffmpeg: sudo pacman -S ffmpeg",
            )
            .into();
            return;
        }
        self.input = Input::Download;
        self.status = format!(
            "{}  m: mp3 ({})  v: mp4 ({}, {}p)  o: {} {}  Esc: {}",
            t("ダウンロード形式:", "Download as:"),
            t("音声", "audio"),
            t("動画", "video"),
            QUALITIES[self.quality],
            t("保存先", "folder"),
            download::display(&download::dir()),
            t("やめる", "cancel"),
        );
    }

    /// 保存先の入力に入る (今の保存先を入れておく)
    fn edit_download_dir(&mut self) {
        self.dir_from = if self.input == Input::Download { Input::Download } else { Input::Normal };
        self.input = Input::DownloadDir;
        self.dir_input.set(download::display(&download::dir()));
        self.status = t(
            "保存先フォルダを入力して Enter (空にすると既定に戻します)",
            "Type the download folder, then Enter (leave it empty for the default)",
        )
        .into();
    }

    /// 入力中のフォルダ名を Tab で補完する (候補が複数なら共通部分まで)
    fn complete_dir(&mut self) {
        let input = self.dir_input.as_str();
        let (parent, prefix) = match input.rfind('/') {
            Some(i) => input.split_at(i + 1),
            None => return,
        };
        let mut names: Vec<String> = std::fs::read_dir(download::expand(parent))
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| e.path().is_dir())
            .filter_map(|e| e.file_name().into_string().ok())
            // 隠しフォルダは . を打ったときだけ
            .filter(|n| n.starts_with(prefix) && (prefix.starts_with('.') || !n.starts_with('.')))
            .collect();
        names.sort();
        let Some(first) = names.first() else { return };
        let common: String = if names.len() == 1 {
            format!("{first}/")
        } else {
            let mut c = first.clone();
            for n in &names[1..] {
                let len = c.chars().zip(n.chars()).take_while(|(a, b)| a == b).map(|(a, _)| a.len_utf8()).sum();
                c.truncate(len);
            }
            self.status = names.join("  ");
            c
        };
        let done = format!("{parent}{common}");
        self.dir_input.set(done);
    }

    fn finish_download_dir(&mut self) {
        // プライベートモード中はディスクに書かないので、この起動の間だけ
        match download::set_dir(self.dir_input.as_str(), !fetch::private_mode()) {
            Ok(d) => {
                let back_to_format = self.dir_from == Input::Download;
                self.input = Input::Normal;
                if back_to_format && self.selected().is_some() {
                    self.ask_download();
                } else {
                    self.status = format!("{}: {}", t("保存先", "Download folder"), download::display(&d));
                }
            }
            Err(e) => self.status = e, // 入力欄はそのまま。直して Enter し直せる
        }
    }

    /// 形式を選んだら、ファイル名の入力に進む (題名を入れておく)
    fn ask_name(&mut self, kind: download::Kind) {
        let Some(v) = self.selected() else { return };
        self.name_input.set(download::default_name(&v.title, kind));
        self.name_kind = kind;
        self.overwrite_armed = false;
        self.input = Input::DownloadName;
        self.status = format!(
            "{} → {}",
            t("ファイル名を決めて Enter", "Choose a file name, then Enter"),
            download::display(&download::dir())
        );
    }

    fn start_download(&mut self) {
        let Some(v) = self.selected().cloned() else { return };
        let kind = self.name_kind;
        let name = match download::clean_name(self.name_input.as_str(), kind) {
            Ok(n) => n,
            Err(e) => return self.status = e,
        };
        let target = download::target(&name, kind);
        let shown = download::display(&target);
        if self.downloads.iter().any(|d| d.target == target) {
            self.status = format!("{}: {shown}", t("そのファイルはダウンロード中です", "Already downloading to"));
            return;
        }
        // 同じ名前のファイルがあれば、1回目は知らせるだけ
        let overwrite = target.exists();
        if overwrite && !self.overwrite_armed {
            self.overwrite_armed = true;
            self.status = format!(
                "{}: {shown}",
                t(
                    "同じ名前のファイルがあります。Enter をもう一度で上書き、名前を変えるなら編集",
                    "A file with this name exists. Press Enter again to overwrite, or edit the name"
                )
            );
            return;
        }
        self.input = Input::Normal;
        self.overwrite_armed = false;
        self.dl_seq += 1;
        let id = self.dl_seq;
        match download::start(id, &v.url(), kind, QUALITIES[self.quality], &name, overwrite, self.tx.clone()) {
            Ok(child) => {
                self.status = format!(
                    "{} ({}): {shown}",
                    t("⬇ ダウンロード開始", "⬇ Downloading"),
                    kind.name(),
                );
                self.downloads.push(Download {
                    id,
                    child,
                    title: v.title,
                    target,
                    kind,
                    pct: 0.0,
                    path: None,
                    err: None,
                });
            }
            Err(e) => self.status = e,
        }
    }

    fn kill_downloads(&mut self) {
        for d in &mut self.downloads {
            let _ = d.child.kill();
            let _ = d.child.wait();
        }
        self.downloads.clear();
    }

    /// 枠のタイトルに添えるダウンロードの様子
    fn dl_badge(&self) -> String {
        match self.downloads.as_slice() {
            [] => String::new(),
            [d] => format!(" ⬇ {} {:.0}% ", d.kind.name(), d.pct),
            ds => {
                let pct = ds.iter().map(|d| d.pct).sum::<f64>() / ds.len() as f64;
                format!(" ⬇ {}{} {pct:.0}% ", ds.len(), t("件", " files"))
            }
        }
    }

    fn ctl(&mut self, cmd: Value) {
        if let Some(p) = &self.player {
            ipc(&p.sock, &[cmd]);
            if let Some(p) = &mut self.player {
                p.last_poll = Instant::now() - Duration::from_secs(1); // すぐ再取得
            }
        }
    }

    /// 裏の処理と再生状態を取り込む。画面の更新が必要なら true
    fn tick(&mut self) -> bool {
        let mut dirty = false;
        while let Ok(mut msg) = self.rx.try_recv() {
            dirty = true;
            if let Msg::Results { res: Ok(videos), .. } | Msg::More { videos, .. } = &mut msg {
                for v in videos {
                    v.title = fetch::strip_control(&v.title);
                    v.channel = fetch::strip_control(&v.channel);
                }
            }
            match msg {
                Msg::Results { gen, res } if gen == self.gen => {
                    self.searching = false;
                    match res {
                        Ok(v) => {
                            self.status = count_text(v.len());
                            self.fetch_thumbs(&v);
                            self.list = ListState::default();
                            self.list.select(if v.is_empty() { None } else { Some(0) });
                            self.videos = v;
                        }
                        Err(e) => self.status = format!("{}: {e}", t("エラー", "Error")),
                    }
                }
                Msg::More { gen, videos } if gen == self.gen => {
                    self.fetch_thumbs(&videos);
                    self.videos.extend(videos);
                    self.status = count_text(self.videos.len());
                }
                Msg::Stream { gen, video, mode, stream } if gen == self.play_gen => {
                    // 取れなければ最初から yt-dlp で開く
                    let attempt = if stream.is_some() { 0 } else { FAST_TRIES };
                    self.spawn_mpv(video, mode, attempt, stream);
                }
                Msg::Download { id, event } => {
                    if let Some(d) = self.downloads.iter_mut().find(|d| d.id == id) {
                        match event {
                            download::Event::Progress(p) => d.pct = p,
                            download::Event::Done(path) => d.path = Some(path),
                            download::Event::Error(e) => d.err = Some(e),
                        }
                    }
                }
                Msg::Thumb(id) => {
                    self.thumbs.insert(id);
                }
                Msg::Art { id, size, art } if size == self.art_size
                    && art.is_image() == self.cell.is_some() =>
                {
                    let max = if self.cell.is_some() { SIXEL_CACHE } else { ART_CACHE };
                    if self.art.len() >= max {
                        let keep: Vec<String> = self.nearby().iter().map(|v| v.id.clone()).collect();
                        self.art.retain(|id, _| keep.contains(id));
                        self.kitty_ids.retain(|id, _| keep.contains(id));
                        self.art_req = None;
                    }
                    // 描き直したものは送り直す
                    self.kitty_ids.remove(&id);
                    self.art.insert(id, art);
                }
                _ => {} // 古い検索 / 古いサイズ
            }
        }

        // 終わったダウンロード
        let mut i = 0;
        while i < self.downloads.len() {
            let Ok(Some(st)) = self.downloads[i].child.try_wait() else {
                i += 1;
                continue;
            };
            let d = self.downloads.remove(i);
            self.status = match (st.success(), d.path, d.err) {
                (true, Some(path), _) => format!("{}: {path}", t("✔ ダウンロード完了", "✔ Downloaded")),
                (true, None, _) => format!("{}: {}", t("✔ ダウンロード完了", "✔ Downloaded"), d.title),
                (false, _, Some(e)) => format!("{} ({}): {e}", t("ダウンロード失敗", "Download failed"), d.title),
                (false, _, None) => format!("{}: {}", t("ダウンロード失敗", "Download failed"), d.title),
            };
            dirty = true;
        }

        let Some(p) = &mut self.player else { return dirty };
        if let Ok(Some(st)) = p.child.try_wait() {
            let p = self.player.take().unwrap();
            let _ = std::fs::remove_file(&p.sock);
            // 終了コード 2 = 再生できなかった
            let failed = !p.started && st.code() == Some(2);
            if failed && p.video.is_bili() && p.attempt < FAST_TRIES {
                self.spawn_mpv(p.video, p.mode, FAST_TRIES, None);
            } else if failed && self.fast && p.attempt < FAST_TRIES {
                self.spawn_mpv(p.video, p.mode, p.attempt + 1, None);
            } else {
                let what = if failed {
                    t("再生失敗", "Playback failed")
                } else {
                    t("再生終了", "Finished")
                };
                self.status = format!("{what}: {}", p.video.title);
            }
            return true;
        }
        if p.last_poll.elapsed() > Duration::from_millis(500) {
            p.last_poll = Instant::now();
            let props = ["time-pos", "duration", "pause"].map(|x| json!(["get_property", x]));
            if let Some(r) = ipc(&p.sock, &props) {
                let num = |i: usize| r[i].as_ref().and_then(Value::as_f64);
                if let Some(x) = num(0) {
                    p.pos = x;
                    if !p.started && self.fast && !p.video.is_bili() {
                        self.fast_misses =
                            if p.attempt < FAST_TRIES { 0 } else { self.fast_misses + 1 };
                        self.fast = self.fast_misses < 2;
                    }
                    p.started = true;
                }
                if let Some(x) = num(1) {
                    p.dur = x;
                }
                if let Some(x) = r[2].as_ref().and_then(Value::as_bool) {
                    p.paused = x;
                }
            }
            dirty = true;
        }
        dirty
    }

    fn move_sel(&mut self, d: isize) {
        if self.videos.is_empty() {
            return;
        }
        let n = self.videos.len() as isize;
        let i = self.list.selected().unwrap_or(0) as isize;
        self.list.select(Some((i + d).clamp(0, n - 1) as usize));
    }

    fn on_key(&mut self, code: KeyCode, mods: KeyModifiers, term: &mut DefaultTerminal) -> Result<()> {
        if code == KeyCode::Char('c') && mods.contains(KeyModifiers::CONTROL) {
            self.quit = true;
            return Ok(());
        }
        let armed = std::mem::take(&mut self.quit_armed);
        if self.input == Input::DownloadDir {
            match code {
                KeyCode::Enter => self.finish_download_dir(),
                KeyCode::Esc => {
                    self.input = Input::Normal;
                    if self.dir_from == Input::Download {
                        self.ask_download();
                    } else {
                        self.status = t("保存先は変えませんでした", "Download folder unchanged").into();
                    }
                }
                KeyCode::Tab => self.complete_dir(),
                _ => {
                    self.dir_input.key(code, mods, textfield::slash);
                }
            }
            return Ok(());
        }
        if self.input == Input::DownloadName {
            if code != KeyCode::Enter {
                self.overwrite_armed = false; // 名前を触ったら確認し直す
            }
            match code {
                KeyCode::Enter => self.start_download(),
                KeyCode::Esc => self.ask_download(), // 形式選びに戻る
                _ => {
                    self.name_input.key(code, mods, textfield::space);
                }
            }
            return Ok(());
        }
        if self.input == Input::Download {
            match code {
                KeyCode::Char('m') | KeyCode::Char('a') | KeyCode::Char('1') => {
                    self.ask_name(download::Kind::Mp3)
                }
                KeyCode::Char('v') | KeyCode::Char('4') | KeyCode::Char('2') => {
                    self.ask_name(download::Kind::Mp4)
                }
                KeyCode::Char('o') => self.edit_download_dir(),
                KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('d') => {
                    self.input = Input::Normal;
                    self.status = t("ダウンロードをやめました", "Download cancelled").into();
                }
                _ => {}
            }
            return Ok(());
        }
        if code == KeyCode::Tab {
            self.site = match self.site {
                Site::YouTube => Site::Bilibili,
                Site::Bilibili => Site::YouTube,
            };
            // 結果を見ているときは、同じ言葉でそのまま検索し直す
            if self.input == Input::Normal && !self.query.as_str().trim().starts_with("http") {
                self.start_search();
            }
            return Ok(());
        }
        match self.input {
            Input::Search => match code {
                KeyCode::Esc => self.input = Input::Normal,
                KeyCode::Enter => {
                    self.start_search();
                    self.input = Input::Normal;
                }
                _ => {
                    self.query.key(code, mods, textfield::space);
                }
            },
            Input::Download | Input::DownloadDir | Input::DownloadName => {}
            Input::Normal => match code {
                KeyCode::Char('q') if !self.downloads.is_empty() && !armed => {
                    self.quit_armed = true;
                    self.status = t(
                        "ダウンロード中です。もう一度 q で中止して終了します",
                        "Downloads are running. Press q again to cancel them and quit",
                    )
                    .into();
                }
                KeyCode::Char('q') => self.quit = true,
                KeyCode::Char('d') => self.ask_download(),
                KeyCode::Char('D') => self.edit_download_dir(),
                KeyCode::Char('/') | KeyCode::Char('i') => self.input = Input::Search,
                KeyCode::Char('j') | KeyCode::Down => self.move_sel(1),
                KeyCode::Char('k') | KeyCode::Up => self.move_sel(-1),
                KeyCode::PageDown => self.move_sel(10),
                KeyCode::PageUp => self.move_sel(-10),
                KeyCode::Char('g') | KeyCode::Home => self.move_sel(-100_000),
                KeyCode::Char('G') | KeyCode::End => self.move_sel(100_000),
                KeyCode::Enter => self.play(PlayMode::Window),
                KeyCode::Char('a') => self.play(PlayMode::Audio),
                KeyCode::Char('t') => self.play_in_terminal(term)?,
                KeyCode::Char('s') => {
                    self.stop();
                    self.status = t("停止", "Stopped").into();
                }
                KeyCode::Char(' ') => self.ctl(json!(["cycle", "pause"])),
                KeyCode::Left | KeyCode::Char('h') => self.ctl(json!(["seek", -10])),
                KeyCode::Right | KeyCode::Char('l') => self.ctl(json!(["seek", 10])),
                KeyCode::Char('9') | KeyCode::Char('-') => self.ctl(json!(["add", "volume", -5])),
                KeyCode::Char('0') | KeyCode::Char('+') => self.ctl(json!(["add", "volume", 5])),
                KeyCode::Char('f') => {
                    self.quality = (self.quality + 1) % QUALITIES.len();
                    self.status = format!(
                        "{}: {}p {}",
                        t("画質上限", "Quality cap"),
                        QUALITIES[self.quality],
                        t("(次の再生から)", "(from the next playback)")
                    );
                }
                KeyCode::Char('L') => {
                    // プライベートモード中はディスクに書かないので、この起動の間だけ
                    lang::toggle(!fetch::private_mode());
                    self.status = t("表示言語: 日本語", "Language: English").into();
                }
                KeyCode::Char('P') => self.toggle_private(),
                KeyCode::Char('p') => self.preview = !self.preview,
                KeyCode::Char('y') => {
                    if let Some(v) = self.selected() {
                        let url = v.url();
                        let ok = Command::new("wl-copy")
                            .arg(&url)
                            .stdout(Stdio::null())
                            .stderr(Stdio::null())
                            .status()
                            .map(|s| s.success())
                            .unwrap_or(false);
                        self.status = if ok { format!("{}: {url}", t("コピー", "Copied")) } else { url };
                    }
                }
                _ => {}
            },
        }
        Ok(())
    }

    // ------------------------------------------------------------ draw

    fn draw(&mut self, f: &mut Frame) {
        let [top, mid, bot, help] = Layout::vertical([
            Constraint::Length(3),
            Constraint::Min(3),
            Constraint::Length(3),
            Constraint::Length(1),
        ])
        .areas(f.area());

        // 検索バー
        let searching = self.input == Input::Search;
        let editing_dir = self.input == Input::DownloadDir;
        let editing_name = self.input == Input::DownloadName;
        let (field, title) = if editing_name {
            (
                &self.name_input,
                format!(
                    " {} (.{}) → {} ",
                    t("ファイル名", "File name"),
                    self.name_kind.name(),
                    download::display(&download::dir())
                ),
            )
        } else if editing_dir {
            (
                &self.dir_input,
                format!(
                    " {} {}",
                    t("ダウンロード先フォルダ", "Download folder"),
                    if fetch::private_mode() {
                        t("(プライベート中: この起動の間だけ) ", "(private: this session only) ")
                    } else {
                        ""
                    }
                ),
            )
        } else {
            (
                &self.query,
                format!(
                    " {} {} {}",
                    self.site.name(),
                    if self.searching { t("検索中…", "Searching…") } else { t("検索 (/)", "Search (/)") },
                    if fetch::private_mode() { t("[プライベート] ", "[Private] ") } else { "" }
                ),
            )
        };
        // 入りきらない長さなら、カーソルの周りだけを出す
        let (text, cursor_x) = field.view(top.width.saturating_sub(2) as usize);
        let sb = Paragraph::new(text).block(
            Block::default()
                .borders(Borders::ALL)
                .title(title)
                .border_style(if searching || editing_dir || editing_name {
                    Style::default().fg(Color::Yellow)
                } else if fetch::private_mode() {
                    Style::default().fg(Color::Magenta)
                } else {
                    Style::default().fg(Color::DarkGray)
                }),
        );
        f.render_widget(sb, top);
        if searching || editing_dir || editing_name {
            let x = (top.x + 1 + cursor_x).min(top.right().saturating_sub(2));
            f.set_cursor_position((x, top.y + 1));
        }

        // 右 (狭い端末では下) にプレビュー。入らなければリストだけ
        let (mid, pre) = if !self.preview || !self.has_chafa || self.videos.is_empty() {
            (mid, None)
        } else if mid.width >= 90 {
            let [l, r] =
                Layout::horizontal([Constraint::Percentage(50), Constraint::Percentage(50)]).areas(mid);
            (l, Some(r))
        } else if mid.height >= 22 {
            let [t, b] =
                Layout::vertical([Constraint::Percentage(45), Constraint::Percentage(55)]).areas(mid);
            (t, Some(b))
        } else {
            (mid, None)
        };
        self.img_area = None;
        if let Some(area) = pre {
            self.draw_preview(f, area);
        }

        // 結果リスト (プレビュー中は幅が狭いので再生数の列を省く)
        let inner_w = mid.width.saturating_sub(2 + 2) as usize; // 枠 + ハイライト記号
        let ch_w = (inner_w / 5).clamp(8, 22);
        let dur_text = |v: &Video| {
            if v.live { "LIVE".to_string() } else { v.duration.map(fmt_time).unwrap_or_default() }
        };
        // 時間の列は一番長いものに合わせ、余計な左余白を作らない
        let dur_w = self.videos.iter().map(|v| dur_text(v).len()).max().unwrap_or(0);
        let items: Vec<ListItem> = self
            .videos
            .iter()
            .map(|v| {
                let dur = format!("{:>dur_w$}", dur_text(v));
                let vs = v.views.map(fmt_views).unwrap_or_default();
                let views = format!("{}{vs}", " ".repeat(11usize.saturating_sub(vs.width())));
                let views_w = if pre.is_some() { 0 } else { 11 + 1 };
                let title_w = inner_w.saturating_sub(dur_w + 1 + ch_w + 1 + views_w);
                let mut spans = vec![
                    Span::styled(dur, Style::default().fg(if v.live { Color::Red } else { Color::Cyan })),
                    Span::raw(" "),
                    Span::styled(fit(&v.channel, ch_w), Style::default().fg(Color::Green)),
                    Span::raw(" "),
                    Span::raw(fit(&v.title, title_w)),
                ];
                if pre.is_none() {
                    spans.push(Span::raw(" "));
                    spans.push(Span::styled(views, Style::default().fg(Color::DarkGray)));
                }
                ListItem::new(Line::from(spans))
            })
            .collect();
        let list = List::new(items)
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .title(format!(" {} [{}p] ", t("結果", "Results"), QUALITIES[self.quality])),
            )
            .highlight_style(Style::default().bg(Color::Rgb(50, 50, 70)).add_modifier(Modifier::BOLD))
            .highlight_symbol("▶ ");
        f.render_stateful_widget(list, mid, &mut self.list);

        // 再生中
        let badge = self.dl_badge();
        match &self.player {
            Some(p) if !matches!(self.input, Input::Download | Input::DownloadDir | Input::DownloadName) => {
                let ratio = if p.dur > 0.0 { (p.pos / p.dur).clamp(0.0, 1.0) } else { 0.0 };
                let icon = match (p.paused, p.mode) {
                    (true, _) => "⏸",
                    (false, PlayMode::Audio) => "♪",
                    (false, PlayMode::Window) => "▶",
                };
                let g = Gauge::default()
                    .block(
                        Block::default()
                            .borders(Borders::ALL)
                            .title(format!(" {icon} {} ", p.video.title))
                            .title(Line::from(badge).right_aligned()),
                    )
                    .gauge_style(Style::default().fg(Color::Magenta).bg(Color::Rgb(30, 30, 30)))
                    .ratio(ratio)
                    .label(if p.started {
                        format!("{} / {}", fmt_time(p.pos), fmt_time(p.dur))
                    } else {
                        let retry = if p.attempt > 0 { t(" (再試行)", " (retrying)") } else { "" };
                        format!(
                            "{} {}{}{retry}",
                            t("読み込み中…", "Loading…"),
                            p.since.elapsed().as_secs(),
                            t("秒", "s")
                        )
                    });
                f.render_widget(g, bot);
            }
            _ => {
                let s = Paragraph::new(self.status.as_str()).block(
                    Block::default()
                        .borders(Borders::ALL)
                        .title(t(" 状態 ", " Status "))
                        .title(Line::from(badge).right_aligned())
                        .border_style(if matches!(self.input, Input::Download | Input::DownloadDir | Input::DownloadName) {
                            Style::default().fg(Color::Yellow)
                        } else {
                            Style::default()
                        }),
                );
                f.render_widget(s, bot);
            }
        }

        let h = if self.input == Input::Download {
            t(
                "m:mp3 (音声)  v:mp4 (動画)  o:保存先  Esc:やめる",
                "m:mp3 (audio)  v:mp4 (video)  o:folder  Esc:cancel",
            )
        } else if editing_name {
            t(
                "Enter:ダウンロード  Esc:形式選びに戻る  C-u:クリア  C-w:1語消す  (拡張子は自動で付きます)",
                "Enter:download  Esc:back to format  C-u:clear  C-w:delete a word  (the extension is added for you)",
            )
        } else if editing_dir {
            t(
                "Enter:決定  Tab:補完  Esc:やめる  C-u:クリア  C-w:1階層消す  (空で既定に戻す)",
                "Enter:save  Tab:complete  Esc:cancel  C-u:clear  C-w:delete one folder  (empty = default)",
            )
        } else if searching {
            t(
                "Enter:検索  Tab:YouTube/bilibili 切替  Esc:戻る  C-u:クリア",
                "Enter:search  Tab:YouTube/bilibili  Esc:back  C-u:clear",
            )
        } else {
            t(
                "Enter:動画  a:音声  d:DL  D:保存先  s:停止  /:検索  Tab:サイト  P:プライベート  q:終了  L:English  Spc:一時停止  ←→:±10s  9/0:音量  p:サムネ  f:画質  t:端末内  y:URLコピー",
                "Enter:video  a:audio  d:download  D:folder  s:stop  /:search  Tab:site  P:private  q:quit  L:日本語  Spc:pause  ←→:±10s  9/0:volume  p:thumbnail  f:quality  t:in terminal  y:copy URL",
            )
        };
        // 入りきらなければ間隔を詰める
        let h = if h.width() > help.width as usize { h.replace("  ", " ") } else { h.to_string() };
        f.render_widget(
            Paragraph::new(h).style(Style::default().fg(Color::DarkGray)),
            help,
        );
    }

    fn draw_preview(&mut self, f: &mut Frame, area: Rect) {
        let block = Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::DarkGray));
        let inner = block.inner(area);
        f.render_widget(block, area);

        // sixel は ratatui の外で描く。ここでは場所だけ決めて空けておく
        if let Some((cw, ch)) = self.cell {
            let (uw, uh) = SIXEL_UNIT;
            let (pw, ph) = (inner.width as u32 * cw as u32, inner.height as u32 * ch as u32);
            // 高さを単位の整数倍にしてから幅を決めると、16:9 が歪まない
            let rows = (pw * 9 / 16).min(ph) / uh as u32;
            let size = ((rows * 32 / 9) as u16, rows as u16);
            if self.art_size != size {
                self.reset_art(size);
            }
            let w = (size.0 * uw).div_ceil(cw).min(inner.width);
            let h = (size.1 * uh).div_ceil(ch).min(inner.height);
            if w > 0 && h > 0 {
                self.img_area = Some(Rect {
                    x: inner.x + (inner.width - w) / 2,
                    y: inner.y + (inner.height - h) / 2,
                    width: w,
                    height: h,
                });
            }
            // kitty は送り済みの画像を指す文字を並べる (sixel は render で重ねる)
            let n = self.selected().and_then(|v| self.kitty_ids.get(&v.id)).copied();
            if let (Some(n), Some(area)) = (n, self.img_area) {
                let buf = f.buffer_mut();
                let style = Style::default().fg(Color::Indexed(n));
                for row in 0..area.height.min(kitty::MAX_CELLS) {
                    for col in 0..area.width.min(kitty::MAX_CELLS) {
                        let pos = Position::new(area.x + col, area.y + row);
                        buf[pos].set_symbol(&kitty::cell(row, col)).set_style(style);
                    }
                }
            }
            return;
        }

        // 16:9 の画像 (セルは縦長 1:2)
        let h = (inner.width * 9 / 32 + 1).min(inner.height);
        if self.art_size != (inner.width, h) {
            self.reset_art((inner.width, h));
        }
        let Some(Art::Text(art)) = self.selected().and_then(|v| self.art.get(&v.id)) else {
            return;
        };
        // 枠の中央に置く
        if art.width == 0 {
            return;
        }
        let rows = (art.cells.len() / art.width as usize) as u16;
        let x = inner.x + inner.width.saturating_sub(art.width) / 2;
        let y = inner.y + inner.height.saturating_sub(rows) / 2;
        let buf = f.buffer_mut();
        for (dy, row) in art.cells.chunks(art.width as usize).enumerate() {
            for (dx, (c, style)) in row.iter().enumerate() {
                let pos = Position::new(x + dx as u16, y + dy as u16);
                if inner.contains(pos) {
                    buf[pos].set_char(*c).set_style(*style);
                }
            }
        }
    }

    /// 画面を描き、必要なら sixel 画像を重ねる
    fn render(&mut self, term: &mut DefaultTerminal) -> Result<()> {
        term.draw(|f| self.draw(f))?;
        if matches!(self.gfx, Some(Gfx::Kitty { .. })) {
            // 画像は文字として描かれるので、送ったら描き直すだけでよい
            if self.kitty_send()? {
                term.draw(|f| self.draw(f))?;
            }
            return Ok(());
        }
        let sel = self.selected().map(|v| v.id.clone());
        if let Some((id, area)) = &self.shown {
            let same = sel.as_ref() == Some(id);
            // 次の画像を描画中の間だけは、ちらつかないよう前の画像を残す
            let next_ready = sel.as_ref().is_some_and(|s| {
                self.thumbs.contains(s)
                    && !matches!(self.art.get(s), Some(Art::Sixel(x)) if x.is_empty())
            });
            if self.img_area != Some(*area) || !(same || next_ready) {
                // 端末ごとの差がないよう、画像は全画面クリアで消す
                self.shown = None;
                term.clear()?;
                term.draw(|f| self.draw(f))?;
            }
        }
        let (Some(id), Some(area)) = (sel, self.img_area) else { return Ok(()) };
        if self.shown.as_ref().is_some_and(|(s, _)| *s == id) {
            return Ok(());
        }
        let Some(Art::Sixel(data)) = self.art.get(&id) else { return Ok(()) };
        if !data.is_empty() {
            let mut out = io::stdout().lock();
            // カーソル位置を保存して画像を置き、元に戻す
            write!(out, "\x1b7\x1b[{};{}H{data}\x1b8", area.y + 1, area.x + 1)?;
            out.flush()?;
            self.shown = Some((id, area));
        }
        Ok(())
    }

    fn run(&mut self, term: &mut DefaultTerminal) -> Result<()> {
        self.detect_graphics();
        let mut dirty = true;
        let mut busy_until = Instant::now();
        while !self.quit {
            dirty |= self.tick();
            if dirty {
                self.render(term)?;
                self.request_art();
                // 変化の直後は裏の処理 (サムネ等) が続くので、しばらく細かく見る
                busy_until = Instant::now() + Duration::from_secs(1);
                dirty = false;
            }
            // 何もなければ描画せずほぼ寝ている。キー入力には即反応する
            let wait = if self.searching || (self.player.is_none() && Instant::now() < busy_until) {
                30
            } else {
                250
            };
            let mut timeout = Duration::from_millis(wait);
            // 溜まった入力をまとめて処理してから1回だけ描画する
            while !self.quit && event::poll(timeout)? {
                timeout = Duration::ZERO;
                dirty = true;
                match event::read()? {
                    Event::Key(k) if k.kind == KeyEventKind::Press => {
                        self.on_key(k.code, k.modifiers, term)?;
                    }
                    Event::Resize(..) => {
                        self.detect_graphics();
                        self.shown = None;
                        term.clear()?;
                    }
                    _ => {}
                }
            }
        }
        self.stop();
        self.kill_downloads();
        if let Some(Gfx::Kitty { tmux }) = self.gfx {
            self.kitty_write(&kitty::delete_all(tmux))?;
        }
        Ok(())
    }
}

/// 以前の名前 (ytui) のときの設定とキャッシュを、新しい名前のフォルダへ移す (新しい方がまだ無ければ)
fn migrate_old_dirs() {
    let home = env::var_os("HOME").map(PathBuf::from);
    let base = |var: &str, fallback: &str| {
        env::var_os(var).map(PathBuf::from).or_else(|| home.as_ref().map(|h| h.join(fallback)))
    };
    for dir in [base("XDG_CONFIG_HOME", ".config"), base("XDG_CACHE_HOME", ".cache")].into_iter().flatten() {
        let (old, new) = (dir.join("ytui"), dir.join("yb-tube"));
        if old.is_dir() && !new.exists() {
            let _ = std::fs::rename(old, new);
        }
    }
}

fn main() -> Result<()> {
    // 言語の設定を読む前に移しておく
    migrate_old_dirs();
    lang::init();
    for bin in ["yt-dlp", "mpv"] {
        if !fetch::has_bin(bin) {
            eprintln!("{bin} {}: sudo pacman -S yt-dlp mpv", t("が見つかりません", "not found"));
            std::process::exit(1);
        }
    }
    // スレッドを作る前 (App::new の前) にかける
    let sandbox = sandbox::apply();
    // 調べる用: yb-tube と同じ制限の中で好きなコマンドを動かす (yb-tube --sandbox-exec sh など)
    let argv: Vec<String> = env::args().collect();
    if argv.get(1).map(String::as_str) == Some("--sandbox-exec") {
        eprintln!("sandbox: {sandbox:?}");
        let Some(cmd) = argv.get(2) else { std::process::exit(2) };
        let st = Command::new(cmd).args(&argv[3..]).status()?;
        std::process::exit(st.code().unwrap_or(1));
    }
    let mut app = App::new();
    if sandbox == sandbox::Status::Unsupported {
        app.status = t(
            "注意: このカーネルでは sandbox (Landlock) を使えないので、制限なしで動いています",
            "Note: this kernel can't sandbox yb-tube (Landlock), so it runs without restrictions",
        )
        .into();
    }
    // 起動引数があればそのまま検索
    let args: Vec<String> = env::args().skip(1).collect();
    if !args.is_empty() {
        app.query.set(args.join(" "));
        app.input = Input::Normal;
        app.start_search();
    }
    let mut term = ratatui::init();
    let r = app.run(&mut term);
    ratatui::restore();
    kitty::restore_passthrough();
    // 途中でオフにしていても、裏の処理が作り直した分が残らないよう必ず消す
    let _ = std::fs::remove_dir_all(fetch::private_dir());
    r
}
