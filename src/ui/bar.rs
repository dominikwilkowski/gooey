use {
	gpui::{App, IntoElement, ParentElement, RenderOnce, SharedString, Styled, Text, Window, div, prelude::*, px},
	gpui_component::{ActiveTheme, Icon, Sizable, button::Button, h_flex},
	gpui_kit_assets::IconName,
};

/// a line on top of a view about something that is so right now and that i may want to do something about, which
/// never blocks anything
#[derive(IntoElement)]
pub struct Bar {
	words: SharedString,
	buttons: Vec<Button>,
	is_question: bool,
}

impl Bar {
	pub fn new(words: impl Into<SharedString>, buttons: impl IntoIterator<Item = Button>) -> Self {
		Self { words: words.into(), buttons: buttons.into_iter().collect(), is_question: false }
	}

	/// the same for something that is fine as it is
	pub fn question(words: impl Into<SharedString>, buttons: impl IntoIterator<Item = Button>) -> Self {
		Self { is_question: true, ..Self::new(words, buttons) }
	}
}

impl RenderOnce for Bar {
	fn render(self, _: &mut Window, cx: &mut App) -> impl IntoElement {
		let theme = cx.theme();
		let (sign, color) = match self.is_question {
			true => (IconName::Info, theme.info),
			false => (IconName::TriangleAlert, theme.warning),
		};
		h_flex()
			.debug_selector(|| String::from("bar"))
			.flex_none()
			.w_full()
			.min_h(px(35.))
			.px_3()
			.py_1()
			.gap_2()
			.border_b_1()
			.border_color(theme.border)
			.bg(color.opacity(0.2))
			.child(Icon::new(sign).small().flex_none().text_color(color))
			.child(div().flex_1().min_w_0().child(Text::new("bar".into(), self.words)))
			.children(self.buttons.into_iter().map(|button| button.small().flex_none()))
	}
}
