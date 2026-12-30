use {
	super::{
		clearing::{Old, Weight},
		preferences::Preferences,
	},
	crate::{
		command::{Age, LogError, Runner},
		settings::Settings,
	},
	gpui::{
		App, AppContext, Context, Entity, InteractiveElement, IntoElement, ParentElement, Render, SharedString, Styled,
		Task, WeakEntity, Window, div, px,
	},
	gpui_component::{
		ActiveTheme, Disableable, IndexPath, Sizable,
		button::Button,
		searchable_list::{SearchableListItem, SearchableVec},
		select::{Select, SelectEvent, SelectState},
		v_flex,
	},
	jiff::{ZonedDateTime, civil::Date},
	std::sync::Arc,
};

/// for how long the log is kept, where no age is forever
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Kept(Option<Age>);

impl Kept {
	const ALL: [Self; 4] = [Self(None), Self(Some(Age::Year)), Self(Some(Age::Quarter)), Self(Some(Age::Month))];
}

impl SearchableListItem for Kept {
	type Value = Option<Age>;

	fn title(&self) -> SharedString {
		match self.0 {
			None => "Forever".into(),
			Some(age) => format!("{age:#}").into(),
		}
	}

	fn value(&self) -> &Option<Age> {
		&self.0
	}
}

/// the tab that says for how long the activity log is kept and how much room it takes, and clears it
pub struct ActivityPreferences {
	/// not held, because the window holds this tab, and the two would keep each other after it closed
	preferences: WeakEntity<Preferences>,
	runner: Result<Arc<Runner>, LogError>,
	kept: Entity<SelectState<SearchableVec<Kept>>>,
	/// nothing until the folder of the log was looked at
	size: Option<Result<u64, LogError>>,
	weighing: Option<Task<()>>,
	/// the look at what a length that was just chosen would take, which a newer choice replaces
	choosing: Option<Task<()>>,
}

impl ActivityPreferences {
	/// how wide the list to choose from is, as on the first tab
	const CHOICE: f32 = 200.;
	/// the undo of a removed worktree asks the log for the removal, so it goes with the line of it
	const UNDO: &str = "Undo can't bring back a removed worktree once its entry is gone from the log, so keep the log at least as long as the undo history (General tab)";

	pub fn open(
		preferences: &Entity<Preferences>,
		runner: Result<Arc<Runner>, LogError>,
		window: &mut Window,
		cx: &mut App,
	) -> Entity<Self> {
		cx.new(|cx| {
			let chosen = Settings::current(cx).log_kept;
			let place = Kept::ALL.iter().position(|kept| kept.0 == chosen);
			let kept = cx.new(|cx| {
				let choices = SearchableVec::new(Kept::ALL);
				SelectState::new(choices, place.map(IndexPath::new), window, cx)
			});
			cx.subscribe_in(&kept, window, |this: &mut Self, _, event: &SelectEvent<_>, window, cx| {
				if let SelectEvent::Confirm(Some(chosen)) = event {
					this.choose(*chosen, window, cx);
				}
			})
			.detach();
			// i come back here from the window in which i cleared the log
			cx.observe_window_activation(window, |this: &mut Self, window, cx| {
				if window.is_window_active() {
					this.weigh(cx);
				}
			})
			.detach();
			let mut activity =
				Self { preferences: preferences.downgrade(), runner, kept, size: None, weighing: None, choosing: None };
			activity.weigh(cx);
			activity
		})
	}

	fn weigh(&mut self, cx: &mut Context<Self>) {
		let runner = self.runner.clone();
		let size = cx.background_spawn(async move { runner?.log().size() });
		self.weighing = Some(cx.spawn(async move |this, cx| {
			let size = size.await;
			// the tab may be closed by now
			this
				.update(cx, |this, cx| {
					this.size = Some(size);
					cx.notify();
				})
				.ok();
		}));
	}

	/// keeps the log for the length that was chosen in the list, which asks first where days go at once, because
	/// nothing brings them back
	fn choose(&mut self, chosen: Option<Age>, window: &mut Window, cx: &mut Context<Self>) {
		// a newer choice ends the look that an older one still takes at the log
		self.choosing = None;
		if chosen == Settings::current(cx).log_kept {
			return;
		}
		let (Some(age), Ok(runner)) = (chosen, self.runner.clone()) else {
			// forever takes nothing, and neither does any length where there is no log
			return self.keep(chosen, window, cx);
		};
		let today = ZonedDateTime::now().date();
		let old = cx.background_spawn(async move { Old::read(runner.log(), age, today) });
		self.choosing = Some(cx.spawn_in(window, async move |this, cx| {
			let old = old.await;
			// the tab may be closed by now, and then nothing was chosen
			this
				.update_in(cx, |this, window, cx| match old {
					Ok(old) if old.is_empty() => this.keep(chosen, window, cx),
					Ok(old) => {
						// the length stays what it was until the red button is pressed, however the question is closed
						this.show(window, cx);
						// held for as long as the question stands, which it still does once the window shows another tab
						let tab = cx.entity();
						old.ask_to_keep_for(window, cx, move |before, window, cx| {
							tab.update(cx, |this, cx| {
								this.keep(chosen, window, cx);
								this.clear(before, cx);
							});
						});
					}
					// nobody knows what a log that can't be read would lose
					Err(error) => {
						this.show(window, cx);
						this.fail(error, cx);
					}
				})
				.ok();
		}));
	}

	/// saves for how long the log is kept
	fn keep(&mut self, kept: Option<Age>, window: &mut Window, cx: &mut Context<Self>) {
		let change = move |settings: &mut Settings| settings.log_kept = kept;
		self.preferences.update(cx, |preferences, cx| preferences.change(change, cx)).ok();
		self.show(window, cx);
	}

	/// the list shows the length that the settings hold, which is not the one that was chosen in it until that is
	/// saved
	fn show(&mut self, window: &mut Window, cx: &mut Context<Self>) {
		let kept = Settings::current(cx).log_kept;
		self.kept.update(cx, |list, cx| list.set_selected_value(&kept, window, cx));
	}

	/// asks the question of the window that shows the log
	fn ask_to_clear(&mut self, window: &mut Window, cx: &mut Context<Self>) {
		let Ok(runner) = self.runner.clone() else {
			return;
		};
		Old::ask_in(runner, window, cx, |this, before, cx| match before {
			Ok(before) => this.clear(before, cx),
			Err(error) => this.fail(error, cx),
		});
	}

	/// clears in the background, and weighs what is left once that is over
	fn clear(&mut self, before: Date, cx: &mut Context<Self>) {
		let Ok(runner) = self.runner.clone() else {
			return;
		};
		let clearing = cx.background_spawn(async move { runner.log().clear(before) });
		cx.spawn(async move |this, cx| {
			let cleared = clearing.await;
			// the tab may be closed by now, and the days are gone all the same
			this
				.update(cx, |this, cx| match cleared {
					Ok(()) => this.weigh(cx),
					Err(error) => this.fail(error, cx),
				})
				.ok();
		})
		.detach();
	}

	/// says why the log could not be read or cleared, where its size stands otherwise
	fn fail(&mut self, error: LogError, cx: &mut Context<Self>) {
		self.size = Some(Err(error));
		cx.notify();
	}

	fn words(&self) -> String {
		match self.size {
			None => String::new(),
			Some(Ok(size)) => format!("The log takes up {}", Weight(size)),
			Some(Err(error)) => error.to_string(),
		}
	}
}

impl Render for ActivityPreferences {
	fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
		let muted = cx.theme().muted_foreground;
		let kept = v_flex()
			.gap_1()
			.child(
				Preferences::line(
					Select::new(&self.kept).accessibility_label("Keep the log:").w(px(Self::CHOICE)).menu_width(px(Self::CHOICE)),
				)
				.debug_selector(|| String::from("log-kept")),
			)
			.child(div().text_color(muted).child(Self::UNDO));
		let clear = Button::new("clear-now")
			.debug_selector(|| String::from("clear-now"))
			.label("Clear Now\u{2026}")
			.small()
			.disabled(self.runner.is_err())
			.on_click(cx.listener(|this, _, window, cx| this.ask_to_clear(window, cx)));
		let log = v_flex().items_start().gap_2();
		v_flex().gap_5().child(Preferences::row("Keep the log:", kept)).child(Preferences::row(
			"Activity log:",
			Preferences::lines(log.child(div().min_h_5().child(self.words())).child(clear)),
		))
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{ActivityPreferences, Kept, SelectEvent},
		crate::{
			command::{Age, LogError},
			sandbox::Sandbox,
			settings::Settings,
			ui::{Gooey, clearing::Weight, preferences::Preferences},
		},
		gpui::{Entity, TestAppContext, VisualTestContext},
		gpui_component::{WindowExt, searchable_list::SearchableListItem},
		jiff::{ToSpan, ZonedDateTime},
		std::{fs, io::ErrorKind},
	};

	#[test]
	fn weigh_test_size_is_the_one_of_the_log_and_a_log_that_is_not_there_says_why() {
		let sandbox = Sandbox::new();
		fs::write(sandbox.root().join("log/2020-01-01.index"), [b'x'; 2_500]).expect("written");
		let mut cx = TestAppContext::single();
		cx.update(gpui_component::init);
		let cx = cx.add_empty_window();
		let missing = LogError::Read(ErrorKind::NotFound);
		for (runner, words) in
			[(Ok(sandbox.runner().clone()), String::from("The log takes up 2 KB")), (Err(missing), missing.to_string())]
		{
			let (_preferences, activity) = cx.update(|window, cx| {
				let preferences = Preferences::new(Gooey::sandboxed(&sandbox), window, cx);
				let activity = ActivityPreferences::open(&preferences, runner, window, cx);
				(preferences, activity)
			});
			cx.run_until_parked();
			assert_eq!(activity.read_with(cx, |activity, _| activity.words()), words);
		}
	}

	impl ActivityPreferences {
		/// what the list is on
		fn shown(tab: &Entity<Self>, cx: &mut VisualTestContext) -> Option<Option<Age>> {
			tab.read_with(cx, |tab, cx| tab.kept.read(cx).selected_value().copied())
		}

		/// chooses a length in the list as a click does, which puts the list on it before anybody hears of it
		fn click_in_list(tab: &Entity<Self>, age: Option<Age>, cx: &mut VisualTestContext) {
			tab.update_in(cx, |tab, window, cx| {
				tab.kept.update(cx, |list, cx| {
					list.set_selected_value(&age, window, cx);
					cx.emit(SelectEvent::Confirm(Some(age)));
				});
			});
			cx.run_until_parked();
		}

		/// chooses a length in the list, and waits for the look at the log to be over, after which the list is on
		/// the length that the settings hold, and that is the chosen one unless there is a question
		fn choose_in_list(tab: &Entity<Self>, age: Option<Age>, cx: &mut VisualTestContext) {
			Self::click_in_list(tab, age, cx);
			Preferences::until(cx, |cx| {
				let shown = Self::shown(tab, cx);
				let is_asked = cx.update(|window, cx| window.has_active_dialog(cx));
				shown == Some(cx.update(|_, cx| Settings::current(cx).log_kept)) && (is_asked || shown == Some(age))
			});
		}
	}

	#[test]
	fn choose_test_length_that_takes_no_day_is_saved_without_a_question_and_is_the_one_after_a_restart() {
		let sandbox = Sandbox::new();
		let old = ZonedDateTime::now().date() - 80.days();
		fs::write(sandbox.root().join(format!("log/{old}.index")), b"\n").expect("written");
		let mut app = TestAppContext::single();
		let (activity, mut cx) = Preferences::tab_in_window::<ActivityPreferences>(&sandbox, "Activity Log", &mut app);
		let cx = &mut cx;
		// until i choose, the log is kept forever, as it was before there was a choice
		assert_eq!(ActivityPreferences::shown(&activity, cx), Some(None));
		let saved = || Settings::load(&sandbox.root().join("settings.json")).map(|saved| saved.log_kept);
		// no day is old enough for any of these, a longer time than before and forever among them
		for age in [Some(Age::Quarter), Some(Age::Year), None, Some(Age::Year)] {
			ActivityPreferences::choose_in_list(&activity, age, cx);
			assert!(!cx.update(|window, cx| window.has_active_dialog(cx)));
			assert_eq!(ActivityPreferences::shown(&activity, cx), Some(age));
			assert_eq!(saved(), Ok(age));
			assert_eq!(sandbox.runner().log().days(), Ok(vec![old]));
		}
		let again = Preferences::shown_again::<ActivityPreferences>("Activity Log", cx);
		assert_eq!(ActivityPreferences::shown(&again, cx), Some(Some(Age::Year)));
	}

	#[test]
	fn choose_test_length_that_takes_days_at_once_asks_first_and_only_the_red_button_saves_it_and_clears() {
		let sandbox = Sandbox::new();
		let today = ZonedDateTime::now().date();
		let days = [20, 45, 400].map(|ago| today - ago.days());
		for (day, size) in days.into_iter().zip([500, 1_000, 1_500]) {
			let file = sandbox.root().join(format!("log/{day}.index"));
			fs::write(file, vec![b'\n'; size]).expect("written");
		}
		let mut app = TestAppContext::single();
		let (activity, mut cx) = Preferences::tab_in_window::<ActivityPreferences>(&sandbox, "Activity Log", &mut app);
		let cx = &mut cx;
		let log = sandbox.runner().log();
		let saved = || Settings::load(&sandbox.root().join("settings.json")).map(|saved| saved.log_kept);
		// what the list is on, what every window goes by, what the disk holds, and the days of the log
		let state = |cx: &mut VisualTestContext| {
			let shown = ActivityPreferences::shown(&activity, cx);
			let current = cx.update(|_, cx| Settings::current(cx).log_kept);
			(shown, current, saved(), log.days())
		};
		let unchanged = (Some(None), None, Ok(None), Ok(Vec::from(days)));
		let written = |day: usize| days[day].strftime("%-d %B %Y");
		let words = format!(
			"question 2 days in the activity log are older than 30 days. Clears every command logged from {} to {} and frees 2 KB. This can't be undone. Undo won't bring back a worktree you removed on those days.",
			written(2),
			written(1)
		);
		let words: &'static str = words.leak();
		let is_asked = |cx: &mut VisualTestContext| cx.update(|window, cx| window.has_active_dialog(cx));
		// every way out of the question but the red button, also after return, which means nothing here
		let leave: [&dyn Fn(&mut VisualTestContext); 3] =
			[&|cx| cx.simulate_keystrokes("escape"), &|cx| Preferences::click("keep-entries", cx), &|cx| {
				cx.simulate_keystrokes("enter escape")
			}];
		for leave in leave {
			ActivityPreferences::choose_in_list(&activity, Some(Age::Month), cx);
			Preferences::until(cx, |cx| {
				cx.update(|window, _| window.refresh());
				cx.debug_bounds(words).is_some()
			});
			// nothing is saved and nothing is gone while the question is open
			assert_eq!(state(cx), unchanged);
			leave(cx);
			Preferences::until(cx, |cx| !is_asked(cx));
			assert_eq!(state(cx), unchanged);
		}
		ActivityPreferences::choose_in_list(&activity, Some(Age::Month), cx);
		assert!(is_asked(cx));
		Preferences::click("clear-entries", cx);
		let month = Some(Age::Month);
		let cleared = (Some(month), month, Ok(month), Ok(vec![days[0]]));
		Preferences::until(cx, |cx| state(cx) == cleared);
		// the size is the one of what is left
		Preferences::until(cx, |cx| activity.read_with(cx, |tab, _| tab.words()) == "The log takes up 500 bytes");
		// a longer time takes nothing now, so it asks nothing
		let year = Some(Age::Year);
		ActivityPreferences::choose_in_list(&activity, year, cx);
		assert!(!is_asked(cx));
		assert_eq!((saved(), log.days()), (Ok(year), Ok(vec![days[0]])));
		// and the length that it has already is no change, whatever got too old since the last command
		let file = sandbox.root().join(format!("log/{}.index", days[2]));
		fs::write(file, b"\n").expect("written");
		ActivityPreferences::choose_in_list(&activity, year, cx);
		assert!(!is_asked(cx));
		assert_eq!(log.days(), Ok(vec![days[0], days[2]]));
	}

	#[test]
	fn choose_test_log_that_can_not_be_read_keeps_its_length_and_says_why() {
		let sandbox = Sandbox::new();
		let mut app = TestAppContext::single();
		let (activity, mut cx) = Preferences::tab_in_window::<ActivityPreferences>(&sandbox, "Activity Log", &mut app);
		let cx = &mut cx;
		let words = |cx: &mut VisualTestContext| activity.read_with(cx, |tab, _| tab.words());
		Preferences::until(cx, |cx| words(cx).starts_with("The log takes up "));
		fs::remove_dir_all(sandbox.root().join("log")).expect("no log folder");
		ActivityPreferences::click_in_list(&activity, Some(Age::Month), cx);
		let missing = LogError::Read(ErrorKind::NotFound).to_string();
		Preferences::until(cx, |cx| words(cx) == missing);
		assert!(!cx.update(|window, cx| window.has_active_dialog(cx)));
		assert_eq!(cx.update(|_, cx| Settings::current(cx).log_kept), None);
		assert_eq!(ActivityPreferences::shown(&activity, cx), Some(None));
	}

	#[test]
	fn title_test_choices_are_forever_first_and_then_from_the_longest_to_the_shortest() {
		let titles = Kept::ALL.map(|kept| kept.title().to_string());
		assert_eq!(titles, ["Forever", "1 Year", "90 Days", "30 Days"]);
	}

	#[test]
	fn ask_to_clear_test_button_asks_the_question_of_the_log_window_and_the_size_follows_what_went() {
		let sandbox = Sandbox::new();
		let old = ZonedDateTime::now().date() - 40.days();
		let file = sandbox.root().join(format!("log/{old}.index"));
		fs::write(file, [b'\n'; 2_500]).expect("written");
		let mut app = TestAppContext::single();
		let (activity, mut cx) = Preferences::tab_in_window::<ActivityPreferences>(&sandbox, "Activity Log", &mut app);
		let cx = &mut cx;
		let log = sandbox.runner().log();
		let is_there = || log.days().expect("days").contains(&old);
		// what the tab says is what the log takes right now
		let is_weighed = |cx: &mut VisualTestContext| {
			let size = Weight(log.size().expect("a size"));
			let words = activity.read_with(cx, |activity, _| activity.words());
			words == format!("The log takes up {size}")
		};
		Preferences::until(cx, is_weighed);
		// escape means no
		Preferences::click("clear-now", cx);
		cx.simulate_keystrokes("escape");
		cx.run_until_parked();
		assert!(is_there());
		Preferences::click("clear-now", cx);
		Preferences::click("clear-entries", cx);
		Preferences::until(cx, |cx| !is_there() && is_weighed(cx));
	}

	#[test]
	fn ask_to_keep_for_test_red_button_still_clears_after_the_window_was_sent_to_another_tab() {
		let sandbox = Sandbox::new();
		let old = ZonedDateTime::now().date() - 45.days();
		fs::write(sandbox.root().join(format!("log/{old}.index")), b"\n").expect("written");
		let mut app = TestAppContext::single();
		let (activity, mut cx) = Preferences::tab_in_window::<ActivityPreferences>(&sandbox, "Activity Log", &mut app);
		let cx = &mut cx;
		ActivityPreferences::choose_in_list(&activity, Some(Age::Month), cx);
		let is_asked = |cx: &mut VisualTestContext| cx.update(|window, cx| window.has_active_dialog(cx));
		assert!(is_asked(cx));
		// nothing but the window holds the tab in the app
		drop(activity);
		// as manage identities in the main window does, while the question is open here
		let gooey = Gooey::sandboxed(&sandbox);
		cx.update(|_, cx| cx.defer(move |cx| Preferences::open_identities(&gooey, cx)));
		cx.run_until_parked();
		// the question may go with its tab, but one that still stands there does what its button says
		if !is_asked(cx) {
			return;
		}
		Preferences::click("clear-entries", cx);
		Preferences::until(cx, |cx| {
			let kept = cx.update(|_, cx| Settings::current(cx).log_kept);
			let days = sandbox.runner().log().days();
			(kept, days.map(|days| days.contains(&old))) == (Some(Age::Month), Ok(false))
		});
	}

	#[test]
	fn ask_to_clear_test_red_button_still_clears_after_the_window_was_sent_to_another_tab() {
		let sandbox = Sandbox::new();
		let old = ZonedDateTime::now().date() - 45.days();
		fs::write(sandbox.root().join(format!("log/{old}.index")), b"\n").expect("written");
		let mut app = TestAppContext::single();
		let (activity, mut cx) = Preferences::tab_in_window::<ActivityPreferences>(&sandbox, "Activity Log", &mut app);
		let cx = &mut cx;
		let is_asked = |cx: &mut VisualTestContext| cx.update(|window, cx| window.has_active_dialog(cx));
		Preferences::click("clear-now", cx);
		Preferences::until(cx, is_asked);
		// nothing but the window holds the tab in the app
		drop(activity);
		// as manage identities in the main window does, while the question is open here
		let gooey = Gooey::sandboxed(&sandbox);
		cx.update(|_, cx| cx.defer(move |cx| Preferences::open_identities(&gooey, cx)));
		cx.run_until_parked();
		// the question may go with its tab, but one that still stands there does what its button says
		if !is_asked(cx) {
			return;
		}
		Preferences::click("clear-entries", cx);
		// the tab of the identities logs commands of its own, so today may be there
		Preferences::until(cx, |_| {
			let days = sandbox.runner().log().days();
			days.map(|days| days.contains(&old)) == Ok(false)
		});
	}
}
