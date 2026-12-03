use gpui_kit::{
    App, AppContext as _, Bounds, Context, IntoElement, ParentElement, Render, SharedString,
    Styled, Window, WindowBackgroundAppearance, WindowBounds, WindowHandle, WindowKind,
    WindowOptions, div, point, px, rgb, rgba, size,
};

#[derive(Debug, Clone, PartialEq)]
pub enum State {
    /// Recording, with the live transcript so far.
    Listening(SharedString),
    Transcribing,
    Message(SharedString),
}

pub struct Pill {
    state: State,
}

impl Render for Pill {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let text = match &self.state {
            State::Listening(text) if text.is_empty() => "Listening…".into(),
            State::Listening(text) | State::Message(text) => text.clone(),
            State::Transcribing => "Transcribing…".into(),
        };
        div()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .px_4()
            .rounded_full()
            .bg(rgba(0x1e_1e_2e_ee))
            .text_color(rgb(0xff_ff_ff))
            .text_sm()
            .child(div().truncate().child(text))
    }
}

/// Opens the overlay at the bottom centre of the primary display without taking focus.
pub fn open(state: State, cx: &mut App) -> anyhow::Result<WindowHandle<Pill>> {
    let pill = size(px(380.), px(44.));
    let display = cx
        .primary_display()
        .ok_or_else(|| anyhow::anyhow!("no display"))?;
    let area = display.visible_bounds();
    let origin = point(
        area.center().x - pill.width / 2.,
        area.bottom() - pill.height - px(48.),
    );
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(Bounds::new(origin, pill))),
        titlebar: None,
        focus: false,
        kind: WindowKind::PopUp,
        is_movable: false,
        is_resizable: false,
        is_minimizable: false,
        window_background: WindowBackgroundAppearance::Transparent,
        ..WindowOptions::default()
    };
    cx.open_window(options, |_, cx| cx.new(|_| Pill { state }))
}

pub fn set(handle: WindowHandle<Pill>, state: State, cx: &mut App) {
    handle
        .update(cx, |pill, _, cx| {
            pill.state = state;
            cx.notify();
        })
        .ok();
}

pub fn close(handle: WindowHandle<Pill>, cx: &mut App) {
    handle
        .update(cx, |_, window, _| window.remove_window())
        .ok();
}
