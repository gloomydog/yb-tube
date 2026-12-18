//! bilibili。検索も再生 URL も JSON API から直接取る (yt-dlp は失敗時だけ)。

use std::{fs, time::Duration};

use serde_json::Value;

use crate::{
    fetch::{curl, make_private_dir, parse_duration, private_dir, private_mode, runtime_dir},
    Stream, Video,
};

/// API も動画サーバーも、ブラウザ以外の User-Agent と Referer なしの要求を拒否する
pub const UA: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/140.0.0.0 Safari/537.36";
pub const REFERER: &str = "https://www.bilibili.com/";
const API: &str = "https://api.bilibili.com/x";

pub fn is_bvid(s: &str) -> bool {
    s.len() == 12 && s.starts_with("BV") && s.bytes().all(|b| b.is_ascii_alphanumeric())
}

/// `/en/video/…` のような言語付きパスを `/video/…` に直す。bilibili 以外はそのまま。
/// yt-dlp も言語付きパスを認識しないので、yt-dlp に渡す前にも使う
pub fn normalize_url(url: &str) -> String {
    let split = url.split_once("://").and_then(|(scheme, rest)| {
        let (host, path) = rest.split_once('/')?;
        matches!(host, "www.bilibili.com" | "m.bilibili.com" | "bilibili.com").then_some((scheme, host, path))
    });
    let Some((scheme, host, path)) = split else { return url.to_string() };
    match path.split_once('/') {
        Some((lang, rest))
            if rest.starts_with("video/")
                && (2..=5).contains(&lang.len())
                && lang.bytes().all(|b| b.is_ascii_alphabetic() || b == b'-') =>
        {
            format!("{scheme}://{host}/{rest}")
        }
        _ => url.to_string(),
    }
}

/// 動画 URL から BV 番号を取り出す (2番目以降のパート指定は yt-dlp に任せる)
pub fn video_id(url: &str) -> Option<String> {
    let url = normalize_url(url);
    let rest = url.split_once("://")?.1;
    let (host, path) = rest.split_once('/')?;
    if !matches!(host, "www.bilibili.com" | "m.bilibili.com" | "bilibili.com") {
        return None;
    }
    let (path, query) = path.split_once('?').unwrap_or((path, ""));
    if query.split('&').any(|q| q.strip_prefix("p=").is_some_and(|p| p != "1")) {
        return None;
    }
    let id = path.strip_prefix("video/")?.split(['/', '#']).next()?;
    is_bvid(id).then(|| id.to_string())
}

fn get(path: &str, params: &[String], cookie: &str) -> Option<Value> {
    let (url, cookie) = (format!("{API}/{path}"), format!("buvid3={cookie}"));
    let mut args = vec!["-G", "-A", UA, "-e", REFERER, "-b", &cookie];
    for p in params {
        args.extend(["--data-urlencode", p]);
    }
    args.push(&url);
    let mut v = curl(&args, None)?;
    (v["code"] == 0).then(|| v["data"].take())
}

/// 匿名の訪問者 ID。長く使うと検索履歴をひも付けられるので、1日かログアウトで捨てる。
/// `renew` ですぐ取り直す
fn visitor_id(renew: bool) -> Option<String> {
    let valid = |s: &str| {
        !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    };
    let dir = if private_mode() { private_dir() } else { runtime_dir() };
    let file = dir.join("buvid3");
    let fresh = fs::metadata(&file)
        .and_then(|m| m.modified())
        .is_ok_and(|t| t.elapsed().is_ok_and(|a| a < Duration::from_secs(24 * 3600)));
    if fresh && !renew {
        if let Some(s) = fs::read_to_string(&file).ok().filter(|s| valid(s)) {
            return Some(s);
        }
    }
    let v = curl(&["-A", UA, &format!("{API}/frontend/finger/spi")], None)?;
    let id = v.pointer("/data/b_3")?.as_str().filter(|s| valid(s))?.to_string();
    if make_private_dir(&dir).is_ok() {
        let _ = fs::write(&file, &id);
    }
    Some(id)
}

/// ID が古くて拒否されたときは、取り直して1回だけやり直す
fn api(path: &str, params: &[String]) -> Option<Value> {
    visitor_id(false)
        .and_then(|c| get(path, params, &c))
        .or_else(|| visitor_id(true).and_then(|c| get(path, params, &c)))
}

pub fn search(query: &str, page: usize, size: usize) -> Option<Vec<Video>> {
    let data = api(
        "web-interface/search/type",
        &[
            "search_type=video".into(),
            format!("keyword={query}"),
            format!("page={page}"),
            format!("page_size={size}"),
        ],
    )?;
    // 0件のときは result 自体が無い
    let items = data.get("result").and_then(Value::as_array);
    Some(items.into_iter().flatten().filter_map(parse_item).collect())
}

fn parse_item(v: &Value) -> Option<Video> {
    let s = |k: &str| v.get(k).and_then(Value::as_str);
    Some(Video {
        id: s("bvid").filter(|b| is_bvid(b))?.to_string(),
        title: clean(s("title")?),
        channel: clean(s("author").unwrap_or_default()),
        duration: s("duration").and_then(parse_duration),
        views: v.get("play").and_then(Value::as_u64),
        live: false,
        thumb: s("pic").and_then(thumb_url),
    })
}

/// URL で指定された1本
pub fn video(id: &str) -> Option<Video> {
    let v = api("web-interface/view", &[format!("bvid={id}")])?;
    let s = |p: &str| v.pointer(p).and_then(Value::as_str);
    Some(Video {
        id: id.to_string(),
        title: s("/title")?.to_string(),
        channel: s("/owner/name").unwrap_or_default().to_string(),
        duration: v.get("duration").and_then(Value::as_f64),
        views: v.pointer("/stat/view").and_then(Value::as_u64),
        live: false,
        thumb: s("/pic").and_then(thumb_url),
    })
}

/// 検索語の強調タグを外し、文字参照を戻す
fn clean(s: &str) -> String {
    let mut s = s.replace("</em>", "");
    while let Some(a) = s.find("<em") {
        let Some(len) = s[a..].find('>') else { break };
        s.replace_range(a..=a + len, "");
    }
    unescape(&s)
}

/// `&amp;` `&#39;` `&#x27;` などの文字参照を戻す
fn unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(a) = rest.find('&') {
        out.push_str(&rest[..a]);
        rest = &rest[a..];
        let hit = rest.find(';').and_then(|end| {
            let c = match &rest[1..end] {
                "amp" => '&',
                "lt" => '<',
                "gt" => '>',
                "quot" => '"',
                "apos" => '\'',
                "nbsp" => ' ',
                e => {
                    let n = e.strip_prefix('#')?;
                    let code = match n.strip_prefix(['x', 'X']) {
                        Some(h) => u32::from_str_radix(h, 16).ok()?,
                        None => n.parse().ok()?,
                    };
                    char::from_u32(code).filter(|c| !c.is_control())?
                }
            };
            Some((c, end + 1))
        });
        let (c, len) = hit.unwrap_or(('&', 1));
        out.push(c);
        rest = &rest[len..];
    }
    out + rest
}

/// 画像 URL を https に揃える。curl の設定に書くので、想定外の文字や別サイトは弾く
fn thumb_url(pic: &str) -> Option<String> {
    let rest = pic.split_once("//")?.1;
    let host = rest.split('/').next()?;
    let ok = host.ends_with(".hdslb.com")
        && rest.bytes().all(|b| b.is_ascii_alphanumeric() || b"/._-".contains(&b));
    ok.then(|| format!("https://{rest}"))
}

/// mpv に直接渡せる映像と音声の URL を取る
pub fn stream(id: &str, quality: u32) -> Option<Stream> {
    let pages = api("player/pagelist", &[format!("bvid={id}")])?;
    let cid = pages.pointer("/0/cid")?.as_u64()?;
    let data = api(
        "player/playurl",
        &[
            format!("bvid={id}"),
            format!("cid={cid}"),
            "qn=80".into(),
            "fnval=4048".into(),
            "fourk=1".into(),
            "try_look=1".into(), // 未ログインで 480p を超える画質 (yt-dlp も付けている)
        ],
    )?;
    pick_stream(data.get("dash")?, quality)
}

fn pick_stream(dash: &Value, quality: u32) -> Option<Stream> {
    let num = |s: &Value, k: &str| s.get(k).and_then(Value::as_u64).unwrap_or(0);
    // 配信元は複数返り、順番は毎回変わる。akamaized.net は終端のない Range 要求 (mpv が使う形) を
    // 403 で拒否するので、他があればそちらを使う
    let url = |s: &Value| {
        let backup = s.get("backupUrl").and_then(Value::as_array);
        // mpv の引数になるので、URL 以外 (オプションに化ける文字列など) は受け付けない
        let all: Vec<&str> = s
            .get("baseUrl")
            .into_iter()
            .chain(backup.into_iter().flatten())
            .filter_map(Value::as_str)
            .filter(|u| u.starts_with("https://"))
            .collect();
        // ポートを書いた URL (:4483 などの PCDN) は sandbox で繋げないことがあるので後回し
        let plain = |u: &&&str| {
            let host = u["https://".len()..].split('/').next().unwrap_or("");
            !host.contains(':') && !u.contains(".akamaized.net/")
        };
        let good = all.iter().find(plain).or_else(|| all.iter().find(|u| !u.contains(".akamaized.net/")));
        good.or(all.first()).map(|u| u.to_string())
    };
    // 画質番号の上限。縦長動画もあるので高さでは比べない
    let max = match quality {
        0..=360 => 16,
        361..=480 => 32,
        481..=720 => 74,
        _ => 116,
    };
    let videos = dash.get("video")?.as_array()?;
    let best = videos
        .iter()
        .map(|s| num(s, "id"))
        .filter(|&q| q <= max)
        .max()
        .or_else(|| videos.iter().map(|s| num(s, "id")).min())?;
    // 同じ画質なら、どの GPU でもデコードできる H.264 (7) を優先
    let video =
        videos.iter().filter(|s| num(s, "id") == best).min_by_key(|s| num(s, "codecid"))?;
    let audio = dash
        .get("audio")
        .and_then(Value::as_array)
        .and_then(|a| a.iter().max_by_key(|s| num(s, "bandwidth")))
        .and_then(url);
    Some(Stream { video: url(video)?, audio })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn item() {
        let v = parse_item(&json!({"bvid": "BV1XhyNzaEiR", "duration": "4:3", "play": 5, "author": "a",
            "title": "<em class=\"keyword\">初音</em> &amp; b", "pic": "//i2.hdslb.com/bfs/a.jpg"}))
        .unwrap();
        assert_eq!((v.title.as_str(), v.duration), ("初音 & b", Some(243.0)));
        assert_eq!(v.thumb.as_deref(), Some("https://i2.hdslb.com/bfs/a.jpg"));
        assert_eq!(clean("39&#x27;s &#39;a&#39; R&B; &amp;lt; &"), "39's 'a' R&B; &lt; &");
        assert_eq!(thumb_url("//evil.com/a.jpg"), None);
        assert_eq!(thumb_url("//i2.hdslb.com/a\"\n.jpg"), None);
    }

    #[test]
    fn urls() {
        let id = Some("BV1XhyNzaEiR".to_string());
        assert_eq!(video_id("https://www.bilibili.com/video/BV1XhyNzaEiR/?spm=1"), id);
        assert_eq!(video_id("https://www.bilibili.com/video/BV1XhyNzaEiR?p=1"), id);
        assert_eq!(video_id("https://www.bilibili.com/video/BV1XhyNzaEiR?p=2"), None);
        assert_eq!(video_id("https://space.bilibili.com/123"), None);
        assert_eq!(video_id("https://www.bilibili.com/en/video/BV1XhyNzaEiR/"), id);
        assert_eq!(
            normalize_url("https://www.bilibili.com/en/video/BV1XhyNzaEiR?p=2"),
            "https://www.bilibili.com/video/BV1XhyNzaEiR?p=2"
        );
        assert_eq!(normalize_url("https://www.youtube.com/en/video/x"), "https://www.youtube.com/en/video/x");
    }

    #[test]
    fn streams() {
        let d = json!({"video": [
            {"id": 80, "codecid": 7, "baseUrl": "https://1080"}, {"id": 64, "codecid": 12, "baseUrl": "https://hevc"},
            {"id": 64, "codecid": 7, "baseUrl": "https://avc"}],
            "audio": [{"bandwidth": 1, "baseUrl": "https://lo"}, {"bandwidth": 2, "baseUrl": "https://a.akamaized.net/x", "backupUrl": ["--script=evil", "https://hi"]}]});
        let s = pick_stream(&d, 720).unwrap();
        assert_eq!((s.video.as_str(), s.audio.as_deref()), ("https://avc", Some("https://hi")));
        assert_eq!(pick_stream(&d, 1080).unwrap().video, "https://1080");
        assert_eq!(pick_stream(&d, 360).unwrap().video, "https://avc");
        let p = json!({"video": [{"id": 64, "codecid": 7, "baseUrl": "https://x.mcdn.bilivideo.cn:4483/v",
            "backupUrl": ["https://upos.bilivideo.com/v"]}]});
        assert_eq!(pick_stream(&p, 720).unwrap().video, "https://upos.bilivideo.com/v");
    }
}
