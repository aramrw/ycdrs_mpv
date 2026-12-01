use gpui_kit::{
    AnyElement, Context, InteractiveElement, IntoElement, MouseButton, ParentElement, SharedString,
    StatefulInteractiveElement, Styled,
    assets::IconName,
    component::{
        ActiveTheme, Icon, Sizable,
        button::{Button, ButtonVariants as _},
        h_flex,
    },
    div, px, rgba,
};
use yomichan_gpui::HoverText;

use crate::config::MpvConfig;

use super::MpvOverlayView;

pub(super) fn render_controls_slot(
    view: &MpvOverlayView,
    cfg: &MpvConfig,
    cx: &mut Context<MpvOverlayView>,
) -> AnyElement {
    let theme = cx.theme();

    let status_dot_color = if view.mpv_state.connected {
        gpui_kit::rgb(0x22c55e)
    } else {
        gpui_kit::rgb(0xef4444)
    };
    let status_label = if view.mpv_state.connected {
        view.mpv_state
            .media_title
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or("mpv connected")
    } else {
        "Waiting for mpv IPC…"
    };

    let delay_label = if view.mpv_state.sub_delay.abs() < 0.005 {
        "0.0s".to_string()
    } else {
        format!("{:+.2}s", view.mpv_state.sub_delay)
    };

    if !cfg.controls_visible {
        return h_flex()
            .h(px(28.0))
            .items_center()
            .justify_center()
            .child(
                h_flex()
                    .id("show-controls-btn")
                    .items_center()
                    .gap_1()
                    .px_2()
                    .py_0p5()
                    .rounded_full()
                    .bg(rgba(0x0f111766))
                    .hover(|s| s.bg(rgba(0x0f1117cc)))
                    .cursor_pointer()
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.toggle_controls(cx);
                        window.focus(&this.focus_handle, cx);
                    }))
                    .child(div().size(px(7.0)).rounded_full().bg(status_dot_color))
                    .child(
                        Icon::new(IconName::ChevronUp)
                            .size(px(12.0))
                            .text_color(gpui_kit::rgb(0xa1a1aa)),
                    ),
            )
            .into_any_element();
    }

    let mut pill = h_flex()
        .items_center()
        .gap_1()
        .h_full()
        .px_2()
        .rounded_md()
        .bg(rgba(0x0f1117cc))
        .border_1()
        .border_color(theme.border)
        .child(div().size(px(8.0)).rounded_full().bg(status_dot_color))
        .child(
            div()
                .max_w(px(120.0))
                .truncate()
                .text_xs()
                .text_color(gpui_kit::rgb(0xd4d4d8))
                .child(SharedString::from(status_label.to_string())),
        )
        .child(
            Button::new("mpv-sub-prev")
                .xsmall()
                .ghost()
                .icon(Icon::new(IconName::SkipBack))
                .tooltip("Previous subtitle (← / Shift+←)")
                .on_click(cx.listener(|this, _, window, cx| {
                    this.sub_seek(-1, cx);
                    window.focus(&this.focus_handle, cx);
                })),
        )
        .child(
            Button::new("mpv-seek-back")
                .xsmall()
                .ghost()
                .icon(Icon::new(IconName::Rewind))
                .tooltip("Seek -5s (Ctrl+←)")
                .on_click(cx.listener(|this, _, window, cx| {
                    this.seek_relative(-5.0, cx);
                    window.focus(&this.focus_handle, cx);
                })),
        )
        .child(
            Button::new("mpv-toggle-pause")
                .xsmall()
                .ghost()
                .icon(Icon::new(if view.mpv_state.paused {
                    IconName::Play
                } else {
                    IconName::Pause
                }))
                .tooltip("Play / Pause (Space)")
                .on_click(cx.listener(|this, _, window, cx| {
                    this.toggle_pause(cx);
                    window.focus(&this.focus_handle, cx);
                })),
        )
        .child(
            Button::new("mpv-seek-fwd")
                .xsmall()
                .ghost()
                .icon(Icon::new(IconName::FastForward))
                .tooltip("Seek +5s (Ctrl+→)")
                .on_click(cx.listener(|this, _, window, cx| {
                    this.seek_relative(5.0, cx);
                    window.focus(&this.focus_handle, cx);
                })),
        )
        .child(
            Button::new("mpv-sub-next")
                .xsmall()
                .ghost()
                .icon(Icon::new(IconName::SkipForward))
                .tooltip("Next subtitle (→ / Shift+→)")
                .on_click(cx.listener(|this, _, window, cx| {
                    this.sub_seek(1, cx);
                    window.focus(&this.focus_handle, cx);
                })),
        )
        .child(div().w(px(1.0)).h(px(14.0)).mx_0p5().bg(theme.border))
        .child(
            Button::new("mpv-sub-delay-minus")
                .xsmall()
                .ghost()
                .label("−")
                .tooltip("Shift all subtitles earlier (Z)")
                .on_click(cx.listener(|this, _, window, cx| {
                    this.shift_sub_delay(-1.0, cx);
                    window.focus(&this.focus_handle, cx);
                })),
        )
        .child(
            Button::new("mpv-sub-delay-reset")
                .xsmall()
                .ghost()
                .label(delay_label)
                .tooltip("Global subtitle delay — click to reset 0.0s (Shift+Z)")
                .on_click(cx.listener(|this, _, window, cx| {
                    this.reset_sub_delay(cx);
                    window.focus(&this.focus_handle, cx);
                })),
        )
        .child(
            Button::new("mpv-sub-delay-plus")
                .xsmall()
                .ghost()
                .label("+")
                .tooltip("Shift all subtitles later (X)")
                .on_click(cx.listener(|this, _, window, cx| {
                    this.shift_sub_delay(1.0, cx);
                    window.focus(&this.focus_handle, cx);
                })),
        )
        .child(div().w(px(1.0)).h(px(14.0)).mx_0p5().bg(theme.border))
        .child(
            Button::new("toggle-hover-mode")
                .xsmall()
                .outline()
                .label(if cfg.auto_hover { "Auto" } else { "Shift" })
                .on_click(cx.listener(|this, _, window, cx| {
                    this.config.update(|c| c.auto_hover = !c.auto_hover);
                    window.focus(&this.focus_handle, cx);
                    cx.notify();
                })),
        )
        .child(
            Button::new("toggle-auto-pause")
                .xsmall()
                .outline()
                .label(if cfg.auto_pause {
                    "Pause: On"
                } else {
                    "Pause: Off"
                })
                .on_click(cx.listener(|this, _, window, cx| {
                    this.config.update(|c| c.auto_pause = !c.auto_pause);
                    window.focus(&this.focus_handle, cx);
                    cx.notify();
                })),
        );

    if view.backend.is_host_ipc() {
        pill = pill.child(
            Button::new("toggle-popup-mode")
                .xsmall()
                .outline()
                .label(if cfg.prefer_popup {
                    "Popup: On"
                } else {
                    "Popup: Auto"
                })
                .on_click(cx.listener(|this, _, window, cx| {
                    this.config.update(|c| c.prefer_popup = !c.prefer_popup);
                    window.focus(&this.focus_handle, cx);
                    cx.notify();
                })),
        );
    }

    let trim_tip = if cfg.trim_popup_keybind.is_empty() {
        "Trim & mine clip".to_string()
    } else {
        format!("Trim & mine clip ({})", cfg.trim_popup_keybind)
    };

    pill = pill
        .child(
            Button::new("open-trim-btn")
                .xsmall()
                .outline()
                .icon(Icon::new(IconName::Scissors))
                .tooltip(trim_tip)
                .on_click(cx.listener(|this, _, window, cx| {
                    this.open_trim_popup(None, cx);
                    window.focus(&this.focus_handle, cx);
                })),
        )
        .child(
            Button::new("open-config-btn")
                .xsmall()
                .ghost()
                .icon(Icon::new(IconName::Settings))
                .tooltip("Overlay settings")
                .on_click(cx.listener(|this, _, window, cx| {
                    this.open_config_window(cx);
                    window.focus(&this.focus_handle, cx);
                })),
        )
        .child(
            Button::new("open-search-btn")
                .xsmall()
                .outline()
                .label("Search")
                .on_click(cx.listener(|this, _, window, cx| {
                    this.open_search_window(cx);
                    window.focus(&this.focus_handle, cx);
                })),
        )
        .child(
            Button::new("hide-controls-btn")
                .xsmall()
                .ghost()
                .icon(Icon::new(IconName::EyeOff))
                .tooltip("Hide controls (C)")
                .on_click(cx.listener(|this, _, window, cx| {
                    this.toggle_controls(cx);
                    window.focus(&this.focus_handle, cx);
                })),
        );

    h_flex()
        .h(px(28.0))
        .items_center()
        .justify_center()
        .child(pill)
        .into_any_element()
}

pub(super) fn render_subtitle_pill(
    view: &MpvOverlayView,
    cfg: &MpvConfig,
    cx: &mut Context<MpvOverlayView>,
) -> Option<AnyElement> {
    let subtitle_is_live = !view.mpv_state.sub_text.trim().is_empty();
    if !subtitle_is_live && view.mpv_state.connected {
        return None;
    }

    let subtitle_text = if subtitle_is_live {
        view.mpv_state.sub_text.as_str()
    } else {
        "Launch mpv with --input-ipc-server=/tmp/yomichan-mpv.sock --sub-visibility=no"
    };

    let font_px = cfg.subtitle_font_size.clamp(14, 48) as f32;
    let line_h = (font_px * 1.32).round();
    let subtitle_widget: AnyElement = if subtitle_is_live {
        let entity = cx.entity().clone();
        HoverText::new("mpv-sub-text", SharedString::from(subtitle_text.to_string()))
            .highlight_range(view.highlight_range.clone())
            .selection_range(view.selection_range.clone())
            .on_hover(move |byte_ix, ev, window, cx| {
                entity.update(cx, |this, cx| {
                    this.on_subtitle_hover(byte_ix, ev, window, cx);
                });
            })
            .into_any_element()
    } else {
        div()
            .text_sm()
            .text_color(gpui_kit::rgb(0xa1a1aa))
            .child(SharedString::from(subtitle_text.to_string()))
            .into_any_element()
    };

    Some(
        div()
            .id("mpv-sub-pill")
            .max_w(px(940.0))
            .px_4()
            .py(px(6.0))
            .rounded_lg()
            .bg(rgba(0x0f1117e0))
            .border_1()
            .border_color(rgba(0xffffff22))
            .text_color(gpui_kit::rgb(0xfafafa))
            .text_size(if subtitle_is_live {
                px(font_px)
            } else {
                px(13.0)
            })
            .line_height(if subtitle_is_live {
                px(line_h)
            } else {
                px(18.0)
            })
            .cursor_text()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    cx.stop_propagation();
                    window.focus(&this.focus_handle, cx);
                    this.is_selecting = true;
                    this.selection_anchor = this.last_hover_byte;
                    this.selection_range = None;
                    cx.notify();
                }),
            )
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, _, _cx| {
                    this.is_selecting = false;
                }),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|this, _, _, _cx| {
                    this.is_selecting = false;
                }),
            )
            .child(subtitle_widget)
            .into_any_element(),
    )
}
