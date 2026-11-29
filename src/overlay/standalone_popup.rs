use std::cell::Cell;
use std::rc::Rc;

use gpui_kit::{
    App, Bounds, Context, Entity, InteractiveElement, IntoElement, MouseButton, ParentElement,
    Pixels, Point, Render, Size, StatefulInteractiveElement, Styled, Window,
    component::{
        ActiveTheme, Sizable,
        button::{Button, ButtonVariants as _},
        h_flex,
        tag::Tag,
        v_flex,
    },
    div, px,
};
use yomichan_gpui::LookupResultsView;
use yomichan_ipc::{PopupAnchor, compute_popup_origin};

pub(super) struct StandalonePopupView {
    pub(super) results_view: Entity<LookupResultsView>,
    pub(super) pinned: Rc<Cell<bool>>,
}

impl Render for StandalonePopupView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let pinned_hover = self.pinned.clone();
        let pinned_click = self.pinned.clone();
        let mut header_left = h_flex().items_center().gap_1p5().child(
            div()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child("Dictionary"),
        );
        if self.pinned.get() {
            header_left = header_left.child(Tag::secondary().small().child("Pinned"));
        }

        v_flex()
            .id("standalone-popup-root")
            .size_full()
            .bg(theme.background)
            .border_1()
            .border_color(theme.border)
            .on_hover(cx.listener(move |_, hovered: &bool, _, cx| {
                if *hovered && !pinned_hover.get() {
                    pinned_hover.set(true);
                    cx.notify();
                }
            }))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |_, _, _, cx| {
                    if !pinned_click.get() {
                        pinned_click.set(true);
                        cx.notify();
                    }
                }),
            )
            .child(
                h_flex()
                    .items_center()
                    .justify_between()
                    .px_3()
                    .py_1p5()
                    .border_b_1()
                    .border_color(theme.border)
                    .child(header_left)
                    .child(
                        Button::new("close-standalone-popup")
                            .xsmall()
                            .ghost()
                            .label("✕")
                            .on_click(|_, window, _| {
                                window.remove_window();
                            }),
                    ),
            )
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .p_2()
                    .child(self.results_view.clone()),
            )
    }
}

pub(super) fn popup_bounds_for_anchor(
    anchor: Option<PopupAnchor>,
    popup_w: f32,
    popup_h: f32,
    cx: &App,
) -> Bounds<Pixels> {
    let display = anchor
        .and_then(|a| {
            cx.displays().into_iter().find(|d| {
                let b = d.bounds();
                let dx = f32::from(b.origin.x);
                let dy = f32::from(b.origin.y);
                let dw = f32::from(b.size.width);
                let dh = f32::from(b.size.height);
                a.word_x >= dx && a.word_x <= dx + dw && a.bar_top_y >= dy && a.bar_top_y <= dy + dh
            })
        })
        .or_else(|| cx.primary_display());

    match display {
        Some(display) => {
            let b = display.bounds();
            let (x, y) = compute_popup_origin(
                anchor,
                popup_w,
                popup_h,
                f32::from(b.origin.x),
                f32::from(b.origin.y),
                f32::from(b.size.width),
                f32::from(b.size.height),
            );
            Bounds {
                origin: Point::new(px(x), px(y)),
                size: Size::new(px(popup_w), px(popup_h)),
            }
        }
        None => Bounds::centered(None, gpui_kit::size(px(popup_w), px(popup_h)), cx),
    }
}
