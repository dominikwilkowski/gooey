use {
	super::{Gooey, quitting::Quitting, repositories::RepositoriesView},
	crate::{
		command::Runner,
		settings::Settings,
		update::{Update, UpdateError, Updater},
	},
	gpui::{
		AnyElement, App, AppContext, Global, InteractiveElement, IntoElement, ParentElement, Styled, Task, Text, Window,
		div, prelude::FluentBuilder,
	},
	gpui_component::{
		ActiveTheme, Sizable, StyledExt,
		button::{Button, ButtonVariants},
		progress::Progress,
		v_flex,
	},
	std::{
		path::PathBuf,
		sync::Arc,
		time::{Duration, SystemTime},
	},
};

/// how far the app is with a newer version of itself
#[derive(Clone, Debug, Default, PartialEq, Eq)]
enum Stage {
	#[default]
	Quiet,
	/// i asked, while a check that nobody asked for is never seen
	Checking,
	Latest,
	Unchecked(UpdateError),
	Found(Update),
	Installing(Update),
	NotInstalled(Update, UpdateError),
	/// the new version is at this place and runs from the next start on
	Installed(Update, PathBuf),
}

/// what every window says about a newer version of the app
#[derive(Debug)]
pub struct Updates {
	updater: Arc<Updater>,
	stage: Stage,
}

impl Global for Updates {}

impl Updates {
	/// how old the last answer gets before github is asked again
	const DAY: Duration = Duration::from_secs(24 * 60 * 60);
	/// how often it is looked whether it is time, because a mac that sleeps does not count the hours, and one that
	/// was offline hears of it soon after
	const LOOKS: Duration = Duration::from_secs(60 * 60);

	/// gets ready to check, and does so by itself when the app starts and once a day, unless i turned that off
	pub fn begin(runner: Arc<Runner>, cx: &mut App) {
		let Some(updater) = Updater::new(runner) else {
			return;
		};
		// one that runs from cargo is no app that an update could take the place of, and the end-to-end tests must
		// not reach the network
		let is_app = updater.has_bundle();
		let updater = Arc::new(updater);
		cx.set_global(Self { updater: Arc::clone(&updater), stage: Stage::Quiet });
		if !is_app {
			return;
		}
		let cleaned = cx.background_spawn(async move { updater.clean_up() });
		cx.spawn(async move |cx| {
			// before anything can be unpacked into the same folder
			cleaned.await;
			let mut answered = None::<SystemTime>;
			loop {
				// a clock that was set back says nothing about how old the answer is
				let is_old = answered.is_none_or(|last| last.elapsed().map_or(true, |age| age >= Self::DAY));
				if is_old && cx.update(|cx| !Settings::current(cx).skips_updates) {
					let look = cx.update(Self::look);
					if look.await {
						answered = Some(SystemTime::now());
					}
				}
				cx.background_executor().timer(Self::LOOKS).await;
			}
		})
		.detach();
	}

	/// checks without a word unless there is something new, and says whether github answered
	fn look(cx: &mut App) -> Task<bool> {
		let Some(updater) = Self::updater(cx) else {
			return Task::ready(false);
		};
		let answer = cx.background_spawn(async move { updater.check().await });
		cx.spawn(async move |cx| {
			let answer = answer.await;
			let is_answered = answer.is_ok();
			if let Ok(Some(update)) = answer {
				cx.update(|cx| {
					// an update that is on its way, or has gone wrong, is not talked over
					let is_busy =
						matches!(Self::stage(cx), Some(Stage::Installing(_) | Stage::NotInstalled(..) | Stage::Installed(..)));
					if !is_busy {
						Self::tell(Stage::Found(update), cx);
					}
				});
			}
			is_answered
		})
	}

	/// the check of the menu, which always says how it went, in a window to work in
	pub fn ask(gooey: &Gooey, cx: &mut App) {
		gooey.show_window(None, cx);
		Self::check(cx);
	}

	fn check(cx: &mut App) {
		let Some(updater) = Self::updater(cx) else {
			return;
		};
		// the card says already what there is to say
		if let Some(Stage::Checking | Stage::Installing(_) | Stage::Installed(..)) = Self::stage(cx) {
			return;
		}
		Self::tell(Stage::Checking, cx);
		let answer = cx.background_spawn(async move { updater.check().await });
		cx.spawn(async move |cx| {
			let stage = match answer.await {
				Ok(Some(update)) => Stage::Found(update),
				Ok(None) => Stage::Latest,
				Err(error) => Stage::Unchecked(error),
			};
			cx.update(|cx| {
				// the check of the day can have been faster, and i can have gone on from what it found
				if Self::stage(cx) == Some(&Stage::Checking) {
					Self::tell(stage, cx);
				}
			});
		})
		.detach();
	}

	/// puts the new version in the place of this one and starts it, once every change of mine is over
	fn install(update: Update, cx: &mut App) {
		let Some(updater) = Self::updater(cx) else {
			return;
		};
		// a second click can come before the window is drawn anew
		if matches!(Self::stage(cx), Some(Stage::Installing(_) | Stage::Installed(..))) {
			return;
		}
		Self::tell(Stage::Installing(update.clone()), cx);
		let wanted = update.clone();
		let installed = cx.background_spawn(async move { updater.install(&wanted).await });
		cx.spawn(async move |cx| {
			let installed = installed.await;
			cx.update(|cx| match installed {
				Ok(app) => {
					Self::tell(Stage::Installed(update, app.clone()), cx);
					Quitting::ask_to_restart(app, cx);
				}
				Err(error) => Self::tell(Stage::NotInstalled(update, error), cx),
			});
		})
		.detach();
	}

	fn updater(cx: &App) -> Option<Arc<Updater>> {
		cx.try_global::<Self>().map(|updates| Arc::clone(&updates.updater))
	}

	fn stage(cx: &App) -> Option<&Stage> {
		cx.try_global::<Self>().map(|updates| &updates.stage)
	}

	/// no window watches this, so each of them is drawn anew
	fn tell(stage: Stage, cx: &mut App) {
		if cx.has_global::<Self>() {
			cx.global_mut::<Self>().stage = stage;
			cx.refresh_windows();
		}
	}

	fn button(id: &'static str, label: &'static str, click: impl Fn(&mut App) + 'static) -> Button {
		let button = Button::new(id).debug_selector(move || String::from(id)).label(label).small();
		button.on_click(move |_, _: &mut Window, cx| click(cx))
	}

	/// how it stands as one of the cards over the lower edge of a window, with what can be done about it
	pub fn card(cx: &App) -> Option<AnyElement> {
		let Self { updater, stage } = cx.try_global::<Self>()?;
		let current = &updater.current;
		let away =
			|label| Self::button("dismiss-update", label, |cx| Self::tell(Stage::Quiet, cx)).custom(Gooey::quiet(cx));
		let news = |update: &Update| {
			let page = update.page();
			Self::button("show-update", "What's New", move |cx| cx.open_url(&page))
		};
		let install = |label, update: &Update| {
			let update = update.clone();
			Self::button("install-update", label, move |cx| Self::install(update.clone(), cx)).primary()
		};
		let (title, words, buttons) = match stage {
			Stage::Quiet => return None,
			Stage::Checking => (String::from("Checking for updates\u{2026}"), None, Vec::new()),
			Stage::Latest => {
				(String::from("You have the latest version"), Some(format!("Gooey {current}")), vec![away("Dismiss")])
			}
			Stage::Unchecked(error) => (
				String::from("Couldn't check for updates"),
				Some(error.to_string()),
				vec![away("Dismiss"), Self::button("check-again", "Try Again", Self::check)],
			),
			Stage::Found(update) => {
				let title = format!("Gooey {} is out", update.version);
				let mut words = format!("You have {current}");
				let mut buttons = vec![away("Later")];
				if update.can_install() {
					buttons.extend([news(update), install("Update", update)]);
				} else {
					words.push_str(". This is a local build, so it can't update itself");
					buttons.push(news(update).label("Download").primary());
				}
				(title, Some(words), buttons)
			}
			Stage::Installing(update) => (format!("Downloading Gooey {}\u{2026}", update.version), None, Vec::new()),
			Stage::NotInstalled(update, error) => (
				format!("Couldn't update to Gooey {}", update.version),
				Some(error.to_string()),
				vec![away("Dismiss"), news(update), install("Try Again", update)],
			),
			Stage::Installed(update, app) => {
				let app = app.clone();
				let restart = move |cx: &mut App| Quitting::ask_to_restart(app.clone(), cx);
				(
					format!("Gooey {} is installed", update.version),
					Some(String::from("It runs once Gooey restarts")),
					vec![Self::button("restart", "Restart", restart).primary()],
				)
			}
		};
		let is_wrong = matches!(stage, Stage::Unchecked(_) | Stage::NotInstalled(..));
		let is_busy = matches!(stage, Stage::Checking | Stage::Installing(_));
		let theme = cx.theme();
		let color = if is_wrong { theme.danger } else { theme.muted_foreground };
		let words = words.map(|words| div().text_color(color).child(Text::new("update-words".into(), words.into())));
		let said = v_flex()
			.flex_1()
			.min_w_0()
			.gap_1()
			.child(div().font_medium().child(Text::new("update".into(), title.into())))
			.children(words)
			.when(is_busy, |said| said.child(Progress::new("updating").xsmall().loading(true).value(100.)));
		let card = RepositoriesView::card(cx).w_full().debug_selector(|| String::from("update card"));
		Some(card.child(said).children(buttons).into_any_element())
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{Stage, Updates},
		crate::{
			sandbox::Sandbox,
			ui::{CheckForUpdates, Gooey, main_window::MainWindow, preferences::Preferences},
			update::{UpdateError, Updater},
		},
		gpui::{AppContext, Modifiers, TestAppContext, VisualTestContext},
		gpui_component::Root,
		std::{cell::Cell, rc::Rc, sync::Arc},
	};

	impl Updates {
		/// a window to work in, and an app that has not looked for an update yet
		fn started<'cx>(sandbox: &Sandbox, updater: Updater, app: &'cx mut TestAppContext) -> &'cx mut VisualTestContext {
			app.executor().allow_parking();
			let gooey = Gooey::sandboxed(sandbox);
			app.update(|cx| {
				gpui_component::init(cx);
				cx.bind_keys(Gooey::keys());
				cx.set_global(Self { updater: Arc::new(updater), stage: Stage::Quiet });
				gooey.open_windows_when_asked(cx);
			});
			let (_, cx) = app.add_window_view(|window, cx| {
				let main = cx.new(|cx| MainWindow::new(gooey.runner, gooey.settings_file, None, window, cx));
				Root::new(main, window, cx)
			});
			cx
		}

		fn now(cx: &mut VisualTestContext) -> Stage {
			cx.update(|_, cx| Self::stage(cx).cloned().expect("updates"))
		}

		/// how it stands once whatever runs is over
		fn settled(cx: &mut VisualTestContext) -> Stage {
			Preferences::until(cx, |cx| !matches!(Self::now(cx), Stage::Checking | Stage::Installing(_)));
			Self::now(cx)
		}

		/// the check of the menu
		fn asked(cx: &mut VisualTestContext) -> Stage {
			cx.dispatch_action(CheckForUpdates);
			cx.run_until_parked();
			Self::settled(cx)
		}

		fn click(button: &'static str, cx: &mut VisualTestContext) {
			let button = cx.debug_bounds(button).expect("a button");
			cx.simulate_click(button.center(), Modifiers::none());
			cx.run_until_parked();
		}

		fn is_shown(cx: &mut VisualTestContext) -> bool {
			cx.run_until_parked();
			cx.debug_bounds("update card").is_some()
		}

		/// the check that nobody asked for
		fn looked(cx: &mut VisualTestContext) -> bool {
			let look = cx.update(|_, cx| Self::look(cx));
			let answered = Rc::new(Cell::new(None));
			let told = Rc::clone(&answered);
			cx.update(|_, cx| cx.spawn(async move |_| told.set(Some(look.await))).detach());
			Preferences::until(cx, |_| answered.get().is_some());
			answered.get().expect("an answer")
		}
	}

	#[test]
	fn check_test_menu_always_says_how_it_went_also_when_there_is_nothing_new() {
		let sandbox = Sandbox::new();
		let mut app = TestAppContext::single();
		let updater = Updater::beside(&sandbox, "1.1.0", &[("v1.1.0", "Gooey.zip")]);
		let cx = Updates::started(&sandbox, updater, &mut app);
		assert!(!Updates::is_shown(cx));
		assert_eq!(Updates::asked(cx), Stage::Latest);
		assert!(Updates::is_shown(cx));
		Updates::click("dismiss-update", cx);
		assert_eq!(Updates::now(cx), Stage::Quiet);
		assert!(!Updates::is_shown(cx));
		sandbox.set_curl("exit 6");
		assert_eq!(Updates::asked(cx), Stage::Unchecked(UpdateError::Unreachable));
		// and once github is back, the button of the card is enough
		Updater::release(&sandbox, &[("v1.2.0", "Gooey.zip")]);
		Updates::click("check-again", cx);
		assert!(matches!(Updates::settled(cx), Stage::Found(update) if update.version.to_string() == "1.2.0"));
	}

	#[test]
	fn look_test_check_of_the_day_only_speaks_up_when_there_is_something_new() {
		let sandbox = Sandbox::new();
		let mut app = TestAppContext::single();
		let updater = Updater::beside(&sandbox, "1.0.0", &[("v1.0.0", "Gooey.zip")]);
		let cx = Updates::started(&sandbox, updater, &mut app);
		assert!(Updates::looked(cx));
		assert!(!Updates::is_shown(cx));
		sandbox.set_curl("exit 6");
		assert!(!Updates::looked(cx));
		assert!(!Updates::is_shown(cx));
		Updater::release(&sandbox, &[("v1.1.0", "Gooey.zip")]);
		assert!(Updates::looked(cx));
		assert!(Updates::is_shown(cx));
		// a copy that can't update itself sends me to the page of the release
		assert!(cx.debug_bounds("install-update").is_none());
		Updates::click("show-update", cx);
		let page = "https://github.com/dominikwilkowski/gooey/releases/tag/v1.1.0";
		assert_eq!(cx.opened_url().as_deref(), Some(page));
	}

	#[test]
	fn install_test_new_version_is_in_place_before_the_app_restarts_as_it() {
		let sandbox = Sandbox::new();
		let mut app = TestAppContext::single();
		let (updater, update) = Updater::installed(&sandbox);
		let cx = Updates::started(&sandbox, updater, &mut app);
		let mut restarted = cx.expect_restart();
		cx.update(|_, cx| Updates::tell(Stage::Found(update.clone()), cx));
		cx.run_until_parked();
		Updates::click("install-update", cx);
		let place = sandbox.root().join("installed/Gooey.app");
		assert_eq!(Updates::settled(cx), Stage::Installed(update, place.clone()));
		cx.run_until_parked();
		let (app, arguments) = restarted.try_recv().expect("an app that restarts").expect("a restart");
		assert_eq!((app, arguments.len()), (Some(place), 0));
		let updater = cx.update(|_, cx| Updates::updater(cx)).expect("an updater");
		assert_eq!(updater.mark().as_deref(), Some("new"));
	}

	#[test]
	fn install_test_failure_stays_in_sight_and_no_check_of_the_day_talks_over_it() {
		let sandbox = Sandbox::new();
		let mut app = TestAppContext::single();
		let (updater, update) = Updater::installed(&sandbox);
		let cx = Updates::started(&sandbox, updater, &mut app);
		let mut restarted = cx.expect_restart();
		sandbox.set_curl("exit 28");
		cx.update(|_, cx| Updates::install(update.clone(), cx));
		let failed = Stage::NotInstalled(update, UpdateError::Unreachable);
		assert_eq!(Updates::settled(cx), failed);
		Updater::release(&sandbox, &[("v1.2.0", "Gooey.zip")]);
		assert!(Updates::looked(cx));
		assert_eq!(Updates::now(cx), failed);
		assert!(Updates::is_shown(cx));
		assert!(matches!(restarted.try_recv(), Ok(None)), "nothing was installed");
	}
}
