use gpui_kit::component::Root;
use gpui_kit::*;

struct WispDesktop;

impl Render for WispDesktop {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .flex()
            .size_full()
            .items_center()
            .justify_center()
            .child("Wisp Desktop")
    }
}

fn main() {
    gpui_kit::application().run(|cx| {
        gpui_kit::init(cx);
        cx.spawn(async move |cx| {
            cx.open_window(WindowOptions::default(), |window, cx| {
                let view = cx.new(|_| WispDesktop);
                cx.new(|cx| Root::new(view, window, cx))
            })
            .expect("failed to open Wisp Desktop window");
        })
        .detach();
    });
}
