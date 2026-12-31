#[cfg(feature = "debug-screen")]
pub mod pretend;

use {
	super::{Gooey, quitting::Quitting, repositories::RepositoriesView},
	crate::{
		activities::{Activities, Job, Stops},
		command::Runner,
		settings::Settings,
		update::{Update, UpdateError, Updater},
	},
	gpui::{
		AnyElement, App, AppContext, Global, InteractiveElement, IntoElement, ParentElement, Styled, Task, Text, Window,
		div,
	},
	gpui_component::{
		ActiveTheme, Sizable, StyledExt,
		button::{Button, ButtonVariants},
		v_flex,
	},
	gpui_kit_assets::IconName,
	std::{
		mem,
		path::PathBuf,
		sync::Arc,
		time::{Duration, SystemTime},
	},
};

/// what there is to say about a newer version of the app, while the sidebar shows what goes on
#[derive(Clone, Debug, Default, PartialEq, Eq)]
enum Stage {
	#[default]
	Quiet,
	Unchecked(UpdateError),
	Found(Update),
	NotInstalled(Update, UpdateError),
	/// the new version is at this place and runs from the next start on
	Installed(Update, PathBuf),
}

/// what every window says about a newer version of the app
#[derive(Debug)]
pub struct Updates {
	runner: Arc<Runner>,
	updater: Arc<Updater>,
	stage: Stage,
	/// what went wrong the last time, for whoever asks the sidebar about it
	trouble: Stage,
	/// whether i asked for the check that runs, and so want to hear at once why it fails
	is_asked: bool,
}

impl Global for Updates {}

impl Updates {
	/// the name of it all among what goes on, because only one of a check and an update makes sense at a time
	const KEY: &'static str = "update";
	/// how old the last answer gets before github is asked again
	const DAY: Duration = Duration::from_secs(24 * 60 * 60);
	/// how often it is looked whether it is time, because a mac that sleeps does not count the hours, and one that
	/// was offline hears of it soon after
	const LOOKS: Duration = Duration::from_secs(60 * 60);

	fn new(runner: Arc<Runner>, updater: Updater) -> Self {
		Self { runner, updater: Arc::new(updater), stage: Stage::Quiet, trouble: Stage::Quiet, is_asked: false }
	}

	/// gets ready to check, and does so by itself when the app starts and once a day, unless i turned that off
	pub fn begin(runner: Arc<Runner>, cx: &mut App) {
		let Some(updater) = Updater::new() else {
			return;
		};
		// one that runs from cargo is no app that an update could take the place of, and the end-to-end tests must
		// not reach the network
		let is_app = updater.has_bundle();
		let updates = Self::new(runner, updater);
		let updater = Arc::clone(&updates.updater);
		cx.set_global(updates);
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
					let check = cx.update(Self::check);
					if check.await {
						answered = Some(SystemTime::now());
					}
				}
				cx.background_executor().timer(Self::LOOKS).await;
			}
		})
		.detach();
	}

	/// the check of the menu, in a window to work in, because its sidebar is what says how it goes
	pub fn ask(gooey: &Gooey, cx: &mut App) {
		gooey.show_window(None, cx);
		Self::check_as_asked(cx);
	}

	fn check_as_asked(cx: &mut App) {
		// the card says already what there is to say
		if !cx.has_global::<Self>() || matches!(cx.global::<Self>().stage, Stage::Installed(..)) {
			return;
		}
		cx.global_mut::<Self>().is_asked = true;
		// whatever an earlier check found makes room for the new answer
		Self::tell(Stage::Quiet, cx);
		Self::check(cx).detach();
	}

	/// asks github for a newer version, and says whether there was an answer
	fn check(cx: &mut App) -> Task<bool> {
		// one that runs already has the answer soon, and an update that is on its way is the answer
		if !cx.has_global::<Self>() || Activities::runs(Self::KEY, cx) {
			return Task::ready(false);
		}
		let Self { runner, updater, .. } = cx.global::<Self>();
		let (runner, updater) = (Arc::clone(runner), Arc::clone(updater));
		let job = Self::job(String::from("Checking for updates\u{2026}"), String::from("Couldn't check for updates"));
		let answer = Activities::start(
			job,
			&runner,
			cx,
			move |work| async move { updater.check(&work).await },
			|found| match found {
				Some(update) => format!("Gooey {} is out", update.version),
				None => String::from("No updates found"),
			},
		);
		cx.spawn(async move |cx| {
			let answer = answer.await;
			let is_answered = matches!(answer, Some(Ok(_)));
			cx.update(|cx| {
				let is_asked = mem::take(&mut cx.global_mut::<Self>().is_asked);
				match answer {
					// an update that has gone wrong or waits for the restart is not talked over
					Some(Ok(Some(update)))
						if !matches!(cx.global::<Self>().stage, Stage::NotInstalled(..) | Stage::Installed(..)) =>
					{
						Self::tell(Stage::Found(update), cx);
					}
					// there is nothing new, and the check that failed before is made up for
					Some(Ok(None)) if matches!(cx.global::<Self>().stage, Stage::Unchecked(_)) => Self::tell(Stage::Quiet, cx),
					Some(Err(error)) => Self::went_wrong(Stage::Unchecked(error), is_asked, cx),
					_ => {}
				}
			});
			is_answered
		})
	}

	/// puts the new version in the place of this one and starts it, once every change of mine is over
	fn install(update: Update, cx: &mut App) {
		// a second click can come before the window is drawn anew
		if !cx.has_global::<Self>() || Activities::runs(Self::KEY, cx) {
			return;
		}
		let Self { runner, updater, .. } = cx.global::<Self>();
		let (runner, updater) = (Arc::clone(runner), Arc::clone(updater));
		Self::tell(Stage::Quiet, cx);
		let version = update.version.to_string();
		let job = Self::job(format!("Downloading Gooey {version}\u{2026}"), format!("Couldn't update to Gooey {version}"));
		let (wanted, installer) = (update.clone(), Arc::clone(&updater));
		let installed = Activities::start(
			job,
			&runner,
			cx,
			move |work| async move { installer.install(&wanted, &work).await },
			move |_| format!("Installed Gooey {version}"),
		);
		cx.spawn(async move |cx| {
			let installed = installed.await;
			cx.update(|cx| match installed {
				Some(Ok(app)) => {
					Self::tell(Stage::Installed(update, app.clone()), cx);
					Quitting::ask_to_restart(app, cx);
				}
				Some(Err(error)) => Self::went_wrong(Stage::NotInstalled(update, error), true, cx),
				// it can have been stopped with half of the new version unpacked
				None => cx.background_spawn(async move { updater.clean_up() }).detach(),
			});
		})
		.detach();
	}

	fn job(doing: String, failed: String) -> Job {
		let explain = |cx: &mut App| Self::tell(cx.global::<Self>().trouble.clone(), cx);
		let icon = IconName::CloudDownload;
		Job { key: Self::KEY.into(), icon, doing, failed, stops: Stops::AtOnce, explain: Some(explain) }
	}

	/// keeps the reason for whoever asks the sidebar, and says it at once where i wait for it
	fn went_wrong(trouble: Stage, is_told: bool, cx: &mut App) {
		cx.global_mut::<Self>().trouble = trouble.clone();
		if is_told {
			Self::tell(trouble, cx);
		}
	}

	/// no window watches this, so each of them is drawn anew
	fn tell(stage: Stage, cx: &mut App) {
		if cx.has_global::<Self>() {
			cx.global_mut::<Self>().stage = stage;
			cx.refresh_windows();
		}
	}

	/// takes the card away, and what the sidebar has about the same failure
	fn dismiss(cx: &mut App) {
		Self::tell(Stage::Quiet, cx);
		Activities::dismiss(Self::KEY, cx);
	}

	fn button(id: &'static str, label: &'static str, click: impl Fn(&mut App) + 'static) -> Button {
		let button = Button::new(id).debug_selector(move || String::from(id)).label(label).small();
		button.on_click(move |_, _: &mut Window, cx| click(cx))
	}

	/// how it stands as one of the cards over the lower edge of a window, with what can be done about it
	pub fn card(cx: &App) -> Option<AnyElement> {
		let Self { updater, stage, .. } = cx.try_global::<Self>()?;
		let current = &updater.current;
		let away = |label| Self::button("dismiss-update", label, Self::dismiss).custom(Gooey::quiet(cx));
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
			Stage::Unchecked(error) => (
				String::from("Couldn't check for updates"),
				error.to_string(),
				vec![away("Dismiss"), Self::button("check-again", "Try Again", Self::check_as_asked)],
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
				(title, words, buttons)
			}
			Stage::NotInstalled(update, error) => (
				format!("Couldn't update to Gooey {}", update.version),
				error.to_string(),
				vec![away("Dismiss"), news(update), install("Try Again", update)],
			),
			Stage::Installed(update, app) => {
				let app = app.clone();
				let restart = move |cx: &mut App| Quitting::ask_to_restart(app.clone(), cx);
				(
					format!("Gooey {} is installed", update.version),
					String::from("It runs once Gooey restarts"),
					vec![Self::button("restart", "Restart", restart).primary()],
				)
			}
		};
		let is_wrong = matches!(stage, Stage::Unchecked(_) | Stage::NotInstalled(..));
		let theme = cx.theme();
		let color = if is_wrong { theme.danger } else { theme.muted_foreground };
		let said = v_flex()
			.flex_1()
			.min_w_0()
			.gap_1()
			.child(div().font_medium().child(Text::new("update".into(), title.into())))
			.child(div().text_color(color).child(Text::new("update-words".into(), words.into())));
		let card = RepositoriesView::card(cx).w_full().debug_selector(|| String::from("update card"));
		Some(card.child(said).children(buttons).into_any_element())
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{Stage, Updates},
		crate::{
			activities::{Activities, Standing},
			sandbox::Sandbox,
			ui::{CheckForUpdates, Gooey, activity_panel::ActivityPanel, main_window::MainWindow, preferences::Preferences},
			update::{UpdateError, Updater},
		},
		gpui::{App, AppContext, Modifiers, TestAppContext, VisualTestContext},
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
				cx.set_global(Self::new(Arc::clone(sandbox.runner()), updater));
				gooey.open_windows_when_asked(cx);
			});
			let (_, cx) = app.add_window_view(|window, cx| {
				let main = cx.new(|cx| MainWindow::new(gooey.runner, gooey.settings_file, None, window, cx));
				Root::new(main, window, cx)
			});
			cx
		}

		fn now(cx: &mut VisualTestContext) -> Stage {
			cx.update(|_, cx| cx.global::<Self>().stage.clone())
		}

		/// how it stands once whatever runs is over
		fn settled(cx: &mut VisualTestContext) -> Stage {
			Preferences::until(cx, |cx| !cx.update(|_, cx| Activities::runs(Self::KEY, cx)));
			cx.run_until_parked();
			Self::now(cx)
		}

		/// the check of the menu
		fn asked(cx: &mut VisualTestContext) -> Stage {
			cx.dispatch_action(CheckForUpdates);
			cx.run_until_parked();
			Self::settled(cx)
		}

		/// what the sidebar says about it
		fn told(cx: &mut VisualTestContext) -> Option<(String, Standing)> {
			let words = |cx: &App| {
				let activity = Activities::all(cx).last()?;
				Some((activity.words.clone(), activity.standing))
			};
			cx.update(|_, cx| words(cx))
		}

		fn click(button: &'static str, cx: &mut VisualTestContext) {
			ActivityPanel::settle(cx);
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
			let look = cx.update(|_, cx| Self::check(cx));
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
		assert_eq!(Updates::told(cx), None);
		assert_eq!(Updates::asked(cx), Stage::Quiet);
		assert_eq!(Updates::told(cx), Some((String::from("No updates found"), Standing::Over)));
		assert!(!Updates::is_shown(cx));
		sandbox.set_curl("exit 6");
		let failed = Stage::Unchecked(UpdateError::Unreachable);
		assert_eq!(Updates::asked(cx), failed);
		// what the card and the sidebar say is one failure, so it goes from both
		Updates::click("dismiss-update", cx);
		assert_eq!((Updates::now(cx), Updates::told(cx)), (Stage::Quiet, None));
		assert!(!Updates::is_shown(cx));
		assert_eq!(Updates::asked(cx), failed);
		// and once github is back, the button of the card is enough
		Updater::release(&sandbox, &[("v1.2.0", "Gooey.zip")]);
		Updates::click("check-again", cx);
		assert!(matches!(Updates::settled(cx), Stage::Found(update) if update.version.to_string() == "1.2.0"));
	}

	#[test]
	fn check_test_one_that_nobody_asked_for_leaves_it_to_the_sidebar_unless_there_is_something_new() {
		let sandbox = Sandbox::new();
		let mut app = TestAppContext::single();
		let updater = Updater::beside(&sandbox, "1.0.0", &[("v1.0.0", "Gooey.zip")]);
		let cx = Updates::started(&sandbox, updater, &mut app);
		assert!(Updates::looked(cx));
		assert!(!Updates::is_shown(cx));
		sandbox.set_curl("exit 6");
		assert!(!Updates::looked(cx));
		assert!(!Updates::is_shown(cx));
		assert_eq!(Updates::told(cx), Some((String::from("Couldn't check for updates"), Standing::Failed)));
		Updates::click("explain update", cx);
		assert_eq!(Updates::now(cx), Stage::Unchecked(UpdateError::Unreachable));
		Updates::click("dismiss-update", cx);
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
		let updater = cx.update(|_, cx| Arc::clone(&cx.global::<Updates>().updater));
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

	#[test]
	fn check_test_stop_ends_one_that_hangs_and_counts_as_no_answer() {
		let sandbox = Sandbox::new();
		let mut app = TestAppContext::single();
		let updater = Updater::beside(&sandbox, "1.0.0", &[]);
		let cx = Updates::started(&sandbox, updater, &mut app);
		sandbox.set_curl("sleep 60");
		let check = cx.update(|_, cx| Updates::check(cx));
		let answered = Rc::new(Cell::new(None));
		let told = Rc::clone(&answered);
		cx.update(|_, cx| cx.spawn(async move |_| told.set(Some(check.await))).detach());
		cx.run_until_parked();
		assert_eq!(Updates::told(cx), Some((String::from("Checking for updates\u{2026}"), Standing::Runs)));
		Updates::click("stop update", cx);
		assert_eq!(Updates::settled(cx), Stage::Quiet);
		assert_eq!(Updates::told(cx), Some((String::from("Stopped"), Standing::Over)));
		assert_eq!(answered.get(), Some(false));
	}

	#[test]
	fn install_test_stop_leaves_the_app_as_it_is() {
		let sandbox = Sandbox::new();
		let mut app = TestAppContext::single();
		let (updater, update) = Updater::installed(&sandbox);
		let cx = Updates::started(&sandbox, updater, &mut app);
		let mut restarted = cx.expect_restart();
		sandbox.set_curl("sleep 60");
		cx.update(|_, cx| Updates::install(update, cx));
		cx.run_until_parked();
		Updates::click("stop update", cx);
		assert_eq!(Updates::settled(cx), Stage::Quiet);
		let updater = cx.update(|_, cx| Arc::clone(&cx.global::<Updates>().updater));
		assert_eq!(updater.mark().as_deref(), Some("old"));
		assert!(matches!(restarted.try_recv(), Ok(None)), "nothing was installed");
	}
}
