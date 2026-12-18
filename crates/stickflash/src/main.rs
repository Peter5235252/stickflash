#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

//! StickFlash — a lightweight, offline, bit-perfect USB image flasher.

mod app;
mod elevation;
mod theme;
mod views;

use gpui::{
    App, AppContext, Bounds, TaskExt, TitlebarOptions, WindowBounds, WindowOptions, px, size,
};
use gpui_platform::application;

use crate::app::StickFlashApp;

fn main() {
    application().run(|cx: &mut App| {
        let bounds = Bounds::centered(None, size(px(860.0), px(720.0)), cx);
        cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                window_min_size: Some(size(px(720.0), px(600.0))),
                titlebar: Some(TitlebarOptions {
                    title: Some("StickFlash".into()),
                    ..Default::default()
                }),
                app_id: Some("io.stickflash.app".into()),
                ..Default::default()
            },
            |window, cx| cx.new(|cx| StickFlashApp::new(window, cx)),
        )
        .detach_and_log_err(cx);
        cx.activate(true);
    });
}
