use {
	super::{
		Gooey,
		main_window::MainWindow,
		session::{Activity, Finished, Session},
	},
	crate::{
		command::Redacted,
		git::{Done, Reach},
		settings::{Notification, Settings},
		vcs::Failure,
	},
	gpui::{App, Entity, SystemNotification},
	std::{
		mem,
		path::{Path, PathBuf},
	},
};

/// a word in the notification center of macos about a repository
/// gpui asks for the permission with the first one, and says nothing where the app runs without its bundle, for
/// which macos would end it
pub struct Announcement;

impl Announcement {
	/// says how each fetch, pull and push of a repository ended, what failed there and what a fetch in the background
	/// found, while i can't see it end
	pub fn follow(session: &Entity<Session>, cx: &mut App) {
		let mut said = Vec::new();
		let mut fails_in_background = false;
		let following = cx.subscribe(session, move |session, finished: &Finished, cx| {
			let session = session.read(cx);
			let silenced = Settings::current(cx).silenced;
			// a question is only lost here with its window, and another one of the same repository knows nothing of it
			let lost_its_window = matches!(finished.result, Err(Failure::NotAsked(_)));
			let is_away = lost_its_window || !Self::is_in_sight(session, cx);
			let is_told = |kind| is_away && !silenced.contains(&kind);
			let ended_as = match &finished.result {
				// a stash that fits only in part stopped at a conflict, whatever git calls it
				Ok(Done::AppliedWithConflicts { .. }) | Err(_) => Notification::Failed,
				Ok(_) => Notification::Done,
			};
			let mut activity = session.activity.iter();
			let ended = activity.find(|activity| activity.ticket == finished.ticket);
			// a remote that can't be reached fails round after round, which is one failure until a round goes
			// through, and a round that gave way to something else is listed no more and says nothing about it
			let is_round = ended.is_some_and(|ended| ended.reach == Reach::BackgroundFetch);
			let fails = ended.is_some_and(Activity::failed);
			let repeats = is_round && mem::replace(&mut fails_in_background, fails) && fails;
			let body = match &finished.result {
				// what is not told now is no news later, when i want to be told again or am in another app, because the
				// counts in the sidebar show it
				Ok(Done::Found(news)) => {
					let news = news.clone().unsaid(&mut said);
					let (commits, branches) = (is_told(Notification::NewCommits), is_told(Notification::NewBranches));
					let news = news.and_then(|news| news.wanted(commits, branches));
					news.map(|news| news.to_string())
				}
				_ => {
					let ended = ended.filter(|_| is_told(ended_as) && !repeats);
					ended.and_then(Activity::outcome)
				}
			};
			if let Some(body) = body {
				let folder = session.repository.folder().to_path_buf();
				Self::show(&folder, &body, cx);
			}
		});
		following.detach();
	}

	/// says why nothing came of something that i asked for and that never became an action, out of my sight
	pub(super) fn failed(folder: &Path, error: &Failure, cx: &mut App) {
		let silenced = Settings::current(cx).silenced;
		if !silenced.contains(&Notification::Failed) {
			Self::show(folder, &error.to_string(), cx);
		}
	}

	fn show(folder: &Path, body: &str, cx: &mut App) {
		// the name of a remote can be an address with a password in it
		let body = Redacted::from_arguments(body.as_bytes()).bytes;
		let name = folder.file_name().unwrap_or_default();
		cx.show_system_notification(SystemNotification {
			// a newer word about a repository takes the place of an older one
			tag: folder.to_string_lossy().into_owned().into(),
			title: name.to_string_lossy().into_owned().into(),
			body: String::from_utf8_lossy(&body).into_owned().into(),
			actions: Vec::new(),
		});
	}

	/// brings the window of the repository to the front when i click a word about it, and has the app open one
	/// where that window is closed by now
	pub fn when_clicked(cx: &mut App, reopen: impl Fn(PathBuf, &mut App) + 'static) {
		cx.on_system_notification_response(move |clicked, cx| {
			let mut windows = cx.windows().into_iter();
			let window = windows.find(|window| {
				let view = Gooey::view::<MainWindow>(*window, cx);
				let session = view.and_then(|view| view.read(cx).session().cloned());
				session.is_some_and(|session| Self::tag(session.read(cx)) == clicked.tag.as_ref())
			});
			match window {
				// a window that closed in this very moment needs no bringing to the front
				Some(window) => {
					window.update(cx, |_, window, _| window.activate_window()).ok();
				}
				None => reopen(PathBuf::from(clicked.tag.as_ref()), cx),
			}
		});
	}

	/// whether i see how a change of a repository ends, which is while the window in front shows that repository
	/// one that i left for another one or for the list is out of sight, and so is one in a window behind another
	/// window of the app
	fn is_in_sight(session: &Session, cx: &App) -> bool {
		let front = cx.active_window();
		let front = front.and_then(|front| Gooey::view::<MainWindow>(front, cx));
		let shown = front.and_then(|front| front.read(cx).session().cloned());
		shown.is_some_and(|shown| Self::tag(shown.read(cx)) == Self::tag(session))
	}

	/// what the system gives back with a click, which tells the repository
	fn tag(session: &Session) -> String {
		session.repository.folder().to_string_lossy().into_owned()
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{
			super::{
				Gooey,
				main_window::MainWindow,
				repositories::ShowRepositories,
				session::{Activity, Opened, Session},
			},
			Announcement,
		},
		crate::{
			git::{Action, Done, FetchFrom, Hooks, Lands, MergeCommit, PullFrom, PushTo, SignOff},
			sandbox::Sandbox,
			settings::{Notification, Settings, SettingsFile},
			vcs::Failure,
		},
		gpui::{AnyWindowHandle, AppContext, Entity, SystemNotificationResponse, TestAppContext},
		gpui_component::Root,
		std::{
			cell::RefCell,
			ffi::OsString,
			fs,
			net::TcpListener,
			path::Path,
			rc::Rc,
			sync::Arc,
			thread,
			time::{Duration, Instant},
		},
	};

	impl Announcement {
		/// what the system was given to show, each with the repository that it is about
		pub fn told(cx: &TestAppContext) -> Vec<String> {
			let shown = cx.shown_system_notifications().into_iter();
			shown.map(|shown| format!("{}: {}", shown.title, shown.body)).collect()
		}
	}

	/// the app with windows to work in, which follow the repository that they show by themselves
	struct Windows(TestAppContext);

	impl Windows {
		fn new() -> Self {
			let cx = TestAppContext::single();
			cx.update(|cx| {
				gpui_component::init(cx);
				cx.set_app_identity("test", "Gooey");
				cx.bind_keys(Gooey::keys());
			});
			Self(cx)
		}

		fn until<Found>(&mut self, mut find: impl FnMut(&mut TestAppContext) -> Option<Found>) -> Found {
			let began = Instant::now();
			loop {
				self.0.run_until_parked();
				if let Some(found) = find(&mut self.0) {
					return found;
				}
				assert!(began.elapsed() < Duration::from_secs(60), "never found");
				thread::sleep(Duration::from_millis(5));
			}
		}

		/// a window that shows a repository, in front of every other one, once git has said what is in it
		fn open(&mut self, sandbox: &Sandbox, folder: &Path) -> (AnyWindowHandle, Entity<Session>) {
			let runner = Ok(Arc::clone(sandbox.runner()));
			let settings = SettingsFile::open(sandbox.root().join("settings.json"));
			let folder = folder.to_path_buf();
			let window = self.0.add_window(|window, cx| {
				let main = cx.new(|cx| MainWindow::new(runner, settings, Some(folder), window, cx));
				Root::new(main, window, cx)
			});
			let window = AnyWindowHandle::from(window);
			let session = self.until(|cx| {
				let shown = cx.update(|cx| {
					let main = Gooey::view::<MainWindow>(window, cx)?;
					main.read(cx).session().cloned()
				})?;
				let is_read = shown.read_with(cx, |session, _| session.references.ready().is_some());
				is_read.then_some(shown)
			});
			self.bring_to_front(window);
			(window, session)
		}

		fn bring_to_front(&mut self, window: AnyWindowHandle) {
			window.update(&mut self.0, |_, window, _| window.activate_window()).expect("an open window");
			self.0.run_until_parked();
		}

		fn begin(&mut self, session: &Entity<Session>, action: Action) -> u64 {
			session.update(&mut self.0, |session, cx| session.act(action, cx))
		}

		/// how a change ended
		fn result(&mut self, session: &Entity<Session>, ticket: u64) -> Result<Done, Failure> {
			self.until(|cx| {
				session.read_with(cx, |session, _| {
					let mut activity = session.activity.iter();
					let ended = activity.find(|activity| activity.ticket == ticket);
					ended.and_then(|ended| ended.result.clone())
				})
			})
		}

		fn done(&mut self, session: &Entity<Session>, action: Action) -> Result<Done, Failure> {
			let ticket = self.begin(session, action);
			self.result(session, ticket)
		}

		fn words(&self) -> Vec<String> {
			Announcement::told(&self.0)
		}
	}

	impl Opened {
		/// a repository whose words about its remotes go to the system
		fn announced(sandbox: &Sandbox, folder: &Path) -> Self {
			let opened = Self::new(sandbox, folder);
			opened.cx.update(|cx| {
				cx.set_app_identity("test", "Gooey");
				Announcement::follow(&opened.session, cx);
			});
			opened
		}

		fn done(&mut self, action: Action) -> Result<Done, Failure> {
			let ticket = self.act(action);
			self.result(ticket)
		}

		fn words(&self) -> Vec<String> {
			Announcement::told(&self.cx)
		}
	}

	#[test]
	fn follow_test_what_i_started_is_told_while_another_app_is_in_front() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("mine");
		let mut opened = Opened::announced(&sandbox, &folder);
		sandbox.commit(&folder, "file", "2\n");
		opened.done(Action::Push(PushTo::main())).expect("pushed");
		assert_eq!(opened.words(), ["mine: Pushed main to origin"]);
		opened.done(Action::StageAll).expect("staged");
		assert_eq!(opened.words().len(), 1, "staging is nobody's news");
		let remote = sandbox.root().join("mine.git");
		fs::remove_dir_all(remote).expect("removed");
		opened.done(Action::Fetch(FetchFrom::default())).expect_err("no remote");
		assert_eq!(opened.words()[1..], ["mine: Couldn't fetch origin"]);
	}

	#[test]
	fn follow_test_switch_whose_window_closed_while_git_was_asked_is_made_or_told() {
		let sandbox = Sandbox::with_program(&format!(
			"case \"$*\" in *status*) {};; esac\nexec git \"$@\"",
			Sandbox::repeats("[ -e ../hold ]", "touch ../asked; sleep 0.02")
		));
		let folder = sandbox.with_other_branch("closed");
		let [hold, asked] = ["hold", "asked"].map(|name| sandbox.root().join(name));
		let mut windows = Windows::new();
		let (window, session) = windows.open(&sandbox, &folder);
		fs::write(&hold, "").expect("written");
		window
			.update(&mut windows.0, |_, window, cx| {
				let switch = Action::Switch(OsString::from("other"));
				Session::begin(&session.downgrade(), switch, window, cx);
			})
			.expect("an open window");
		windows.until(|_| asked.exists().then_some(()));
		let left = session.downgrade();
		window.update(&mut windows.0, |_, window, _| window.remove_window()).expect("an open window");
		windows.0.update(|_| drop(session));
		windows.0.run_until_parked();
		fs::remove_file(&hold).expect("removed");
		windows.until(|_| left.upgrade().is_none().then_some(()));
		let branch = sandbox.text(&folder, &["branch", "--show-current"]);
		assert!(branch == "other" || !windows.words().is_empty(), "still on {branch}, and nobody said so");
	}

	#[test]
	fn follow_test_change_is_told_unless_the_window_in_front_shows_its_repository() {
		let sandbox = Sandbox::new();
		let (one, _) = sandbox.with_remote("one");
		let other = sandbox.committed("other", &[("file", b"1\n")]);
		let goes_on = sandbox.root().join("goes on");
		let began = sandbox.root().join("began");
		let waits = format!("touch '{}'; {}; exit 1", began.display(), Sandbox::waits_for(&goes_on));
		Sandbox::with_hook(&one, "pre-commit", &waits);
		let mut windows = Windows::new();
		let (first, session) = windows.open(&sandbox, &one);
		let fetch = || Action::Fetch(FetchFrom::default());
		// in front of me
		windows.done(&session, fetch()).expect("fetched");
		assert_eq!(windows.words(), [""; 0]);
		// behind a window that shows another repository
		let (second, _) = windows.open(&sandbox, &other);
		windows.done(&session, fetch()).expect("fetched");
		assert_eq!(windows.words(), ["one: Fetched origin"]);
		// and behind one that shows no repository at all
		windows.0.dispatch_action(second, ShowRepositories);
		windows.done(&session, fetch()).expect("fetched");
		assert_eq!(windows.words().len(), 2);
		windows.bring_to_front(first);
		windows.done(&session, fetch()).expect("fetched");
		assert_eq!(windows.words().len(), 2);
		// a commit that began in front of me goes on after i left for the list, and is told when it fails there
		fs::write(one.join("file"), "mine\n").expect("written");
		sandbox.git(&one, &["add", "file"]);
		let commit = Action::Commit(String::from("mine"), SignOff::No, Hooks::Run);
		let commit = windows.begin(&session, commit);
		windows.until(|_| began.exists().then_some(()));
		windows.0.dispatch_action(first, ShowRepositories);
		windows.0.run_until_parked();
		let left = windows.0.update(|cx| {
			let main = Gooey::view::<MainWindow>(first, cx).expect("a window to work in");
			main.read(cx).session().is_none()
		});
		assert!(left);
		fs::write(goes_on, "").expect("written");
		let refused = windows.result(&session, commit);
		assert!(matches!(refused, Err(Failure::Refused(_))), "{refused:?}");
		assert_eq!(windows.words()[2..], ["one: Commit failed"]);
	}

	#[test]
	fn follow_test_every_change_that_fails_is_told_once_by_its_name_and_a_stop_of_mine_is_not() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("fails", &[("file", b"1\n")]);
		let began = sandbox.root().join("began");
		let hangs = format!("touch '{}'; sleep 600", began.display());
		Sandbox::with_hook(&folder, "pre-commit", &hangs);
		let mut opened = Opened::announced(&sandbox, &folder);
		let nowhere = || OsString::from("refs/heads/nowhere");
		for (action, words) in [
			(Action::Switch(nowhere()), "fails: Check Out failed: nowhere"),
			(Action::Merge(nowhere(), MergeCommit::WhenNeeded), "fails: Merge failed: nowhere"),
			(Action::CherryPick(vec![OsString::from("nowhere")], Lands::Committed), "fails: Cherry-pick failed: nowhere"),
		] {
			let told = opened.words().len();
			opened.done(action).expect_err("there is no such thing");
			assert_eq!(opened.words()[told..], [words]);
		}
		// what went through is nobody's news, and neither is what i stopped myself
		opened.done(Action::StageAll).expect("staged");
		fs::write(folder.join("file"), "2\n").expect("written");
		opened.done(Action::StageAll).expect("staged");
		let commit = opened.act(Action::Commit(String::from("mine"), SignOff::No, Hooks::Run));
		opened.until(|_| began.exists());
		opened.session.update(&mut opened.cx, |session, cx| session.cancel_activity(commit, cx));
		assert_eq!(opened.result(commit), Err(Failure::Stopped));
		assert_eq!(opened.words().len(), 3);
	}

	#[test]
	fn follow_test_pull_that_brings_my_changes_back_is_told_by_what_it_brought() {
		let sandbox = Sandbox::new();
		let (folder, elsewhere) = sandbox.with_remote("both");
		let mut opened = Opened::announced(&sandbox, &folder);
		let mut told = |mine: &str| {
			fs::write(folder.join(mine), "mine\n").expect("written");
			let pull = Action::WithStash {
				message: String::from("aside"),
				reapplies: true,
				then: Box::new(Action::Pull(PullFrom::default())),
			};
			let is_done = opened.done(pull).is_ok();
			let line = opened.session.read_with(&opened.cx, |session, _| session.activity.last().map(Activity::summary));
			let words = opened.words().pop().expect("a word about the pull");
			(is_done, line, words)
		};
		let expected = |is_done: bool, line: &str, words: &str| {
			let words = format!("both: {words}");
			(is_done, Some(String::from(line)), words)
		};
		let nothing = "Already up to date";
		assert_eq!(told("untouched"), expected(true, nothing, nothing));
		let pulled = "Pulled origin refs/heads/main";
		let theirs = sandbox.pushed_from(&elsewhere, "file", "2\n");
		assert_eq!(told("untouched"), expected(true, pulled, "Pulled main from origin"));
		assert_eq!(sandbox.text(&folder, &["rev-parse", "HEAD"]), theirs);
		let theirs = sandbox.pushed_from(&elsewhere, "file", "3\n");
		assert_eq!(
			told("file"),
			expected(false, pulled, "Pulled main from origin, but some of your changes conflict with it")
		);
		assert_eq!(sandbox.text(&folder, &["rev-parse", "HEAD"]), theirs);
	}

	#[test]
	fn follow_test_password_in_the_address_that_a_branch_follows_is_not_handed_to_macos() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("secret");
		// git itself writes such an address down for `git push --set-upstream <address>`
		sandbox.set(&folder, "branch.main.remote", "http://me:HUNTER2@127.0.0.1:1/x");
		let push = smol::block_on(sandbox.open(&folder).place_to_push()).expect("a place");
		let mut opened = Opened::announced(&sandbox, &folder);
		opened.done(Action::Push(push)).expect_err("nobody listens there");
		let words = opened.words();
		assert_eq!(words.len(), 1);
		assert!(!words[0].contains("HUNTER2"), "{words:?}");
	}

	#[test]
	fn follow_test_password_in_the_title_of_an_action_whose_undo_failed_is_not_handed_to_macos() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("typed", &[("file", b"1\n")]);
		let mut opened = Opened::announced(&sandbox, &folder);
		fs::write(folder.join("file"), b"2\n").expect("written");
		sandbox.git(&folder, &["add", "--all"]);
		// the undo notes keep the subject as it was typed, and a failed undo is told by the name of its action
		let subject = String::from("see https://me:HUNTER2@example.com/x");
		opened.done(Action::Commit(subject, SignOff::No, Hooks::Run)).expect("committed");
		assert!(Sandbox::journal_holds(&folder, b"HUNTER2"));
		sandbox.commit(&folder, "file", "3\n");
		let undone = opened.done(Action::Undo(None));
		assert!(matches!(undone, Err(Failure::UndoStale(_))), "{undone:?}");
		assert_eq!(opened.words(), ["typed: Undo failed: Commit \u{201c}see https://me:[removed]@example.com/x\u{201d}"]);
	}

	#[test]
	fn follow_test_push_that_fails_after_its_window_opened_another_repository_is_told_all_the_same() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("left");
		let server = TcpListener::bind("127.0.0.1:0").expect("a free local port");
		let address = server.local_addr().expect("the address of the port");
		sandbox.set(&folder, "remote.origin.url", format!("git://{address}/x"));
		let mut opened = Opened::announced(&sandbox, &folder);
		opened.act(Action::Push(PushTo::main()));
		server.set_nonblocking(true).expect("a port that is asked");
		let connected = RefCell::new(None);
		opened.until(|_| {
			let mut connected = connected.borrow_mut();
			*connected = connected.take().or(server.accept().ok());
			connected.is_some()
		});
		let Opened { cx, session, .. } = opened;
		// the push goes on without its window, and then the other side goes away
		cx.update(|_| drop(session));
		cx.run_until_parked();
		drop((server, connected));
		let began = Instant::now();
		while cx.shown_system_notifications().is_empty() && began.elapsed() < Duration::from_secs(10) {
			cx.run_until_parked();
			thread::sleep(Duration::from_millis(20));
		}
		let shown = cx.shown_system_notifications().into_iter();
		let words = shown.map(|shown| shown.body.to_string());
		assert_eq!(words.collect::<Vec<_>>(), ["Couldn't push main to origin"]);
	}

	#[test]
	fn follow_test_fetch_in_the_background_tells_news_and_a_failure_once_until_a_round_goes_through() {
		let sandbox = Sandbox::new();
		let (folder, elsewhere) = sandbox.with_remote("theirs");
		let mut opened = Opened::announced(&sandbox, &folder);
		opened.done(Action::FetchInBackground).expect("fetched");
		assert_eq!(opened.words(), [""; 0]);
		sandbox.pushed_from(&elsewhere, "file", "2\n");
		opened.done(Action::FetchInBackground).expect("fetched");
		opened.done(Action::FetchInBackground).expect("fetched");
		assert_eq!(opened.words(), ["theirs: 1 new commit on origin/main"]);
		let remote = sandbox.root().join("theirs.git");
		let away = sandbox.root().join("away.git");
		for round in 0..2 {
			fs::rename(&remote, &away).expect("moved away");
			for _ in 0..3 {
				opened.done(Action::FetchInBackground).expect_err("no remote");
			}
			let words = opened.words();
			assert_eq!(words.len(), 2 + round, "{words:?}");
			assert_eq!(words[1 + round], "theirs: Couldn't fetch origin");
			// a round that goes through says nothing, and the failure after it is a new one
			fs::rename(&away, &remote).expect("moved back");
			opened.done(Action::FetchInBackground).expect("fetched");
			assert_eq!(opened.words().len(), 2 + round);
		}
	}

	#[test]
	fn follow_test_find_while_its_window_is_in_front_is_told_neither_then_nor_late() {
		let sandbox = Sandbox::new();
		let (folder, elsewhere) = sandbox.with_remote("front");
		let other = sandbox.committed("other", &[("file", b"1\n")]);
		let mut windows = Windows::new();
		let (_, session) = windows.open(&sandbox, &folder);
		sandbox.pushed_from(&elsewhere, "file", "2\n");
		sandbox.git(&elsewhere, &["push", "--quiet", "origin", "HEAD:refs/heads/new"]);
		let found = windows.done(&session, Action::FetchInBackground);
		assert!(matches!(found, Ok(Done::Found(_))), "{found:?}");
		assert_eq!(windows.words(), [""; 0]);
		// the window of another repository comes to the front
		windows.open(&sandbox, &other);
		windows.done(&session, Action::FetchInBackground).expect("fetched");
		assert_eq!(windows.words(), [""; 0]);
		// what is found from then on is told
		sandbox.pushed_from(&elsewhere, "file", "3\n");
		windows.done(&session, Action::FetchInBackground).expect("fetched");
		assert_eq!(windows.words(), ["front: 1 new commit on origin/main"]);
	}

	#[test]
	fn follow_test_each_tick_in_the_settings_counts_for_its_own_kind_from_the_next_word_on() {
		let sandbox = Sandbox::new();
		let (folder, elsewhere) = sandbox.with_remote("chosen");
		let mut opened = Opened::announced(&sandbox, &folder);
		let file = SettingsFile::open(sandbox.root().join("settings.json")).expect("settings");
		opened.cx.update(|cx| cx.set_global(file.clone()));
		let fetch = |remote: &str| Action::Fetch(FetchFrom { remote: Some(OsString::from(remote)), prunes: false });
		let told = [
			"chosen: 1 new commit on origin/main",
			"chosen: 1 new branch, origin/",
			"chosen: Fetched origin",
			"chosen: Couldn't fetch nowhere",
		];
		for (turn, kind) in Notification::ALL.into_iter().enumerate() {
			let others = Notification::ALL.into_iter().filter(|other| *other != kind);
			file.edit(|settings: &mut Settings| settings.silenced = others.collect());
			sandbox.pushed_from(&elsewhere, "file", &format!("{turn}\n"));
			let branch = ["HEAD:refs/heads/a", "HEAD:refs/heads/b", "HEAD:refs/heads/c", "HEAD:refs/heads/d"][turn];
			sandbox.git(&elsewhere, &["push", "--quiet", "origin", branch]);
			opened.done(Action::FetchInBackground).expect("fetched");
			opened.done(fetch("origin")).expect("fetched");
			opened.done(fetch("nowhere")).expect_err("no remote");
			let words = opened.words();
			assert_eq!(words.len(), turn + 1, "{kind:?}: {words:?}");
			assert!(words[turn].starts_with(told[turn]), "{words:?}");
		}
		// what was not told while it was switched off is not told late
		file.edit(|settings: &mut Settings| settings.silenced.clear());
		opened.done(Action::FetchInBackground).expect("fetched");
		assert_eq!(opened.words().len(), 4);
	}

	#[test]
	fn follow_test_stash_that_fits_only_in_part_is_told_as_a_failure_and_not_as_done() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("partly", &[("file", b"1\n")]);
		fs::write(folder.join("file"), "mine\n").expect("written");
		sandbox.git(&folder, &["stash", "push", "--quiet"]);
		sandbox.commit(&folder, "file", "theirs\n");
		let stash = sandbox.text(&folder, &["rev-parse", "stash@{0}"]);
		let mut opened = Opened::announced(&sandbox, &folder);
		let file = SettingsFile::open(sandbox.root().join("settings.json")).expect("settings");
		opened.cx.update(|cx| cx.set_global(file.clone()));
		for (silenced, told) in [(Notification::Failed, 0), (Notification::Done, 1)] {
			file.edit(|settings: &mut Settings| settings.silenced = [silenced].into());
			let applied = opened.done(Action::ApplyStash { stash: stash.clone(), staged: false, delete: false });
			assert!(matches!(applied, Ok(Done::AppliedWithConflicts { .. })), "{applied:?}");
			assert_eq!(opened.words().len(), told, "{silenced:?}");
			sandbox.git(&folder, &["reset", "--quiet", "--hard"]);
		}
		assert_eq!(opened.words(), ["partly: Applying stash stopped at a conflict"]);
	}

	#[test]
	fn when_clicked_test_word_about_a_closed_window_asks_for_its_repository_by_the_whole_path() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("clicked");
		let mut opened = Opened::announced(&sandbox, &folder);
		let asked = Rc::new(RefCell::new(Vec::new()));
		let reopened = Rc::clone(&asked);
		opened.cx.update(|cx| Announcement::when_clicked(cx, move |folder, _| reopened.borrow_mut().push(folder)));
		opened.done(Action::Fetch(FetchFrom::default())).expect("fetched");
		let shown = opened.cx.shown_system_notifications();
		let response = SystemNotificationResponse { tag: shown[0].tag.clone(), action_id: None };
		opened.cx.simulate_system_notification_response(response);
		opened.cx.run_until_parked();
		assert_eq!(*asked.borrow(), [folder]);
	}

	#[test]
	fn follow_test_checkout_that_fails_before_it_begins_is_told_after_i_moved_on() {
		let sandbox = Sandbox::new();
		let one = sandbox.with_other_branch("one");
		let other = sandbox.committed("other", &[("file", b"1\n")]);
		let mut windows = Windows::new();
		let (first, session) = windows.open(&sandbox, &one);
		windows.open(&sandbox, &other);
		fs::write(one.join(".git/index"), "damaged").expect("written");
		let switch = Action::Switch(OsString::from("other"));
		let asked = session.downgrade();
		first.update(&mut windows.0, |_, window, cx| Session::begin(&asked, switch, window, cx)).expect("an open window");
		windows.until(|cx| {
			session.read_with(cx, |session, _| {
				let ended = session.activity.iter().any(Activity::failed);
				ended.then_some(())
			})
		});
		assert_eq!(windows.words(), ["one: Check Out failed: other"]);
	}
}
