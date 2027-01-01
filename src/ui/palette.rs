use {
	super::Gooey,
	crate::vcs::Tool,
	gpui::{App, Hsla, SharedString, Styled, rgb, white},
	gpui_component::{ActiveTheme, Theme, tooltip::Tooltip},
	std::rc::Rc,
};

/// the surfaces of the dark look, all in one soft tint of blue and purple and each a step lighter than the one before,
/// and the color of the tool, which is for main buttons, tick boxes and radios and for nothing else
pub struct Palette;

impl Palette {
	/// what i read: lists, diffs, code and pictures
	const CONTENT: u32 = 0x161520;
	/// the title bar, the toolbar, the navigation bar and the row of tabs
	const BAR: u32 = 0x1d1c2a;
	const SHEET: u32 = 0x222131;
	/// what is set apart inside of the content or a sheet: headings of a list, chunks of a diff, code
	const BLOCK: u32 = 0x282739;
	const SIDEBAR: u32 = 0x2b2a3e;
	/// menus and buttons
	const MENU: u32 = 0x302f45;
	/// the line between two things
	const LINE: u32 = 0x3b3a54;
	/// the outline of a field, which has a thin layer of it as its ground, and a button that stays pressed
	const FIELD: u32 = 0x4b4a69;
	/// the bar that scrolls, under the pointer
	const THUMB: u32 = 0x5c5b84;
	const TEXT: u32 = 0xe3e2f0;
	/// the names in the sidebar, which are many and all the same
	const NAMES: u32 = 0xc9c8dd;
	const SECONDARY: u32 = 0xb0b0cc;

	/// the pink of the icon, made to fit white words: at rest, under the pointer and pressed
	/// it is deeper in the light look, and lighter in the dark one, where a deep pink looks dull
	const PINK_IN_LIGHT: [u32; 3] = [0xeb1480, 0xd60d72, 0xc20865];
	const PINK_IN_DARK: [u32; 3] = [0xff3d97, 0xf02a86, 0xdb1f77];
	/// the blue of jj, in the same three states, which fits white words in both looks
	const BLUE: [u32; 3] = [0x0186c3, 0x017ab2, 0x016f9f];

	/// sets the colors of both looks, which the theme reads anew at every change between them
	pub fn apply(theme: &mut Theme, tool: Tool) {
		let (light, dark) = match tool {
			Tool::Git => (Self::PINK_IN_LIGHT, Self::PINK_IN_DARK),
			Tool::Jj => (Self::BLUE, Self::BLUE),
		};
		let hex = |color: u32| Some(SharedString::from(format!("#{color:06x}")));
		for (look, [color, hovered, pressed]) in [(&mut theme.light_theme, light), (&mut theme.dark_theme, dark)] {
			let colors = &mut Rc::make_mut(look).colors;
			colors.primary = hex(color);
			colors.primary_hover = hex(hovered);
			colors.primary_active = hex(pressed);
			colors.primary_foreground = hex(0xffffff);
		}
		// the lines are a step darker than the sidebar
		let light = &mut Rc::make_mut(&mut theme.light_theme).colors;
		light.sidebar = Some("#e1e1e1".into());
		light.sidebar_foreground = Some("#444444".into());
		light.sidebar_border = Some("#c9c9c9".into());
		let dark = Rc::make_mut(&mut theme.dark_theme);
		// a field for code has its colors in a place of its own
		if let Some(code) = &mut dark.highlight {
			code.editor_background = Some(rgb(Self::CONTENT).into());
			code.editor_active_line = Some(rgb(Self::BAR).into());
		}
		let dark = &mut dark.colors;
		dark.background = hex(Self::CONTENT);
		dark.accordion = hex(Self::CONTENT);
		dark.group_box = hex(Self::CONTENT);
		dark.list = hex(Self::CONTENT);
		dark.slider_thumb = hex(Self::CONTENT);
		dark.tab_active = hex(Self::CONTENT);
		dark.table = hex(Self::CONTENT);
		dark.title_bar = hex(Self::BAR);
		dark.status_bar = hex(Self::BAR);
		dark.tab_bar = hex(Self::BAR);
		dark.tab_bar_segmented = hex(Self::BAR);
		dark.list_even = hex(Self::BAR);
		dark.muted = hex(Self::BLOCK);
		dark.list_head = hex(Self::BLOCK);
		dark.list_hover = hex(Self::BLOCK);
		dark.skeleton = hex(Self::BLOCK);
		dark.description_list_label = hex(Self::BLOCK);

		dark.sidebar = hex(Self::SIDEBAR);
		dark.popover = hex(Self::MENU);
		dark.secondary = hex(Self::MENU);
		dark.sidebar_accent = hex(Self::MENU);
		dark.border = hex(Self::LINE);
		dark.chart_grid = hex(Self::LINE);
		dark.secondary_hover = hex(Self::LINE);
		dark.sidebar_border = hex(Self::LINE);
		dark.status_bar_border = hex(Self::LINE);
		dark.table_row_border = hex(Self::LINE);
		dark.title_bar_border = hex(Self::LINE);
		dark.window_border = hex(Self::LINE);
		dark.input = hex(Self::FIELD);
		dark.secondary_active = hex(Self::FIELD);
		dark.switch = hex(Self::FIELD);
		dark.sidebar_primary = hex(Self::TEXT);
		dark.sidebar_primary_foreground = hex(Self::CONTENT);
		dark.scrollbar_thumb = hex(Self::FIELD);
		dark.scrollbar_thumb_hover = hex(Self::THUMB);
		dark.foreground = hex(Self::TEXT);
		dark.caret = hex(Self::TEXT);
		dark.description_list_label_foreground = hex(Self::TEXT);
		dark.group_box_foreground = hex(Self::TEXT);
		dark.link = hex(Self::TEXT);
		dark.link_active = hex(Self::TEXT);
		dark.link_hover = hex(Self::TEXT);
		dark.popover_foreground = hex(Self::TEXT);
		dark.progress_bar = hex(Self::TEXT);
		dark.secondary_foreground = hex(Self::TEXT);
		dark.sidebar_accent_foreground = hex(Self::TEXT);
		dark.slider_bar = hex(Self::TEXT);
		dark.tab_active_foreground = hex(Self::TEXT);
		dark.sidebar_foreground = hex(Self::NAMES);
		dark.tab_foreground = hex(Self::NAMES);
		dark.muted_foreground = hex(Self::SECONDARY);
		dark.table_head_foreground = hex(Self::SECONDARY);
		// what a sheet lies on turns darker and keeps its tint
		dark.overlay = Some("#08071466".into());
	}
}

impl Gooey {
	/// the ground of a sheet, which the library gives the one of the window that it lies on
	pub fn sheet(cx: &App) -> Hsla {
		match cx.theme().is_dark() {
			true => rgb(Palette::SHEET).into(),
			false => cx.theme().background,
		}
	}

	/// a tooltip in the colors of the other look, dark on light and light on dark, which stands out from what it covers
	/// the one of the component library is as light or dark as a menu, so every tooltip of the app goes through here
	pub fn tooltip(hint: Tooltip, cx: &App) -> Tooltip {
		let [ground, words] = Self::tooltip_colors(cx);
		hint.bg(ground).border_color(ground).text_color(words)
	}

	fn tooltip_colors(cx: &App) -> [Hsla; 2] {
		match cx.theme().is_dark() {
			true => [rgb(Palette::TEXT).into(), rgb(Palette::CONTENT).into()],
			false => [rgb(Palette::BLOCK).into(), white()],
		}
	}
}

#[cfg(test)]
mod tests {
	use {
		super::Palette,
		crate::ui::Gooey,
		gpui::{Hsla, Rgba, TestAppContext, rgb, white},
		gpui_component::{ActiveTheme, Theme, ThemeColor, ThemeMode},
		serde_json::Value,
		std::collections::BTreeMap,
	};

	impl Palette {
		fn in_look(mode: ThemeMode, check: impl FnOnce(&Theme, Hsla)) {
			TestAppContext::single().update(|cx| {
				gpui_component::init(cx);
				Gooey::apply_theme(cx);
				Theme::change(mode, None, cx);
				check(cx.theme(), Gooey::sheet(cx));
			});
		}

		/// every color that the library draws with, by its name
		fn slots(colors: &ThemeColor) -> BTreeMap<String, Rgba> {
			let colors = serde_json::to_value(colors).expect("colors");
			let colors = serde_json::from_value::<BTreeMap<String, Value>>(colors).expect("names");
			let colors = colors.into_iter().filter_map(|(name, color)| {
				let color = serde_json::from_value::<Hsla>(color).ok()?;
				Some((name, color.to_rgb()))
			});
			colors.collect()
		}
	}

	#[test]
	fn apply_test_nothing_in_the_dark_is_black_or_white_or_a_gray_without_a_tint() {
		Palette::in_look(ThemeMode::Dark, |theme, sheet| {
			let mut slots = Palette::slots(theme);
			// the library adds and drops colors, and a test that read none would find nothing
			assert!(slots.len() > 100, "{}", slots.len());
			// white stands on the blue of the mac, on the red button and on the pink, and is no color of the look itself
			for words in ["accent_foreground", "button_danger_foreground", "button_primary_foreground", "primary_foreground"]
			{
				assert_eq!(slots.remove(words), Some(white().to_rgb()), "{words}");
			}
			slots.insert(String::from("sheet"), sheet.to_rgb());
			slots.insert(String::from("pill"), rgb(Gooey::PILL));
			for (name, color) in slots.into_iter().filter(|(_, color)| color.a > 0.) {
				let most = color.r.max(color.g).max(color.b);
				let least = color.r.min(color.g).min(color.b);
				assert!(most - least > 0.03, "{name}: {color:?}");
			}
		});
	}

	#[test]
	fn apply_test_surfaces_in_the_dark_share_one_tint_and_each_is_a_step_lighter() {
		Palette::in_look(ThemeMode::Dark, |theme, sheet| {
			let surfaces = [
				("content", theme.background),
				("bar", theme.title_bar),
				("sheet", sheet),
				("block", theme.muted),
				("sidebar", theme.sidebar),
				("menu", theme.popover),
				("line", theme.border),
				("field", theme.input),
			];
			for (name, surface) in surfaces {
				let hue = surface.h * 360.;
				assert!((238. ..252.).contains(&hue), "{name}: {hue}");
				assert!((0.12..0.25).contains(&surface.s), "{name}: {}", surface.s);
			}
			for pair in surfaces.windows(2) {
				let [(below, lower), (above, upper)] = pair else {
					continue;
				};
				let step = Gooey::contrast(*lower, *upper);
				assert!(upper.l > lower.l && step >= 1.03, "{below}, {above}: {step}");
			}
		});
	}

	#[test]
	fn apply_test_every_text_in_the_dark_can_be_read_on_what_it_stands_on() {
		Palette::in_look(ThemeMode::Dark, |theme, sheet| {
			let hovered = |ground: Hsla| ground.blend(theme.foreground.opacity(0.1));
			let picked = theme.sidebar.blend(theme.sidebar_foreground.opacity(0.15));
			let (content, menu) = (theme.background, theme.popover);
			let grounds = [
				("content", content),
				("hovered content", hovered(content)),
				("bar", theme.title_bar),
				("hovered bar", hovered(theme.title_bar)),
				("sheet", sheet),
				("block", theme.muted),
				("sidebar", theme.sidebar),
				("hovered row of the sidebar", hovered(theme.sidebar)),
				("picked row of the sidebar", picked),
				("menu", menu),
				("button", content.blend(theme.button)),
				("hovered button", content.blend(theme.button_hover)),
				("button in a sheet", sheet.blend(theme.button)),
				("field in a sheet", sheet.blend(theme.input_background())),
				("head of a table", content.blend(theme.table_head)),
			];
			let texts = [
				("text", theme.foreground),
				("secondary", theme.muted_foreground),
				("names", theme.sidebar_foreground),
				("link", theme.link),
			];
			for (name, ground) in grounds {
				for (text, color) in texts {
					let apart = Gooey::contrast(color, ground);
					assert!(apart >= 4.5, "{text} on {name}: {apart}");
				}
			}
			for (name, ground) in [
				("content", content),
				("bar", theme.title_bar),
				("sheet", sheet),
				("block", theme.muted),
				("sidebar", theme.sidebar),
				("menu", menu),
			] {
				let apart = Gooey::contrast(theme.danger, ground);
				assert!(apart >= 4.5, "a warning on {name}: {apart}");
			}
		});
		for mode in [ThemeMode::Light, ThemeMode::Dark] {
			Palette::in_look(mode, |theme, _| {
				// the tab that shows in the preferences is a quiet button that stays pressed
				let picked = theme.secondary_active;
				for ground in [theme.background, theme.title_bar] {
					let ground = ground.blend(picked);
					let apart = Gooey::contrast(theme.foreground, ground);
					assert!(apart >= 4.5, "{mode:?}, a picked tab: {apart}");
				}
				let apart = Gooey::contrast(theme.title_bar.blend(picked), theme.title_bar);
				assert!(apart >= 1.3, "{mode:?}, a picked tab on the bar: {apart}");
				let blue = rgb(Gooey::SELECTED).into();
				for (name, words, ground) in [
					("pill", white(), rgb(Gooey::PILL).into()),
					("selected row", white(), blue),
					("menu entry", theme.accent_foreground, theme.accent),
				] {
					let apart = Gooey::contrast(words, ground);
					assert!(apart >= 4.5, "{mode:?}, {name}: {apart}");
				}
			});
		}
	}

	#[test]
	fn tooltip_colors_test_it_stands_out_in_both_looks_and_its_words_can_be_read() {
		for (mode, is_light) in [(ThemeMode::Light, false), (ThemeMode::Dark, true)] {
			TestAppContext::single().update(|cx| {
				gpui_component::init(cx);
				Gooey::apply_theme(cx);
				Theme::change(mode, None, cx);
				let [ground, words] = Gooey::tooltip_colors(cx);
				assert_eq!(ground.l > 0.5, is_light, "{mode:?}");
				assert!(Gooey::contrast(words, ground) >= 7., "{mode:?}");
				for below in [cx.theme().background, cx.theme().sidebar, cx.theme().popover] {
					let apart = Gooey::contrast(ground, below);
					assert!(apart >= 7., "{mode:?}: {apart}");
				}
			});
		}
	}

	#[test]
	fn apply_test_white_words_can_be_read_on_the_blue_of_jj() {
		for blue in Palette::BLUE {
			let apart = Gooey::contrast(white(), rgb(blue).into());
			assert!(apart >= 4., "{blue:06x}: {apart}");
		}
	}

	#[test]
	fn apply_test_pink_is_for_main_buttons_and_ticks_only_and_its_words_can_be_read() {
		// this number is hard on white words on a pink, which look clearer than dark ones that it says are better
		for (mode, least) in [(ThemeMode::Light, 4.), (ThemeMode::Dark, 3.2)] {
			Palette::in_look(mode, |theme, _| {
				let pink = Palette::slots(theme).into_iter().filter(|(_, color)| {
					let color = Hsla::from(*color);
					color.a > 0. && color.s > 0.4 && (300. ..350.).contains(&(color.h * 360.))
				});
				let pink = pink.map(|(name, _)| name).collect::<Vec<_>>();
				let expected = [
					"button_primary",
					"button_primary_active",
					"button_primary_hover",
					"primary",
					"primary_active",
					"primary_hover",
				];
				assert_eq!(pink, expected, "{mode:?}");
				let words = theme.button_primary_foreground;
				assert_eq!(words, theme.primary_foreground, "{mode:?}");
				let states = [theme.button_primary, theme.button_primary_hover, theme.button_primary_active];
				for state in states {
					let apart = Gooey::contrast(words, state);
					assert!(apart >= least, "{mode:?}: {apart}");
					assert_eq!(state.a, 1., "{mode:?}");
				}
				assert!(states[0] != states[1] && states[0] != states[2], "{mode:?}");
			});
		}
	}
}
