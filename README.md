# ycdrs_mpv

An always-on-top subtitle lookup overlay and Anki miner for [mpv](https://mpv.io), and an extension for the [**ycdrs** (`yomichan-app`) GUI](https://github.com/aramrw/ycdrs).

[![mpv overlay](assets/mpv.jpg)](https://github.com/aramrw/ycdrs)

## Features

- **Hover lookup**: hover or select a word in the current subtitle to get a dictionary popup with definitions and frequency badges.
- **Pinnable popup**: keep the popup open, or click **Open App** to continue the search in the full GUI.
- **Anki mining**: **Save** a word from the popup into your pending drafts, with the sentence and media (via ffmpeg) attached. A trim popup lets you adjust the clip.
- **mpv control from the overlay**: pause, seek between subtitles, seek by time, and adjust subtitle delay.
- **Host or standalone**: connects to a running `yomichan-app` over loopback TCP IPC, or falls back to opening the `.ycd` database directly with `--standalone`.

## Keybindings

| Key | Action |
|---|---|
| `space` / `p` | Pause |
| `←` / `→` or `shift` + `←` / `→` | Previous or next subtitle |
| `ctrl` + `←` / `→` | Short seek |
| `↑` / `↓` | Long seek |
| `z` / `x` / `shift-z` | Subtitle delay earlier, later, reset |
| `cmd-h` | Toggle auto-hover |
| `cmd-k` | Open the search window |
| `c` | Toggle controls |
| `cmd-c` / `ctrl-c` | Copy selection |
| `esc` | Dismiss popup |

## Usage

Run the extension alongside [`yomichan-app`](https://github.com/aramrw/ycdrs). It is described by `extension.toml` for registration in the app's **Settings → Extensions** page.

```sh
cargo run --release
# options
yomichan-mpv --ipc-addr 127.0.0.1:PORT   # or env YOMICHAN_IPC_ADDR
yomichan-mpv --standalone --db path/to/db.ycd
```

## License

GPL-3.0-or-later
