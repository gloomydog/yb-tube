//! kitty 画像プロトコル (Ghostty / kitty)。
//! 画像は「Unicode プレースホルダ」で置く: 画像のデータだけを端末に送っておき、
//! 表示する場所には U+10EEEE という文字を並べる (文字色の番号で画像を、付けた結合文字で行と列を指す)。
//! ただの文字なので ratatui がそのまま描けて、上書きや画面クリアで普通に消え、tmux も通る。

use base64::{engine::general_purpose::STANDARD as B64, Engine};
use std::{
    env,
    process::{Command, Stdio},
    sync::Mutex,
};

/// 1つの画像として送るデータ (chafa の出力から取り出した RGBA)
pub struct Image {
    /// base64 にした PNG。画素のまま (RGBA) より数分の1で済むので、こちらで持っておく
    pub data: String,
}

/// 画像の代わりに置く文字
const PLACEHOLDER: char = '\u{10EEEE}';

/// 行と列の番号を表す結合文字 (kitty の仕様の rowcolumn-diacritics.txt の順)
const DIACRITICS: &[char] = &[
    '\u{305}', '\u{30d}', '\u{30e}', '\u{310}', '\u{312}', '\u{33d}', '\u{33e}', '\u{33f}',
    '\u{346}', '\u{34a}', '\u{34b}', '\u{34c}', '\u{350}', '\u{351}', '\u{352}', '\u{357}',
    '\u{35b}', '\u{363}', '\u{364}', '\u{365}', '\u{366}', '\u{367}', '\u{368}', '\u{369}',
    '\u{36a}', '\u{36b}', '\u{36c}', '\u{36d}', '\u{36e}', '\u{36f}', '\u{483}', '\u{484}',
    '\u{485}', '\u{486}', '\u{487}', '\u{592}', '\u{593}', '\u{594}', '\u{595}', '\u{597}',
    '\u{598}', '\u{599}', '\u{59c}', '\u{59d}', '\u{59e}', '\u{59f}', '\u{5a0}', '\u{5a1}',
    '\u{5a8}', '\u{5a9}', '\u{5ab}', '\u{5ac}', '\u{5af}', '\u{5c4}', '\u{610}', '\u{611}',
    '\u{612}', '\u{613}', '\u{614}', '\u{615}', '\u{616}', '\u{617}', '\u{657}', '\u{658}',
    '\u{659}', '\u{65a}', '\u{65b}', '\u{65d}', '\u{65e}', '\u{6d6}', '\u{6d7}', '\u{6d8}',
    '\u{6d9}', '\u{6da}', '\u{6db}', '\u{6dc}', '\u{6df}', '\u{6e0}', '\u{6e1}', '\u{6e2}',
    '\u{6e4}', '\u{6e7}', '\u{6e8}', '\u{6eb}', '\u{6ec}', '\u{730}', '\u{732}', '\u{733}',
    '\u{735}', '\u{736}', '\u{73a}', '\u{73d}', '\u{73f}', '\u{740}', '\u{741}', '\u{743}',
    '\u{745}', '\u{747}', '\u{749}', '\u{74a}', '\u{7eb}', '\u{7ec}', '\u{7ed}', '\u{7ee}',
    '\u{7ef}', '\u{7f0}', '\u{7f1}', '\u{7f3}', '\u{816}', '\u{817}', '\u{818}', '\u{819}',
    '\u{81b}', '\u{81c}', '\u{81d}', '\u{81e}', '\u{81f}', '\u{820}', '\u{821}', '\u{822}',
    '\u{823}', '\u{825}', '\u{826}', '\u{827}', '\u{829}', '\u{82a}', '\u{82b}', '\u{82c}',
    '\u{82d}', '\u{951}', '\u{953}', '\u{954}', '\u{f82}', '\u{f83}', '\u{f86}', '\u{f87}',
    '\u{135d}', '\u{135e}', '\u{135f}', '\u{17dd}', '\u{193a}', '\u{1a17}', '\u{1a75}', '\u{1a76}',
    '\u{1a77}', '\u{1a78}', '\u{1a79}', '\u{1a7a}', '\u{1a7b}', '\u{1a7c}', '\u{1b6b}', '\u{1b6d}',
    '\u{1b6e}', '\u{1b6f}', '\u{1b70}', '\u{1b71}', '\u{1b72}', '\u{1b73}', '\u{1cd0}', '\u{1cd1}',
    '\u{1cd2}', '\u{1cda}', '\u{1cdb}', '\u{1ce0}', '\u{1dc0}', '\u{1dc1}', '\u{1dc3}', '\u{1dc4}',
    '\u{1dc5}', '\u{1dc6}', '\u{1dc7}', '\u{1dc8}', '\u{1dc9}', '\u{1dcb}', '\u{1dcc}', '\u{1dd1}',
    '\u{1dd2}', '\u{1dd3}', '\u{1dd4}', '\u{1dd5}', '\u{1dd6}', '\u{1dd7}', '\u{1dd8}', '\u{1dd9}',
    '\u{1dda}', '\u{1ddb}', '\u{1ddc}', '\u{1ddd}', '\u{1dde}', '\u{1ddf}', '\u{1de0}', '\u{1de1}',
    '\u{1de2}', '\u{1de3}', '\u{1de4}', '\u{1de5}', '\u{1de6}', '\u{1dfe}', '\u{20d0}', '\u{20d1}',
    '\u{20d4}', '\u{20d5}', '\u{20d6}', '\u{20d7}', '\u{20db}', '\u{20dc}', '\u{20e1}', '\u{20e7}',
    '\u{20e9}', '\u{20f0}', '\u{2cef}', '\u{2cf0}', '\u{2cf1}', '\u{2de0}', '\u{2de1}', '\u{2de2}',
    '\u{2de3}', '\u{2de4}', '\u{2de5}', '\u{2de6}', '\u{2de7}', '\u{2de8}', '\u{2de9}', '\u{2dea}',
    '\u{2deb}', '\u{2dec}', '\u{2ded}', '\u{2dee}', '\u{2def}', '\u{2df0}', '\u{2df1}', '\u{2df2}',
    '\u{2df3}', '\u{2df4}', '\u{2df5}', '\u{2df6}', '\u{2df7}', '\u{2df8}', '\u{2df9}', '\u{2dfa}',
    '\u{2dfb}', '\u{2dfc}', '\u{2dfd}', '\u{2dfe}', '\u{2dff}', '\u{a66f}', '\u{a67c}', '\u{a67d}',
    '\u{a6f0}', '\u{a6f1}', '\u{a8e0}', '\u{a8e1}', '\u{a8e2}', '\u{a8e3}', '\u{a8e4}', '\u{a8e5}',
    '\u{a8e6}', '\u{a8e7}', '\u{a8e8}', '\u{a8e9}', '\u{a8ea}', '\u{a8eb}', '\u{a8ec}', '\u{a8ed}',
    '\u{a8ee}', '\u{a8ef}', '\u{a8f0}', '\u{a8f1}', '\u{aab0}', '\u{aab2}', '\u{aab3}', '\u{aab7}',
    '\u{aab8}', '\u{aabe}', '\u{aabf}', '\u{aac1}', '\u{fe20}', '\u{fe21}', '\u{fe22}', '\u{fe23}',
    '\u{fe24}', '\u{fe25}', '\u{fe26}', '\u{10a0f}', '\u{10a38}', '\u{1d185}', '\u{1d186}',
    '\u{1d187}', '\u{1d188}', '\u{1d189}', '\u{1d1aa}', '\u{1d1ab}', '\u{1d1ac}', '\u{1d1ad}',
    '\u{1d242}', '\u{1d243}',
];

/// 置ける画像の最大の大きさ (セル)
pub const MAX_CELLS: u16 = DIACRITICS.len() as u16;

/// kitty 画像プロトコルを使える端末か。`tmux` は tmux の中で外側の端末が対応している場合
pub fn supported() -> Option<bool> {
    let term = env::var("TERM").unwrap_or_default();
    let in_tmux = term.starts_with("tmux") || term.starts_with("screen");
    if in_tmux && env::var_os("TMUX").is_some() {
        let outer = tmux(&["display-message", "-p", "#{client_termname}"])?;
        if !is_kitty_term(&outer) {
            return None;
        }
        // tmux は画像のエスケープ列を素通しにしないと外側に送らない。この画面 (pane) だけで有効にする
        // 何も出なければ pane には設定がなく、全体の設定 (既定は off) が使われている
        // 終了時に戻すので、どの pane をどう変えたかを覚えておく (サイズ変更で何度も呼ばれても最初の値を残す)
        let pane = env::var("TMUX_PANE").ok().filter(|p| !p.is_empty())?;
        let v = tmux(&["show", "-pv", "-t", &pane, "allow-passthrough"]).unwrap_or_default();
        if v != "on" && v != "all" {
            tmux(&["set", "-p", "-t", &pane, "allow-passthrough", "on"])?;
            if let Ok(mut c) = CHANGED.lock() {
                c.get_or_insert((pane, v));
            }
        }
        return Some(true);
    }
    // TERM_PROGRAM は ghostty から起動した別の端末にも引き継がれるので TERM も見る
    let ghostty = env::var("TERM_PROGRAM").is_ok_and(|p| p == "ghostty") && term.starts_with("xterm");
    (is_kitty_term(&term) || ghostty).then_some(false)
}

/// yb-tube が allow-passthrough を変えた pane と、変える前の値 (空なら pane には設定がなかった)
static CHANGED: Mutex<Option<(String, String)>> = Mutex::new(None);

/// 変えた allow-passthrough を元に戻す (終了時)。
/// 残しておくと、同じ pane で後から動かした別のプログラムも、tmux を素通りして端末に命令を送れてしまう
pub fn restore_passthrough() {
    let Some((pane, old)) = CHANGED.lock().ok().and_then(|mut c| c.take()) else { return };
    if old.is_empty() {
        tmux(&["set", "-pu", "-t", &pane, "allow-passthrough"]);
    } else {
        tmux(&["set", "-p", "-t", &pane, "allow-passthrough", &old]);
    }
}

fn is_kitty_term(term: &str) -> bool {
    matches!(term.trim(), "xterm-ghostty" | "xterm-kitty")
}

/// tmux に聞く。失敗したら None
fn tmux(args: &[&str]) -> Option<String> {
    let o = Command::new("tmux").args(args).stdin(Stdio::null()).stderr(Stdio::null()).output().ok()?;
    o.status.success().then(|| String::from_utf8_lossy(&o.stdout).trim().to_string())
}

/// chafa の `-f kitty` の出力から、画像の大きさとデータを取り出す
pub fn parse_chafa(out: &str) -> Option<Image> {
    let mut parts = out.split("\x1b_G").skip(1).map(|p| p.split("\x1b\\").next().unwrap_or(""));
    let header = parts.next()?;
    let (keys, first) = header.split_once(';').unwrap_or((header, ""));
    let get = |k: &str| keys.split(',').find_map(|kv| kv.strip_prefix(k)?.strip_prefix('=')?.parse().ok());
    if keys.split(',').any(|kv| kv == "f=100") {
        return None; // RGBA 以外は想定していない
    }
    let (w, h): (u32, u32) = (get("s")?, get("v")?);
    let mut data = first.to_string();
    for p in parts {
        data.push_str(p.split_once(';').map_or("", |(_, d)| d));
    }
    let rgba = B64.decode(data).ok()?;
    if w == 0 || h == 0 || rgba.len() != w as usize * h as usize * 4 {
        return None;
    }
    // サムネに透明な部分はないので、アルファを落として RGB の PNG にする
    let rgb: Vec<u8> = rgba.chunks_exact(4).flat_map(|p| [p[0], p[1], p[2]]).collect();
    Some(Image { data: B64.encode(to_png(&rgb, w, h)?) })
}

fn to_png(rgb: &[u8], w: u32, h: u32) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(rgb.len() / 2);
    let mut enc = png::Encoder::new(&mut out, w, h);
    enc.set_color(png::ColorType::Rgb);
    enc.set_depth(png::BitDepth::Eight);
    enc.set_compression(png::Compression::Fast);
    let mut writer = enc.write_header().ok()?;
    writer.write_image_data(rgb).ok()?;
    writer.finish().ok()?;
    Some(out)
}

/// 端末に送る形にする (tmux の中なら素通しの包みに入れる)
fn wrap(seq: &str, tmux: bool) -> String {
    if tmux {
        format!("\x1bPtmux;{}\x1b\\", seq.replace('\x1b', "\x1b\x1b"))
    } else {
        seq.to_string()
    }
}

/// 画像を番号 `id` で送るエスケープ列。表示はしない (U=1: プレースホルダの場所に出す)。
/// `cols` x `rows` セルに縦横比を保って収まる
pub fn transmit(img: &Image, id: u8, cols: u16, rows: u16, tmux: bool) -> String {
    let mut out = String::new();
    let chunks: Vec<&str> = img
        .data
        .as_bytes()
        .chunks(4096)
        .map(|c| std::str::from_utf8(c).unwrap_or(""))
        .collect();
    for (i, c) in chunks.iter().enumerate() {
        let more = u8::from(i + 1 < chunks.len());
        let seq = if i == 0 {
            format!(
                "\x1b_Ga=T,U=1,q=2,f=100,i={id},c={cols},r={rows},m={more};{c}\x1b\\"
            )
        } else {
            format!("\x1b_Gm={more};{c}\x1b\\")
        };
        out.push_str(&wrap(&seq, tmux));
    }
    out
}

/// 送った画像をすべて端末から消す (メモリを空ける)
pub fn delete_all(tmux: bool) -> String {
    wrap("\x1b_Ga=d,d=A,q=2\x1b\\", tmux)
}

/// 画像の `row` 行 `col` 列目に置く文字
pub fn cell(row: u16, col: u16) -> String {
    let d = |i: u16| DIACRITICS[(i as usize).min(DIACRITICS.len() - 1)];
    format!("{PLACEHOLDER}{}{}", d(row), d(col))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse() {
        // 2x1 の赤と青 (RGBA 8 バイト) を2つに分けて送ってくる
        let px = B64.encode([255, 0, 0, 255, 0, 0, 255, 255]);
        let (a, b) = px.split_at(4);
        let out = format!("\x1b_Ga=T,f=32,s=2,v=1,c=4,r=1,m=1,q=2\x1b\\\x1b_Gm=1;{a}\x1b\\\x1b_Gm=1;{b}\x1b\\\x1b_Gm=0\x1b\\\n");
        let img = parse_chafa(&out).unwrap();
        let png = B64.decode(&img.data).unwrap();
        assert_eq!(&png[1..4], b"PNG");
        let mut r = png::Decoder::new(std::io::Cursor::new(png)).read_info().unwrap();
        let mut buf = vec![0; r.output_buffer_size().unwrap()];
        r.next_frame(&mut buf).unwrap();
        assert_eq!(&buf[..6], &[255, 0, 0, 0, 0, 255]);
        assert!(parse_chafa("").is_none());
        // 大きさとデータが合わなければ捨てる
        assert!(parse_chafa(&out.replace("s=2", "s=3")).is_none());
    }

    #[test]
    fn tmux_wrap() {
        assert_eq!(wrap("\x1b_Gx\x1b\\", true), "\x1bPtmux;\x1b\x1b_Gx\x1b\x1b\\\x1b\\");
        assert_eq!(cell(0, 1), "\u{10EEEE}\u{305}\u{30d}");
    }
}
