//! 検索とサムネイル取得。
//! 検索は YouTube の内部 API を curl で直接叩き (約1秒)、失敗時だけ yt-dlp (約6秒) に落とす。

use std::{
    collections::HashSet,
    env, fs,
    io::{BufRead, BufReader, Write},
    os::unix::fs::{DirBuilderExt, PermissionsExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{Receiver, Sender},
    },
    thread,
    time::Duration,
};

use ratatui::style::{Color, Modifier, Style};
use serde_json::{json, Value};

use crate::{bili, kitty, lang::t, Msg, Site, Video};

const API: &str = "https://www.youtube.com/youtubei/v1/search?prettyPrint=false";
/// 応答を使う項目だけに絞る (約440KB → 約20KB)。1ページ目と続きのページで入れ物が違う
const FIELDS: &str = "&fields=\
contents.twoColumnSearchResultsRenderer.primaryContents.sectionListRenderer.contents(\
itemSectionRenderer.contents.videoRenderer(\
videoId,title,longBylineText,lengthText,viewCountText,badges),continuationItemRenderer),\
onResponseReceivedCommands.appendContinuationItemsAction.continuationItems(\
itemSectionRenderer.contents.videoRenderer(\
videoId,title,longBylineText,lengthText,viewCountText,badges),continuationItemRenderer)";
/// 「動画のみ」フィルタ (yt-dlp の ytsearch と同じ値)
const VIDEOS_ONLY: &str = "EgIQAfABAQ==";
const THUMB_MAX_AGE: Duration = Duration::from_secs(7 * 24 * 3600);

/// PATH を見るだけの存在確認 (`--version` は yt-dlp だと2秒かかる)
pub fn has_bin(name: &str) -> bool {
    env::var_os("PATH").is_some_and(|p| env::split_paths(&p).any(|d| d.join(name).is_file()))
}

// ---------------------------------------------------------------- search

pub fn search(site: Site, query: String, n: usize, gen: u64, tx: Sender<Msg>) {
    thread::spawn(move || {
        let send = |res| {
            let _ = tx.send(Msg::Results { gen, res });
        };
        if query.starts_with("http") {
            let video = video_id(&query)
                .and_then(|id| oembed(&id))
                .or_else(|| bili::video_id(&query).and_then(|id| bili::video(&id)));
            return send(match video {
                Some(v) => Ok(vec![v]),
                None => ytdlp(&bili::normalize_url(&query)),
            });
        }
        if site == Site::Bilibili {
            // 1ページは最大50件
            let size = n.clamp(1, 50);
            let Some(first) = bili::search(&query, 1, size) else {
                return send(ytdlp(&format!("bilisearch{n}:{query}")));
            };
            let mut seen: HashSet<String> = first.iter().map(|v| v.id.clone()).collect();
            let mut full = first.len() == size;
            send(Ok(first));
            for page in 2.. {
                if !full || seen.len() >= n {
                    break;
                }
                let Some(mut more) = bili::search(&query, page, size) else { break };
                full = more.len() == size;
                more.retain(|v| seen.len() < n && seen.insert(v.id.clone()));
                if more.is_empty() || tx.send(Msg::More { gen, videos: more }).is_err() {
                    break;
                }
            }
            return;
        }
        let first = innertube(json!({ "query": query, "params": VIDEOS_ONLY }));
        let Some((mut videos, mut next)) = first.filter(|(v, _)| !v.is_empty()) else {
            return send(ytdlp(&format!("ytsearch{n}:{query}")));
        };
        // 1ページ目 (約20件) をすぐ表示し、足りない分は後から追加する
        videos.truncate(n);
        let mut seen: HashSet<String> = videos.iter().map(|v| v.id.clone()).collect();
        send(Ok(videos));
        while seen.len() < n {
            let Some(token) = next else { break };
            let Some((mut more, t)) = innertube(json!({ "continuation": token })) else { break };
            next = t;
            more.retain(|v| seen.len() < n && seen.insert(v.id.clone()));
            if more.is_empty() || tx.send(Msg::More { gen, videos: more }).is_err() {
                break;
            }
        }
    });
}

pub fn curl(args: &[&str], body: Option<String>) -> Option<Value> {
    let mut child = Command::new("curl")
        .args(["-sf", "--proto", "=https", "--compressed", "--max-time", "10"])
        .args(args)
        .stdin(if body.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    if let (Some(b), Some(mut stdin)) = (body, child.stdin.take()) {
        let _ = stdin.write_all(b.as_bytes());
    }
    let out = child.wait_with_output().ok()?;
    serde_json::from_slice(&out.stdout).ok()
}

/// 1ページ分の動画と、次ページのトークンを返す
fn innertube(mut body: Value) -> Option<(Vec<Video>, Option<String>)> {
    body["context"] = json!({ "client": {
        "clientName": "WEB", "clientVersion": "2.20250101.00.00", "hl": "ja", "gl": "JP"
    }});
    let body = body.to_string();
    // 構造が変わって絞り込みが外れたら、絞らずに取り直す
    for url in [format!("{API}{FIELDS}"), API.to_string()] {
        let args = ["-g", "-H", "Content-Type: application/json", "--data-binary", "@-", &url];
        let Some(root) = curl(&args, Some(body.clone())) else { continue };
        let (mut videos, mut next) = (vec![], None);
        walk(&root, &mut videos, &mut next);
        if !videos.is_empty() {
            return Some((videos, next));
        }
    }
    None
}

fn walk(v: &Value, out: &mut Vec<Video>, next: &mut Option<String>) {
    match v {
        Value::Array(a) => a.iter().for_each(|x| walk(x, out, next)),
        Value::Object(m) => {
            for (k, x) in m {
                match k.as_str() {
                    "videoRenderer" => out.extend(parse_renderer(x)),
                    "continuationItemRenderer" => {
                        if let Some(t) = x
                            .pointer("/continuationEndpoint/continuationCommand/token")
                            .and_then(Value::as_str)
                        {
                            *next = Some(t.to_string());
                        }
                    }
                    _ => walk(x, out, next),
                }
            }
        }
        _ => {}
    }
}

/// `{simpleText}` / `{runs:[{text}]}` を文字列にする
fn text(v: &Value) -> Option<String> {
    if let Some(s) = v.get("simpleText").and_then(Value::as_str) {
        return Some(s.to_string());
    }
    let runs = v.get("runs")?.as_array()?;
    Some(runs.iter().filter_map(|r| r.get("text")?.as_str()).collect())
}

fn parse_renderer(v: &Value) -> Option<Video> {
    let t = |k: &str| v.get(k).and_then(text);
    let live = v.get("badges").and_then(Value::as_array).is_some_and(|b| {
        b.iter().any(|b| {
            b.pointer("/metadataBadgeRenderer/style").and_then(Value::as_str)
                == Some("BADGE_STYLE_TYPE_LIVE_NOW")
        })
    });
    Some(Video {
        id: v.get("videoId")?.as_str()?.to_string(),
        title: t("title")?,
        channel: t("longBylineText").unwrap_or_default(),
        duration: t("lengthText").and_then(|s| parse_duration(&s)),
        views: t("viewCountText")
            .and_then(|s| s.chars().filter(char::is_ascii_digit).collect::<String>().parse().ok()),
        live,
        thumb: None,
    })
}

/// "1:02:03" → 3723
pub fn parse_duration(s: &str) -> Option<f64> {
    s.split(':').try_fold(0.0, |acc, p| Some(acc * 60.0 + p.trim().parse::<u32>().ok()? as f64))
}

pub fn is_video_id(s: &str) -> bool {
    s.len() == 11 && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// 単体動画の URL なら ID を取り出す (プレイリスト付きは yt-dlp に任せる)
fn video_id(url: &str) -> Option<String> {
    if url.contains("list=") {
        return None;
    }
    let rest = url.split_once("://")?.1;
    let (host, path) = rest.split_once('/')?;
    let id = match host.trim_start_matches("www.").trim_start_matches("m.") {
        "youtu.be" => path,
        "youtube.com" | "music.youtube.com" => path
            .strip_prefix("shorts/")
            .or_else(|| path.strip_prefix("live/"))
            .or_else(|| path.split(['?', '&']).find_map(|p| p.strip_prefix("v=")))?,
        _ => return None,
    };
    let id = id.split(['?', '&', '/', '#']).next()?;
    is_video_id(id).then(|| id.to_string())
}

fn oembed(id: &str) -> Option<Video> {
    let url =
        format!("https://www.youtube.com/oembed?format=json&url=https://www.youtube.com/watch?v={id}");
    let v = curl(&[&url], None)?;
    Some(Video {
        id: id.to_string(),
        title: v.get("title")?.as_str()?.to_string(),
        channel: v.get("author_name").and_then(Value::as_str).unwrap_or_default().to_string(),
        duration: None,
        views: None,
        live: false,
        thumb: None,
    })
}

fn ytdlp(target: &str) -> Result<Vec<Video>, String> {
    let o = Command::new("yt-dlp")
        .args(["--flat-playlist", "-J", "--no-warnings", "--", target])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("{}: {e}", t("yt-dlp 起動失敗", "Failed to start yt-dlp")))?;
    if !o.status.success() {
        let err = String::from_utf8_lossy(&o.stderr);
        return Err(err.lines().last().unwrap_or(t("yt-dlp エラー", "yt-dlp error")).to_string());
    }
    let v: Value = serde_json::from_slice(&o.stdout).map_err(|e| format!("{}: {e}", t("JSON 解析失敗", "Failed to parse JSON")))?;
    Ok(match v.get("entries").and_then(Value::as_array) {
        Some(es) => es.iter().filter_map(Video::from_json).collect(),
        None => Video::from_json(&v).into_iter().collect(),
    })
}

// ---------------------------------------------------------------- thumbnails

fn cache_dir() -> PathBuf {
    env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))
        .unwrap_or_else(env::temp_dir)
        .join("yb-tube")
}

/// ソケットなど一時的なものの置き場所。本人しか入れず、ログアウトで消える。
/// 無い環境では、誰でも書ける /tmp ではなくキャッシュの中を使う
pub fn runtime_dir() -> PathBuf {
    env::var_os("XDG_RUNTIME_DIR").map_or_else(cache_dir, |d| PathBuf::from(d).join("yb-tube"))
}

/// プライベートモード。オンの間はディスクに何も残さない
static PRIVATE: AtomicBool = AtomicBool::new(false);

pub fn private_mode() -> bool {
    PRIVATE.load(Ordering::Relaxed)
}

pub fn set_private(on: bool) {
    PRIVATE.store(on, Ordering::Relaxed);
}

/// プライベートモード専用の置き場所。終了時に丸ごと消す
pub fn private_dir() -> PathBuf {
    runtime_dir().join(format!("private-{}", std::process::id()))
}

pub fn thumb_dir() -> PathBuf {
    if private_mode() { private_dir() } else { cache_dir() }.join("thumbs")
}

/// 本人だけが読めるフォルダを作る (既にあれば権限を直す)。サムネから何を見たか分かるため
pub fn make_private_dir(dir: &Path) -> std::io::Result<()> {
    fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
}

/// 題名などから、端末を操作できる制御文字と、表示順を偽装できる文字を除く
pub fn strip_control(s: &str) -> String {
    let bad = |c: char| {
        c.is_control() || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
    };
    s.chars().filter(|&c| !bad(c)).collect()
}

/// 古いサムネを裏で掃除する
pub fn prune_thumbs(dir: PathBuf) {
    thread::spawn(move || {
        for e in fs::read_dir(dir).into_iter().flatten().flatten() {
            let age = e.metadata().and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok());
            if age.is_some_and(|a| a > THUMB_MAX_AGE) {
                let _ = fs::remove_file(e.path());
            }
        }
    });
}

/// curl 1プロセスでまとめて並列取得し、1枚終わるごとに通知する
pub fn fetch_thumbs(dir: PathBuf, videos: &[Video], tx: Sender<Msg>) {
    let items: Vec<(String, String)> =
        videos.iter().filter_map(|v| Some((v.id.clone(), v.thumb_url(false)?))).collect();
    thread::spawn(move || {
        if make_private_dir(&dir).is_err() {
            return;
        }
        let ext = format!(".{}.part", std::process::id());
        let mut cfg = String::new();
        for (id, url) in items {
            if dir.join(format!("{id}.jpg")).is_file() {
                let _ = tx.send(Msg::Thumb(id));
            } else {
                // ID も URL も検査済みの文字だけなので引用符の心配はない
                cfg += &format!("url = \"{url}\"\noutput = \"{id}{ext}\"\n");
            }
        }
        if cfg.is_empty() {
            return;
        }
        // 進捗は stderr に出す (stdout だとバッファされて最後にまとめて届く)
        let Ok(mut child) = Command::new("curl")
            .args(["-sfZ", "--proto", "=https", "--max-filesize", "10M", "--parallel-max", "8", "--max-time", "15", "-K", "-"])
            .args(["-w", "%{stderr}%{exitcode} %{filename_effective}\n"])
            .current_dir(&dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
        else {
            return;
        };
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(cfg.as_bytes());
        }
        if let Some(err) = child.stderr.take() {
            for line in BufReader::new(err).lines().map_while(Result::ok) {
                let Some((code, file)) = line.split_once(' ') else { continue };
                let Some(id) = file.strip_suffix(ext.as_str()) else { continue };
                if code != "0" {
                    let _ = fs::remove_file(dir.join(file));
                } else if fs::rename(dir.join(file), dir.join(format!("{id}.jpg"))).is_ok() {
                    let _ = tx.send(Msg::Thumb(id.to_string()));
                }
            }
        }
        let _ = child.wait();
    });
}

/// 描画済みサムネ
pub enum Art {
    Text(Cells),
    /// sixel のエスケープ列。空なら描画失敗
    Sixel(String),
    /// kitty 画像プロトコルで送る画像。None なら描画失敗
    Kitty(Option<kitty::Image>),
}

impl Art {
    /// 文字ではなく画像として描くものか
    pub fn is_image(&self) -> bool {
        !matches!(self, Art::Text(_))
    }
}

/// 端末に本物の画像を出す方法
#[derive(Clone, Copy, PartialEq)]
pub enum Gfx {
    Sixel,
    /// Ghostty / kitty。`tmux` は tmux の中から送るとき
    Kitty { tmux: bool },
}

/// 文字で描いたサムネ。1セル1要素で、行は幅 `width` ごとに並ぶ
#[derive(Default)]
pub struct Cells {
    pub width: u16,
    pub cells: Vec<(char, Style)>,
}

/// 描画してほしいサムネ (先頭が選択中、残りは先読み)
#[derive(Clone, PartialEq)]
pub struct ArtItem {
    pub id: String,
    /// 320x180
    pub url: String,
    /// 1280x720 (無い動画もある)
    pub hq_url: String,
}

#[derive(Clone, PartialEq)]
pub struct ArtReq {
    pub items: Vec<ArtItem>,
    /// 保存先。途中でプライベートモードを切り替えても、頼んだ時点の場所に置く
    pub dir: PathBuf,
    /// chafa の --size。画像では1単位が SIXEL_UNIT ピクセル
    pub size: (u16, u16),
    pub gfx: Option<Gfx>,
}

/// 端末に繋がっていない chafa が仮定するセルの大きさ (ピクセル)
pub const SIXEL_UNIT: (u16, u16) = (10, 20);

/// 本物の画像を出せる端末なら、その方法。
/// `YBTUBE_GRAPHICS=sixel/kitty/text` か `YBTUBE_SIXEL=1/0` で強制できる
pub fn graphics() -> Option<Gfx> {
    let in_tmux = || {
        let term = env::var("TERM").unwrap_or_default();
        (term.starts_with("tmux") || term.starts_with("screen")) && env::var_os("TMUX").is_some()
    };
    match env::var("YBTUBE_GRAPHICS").unwrap_or_default().to_ascii_lowercase().as_str() {
        "sixel" => return Some(Gfx::Sixel),
        "kitty" => return Some(Gfx::Kitty { tmux: in_tmux() }),
        "text" | "chafa" | "off" | "none" | "0" => return None,
        _ => {}
    }
    if let Ok(v) = env::var("YBTUBE_SIXEL") {
        return (v != "0").then_some(Gfx::Sixel);
    }
    if let Some(tmux) = kitty::supported() {
        return Some(Gfx::Kitty { tmux });
    }
    sixel_supported().then_some(Gfx::Sixel)
}

/// sixel 画像を出せる端末か
fn sixel_supported() -> bool {
    // tmux の中では、今つながっている外側の端末が対応しているかを tmux に聞く
    // (tmux から起動した別の端末にも TMUX は引き継がれるので、TERM も見て本当に中か確かめる)
    let term = env::var("TERM").unwrap_or_default();
    let in_tmux = term.starts_with("tmux") || term.starts_with("screen");
    if in_tmux && env::var_os("TMUX").is_some() {
        return Command::new("tmux")
            .args(["display-message", "-p", "#{client_termfeatures}"])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .is_ok_and(|o| {
                String::from_utf8_lossy(&o.stdout).trim().split(',').any(|f| f == "sixel")
            });
    }
    // KONSOLE_VERSION は Konsole から起動した別の端末にも引き継がれるので TERM も見る
    let konsole = env::var("KONSOLE_VERSION").ok().and_then(|v| v.parse::<u32>().ok());
    term.starts_with("foot")
        || ((term.starts_with("xterm") || term.starts_with("konsole"))
            && konsole.is_some_and(|v| v >= 220_400))
}

/// chafa を1つずつ動かすワーカー。新しい要求が来たら古いものは捨てる
pub fn art_worker(rx: Receiver<ArtReq>, tx: Sender<Msg>) {
    thread::spawn(move || {
        let truecolor =
            env::var("COLORTERM").is_ok_and(|c| c.contains("truecolor") || c.contains("24bit"));
        let colors = if truecolor { "full" } else { "256" };
        let mut pending = None;
        while let Some(mut req) = pending.take().or_else(|| rx.recv().ok()) {
            while let Ok(r) = rx.try_recv() {
                req = r;
            }
            for ArtItem { id, url, hq_url } in req.items {
                let small = || ensure(&req.dir, &format!("{id}.jpg"), &url);
                let hq = || ensure(&req.dir, &format!("{id}.hq.jpg"), &hq_url).or_else(small);
                let art = match req.gfx {
                    Some(Gfx::Sixel) => {
                        Art::Sixel(hq().map(|f| chafa_image(&f, req.size, "sixels")).unwrap_or_default())
                    }
                    Some(Gfx::Kitty { .. }) => Art::Kitty(
                        hq().and_then(|f| kitty::parse_chafa(&chafa_image(&f, req.size, "kitty"))),
                    ),
                    None => Art::Text(small().map(|f| chafa(&f, req.size, colors)).unwrap_or_default()),
                };
                // 画像を作る途中の大きな一時データ (chafa の出力など) の分を OS に返す
                if req.gfx.is_some() {
                    release_memory();
                }
                if tx.send(Msg::Art { id, size: req.size, art }).is_err() {
                    return;
                }
                if let Ok(r) = rx.try_recv() {
                    pending = Some(r);
                    break;
                }
            }
        }
    });
}

/// 使い終わったメモリを OS に返す。glibc は解放したメモリを手元に残しがちで、
/// 1MB ほどの一時データを作っては捨てる画像の処理だと、使っていない分がそのまま居座る
pub fn release_memory() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        extern "C" {
            fn malloc_trim(pad: usize) -> i32;
        }
        // SAFETY: glibc の関数で、引数は残す余白のバイト数だけ。いつ呼んでもよい
        unsafe {
            malloc_trim(0);
        }
    }
}

/// キャッシュに無ければ取得してパスを返す
fn ensure(dir: &Path, name: &str, url: &str) -> Option<PathBuf> {
    let file = dir.join(name);
    if file.is_file() {
        return Some(file);
    }
    make_private_dir(dir).ok()?;
    let part = dir.join(format!("{name}.{}.part", std::process::id()));
    let ok = Command::new("curl")
        .args(["-sf", "--proto", "=https", "--max-filesize", "10M", "--max-time", "5", "-o"])
        .args([part.as_os_str(), url.as_ref()])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if ok && fs::rename(&part, &file).is_ok() {
        return Some(file);
    }
    let _ = fs::remove_file(&part);
    None
}

/// 画像形式 (`sixels` / `kitty`) で描く。sixel は画像のエスケープ列だけ、kitty は出力をそのまま返す
fn chafa_image(path: &Path, (w, h): (u16, u16), format: &str) -> String {
    // chafa は制御端末があるとそのセルの大きさを使うので、setsid で切り離して SIXEL_UNIT に固定する
    let out = Command::new("setsid")
        .args(["-w", "chafa", "-f", format, "--probe", "off", "--polite", "on", "--animate", "off"])
        .args(["--passthrough", "none", "--scale", "max", "-w", "1"])
        .args(["--size", &format!("{w}x{h}")])
        .arg(path)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .unwrap_or_default();
    if format == "kitty" {
        return out;
    }
    // 前後の改行などを除き、画像のエスケープ列だけにする
    match (out.find("\x1bP"), out.rfind("\x1b\\")) {
        (Some(a), Some(b)) if a < b => out[a..b + 2].to_string(),
        _ => String::new(),
    }
}

fn chafa(path: &Path, (w, h): (u16, u16), colors: &str) -> Cells {
    Command::new("chafa")
        .args(["-f", "symbols", "--probe", "off", "--polite", "on", "--animate", "off"])
        .args(["-c", colors, "--size", &format!("{w}x{h}")])
        // ロケール次第で ASCII 文字だけの粗い絵になるのを防ぐ
        // sextant は1マスを 2x3 に分けられる。罫線文字はノイズに見えるので使わない
        .args(["--symbols", "block+sextant+space", "-w", "9"])
        .env("LC_ALL", "C.UTF-8")
        .arg(path)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .map(|o| parse_ansi(&String::from_utf8_lossy(&o.stdout)))
        .unwrap_or_default()
}

/// chafa の出力 (文字 + SGR) だけを扱う小さな ANSI パーサ
fn parse_ansi(s: &str) -> Cells {
    let mut style = Style::default();
    let mut cells = vec![];
    let mut width = 0;
    for raw in s.lines() {
        let start = cells.len();
        let mut parts = raw.split("\x1b[");
        cells.extend(parts.next().unwrap_or_default().chars().map(|c| (c, style)));
        for part in parts {
            // CSI の終端は 0x40..=0x7e の1文字
            let Some(end) = part.find(|c: char| ('@'..='~').contains(&c)) else { continue };
            if part.as_bytes()[end] == b'm' {
                style = sgr(style, &part[..end]);
            }
            cells.extend(part[end + 1..].chars().map(|c| (c, style)));
        }
        if cells.len() == start {
            continue; // 制御列だけの行
        }
        if width == 0 {
            width = cells.len();
        }
        // 行の長さは揃っているはずだが、ずれても崩れないようにする
        cells.resize(start + width, (' ', Style::default()));
    }
    cells.shrink_to_fit();
    Cells { width: width as u16, cells }
}

fn sgr(mut st: Style, params: &str) -> Style {
    let mut it = params.split(';').map(|p| p.parse::<u8>().unwrap_or(0));
    while let Some(p) = it.next() {
        match p {
            0 => st = Style::default(),
            1 => st = st.add_modifier(Modifier::BOLD),
            7 => st = st.add_modifier(Modifier::REVERSED),
            27 => st = st.remove_modifier(Modifier::REVERSED),
            39 => st.fg = None,
            49 => st.bg = None,
            38 | 48 => {
                let c = match it.next() {
                    Some(2) => match (it.next(), it.next(), it.next()) {
                        (Some(r), Some(g), Some(b)) => Color::Rgb(r, g, b),
                        _ => return st,
                    },
                    Some(5) => Color::Indexed(it.next().unwrap_or(0)),
                    _ => return st,
                };
                st = if p == 38 { st.fg(c) } else { st.bg(c) };
            }
            _ => {}
        }
    }
    st
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ansi() {
        let t = parse_ansi("\x1b[0m\x1b[38;2;1;2;3;48;5;9mab\x1b[7mc\x1b[0m\nd\n\x1b[0m");
        assert_eq!((t.width, t.cells.len()), (3, 6));
        let st = Style::default().fg(Color::Rgb(1, 2, 3)).bg(Color::Indexed(9));
        assert_eq!(t.cells[1], ('b', st));
        assert!(t.cells[2].1.add_modifier.contains(Modifier::REVERSED));
        assert_eq!(t.cells[3], ('d', Style::default()));
    }

    #[test]
    fn control_chars() {
        assert_eq!(strip_control("a\x1b]0;x\x07b\u{202e}c\n猫"), "a]0;xbc猫");
    }

    #[test]
    fn urls() {
        let id = Some("n61ULEU7CO0".to_string());
        assert_eq!(video_id("https://www.youtube.com/watch?v=n61ULEU7CO0&t=3"), id);
        assert_eq!(video_id("https://www.youtube.com/watch?app=x&v=n61ULEU7CO0"), id);
        assert_eq!(video_id("https://youtu.be/n61ULEU7CO0?si=abc"), id);
        assert_eq!(video_id("https://www.youtube.com/shorts/n61ULEU7CO0"), id);
        assert_eq!(video_id("https://www.youtube.com/watch?v=n61ULEU7CO0&list=PL1"), None);
        assert_eq!(video_id("https://www.youtube.com/@LofiGirl"), None);
    }

    #[test]
    fn renderer() {
        let v = json!({"videoId": "n61ULEU7CO0", "title": {"runs": [{"text": "a"}, {"text": "b"}]},
            "lengthText": {"simpleText": "6:10:58"}, "viewCountText": {"simpleText": "59,356,307回視聴"}});
        let v = parse_renderer(&v).unwrap();
        assert_eq!((v.title.as_str(), v.duration, v.views), ("ab", Some(22258.0), Some(59_356_307)));
    }
}
