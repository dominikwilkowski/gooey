use {
	super::{
		Gooey,
		main_window::MainWindow,
		session::{Finished, Session},
	},
	crate::{
		git::{Done, Reach},
		vcs::Failure,
	},
	gpui::{App, Entity, Global, InteractiveElement, IntoElement, ParentElement, Styled, Task, Text, WeakEntity, div},
	gpui_component::{ActiveTheme, Sizable, StyledExt, button::Button, h_flex, v_flex},
	std::path::PathBuf,
};

/// what the app does about a quit that i asked for
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Asked {
	#[default]
	No,
	/// a change of mine is not over, and the app is there until it is
	Waits,
	/// the system was told to end the app
	Quits,
}

/// the end of the app, which waits for every change of mine that is not over
/// git that is killed halfway can leave my changes in a stash without a word, while what only reads, and a fetch
/// that nobody asked for, leave nothing half done and end with the app
#[derive(Default)]
pub struct Quitting {
	/// every repository that was opened, for as long as something holds it
	sessions: Vec<WeakEntity<Session>>,
	/// the changes that no repository runs, each by its line of the notice
	others: Vec<String>,
	/// whether i said that the quit need not wait for those
	leaves_others: bool,
	asked: Asked,
	/// the app that starts once this one has quit, as after an update
	restarts: Option<PathBuf>,
}

impl Global for Quitting {}

impl Quitting {
	/// has the changes of a repository hold up the end of the app
	pub fn follow(session: &Entity<Session>, cx: &mut App) {
		let quitting = cx.default_global::<Self>();
		quitting.sessions.retain(|known| known.upgrade().is_some());
		quitting.sessions.push(session.downgrade());
		// looked at only once everything that an end of a change has to say was heard, because a failure is said
		// after the change is listed as over, and it calls the quit off
		cx.observe(session, |_, cx| cx.defer(Self::go_on)).detach();
		// a repository whose window closed is let go of with its last change, the end of which may not be heard then
		cx.observe_release(session, |_, cx| cx.defer(Self::go_on)).detach();
		cx.subscribe(session, |session, finished: &Finished, cx| {
			// what went wrong is there to be read, which nobody can once the app is gone, and a stop of mine
			// that left my changes in a stash is that too, as is a stash that stopped at a conflict
			let is_plain = match &finished.result {
				Ok(done) => !matches!(done, Done::AppliedWithConflicts { .. }),
				Err(error) => matches!(error, Failure::Stopped | Failure::NotStarted),
			};
			// a fetch that nobody asked for says how it went by its line alone
			let mut activity = session.read(cx).activity.iter();
			let ended = activity.find(|activity| activity.ticket == finished.ticket);
			let is_unasked = ended.is_some_and(|ended| ended.reach == Reach::BackgroundFetch);
			if !is_plain && !is_unasked {
				Self::call_off(cx);
			}
		})
		.detach();
	}

	/// every repository that is open, was left or finishes what it began after its window closed
	pub fn sessions(cx: &App) -> impl Iterator<Item = Entity<Session>> {
		let quitting = cx.try_global::<Self>();
		let sessions = quitting.into_iter().flat_map(|quitting| &quitting.sessions);
		sessions.filter_map(WeakEntity::upgrade)
	}

	/// has a change that no repository runs hold up the end of the app until it is over, as the move of one
	pub fn wait_for(line: String, change: Task<()>, cx: &mut App) {
		cx.default_global::<Self>().others.push(line.clone());
		cx.spawn(async move |cx| {
			change.await;
			cx.update(|cx| {
				let others = &mut cx.default_global::<Self>().others;
				// two changes with the same line are told apart by nothing, so either one goes
				if let Some(over) = others.iter().position(|other| *other == line) {
					others.remove(over);
				}
				Self::go_on(cx);
			});
		})
		.detach();
	}

	/// quits at once where no change of mine is under way, and otherwise once the last one is over
	fn ask(cx: &mut App) {
		Self::ask_for(None, cx);
	}

	/// the same, and has the app at this place start after it, which is a newer one by then
	pub fn ask_to_restart(app: PathBuf, cx: &mut App) {
		Self::ask_for(Some(app), cx);
	}

	fn ask_for(restarts: Option<PathBuf>, cx: &mut App) {
		let quitting = cx.default_global::<Self>();
		quitting.asked = Asked::Waits;
		quitting.restarts = restarts;
		Self::go_on(cx);
	}

	/// the quit of the menu, which waits in sight: the notice is in the windows to work in, so one of them is in
	/// front then, and where all of them are closed one opens
	/// it comes after the key was handed on, because the window in front can't be told from the others before
	pub fn ask_and_show(gooey: &Gooey, cx: &mut App) {
		Self::ask(cx);
		let front = cx.active_window();
		let shows = front.is_some_and(|front| Gooey::view::<MainWindow>(front, cx).is_some());
		if cx.default_global::<Self>().asked == Asked::Waits && !shows {
			gooey.show_window(None, cx);
		}
	}

	/// quits if that is waited for and nothing holds it up anymore
	fn go_on(cx: &mut App) {
		if cx.default_global::<Self>().asked != Asked::Waits {
			return;
		}
		if Self::waits_for(cx).is_empty() {
			let quitting = cx.default_global::<Self>();
			quitting.asked = Asked::Quits;
			match quitting.restarts.take() {
				Some(app) => {
					cx.set_restart_path(app);
					cx.restart();
				}
				None => cx.quit(),
			}
		}
		// the notice lists other changes now, or is gone
		cx.refresh_windows();
	}

	/// goes on with the app as if nobody had asked it to quit, and with every change that runs
	fn call_off(cx: &mut App) {
		let quitting = cx.default_global::<Self>();
		if quitting.asked == Asked::Waits {
			quitting.asked = Asked::No;
			quitting.leaves_others = false;
			cx.refresh_windows();
		}
	}

	/// stops every change that holds the quit up, as a hook that hangs would hold it up for good
	fn stop(cx: &mut App) {
		let quitting = cx.default_global::<Self>();
		// what no repository runs has no stop of its own, and ends with the app as it did before the app waited
		quitting.leaves_others = true;
		let sessions = quitting.sessions.clone();
		for session in sessions.iter().filter_map(WeakEntity::upgrade) {
			session.update(cx, |session, cx| {
				let unfinished = session.unfinished().map(|activity| activity.ticket);
				for ticket in unfinished.collect::<Vec<_>>() {
					session.cancel_activity(ticket, cx);
				}
			});
		}
		Self::go_on(cx);
	}

	/// the changes of mine that are not over, each behind the name of its repository
	fn waits_for(cx: &App) -> Vec<String> {
		let Some(quitting) = cx.try_global::<Self>() else {
			return Vec::new();
		};
		let lines = Self::sessions(cx).flat_map(|session| {
			let session = session.read(cx);
			let name = MainWindow::listed_name(session, cx);
			let unfinished = session.unfinished();
			let lines = unfinished.map(|activity| format!("{name}: {}", activity.summary()));
			lines.collect::<Vec<_>>()
		});
		let others = quitting.others.iter().filter(|_| !quitting.leaves_others);
		lines.chain(others.cloned()).collect()
	}

	/// says in a window to work in that the app waits to quit and for what, with the two ways out of the wait
	pub fn notice(cx: &App) -> Option<impl IntoElement + use<>> {
		let quitting = cx.try_global::<Self>()?;
		if quitting.asked != Asked::Waits {
			return None;
		}
		let (says, stays, stops) = match quitting.restarts {
			Some(_) => ("Gooey restarts as soon as this is done:", "Don't Restart", "Stop and Restart"),
			None => ("Gooey quits as soon as this is done:", "Don't Quit", "Stop and Quit"),
		};
		let theme = cx.theme();
		let lines = Self::waits_for(cx).into_iter().enumerate();
		let lines = lines.map(|(place, line)| {
			div().truncate().text_color(theme.muted_foreground).child(Text::new(("waits-for", place).into(), line.into()))
		});
		let stay = Button::new("do-not-quit")
			.debug_selector(|| String::from("do not quit"))
			.label(stays)
			.small()
			.on_click(|_, _, cx| Self::call_off(cx));
		let stop = Button::new("stop-and-quit")
			.debug_selector(|| String::from("stop and quit"))
			.label(stops)
			.small()
			.on_click(|_, _, cx| Self::stop(cx));
		Some(
			h_flex()
				.debug_selector(|| String::from("quit notice"))
				.gap_2()
				.px_3()
				.py_1()
				.border_b_1()
				.border_color(theme.border)
				.child(
					v_flex()
						.flex_1()
						.min_w_0()
						.child(div().font_medium().child(Text::new("quit-notice".into(), says.into())))
						.children(lines),
				)
				.child(stay)
				.child(stop),
		)
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{
			super::{
				gh_warning::GhWarning,
				repositories::{RepositoriesView, ShowRepositories},
				session::{Finished, Session},
			},
			Asked, Quitting,
		},
		crate::{
			git::{Action, Done, Hooks, MergeCommit, SignOff},
			github::Unanswered,
			repository::{Folder, Move},
			sandbox::Sandbox,
			settings::SettingsFile,
			ui::{Gooey, Quit, main_window::MainWindow, session::Opened},
			vcs::Failure,
		},
		gpui::{AppContext, Modifiers, TestAppContext, VisualTestContext, px, size},
		gpui_component::Root,
		smol::{channel, future},
		std::{
			cell::Cell,
			ffi::OsString,
			fs,
			net::TcpListener,
			path::{Path, PathBuf},
			rc::Rc,
			sync::Arc,
			thread,
			time::{Duration, Instant},
		},
	};

	impl Quitting {
		/// a repository with something staged and a hook that holds every commit up until a file is there, and then
		/// does what the file says
		fn held_up(sandbox: &Sandbox, name: &str) -> (Opened, PathBuf, PathBuf) {
			let folder = sandbox.committed(name, &[("file", b"1\n")]);
			let goes_on = sandbox.root().join("goes on");
			let began = sandbox.root().join("began");
			let waits =
				format!("touch '{}'; {}; exit $(cat '{}')", began.display(), Sandbox::waits_for(&goes_on), goes_on.display());
			Sandbox::with_hook(&folder, "pre-commit", &waits);
			fs::write(folder.join("file"), "2\n").expect("written");
			sandbox.git(&folder, &["add", "file"]);
			let mut opened = Opened::new(sandbox, &folder);
			opened.cx.update(|cx| {
				// the notice is drawn in the colors of the app
				gpui_component::init(cx);
				Self::follow(&opened.session, cx);
			});
			opened.until(|session| session.status.ready().is_some());
			(opened, folder, goes_on)
		}

		/// a commit that has got as far as its hook
		fn commits(sandbox: &Sandbox, opened: &mut Opened) -> u64 {
			let commit = Action::Commit(String::from("mine"), SignOff::No, Hooks::Run);
			let ticket = opened.act(commit);
			let began = sandbox.root().join("began");
			opened.until(|_| began.exists());
			ticket
		}

		/// the app around a repository, which answers a quit as the menu asks for it
		fn answering(sandbox: &Sandbox, opened: &Opened) -> Gooey {
			let gooey = Gooey {
				runner: Ok(Arc::clone(sandbox.runner())),
				settings_file: SettingsFile::open(sandbox.root().join("settings.json")),
			};
			opened.cx.update(|cx| gooey.open_windows_when_asked(cx));
			gooey
		}

		fn asked(opened: &mut Opened) -> Asked {
			opened.cx.run_until_parked();
			opened.cx.update(|cx| cx.default_global::<Self>().asked)
		}

		fn count(sandbox: &Sandbox, folder: &Path) -> String {
			sandbox.text(folder, &["rev-list", "--count", "HEAD"])
		}
	}

	#[test]
	fn ask_test_commit_behind_a_hook_that_waits_is_made_before_the_app_quits() {
		let sandbox = Sandbox::new();
		let (mut opened, folder, goes_on) = Quitting::held_up(&sandbox, "held up");
		let commit = Quitting::commits(&sandbox, &mut opened);
		// a second change that waits behind the first holds it up as well
		let stage = opened.act(Action::StageAll);
		opened.cx.update(Quitting::ask);
		assert_eq!(Quitting::asked(&mut opened), Asked::Waits);
		let lines = opened.cx.update(|cx| Quitting::waits_for(cx));
		assert_eq!(lines, ["held up: Committing", "held up: Staging all changes"]);
		assert_eq!(Quitting::count(&sandbox, &folder), "1");
		fs::write(goes_on, "0").expect("written");
		assert!(matches!(opened.result(commit), Ok(Done::Committed(_))));
		assert_eq!(opened.result(stage), Ok(Done::Quietly));
		assert_eq!(Quitting::asked(&mut opened), Asked::Quits);
		assert_eq!(Quitting::count(&sandbox, &folder), "2");
		assert!(opened.cx.update(|cx| Quitting::notice(cx).is_none()));
	}

	#[test]
	fn ask_to_restart_test_commit_is_made_first_and_a_quit_meanwhile_starts_nothing_again() {
		for quits in [false, true] {
			let sandbox = Sandbox::new();
			let (mut opened, folder, goes_on) = Quitting::held_up(&sandbox, "restarted");
			let commit = Quitting::commits(&sandbox, &mut opened);
			let mut restarted = opened.cx.expect_restart();
			let app = PathBuf::from("/Applications/Gooey.app");
			opened.cx.update(|cx| Quitting::ask_to_restart(app.clone(), cx));
			assert_eq!(Quitting::asked(&mut opened), Asked::Waits);
			assert!(matches!(restarted.try_recv(), Ok(None)), "the commit is not made yet");
			if quits {
				opened.cx.update(Quitting::ask);
			}
			fs::write(goes_on, "0").expect("written");
			assert!(matches!(opened.result(commit), Ok(Done::Committed(_))));
			assert_eq!(Quitting::asked(&mut opened), Asked::Quits);
			assert_eq!(Quitting::count(&sandbox, &folder), "2");
			let started = restarted.try_recv().expect("an app that ends").and_then(|(app, _)| app);
			assert_eq!(started, (!quits).then_some(app));
		}
	}

	#[test]
	fn ask_test_change_that_waits_behind_another_one_is_made_although_its_window_closed() {
		let sandbox = Sandbox::new();
		let (mut opened, folder, goes_on) = Quitting::held_up(&sandbox, "closed");
		Quitting::commits(&sandbox, &mut opened);
		opened.act(Opened::branch("behind"));
		let Opened { cx, session, .. } = opened;
		cx.update(Quitting::ask);
		let released = session.downgrade();
		// as when the window closes, after which the app lets go of what nobody holds anymore
		cx.update(|_| drop(session));
		cx.run_until_parked();
		assert_eq!(cx.update(|cx| Quitting::waits_for(cx)), ["closed: Committing", "closed: Creating branch behind"]);
		fs::write(goes_on, "0").expect("written");
		let began = Instant::now();
		while cx.update(|cx| cx.default_global::<Quitting>().asked) != Asked::Quits {
			cx.run_until_parked();
			assert!(began.elapsed() < Duration::from_secs(60), "never quits");
			thread::sleep(Duration::from_millis(5));
		}
		assert_eq!(Quitting::count(&sandbox, &folder), "2");
		let names = ["for-each-ref", "--format=%(refname:short)", "refs/heads"];
		assert_eq!(sandbox.text(&folder, &names), "behind\nmain");
		cx.run_until_parked();
		assert!(released.upgrade().is_none(), "nothing is left that needs it");
	}

	#[test]
	fn call_off_test_change_that_no_repository_runs_holds_the_next_quit_up_after_a_stop_too() {
		let sandbox = Sandbox::new();
		let (mut opened, _, _) = Quitting::held_up(&sandbox, "stopped");
		let commit = Quitting::commits(&sandbox, &mut opened);
		opened.cx.update(|cx| {
			let hangs = cx.spawn(async |_| future::pending().await);
			Quitting::wait_for(String::from("project: Moving"), hangs, cx);
			Quitting::ask(cx);
			Quitting::stop(cx);
			// before the commit has ended
			Quitting::call_off(cx);
		});
		assert_eq!(opened.result(commit), Err(Failure::Stopped));
		assert_eq!(Quitting::asked(&mut opened), Asked::No);
		opened.cx.update(Quitting::ask);
		assert_eq!(Quitting::asked(&mut opened), Asked::Waits);
		assert_eq!(opened.cx.update(|cx| Quitting::waits_for(cx)), ["project: Moving"]);
	}

	#[test]
	fn ask_test_nothing_of_mine_under_way_quits_at_once_also_while_a_fetch_that_nobody_asked_for_hangs() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("unasked");
		let server = TcpListener::bind("127.0.0.1:0").expect("a free local port");
		let address = server.local_addr().expect("the address of the port");
		sandbox.set(&folder, "remote.origin.url", format!("git://{address}/x"));
		let mut opened = Opened::new(&sandbox, &folder);
		opened.cx.update(|cx| Quitting::follow(&opened.session, cx));
		opened.until(|session| session.references.ready().is_some());
		opened.act(Action::FetchInBackground);
		server.set_nonblocking(true).expect("a port that is asked");
		opened.until(|_| server.accept().is_ok());
		opened.cx.update(Quitting::ask);
		assert_eq!(Quitting::asked(&mut opened), Asked::Quits);
	}

	#[test]
	fn ask_test_change_that_fails_while_the_app_waits_keeps_the_app_there_to_say_so() {
		let sandbox = Sandbox::new();
		let (mut opened, folder, goes_on) = Quitting::held_up(&sandbox, "refused");
		let commit = Quitting::commits(&sandbox, &mut opened);
		opened.cx.update(Quitting::ask);
		assert_eq!(Quitting::asked(&mut opened), Asked::Waits);
		assert!(opened.cx.update(|cx| Quitting::notice(cx).is_some()));
		fs::write(goes_on, "1").expect("written");
		let refused = opened.result(commit);
		assert!(matches!(refused, Err(Failure::Refused(_))), "{refused:?}");
		assert_eq!(Quitting::asked(&mut opened), Asked::No);
		assert_eq!(Quitting::count(&sandbox, &folder), "1");
		// and a quit after that has nothing to wait for
		opened.cx.update(Quitting::ask);
		assert_eq!(Quitting::asked(&mut opened), Asked::Quits);
	}

	#[test]
	fn stop_test_hook_that_hangs_holds_the_quit_up_until_it_is_stopped_or_the_quit_is_called_off() {
		let sandbox = Sandbox::new();
		let (mut opened, folder, goes_on) = Quitting::held_up(&sandbox, "hangs");
		let commit = Quitting::commits(&sandbox, &mut opened);
		opened.cx.update(Quitting::ask);
		assert_eq!(Quitting::asked(&mut opened), Asked::Waits);
		// called off, the commit goes on as if nobody had asked
		opened.cx.update(Quitting::call_off);
		assert_eq!(Quitting::asked(&mut opened), Asked::No);
		opened.cx.update(Quitting::ask);
		opened.cx.update(Quitting::stop);
		assert_eq!(opened.result(commit), Err(Failure::Stopped));
		assert_eq!(Quitting::asked(&mut opened), Asked::Quits);
		assert_eq!(Quitting::count(&sandbox, &folder), "1");
		assert!(!goes_on.exists());
	}

	#[test]
	fn ask_and_show_test_quit_with_every_window_closed_opens_one_that_says_what_the_app_waits_for() {
		let sandbox = Sandbox::new();
		let (mut opened, folder, _) = Quitting::held_up(&sandbox, "unseen");
		Quitting::answering(&sandbox, &opened);
		// a quit that waits for nothing has nothing to say
		opened.cx.update(|cx| cx.dispatch_action(&Quit));
		assert_eq!(Quitting::asked(&mut opened), Asked::Quits);
		assert_eq!(opened.cx.windows(), []);
		let commit = Quitting::commits(&sandbox, &mut opened);
		opened.cx.update(|cx| cx.dispatch_action(&Quit));
		assert_eq!(Quitting::asked(&mut opened), Asked::Waits);
		let windows = opened.cx.windows();
		assert_eq!(windows.len(), 1);
		opened.cx.update(|cx| {
			assert!(Gooey::view::<MainWindow>(windows[0], cx).is_some());
			assert!(Quitting::notice(cx).is_some());
			assert_eq!(Quitting::waits_for(cx), ["unseen: Committing"]);
		});
		// asked once more, the window that is there now comes to the front, which the stand-in of the system
		// leaves to the app, and no second one opens
		opened.cx.update(|cx| cx.dispatch_action(&Quit));
		opened.cx.run_until_parked();
		assert_eq!(opened.cx.windows(), windows);
		assert_eq!(opened.cx.update(|cx| cx.active_window()), Some(windows[0]));
		opened.cx.update(Quitting::stop);
		assert_eq!(opened.result(commit), Err(Failure::Stopped));
		assert_eq!(Quitting::asked(&mut opened), Asked::Quits);
		assert_eq!(Quitting::count(&sandbox, &folder), "1");
	}

	#[test]
	fn ask_and_show_test_quit_in_the_front_one_of_two_windows_leaves_that_one_in_front() {
		let sandbox = Sandbox::new();
		let (mut opened, _, _) = Quitting::held_up(&sandbox, "behind");
		let gooey = Quitting::answering(&sandbox, &opened);
		let commit = Quitting::commits(&sandbox, &mut opened);
		opened.cx.update(|cx| {
			gooey.open_main_window(None, cx).detach();
			gooey.open_main_window(None, cx).detach();
		});
		opened.cx.run_until_parked();
		let windows = opened.cx.windows();
		assert_eq!(windows.len(), 2);
		// whichever of the two the app lists first
		for front in [windows[0], windows[1]] {
			front.update(&mut opened.cx, |_, window, _| window.activate_window()).expect("an open window");
			opened.cx.run_until_parked();
			opened.cx.dispatch_action(front, Quit);
			assert_eq!(Quitting::asked(&mut opened), Asked::Waits);
			assert_eq!(opened.cx.update(|cx| cx.active_window()), Some(front));
			assert_eq!(opened.cx.windows(), windows);
		}
		opened.cx.update(Quitting::stop);
		assert_eq!(opened.result(commit), Err(Failure::Stopped));
		assert_eq!(Quitting::asked(&mut opened), Asked::Quits);
	}

	#[test]
	fn follow_test_fetch_that_nobody_asked_for_and_that_fails_does_not_call_the_quit_off() {
		let sandbox = Sandbox::new();
		let (mut opened, folder, goes_on) = Quitting::held_up(&sandbox, "held up");
		let (other, _) = sandbox.with_remote("other");
		fs::remove_dir_all(sandbox.root().join("other.git")).expect("removed");
		let repository = sandbox.open(&other);
		let fetching = opened.cx.new(|cx| Session::new(repository, cx));
		opened.cx.update(|cx| Quitting::follow(&fetching, cx));
		opened.until(|_| true);
		let commit = Quitting::commits(&sandbox, &mut opened);
		let failed = Rc::new(Cell::new(false));
		let heard = Rc::clone(&failed);
		opened.cx.update(|cx| {
			cx.subscribe(&fetching, move |_, finished: &Finished, _| heard.set(finished.result.is_err())).detach()
		});
		fetching.update(&mut opened.cx, |session, cx| session.act(Action::FetchInBackground, cx));
		opened.cx.update(Quitting::ask);
		opened.until(|_| failed.get());
		// the commit still holds the quit up, and nothing that i asked for went wrong
		assert_eq!(Quitting::asked(&mut opened), Asked::Waits);
		fs::write(goes_on, "0").expect("written");
		assert!(matches!(opened.result(commit), Ok(Done::Committed(_))));
		assert_eq!(Quitting::asked(&mut opened), Asked::Quits);
		assert_eq!(Quitting::count(&sandbox, &folder), "2");
	}

	#[test]
	fn ask_test_repository_that_is_being_moved_holds_the_quit_up_until_it_is_there() {
		let sandbox = Sandbox::new();
		let old = sandbox.committed("project", &[("file", b"1\n")]);
		let elsewhere = sandbox.root().join("elsewhere");
		fs::create_dir(&elsewhere).expect("a new folder");
		let new = elsewhere.join("project");
		let mut app = TestAppContext::single();
		app.executor().allow_parking();
		app.update(gpui_component::init);
		let file = SettingsFile::open(sandbox.root().join("settings.json")).expect("settings");
		file.edit(|settings| settings.repositories.add(Folder::of(&old)));
		let runner = Arc::clone(sandbox.runner());
		let mut list = None;
		app.add_window_view(|window, cx| {
			let shown = cx.new(|cx| RepositoriesView::new(runner, file, window, cx));
			list = Some(shown.clone());
			Root::new(shown, window, cx)
		});
		app.run_until_parked();
		let moving = Move { from: Folder::of(&old), to: Folder::of(&new) };
		let list = list.expect("made with the window");
		list.update(&mut app, |list, cx| list.carry_out(moving, cx));
		assert!(old.exists() && !new.exists(), "the move is under way");
		app.update(Quitting::ask);
		let asked = |app: &mut TestAppContext| app.update(|cx| cx.default_global::<Quitting>().asked);
		assert_eq!(asked(&mut app), Asked::Waits);
		let began = Instant::now();
		while asked(&mut app) != Asked::Quits {
			app.run_until_parked();
			assert!(began.elapsed() < Duration::from_secs(60), "never quits");
			thread::sleep(Duration::from_millis(5));
		}
		assert!(new.exists() && !old.exists());
	}

	#[test]
	fn stop_test_change_that_no_repository_runs_and_that_hangs_is_listed_and_does_not_outlast_a_stop() {
		let app = TestAppContext::single();
		let waits_for = || app.update(|cx| Quitting::waits_for(cx));
		let asked = || app.update(|cx| cx.default_global::<Quitting>().asked);
		// two with one line, of which the first one ends
		let (over, ended) = channel::bounded::<()>(1);
		app.update(|cx| {
			let ends = cx.spawn(async move |_| {
				ended.recv().await.ok();
			});
			Quitting::wait_for(String::from("project: Moving"), ends, cx);
			let hangs = cx.spawn(async |_| future::pending().await);
			Quitting::wait_for(String::from("project: Moving"), hangs, cx);
			Quitting::ask(cx);
		});
		app.run_until_parked();
		assert_eq!(waits_for(), ["project: Moving", "project: Moving"]);
		assert_eq!(asked(), Asked::Waits);
		drop(over);
		app.run_until_parked();
		assert_eq!(waits_for(), ["project: Moving"]);
		assert_eq!(asked(), Asked::Waits);
		app.update(Quitting::stop);
		assert_eq!(waits_for(), [""; 0]);
		assert_eq!(asked(), Asked::Quits);
	}

	#[test]
	fn ask_test_commit_of_a_repository_that_i_left_for_the_list_holds_the_quit_up_and_is_named_there() {
		let sandbox = Sandbox::new();
		let (mut opened, folder, goes_on) = Quitting::held_up(&sandbox, "left");
		let gooey = Quitting::answering(&sandbox, &opened);
		// the window follows the repository that it shows by itself
		opened.cx.update(|cx| gooey.open_main_window(Some(folder.clone()), cx).detach());
		opened.cx.run_until_parked();
		let window = opened.cx.windows()[0];
		let shown = |cx: &mut TestAppContext| {
			cx.update(|cx| {
				let main = Gooey::view::<MainWindow>(window, cx).expect("a window to work in");
				main.read(cx).session().cloned()
			})
		};
		let began = Instant::now();
		let session = loop {
			opened.cx.run_until_parked();
			let session = shown(&mut opened.cx);
			let read = session.filter(|session| session.read_with(&opened.cx, |session, _| session.status.ready().is_some()));
			if let Some(session) = read {
				break session;
			}
			assert!(began.elapsed() < Duration::from_secs(60), "never opened");
			thread::sleep(Duration::from_millis(5));
		};
		window.update(&mut opened.cx, |_, window, _| window.activate_window()).expect("an open window");
		let commit = Action::Commit(String::from("mine"), SignOff::No, Hooks::Run);
		session.update(&mut opened.cx, |session, cx| session.act(commit, cx));
		let hook = sandbox.root().join("began");
		opened.until(|_| hook.exists());
		// the bar at the top says only repositories from here on, and the commit goes on behind the list
		opened.cx.dispatch_action(window, ShowRepositories);
		opened.cx.run_until_parked();
		assert_eq!(shown(&mut opened.cx), None);
		opened.cx.dispatch_action(window, Quit);
		assert_eq!(Quitting::asked(&mut opened), Asked::Waits);
		let lines = opened.cx.update(|cx| Quitting::waits_for(cx));
		assert_eq!(lines, ["left: Committing"]);
		// the list is in a window to work in, so the notice is in sight there and no other window opens
		assert_eq!(opened.cx.windows(), [window]);
		let mut drawn = VisualTestContext::from_window(window, &opened.cx);
		assert!(drawn.debug_bounds("quit notice").is_some());
		assert_eq!(Quitting::count(&sandbox, &folder), "1");
		fs::write(goes_on, "0").expect("written");
		let began = Instant::now();
		while Quitting::asked(&mut opened) != Asked::Quits {
			assert!(began.elapsed() < Duration::from_secs(60), "never quits");
			thread::sleep(Duration::from_millis(5));
		}
		assert_eq!(Quitting::count(&sandbox, &folder), "2");
		drawn.run_until_parked();
		assert_eq!(drawn.debug_bounds("quit notice"), None);
	}

	#[test]
	fn notice_test_wait_for_a_quit_and_warning_about_gh_stand_apart_and_each_button_is_reached() {
		let sandbox = Sandbox::new();
		let mut app = TestAppContext::single();
		app.update(gpui_component::init);
		let runner = Ok(Arc::clone(sandbox.runner()));
		let settings = SettingsFile::open(sandbox.root().join("settings.json"));
		let (_, cx) = app.add_window_view(|window, cx| {
			let main = cx.new(|cx| MainWindow::new(runner, settings, None, window, cx));
			Root::new(main, window, cx)
		});
		let asked = |cx: &mut VisualTestContext| {
			cx.run_until_parked();
			cx.update(|_, cx| cx.default_global::<Quitting>().asked)
		};
		cx.update(|_, cx| {
			GhWarning::hear(&Err::<(), _>(Unanswered::Missing), cx);
			// three changes that never end, so that the notice is as tall as it gets on a usual day
			for name in ["one", "two", "three"] {
				let hangs = cx.spawn(async |_| future::pending().await);
				Quitting::wait_for(format!("{name}: Moving"), hangs, cx);
			}
			Quitting::ask(cx);
		});
		assert_eq!(asked(cx), Asked::Waits);
		// the notice is a bar below the navigation, and the card floats over the lower edge of what is below it,
		// also in a window as small as one to work in gets
		for small in [false, true] {
			if small {
				cx.simulate_resize(size(px(800.), px(500.)));
				cx.run_until_parked();
			}
			let notice = cx.debug_bounds("quit notice").expect("the notice");
			let card = cx.debug_bounds("gh warning").expect("the card");
			assert!(notice.bottom() <= card.top(), "{notice:?} {card:?}");
		}
		let dismiss = cx.debug_bounds("dismiss gh warning").expect("a button");
		cx.simulate_click(dismiss.center(), Modifiers::none());
		assert_eq!(asked(cx), Asked::Waits);
		assert_eq!(cx.debug_bounds("gh warning"), None);
		let stay = cx.debug_bounds("do not quit").expect("a button");
		cx.simulate_click(stay.center(), Modifiers::none());
		assert_eq!(asked(cx), Asked::No);
		assert_eq!(cx.debug_bounds("quit notice"), None);
		// and the other way round, with the card still there when the notice is answered
		cx.update(|_, cx| {
			*cx.default_global::<GhWarning>() = GhWarning::Quiet;
			GhWarning::hear(&Err::<(), _>(Unanswered::Missing), cx);
			Quitting::ask(cx);
		});
		assert_eq!(asked(cx), Asked::Waits);
		let stop = cx.debug_bounds("stop and quit").expect("a button");
		cx.simulate_click(stop.center(), Modifiers::none());
		assert_eq!(asked(cx), Asked::Quits);
		assert!(cx.debug_bounds("gh warning").is_some());
	}

	#[test]
	fn follow_test_stash_that_stops_at_a_conflict_keeps_the_app_there_as_a_merge_does() {
		let sandbox = Sandbox::new();
		let ends_as = |name: &str, action: &dyn Fn(&Path) -> Action| {
			let folder = sandbox.committed(name, &[("file", b"1\n")]);
			sandbox.git(&folder, &["switch", "--quiet", "--create", "topic"]);
			sandbox.commit(&folder, "file", "topic\n");
			sandbox.git(&folder, &["switch", "--quiet", "main"]);
			fs::write(folder.join("file"), "mine\n").expect("written");
			sandbox.git(&folder, &["stash", "push", "--quiet"]);
			sandbox.commit(&folder, "file", "theirs\n");
			let mut opened = Opened::new(&sandbox, &folder);
			opened.cx.update(|cx| Quitting::follow(&opened.session, cx));
			let ticket = opened.act(action(&folder));
			opened.cx.update(Quitting::ask);
			opened.result(ticket).ok();
			assert!(!sandbox.text(&folder, &["ls-files", "--unmerged"]).is_empty(), "{name}");
			Quitting::asked(&mut opened)
		};
		let merge = |_: &Path| Action::Merge(OsString::from("refs/heads/topic"), MergeCommit::WhenNeeded);
		assert_eq!(ends_as("merges", &merge), Asked::No);
		let apply = |folder: &Path| Action::ApplyStash {
			stash: sandbox.text(folder, &["rev-parse", "stash@{0}"]),
			staged: false,
			delete: false,
		};
		assert_eq!(ends_as("applies", &apply), Asked::No);
	}
}
