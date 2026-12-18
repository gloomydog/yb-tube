# yb-tube

Rust-based lightweight YouTube/bilibili TUI for Linux
- `curl` for searches
- `chafa` for thumbnails
- `mpv` for plays
- `yt-dlp` for download videos as mp3 or mp4.
  
## Setup (Arch)

Install the tools yb-tube uses (chafa for thumbnails and wl-clipboard for `y`, copy URL, are optional):

```sh
sudo pacman -S yt-dlp mpv ffmpeg curl chafa wl-clipboard
```

Then either download the prebuilt binary (x86_64 Linux) from [Releases](https://github.com/gloomydog/yb-tube/releases):

```sh
tar xzf yb-tube-v0.1.1-x86_64-linux.tar.gz
install -Dm755 yb-tube-v0.1.1-x86_64-linux/yb-tube ~/.local/bin/yb-tube
```

or build it yourself (needs Rust: `sudo pacman -S rust`):

```sh
git clone https://github.com/gloomydog/yb-tube && cd yb-tube
cargo install --path .        # installs into ~/.cargo/bin/yb-tube
```

Settings and cache from the old name (`~/.config/ytui`, `~/.cache/ytui`) are moved to the new folders on first start.

## Usage

```sh
yb-tube                 # start, then type a query
yb-tube lofi hip hop    # search straight away
yb-tube https://www.youtube.com/playlist?list=...   # URLs, playlists and channels work too
```

| Key | Action |
|---|---|
| `/` `i` | Type a query (Enter searches, Esc goes back, C-u clears) |
| In text boxes | `←` `→` move the cursor, `Home` `End` (or C-a C-e) jump to the start / end, C-`←` C-`→` move by word, `Delete` deletes, C-u / C-k delete before / after the cursor, C-w deletes a word. The same keys work in the search, folder and file-name boxes |
| `Tab` | Switch between YouTube and bilibili (repeats the current search) |
| `j` `k` / `↑` `↓` / `g` `G` | Move |
| `Enter` | Play the video in an mpv window |
| `a` | Play audio only (in the background) |
| `d` | Download: `m` for mp3 (audio) or `v` for mp4 (video, up to the quality cap), then edit the file name (the title is filled in; Enter keeps it). Runs in the background; progress shows at the bottom right |
| `D` | Set the download folder (also `o` on the format prompt). Tab completes folder names, an empty entry restores the default, and a folder that doesn't exist is created. Remembered for next time (except in private mode) |
| `t` | Play inside the terminal (pauses the TUI; `q` in mpv returns to it) |
| `Space` | Pause / resume |
| `←` `→` / `h` `l` | Seek ±10 seconds |
| `9` `0` | Volume |
| `s` | Stop |
| `f` | Change the quality cap (360/480/720/1080p) |
| `p` | Show / hide the thumbnail preview |
| `L` | Switch the interface between Japanese and English (remembered for next time) |
| `P` | Private mode on / off. While on, nothing is kept on disk; turning it off clears the results |
| `y` | Copy the URL |
| `q` | Quit (playback stops too; while downloads are running, press it twice: they are cancelled) |

## Thumbnails by terminal

yb-tube picks the best way your terminal can show pictures; you don't need to set anything. The preview pane needs chafa.

| Terminal | Thumbnail | How | Inside tmux |
|---|---|---|---|
| Ghostty | Real image | kitty graphics protocol | Yes. yb-tube turns on `allow-passthrough` for its own pane only (`set -p`) and puts it back as it was when it quits; the rest of your tmux settings are untouched |
| Konsole 22.04+ | Real image | sixel | Yes, if tmux is built with sixel support |
| foot | Real image | sixel | Yes, if tmux is built with sixel support |
| Alacritty | Character art (chafa) | Unicode block characters | Same |

kitty works the same way as Ghostty. To override the choice, set `YBTUBE_GRAPHICS=kitty`, `sixel` or `text`.

### Ghostty

![yb-tube in Ghostty: a real-image thumbnail](images/ghostty.png)

### Konsole

![yb-tube in Konsole: a real-image thumbnail](images/konsole.png)

### foot

![yb-tube in foot: a real-image thumbnail](images/foot.png)

### Alacritty (inside tmux)

Alacritty can't show pictures, so the thumbnail is drawn with characters. It is coarser, but you can still tell the videos apart.

![yb-tube in Alacritty inside tmux: a character-art thumbnail](images/alarcrity+tmux.png)

## Security (sandbox)

yb-tube hands untrusted data to other programs: videos to mpv and ffmpeg, thumbnails to chafa, and YouTube pages to yt-dlp. If one of them were exploited through a malicious video or thumbnail, it would normally run with all of your permissions. So on start, yb-tube sandboxes itself with Landlock (a Linux kernel feature; no root or extra package needed), and everything it starts inherits the sandbox.

Inside the sandbox:

- **Readable**: system folders (`/usr`, `/etc`, `/proc`, `/sys`, `/run` …), the mpv and yt-dlp config, fonts, and the folders in `PATH`. Your other files, such as `~/.ssh`, browser profiles and other projects, can't be read.
- **Writable**: yb-tube's own folders (`~/.cache/yb-tube`, `~/.config/yb-tube`, `$XDG_RUNTIME_DIR/yb-tube`), the yt-dlp, mpv, font and GPU caches, `/dev`, and the download folders: the current one plus `~/Downloads`, `~/Music` and `~/Videos` (or their xdg-user-dirs equivalents). Nothing else, including `~/.bashrc`, autostart folders and `/tmp`. Temporary files go to `$XDG_RUNTIME_DIR/yb-tube/tmp`.
- **Network**: outgoing TCP only to ports 443, 80 and 53, plus the port of a proxy set in `https_proxy` / `http_proxy` / `all_proxy`. Listening on TCP ports is blocked.
- Other processes can't be inspected (for example their environment variables).

What it doesn't do: it can't stop a program from being exploited in the first place, and it can't stop data it is allowed to read (search cache, thumbnails) from being sent out over HTTPS.

Side effects:

- `D` only accepts folders inside the download folders above. To use another one, set `YBTUBE_DOWNLOAD_DIR` (that folder is then allowed) or start with `YBTUBE_SANDBOX=0`.
- mpv scripts or config that read or write other places may fail.
- When something is blocked, yb-tube only sees that it failed (for example "Playback failed"). Try `YBTUBE_SANDBOX=0` to tell whether the sandbox is the cause (see [If videos don't show with the sandbox on](#if-videos-dont-show-with-the-sandbox-on)).
- On a kernel without Landlock, yb-tube runs unrestricted and says so in the status bar.

### If videos don't show with the sandbox on

On some setups the sandbox stops mpv from opening its window: the status bar says the video is playing, but no window appears. This is known to happen on some systems, for example X11 sessions whose `~/.Xauthority` the sandbox can't read, or a yt-dlp installed with pipx or uv. If it happens to you, turn the sandbox off in either of these ways:

- **Start it with the sandbox off** (no rebuild needed):

  ```sh
  YBTUBE_SANDBOX=0 yb-tube      # or YBTUBE_SANDBOX=0 ./yb-tube if it isn't in PATH
  ```

  To make this permanent, add `export YBTUBE_SANDBOX=0` to your shell config (for example `~/.bashrc`).

- **Build it with the sandbox off by default**:

  ```sh
  cargo install --path . --features sandbox-off
  ```

  This build runs without the sandbox unless you start it with `YBTUBE_SANDBOX=1`.

Either way, yb-tube then runs with all of your permissions, without the protection described above.

To check what a program can do in the same sandbox, run it through `yb-tube --sandbox-exec`, for example `yb-tube --sandbox-exec cat ~/.ssh/id_ed25519` (fails) or `yb-tube --sandbox-exec sh` for a shell.

## Memory use

Measured on Arch Linux (kernel 7.3, release build) in December 2026. RSS counts shared libraries in full; PSS splits them between the processes that use them, so it is closer to what each program really adds.

**yb-tube itself** stays small. With kitty images (Ghostty) it keeps up to 8 thumbnails as PNG, a few hundred KB each, so it uses a little more:

| State | RSS | PSS |
|---|---|---|
| Just started | 4 MB | 2 MB |
| After a search (character art or sixel) | 5 MB | 3 MB |
| After looking at all 30 thumbnails, character art (Alacritty) | 6 MB | 3.5 MB |
| After looking at all 30 thumbnails, sixel (foot) | 5 MB | 2.7 MB |
| After looking at all 30 thumbnails, kitty images (Ghostty) | 12 MB (peak 18 MB) | 9 MB |

Sixel and kitty image sizes grow with the size of the preview pane; these were measured with a 160x45 window.

**mpv** (started by yb-tube for playback) uses far more than yb-tube. It runs only while something is playing:

| Playback | RSS | PSS |
|---|---|---|
| Audio only (`a`) | 150 MB | 120 MB |
| Video in a window, 720p cap (default) | 325 MB | 235 MB |
| Video in a window, 1080p cap | 305 MB | 220 MB |

The video numbers move by a few tens of MB with how full mpv's buffer is (its cache is capped at 50 MiB). To use less, play audio only with `a`. yt-dlp, chafa and ffmpeg run only briefly (yt-dlp also for the whole of a download).

## Environment variables

- `YBTUBE_QUALITY=480`: the default quality cap (720 if unset)
- `YBTUBE_RESULTS=50`: number of search results (30 if unset)
- `YBTUBE_DOWNLOAD_DIR=~/Music`: where downloads are saved at startup; overrides the folder remembered from `D`, and changing it with `D` overrides this until quit (the XDG download folder, usually `~/Downloads`, if neither is set)
- `YBTUBE_SANDBOX=0`: turn the sandbox off; `YBTUBE_SANDBOX=1` turns it on in a `sandbox-off` build (see [Security](#security-sandbox))
- `YBTUBE_SANDBOX_PORTS=8080,4483`: extra TCP ports the sandbox may connect to
- `YBTUBE_SITE=bilibili`: start with bilibili selected (YouTube if unset)
- `YBTUBE_LANG=en` / `ja`: interface language; overrides the choice made with `L` (Japanese if neither is set)
- `YBTUBE_PRIVATE=1`: start in private mode (same as `P`): nothing is kept on disk; thumbnails go to a private in-memory folder that is deleted on quit
- `YBTUBE_GRAPHICS=kitty` / `sixel` / `text`: how to draw thumbnails (auto-detected if unset). `YBTUBE_SIXEL=1` / `0` also still works
- `YBTUBE_TERM_VO=kitty`: the vo used for in-terminal playback (`tct` if unset). Konsole can also try `sixel`.

## Notes

- Search calls YouTube's internal API directly and falls back to yt-dlp (slower) if that fails. Playlist and channel URLs always use yt-dlp.
- bilibili search and playback both use its JSON API, with yt-dlp only as a fallback. No login is used. For multi-part videos only part 1 is played; open a `?p=N` URL for the others.
- YouTube playback first tries a faster yt-dlp setting (`player_client=visionos`). YouTube sometimes rejects it, so it retries automatically, then uses yt-dlp's defaults.
- How thumbnails look depends on the terminal: see [Thumbnails by terminal](#thumbnails-by-terminal).
- Downloads are saved as `name.mp3` / `name.mp4`: the extension is added for you, and `/` in a name becomes `_`. If the file already exists yb-tube asks first, and a second Enter overwrites it. Downloads need ffmpeg (installed along with mpv). Only one part of a playlist or multi-part bilibili video is downloaded. Downloaded files stay on disk even in private mode.
- Thumbnails are cached in `~/.cache/yb-tube/thumbs` and deleted after 7 days.
- mpv's cache is capped at 50MiB to keep memory use down.
- If playback suddenly stops working, YouTube has usually changed something on its side. Run `sudo pacman -Syu yt-dlp` (it's updated often).

## License

MIT. See [LICENSE](LICENSE).
