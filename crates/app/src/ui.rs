//! Small shared building blocks so every page looks the same: stat tile, card,
//! labelled row.

use gpui_kit::component::{
    ActiveTheme as _, Sizable as _, StyledExt as _, input::Textarea, tag::Tag, v_flex,
};
use gpui_kit::*;

/// A number with its name above it.
pub fn stat(label: impl Into<SharedString>, value: impl Into<SharedString>, cx: &App) -> Div {
    let theme = cx.theme();
    v_flex()
        .min_w(rems(9.))
        .px_4()
        .py_3()
        .gap_1()
        .rounded(theme.radius_lg)
        .border_1()
        .border_color(theme.border)
        .bg(theme.secondary.opacity(0.3))
        .child(
            div()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child(label.into()),
        )
        .child(div().text_lg().font_semibold().child(value.into()))
}

/// A bordered group of related things.
pub fn card(cx: &App) -> Div {
    let theme = cx.theme();
    v_flex()
        .p_4()
        .gap_3()
        .rounded(theme.radius_lg)
        .border_1()
        .border_color(theme.border)
        .bg(theme.secondary.opacity(0.2))
}

/// Light tint with colored text: readable in both themes, unlike the solid tag variants.
pub fn status_tag(color: Hsla, text: impl Into<SharedString>) -> Tag {
    Tag::custom(color.opacity(0.15), color, color.opacity(0.4))
        .xsmall()
        .child(text.into())
}

/// A textarea with a plain border that does not light up on focus (no outline).
pub fn textarea(t: Textarea, cx: &App) -> Div {
    let theme = cx.theme();
    div()
        .w_full()
        .rounded(theme.radius)
        .border_1()
        .border_color(theme.input)
        .child(t.bordered(false))
}
