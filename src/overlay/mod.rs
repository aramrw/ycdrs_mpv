mod controls;

use std::cell::RefCell;
use std::ops::Range;
use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui_kit::{
    AnyWindowHandle, App, AppContext, AsyncApp, Bounds, ClipboardItem, Context, FocusHandle,
    InteractiveElement, IntoElement, KeyDownEvent, ModifiersChangedEvent, MouseButton,
    MouseMoveEvent, ParentElement, Pixels, Point, Render, Styled, Task, WeakEntity, Window,
    WindowBackgroundAppearance, WindowBounds, WindowKind, WindowOptions,
    component::v_flex,
    px, transparent_black,
};
use yomichan_gpui::{
    LookupOutcome, PopupCallbacks, PopupController, SearchView, SharedUiSettings, char_range_at,
    default_ui_settings_path, popup_bounds_for_anchor, snap_byte_offset_to_word_start,
};
use yomichan_ipc::PopupAnchor;

use crate::config::{SharedMpvConfig, TrimPopupMode, matches_keybind};
use crate::config_window::ConfigWindowView;
use crate::media_mine::{ClipExtractOptions, LookupBackend};
use crate::mpv_ipc::{MpvClient, MpvCommand, MpvEvent, MpvState, SubtitleTrackInfo};
use crate::sub_tracks::{
    SubtitleCue, find_subtitle_seek_target, load_subtitle_cues,
};
use crate::trim_popup::{TrimDoneCallback, TrimPopupRequest, TrimPopupView};

use controls::{render_controls_slot, render_subtitle_pill};

gpui_kit::actions!(
    yomichan_mpv,
    [
        DismissPopup,
        OpenSearchWindow,
        ToggleAutoHover,
        TogglePause,
        SubSeekPrev,
        SubSeekNext,
        SeekBackShort,
        SeekForwardShort,
        SeekBackLong,
        SeekForwardLong,
        SubDelayEarlier,
        SubDelayLater,
        SubDelayReset,
        ToggleControls,
        CopySelection,
    ]
);

#[cfg(target_os = "macos")]
fn is_shift_key_down() -> bool {
    extern "C" {
        fn CGEventSourceFlagsState(state_id: i32) -> u64;
    }
    const K_CG_EVENT_SOURCE_STATE_COMBINED_SESSION_STATE: i32 = 0;
    const K_CG_EVENT_FLAG_MASK_SHIFT: u64 = 0x0002_0000;
    // SAFETY: Read-only CoreGraphics query for current session modifier flags.
    let flags = unsafe { CGEventSourceFlagsState(K_CG_EVENT_SOURCE_STATE_COMBINED_SESSION_STATE) };
    (flags & K_CG_EVENT_FLAG_MASK_SHIFT) != 0
}

#[cfg(not(target_os = "macos"))]
fn is_shift_key_down() -> bool {
    false
}

#[derive(Clone, Copy, Debug)]
struct PendingSeek {
    origin: f64,
    target: f64,
    at: Instant,
}

type CueCacheKey = (Option<String>, Option<String>, Option<SubtitleTrackInfo>);

/// Always-on-top transparent GPUI overlay sitting over `mpv` subtitles.
///
/// Works as an out-of-process TCP IPC extension for `yomichan-app` (default) or in
/// standalone local-DB mode.
pub struct MpvOverlayView {
    backend: LookupBackend,
    mpv_client: MpvClient,
    mpv_state: MpvState,
    shared_mpv_state: Rc<RefCell<MpvState>>,
    config: SharedMpvConfig,
    ui_settings: SharedUiSettings,
    popup: PopupController,
    focus_handle: FocusHandle,
    host_popup_shown: bool,
    last_anchor: Option<PopupAnchor>,
    last_bar_bounds: Option<Bounds<Pixels>>,
    trim_popup: Option<AnyWindowHandle>,
    config_window: Option<AnyWindowHandle>,
    paused_by_us: bool,
    last_hovered_char_start: Option<usize>,
    last_hovered_term: String,
    highlight_range: Option<Range<usize>>,
    is_selecting: bool,
    last_hover_byte: Option<usize>,
    last_hover_pos: Option<Point<Pixels>>,
    last_observed_shift: bool,
    shift_watch_task: Option<Task<()>>,
    selection_anchor: Option<usize>,
    selection_range: Option<Range<usize>>,
    lookup_gen: u64,
    hover_task: Option<Task<()>>,
    cues: Vec<SubtitleCue>,
    cues_key: Option<CueCacheKey>,
    cues_gen: u64,
    pending_seek: Option<PendingSeek>,
}

impl MpvOverlayView {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        backend: LookupBackend,
        mpv_client: MpvClient,
        shared_mpv_state: Rc<RefCell<MpvState>>,
        config: SharedMpvConfig,
        popup: PopupController,
        on_window_deactivated: Option<Rc<dyn Fn(&mut App)>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus_handle = cx.focus_handle();
        window.focus(&focus_handle, cx);
        let ui_settings = SharedUiSettings::load_or_default(default_ui_settings_path());
        let initial_state = shared_mpv_state.borrow().clone();

        cx.observe_window_activation(window, move |this, window, cx| {
            if window.is_window_active() {
                if window.focused(cx).is_none() {
                    window.focus(&this.focus_handle, cx);
                }
            } else if let Some(cb) = &on_window_deactivated {
                cb(cx);
            }
        })
        .detach();

        let mut view = Self {
            backend,
            mpv_client,
            mpv_state: initial_state,
            shared_mpv_state,
            config,
            ui_settings,
            popup,
            focus_handle,
            host_popup_shown: false,
            last_anchor: None,
            last_bar_bounds: None,
            trim_popup: None,
            config_window: None,
            paused_by_us: false,
            last_hovered_char_start: None,
            last_hovered_term: String::new(),
            highlight_range: None,
            is_selecting: false,
            last_hover_byte: None,
            last_hover_pos: None,
            last_observed_shift: false,
            shift_watch_task: None,
            selection_anchor: None,
            selection_range: None,
            lookup_gen: 0,
            hover_task: None,
            cues: Vec::new(),
            cues_key: None,
            cues_gen: 0,
            pending_seek: None,
        };
        view.maybe_reload_cues(cx);
        view
    }

    fn maybe_reload_cues(&mut self, cx: &mut Context<Self>) {
        if !self.mpv_state.connected {
            self.cues.clear();
            self.cues_key = None;
            self.pending_seek = None;
            self.cues_gen = self.cues_gen.wrapping_add(1);
            return;
        }

        let key: CueCacheKey = (
            self.mpv_state.working_directory.clone(),
            self.mpv_state.media_path.clone(),
            self.mpv_state.active_sub_track.clone(),
        );
        if self.cues_key.as_ref() == Some(&key) {
            return;
        }

        self.cues_key = Some(key);
        self.cues.clear();
        self.pending_seek = None;
        self.cues_gen = self.cues_gen.wrapping_add(1);

        if self.mpv_state.media_path.is_none() && self.mpv_state.active_sub_track.is_none() {
            return;
        }

        let snapshot = self.mpv_state.clone();
        let gen = self.cues_gen;
        cx.spawn(move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            let mut cx = cx.clone();
            async move {
                let loaded = cx
                    .background_executor()
                    .spawn(async move { load_subtitle_cues(&snapshot) })
                    .await;
                let _ = this.update(&mut cx, |this, _cx| {
                    if this.cues_gen == gen {
                        this.cues = loaded;
                    }
                });
            }
        })
        .detach();
    }

    pub fn handle_mpv_event(&mut self, ev: MpvEvent, cx: &mut Context<Self>) {
        let changed = self.mpv_state.apply_event(&ev);
        match ev {
            MpvEvent::Disconnected => {
                self.hover_task.take();
                self.shift_watch_task.take();
                self.last_hovered_char_start = None;
                self.highlight_range = None;
                self.is_selecting = false;
                self.last_hover_byte = None;
                self.last_hover_pos = None;
                self.selection_anchor = None;
                self.selection_range = None;
                self.cues.clear();
                self.cues_key = None;
                self.pending_seek = None;
                self.cues_gen = self.cues_gen.wrapping_add(1);
            }
            MpvEvent::Connected
            | MpvEvent::MediaPath(_)
            | MpvEvent::ActiveSubTrack(_)
            | MpvEvent::WorkingDirectory(_) => {
                self.maybe_reload_cues(cx);
            }
            MpvEvent::TimePos(Some(pos)) => {
                if let Some(p) = self.pending_seek {
                    if ((pos - p.target).abs() <= 0.15
                        && (pos - p.target).abs() < (pos - p.origin).abs())
                        || p.at.elapsed() >= Duration::from_millis(650)
                    {
                        self.pending_seek = None;
                    }
                }
            }
            MpvEvent::SubText(_) => {
                self.hover_task.take();
                self.shift_watch_task.take();
                self.last_hovered_char_start = None;
                self.highlight_range = None;
                self.is_selecting = false;
                self.last_hover_byte = None;
                self.last_hover_pos = None;
                self.selection_anchor = None;
                self.selection_range = None;
                self.hide_all_popups(cx);
            }
            MpvEvent::Paused(false) => {
                self.hover_task.take();
                self.paused_by_us = false;
                self.hide_all_popups(cx);
            }
            MpvEvent::WindowMinimized(true) => {
                self.hide_all_popups(cx);
            }
            _ => {}
        }

        if changed {
            cx.notify();
        }
    }

    fn on_subtitle_hover(
        &mut self,
        byte_ix: Option<usize>,
        event: MouseMoveEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let wb = window.window_bounds().get_bounds();
        self.last_bar_bounds = Some(wb);
        self.last_hover_byte = byte_ix;
        self.last_hover_pos = byte_ix.map(|_| event.position);
        self.sync_shift_watcher(cx);

        if self.is_selecting {
            if event.pressed_button == Some(MouseButton::Left) {
                if let Some(byte_ix) = byte_ix {
                    if let Some(cur) = char_range_at(&self.mpv_state.sub_text, byte_ix) {
                        let anchor_byte = *self.selection_anchor.get_or_insert(cur.start);
                        let anchor_span =
                            char_range_at(&self.mpv_state.sub_text, anchor_byte).unwrap_or(cur.clone());
                        let start = anchor_span.start.min(cur.start);
                        let end = anchor_span.end.max(cur.end);
                        if start < end {
                            self.selection_range = Some(start..end);
                            if let Some(slice) = self.mpv_state.sub_text.get(start..end) {
                                let trimmed = slice.trim();
                                if !trimmed.is_empty() {
                                    self.last_hovered_term = trimmed.to_string();
                                }
                            }
                            cx.notify();
                        }
                    }
                }
                return;
            }
            self.is_selecting = false;
        }

        let cfg = self.config.get();
        let shift_down = event.modifiers.shift || is_shift_key_down();
        self.last_observed_shift = shift_down;
        if !cfg.auto_hover && !shift_down {
            self.hover_task.take();
            self.last_hovered_char_start = None;
            if self.host_popup_shown || self.popup.is_open() {
                self.hide_unpinned_popups(cx);
            }
            return;
        }

        let Some(byte_ix) = byte_ix else {
            self.hover_task.take();
            return;
        };

        self.trigger_hover_lookup(byte_ix, event.position, wb, 25, cx);
    }

    fn sync_shift_watcher(&mut self, cx: &mut Context<Self>) {
        if !cfg!(target_os = "macos")
            || self.last_hover_byte.is_none()
            || self.config.get().auto_hover
        {
            self.shift_watch_task.take();
            return;
        }
        if self.shift_watch_task.is_some() {
            return;
        }
        self.last_observed_shift = is_shift_key_down();
        self.shift_watch_task = Some(cx.spawn(move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            let mut cx = cx.clone();
            async move {
                loop {
                    cx.background_executor()
                        .timer(Duration::from_millis(20))
                        .await;
                    let shift_now = is_shift_key_down();
                    let keep_watching = this
                        .update(&mut cx, |this, cx| {
                            if this.last_hover_byte.is_none() || this.config.get().auto_hover {
                                this.shift_watch_task = None;
                                return false;
                            }
                            if shift_now != this.last_observed_shift {
                                this.handle_shift_state_change(shift_now, None, cx);
                            }
                            true
                        })
                        .unwrap_or(false);
                    if !keep_watching {
                        break;
                    }
                }
            }
        }));
    }

    fn handle_shift_state_change(
        &mut self,
        shift_down: bool,
        wb: Option<Bounds<Pixels>>,
        cx: &mut Context<Self>,
    ) {
        self.last_observed_shift = shift_down;
        if shift_down {
            if let (Some(byte_ix), Some(pos), Some(wb)) =
                (self.last_hover_byte, self.last_hover_pos, wb.or(self.last_bar_bounds))
            {
                self.trigger_hover_lookup(byte_ix, pos, wb, 0, cx);
            }
        } else if !self.config.get().auto_hover {
            self.hover_task.take();
            self.last_hovered_char_start = None;
            self.hide_unpinned_popups(cx);
        }
    }

    fn trigger_hover_lookup(
        &mut self,
        byte_ix: usize,
        pos: Point<Pixels>,
        wb: Bounds<Pixels>,
        debounce_ms: u64,
        cx: &mut Context<Self>,
    ) {
        let Some(char_span) = char_range_at(&self.mpv_state.sub_text, byte_ix) else {
            self.hover_task.take();
            return;
        };
        let snapped_start = snap_byte_offset_to_word_start(&self.mpv_state.sub_text, char_span.start);
        if self.last_hovered_char_start == Some(snapped_start) {
            return;
        }
        self.last_hovered_char_start = Some(snapped_start);

        self.last_bar_bounds = Some(wb);
        let anchor = PopupAnchor {
            x: f32::from(wb.origin.x + pos.x),
            top_y: f32::from(wb.origin.y),
            bottom_y: f32::from(wb.origin.y + wb.size.height),
        };
        self.last_anchor = Some(anchor);

        let cfg = self.config.get();
        if cfg.auto_pause && !self.mpv_state.paused {
            self.mpv_client.send(MpvCommand::SetPause(true));
            self.paused_by_us = true;
        }

        let sentence = self.mpv_state.sub_text.clone();
        self.hover_task.take();
        self.lookup_gen = self.lookup_gen.wrapping_add(1);
        let gen = self.lookup_gen;
        let backend = self.backend.clone();
        let prefer_popup = cfg.prefer_popup;

        self.hover_task = Some(cx.spawn(move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            let mut cx = cx.clone();
            async move {
                if debounce_ms > 0 {
                    cx.background_executor()
                        .timer(Duration::from_millis(debounce_ms))
                        .await;
                }
                let sentence_bg = sentence.clone();
                if let LookupBackend::HostIpc(client) = &backend {
                    let client = client.clone();
                    let span = cx
                        .background_executor()
                        .spawn(async move {
                            let rpc = if prefer_popup {
                                client.show_popup(
                                    &sentence_bg,
                                    Some(snapped_start),
                                    Some(sentence_bg.clone()),
                                    Some(anchor),
                                )
                            } else {
                                client.hover_search(
                                    &sentence_bg,
                                    snapped_start,
                                    false,
                                    false,
                                    Some(anchor),
                                )
                            };
                            match rpc {
                                Ok(res) => res,
                                Err(_) => {
                                    let tok = hovered_token_at(&sentence_bg, snapped_start);
                                    if !tok.is_empty() {
                                        let _ = client.open_search_background(tok);
                                    }
                                    (snapped_start, tok.to_string(), tok.len())
                                }
                            }
                        })
                        .await;

                    let _ = this.update(&mut cx, |this, cx| {
                        if this.lookup_gen != gen {
                            return;
                        }
                        let (start_byte, matched_text, matched_len) = span;
                        this.last_hovered_term = if !matched_text.is_empty() {
                            matched_text
                        } else {
                            hovered_token_at(&this.mpv_state.sub_text, start_byte).to_string()
                        };
                        this.highlight_range = if matched_len > 0 {
                            Some(start_byte..(start_byte + matched_len))
                        } else {
                            let tok = hovered_token_at(&this.mpv_state.sub_text, start_byte);
                            if !tok.is_empty() {
                                Some(start_byte..(start_byte + tok.len()))
                            } else {
                                char_range_at(&this.mpv_state.sub_text, start_byte)
                            }
                        };
                        this.host_popup_shown = true;
                        cx.notify();
                    });
                    return;
                }

                let res = cx
                    .background_executor()
                    .spawn(async move { backend.lookup_at(&sentence_bg, snapped_start) })
                    .await;

                let _ = this.update(&mut cx, |this, cx| {
                    if this.lookup_gen != gen {
                        return;
                    }
                    if let Ok(Some((char_start, outcome))) = res {
                        this.last_hovered_term = if !outcome.matched_text.is_empty() {
                            outcome.matched_text.clone()
                        } else {
                            outcome.query.clone()
                        };
                        let highlight = if outcome.matched_byte_len > 0 {
                            Some(char_start..(char_start + outcome.matched_byte_len))
                        } else {
                            char_range_at(&this.mpv_state.sub_text, char_start)
                        };
                        let show_popup = !outcome.is_empty();
                        this.highlight_range = highlight;
                        if show_popup {
                            this.show_standalone_popup(outcome, Some(sentence), Some(anchor), cx);
                        } else {
                            this.hide_all_popups(cx);
                        }
                        cx.notify();
                    }
                });
            }
        }));
    }

    pub fn hide_host_popup_if_needed(&mut self, cx: &mut Context<Self>) {
        if !self.host_popup_shown {
            return;
        }
        self.host_popup_shown = false;
        if let LookupBackend::HostIpc(client) = &self.backend {
            let client = client.clone();
            cx.background_executor()
                .spawn(async move {
                    let _ = client.hide_popup();
                })
                .detach();
        }
    }

    fn show_standalone_popup(
        &mut self,
        outcome: LookupOutcome,
        sentence: Option<String>,
        anchor: Option<PopupAnchor>,
        cx: &mut Context<Self>,
    ) {
        let LookupBackend::Standalone { ycd, drafts } = &self.backend else {
            return;
        };
        let weak_open = cx.weak_entity();
        let weak_mine = cx.weak_entity();
        let weak_dismiss = cx.weak_entity();
        let callbacks = PopupCallbacks {
            on_open_search: Some(Rc::new(move |query, cx| {
                let _ = weak_open.update(cx, |this, cx| {
                    this.open_search_window_with_query(query, cx);
                });
            })),
            on_drafts_changed: None,
            on_mine_entry: Some(Rc::new(move |entry_idx, entry, sentence, _mode, _, cx| {
                let _ = weak_mine.update(cx, |this, cx| {
                    this.run_mine_entry(entry_idx, entry, sentence, cx);
                });
            })),
            on_dismiss: Some(Rc::new(move |cx| {
                let _ = weak_dismiss.update(cx, |this, cx| {
                    this.dismiss_popup(cx);
                });
            })),
        };
        self.popup.show_or_update(
            ycd,
            drafts,
            &self.ui_settings,
            &callbacks,
            outcome,
            sentence,
            anchor,
            cx,
        );
    }

    pub fn hide_unpinned_popups(&mut self, cx: &mut Context<Self>) {
        if self.host_popup_shown {
            self.last_hovered_char_start = None;
            if let LookupBackend::HostIpc(client) = &self.backend {
                let client = client.clone();
                cx.background_executor()
                    .spawn(async move {
                        let _ = client.hide_popup_if_unpinned();
                    })
                    .detach();
            }
        }

        let was_open = self.popup.is_open();
        if was_open {
            self.popup.hide(false, cx);
            if !self.popup.is_open() {
                self.highlight_range = None;
                self.last_hovered_char_start = None;
                cx.notify();
            }
        }
    }

    pub fn hide_all_popups(&mut self, cx: &mut Context<Self>) {
        self.hide_host_popup_if_needed(cx);
        self.popup.hide(true, cx);
    }

    pub fn close_auxiliary_windows(&mut self, cx: &mut Context<Self>) {
        if let Some(trim) = self.trim_popup.take() {
            let _ = trim.update(cx, |_, window, _| window.remove_window());
        }
        self.hide_all_popups(cx);
    }

    fn copy_selection(&self, cx: &mut Context<Self>) {
        let text = self
            .selection_range
            .as_ref()
            .and_then(|r| self.mpv_state.sub_text.get(r.clone()))
            .filter(|s| !s.is_empty())
            .unwrap_or(self.mpv_state.sub_text.as_str());
        if !text.is_empty() {
            cx.write_to_clipboard(ClipboardItem::new_string(text.to_string()));
        }
    }

    fn dismiss_popup(&mut self, cx: &mut Context<Self>) {
        self.hover_task.take();
        self.shift_watch_task.take();
        self.last_hover_byte = None;
        self.last_hover_pos = None;
        let mut changed = false;
        if self.highlight_range.is_some() {
            self.highlight_range = None;
            changed = true;
        }
        if self.selection_range.is_some() {
            self.selection_range = None;
            changed = true;
        }
        self.selection_anchor = None;
        self.is_selecting = false;
        self.last_hovered_char_start = None;
        if let Some(trim) = self.trim_popup.take() {
            let _ = trim.update(cx, |_, window, _| window.remove_window());
        }
        self.hide_all_popups(cx);

        if self.paused_by_us {
            self.mpv_client.send(MpvCommand::SetPause(false));
            self.paused_by_us = false;
        }

        if changed {
            cx.notify();
        }
    }

    fn toggle_pause(&mut self, cx: &mut Context<Self>) {
        let next_paused = !self.mpv_state.paused;
        self.mpv_client.send(MpvCommand::SetPause(next_paused));
        self.mpv_state.paused = next_paused;
        self.paused_by_us = false;
        if !next_paused {
            self.highlight_range = None;
            self.last_hovered_char_start = None;
            self.hide_all_popups(cx);
        }
        cx.notify();
    }

    fn sub_seek(&mut self, delta: i32, cx: &mut Context<Self>) {
        self.hover_task.take();
        self.last_hovered_char_start = None;
        self.highlight_range = None;
        self.is_selecting = false;
        self.selection_anchor = None;
        self.selection_range = None;
        self.hide_all_popups(cx);

        let now = Instant::now();
        let live_pos = self
            .mpv_client
            .time_pos()
            .or(self.mpv_state.time_pos)
            .or_else(|| self.shared_mpv_state.borrow().time_pos);
        if let (Some(p), Some(pos)) = (self.pending_seek, live_pos) {
            if ((pos - p.target).abs() <= 0.15
                && (pos - p.target).abs() < (pos - p.origin).abs())
                || now.duration_since(p.at) >= Duration::from_millis(650)
            {
                self.pending_seek = None;
            }
        }
        let pending_pos = self
            .pending_seek
            .and_then(|p| (now.duration_since(p.at) < Duration::from_millis(650)).then_some(p.target));
        let current_pos = pending_pos.or(live_pos);

        if !self.cues.is_empty() {
            if let Some(pos) = current_pos {
                if let Some(target) =
                    find_subtitle_seek_target(&self.cues, pos, self.mpv_state.sub_delay, delta)
                {
                    self.pending_seek = Some(PendingSeek {
                        origin: pos,
                        target,
                        at: now,
                    });
                    self.mpv_client.send(MpvCommand::SeekAbsolute(target));
                }
                cx.notify();
                return;
            }
        }

        self.pending_seek = None;
        self.mpv_client.send(MpvCommand::SubSeek(delta));
        cx.notify();
    }

    fn seek_relative(&mut self, seconds: f64, cx: &mut Context<Self>) {
        self.hover_task.take();
        self.pending_seek = None;
        self.mpv_client.send(MpvCommand::SeekRelative(seconds));
        self.last_hovered_char_start = None;
        self.highlight_range = None;
        self.is_selecting = false;
        self.selection_anchor = None;
        self.selection_range = None;
        self.hide_all_popups(cx);
        cx.notify();
    }

    fn shift_sub_delay(&mut self, dir: f64, _cx: &mut Context<Self>) {
        let step = f64::from(self.config.get().sub_delay_step_ms) / 1000.0;
        self.mpv_client.send(MpvCommand::AddSubDelay(dir * step));
    }

    fn reset_sub_delay(&mut self, _cx: &mut Context<Self>) {
        self.mpv_client.send(MpvCommand::SetSubDelay(0.0));
    }

    fn toggle_controls(&mut self, cx: &mut Context<Self>) {
        self.config.update(|c| c.controls_visible = !c.controls_visible);
        cx.notify();
    }

    fn default_trim_request(&self) -> TrimPopupRequest {
        let cfg = self.config.get();
        let mut state = self.mpv_state.clone();
        let live_state = self.shared_mpv_state.borrow().clone();
        state.time_pos = self
            .mpv_client
            .time_pos()
            .or(live_state.time_pos)
            .or(state.time_pos);
        if state.active_sub_track.is_none() {
            state.active_sub_track = live_state.active_sub_track;
        }
        let (start_sec, end_sec) = match ClipExtractOptions::from_mpv_state(&state, &cfg) {
            Some(c) => (c.start_sec, c.end_sec),
            None => {
                let pos = state.time_pos.unwrap_or(0.0);
                ((pos - 1.5).max(0.0), pos + 1.5)
            }
        };
        TrimPopupRequest {
            entry_idx: None,
            entry: None,
            initial_term: self.last_hovered_term.clone(),
            initial_sentence: state.sub_text.clone(),
            start_sec,
            end_sec,
            mpv_state: state,
        }
    }

    pub fn open_trim_popup(&mut self, req: Option<TrimPopupRequest>, cx: &mut Context<Self>) {
        if !self.mpv_state.paused {
            self.mpv_client.send(MpvCommand::SetPause(true));
        }

        if let Some(prev) = self.trim_popup.take() {
            let _ = prev.update(cx, |_, window, _| window.remove_window());
        }

        let req = req.unwrap_or_else(|| self.default_trim_request());
        let anchor = self.last_anchor.or_else(|| {
            self.last_bar_bounds.map(|b| PopupAnchor {
                x: f32::from(b.origin.x + b.size.width * 0.5),
                top_y: f32::from(b.origin.y),
                bottom_y: f32::from(b.origin.y + b.size.height),
            })
        });
        let bounds = popup_bounds_for_anchor(anchor, 600.0, 440.0, cx);

        let opts = WindowOptions {
            kind: WindowKind::PopUp,
            focus: true,
            show: true,
            window_background: WindowBackgroundAppearance::Opaque,
            titlebar: None,
            is_movable: true,
            is_resizable: true,
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            ..Default::default()
        };

        let backend = self.backend.clone();
        let mpv_client = self.mpv_client.clone();
        let shared_mpv_state = self.shared_mpv_state.clone();
        let config = self.config.clone();
        let weak = cx.weak_entity();
        let on_done: TrimDoneCallback = Rc::new(move |entry_idx, msg, cx| {
            let _ = weak.update(cx, |this, cx| {
                if let Some(idx) = entry_idx {
                    this.popup.set_anki_status(idx, msg, cx);
                }
                cx.notify();
            });
        });

        if let Ok((handle, _)) = gpui_kit::open_window(opts, cx, move |window, cx| {
            cx.new(|cx| {
                TrimPopupView::new(
                    backend,
                    mpv_client,
                    shared_mpv_state,
                    config,
                    req,
                    Some(on_done),
                    window,
                    cx,
                )
            })
        }) {
            self.trim_popup = Some(handle.into());
        }
    }

    pub fn open_config_window(&mut self, cx: &mut Context<Self>) {
        if let Some(handle) = self.config_window {
            if handle
                .update(cx, |_, window, _| window.activate_window())
                .is_ok()
            {
                return;
            }
            self.config_window = None;
        }

        let bounds = Bounds::centered(None, gpui_kit::size(px(490.0), px(540.0)), cx);
        let opts = WindowOptions {
            kind: WindowKind::PopUp,
            focus: true,
            show: true,
            window_background: WindowBackgroundAppearance::Opaque,
            titlebar: None,
            is_movable: true,
            is_resizable: true,
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            ..Default::default()
        };

        let config = self.config.clone();
        let mpv_client = self.mpv_client.clone();
        let weak = cx.weak_entity();
        let on_changed: Rc<dyn Fn(&mut App)> = Rc::new(move |cx| {
            let _ = weak.update(cx, |_, cx| cx.notify());
        });

        if let Ok((handle, _)) = gpui_kit::open_window(opts, cx, move |window, cx| {
            cx.new(|cx| ConfigWindowView::new(config, mpv_client, on_changed, window, cx))
        }) {
            self.config_window = Some(handle.into());
        }
    }

    fn run_mine_entry(
        &mut self,
        entry_idx: usize,
        entry: yomichan_rs::TermDictionaryEntry,
        sentence: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let cfg = self.config.get();
        if cfg.trim_popup_mode == TrimPopupMode::Always {
            let mut req = self.default_trim_request();
            req.entry_idx = Some(entry_idx);
            let term = entry
                .headwords
                .first()
                .map(|hw| hw.term.clone())
                .unwrap_or_default();
            req.entry = Some(entry);
            req.initial_term = term;
            if let Some(s) = sentence {
                req.initial_sentence = s;
            }
            self.open_trim_popup(Some(req), cx);
            return;
        }

        let backend = self.backend.clone();
        let mpv_state = self.mpv_state.clone();
        cx.spawn(move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            let mut cx = cx.clone();
            async move {
                let res = cx
                    .background_executor()
                    .spawn(async move {
                        backend.mine_entry(&entry, sentence.as_deref(), &mpv_state, &cfg, None)
                    })
                    .await;
                let msg = match res {
                    Ok(status) => status,
                    Err(err) => format!("Err: {err}"),
                };
                let _ = this.update(&mut cx, |this, cx| {
                    this.popup.set_anki_status(entry_idx, msg, cx);
                });
            }
        })
        .detach();
    }

    fn open_search_window(&self, cx: &mut App) {
        let initial_query = if !self.last_hovered_term.is_empty() {
            self.last_hovered_term.clone()
        } else {
            self.popup.current_query(cx).unwrap_or_default()
        };
        self.open_search_window_with_query(initial_query, cx);
    }

    fn open_search_window_with_query(&self, initial_query: String, cx: &mut App) {
        match &self.backend {
            LookupBackend::HostIpc(client) => {
                let _ = client.open_search(initial_query);
            }
            LookupBackend::Standalone { ycd, drafts } => {
                let ycd = ycd.clone();
                let drafts = drafts.clone();
                let bounds = Bounds::centered(None, gpui_kit::size(px(760.0), px(640.0)), cx);
                let options = WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    ..Default::default()
                };

                let _ = gpui_kit::open_window(options, cx, move |window, cx| {
                    let view =
                        cx.new(|cx| SearchView::new(ycd, window, cx).with_drafts(drafts, cx));
                    if !initial_query.is_empty() {
                        view.update(cx, |v, cx| v.search_immediately(initial_query, window, cx));
                    }
                    view
                });
            }
        }
    }
}

impl Render for MpvOverlayView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.last_bar_bounds = Some(window.window_bounds().get_bounds());
        let cfg = self.config.get();
        let subtitle_pill = render_subtitle_pill(self, &cfg, cx);
        let controls_slot = render_controls_slot(self, &cfg, cx);

        let root = v_flex()
            .id("mpv-overlay-root")
            .track_focus(&self.focus_handle)
            .key_context("MpvOverlay")
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    window.focus(&this.focus_handle, cx);
                }),
            )
            .on_modifiers_changed(cx.listener(|this, ev: &ModifiersChangedEvent, window, cx| {
                this.handle_shift_state_change(
                    ev.modifiers.shift,
                    Some(window.window_bounds().get_bounds()),
                    cx,
                );
            }))
            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, _, cx| {
                let cfg = this.config.get();
                if cfg.trim_popup_mode != TrimPopupMode::Never
                    && matches_keybind(ev, &cfg.trim_popup_keybind)
                {
                    this.open_trim_popup(None, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &DismissPopup, _, cx| {
                this.dismiss_popup(cx);
            }))
            .on_action(cx.listener(|this, _: &ToggleAutoHover, _, cx| {
                this.config.update(|c| c.auto_hover = !c.auto_hover);
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &OpenSearchWindow, _, cx| {
                this.open_search_window(cx);
            }))
            .on_action(cx.listener(|this, _: &TogglePause, _, cx| {
                this.toggle_pause(cx);
            }))
            .on_action(cx.listener(|this, _: &SubSeekPrev, _, cx| {
                this.sub_seek(-1, cx);
            }))
            .on_action(cx.listener(|this, _: &SubSeekNext, _, cx| {
                this.sub_seek(1, cx);
            }))
            .on_action(cx.listener(|this, _: &SeekBackShort, _, cx| {
                this.seek_relative(-5.0, cx);
            }))
            .on_action(cx.listener(|this, _: &SeekForwardShort, _, cx| {
                this.seek_relative(5.0, cx);
            }))
            .on_action(cx.listener(|this, _: &SeekBackLong, _, cx| {
                this.seek_relative(-60.0, cx);
            }))
            .on_action(cx.listener(|this, _: &SeekForwardLong, _, cx| {
                this.seek_relative(60.0, cx);
            }))
            .on_action(cx.listener(|this, _: &SubDelayEarlier, _, cx| {
                this.shift_sub_delay(-1.0, cx);
            }))
            .on_action(cx.listener(|this, _: &SubDelayLater, _, cx| {
                this.shift_sub_delay(1.0, cx);
            }))
            .on_action(cx.listener(|this, _: &SubDelayReset, _, cx| {
                this.reset_sub_delay(cx);
            }))
            .on_action(cx.listener(|this, _: &ToggleControls, _, cx| {
                this.toggle_controls(cx);
            }))
            .on_action(cx.listener(|this, _: &CopySelection, _, cx| {
                this.copy_selection(cx);
            }))
            .size_full()
            .justify_end()
            .items_center()
            .gap_2()
            .px_2()
            .py_1()
            .bg(transparent_black());

        let mut stack = v_flex().items_center().gap_1();
        if let Some(pill) = subtitle_pill {
            stack = stack.child(pill);
        }
        root.child(stack.child(controls_slot))
    }
}

fn hovered_token_at(text: &str, start_byte: usize) -> &str {
    let Some(rest) = text.get(start_byte..) else {
        return "";
    };
    let mut end = 0usize;
    for (idx, ch) in rest.char_indices() {
        if idx == 0 {
            if ch.is_alphanumeric() {
                end = ch.len_utf8();
                // Single char slice for CJK/Kana if not Latin/alphabetic run
                if ch as u32 >= 0x3000 {
                    break;
                }
            } else {
                break;
            }
        } else if ch.is_alphanumeric() && (ch as u32) < 0x3000 {
            end = idx + ch.len_utf8();
        } else {
            break;
        }
    }
    &rest[..end]
}
