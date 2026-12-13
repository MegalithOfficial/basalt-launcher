use basalt_app::{Level, Memory, Session, Target};
use basalt_platform::{APP_ID, APP_NAME};
use gpui::{
    App, Bounds, Context, Div, Stateful, Window, WindowBounds, WindowOptions, div, prelude::*, px,
    rgb, size,
};

struct Desktop {
    session: Session,
    game: Memory,
    server: Memory,
    feedback: Option<Result<String, String>>,
}

fn button(id: &'static str, label: &'static str, selected: bool) -> Stateful<Div> {
    div()
        .id(id)
        .cursor_pointer()
        .px_3()
        .py_2()
        .rounded_md()
        .bg(rgb(if selected { 0xff7533 } else { 0x262b35 }))
        .text_color(rgb(if selected { 0x0c0e12 } else { 0xe8eaf0 }))
        .hover(move |s| s.bg(rgb(if selected { 0xff925a } else { 0x353b46 })))
        .child(label)
}

impl Desktop {
    fn draft(&mut self, target: Target) -> &mut Memory {
        match target {
            Target::Game => &mut self.game,
            Target::Server => &mut self.server,
        }
    }

    fn memory_row(&mut self, target: Target, cx: &mut Context<Self>) -> impl IntoElement {
        let draft = *self.draft(target);
        let dirty = draft != self.session.memory(target);
        let mut row = div()
            .id(match target {
                Target::Game => "game",
                Target::Server => "server",
            })
            .flex()
            .items_center()
            .justify_between()
            .gap_2()
            .child(div().w(px(80.)).child(format!("{target:?}")));
        for (label, minimum, value) in [("Min", true, draft.min_mb), ("Max", false, draft.max_mb)] {
            let mut controls = div()
                .id(label)
                .flex()
                .items_center()
                .gap_2()
                .child(div().text_color(rgb(0x9aa1b0)).child(label));
            for (id, mark, delta) in [("decrease", "−", -256), ("increase", "+", 256)] {
                if delta > 0 {
                    controls =
                        controls.child(div().w(px(52.)).text_center().child(value.to_string()));
                }
                controls = controls.child(button(id, mark, false).on_click(cx.listener(
                    move |this, _, _, cx| {
                        let memory = this.draft(target);
                        let field = if minimum {
                            &mut memory.min_mb
                        } else {
                            &mut memory.max_mb
                        };
                        let next = field.saturating_add_signed(delta);
                        if next != 0 {
                            *field = next;
                        }
                        this.feedback = None;
                        cx.notify();
                    },
                )));
            }
            row = row.child(controls);
        }
        row.child(
            button("save", "Save", dirty).on_click(cx.listener(move |this, _, _, cx| {
                let draft = *this.draft(target);
                this.feedback = Some(
                    this.session
                        .save_memory(target, draft)
                        .map(|_| format!("{target:?} memory saved"))
                        .map_err(|e| e.to_string()),
                );
                cx.notify();
            })),
        )
    }
}

impl Render for Desktop {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mut levels = div()
            .flex()
            .gap_2()
            .items_center()
            .child(div().w(px(102.)).child("Log level"));
        for level in [
            Level::ERROR,
            Level::WARN,
            Level::INFO,
            Level::DEBUG,
            Level::TRACE,
        ] {
            levels = levels.child(
                button(
                    level.as_str(),
                    level.as_str(),
                    level == self.session.log_level(),
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.feedback = Some(
                        this.session
                            .save_log_level(level)
                            .map(|_| "Log level saved".into())
                            .map_err(|e| e.to_string()),
                    );
                    cx.notify();
                })),
            );
        }
        let interrupted = self.session.tasks().interrupted().len();
        let panel = || {
            div()
                .flex()
                .flex_col()
                .gap_4()
                .rounded_lg()
                .bg(rgb(0x15171d))
                .p_4()
        };
        div()
            .size_full()
            .flex()
            .flex_col()
            .gap_4()
            .p_6()
            .bg(rgb(0x0c0e12))
            .text_sm()
            .text_color(rgb(0xe8eaf0))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(div().text_xl().child("Settings"))
                    .child(div().text_color(rgb(0xff8554)).child(APP_NAME)),
            )
            .child(
                panel()
                    .child(
                        div()
                            .text_color(rgb(0x9aa1b0))
                            .child("Default memory · MiB"),
                    )
                    .child(self.memory_row(Target::Game, cx))
                    .child(self.memory_row(Target::Server, cx)),
            )
            .child(
                panel()
                    .child(levels)
                    .when(self.session.log_overridden(), |p| {
                        p.child("BASALT_LOG overrides the saved level.")
                    }),
            )
            .when(!self.session.invalid_sections().is_empty(), |p| {
                p.child(div().text_color(rgb(0xe9b949)).child(format!(
                    "Using defaults for {} until saved.",
                    self.session.invalid_sections().join(", ")
                )))
            })
            .when(interrupted > 0, |p| {
                p.child(div().text_color(rgb(0xe9b949)).child(format!(
                    "{interrupted} interrupted operations need recovery."
                )))
            })
            .child(
                div()
                    .text_color(rgb(0x9aa1b0))
                    .child(self.session.root().display().to_string()),
            )
            .when_some(self.feedback.as_ref(), |p, feedback| {
                p.child(match feedback {
                    Ok(msg) => div().text_color(rgb(0x46c08a)).child(msg.clone()),
                    Err(msg) => div().text_color(rgb(0xff8554)).child(msg.clone()),
                })
            })
    }
}

fn main() -> Result<(), basalt_app::Error> {
    let session = Session::open()?;
    gpui_platform::application().run(move |cx: &mut App| {
        cx.set_app_identity(APP_ID, APP_NAME);
        cx.on_window_closed(|cx, _| {
            if cx.windows().is_empty() {
                cx.quit();
            }
        })
        .detach();
        let dimensions = size(px(720.), px(500.));
        let bounds = Bounds::centered(None, dimensions, cx);
        cx.open_window(
            WindowOptions {
                app_id: Some(APP_ID.into()),
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                window_min_size: Some(dimensions),
                ..Default::default()
            },
            move |window, cx| {
                window.set_window_title(APP_NAME);
                cx.new(|_| Desktop {
                    game: session.memory(Target::Game),
                    server: session.memory(Target::Server),
                    session,
                    feedback: None,
                })
            },
        )
        .detach_and_log_err(cx);
        cx.activate(true);
    });
    Ok(())
}
