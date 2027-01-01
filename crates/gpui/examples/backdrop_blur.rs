#![cfg_attr(target_family = "wasm", no_main)]

#[path = "example_support/fonts.rs"]
mod example_support;

use gpui::{
    App, Bounds, Context, Window, WindowBounds, WindowOptions, div, prelude::*, px, rgb, rgba, size,
};
use gpui_platform::application;

struct BackdropBlur;

impl Render for BackdropBlur {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .size_full()
            .bg(rgb(0x18213c))
            .children((0..15).map(|i| {
                div()
                    .absolute()
                    .left(px(i as f32 * 32.))
                    .w(px(16.))
                    .h_full()
                    .bg(rgb(if i % 2 == 0 { 0x36ccc4 } else { 0xff9370 }))
            }))
            .children([3., 12.].into_iter().enumerate().map(|(i, radius)| {
                div()
                    .absolute()
                    .left(px(32. + i as f32 * 224.))
                    .top(px(48.))
                    .w(px(192.))
                    .h(px(144.))
                    .rounded(px(24.))
                    .backdrop_blur(px(radius))
                    .bg(rgba(0xffffff44))
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_color(rgb(0x101530))
                    .text_xl()
                    .child(format!("blur({radius}px)"))
            }))
    }
}

fn run_example() {
    application().run(|cx: &mut App| {
        if !example_support::load_fonts(cx) {
            return;
        }
        let bounds = Bounds::centered(None, size(px(480.), px(240.)), cx);
        cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                ..Default::default()
            },
            |_, cx| cx.new(|_| BackdropBlur),
        )
        .detach_and_log_err(cx);
        cx.activate(true);
    });
}

#[cfg(not(target_family = "wasm"))]
fn main() {
    run_example();
}

#[cfg(target_family = "wasm")]
#[wasm_bindgen::prelude::wasm_bindgen(start)]
pub fn start() {
    gpui_platform::web_init();
    run_example();
}
