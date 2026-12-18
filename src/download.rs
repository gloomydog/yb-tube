//! ダウンロード。yt-dlp を裏で動かし、進み具合を UI に知らせる。
//! mp3 は音声だけを変換、mp4 は画質上限までの動画と音声をまとめる (どちらも ffmpeg を使う)。

use std::{
    env, fs,
    io::{BufRead, BufReader},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{mpsc::Sender, Mutex},
    thread,
};

use crate::{lang::t, Msg};

#[derive(Clone, Copy, PartialEq)]
pub enum Kind {
    Mp3,
    Mp4,
}

impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Kind::Mp3 => "mp3",
            Kind::Mp4 => "mp4",
        }
    }
}

pub enum Event {
    Progress(f64),
    /// 保存したファイルの場所
    Done(String),
    Error(String),
}

/// 進み具合の行の目印 (yt-dlp の他の出力と混ざらないように)
const TAG: &str = "yb-tube-dl ";

/// TUI で選んだ保存先 (この起動の間は環境変数より優先)
static CHOSEN: Mutex<Option<PathBuf>> = Mutex::new(None);

fn home() -> PathBuf {
    env::var_os("HOME").map(PathBuf::from).unwrap_or_else(env::temp_dir)
}

fn config_dir() -> PathBuf {
    env::var_os("XDG_CONFIG_HOME").map(PathBuf::from).unwrap_or_else(|| home().join(".config"))
}

/// TUI で選んだ保存先を覚えておくファイル
fn saved_file() -> PathBuf {
    config_dir().join("yb-tube/download_dir")
}

/// `~/` と `$HOME/` を展開する
pub fn expand(s: &str) -> PathBuf {
    let s = s.trim();
    match s.strip_prefix("~/").or_else(|| s.strip_prefix("$HOME/")) {
        Some(rest) => home().join(rest),
        None if s == "~" || s == "$HOME" => home(),
        None => PathBuf::from(s),
    }
}

/// 画面に出すときは家のフォルダを ~ に縮める
pub fn display(p: &Path) -> String {
    match p.strip_prefix(home()) {
        Ok(rest) if rest.as_os_str().is_empty() => "~".into(),
        Ok(rest) => format!("~/{}", rest.display()),
        Err(_) => p.display().to_string(),
    }
}

/// 保存先: TUI で選んだもの > `YBTUBE_DOWNLOAD_DIR` > 前回 TUI で選んだもの
/// > xdg-user-dirs のダウンロード > ~/Downloads
pub fn dir() -> PathBuf {
    if let Some(d) = CHOSEN.lock().ok().and_then(|c| c.clone()) {
        return d;
    }
    if let Some(d) = env::var("YBTUBE_DOWNLOAD_DIR").ok().filter(|s| !s.is_empty()) {
        return expand(&d);
    }
    if let Some(d) = fs::read_to_string(saved_file()).ok().filter(|s| !s.trim().is_empty()) {
        return expand(&d);
    }
    default_dir()
}

/// 何も指定がないときの保存先
fn default_dir() -> PathBuf {
    fs::read_to_string(config_dir().join("user-dirs.dirs"))
        .ok()
        .and_then(|s| {
            s.lines()
                .find_map(|l| l.trim().strip_prefix("XDG_DOWNLOAD_DIR="))
                .map(|v| expand(v.trim().trim_matches('"')))
        })
        .unwrap_or_else(|| home().join("Downloads"))
}

/// TUI から保存先を変える。空なら既定に戻す。`save` なら次回の起動でも使う。
/// 決まった保存先を返す
pub fn set_dir(input: &str, save: bool) -> Result<PathBuf, String> {
    let input = input.trim();
    let chosen = if input.is_empty() {
        None
    } else {
        let d = expand(input);
        if d.is_relative() {
            return Err(t("フォルダは / か ~ から書いてください", "Start the folder with / or ~").into());
        }
        crate::sandbox::download_allowed(&d)?;
        fs::create_dir_all(&d).map_err(|e| format!("{}: {e}", display(&d)))?;
        Some(d)
    };
    if save {
        let f = saved_file();
        let _ = match &chosen {
            Some(d) => f
                .parent()
                .map_or(Ok(()), fs::create_dir_all)
                .and_then(|_| fs::write(&f, format!("{}\n", d.display()))),
            None => fs::remove_file(&f),
        };
    }
    if let Ok(mut c) = CHOSEN.lock() {
        *c = chosen;
    }
    Ok(dir())
}

/// 拡張子と一時ファイルの印 (.part, .temp など) を足しても 255 バイトに収まる長さ
const NAME_MAX: usize = 200;

/// バイト数で切る (文字の途中では切らない)
fn truncate_bytes(s: &mut String, max: usize) {
    if s.len() > max {
        let mut i = max;
        while !s.is_char_boundary(i) {
            i -= 1;
        }
        s.truncate(i);
    }
}

/// 入力されたファイル名を使える形にする (拡張子は付けない)
pub fn clean_name(input: &str, kind: Kind) -> Result<String, String> {
    let mut s = input.trim().to_string();
    // 拡張子まで打っていたら外す (後で付けるので二重になる)
    let ext = format!(".{}", kind.name());
    if s.len() > ext.len() && s.to_ascii_lowercase().ends_with(&ext) {
        s.truncate(s.len() - ext.len());
    }
    // フォルダの区切りは使えないので置き換える
    let mut s: String = s
        .chars()
        .filter(|c| !c.is_control())
        .map(|c| if c == '/' { '_' } else { c })
        .collect::<String>()
        .trim()
        .to_string();
    truncate_bytes(&mut s, NAME_MAX);
    if s.is_empty() || s == "." || s == ".." {
        return Err(t("ファイル名を入力してください", "Type a file name").into());
    }
    Ok(s)
}

/// 入力欄に最初から入れておく名前 (動画の題名)
pub fn default_name(title: &str, kind: Kind) -> String {
    let mut s = clean_name(title, kind).unwrap_or_else(|_| "video".into());
    truncate_bytes(&mut s, 150);
    s
}

/// 保存されるファイルの場所
pub fn target(name: &str, kind: Kind) -> PathBuf {
    dir().join(format!("{name}.{}", kind.name()))
}

/// yt-dlp を起動する。`name` は `clean_name` 済みのファイル名 (拡張子なし)。
/// 結果は `Msg::Download { id, .. }` で届く
pub fn start(
    id: u64,
    url: &str,
    kind: Kind,
    quality: u32,
    name: &str,
    overwrite: bool,
    tx: Sender<Msg>,
) -> Result<Child, String> {
    let dir = dir();
    fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let mut args: Vec<String> = vec![
        "--no-playlist".into(),
        "--newline".into(),
        "--progress".into(),
        "--progress-template".into(),
        format!("download:{TAG}%(progress._percent_str)s"),
        // 保存後の最終的な場所 (変換後の拡張子になっている)
        "--print".into(),
        "after_move:filepath".into(),
        "-P".into(),
        dir.display().to_string(),
        // % は yt-dlp の置き換えの印なので、名前の中のものは %% にする
        "-o".into(),
        format!("{}.%(ext)s", name.replace('%', "%%")),
    ];
    if overwrite {
        args.push("--force-overwrites".into());
    }
    match kind {
        Kind::Mp3 => args.extend(
            ["-f", "bestaudio/best", "-x", "--audio-format", "mp3", "--audio-quality", "0"]
                .map(String::from),
        ),
        Kind::Mp4 => args.extend([
            "-f".into(),
            format!("bv*[height<=?{quality}]+ba/b[height<=?{quality}]/b"),
            // 同じ画質なら mp4 にそのまま入る H.264/AAC を選ぶ (再変換しない)
            "-S".into(),
            "vcodec:h264,acodec:aac,ext:mp4:m4a".into(),
            "--merge-output-format".into(),
            "mp4".into(),
        ]),
    }
    args.extend(["--".into(), url.into()]);
    let mut child = Command::new("yt-dlp")
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("{}: {e}", t("yt-dlp 起動失敗", "Failed to start yt-dlp")))?;

    let send = move |tx: &Sender<Msg>, event| {
        let _ = tx.send(Msg::Download { id, event });
    };
    if let Some(out) = child.stdout.take() {
        let tx = tx.clone();
        thread::spawn(move || {
            for line in BufReader::new(out).lines().map_while(Result::ok) {
                if let Some(p) = line.strip_prefix(TAG) {
                    if let Ok(p) = p.trim().trim_end_matches('%').parse() {
                        send(&tx, Event::Progress(p));
                    }
                } else if !line.trim().is_empty() {
                    send(&tx, Event::Done(line.trim().to_string()));
                }
            }
        });
    }
    if let Some(err) = child.stderr.take() {
        thread::spawn(move || {
            for line in BufReader::new(err).lines().map_while(Result::ok) {
                if let Some(e) = line.strip_prefix("ERROR: ") {
                    send(&tx, Event::Error(e.to_string()));
                }
            }
        });
    }
    Ok(child)
}
