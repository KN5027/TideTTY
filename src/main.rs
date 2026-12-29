mod app;
mod demo;
mod design;
mod field;
mod file_promise;
mod files;
mod motion;
mod palette;
mod protocol;
mod settings;
mod sftp;
mod ssh;
mod storage;
mod terminal;
mod vault;

use gpui::{
    App, Bounds, TitlebarOptions, WindowBounds, WindowOptions, point, prelude::*, px, size,
};

fn open_workspace(
    cx: &mut App,
    start: app::Start,
) -> gpui::Task<gpui::Result<gpui::WindowHandle<app::Workspace>>> {
    // GPUI cascades subsequent windows relative to the currently active one.
    let window_bounds = cx
        .windows()
        .is_empty()
        .then(|| WindowBounds::Windowed(Bounds::centered(None, size(px(1140.), px(710.)), cx)));
    cx.open_window(
        WindowOptions {
            window_bounds,
            window_min_size: Some(size(px(880.), px(580.))),
            titlebar: Some(TitlebarOptions {
                title: Some("TideTTY".into()),
                appears_transparent: true,
                traffic_light_position: Some(point(px(17.), px(21.))),
            }),
            ..Default::default()
        },
        move |w, cx| cx.new(|cx| app::Workspace::new(start, w, cx)),
    )
}

fn main() {
    gpui_platform::application().run(|cx: &mut App| {
        field::init(cx);
        cx.on_window_closed(|cx, _| {
            if cx.windows().is_empty() {
                cx.quit()
            }
        })
        .detach();
        open_workspace(cx, app::Start::Welcome).detach_and_log_err(cx);
        cx.activate(true);
    });
}
