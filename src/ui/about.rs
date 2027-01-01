use {
	super::{CloseWindow, Gooey, assets::Assets},
	crate::vcs::Tool,
	gpui::{
		App, AppContext, Bounds, Context, FocusHandle, FontWeight, InteractiveElement, IntoElement, ParentElement, Render,
		Styled, TitlebarOptions, Window, WindowBounds, WindowOptions, div, img, px, size,
	},
	gpui_component::{ActiveTheme, h_flex, link::Link, v_flex},
};

/// the window that says what this app is, which may be as silly as its name
pub struct AboutWindow {
	/// without any focus no shortcut arrives here
	focus: FocusHandle,
}

impl AboutWindow {
	/// opens the window, or brings the one that is already open to the front
	pub fn open(cx: &mut App) {
		if Gooey::bring_to_front::<Self>(cx) {
			return;
		}
		let options = WindowOptions {
			window_bounds: Some(WindowBounds::Windowed(Bounds::centered(None, size(px(440.), px(265.)), cx))),
			titlebar: Some(TitlebarOptions { appears_transparent: true, ..TitlebarOptions::default() }),
			is_resizable: false,
			is_minimizable: false,
			..WindowOptions::default()
		};
		// if it can't open there is nothing to say it in, and nothing is lost
		Gooey::open_window(
			options,
			|_, _| Tool::Git,
			cx,
			|window, cx| {
				cx.new(|cx| {
					let focus = cx.focus_handle();
					focus.focus(window, cx);
					Self { focus }
				})
			},
		)
		.detach();
	}
}

impl Render for AboutWindow {
	fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
		let version = concat!("Version ", env!("CARGO_PKG_VERSION"));
		// only the bundle script knows the commit, so a plain cargo run has none
		let version = match option_env!("GOOEY_BUILD") {
			Some(build) => format!("{version} ({build})"),
			None => String::from(version),
		};
		let theme = cx.theme();
		let name = v_flex()
			.gap_1()
			.child(div().text_size(px(28.)).font_weight(FontWeight::BOLD).child("Gooey"))
			.child(div().text_color(theme.muted_foreground).child(version));
		let words = v_flex()
			.flex_1()
			.items_center()
			.justify_center()
			.gap_3()
			.px_8()
			.py_4()
			.border_t_1()
			.border_color(theme.border)
			.bg(theme.muted)
			.text_center()
			.child("The gooey GUI for git and jj")
			.child(
				h_flex().gap_1().child("Report bugs in").child(
					Link::new("repository")
						.href(concat!(env!("CARGO_PKG_REPOSITORY"), "/issues"))
						.child(env!("CARGO_PKG_REPOSITORY").trim_start_matches("https://github.com/")),
				),
			)
			.child(
				div().text_xs().text_color(theme.muted_foreground).child(concat!("Released under ", env!("CARGO_PKG_LICENSE"))),
			);
		v_flex()
			.key_context("AboutWindow")
			.track_focus(&self.focus)
			.on_action(|_: &CloseWindow, window, _| window.remove_window())
			.size_full()
			.bg(theme.background)
			.text_color(theme.foreground)
			.child(h_flex().flex_none().gap_5().px_8().pt_10().pb_6().child(img(Assets::APP_ICON).size(px(88.))).child(name))
			.child(words)
	}
}

#[cfg(test)]
mod tests {
	use {
		super::AboutWindow,
		crate::ui::Gooey,
		gpui::{TestAppContext, VisualTestContext},
	};

	#[test]
	fn open_test_second_time_brings_the_one_window_back_and_the_shortcut_closes_it() {
		let app = TestAppContext::single();
		app.update(|cx| {
			gpui_component::init(cx);
			cx.bind_keys(Gooey::keys());
			AboutWindow::open(cx);
		});
		app.run_until_parked();
		app.update(AboutWindow::open);
		app.run_until_parked();
		let windows = app.update(|cx| cx.windows());
		assert_eq!(windows.len(), 1);
		let mut cx = VisualTestContext::from_window(windows[0], &app);
		cx.simulate_keystrokes("cmd-w");
		cx.run_until_parked();
		assert_eq!(app.update(|cx| cx.windows()).len(), 0);
	}
}
