use {
	super::{
		CloseWindow, Gooey, activity_preferences::ActivityPreferences, general_preferences::GeneralPreferences,
		host_preferences::HostPreferences, identity_preferences::IdentityPreferences,
		signing_preferences::SigningPreferences, tool_preferences::ToolPreferences,
	},
	crate::{
		git::Signing,
		settings::{Settings, SettingsError, UndoKept},
		vcs::{Failure, Tool},
	},
	gpui::{
		AnyView, App, AppContext, Bounds, Context, Div, Entity, FocusHandle, IntoElement, ParentElement, Render,
		SharedString, Stateful, Styled, TitlebarOptions, Window, WindowBounds, WindowOptions, div, prelude::*, px,
		relative, size,
	},
	gpui_component::{
		ActiveTheme, Icon, Selectable,
		button::{Button, ButtonVariants},
		dialog::{Cancel, Confirm},
		h_flex,
		radio::Radio,
		scroll::ScrollableElement,
		v_flex,
	},
	gpui_kit_assets::IconName,
};

/// one part of the preferences, whose own view changes the settings through the window
struct Tab {
	label: &'static str,
	icon: IconName,
	open: fn(&Entity<Preferences>, &mut Window, &mut App) -> AnyView,
}

/// the window with everything that i can set, in tabs
pub struct Preferences {
	/// settings that exist and could not be read leave nothing to set
	gooey: Gooey,
	/// which tab is shown, and its view
	shown: usize,
	content: Option<AnyView>,
	/// why the last change could not be saved
	notice: Option<SettingsError>,
	/// why git's settings did not change, where the tab that asked is gone by now
	refused: Option<Failure>,
	focus: FocusHandle,
}

impl Preferences {
	const LABEL: f32 = 160.;
	/// how wide the words beside a program to choose are, in a window that is always as wide
	const PROGRAM: f32 = 370.;

	/// a new tab needs its line here and a file with its view
	const TABS: &'static [Tab] = &[
		Tab {
			label: "General",
			icon: IconName::Settings,
			open: |preferences, window, cx| GeneralPreferences::open(preferences, window, cx).into(),
		},
		Tab {
			label: Self::GIT,
			icon: IconName::GitBranch,
			open: |preferences, window, cx| {
				let runner = preferences.read(cx).gooey.runner.clone();
				ToolPreferences::open(preferences, Tool::Git, runner, window, cx).into()
			},
		},
		Tab {
			label: Self::JJ,
			icon: IconName::Bookmark,
			open: |preferences, window, cx| {
				let runner = preferences.read(cx).gooey.runner.clone();
				ToolPreferences::open(preferences, Tool::Jj, runner, window, cx).into()
			},
		},
		Tab {
			label: "Activity Log",
			icon: IconName::ScrollText,
			open: |preferences, window, cx| {
				let runner = preferences.read(cx).gooey.runner.clone();
				ActivityPreferences::open(preferences, runner, window, cx).into()
			},
		},
		Tab {
			label: Self::IDENTITIES,
			icon: IconName::CircleUser,
			open: |preferences, window, cx| IdentityPreferences::open(preferences, window, cx).into(),
		},
		Tab {
			label: "Signing",
			icon: IconName::KeyRound,
			open: |preferences, window, cx| SigningPreferences::open(preferences, window, cx).into(),
		},
		Tab {
			label: "Hosts",
			icon: IconName::Globe,
			open: |preferences, window, cx| HostPreferences::open(preferences, window, cx).into(),
		},
	];
	const IDENTITIES: &'static str = "Identities";
	const GIT: &'static str = "Git";
	const JJ: &'static str = "Jujutsu";

	/// opens the window on the tab where the identities are managed
	pub fn open_identities(gooey: &Gooey, cx: &mut App) {
		Self::open_tab(gooey, Self::IDENTITIES, cx);
	}

	/// opens the window on the tab where the git is chosen, or the one where the jj is
	pub fn open_tool(gooey: &Gooey, tool: Tool, cx: &mut App) {
		let tab = match tool {
			Tool::Git => Self::GIT,
			Tool::Jj => Self::JJ,
		};
		Self::open_tab(gooey, tab, cx);
	}

	fn open_tab(gooey: &Gooey, label: &str, cx: &mut App) {
		let mut tabs = Self::TABS.iter();
		let place = tabs.position(|tab| tab.label == label);
		let place = place.unwrap_or_default();
		let mut windows = cx.windows().into_iter();
		let open = windows.find_map(|window| Some((window, Gooey::view::<Self>(window, cx)?)));
		let Some((window, preferences)) = open else {
			return Self::open_at(gooey, place, cx);
		};
		window
			.update(cx, |_, window, cx| {
				window.activate_window();
				Self::show(&preferences, place, window, cx);
			})
			// a window that closed in this very moment shows nothing
			.ok();
	}

	/// opens the window, or brings the one that is already open to the front
	pub fn open(gooey: &Gooey, cx: &mut App) {
		if !Gooey::bring_to_front::<Self>(cx) {
			Self::open_at(gooey, 0, cx);
		}
	}

	fn open_at(gooey: &Gooey, place: usize, cx: &mut App) {
		let options = WindowOptions {
			window_bounds: Some(WindowBounds::Windowed(Bounds::centered(None, size(px(620.), px(540.)), cx))),
			titlebar: Some(TitlebarOptions { title: Some("Preferences".into()), ..TitlebarOptions::default() }),
			is_resizable: false,
			is_minimizable: false,
			..WindowOptions::default()
		};
		let gooey = gooey.clone();
		// if it can't open there is nothing to say it in, and nothing is lost
		Gooey::open_window(
			options,
			|_, _| Tool::Git,
			cx,
			move |window, cx| {
				let preferences = Self::new(gooey, window, cx);
				Self::show(&preferences, place, window, cx);
				preferences
			},
		)
		.detach();
	}

	pub fn new(gooey: Gooey, window: &mut Window, cx: &mut App) -> Entity<Self> {
		let preferences = cx.new(|cx| {
			// fields that close take the focus with them, and without any focus no shortcut arrives here
			cx.on_focus_lost(window, |this: &mut Self, window, cx| this.focus.focus(window, cx)).detach();
			Self { gooey, shown: 0, content: None, notice: None, refused: None, focus: cx.focus_handle() }
		});
		preferences.read(cx).focus.clone().focus(window, cx);
		preferences
	}

	fn show(preferences: &Entity<Self>, place: usize, window: &mut Window, cx: &mut App) {
		let Some(tab) = Self::TABS.get(place) else {
			return;
		};
		let shown = preferences.read(cx);
		// a tab that is shown already keeps its view, with what is typed there and what it can still undo
		let is_shown = shown.content.is_some() && shown.shown == place;
		if is_shown || shown.gooey.settings_file.is_err() {
			return;
		}
		let content = (tab.open)(preferences, window, cx);
		preferences.update(cx, |this, cx| {
			this.shown = place;
			this.content = Some(content);
			cx.notify();
		});
	}

	/// what reads and changes my own git settings, and nothing without the log that every command goes into
	pub fn signing(&self) -> Option<Signing> {
		let runner = self.gooey.runner.as_ref().ok()?;
		let support = self.gooey.settings_file.as_ref().ok()?.path().parent()?;
		Some(Signing::new(runner.clone(), support.to_path_buf()))
	}

	/// says in the open window why git's settings did not change, or that nothing is wrong any more
	pub fn tell(refused: Option<Failure>, cx: &mut App) {
		let mut windows = cx.windows().into_iter();
		if let Some(open) = windows.find_map(|window| Gooey::view::<Self>(window, cx)) {
			open.update(cx, |this, cx| {
				this.refused = refused;
				cx.notify();
			});
		}
	}

	/// changes a setting, and says why where it can't be saved
	pub fn change(&mut self, change: impl FnOnce(&mut Settings), cx: &mut Context<Self>) {
		let Ok(file) = &self.gooey.settings_file else {
			return;
		};
		let saving = file.edit_everywhere(change, cx);
		cx.spawn(async move |this, cx| {
			let saved = saving.await;
			// the window may be closed by now, and the settings are saved all the same
			this
				.update(cx, |this, cx| {
					this.notice = saved.err();
					cx.notify();
				})
				.ok();
		})
		.detach();
	}

	/// saves edited files of jj by itself or only when i ask for it, in every repository that is open
	pub fn save_when_asked(&mut self, only_then: bool, cx: &mut Context<Self>) {
		if let Ok(runner) = &self.gooey.runner {
			runner.save_when_asked(only_then);
		}
		self.change(move |settings| settings.saves_when_asked = only_then, cx);
	}

	/// keeps what was done for another length of time, from now on and in every repository that is open
	pub fn keep_undo_for(&mut self, kept: UndoKept, cx: &mut Context<Self>) {
		if let Ok(runner) = &self.gooey.runner {
			runner.keep_undo_for(kept.duration());
		}
		self.change(move |settings| settings.undo_kept = kept, cx);
	}

	/// the room of a form inside a tab, where return and escape do what they do in a sheet, whatever in it has the
	/// keyboard
	pub fn form<View: 'static>(
		press: fn(&mut View, &mut Context<View>),
		cancel: fn(&mut View, &mut Context<View>),
		cx: &Context<View>,
	) -> Stateful<Div> {
		v_flex()
			.id("form")
			.key_context("Form")
			// a click between the fields leaves the keys with the form
			.focusable()
			.on_action(cx.listener(move |view, _: &Confirm, _, cx| press(view, cx)))
			.on_action(cx.listener(move |view, _: &Cancel, _, cx| cancel(view, cx)))
	}

	/// a field of a form inside a tab, with its label in front
	pub fn field(label: &'static str, content: impl IntoElement) -> impl IntoElement {
		let named = div().debug_selector(|| format!("label {label}")).flex_none().w_20().text_right().child(label);
		let content = div().debug_selector(|| format!("field {label}")).flex_1().min_w_0().child(content);
		h_flex().gap_3().child(named).child(content)
	}

	/// what stands in front of a setting, in a column that ends where the settings begin
	/// the label stands beside the first `line` or the first of the `lines` of the setting, which finds its way up
	/// here as long as nothing around it is a plain `div`
	pub fn row(label: &'static str, setting: impl IntoElement) -> impl IntoElement {
		let named = div().debug_selector(|| format!("label {label}")).w_full().text_right().child(label);
		h_flex()
			.gap_3()
			.text_sm()
			.items_baseline()
			.child(v_flex().flex_none().w(px(Self::LABEL)).pt_1p5().child(Self::line(named)))
			.child(v_flex().debug_selector(|| format!("setting {label}")).flex_1().min_w_0().child(setting))
	}

	/// something as tall as one line, such as a field or a menu, that a label stands beside
	/// the layout takes the lower edge of the first thing in a line for its baseline, and one without any height
	/// puts that in the middle, whatever the height of the line
	pub fn line(content: impl IntoElement) -> Div {
		h_flex().w_full().child(div()).child(content)
	}

	/// something that begins with a line of text, which can go on below it, with the label beside the first one
	/// where the text has a size of its own, that belongs on what comes back here
	pub fn lines(content: impl IntoElement) -> Div {
		h_flex()
			.w_full()
			.items_start()
			// as tall as a line of the text
			.child(Self::line("\u{a0}").w_0())
			.child(v_flex().flex_1().min_w_0().child(content))
	}

	/// a radio button with several lines, which has them closer to each other than other text
	pub fn beside_radio(radio: Radio) -> Div {
		Self::lines(radio).line_height(relative(1.25))
	}

	/// what stands beside a program that can be chosen: where it is, and below that what it says about itself, or
	/// what is wrong with it
	pub fn program(place: SharedString, said: Result<String, String>, cx: &App) -> Div {
		let theme = cx.theme();
		let (color, is_off) = match said {
			Ok(_) => (theme.muted_foreground, false),
			Err(_) => (theme.danger, true),
		};
		v_flex()
			// a long path goes on in the next line, which the label of the library itself does not
			.w(px(Self::PROGRAM))
			.gap_1()
			.when(is_off, |lines| lines.text_color(theme.muted_foreground))
			.child(div().debug_selector(|| format!("program {place}")).child(place.clone()))
			.child(div().text_xs().text_color(color).child(said.unwrap_or_else(|wrong| wrong)))
	}

	fn tabs(&self, cx: &mut Context<Self>) -> impl IntoElement {
		let tabs = Self::TABS.iter().enumerate().map(|(place, tab)| {
			let words = v_flex().items_center().gap_0p5().text_xs().child(Icon::new(tab.icon)).child(tab.label);
			let preferences = cx.entity();
			Button::new(tab.label)
				.debug_selector(|| format!("tab {}", tab.label))
				.accessibility_label(tab.label)
				.custom(Gooey::quiet(cx))
				.selected(place == self.shown)
				.h(px(44.))
				.min_w(px(64.))
				.child(words)
				// no listener, because a tab reads the window that it opens in
				.on_click(move |_, window, cx| Self::show(&preferences, place, window, cx))
		});
		h_flex()
			.flex_none()
			.justify_center()
			.gap_1()
			.p_1p5()
			.border_b_1()
			.border_color(cx.theme().border)
			.bg(cx.theme().title_bar)
			.children(tabs)
	}
}

impl Render for Preferences {
	fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
		let unreadable = self.gooey.settings_file.as_ref().err();
		let notice = unreadable.or(self.notice.as_ref());
		let notice = notice.map(|error| SharedString::from(error.to_string()));
		let refused = self.refused.as_ref();
		let refused = refused.map(|error| SharedString::from(error.to_string()));
		let theme = cx.theme();
		let notices = notice.into_iter().chain(refused).map(|notice| {
			let named = notice.clone();
			div()
				.debug_selector(move || format!("notice {named}"))
				.flex_none()
				.px_6()
				.py_2()
				.text_color(theme.danger)
				.child(notice)
		});
		let notices = notices.collect::<Vec<_>>();
		let content = self.content.clone().map(|content| {
			let content = div().p_6().child(content);
			div().flex_1().min_h_0().child(v_flex().size_full().overflow_y_scrollbar().child(content))
		});
		v_flex()
			.key_context("Preferences")
			.track_focus(&self.focus)
			.on_action(|_: &CloseWindow, window, _| window.remove_window())
			.size_full()
			.bg(theme.background)
			.text_color(theme.foreground)
			.child(self.tabs(cx))
			.children(notices)
			.children(content)
	}
}

#[cfg(test)]
mod tests {
	use {
		super::Preferences,
		crate::{
			command::Runner,
			git::{AllowedSigners, GpgKey, SigningKey},
			sandbox::Sandbox,
			settings::{FetchInterval, Settings, SettingsError, SettingsFile},
			ui::{Gooey, general_preferences::GeneralPreferences},
		},
		gpui::{Entity, Modifiers, Render, TestAppContext, VisualTestContext, px, size},
		gpui_component::Root,
		std::{
			cell::Cell,
			fs,
			io::ErrorKind,
			os::unix::fs::PermissionsExt,
			sync::Arc,
			thread,
			time::{Duration, Instant},
		},
	};

	impl Preferences {
		/// one tab in a window of its own, where the settings are a file of the sandbox
		pub fn tab_in_window<View: Render>(
			sandbox: &Sandbox,
			label: &str,
			app: &mut TestAppContext,
		) -> (Entity<View>, VisualTestContext) {
			Self::tab_with_runner(sandbox, Arc::clone(sandbox.runner()), label, app)
		}

		/// the same with another runner than the one of the sandbox
		pub fn tab_with_runner<View: Render>(
			sandbox: &Sandbox,
			runner: Arc<Runner>,
			label: &str,
			app: &mut TestAppContext,
		) -> (Entity<View>, VisualTestContext) {
			let gooey = Gooey { runner: Ok(runner), ..Gooey::sandboxed(sandbox) };
			let file = gooey.settings_file.clone().expect("settings");
			app.update(|cx| {
				gpui_component::init(cx);
				cx.bind_keys(Gooey::keys());
				cx.set_global(file);
			});
			let mut preferences = None;
			let (_, cx) = app.add_window_view(|window, cx| {
				let view = preferences.insert(Self::new(gooey, window, cx));
				Root::new(view.clone(), window, cx)
			});
			let preferences = preferences.expect("preferences");
			cx.simulate_resize(size(px(620.), px(900.)));
			cx.update(|window, cx| {
				let place = Self::TABS.iter().position(|tab| tab.label == label);
				Self::show(&preferences, place.expect("a tab"), window, cx);
			});
			let tab = preferences.read_with(cx, |preferences, _| preferences.content.clone());
			let tab = tab.and_then(|tab| tab.downcast().ok());
			(tab.expect("the view of the tab"), cx.clone())
		}

		/// shows a tab of the window again after another one, as leaving it and coming back does, which makes its
		/// view anew
		/// the other one is the first, which starts no program that a test has given a fixed number of answers
		pub fn shown_again<View: Render>(label: &str, cx: &mut VisualTestContext) -> Entity<View> {
			let window = cx.update(|window, _| window.window_handle());
			let preferences = cx.read(|cx| Gooey::view::<Self>(window, cx));
			let preferences = preferences.expect("preferences");
			let tab = cx.update(|window, cx| {
				let place = Self::TABS.iter().position(|tab| tab.label == label);
				Self::show(&preferences, 0, window, cx);
				Self::show(&preferences, place.expect("a tab"), window, cx);
				preferences.read(cx).content.clone()
			});
			let tab = tab.and_then(|tab| tab.downcast().ok());
			tab.expect("the view of the tab")
		}

		/// lets the app work until something is so, as git runs outside of the clock of the test
		#[track_caller]
		pub fn until(cx: &mut VisualTestContext, is_so: impl Fn(&mut VisualTestContext) -> bool) {
			let began = Instant::now();
			while !{
				cx.run_until_parked();
				is_so(cx)
			} {
				assert!(began.elapsed() < Duration::from_secs(20), "it never was");
				thread::sleep(Duration::from_millis(5));
			}
		}

		/// waits for the sheet about changes that comes up now, and not for one from before that still fades away
		#[track_caller]
		pub fn asked(cx: &mut VisualTestContext, propose: impl FnOnce(&mut VisualTestContext)) {
			let is_shown = |cx: &mut VisualTestContext| cx.debug_bounds("change-settings").is_some();
			cx.executor().advance_clock(Duration::from_secs(1));
			Self::until(cx, |cx| {
				cx.update(|window, _| window.refresh());
				!is_shown(cx)
			});
			propose(cx);
			Self::until(cx, is_shown);
		}

		/// everything that a screen reader is given
		pub fn told(cx: &mut VisualTestContext) -> String {
			cx.simulate_accessibility_activation();
			let tree = cx.update(|window, cx| {
				window.draw(cx).clear(cx);
				window.debug_a11y_tree_json()
			});
			tree.expect("a tree")
		}

		/// a click in the middle of something once it is there
		#[track_caller]
		pub fn click(selector: &'static str, cx: &mut VisualTestContext) {
			// a sheet that fades away still takes the clicks, and one that comes in still moves
			cx.executor().advance_clock(Duration::from_secs(1));
			let place = Cell::new(None);
			Self::until(cx, |cx| {
				cx.update(|window, _| window.refresh());
				cx.run_until_parked();
				thread::sleep(Duration::from_millis(30));
				let before = place.replace(cx.debug_bounds(selector));
				before.is_some() && before == place.get()
			});
			let place = place.get().expect("it is there");
			cx.simulate_click(place.center(), Modifiers::none());
			cx.run_until_parked();
		}
	}

	/// what stands beside a label first, by which its middle is found
	enum First {
		/// something with a place of its own, all of which is one line
		Whole(&'static str),
		/// the text that the setting begins with
		Text,
		SmallText,
	}

	#[test]
	fn row_test_every_label_stands_in_the_middle_of_the_first_line_beside_it_in_every_tab() {
		let sandbox = Sandbox::with_own_ssh();
		let folder = sandbox.root().join("home/.ssh");
		let key = sandbox.key(&folder, "id_mine", "ed25519", "mine");
		sandbox.configured_for_me("user.name", "Mine");
		sandbox.configured_for_me("user.email", "mine@example.invalid");
		sandbox.sign_on("github.com", Some(SigningKey::from(&key))).expect("written");
		sandbox.gpg_with(&GpgKey::listed(GpgKey::FINGERPRINT, "Mine"));
		let mut app = TestAppContext::single();
		let (_, mut cx) = Preferences::tab_in_window::<GeneralPreferences>(&sandbox, "General", &mut app);
		let cx = &mut cx;
		// the sizes of the letters are the ones of the app
		cx.update(|_, cx| Gooey::apply_theme(cx));
		// where a text goes on below its first line, the setting begins with it
		let mut lined_up = |button: &'static str, rows: &[(&'static str, First)]| {
			Preferences::click(button, cx);
			for (label, first) in rows {
				let selector: &'static str = match first {
					First::Whole(selector) => selector,
					First::Text | First::SmallText => format!("setting {label}").leak(),
				};
				Preferences::until(cx, |cx| {
					cx.update(|window, _| window.refresh());
					cx.run_until_parked();
					let drawn = cx.debug_bounds(selector);
					// nothing stands there until it was read
					drawn.is_some_and(|drawn| drawn.size.height > px(0.))
				});
				let first_line = cx.debug_bounds(selector).expect("drawn");
				let label = cx.debug_bounds(format!("label {label}").leak()).expect("a label");
				let middle = match first {
					First::Whole(_) => first_line.center().y,
					First::Text => first_line.top() + label.size.height / 2.,
					// the letters are 6 parts to 7 of the others
					First::SmallText => first_line.top() + label.size.height * 3. / 7.,
				};
				let apart = (label.center().y - middle).abs();
				assert!(apart <= px(0.5), "{button}, {selector}: {apart}");
			}
		};
		lined_up(
			"tab General",
			&[
				("Default folder:", First::Whole("folder field")),
				("Fetch in the background:", First::Whole("interval")),
				("Keep undo history:", First::Whole("undo-kept")),
				("Working tree:", First::Whole("asks")),
				("Updates:", First::Whole("updates")),
				("Notifications:", First::Text),
			],
		);
		let git = format!("program {}", sandbox.runner().git().display()).leak();
		lined_up("tab Git", &[("Git:", First::Whole(git))]);
		lined_up("tab Activity Log", &[("Keep the log:", First::Whole("log-kept")), ("Activity log:", First::Text)]);
		lined_up(
			"tab Identities",
			&[("Your Git identity:", First::Whole("my-name")), ("Other identities:", First::SmallText)],
		);
		lined_up(
			"add-identity",
			&[
				("Name:", First::Whole("field Name:")),
				("Email:", First::Whole("field Email:")),
				("Signs with:", First::Whole("identity-key")),
			],
		);
		let host = [("Host", First::Whole("logs-in github.com"))];
		lined_up("tab Hosts", &host);
		lined_up(
			"tab Signing",
			&[
				("Now:", First::Text),
				("Sign:", First::Whole("sign-commits")),
				("SSH keys:", First::Text),
				("GPG keys:", First::Text),
				("Allowed signers:", First::SmallText),
				("OpenSSH:", First::Whole("program /usr/bin")),
			],
		);
		lined_up(
			"create-key",
			&[
				("Type:", First::Whole("kind")),
				("File name:", First::Whole("field File name:")),
				("Comment:", First::Whole("field Comment:")),
			],
		);
		// a list with somebody in it, whose name stands above the words about the key
		let signers = AllowedSigners::new(sandbox.root().join("signers"));
		signers.add("mine@example.invalid", &sandbox.key_text(&key)).expect("added");
		sandbox.configured_for_me("gpg.ssh.allowedSignersFile", signers.file());
		lined_up("tab General", &[]);
		let signer = [("Allowed signers:", First::Whole("person mine@example.invalid"))];
		lined_up("tab Signing", &signer);
	}

	#[test]
	fn tabs_test_click_on_each_one_shows_it() {
		let sandbox = Sandbox::new();
		let mut app = TestAppContext::single();
		app.update(gpui_component::init);
		let mut preferences = None;
		let (_, cx) = app.add_window_view(|window, cx| {
			let view = Preferences::new(Gooey::sandboxed(&sandbox), window, cx);
			Root::new(preferences.insert(view).clone(), window, cx)
		});
		let preferences = preferences.expect("preferences");
		let tabs = ["tab Hosts", "tab Signing", "tab Identities", "tab Activity Log", "tab Git", "tab General"];
		for tab in tabs {
			Preferences::click(tab, cx);
			let shown = preferences.read_with(cx, |preferences, _| preferences.shown);
			assert_eq!(format!("tab {}", Preferences::TABS[shown].label), tab);
		}
	}

	#[test]
	fn open_identities_test_window_opens_on_that_tab_and_an_open_one_goes_there() {
		let sandbox = Sandbox::new();
		let mut cx = TestAppContext::single();
		cx.update(gpui_component::init);
		let gooey = Gooey::sandboxed(&sandbox);
		let shown = |cx: &mut TestAppContext| {
			cx.run_until_parked();
			let [window] = cx.windows()[..] else {
				panic!("not one window");
			};
			cx.update(|cx| {
				let preferences = Gooey::view::<Preferences>(window, cx).expect("preferences");
				Preferences::TABS[preferences.read(cx).shown].label
			})
		};
		cx.update(|cx| Preferences::open_identities(&gooey, cx));
		assert_eq!(shown(&mut cx), "Identities");
		let window = cx.windows()[0];
		let preferences = cx.update(|cx| Gooey::view::<Preferences>(window, cx));
		let preferences = preferences.expect("preferences");
		window.update(&mut cx, |_, window, cx| Preferences::show(&preferences, 0, window, cx)).expect("an open window");
		assert_eq!(shown(&mut cx), "General");
		cx.update(|cx| Preferences::open_identities(&gooey, cx));
		assert_eq!(shown(&mut cx), "Identities");
		// and the menu brings the window back as it was left
		cx.update(|cx| Preferences::open(&gooey, cx));
		assert_eq!(shown(&mut cx), "Identities");
	}

	#[test]
	fn open_test_second_time_brings_the_one_window_back_and_unreadable_settings_say_why() {
		let sandbox = Sandbox::new();
		let mut cx = TestAppContext::single();
		cx.update(gpui_component::init);
		let gooey = Gooey::sandboxed(&sandbox);
		for _ in 0..2 {
			cx.update(|cx| Preferences::open(&gooey, cx));
			cx.run_until_parked();
		}
		assert_eq!(cx.windows().len(), 1);
		let broken = Gooey { settings_file: Err(SettingsError::Read(ErrorKind::PermissionDenied)), ..gooey };
		let mut preferences = None;
		let (_, window) = cx.add_window_view(|window, cx| {
			let view = Preferences::new(broken, window, cx);
			Root::new(preferences.insert(view).clone(), window, cx)
		});
		let preferences = preferences.expect("preferences");
		// also not once i click a tab
		window.update(|window, cx| Preferences::show(&preferences, 0, window, cx));
		preferences.update(window, |preferences, cx| {
			preferences.change(|settings| settings.lines_unasked = true, cx);
			assert!(preferences.content.is_none());
		});
		window.run_until_parked();
		let said = "notice Couldn't read Gooey's settings: permission denied";
		assert!(window.debug_bounds(said).is_some());
	}

	#[test]
	fn open_test_window_that_closed_leaves_no_tab_behind_that_goes_on_looking_at_the_settings() {
		let sandbox = Sandbox::new();
		let mut cx = TestAppContext::single();
		cx.update(gpui_component::init);
		let gooey = Gooey::sandboxed(&sandbox);
		cx.update(|cx| Preferences::open(&gooey, cx));
		cx.run_until_parked();
		let window = cx.windows()[0];
		let (preferences, tab) = cx.update(|cx| {
			let preferences = Gooey::view::<Preferences>(window, cx).expect("preferences");
			let tab = preferences.read(cx).content.clone().expect("a tab");
			(preferences.downgrade(), tab.downgrade())
		});
		window.update(&mut cx, |_, window, _| window.remove_window()).expect("an open window");
		cx.run_until_parked();
		assert!(preferences.upgrade().is_none());
		assert!(tab.upgrade().is_none());
	}

	#[test]
	fn change_test_setting_is_on_disk_at_once_and_a_failed_save_is_said_until_the_next_one() {
		let sandbox = Sandbox::new();
		let folder = sandbox.root().join("support");
		fs::create_dir(&folder).expect("a folder");
		let path = folder.join("settings.json");
		let mut cx = TestAppContext::single();
		cx.update(gpui_component::init);
		let gooey = Gooey { settings_file: SettingsFile::open(path.clone()), ..Gooey::sandboxed(&sandbox) };
		let cx = cx.add_empty_window();
		let preferences = cx.update(|window, cx| Preferences::new(gooey, window, cx));
		let mode = |mode: u32| {
			let mode = fs::Permissions::from_mode(mode);
			fs::set_permissions(&folder, mode).expect("a mode that can be set");
		};
		let mut chosen = |interval: FetchInterval| {
			preferences.update(cx, |preferences, cx| preferences.change(|settings| settings.fetches = interval, cx));
			cx.run_until_parked();
			let notice = preferences.read_with(cx, |preferences, _| preferences.notice);
			(notice, cx.update(|_, cx| Settings::current(cx).fetches))
		};
		mode(0o500);
		let refused = Some(SettingsError::Write(ErrorKind::PermissionDenied));
		let failed = chosen(FetchInterval::Never);
		mode(0o700);
		assert_eq!(failed, (refused, FetchInterval::Never));
		let hour = FetchInterval::SixtyMinutes;
		assert_eq!(chosen(hour), (None, hour));
		assert_eq!(Settings::load(&path).map(|saved| saved.fetches), Ok(hour));
	}

	#[test]
	fn tabs_test_every_one_has_its_room_in_a_window_that_never_gets_wider() {
		let sandbox = Sandbox::new();
		let mut app = TestAppContext::single();
		let (_tab, mut cx) = Preferences::tab_in_window::<GeneralPreferences>(&sandbox, "General", &mut app);
		cx.run_until_parked();
		let mut end = px(0.);
		for tab in Preferences::TABS {
			let selector = Box::leak(format!("tab {}", tab.label).into_boxed_str());
			let place = cx.debug_bounds(selector).expect("a tab");
			assert!(place.left() >= end, "{} begins at {} and the one before it ends at {end}", tab.label, place.left());
			end = place.right();
		}
		assert!(end <= px(620.), "the last one ends at {end}");
	}
}
