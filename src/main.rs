mod config;
mod config_window;
mod media_mine;
mod mpv_ipc;
mod overlay;
mod sub_tracks;
mod trim_popup;

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::rc::Rc;
use std::time::Duration;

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

fn should_show_overlay(
    state: &MpvState,
    ever_connected: bool,
    follow_mpv_focus: bool,
    our_app_active: bool,
) -> bool {
    if !state.connected {
        return !ever_connected;
    }
    if state.window_minimized {
        return false;
    }
    if follow_mpv_focus && state.window_focused == Some(false) {
        return our_app_active;
    }
    true
}

fn any_our_window_active(cx: &mut App) -> bool {
    cx.windows().into_iter().any(|h| {
        h.update(cx, |_, window, _| window.is_window_active())
            .unwrap_or(false)
    })
}

#[derive(Clone)]
struct OverlayHost {
    slot: OverlayWindowSlot,
    saved_bounds: SavedWindowBounds,
    mpv_state: SharedMpvState,
    config: SharedMpvConfig,
    backend: LookupBackend,
    mpv_client: MpvClient,
    popup: PopupController,
    ever_connected: Rc<Cell<bool>>,
    visibility_gen: Rc<Cell<u64>>,
    spawned_mpv: bool,
}

impl OverlayHost {
    fn open_overlay(&self, focus: bool, cx: &mut App) {
        let existing = self.slot.borrow().clone();
        if let Some((handle, _)) = existing {
            if focus {
                let _ = handle.update(cx, |_, window, _| window.activate_window());
            }
            return;
        }

        let window_bounds = (*self.saved_bounds.borrow())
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
        let b = self.backend.clone();
        let c = self.mpv_client.clone();
        let s = self.mpv_state.clone();
        let cfg = self.config.clone();
        let p = self.popup.clone();
        let host_deact = self.clone();
        let on_deactivated: Rc<dyn Fn(&mut App)> = Rc::new(move |cx| {
            host_deact.schedule_visibility_sync(cx);
        });

        if let Ok(handle) = cx.open_window(options, |window, cx| {
            let view = cx.new(|cx| {
                MpvOverlayView::new(b, c, s, cfg, p, Some(on_deactivated), window, cx)
            });
            captured_view = Some(view.clone());
            cx.new(|cx| {
                gpui_kit::base::Root::new(view, window, cx).bg(gpui_kit::transparent_black())
            })
        }) {
            if let Some(view) = captured_view {
                *self.slot.borrow_mut() = Some((handle, view));
            }
        }
    }

    fn close_overlay(&self, force_hide_popups: bool, close_aux: bool, cx: &mut App) {
        let open = self.slot.borrow_mut().take();
        if let Some((handle, view)) = open {
            let _ = handle.update(cx, |_, window, cx| {
                *self.saved_bounds.borrow_mut() = Some(window.window_bounds());
                view.update(cx, |v, cx| {
                    if close_aux {
                        v.close_auxiliary_windows(cx);
                    } else if force_hide_popups {
                        v.hide_all_popups(cx);
                    } else {
                        v.hide_unpinned_popups(cx);
                    }
                });
                window.remove_window();
            });
        }
    }

    fn apply_visibility_now(&self, force_hide_popups: bool, close_aux: bool, cx: &mut App) {
        self.visibility_gen
            .set(self.visibility_gen.get().wrapping_add(1));
        let state = self.mpv_state.borrow().clone();
        let follow_mpv_focus = self.config.get().follow_mpv_focus;
        let our_app_active = any_our_window_active(cx);
        if should_show_overlay(
            &state,
            self.ever_connected.get(),
            follow_mpv_focus,
            our_app_active,
        ) {
            self.open_overlay(false, cx);
        } else {
            self.close_overlay(force_hide_popups, close_aux, cx);
        }
    }

    fn schedule_visibility_sync(&self, cx: &mut App) {
        let next_gen = self.visibility_gen.get().wrapping_add(1);
        self.visibility_gen.set(next_gen);
        let host = self.clone();
        cx.spawn(move |cx: &mut AsyncApp| {
            let mut cx = cx.clone();
            async move {
                cx.background_executor()
                    .timer(Duration::from_millis(120))
                    .await;
                cx.update(|cx| {
                    if host.visibility_gen.get() == next_gen {
                        host.apply_visibility_now(false, false, cx);
                    }
                });
            }
        })
        .detach();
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

    let host = OverlayHost {
        slot: Rc::new(RefCell::new(None)),
        saved_bounds: Rc::new(RefCell::new(None)),
        mpv_state: Rc::new(RefCell::new(MpvState::default())),
        config: SharedMpvConfig::load_or_default(default_mpv_config_path(), auto_hover),
        backend,
        mpv_client,
        popup: PopupController::new(),
        ever_connected: Rc::new(Cell::new(false)),
        visibility_gen: Rc::new(Cell::new(0)),
        spawned_mpv: _mpv_child.is_some(),
    };

    let app = gpui_kit::application().with_assets(gpui_kit::assets::AllAssets);

    {
        let host_reopen = host.clone();
        app.on_reopen(move |cx| {
            host_reopen.open_overlay(true, cx);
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
            KeyBinding::new("shift-left", SubSeekPrev, Some("MpvOverlay")),
            KeyBinding::new("shift-right", SubSeekNext, Some("MpvOverlay")),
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
            let host_closed = host.clone();
            cx.on_window_closed(move |cx, closed_id| {
                if let Ok(mut guard) = host_closed.slot.try_borrow_mut() {
                    if guard.as_ref().is_some_and(|(h, _)| h.window_id() == closed_id) {
                        *guard = None;
                    }
                }
                host_closed.popup.on_window_closed(closed_id);
                host_closed.schedule_visibility_sync(cx);
            })
            .detach();
        }

        host.open_overlay(true, cx);

        let host_loop = host.clone();

        cx.spawn(move |cx: &mut AsyncApp| {
            let mut cx = cx.clone();
            async move {
                while let Some(ev) = event_rx.recv().await {
                    cx.update(|cx| {
                        host_loop.mpv_state.borrow_mut().apply_event(&ev);
                        match &ev {
                            MpvEvent::Connected => {
                                host_loop.ever_connected.set(true);
                                let open = host_loop.slot.borrow().clone();
                                if let Some((handle, view)) = open {
                                    let _ = handle.update(cx, |_, _, cx| {
                                        view.update(cx, |v, cx| v.handle_mpv_event(ev, cx));
                                    });
                                }
                                host_loop.apply_visibility_now(false, false, cx);
                            }
                            MpvEvent::Disconnected => {
                                let open = host_loop.slot.borrow().clone();
                                if let Some((handle, view)) = open {
                                    let _ = handle.update(cx, |_, _, cx| {
                                        view.update(cx, |v, cx| v.handle_mpv_event(ev, cx));
                                    });
                                }
                                host_loop.apply_visibility_now(true, true, cx);
                                if host_loop.spawned_mpv {
                                    cx.quit();
                                }
                            }
                            MpvEvent::WindowMinimized(true) => {
                                host_loop.apply_visibility_now(true, false, cx);
                            }
                            MpvEvent::WindowMinimized(false) => {
                                let was_open = host_loop.slot.borrow().is_some();
                                host_loop.apply_visibility_now(false, false, cx);
                                if was_open {
                                    let open = host_loop.slot.borrow().clone();
                                    if let Some((handle, view)) = open {
                                        let _ = handle.update(cx, |_, _, cx| {
                                            view.update(cx, |v, cx| v.handle_mpv_event(ev, cx));
                                        });
                                    }
                                }
                            }
                            MpvEvent::WindowFocused(Some(true)) | MpvEvent::WindowFocused(None) => {
                                host_loop.apply_visibility_now(false, false, cx);
                            }
                            MpvEvent::WindowFocused(Some(false)) => {
                                host_loop.schedule_visibility_sync(cx);
                            }
                            _ => {
                                let open = host_loop.slot.borrow().clone();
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

#[cfg(test)]
mod tests {
    use super::{MpvState, should_show_overlay};

    #[test]
    fn overlay_visibility_tracks_connection_minimize_and_focus() {
        // Before ever connecting, show the waiting/launch-instructions overlay.
        let disconnected = MpvState::default();
        assert!(should_show_overlay(&disconnected, false, true, false));
        // Once connected before, disconnecting closes the overlay.
        assert!(!should_show_overlay(&disconnected, true, true, true));

        // Connected & focused -> visible.
        let mut active = MpvState {
            connected: true,
            window_focused: Some(true),
            ..Default::default()
        };
        assert!(should_show_overlay(&active, true, true, false));

        // Minimized -> always hidden.
        active.window_minimized = true;
        assert!(!should_show_overlay(&active, true, true, true));
        active.window_minimized = false;

        // Unfocused mpv with follow_mpv_focus enabled: hidden unless our app has focus.
        active.window_focused = Some(false);
        assert!(!should_show_overlay(&active, true, true, false));
        assert!(should_show_overlay(&active, true, true, true));

        // Unfocused mpv with follow_mpv_focus disabled: stays visible.
        assert!(should_show_overlay(&active, true, false, false));

        // Unsupported VO (`window_focused == None`): stays visible.
        active.window_focused = None;
        assert!(should_show_overlay(&active, true, true, false));
    }
}
