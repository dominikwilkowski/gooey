use {
	super::{DebugWindow, samples::Samples},
	crate::{
		git::{Action, Done, FetchFrom, MergeCommit, News, PullFrom},
		ui::{Gooey, announcement::Announcement, session::Session},
		vcs::{Failure, RemoteBranch},
	},
	gpui::{App, Div, ParentElement, Window, div},
	std::{
		env,
		path::Path,
		sync::atomic::{AtomicUsize, Ordering},
		time::Duration,
	},
};

/// a change of the open repository that is made up, for what the notification center of macos says about its end
struct Notice {
	label: &'static str,
	about: &'static str,
	action: fn() -> Action,
	end: fn() -> Result<Done, Failure>,
}

/// the page that has macos show every kind of notification there is, each on the way that a real one takes
pub struct Notices;

impl Notices {
	const SOON: Duration = Duration::from_secs(1);
	/// long enough to go to another window first
	const LATER: Duration = Duration::from_secs(5);

	const FOUND: &[Notice] = &[
		Self::found("New Commit", "1 on origin/main", || Self::news(1, 0)),
		Self::found("New Commits", "3 on origin/main", || Self::news(3, 0)),
		Self::found("New Branch", "With its name", || Self::news(0, 1)),
		Self::found("New Branches", "Only how many", || Self::news(0, 3)),
		Self::found("Commits and Branches", "Both in one notification", || Self::news(2, 2)),
	];
	const FINISHED: &[Notice] = &[
		Notice { label: "Fetched", about: "", action: Self::fetch, end: || Ok(Done::Quietly) },
		Notice { label: "Pulled", about: "", action: Self::pull, end: || Ok(Done::Pulled(Session::NO_ENTRY)) },
		Notice { label: "Pulled Nothing", about: "There was nothing new", action: Self::pull, end: || Ok(Done::Quietly) },
		Notice { label: "Pushed", about: "", action: Samples::push, end: || Ok(Done::Pushed) },
	];
	const FAILED: &[Notice] = &[
		Notice { label: "Fetch Fails", about: "Can't log in", action: Self::fetch, end: || Err(Samples::login_failure()) },
		Notice {
			label: "Background Fetch Fails",
			about: "Only the first one, until a background fetch works again",
			action: || Action::FetchInBackground,
			end: || Err(Samples::login_failure()),
		},
		Notice { label: "Pull Fails", about: "Can't log in", action: Self::pull, end: || Err(Samples::login_failure()) },
		Notice {
			label: "Pull Hits a Conflict",
			about: "It stopped and waits for you",
			action: Self::pull,
			end: || Err(Failure::InConflict),
		},
		Notice {
			label: "Pulled, My Changes Conflict",
			about: "The pull worked, putting your changes back didn't",
			action: Self::pull,
			end: || Err(Failure::BackInConflict),
		},
		Notice {
			label: "Push Is Rejected",
			about: "The remote has newer commits",
			action: Samples::push,
			end: || Err(Samples::rejected()),
		},
		Notice {
			label: "Merge Hits a Conflict",
			about: "It stopped and waits for you",
			action: || Action::Merge("refs/heads/topic".into(), MergeCommit::WhenNeeded),
			end: || Err(Failure::InConflict),
		},
		Notice {
			label: "Check Out Hook Fails",
			about: "The branch is checked out all the same",
			action: || Action::Switch("topic".into()),
			end: || Err(Failure::HookFailedAfterwards(Box::new(Samples::refused("The hook says no\n")))),
		},
		Notice { label: "Commit Fails", about: "Can't sign", action: Samples::commit, end: || Err(Samples::not_signed()) },
	];
	const QUIET: &[Notice] = &[
		Notice {
			label: "Background Fetch Works",
			about: "It found nothing, but after it the next failure counts again",
			action: || Action::FetchInBackground,
			end: || Ok(Done::Quietly),
		},
		Notice {
			label: "Fetch Is Stopped",
			about: "You did that yourself",
			action: Self::fetch,
			end: || Err(Failure::Stopped),
		},
		Notice {
			label: "Commit Works",
			about: "Only a fetch, pull or push says that it finished",
			action: Samples::commit,
			end: || Ok(Done::Quietly),
		},
	];
	const IN_SIGHT: Notice = Notice {
		label: "Fetch for 5 Seconds",
		about: "Click the main window meanwhile and nothing comes, stay here or go to another app and it does",
		action: Self::fetch,
		end: || Ok(Done::Quietly),
	};

	const fn found(label: &'static str, about: &'static str, end: fn() -> Result<Done, Failure>) -> Notice {
		Notice { label, about, action: || Action::FetchInBackground, end }
	}

	fn fetch() -> Action {
		Action::Fetch(FetchFrom::default())
	}

	fn pull() -> Action {
		Action::Pull(PullFrom::default())
	}

	/// what a fetch in the background brought, which are other commits each time, because none is told twice
	fn news(commits: usize, branches: usize) -> Result<Done, Failure> {
		static MADE: AtomicUsize = AtomicUsize::new(1);
		let some = |name: &str, count| {
			let made = (0..count).map(|_| MADE.fetch_add(1, Ordering::Relaxed));
			let made = made.map(|made| {
				let (name, commit) = (name.into(), format!("{made:040x}"));
				RemoteBranch { name, commit, immutable: None, is_tracked: false }
			});
			made.collect::<Vec<_>>()
		};
		Ok(Done::Found(News::pretend(some("origin/main", commits), some("origin/new-idea", branches))))
	}

	fn fire(notice: &Notice, after: Duration, cx: &mut App) {
		let (action, end) = ((notice.action)(), (notice.end)());
		DebugWindow::in_repository(cx, |session, _, cx| {
			session.update(cx, |session, cx| session.pretend(action, Some((after, end)), cx));
		});
	}

	/// something that was asked for and never became an action, which is told wherever i am
	fn never_began(cx: &mut App) {
		DebugWindow::in_repository(cx, |session, _, cx| {
			let folder = session.read(cx).repository.folder().to_path_buf();
			Announcement::failed(&folder, &Failure::NotAsked("Merge"), cx);
		});
	}

	/// whether this program stands in a bundle, without which macos shows nothing
	fn is_bundled(program: &Path) -> bool {
		program.ancestors().any(|folder| folder.extension().is_some_and(|ending| ending == "app"))
	}

	pub fn page(_: &Gooey, _: &mut Window, cx: &mut App) -> Div {
		let line = |notice: &'static Notice, after, cx: &App| {
			let button = DebugWindow::button(notice.label, move |_, cx| Self::fire(notice, after, cx));
			DebugWindow::line(button, notice.about, cx)
		};
		let lines = |notices: &'static [Notice], cx: &App| {
			notices.iter().map(|notice| line(notice, Self::SOON, cx)).collect::<Vec<_>>()
		};
		let is_bundled = env::current_exe().is_ok_and(|program| Self::is_bundled(&program));
		let unbundled = (!is_bundled).then(|| {
			DebugWindow::section(
				"Nothing Will Show Up",
				"macOS only shows notifications of a real app, and this one was started without its bundle. Quit it, run ./scripts/bundle.sh debug-screen and open target/Gooey Debug.app.",
				cx,
			)
		});
		let never_began = DebugWindow::button("Merge Never Began", |_, cx| Self::never_began(cx));
		div()
			.children(unbundled)
			.child(
				DebugWindow::section(
					"A Background Fetch Found Something",
					"Each comes after a second, for the open repository. Turn a kind off in Preferences and it stays away. Click a notification and the window of its repository comes to the front, or opens again if you closed it.",
					cx,
				)
				.children(lines(Self::FOUND, cx)),
			)
			.child(DebugWindow::section("A Fetch, Pull or Push Finished", "", cx).children(lines(Self::FINISHED, cx)))
			.child(
				DebugWindow::section("Something Failed", "", cx).children(lines(Self::FAILED, cx)).child(DebugWindow::line(
					never_began,
					"Its window was closed before the question came up",
					cx,
				)),
			)
			.child(
				DebugWindow::section("Nothing Should Come", "", cx)
					.children(lines(Self::QUIET, cx))
					.child(line(&Self::IN_SIGHT, Self::LATER, cx)),
			)
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{super::DebugWindow, Notice, Notices},
		crate::{sandbox::Sandbox, ui::announcement::Announcement},
		gpui::{TestAppContext, VisualTestContext},
		std::{path::Path, time::Duration},
	};

	impl Notices {
		/// fires one and waits for its end, and gives back what macos was told since
		fn told(notice: &'static Notice, cx: &mut VisualTestContext) -> Vec<String> {
			let before = Announcement::told(cx).len();
			cx.update(|_, cx| cx.defer(|cx| Self::fire(notice, Self::SOON, cx)));
			for _ in 0..15 {
				cx.run_until_parked();
				cx.executor().advance_clock(Duration::from_millis(100));
			}
			cx.run_until_parked();
			Announcement::told(cx).split_off(before)
		}
	}

	#[test]
	fn fire_test_macos_is_told_once_of_each_and_nothing_of_the_quiet_ones() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("here", &[("file", b"1\n")]);
		let mut app = TestAppContext::single();
		let (gooey, _, cx) = DebugWindow::beside_main(&sandbox, &folder, &mut app);
		cx.update(|_, cx| {
			cx.set_app_identity("test", "Gooey");
			DebugWindow::open(&gooey, cx);
		});
		cx.run_until_parked();
		let [main, debug] = cx.windows()[..] else { panic!("a main window and the debug screen") };
		debug.update(cx, |_, window, _| window.activate_window()).expect("an open window");
		// twice, because what was said once is no news later
		for notice in Notices::FOUND.iter().chain(Notices::FOUND).chain(Notices::FINISHED).chain(Notices::FAILED) {
			let told = Notices::told(notice, cx);
			assert!(matches!(&told[..], [told] if told.starts_with("here: ")), "{}: {told:?}", notice.label);
		}
		for notice in Notices::QUIET {
			assert_eq!(Notices::told(notice, cx), [""; 0], "{}", notice.label);
		}
		let before = Announcement::told(cx).len();
		cx.update(|_, cx| cx.defer(Notices::never_began));
		cx.run_until_parked();
		assert_eq!(Announcement::told(cx).len(), before + 1);
		// with the repository in sight there is nothing to tell
		main.update(cx, |_, window, _| window.activate_window()).expect("an open window");
		assert_eq!(Notices::told(&Notices::IN_SIGHT, cx), [""; 0]);
	}

	#[test]
	fn is_bundled_test_only_a_program_inside_of_an_app_is() {
		assert!(Notices::is_bundled(Path::new("/project/target/Gooey Debug.app/Contents/MacOS/Gooey")));
		assert!(!Notices::is_bundled(Path::new("/project/target/debug/gooey")));
	}
}
