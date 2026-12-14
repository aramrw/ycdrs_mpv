# ycdrs_mpv

An always-on-top subtitle lookup overlay and Anki miner for [mpv](https://mpv.io), built as an extension for the [**ycdrs** (`yomichan-app`) GUI](https://github.com/aramrw/ycdrs).

[![mpv overlay](assets/mpv.jpg)](https://github.com/aramrw/ycdrs)

- **Anki mining**: **Save** a word from the popup into your pending drafts, with the sentence and media (via `ffmpeg`) attached. A trim popup lets you adjust the clip.
- **mpv control from the overlay**: pause, seek between subtitles, seek by time, and adjust subtitle delay.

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

## Installation & Usage

`yomichan-mpv` requires a running `yomichan-app` host. Install the binary and register its extension manifest:

```nu
cargo install --path .
yomichan-mpv --install-extension
```

Then open **Extensions** in `yomichan-app` and click **Open** (or **Config**). You can also launch a video or folder directly from the CLI while `yomichan-app` is running:

```nu
yomichan-mpv ~/Videos/episode1.mkv
yomichan-mpv --config
```

## License

GPL-3.0-or-later
