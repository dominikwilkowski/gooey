use {
	super::{Gooey, copied::CopiedLine, repositories::RepositoriesView},
	crate::{
		activities::{Activities, Job, Stops, Work},
		command::Runner,
		git::GitError,
		github::{GitHub, Unanswered},
	},
	gpui::{AnyElement, App, Global, InteractiveElement, IntoElement, ParentElement, SharedString, Styled, Text, div},
	gpui_component::{
		ActiveTheme, Sizable,
		button::{Button, ButtonVariants},
		v_flex,
	},
	gpui_kit_assets::IconName,
	std::sync::Arc,
};

/// what every window says about the gh tool, which is asked once when the app starts and then only by the list
/// of github and for what github says about a signature
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum GhWarning {
	/// gh answered well, or nothing is known of it
	#[default]
	Quiet,
	/// gh is missing or logged out, which only i can fix
	Shown(Unanswered),
	/// i put the warning away, and it stays away until the app starts again
	Dismissed,
}

impl Global for GhWarning {}

impl GhWarning {
	const NEEDED_FOR: &'static str =
		"Only the list of GitHub repositories and what GitHub says about a signature need the gh tool.";
	const THEN: &'static str = "Once it's installed, log in:";

	/// asks gh how it stands, away from the windows, which never wait for the answer
	pub fn check(runner: Arc<Runner>, cx: &mut App) {
		let job = Job {
			key: "gh".into(),
			icon: IconName::Github,
			doing: String::from("Checking the GitHub login\u{2026}"),
			failed: String::from("Couldn't check the GitHub login"),
			stops: Stops::AtOnce,
			// the warning says why, and nobody asked where there is none
			explain: None,
		};
		let ask = async |work: Work| match GitHub::new(Arc::clone(work.runner())).check().await {
			Some(answer) => answer.map_err(Some),
			None => Err(None),
		};
		let answer = Activities::start(job, &runner, cx, ask, |()| String::from("Logged in to GitHub"));
		cx.spawn(async move |cx| {
			let answer = match answer.await {
				Some(Ok(())) => Ok(()),
				Some(Err(Some(trouble))) => Err(trouble),
				// a gh that did not answer in time has said nothing, and so the windows say nothing
				Some(Err(None)) | None => return,
			};
			cx.update(|cx| {
				// whatever another question to gh heard meanwhile is newer than this
				if !cx.has_global::<Self>() {
					Self::hear(&answer, cx);
				}
			});
		})
		.detach();
	}

	/// takes an answer of gh, whoever asked for it: a good one ends the warning, a gh that is missing or logged
	/// out starts it or changes what it says, and any word of gh itself ends the one about a missing gh
	pub fn hear<Answer>(answer: &Result<Answer, Unanswered>, cx: &mut App) {
		let known = cx.try_global::<Self>();
		let heard = match answer {
			Ok(_) => Self::Quiet,
			Err(trouble) if trouble.is_shut() => Self::Shown(trouble.clone()),
			// words of gh itself show that it is installed, and nothing about its login
			Err(
				Unanswered::SignOn(_) | Unanswered::Restricted | Unanswered::TooMany | Unanswered::Failed(GitError::Refused(_)),
			) if known == Some(&Self::Shown(Unanswered::Missing)) => Self::Quiet,
			// a gh that never ran has said nothing
			Err(_) => return,
		};
		if known != Some(&Self::Dismissed) && known != Some(&heard) {
			heard.tell(cx);
		}
	}

	/// no window watches this, so each of them is drawn anew
	fn tell(self, cx: &mut App) {
		cx.set_global(self);
		cx.refresh_windows();
	}

	/// the warning as one of the cards over the lower edge of a window, with the commands that fix it
	pub fn card(cx: &App) -> Option<AnyElement> {
		let Some(Self::Shown(trouble)) = cx.try_global::<Self>() else {
			return None;
		};
		let command = |id, command: &str| CopiedLine::new(id, SharedString::from(String::from(command)));
		let fix = trouble.remedy().map(|fix| command("gh-fix", fix));
		// a gh that was just installed has no login yet
		let then = matches!(trouble, Unanswered::Missing)
			.then(|| v_flex().gap_1p5().child(Self::THEN).child(command("gh-login", Unanswered::LOG_IN)));
		let words = v_flex()
			.flex_1()
			.min_w_0()
			.gap_1p5()
			.child(Text::new("trouble".into(), trouble.to_string().into()))
			.children(fix)
			.children(then)
			.child(div().text_xs().text_color(cx.theme().muted_foreground).child(Self::NEEDED_FOR));
		let dismiss = Button::new("dismiss-gh-warning")
			.debug_selector(|| String::from("dismiss gh warning"))
			.label("Dismiss")
			.small()
			.custom(Gooey::quiet(cx))
			.on_click(|_, _, cx| Self::Dismissed.tell(cx));
		// as wide as the cards get, or as the window is, so that the commands stand in one line where they can
		let card = RepositoriesView::card(cx).w_full();
		let card = card.debug_selector(|| String::from("gh warning"));
		Some(card.child(words).child(dismiss).into_any_element())
	}
}

#[cfg(test)]
mod tests {
	use {
		super::GhWarning,
		crate::{
			command::{Effect, LogError, Outcome, RunError, Runner},
			git::GitError,
			github::{GitHub, Unanswered},
			sandbox::Sandbox,
			settings::SettingsFile,
			ui::{Gooey, main_window::MainWindow, preferences::Preferences},
		},
		gpui::{AppContext, Modifiers, TestAppContext, VisualTestContext},
		gpui_component::Root,
		std::{fs, io::ErrorKind, sync::Arc},
	};

	impl GhWarning {
		const LOGGED_IN: &'static str = r#"echo '{"login":"me","avatar_url":null}'"#;
		const OFFLINE: &'static str = "echo 'error connecting to api.github.com' >&2; exit 1";
		/// answers only once a file is there, and after five seconds without one
		const LOGGED_OUT_LATER: &'static str = "tries=0
until [ -e answer ] || [ $tries -gt 100 ]; do sleep 0.05; tries=$((tries + 1)); done
echo 'You are not logged into any accounts on github.com' >&2
exit 1";

		/// a window to work in, as it is when the app starts, beside a script that stands in for gh or beside none
		fn started<'cx>(
			sandbox: &Sandbox,
			gh: Option<&str>,
			app: &'cx mut TestAppContext,
		) -> (Arc<Runner>, &'cx mut VisualTestContext) {
			app.executor().allow_parking();
			app.update(|cx| {
				gpui_component::init(cx);
				cx.bind_keys(Gooey::keys());
			});
			let runner = sandbox.searching(&sandbox.programs(gh));
			let settings = SettingsFile::open(sandbox.root().join("settings.json"));
			let shown = Arc::clone(&runner);
			let (_, cx) = app.add_window_view(|window, cx| {
				let main = cx.new(|cx| MainWindow::new(Ok(shown), settings, None, window, cx));
				Root::new(main, window, cx)
			});
			(runner, cx)
		}

		/// every question that gh got, with whether it only reads
		fn asked(sandbox: &Sandbox) -> Vec<(String, Effect)> {
			let entries = sandbox.entries().into_iter();
			let asked = entries.filter(|entry| entry.command.starts_with("gh "));
			asked.map(|entry| (entry.command, entry.effect)).collect()
		}

		/// what the app knows once gh was asked and has come to an end
		fn checked(sandbox: &Sandbox, runner: &Arc<Runner>, cx: &mut VisualTestContext) -> Self {
			cx.update(|_, cx| Self::check(Arc::clone(runner), cx));
			Self::answered(sandbox, cx)
		}

		fn answered(sandbox: &Sandbox, cx: &mut VisualTestContext) -> Self {
			Preferences::until(cx, |_| {
				let mut entries = sandbox.entries().into_iter();
				entries.any(|entry| entry.command.starts_with("gh ") && entry.end.is_some())
			});
			cx.run_until_parked();
			Self::known(cx)
		}

		fn known(cx: &mut VisualTestContext) -> Self {
			cx.update(|_, cx| cx.try_global::<Self>().cloned().unwrap_or_default())
		}

		/// what is on the clipboard after a click on a button of the card
		fn copied(button: &'static str, cx: &mut VisualTestContext) -> Option<String> {
			let button = cx.debug_bounds(button)?;
			cx.simulate_click(button.center(), Modifiers::none());
			cx.read_from_clipboard().and_then(|copied| copied.text())
		}

		fn logged_out() -> Unanswered {
			Unanswered::LoggedOut(Outcome { exit: Some(1), output: Vec::new(), errors: Vec::new(), logged: Ok(()) })
		}
	}

	#[test]
	fn check_test_missing_gh_is_warned_about_with_the_command_that_installs_it_and_the_one_that_logs_in() {
		let sandbox = Sandbox::new();
		let mut app = TestAppContext::single();
		let (runner, cx) = GhWarning::started(&sandbox, None, &mut app);
		assert_eq!(GhWarning::checked(&sandbox, &runner, cx), GhWarning::Shown(Unanswered::Missing));
		assert_eq!(GhWarning::copied("copy gh-fix", cx).as_deref(), Some("brew install gh"));
		assert_eq!(GhWarning::copied("copy gh-login", cx).as_deref(), Some("gh auth login --hostname github.com"));
	}

	#[test]
	fn check_test_window_does_not_wait_for_gh_and_warns_about_a_lost_login_when_the_answer_comes() {
		let sandbox = Sandbox::new();
		let mut app = TestAppContext::single();
		let gh = Some(GhWarning::LOGGED_OUT_LATER);
		let (runner, cx) = GhWarning::started(&sandbox, gh, &mut app);
		cx.update(|_, cx| GhWarning::check(Arc::clone(&runner), cx));
		cx.run_until_parked();
		assert_eq!(GhWarning::known(cx), GhWarning::Quiet);
		assert_eq!(cx.debug_bounds("command gh-fix"), None);
		fs::write(sandbox.root().join("answer"), "").expect("written");
		let GhWarning::Shown(Unanswered::LoggedOut(outcome)) = GhWarning::answered(&sandbox, cx) else {
			panic!("a gh without a login is not warned about")
		};
		assert_eq!(outcome.errors, b"You are not logged into any accounts on github.com\n");
		assert_eq!(GhWarning::copied("copy gh-fix", cx).as_deref(), Some("gh auth login --hostname github.com"));
		assert_eq!(cx.debug_bounds("copy gh-login"), None);
	}

	#[test]
	fn check_test_gh_that_answers_well_or_can_not_reach_github_is_not_warned_about() {
		for gh in [GhWarning::LOGGED_IN, GhWarning::OFFLINE] {
			let sandbox = Sandbox::new();
			let mut app = TestAppContext::single();
			let (runner, cx) = GhWarning::started(&sandbox, Some(gh), &mut app);
			assert_eq!(GhWarning::checked(&sandbox, &runner, cx), GhWarning::Quiet, "{gh}");
			assert_eq!(cx.debug_bounds("command gh-fix"), None, "{gh}");
		}
	}

	#[test]
	fn check_test_gh_is_asked_one_question_that_only_reads_and_no_window_asks_it_again() {
		let sandbox = Sandbox::new();
		let mut app = TestAppContext::single();
		let (runner, cx) = GhWarning::started(&sandbox, None, &mut app);
		GhWarning::checked(&sandbox, &runner, cx);
		// neither a window that comes to the front again nor one that is drawn again
		cx.deactivate_window();
		cx.update(|window, _| {
			window.activate_window();
			window.refresh();
		});
		cx.run_until_parked();
		let user = "gh api --hostname github.com --method GET --jq '{login, avatar_url}' user";
		assert_eq!(GhWarning::asked(&sandbox), [(String::from(user), Effect::Reads)]);
	}

	#[test]
	fn dismiss_test_warning_that_was_put_away_stays_away_whatever_gh_says_later() {
		let sandbox = Sandbox::new();
		let mut app = TestAppContext::single();
		let (runner, cx) = GhWarning::started(&sandbox, None, &mut app);
		GhWarning::checked(&sandbox, &runner, cx);
		let dismiss = cx.debug_bounds("dismiss gh warning").expect("a button");
		cx.simulate_click(dismiss.center(), Modifiers::none());
		assert_eq!(GhWarning::known(cx), GhWarning::Dismissed);
		assert_eq!(cx.debug_bounds("command gh-fix"), None);
		for answer in [Err(Unanswered::Missing), Err(GhWarning::logged_out()), Ok(())] {
			cx.update(|_, cx| GhWarning::hear(&answer, cx));
			cx.run_until_parked();
			assert_eq!(GhWarning::known(cx), GhWarning::Dismissed, "{answer:?}");
			assert_eq!(cx.debug_bounds("command gh-fix"), None, "{answer:?}");
		}
	}

	#[test]
	fn hear_test_later_answer_of_gh_ends_the_warning_or_changes_what_it_says() {
		let sandbox = Sandbox::new();
		let mut app = TestAppContext::single();
		let (_, cx) = GhWarning::started(&sandbox, None, &mut app);
		let mut hear = |answer: Result<(), Unanswered>| {
			cx.update(|_, cx| GhWarning::hear(&answer, cx));
			cx.run_until_parked();
			let installs = cx.debug_bounds("command gh-fix").is_some();
			let logs_in = cx.debug_bounds("command gh-login").is_some();
			(GhWarning::known(cx), installs, logs_in)
		};
		let missing = GhWarning::Shown(Unanswered::Missing);
		let logged_out = GhWarning::Shown(GhWarning::logged_out());
		assert_eq!(hear(Err(Unanswered::Missing)), (missing.clone(), true, true));
		// gh was installed meanwhile and has no login yet
		assert_eq!(hear(Err(GhWarning::logged_out())), (logged_out.clone(), true, false));
		// what says nothing about gh itself leaves the warning as it is
		for beside_the_point in [Unanswered::TooMany, Unanswered::Restricted, Unanswered::SignOn(None)] {
			assert_eq!(hear(Err(beside_the_point)), (logged_out.clone(), true, false));
		}
		assert_eq!(hear(Ok(())), (GhWarning::Quiet, false, false));
		assert_eq!(hear(Err(Unanswered::TooMany)), (GhWarning::Quiet, false, false));
		assert_eq!(hear(Err(Unanswered::Missing)), (missing, true, true));
	}

	#[test]
	fn check_test_late_answer_from_before_the_login_does_not_replace_a_newer_good_one() {
		let sandbox = Sandbox::new();
		let mut app = TestAppContext::single();
		let gh = Some(GhWarning::LOGGED_OUT_LATER);
		let (runner, cx) = GhWarning::started(&sandbox, gh, &mut app);
		cx.update(|_, cx| GhWarning::check(Arc::clone(&runner), cx));
		cx.run_until_parked();
		// the list of github was opened after a login in terminal, and got its answer first
		cx.update(|_, cx| GhWarning::hear(&Ok(()), cx));
		fs::write(sandbox.root().join("answer"), "").expect("written");
		assert_eq!(GhWarning::answered(&sandbox, cx), GhWarning::Quiet);
	}

	#[test]
	fn hear_test_gh_that_is_there_but_offline_is_no_longer_called_missing() {
		let sandbox = Sandbox::new();
		let mut app = TestAppContext::single();
		let (runner, cx) = GhWarning::started(&sandbox, None, &mut app);
		assert_eq!(GhWarning::checked(&sandbox, &runner, cx), GhWarning::Shown(Unanswered::Missing));
		// installed meanwhile, and the next question ends in words of gh itself
		let gh = sandbox.root().join("programs/gh");
		fs::write(&gh, format!("#!/bin/sh\n{}\n", GhWarning::OFFLINE)).expect("written");
		Sandbox::make_executable(&gh);
		let answer = smol::block_on(GitHub::new(runner).account());
		assert!(matches!(answer, Err(Unanswered::Failed(_))), "{answer:?}");
		cx.update(|_, cx| GhWarning::hear(&answer, cx));
		cx.run_until_parked();
		assert_ne!(GhWarning::known(cx), GhWarning::Shown(Unanswered::Missing));
	}

	#[test]
	fn hear_test_only_words_of_gh_itself_end_the_warning_about_a_missing_gh() {
		let sandbox = Sandbox::new();
		let mut app = TestAppContext::single();
		let (_, cx) = GhWarning::started(&sandbox, None, &mut app);
		let missing = GhWarning::Shown(Unanswered::Missing);
		let mut hear = |answer: Unanswered| {
			cx.update(|_, cx| GhWarning::hear(&Err::<(), _>(Unanswered::Missing), cx));
			cx.update(|_, cx| GhWarning::hear(&Err::<(), _>(answer), cx));
			cx.run_until_parked();
			GhWarning::known(cx)
		};
		// gh did not run for any of these, so nothing says that it is installed
		for never_ran in [
			GitError::Run(RunError::Start(ErrorKind::PermissionDenied)),
			GitError::Run(RunError::NotForThisMac),
			GitError::Run(RunError::Log(LogError::Write(ErrorKind::StorageFull))),
			GitError::Unlogged(LogError::Write(ErrorKind::StorageFull)),
		] {
			assert_eq!(hear(Unanswered::Failed(never_ran.clone())), missing, "{never_ran:?}");
		}
		for said_by_gh in [Unanswered::TooMany, Unanswered::Restricted, Unanswered::SignOn(None)] {
			assert_eq!(hear(said_by_gh.clone()), GhWarning::Quiet, "{said_by_gh:?}");
		}
	}

	#[test]
	fn card_test_list_of_github_that_names_the_command_itself_has_no_second_copy_over_it() {
		let sandbox = Sandbox::new();
		let mut app = TestAppContext::single();
		let (runner, cx) = GhWarning::started(&sandbox, None, &mut app);
		let missing = GhWarning::Shown(Unanswered::Missing);
		assert_eq!(GhWarning::checked(&sandbox, &runner, cx), missing);
		assert!(cx.debug_bounds("command gh-fix").is_some());
		let github = cx.debug_bounds("github").expect("a row");
		cx.simulate_click(github.center(), Modifiers::none());
		Preferences::until(cx, |cx| cx.debug_bounds("copy copy-remedy").is_some());
		assert_eq!(cx.debug_bounds("command gh-fix"), None);
		assert_eq!(cx.debug_bounds("dismiss gh warning"), None);
		// only out of sight, so every other screen still has it
		assert_eq!(GhWarning::known(cx), missing);
		assert_eq!(GhWarning::copied("copy copy-remedy", cx).as_deref(), Some("brew install gh"));
	}

	#[test]
	fn card_test_command_that_stands_beside_rows_of_before_has_no_second_copy_over_it() {
		let sandbox = Sandbox::new();
		let mut app = TestAppContext::single();
		let gh = r#"case "$8" in
user) echo '{"login":"me","avatar_url":null}';;
user/orgs*) echo '[]';;
*) echo '[{"full_name":"me/one","private":false,"description":null,"clone_url":"https://github.com/me/one.git"}]';;
esac"#;
		let (_, cx) = GhWarning::started(&sandbox, Some(gh), &mut app);
		let github = cx.debug_bounds("github").expect("a row");
		cx.simulate_click(github.center(), Modifiers::none());
		Preferences::until(cx, |cx| cx.debug_bounds("hosted me/one").is_some());
		// gh is gone, and the next look at github finds that out while the rows of before stay
		let programs = sandbox.root().join("programs");
		fs::rename(programs.join("gh"), programs.join("away")).expect("moved");
		let refresh = cx.debug_bounds("toolbar Refresh").expect("a button");
		cx.simulate_click(refresh.center(), Modifiers::none());
		Preferences::until(cx, |cx| cx.debug_bounds("copy copy-remedy").is_some());
		assert!(cx.debug_bounds("hosted me/one").is_some());
		assert_eq!(GhWarning::known(cx), GhWarning::Shown(Unanswered::Missing));
		assert_eq!(cx.debug_bounds("command gh-fix"), None);
		assert_eq!(GhWarning::copied("copy copy-remedy", cx).as_deref(), Some("brew install gh"));
	}
}
