use basalt_platform::{APP_ID, APP_NAME, Profile};
use gpui::{
    App, Bounds, Context, Window, WindowBounds, WindowOptions, div, prelude::*, px, rgb, size,
};

struct Desktop {
    profile: Profile,
}

impl Render for Desktop {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .size_full()
            .flex()
            .flex_col()
            .justify_center()
            .p_8()
            .gap_3()
            .bg(rgb(0x0c0e12))
            .text_color(rgb(0xe8eaf0))
            .child(div().text_color(rgb(0xff8554)).text_xl().child(APP_NAME))
            .child(div().text_sm().child("Development data directory"))
            .child(
                div()
                    .text_sm()
                    .text_color(rgb(0x9aa1b0))
                    .child(self.profile.root().display().to_string()),
            )
    }
}

fn main() -> std::io::Result<()> {
    let profile = Profile::open()?;
    gpui_platform::application().run(move |cx: &mut App| {
        cx.set_app_identity(APP_ID, APP_NAME);
        cx.on_window_closed(|cx, _| {
            if cx.windows().is_empty() {
                cx.quit();
            }
        })
        .detach();
        let bounds = Bounds::centered(None, size(px(680.), px(260.)), cx);
        cx.open_window(
            WindowOptions {
                app_id: Some(APP_ID.into()),
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                ..Default::default()
            },
            move |window, cx| {
                window.set_window_title(APP_NAME);
                cx.new(|_| Desktop { profile })
            },
        )
        .detach_and_log_err(cx);
        cx.activate(true);
    });
    Ok(())
}
