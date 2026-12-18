//! Landlock による sandbox。起動直後に yb-tube 自身にかけ、そこから起動する mpv・yt-dlp・chafa・ffmpeg にも引き継がせる。
//! 動画やサムネを解析する部品が乗っ取られても、読めるのは動かすのに要る場所だけ、
//! 書けるのは yb-tube の置き場所と保存先だけ、繋げるのは決まったポートだけにする。
//! `YBTUBE_SANDBOX=0` で切れる (`sandbox-off` 機能付きのビルドは既定で切れていて、`YBTUBE_SANDBOX=1` で入る)。カーネルが対応していなければ、できる範囲でかける (何もできなければ何もしない)。

use std::{
    env, fs,
    path::{Path, PathBuf},
    sync::OnceLock,
};

use landlock::{
    path_beneath_rules, Access, AccessFs, AccessNet, NetPort, Ruleset, RulesetAttr, RulesetCreatedAttr,
    RulesetStatus, ABI,
};

use crate::{download, fetch, lang::t};

/// 結果
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Status {
    /// `YBTUBE_SANDBOX=0` で切ってある
    Off,
    /// カーネルが Landlock に対応していない
    Unsupported,
    /// 古いカーネルなので一部だけ (ポートの制限がない、など)
    Partial,
    Full,
}

/// 保存先として書ける場所 (sandbox がかかっていなければ空)
static DOWNLOAD_ROOTS: OnceLock<Vec<PathBuf>> = OnceLock::new();

fn home() -> Option<PathBuf> {
    env::var_os("HOME").map(PathBuf::from).filter(|h| h.is_absolute())
}

fn xdg(var: &str, fallback: &str) -> Option<PathBuf> {
    env::var_os(var).map(PathBuf::from).filter(|p| p.is_absolute()).or_else(|| Some(home()?.join(fallback)))
}

/// xdg-user-dirs の音楽・動画・ダウンロードのフォルダと、いつもの名前のフォルダ
fn media_dirs() -> Vec<PathBuf> {
    let Some(home) = home() else { return vec![] };
    let conf = xdg("XDG_CONFIG_HOME", ".config").unwrap_or_else(|| home.join(".config"));
    let user_dirs = fs::read_to_string(conf.join("user-dirs.dirs")).unwrap_or_default();
    let from_conf = user_dirs.lines().filter_map(|l| {
        let (k, v) = l.trim().split_once('=')?;
        matches!(k, "XDG_DOWNLOAD_DIR" | "XDG_MUSIC_DIR" | "XDG_VIDEOS_DIR")
            .then(|| download::expand(v.trim().trim_matches('"')))
    });
    from_conf
        .chain(["Downloads", "Music", "Videos"].map(|d| home.join(d)))
        // 家のフォルダそのもの (設定でそうなっていることがある) は広すぎるので除く
        .filter(|d| d.is_absolute() && Some(d) != Some(&home))
        .collect()
}

/// 保存先に選べるか (sandbox がかかっていなければ何でもよい)
pub fn download_allowed(dir: &Path) -> Result<(), String> {
    let Some(roots) = DOWNLOAD_ROOTS.get() else { return Ok(()) };
    if roots.iter().any(|r| dir.starts_with(r)) {
        return Ok(());
    }
    let list: Vec<String> = roots.iter().map(|r| download::display(r)).collect();
    Err(format!(
        "{}: {}  ({})",
        t("sandbox 中に保存先にできるのはこの中だけです", "While sandboxed, downloads can only go under"),
        list.join(", "),
        t("YBTUBE_SANDBOX=0 で起動すると外せます", "start with YBTUBE_SANDBOX=0 to lift this")
    ))
}

/// 環境変数のプロキシのポート (http://127.0.0.1:7890 なら 7890)
fn proxy_ports() -> Vec<u16> {
    ["https_proxy", "HTTPS_PROXY", "http_proxy", "HTTP_PROXY", "all_proxy", "ALL_PROXY"]
        .iter()
        .filter_map(|k| env::var(k).ok())
        .filter_map(|v| {
            let rest = v.split_once("://").map_or(v.as_str(), |(_, r)| r);
            let host = rest.split('/').next()?;
            host.rsplit_once(':')?.1.parse().ok()
        })
        .collect()
}

/// 起動直後、スレッドを作る前に呼ぶ (Landlock はかけたスレッドと、その後に作る子にだけ効く)
pub fn apply() -> Status {
    // `sandbox-off` 機能付きでビルドしたものは既定で切る (`YBTUBE_SANDBOX=1` で入れられる)
    let on = match env::var("YBTUBE_SANDBOX").as_deref() {
        Ok("0") => false,
        Ok("1") => true,
        _ => !cfg!(feature = "sandbox-off"),
    };
    if !on {
        return Status::Off;
    }
    let Some(home) = home() else { return Status::Unsupported };
    let cache = xdg("XDG_CACHE_HOME", ".cache").unwrap_or_else(|| home.join(".cache"));
    let config = xdg("XDG_CONFIG_HOME", ".config").unwrap_or_else(|| home.join(".config"));
    let data = xdg("XDG_DATA_HOME", ".local/share").unwrap_or_else(|| home.join(".local/share"));
    let state = xdg("XDG_STATE_HOME", ".local/state").unwrap_or_else(|| home.join(".local/state"));

    // yb-tube の置き場所と今の保存先は、無ければ作っておく (存在しない場所には決まりを付けられない)
    let runtime = fetch::runtime_dir();
    let _ = fetch::make_private_dir(&runtime);
    let ours = [cache.join("yb-tube"), cache.join("yt-dlp"), config.join("yb-tube")];
    for d in &ours {
        let _ = fs::create_dir_all(d);
    }
    let current = download::dir();
    let _ = fs::create_dir_all(&current);
    // 一時ファイルも yb-tube の場所に置かせる (共有の /tmp を開けずに済む)
    let tmp = runtime.join("tmp");
    if fetch::make_private_dir(&tmp).is_ok() {
        env::set_var("TMPDIR", &tmp);
    }

    // 読む (と実行する) だけ
    let mut read: Vec<PathBuf> = [
        "/usr", "/etc", "/opt", "/bin", "/sbin", "/lib", "/lib64", "/proc", "/sys", "/run",
        "/var/cache/fontconfig", "/var/lib/flatpak/exports",
    ]
    .map(PathBuf::from)
    .into();
    read.extend(
        [
            config.join("mpv"),                // mpv の設定とスクリプト
            config.join("yt-dlp"),             // yt-dlp の設定
            config.join("yt-dlp.conf"),
            home.join("yt-dlp.conf"),
            home.join(".yt-dlp"),
            config.join("fontconfig"),         // 字幕などのフォント
            data.join("fonts"),
            home.join(".fonts"),
            data.join("vulkan"),               // GPU
            config.join("pulse"),              // 音
            home.join(".asoundrc"),
            home.join(".terminfo"),
            config.join("user-dirs.dirs"),
            home.join(".local/lib"),           // pip --user で入れた yt-dlp など
        ],
    );
    // PATH にある家の中のフォルダ (~/.local/bin など)。家そのものや、家を含む場所は開けない
    if let Some(path) = env::var_os("PATH") {
        read.extend(env::split_paths(&path).filter(|p| p.is_absolute() && !home.starts_with(p)));
    }

    // 読み書きする
    let mut write: Vec<PathBuf> = vec!["/dev".into(), runtime];
    write.extend(ours);
    write.extend(
        [
            "fontconfig", "mesa_shader_cache", "mesa_shader_cache_db", "radv_builtin_shaders", "nvidia",
            "mpv", "deno",
        ]
        .map(|d| cache.join(d)),
    );
    write.extend([state.join("mpv"), home.join(".nv")]);
    // 保存先: 今のフォルダと、音楽・動画・ダウンロードのフォルダ
    let mut roots = vec![current];
    for d in media_dirs() {
        if d.is_dir() && !roots.contains(&d) {
            roots.push(d);
        }
    }
    write.extend(roots.iter().cloned());

    let fs_abi = ABI::V5;
    let ruleset = Ruleset::default()
        .handle_access(AccessFs::from_all(fs_abi))
        .and_then(|r| r.handle_access(AccessNet::ConnectTcp | AccessNet::BindTcp))
        .and_then(|r| r.create())
        // 存在しない場所は飛ばされる
        .and_then(|r| r.add_rules(path_beneath_rules(&read, AccessFs::from_read(fs_abi))))
        .and_then(|r| r.add_rules(path_beneath_rules(&write, AccessFs::from_all(fs_abi))));
    // 繋げるのは HTTPS / HTTP と DNS (長い応答は TCP で来る)、プロキシと、指定されたポートだけ。待ち受けはしない
    let extra = env::var("YBTUBE_SANDBOX_PORTS").unwrap_or_default();
    let ports: Vec<u16> = [443, 80, 53]
        .into_iter()
        .chain(proxy_ports())
        .chain(extra.split(',').filter_map(|p| p.trim().parse().ok()))
        .collect();
    let ruleset = ports.into_iter().fold(ruleset, |r, p| {
        r.and_then(|r| r.add_rule(NetPort::new(p, AccessNet::ConnectTcp)))
    });
    let status = match ruleset.and_then(|r| r.restrict_self()) {
        Ok(s) => s,
        Err(_) => return Status::Unsupported,
    };
    match status.ruleset {
        RulesetStatus::NotEnforced => Status::Unsupported,
        RulesetStatus::PartiallyEnforced => {
            let _ = DOWNLOAD_ROOTS.set(roots);
            Status::Partial
        }
        RulesetStatus::FullyEnforced => {
            let _ = DOWNLOAD_ROOTS.set(roots);
            Status::Full
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proxy() {
        env::set_var("https_proxy", "http://127.0.0.1:7890/");
        assert!(proxy_ports().contains(&7890));
        env::remove_var("https_proxy");
    }
}
