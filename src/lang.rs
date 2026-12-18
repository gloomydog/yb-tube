//! 画面の言語 (日本語 / 英語)。

use std::{
    env, fs,
    path::PathBuf,
    sync::atomic::{AtomicBool, Ordering},
};

static ENGLISH: AtomicBool = AtomicBool::new(false);

pub fn english() -> bool {
    ENGLISH.load(Ordering::Relaxed)
}

/// 今の言語のほうの文言を返す
pub fn t(ja: &'static str, en: &'static str) -> &'static str {
    if english() { en } else { ja }
}

/// 前回選んだ言語を覚えておくファイル
fn file() -> Option<PathBuf> {
    env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
        .map(|d| d.join("yb-tube/lang"))
}

/// `YBTUBE_LANG=ja/en` > 前回の選択 > 日本語
pub fn init() {
    let lang = env::var("YBTUBE_LANG")
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| fs::read_to_string(file()?).ok());
    let en = lang.is_some_and(|s| s.trim().to_ascii_lowercase().starts_with("en"));
    ENGLISH.store(en, Ordering::Relaxed);
}

/// 切り替える。`save` なら次回の起動でも使う
pub fn toggle(save: bool) {
    let en = !english();
    ENGLISH.store(en, Ordering::Relaxed);
    if let Some(f) = file().filter(|_| save) {
        let _ = f.parent().map(fs::create_dir_all);
        let _ = fs::write(f, if en { "en\n" } else { "ja\n" });
    }
}
