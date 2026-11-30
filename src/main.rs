mod config;
mod config_window;
mod media_mine;
mod mpv_ipc;
mod overlay;
mod sub_tracks;
mod trim_popup;

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::rc::Rc;

use clap::Parser;
use gpui_kit::{
    App, AppContext as _, AsyncApp, Bounds, Entity, KeyBinding, Point, Size, Styled as _,
    WindowBackgroundAppearance, WindowBounds, WindowHandle, WindowKind, WindowOptions,
    component::{Theme, ThemeMode},
    px,
};
use tracing_subscriber::EnvFilter;
use yomichan_gpui::{
    PendingNotesDb, PopupController, SharedYomichan, default_db_path, default_drafts_path,
};
use yomichan_ipc::{IpcClient, default_ipc_addr};

use config::{SharedMpvConfig, default_mpv_config_path};
use media_mine::LookupBackend;
use mpv_ipc::{MpvClient, MpvEvent, MpvState};
use overlay::{
    CopySelection, DismissPopup, MpvOverlayView, OpenSearchWindow, SeekBackLong, SeekBackShort,
    SeekForwardLong, SeekForwardShort, SubDelayEarlier, SubDelayLater, SubDelayReset, SubSeekNext,
    SubSeekPrev, ToggleAutoHover, ToggleControls, TogglePause,
};

type OverlayWindowSlot =
    Rc<RefCell<Option<(WindowHandle<gpui_kit::base::Root>, Entity<MpvOverlayView>)>>>;
type SavedWindowBounds = Rc<RefCell<Option<WindowBounds>>>;
type SharedMpvState = Rc<RefCell<MpvState>>;

#[derive(Parser, Debug)]
#[command(
    name = "yomichan-mpv",
    version,
    about = "Pure-Rust GPUI subtitle lookup overlay for mpv (connects to yomichan-app over TCP IPC, with standalone DB fallback)"
)]
struct Cli {
    /// Loopback TCP address of a running yomichan-app host
    #[arg(long, env = "YOMICHAN_IPC_ADDR", default_value_t = default_ipc_addr())]
    ipc_addr: String,

    /// Force standalone mode (open local db.ycd directly instead of connecting to yomichan-app)
    #[arg(long, default_value_t = false)]
    standalone: bool,

    /// Path to a .ycd database file or directory (used in standalone fallback mode)
    #[arg(long, env = "YOMICHAN_DB")]
    db: Option<PathBuf>,

    /// Path to pending Anki drafts SQLite file (used in standalone fallback mode)
    #[arg(long, env = "YOMICHAN_DRAFTS_DB")]
    drafts_db: Option<PathBuf>,

    /// Path to mpv's JSON IPC Unix socket
    #[arg(long, default_value = "/tmp/yomichan-mpv.sock")]
    socket: PathBuf,

    /// Trigger lookups on plain mouse hover without holding Shift
    #[arg(long, default_value_t = false)]
    auto_hover: bool,

    /// Optional video file/URL to launch directly in mpv with IPC enabled
    video: Option<PathBuf>,
}

struct ChildGuard(Option<Child>);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn spawn_mpv(video: &Path, socket: &Path) -> anyhow::Result<Child> {
    let ipc_arg = format!("--input-ipc-server={}", socket.to_string_lossy());
    let child = Command::new("mpv")
        .arg(ipc_arg)
        .arg("--sub-visibility=no")
        .arg(video)
        .spawn()?;
    Ok(child)
}

fn default_overlay_bounds(cx: &App) -> WindowBounds {
    let overlay_width = px(980.0);
    let overlay_height = px(116.0);
    let bounds = match cx.primary_display() {
        Some(display) => {
            let d = display.bounds();
            let x = d.origin.x + (d.size.width - overlay_width) * 0.5;
            let y = d.origin.y + d.size.height - overlay_height - px(24.0);
            Bounds {
                origin: Point::new(x, y),
                size: Size::new(overlay_width, overlay_height),
            }
        }
        None => Bounds::centered(None, gpui_kit::size(overlay_width, overlay_height), cx),
    };
    WindowBounds::Windowed(bounds)
}

#[allow(clippy::too_many_arguments)]
fn open_overlay_window(
    slot: &OverlayWindowSlot,
    saved_bounds: &SavedWindowBounds,
    mpv_state: &SharedMpvState,
    config: &SharedMpvConfig,
    backend: &LookupBackend,
    mpv_client: &MpvClient,
    popup: &PopupController,
    focus: bool,
    cx: &mut App,
) {
    let existing = slot.borrow().clone();
    if let Some((handle, _)) = existing {
        if focus {
            let _ = handle.update(cx, |_, window, _| window.activate_window());
        }
        return;
    }

    let window_bounds = saved_bounds
        .borrow()
        .clone()
        .unwrap_or_else(|| default_overlay_bounds(cx));

    let options = WindowOptions {
        kind: WindowKind::PopUp,
        window_background: WindowBackgroundAppearance::Transparent,
        titlebar: None,
        is_movable: true,
        is_resizable: true,
        focus,
        window_bounds: Some(window_bounds),
        ..Default::default()
    };

    let mut captured_view: Option<Entity<MpvOverlayView>> = None;
    let b = backend.clone();
    let c = mpv_client.clone();
    let s = mpv_state.clone();
    let cfg = config.clone();
    let p = popup.clone();

    if let Ok(handle) = cx.open_window(options, |window, cx| {
        let view = cx.new(|cx| MpvOverlayView::new(b, c, s, cfg, p, window, cx));
        captured_view = Some(view.clone());
        cx.new(|cx| {
            gpui_kit::base::Root::new(view, window, cx).bg(gpui_kit::transparent_black())
        })
    }) {
        if let Some(view) = captured_view {
            *slot.borrow_mut() = Some((handle, view));
        }
    }
}

fn close_overlay_window(
    slot: &OverlayWindowSlot,
    saved_bounds: &SavedWindowBounds,
    cx: &mut App,
) {
    let open = slot.borrow_mut().take();
    if let Some((handle, view)) = open {
        let _ = handle.update(cx, |_, window, cx| {
            *saved_bounds.borrow_mut() = Some(window.window_bounds());
            view.update(cx, |v, cx| v.hide_all_popups(cx));
            window.remove_window();
        });
    }
}

fn main() -> anyhow::Result<()> {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("warn"));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .init();

    let cli = Cli::parse();

    let backend = if !cli.standalone {
        let client = IpcClient::new(cli.ipc_addr.clone());
        if client.ping().is_ok() {
            tracing::info!("Connected to yomichan-app host at {}", cli.ipc_addr);
            LookupBackend::HostIpc(client)
        } else {
            let db_path = cli.db.unwrap_or_else(default_db_path);
            let drafts_path = cli.drafts_db.unwrap_or_else(default_drafts_path);
            LookupBackend::Standalone {
                ycd: SharedYomichan::open(&db_path)?,
                drafts: PendingNotesDb::open(&drafts_path)?,
            }
        }
    } else {
        let db_path = cli.db.unwrap_or_else(default_db_path);
        let drafts_path = cli.drafts_db.unwrap_or_else(default_drafts_path);
        LookupBackend::Standalone {
            ycd: SharedYomichan::open(&db_path)?,
            drafts: PendingNotesDb::open(&drafts_path)?,
        }
    };

    let _mpv_child = if let Some(video) = &cli.video {
        Some(ChildGuard(Some(spawn_mpv(video, &cli.socket)?)))
    } else {
        None
    };

    let socket = cli.socket;
    let auto_hover = cli.auto_hover;
    let (mpv_client, mut event_rx) = MpvClient::connect(socket);

    let overlay_slot: OverlayWindowSlot = Rc::new(RefCell::new(None));
    let saved_bounds: SavedWindowBounds = Rc::new(RefCell::new(None));
    let mpv_state: SharedMpvState = Rc::new(RefCell::new(MpvState::default()));
    let config = SharedMpvConfig::load_or_default(default_mpv_config_path(), auto_hover);
    let popup = PopupController::new();

    let app = gpui_kit::application().with_assets(gpui_kit::assets::AllAssets);

    {
        let slot = overlay_slot.clone();
        let bounds = saved_bounds.clone();
        let state = mpv_state.clone();
        let config = config.clone();
        let backend = backend.clone();
        let client = mpv_client.clone();
        let popup = popup.clone();
        app.on_reopen(move |cx| {
            open_overlay_window(
                &slot, &bounds, &state, &config, &backend, &client, &popup, true, cx,
            );
        });
    }

    app.run(move |cx| {
        gpui_kit::init(cx);
        Theme::change(ThemeMode::Dark, None, cx);
        cx.bind_keys([
            KeyBinding::new("escape", DismissPopup, Some("MpvOverlay")),
            KeyBinding::new("cmd-k", OpenSearchWindow, Some("MpvOverlay")),
            KeyBinding::new("cmd-h", ToggleAutoHover, Some("MpvOverlay")),
            KeyBinding::new("space", TogglePause, Some("MpvOverlay")),
            KeyBinding::new("p", TogglePause, Some("MpvOverlay")),
            KeyBinding::new("left", SubSeekPrev, Some("MpvOverlay")),
            KeyBinding::new("right", SubSeekNext, Some("MpvOverlay")),
            KeyBinding::new("shift-left", SeekBackShort, Some("MpvOverlay")),
            KeyBinding::new("shift-right", SeekForwardShort, Some("MpvOverlay")),
            KeyBinding::new("ctrl-left", SeekBackShort, Some("MpvOverlay")),
            KeyBinding::new("ctrl-right", SeekForwardShort, Some("MpvOverlay")),
            KeyBinding::new("up", SeekForwardLong, Some("MpvOverlay")),
            KeyBinding::new("down", SeekBackLong, Some("MpvOverlay")),
            KeyBinding::new("z", SubDelayEarlier, Some("MpvOverlay")),
            KeyBinding::new("x", SubDelayLater, Some("MpvOverlay")),
            KeyBinding::new("shift-z", SubDelayReset, Some("MpvOverlay")),
            KeyBinding::new("c", ToggleControls, Some("MpvOverlay")),
            KeyBinding::new("cmd-c", CopySelection, Some("MpvOverlay")),
            KeyBinding::new("ctrl-c", CopySelection, Some("MpvOverlay")),
        ]);

        {
            let slot = overlay_slot.clone();
            let popup_c = popup.clone();
            cx.on_window_closed(move |_cx, closed_id| {
                if let Ok(mut guard) = slot.try_borrow_mut() {
                    if guard.as_ref().is_some_and(|(h, _)| h.window_id() == closed_id) {
                        *guard = None;
                    }
                }
                popup_c.on_window_closed(closed_id);
            })
            .detach();
        }

        open_overlay_window(
            &overlay_slot,
            &saved_bounds,
            &mpv_state,
            &config,
            &backend,
            &mpv_client,
            &popup,
            true,
            cx,
        );

        let slot_loop = overlay_slot.clone();
        let bounds_loop = saved_bounds.clone();
        let state_loop = mpv_state.clone();
        let config_loop = config.clone();
        let backend_loop = backend.clone();
        let client_loop = mpv_client.clone();
        let popup_loop = popup.clone();

        cx.spawn(move |cx: &mut AsyncApp| {
            let mut cx = cx.clone();
            async move {
                while let Some(ev) = event_rx.recv().await {
                    cx.update(|cx| {
                        state_loop.borrow_mut().apply_event(&ev);
                        match &ev {
                            MpvEvent::WindowMinimized(true) => {
                                close_overlay_window(&slot_loop, &bounds_loop, cx);
                            }
                            MpvEvent::WindowMinimized(false) => {
                                let was_open = slot_loop.borrow().is_some();
                                open_overlay_window(
                                    &slot_loop,
                                    &bounds_loop,
                                    &state_loop,
                                    &config_loop,
                                    &backend_loop,
                                    &client_loop,
                                    &popup_loop,
                                    false,
                                    cx,
                                );
                                if was_open {
                                    let open = slot_loop.borrow().clone();
                                    if let Some((handle, view)) = open {
                                        let _ = handle.update(cx, |_, _, cx| {
                                            view.update(cx, |v, cx| v.handle_mpv_event(ev, cx));
                                        });
                                    }
                                }
                            }
                            _ => {
                                let open = slot_loop.borrow().clone();
                                if let Some((handle, view)) = open {
                                    let _ = handle.update(cx, |_, _, cx| {
                                        view.update(cx, |v, cx| v.handle_mpv_event(ev, cx));
                                    });
                                }
                            }
                        }
                    });
                }
            }
        })
        .detach();
    });

    Ok(())
}
