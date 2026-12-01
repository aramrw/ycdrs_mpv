mod view;

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use gpui_kit::{
    App, AppContext as _, AsyncApp, Context, Entity, FocusHandle, InteractiveElement, IntoElement,
    KeyDownEvent, ParentElement, Render, Styled, Subscription, WeakEntity, Window,
    component::{
        ActiveTheme,
        input::{InputEvent, InputState},
        slider::{SliderEvent, SliderState, SliderValue},
        v_flex,
    },
    div,
};
use yomichan_rs::TermDictionaryEntry;

use crate::config::{MediaImageFormat, SharedMpvConfig};
use crate::media_mine::{ClipExtractOptions, LookupBackend};
use crate::mpv_ipc::{MpvClient, MpvCommand, MpvState};
use crate::sub_tracks::{SubtitleCue, load_subtitle_cues, merge_cues_in_range};

use view::{
    render_footer, render_header, render_media_row, render_nudge_row, render_sentence_section,
    render_slider_section, render_term_section,
};

/// Initial data to populate [`TrimPopupView`].
#[derive(Clone)]
pub struct TrimPopupRequest {
    pub entry_idx: Option<usize>,
    pub entry: Option<TermDictionaryEntry>,
    pub initial_term: String,
    pub initial_sentence: String,
    pub start_sec: f64,
    pub end_sec: f64,
    pub mpv_state: MpvState,
}

/// Callback invoked once mining succeeds (`(entry_idx, status_message, cx)`).
pub type TrimDoneCallback = Rc<dyn Fn(Option<usize>, String, &mut App)>;

/// asbplayer-style clip trim & live preview popup with 10ms precision.
pub struct TrimPopupView {
    backend: LookupBackend,
    mpv_client: MpvClient,
    shared_mpv_state: Rc<RefCell<MpvState>>,
    config: SharedMpvConfig,
    request: TrimPopupRequest,
    term_input: Entity<InputState>,
    sentence_input: Entity<InputState>,
    slider_state: Entity<SliderState>,
    window_origin: f64,
    window_span: f64,
    start_sec: f64,
    end_sec: f64,
    cues: Vec<SubtitleCue>,
    merged_cue_count: usize,
    user_edited_sentence: bool,
    programmatic_sentence_update: bool,
    image_format: MediaImageFormat,
    record_audio: bool,
    record_image: bool,
    is_previewing: bool,
    preview_gen: u64,
    is_mining: bool,
    status_msg: Option<String>,
    on_done: Option<TrimDoneCallback>,
    focus_handle: FocusHandle,
    _slider_sub: Subscription,
    _sentence_sub: Subscription,
}

fn round_10ms(sec: f64) -> f64 {
    ((sec.max(0.0)) * 100.0).round() / 100.0
}

fn build_slider_state(
    window_origin: f64,
    window_span: f64,
    start_sec: f64,
    end_sec: f64,
    window: &mut Window,
    cx: &mut Context<TrimPopupView>,
) -> (Entity<SliderState>, Subscription) {
    let rel_start = (start_sec - window_origin).clamp(0.0, window_span) as f32;
    let rel_end = (end_sec - window_origin).clamp(rel_start as f64, window_span) as f32;
    let state = cx.new(|_| {
        SliderState::new()
            .min(0.0)
            .max(window_span as f32)
            .step(0.01)
            .default_value(SliderValue::Range(rel_start, rel_end))
    });
    let sub = cx.subscribe_in(&state, window, |this, _, ev: &SliderEvent, window, cx| {
        let val = match ev {
            SliderEvent::Change(v) | SliderEvent::Release(v) => v,
        };
        if let SliderValue::Range(s, e) = val {
            let new_start = round_10ms(this.window_origin + f64::from(*s));
            let new_end = round_10ms(this.window_origin + f64::from(*e)).max(new_start + 0.05);
            if (this.start_sec - new_start).abs() > 1e-4 || (this.end_sec - new_end).abs() > 1e-4 {
                this.start_sec = new_start;
                this.end_sec = new_end;
                this.sync_sentence_from_cues(window, cx);
                cx.notify();
            }
        }
    });
    (state, sub)
}

impl TrimPopupView {
    pub fn new(
        backend: LookupBackend,
        mpv_client: MpvClient,
        shared_mpv_state: Rc<RefCell<MpvState>>,
        config: SharedMpvConfig,
        request: TrimPopupRequest,
        on_done: Option<TrimDoneCallback>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let start_sec = round_10ms(request.start_sec);
        let end_sec = round_10ms(request.end_sec).max(start_sec + 0.10);
        let window_origin = round_10ms((start_sec - 4.0).max(0.0));
        let window_span = ((end_sec + 4.0) - window_origin).max(10.0);

        let term_val = request.initial_term.clone();
        let sentence_val = request.initial_sentence.clone();

        let term_input = cx.new(|cx| {
            let mut st = InputState::new(window, cx).placeholder("Target word (optional)…");
            st.set_value(term_val, window, cx);
            st
        });
        let sentence_input = cx.new(|cx| {
            let mut st = InputState::new(window, cx).placeholder("Sentence context…");
            st.set_value(sentence_val, window, cx);
            st
        });

        let _sentence_sub = cx.subscribe(&sentence_input, |this, _, ev: &InputEvent, _cx| {
            if matches!(ev, InputEvent::Change) && !this.programmatic_sentence_update {
                this.user_edited_sentence = true;
            }
        });

        let (slider_state, _slider_sub) =
            build_slider_state(window_origin, window_span, start_sec, end_sec, window, cx);

        let mpv_state_bg = request.mpv_state.clone();
        cx.spawn(move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            let mut cx = cx.clone();
            async move {
                let loaded = cx
                    .background_executor()
                    .spawn(async move { load_subtitle_cues(&mpv_state_bg) })
                    .await;
                if !loaded.is_empty() {
                    let _ = this.update(&mut cx, |this, cx| {
                        let (_, count) = merge_cues_in_range(
                            &loaded,
                            this.start_sec,
                            this.end_sec,
                            this.request.mpv_state.sub_delay,
                        );
                        this.cues = loaded;
                        this.merged_cue_count = count;
                        cx.notify();
                    });
                }
            }
        })
        .detach();

        let cfg = config.get();
        let focus_handle = cx.focus_handle();
        window.focus(&focus_handle, cx);
        cx.observe_window_activation(window, |this, window, cx| {
            if window.is_window_active() && window.focused(cx).is_none() {
                window.focus(&this.focus_handle, cx);
            }
        })
        .detach();

        Self {
            backend,
            mpv_client,
            shared_mpv_state,
            config,
            request,
            term_input,
            sentence_input,
            slider_state,
            window_origin,
            window_span,
            start_sec,
            end_sec,
            cues: Vec::new(),
            merged_cue_count: 1,
            user_edited_sentence: false,
            programmatic_sentence_update: false,
            image_format: cfg.image_format,
            record_audio: cfg.record_audio,
            record_image: cfg.record_image,
            is_previewing: false,
            preview_gen: 0,
            is_mining: false,
            status_msg: None,
            on_done,
            focus_handle,
            _slider_sub,
            _sentence_sub,
        }
    }

    fn sync_sentence_from_cues(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.cues.is_empty() || self.user_edited_sentence {
            return;
        }
        let (merged, count) = merge_cues_in_range(
            &self.cues,
            self.start_sec,
            self.end_sec,
            self.request.mpv_state.sub_delay,
        );
        self.merged_cue_count = count;
        if !merged.is_empty() && self.sentence_input.read(cx).value().as_ref() != merged {
            self.programmatic_sentence_update = true;
            self.sentence_input.update(cx, |s, cx| {
                s.set_value(merged, window, cx);
            });
            self.programmatic_sentence_update = false;
        }
    }

    fn sync_slider(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let min_origin = round_10ms((self.start_sec - 2.0).max(0.0));
        let max_end = self.window_origin + self.window_span;
        if self.start_sec < self.window_origin || self.end_sec > max_end {
            if self.start_sec < self.window_origin {
                self.window_origin = min_origin;
            }
            let needed_end = (self.end_sec + 2.0).max(self.window_origin + self.window_span);
            self.window_span = (needed_end - self.window_origin).max(10.0);
            let (state, sub) = build_slider_state(
                self.window_origin,
                self.window_span,
                self.start_sec,
                self.end_sec,
                window,
                cx,
            );
            self.slider_state = state;
            self._slider_sub = sub;
        } else {
            let rel_s = (self.start_sec - self.window_origin) as f32;
            let rel_e = (self.end_sec - self.window_origin) as f32;
            self.slider_state.update(cx, |s, cx| {
                s.set_value(SliderValue::Range(rel_s, rel_e), window, cx);
            });
        }
    }

    fn expand_window(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let prev_origin = self.window_origin;
        self.window_origin = round_10ms((self.window_origin - 4.0).max(0.0));
        let extra_left = prev_origin - self.window_origin;
        self.window_span = (self.window_span + extra_left + 4.0).max(10.0);
        let (state, sub) = build_slider_state(
            self.window_origin,
            self.window_span,
            self.start_sec,
            self.end_sec,
            window,
            cx,
        );
        self.slider_state = state;
        self._slider_sub = sub;
        cx.notify();
    }

    fn set_start(&mut self, next: f64, window: &mut Window, cx: &mut Context<Self>) {
        self.start_sec = round_10ms(next.max(0.0)).min(self.end_sec - 0.05);
        self.sync_slider(window, cx);
        self.sync_sentence_from_cues(window, cx);
        cx.notify();
    }

    fn set_end(&mut self, next: f64, window: &mut Window, cx: &mut Context<Self>) {
        self.end_sec = round_10ms(next).max(self.start_sec + 0.05);
        self.sync_slider(window, cx);
        self.sync_sentence_from_cues(window, cx);
        cx.notify();
    }

    fn toggle_preview(&mut self, cx: &mut Context<Self>) {
        if self.is_previewing {
            self.preview_gen = self.preview_gen.wrapping_add(1);
            self.is_previewing = false;
            self.mpv_client.send(MpvCommand::SetPause(true));
            cx.notify();
            return;
        }

        let start = self.start_sec;
        let duration = (self.end_sec - self.start_sec).max(0.05);
        self.preview_gen = self.preview_gen.wrapping_add(1);
        let gen = self.preview_gen;
        self.is_previewing = true;

        self.mpv_client.send(MpvCommand::SeekAbsolute(start));
        self.mpv_client.send(MpvCommand::SetPause(false));
        cx.notify();

        let mpv_client = self.mpv_client.clone();
        cx.spawn(move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            let mut cx = cx.clone();
            async move {
                cx.background_executor()
                    .timer(Duration::from_secs_f64(duration))
                    .await;
                let _ = this.update(&mut cx, |this, cx| {
                    if this.preview_gen == gen && this.is_previewing {
                        this.is_previewing = false;
                        mpv_client.send(MpvCommand::SetPause(true));
                        cx.notify();
                    }
                });
            }
        })
        .detach();
    }

    fn stop_preview_and_close(&mut self, window: &mut Window) {
        if self.is_previewing {
            self.preview_gen = self.preview_gen.wrapping_add(1);
            self.is_previewing = false;
            self.mpv_client.send(MpvCommand::SetPause(true));
        }
        window.remove_window();
    }

    fn mine_now(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_mining {
            return;
        }
        if self.is_previewing {
            self.preview_gen = self.preview_gen.wrapping_add(1);
            self.is_previewing = false;
            self.mpv_client.send(MpvCommand::SetPause(true));
        }

        self.is_mining = true;
        self.status_msg = Some("Encoding clip…".to_string());
        cx.notify();

        let cfg = self.config.get();
        let clip = ClipExtractOptions {
            start_sec: self.start_sec,
            end_sec: self.end_sec,
            image_format: self.image_format,
            anim_fps: cfg.anim_fps,
            media_width: cfg.media_width,
            anim_max_duration_ms: cfg.anim_max_duration_ms,
            record_audio: self.record_audio,
            record_image: self.record_image,
        };

        let sentence = self.sentence_input.read(cx).value().to_string();
        let term = self.term_input.read(cx).value().to_string();
        let backend = self.backend.clone();
        let mpv_state = self.request.mpv_state.clone();
        let entry_idx = self.request.entry_idx;
        let entry = self.request.entry.clone();
        let on_done = self.on_done.clone();
        let any_window = window.window_handle();

        cx.spawn(move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            let mut cx = cx.clone();
            async move {
                let res = cx
                    .background_executor()
                    .spawn(async move {
                        if let Some(entry) = entry {
                            let sentence_opt =
                                (!sentence.trim().is_empty()).then_some(sentence.as_str());
                            backend.mine_entry(&entry, sentence_opt, &mpv_state, &cfg, Some(&clip))
                        } else {
                            backend.mine_clip_card(&term, &sentence, &mpv_state, &cfg, &clip)
                        }
                    })
                    .await;

                match res {
                    Ok(status) => {
                        if let Some(cb) = on_done {
                            cx.update(|cx| {
                                cb(entry_idx, status, cx);
                            });
                        }
                        let _ = any_window.update(&mut cx, |_, window, _| {
                            window.remove_window();
                        });
                    }
                    Err(err) => {
                        let _ = this.update(&mut cx, |this, cx| {
                            this.is_mining = false;
                            this.status_msg = Some(format!("Err: {err}"));
                            cx.notify();
                        });
                    }
                }
            }
        })
        .detach();
    }
}

impl Render for TrimPopupView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let duration = (self.end_sec - self.start_sec).max(0.0);

        v_flex()
            .id("trim-popup-root")
            .track_focus(&self.focus_handle)
            .capture_key_down(cx.listener(|this, ev: &KeyDownEvent, window, cx| {
                if ev.keystroke.key.eq_ignore_ascii_case("escape")
                    && !ev.keystroke.modifiers.platform
                    && !ev.keystroke.modifiers.control
                    && !ev.keystroke.modifiers.alt
                {
                    cx.stop_propagation();
                    this.stop_preview_and_close(window);
                }
            }))
            .size_full()
            .bg(theme.background)
            .border_1()
            .border_color(theme.border)
            .p_3()
            .gap_2()
            .child(render_header(self, duration, &theme, cx))
            .child(render_term_section(self, &theme))
            .child(render_sentence_section(self, &theme, cx))
            .child(render_slider_section(self, &theme, cx))
            .child(render_nudge_row(self, true, &theme, cx))
            .child(render_nudge_row(self, false, &theme, cx))
            .child(render_media_row(self, &theme, cx))
            .child(div().flex_1())
            .child(render_footer(self, &theme, cx))
    }
}
