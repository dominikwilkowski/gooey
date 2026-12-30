use {
	super::{gh_warning::GhWarning, session::Session},
	crate::github::{GitHub, Unanswered},
	gpui::{AppContext, Context, Entity, Global, SharedString, Task},
	std::{collections::HashMap, sync::Arc, time::Duration},
};

/// what is known about one commit of one repository
#[derive(Default)]
struct Known {
	/// the last answer of github, and none until there is one
	said: Option<SharedString>,
	/// whether nobody asks again for now, because the answer is new or still on its way, or there was none just now
	holds: bool,
}

/// what github itself says about the signatures of commits, each by the name of its repository there and its hash,
/// because a fork can have the same commit and another answer
/// it is asked through gh about the one commit whose details show, and what it said is kept while the app runs, and
/// on the disk for the runs after it
#[derive(Default)]
pub struct HostedSignatures {
	known: HashMap<(String, String), Known>,
	/// github has said that it was asked too much, and is left alone for a while
	rests: bool,
}

impl Global for HostedSignatures {}

impl HostedSignatures {
	/// how long the details of a commit show before github is asked about it
	/// gh is never stopped, because it may be renewing the login, so it is not started for the commits that
	/// are only passed on the way through a history
	const PAUSE: Duration = Duration::from_millis(300);
	/// how long the disk is not asked again whether an answer still holds, which knows for how long one does
	const HOLDS: Duration = Duration::from_secs(60 * 60);
	/// how long github is not asked again about a commit that got no answer, such as one that is not pushed yet
	const WAITS: Duration = Duration::from_secs(60);
	/// how long it is asked about no commit at all once it said that it was too much
	const RESTS: Duration = Duration::from_secs(10 * 60);

	/// the line for the details of a commit, and nothing until github has answered
	/// `asking` is what the view began for the commit that it shows and drops with it, so that one without an
	/// answer, such as a commit that is not pushed yet, is asked about again when it is shown some time later
	/// nothing is asked where no remote is a repository on github.com, and no answer is no line, whatever the reason
	pub fn line<View: 'static>(
		session: &Entity<Session>,
		commit: &str,
		asking: &mut Option<Task<()>>,
		cx: &mut Context<View>,
	) -> Option<SharedString> {
		let session = session.read(cx);
		let place = session.references.ready()?.github_name.clone()?;
		let about = (place, String::from(commit));
		let all = cx.try_global::<Self>();
		let known = all.and_then(|all| all.known.get(&about));
		// an answer that is asked about again shows until the new one is there
		let said = known.and_then(|known| known.said.clone());
		let holds = known.is_some_and(|known| known.holds);
		if holds || asking.is_some() || all.is_some_and(|all| all.rests) {
			return said;
		}
		let github = GitHub::new(Arc::clone(session.repository.runner()));
		let pause = cx.background_executor().timer(Self::PAUSE);
		*asking = Some(cx.spawn(async move |_, cx| {
			pause.await;
			cx.update(|cx| {
				let all = cx.default_global::<Self>();
				let known = all.known.entry(about.clone()).or_default();
				// an earlier look at the commit may still wait for its answer
				if known.holds {
					return;
				}
				known.holds = true;
				let (place, commit) = about.clone();
				let said = cx.background_spawn(async move { github.verification(&place, &commit).await });
				// on its own from here, so that the answer is kept for a commit that was left before it came
				cx.spawn(async move |cx| {
					let said = said.await;
					let is_too_much = matches!(said, Err(Unanswered::TooMany));
					let waits = cx.update(|cx| {
						// the details have no place for a gh that is missing or logged out, so the card says it
						GhWarning::hear(&said, cx);
						let all = cx.default_global::<Self>();
						all.rests |= is_too_much;
						let Ok(said) = said else {
							return if is_too_much { Self::RESTS } else { Self::WAITS };
						};
						let known = all.known.entry(about.clone()).or_default();
						known.said = Some(SharedString::from(said.to_string()));
						// another window can show the commit too, and only one of them started gh
						cx.refresh_windows();
						Self::HOLDS
					});
					cx.background_executor().timer(waits).await;
					cx.update(|cx| {
						let all = cx.default_global::<Self>();
						all.rests &= !is_too_much;
						all.known.entry(about).or_default().holds = false;
					});
				})
				.detach();
			});
		}));
		said
	}
}

#[cfg(test)]
mod tests {
	use {
		super::HostedSignatures,
		crate::{
			git::Repository,
			github::Unanswered,
			sandbox::Sandbox,
			ui::{changeset::Changeset, gh_warning::GhWarning, preferences::Preferences, session::Session},
		},
		gpui::{AppContext, Entity, SharedString, Task, TestAppContext, VisualTestContext},
		gpui_component::Root,
		std::{
			fs,
			path::Path,
			thread,
			time::{Duration, Instant, SystemTime},
		},
	};

	impl Sandbox {
		/// a repository of this sandbox whose questions to github go to a script, which notes each address that
		/// it is asked for and knows only the commits that were pushed
		fn hosted(&self, folder: &Path) -> Repository {
			let waits = format!("echo \"$8\" >> asked\n{}", Self::waits_while("[ -e slow ]"));
			let answers = r#"
				grep -q "${8##*/}" pushed 2>/dev/null || { echo 'gh: No commit found (HTTP 422)' >&2; exit 1; }
				echo "$8" >> answered
				echo '{"verified":false,"reason":"unknown_key"}'"#;
			let gh = waits + answers;
			Repository::new(folder.into(), self.searching(&self.programs(Some(&gh))))
		}

		fn github_has(&self, commits: &str) {
			fs::write(self.root().join("pushed"), commits).expect("written");
		}

		/// the addresses that github was asked for
		fn asked_github(&self) -> Vec<String> {
			self.noted("asked")
		}

		fn noted(&self, file: &str) -> Vec<String> {
			let noted = fs::read_to_string(self.root().join(file));
			noted.unwrap_or_default().lines().map(String::from).collect()
		}

		/// the details of commits of a repository on github, in a window
		fn shown_details(
			&self,
			folder: &Path,
			cx: &mut TestAppContext,
		) -> (Entity<Changeset>, Entity<Session>, VisualTestContext) {
			cx.executor().allow_parking();
			cx.update(gpui_component::init);
			let address = "https://github.com/owner/name.git";
			self.git(folder, &["remote", "add", "origin", address]);
			let repository = self.hosted(folder);
			let session = cx.new(|cx| Session::new(repository, cx));
			let changeset = cx.new(|_| Changeset::new(session.clone()));
			let (_, cx) = cx.add_window_view(|window, cx| Root::new(changeset.clone(), window, cx));
			(changeset, session, cx.clone())
		}
	}

	impl HostedSignatures {
		/// time enough for a question that should not be asked to be asked
		fn linger(cx: &mut VisualTestContext) {
			for _ in 0..40 {
				cx.run_until_parked();
				cx.executor().advance_clock(Self::PAUSE);
				thread::sleep(Duration::from_millis(10));
			}
		}

		/// waits for what comes after the pause, whose clock is the one of the test, while git and gh run outside of it
		fn until(cx: &mut VisualTestContext, is_so: impl Fn(&mut VisualTestContext) -> bool) {
			Preferences::until(cx, |cx| {
				cx.executor().advance_clock(Self::PAUSE);
				is_so(cx)
			});
		}

		fn known(commit: &str, cx: &mut VisualTestContext) -> Option<SharedString> {
			cx.update(|_, cx| {
				let mut known = cx.try_global::<Self>()?.known.iter();
				known.find(|((_, hash), _)| hash == commit)?.1.said.clone()
			})
		}

		/// asks as a view that shows the commit does with every frame, until github has answered
		fn answered(
			session: &Entity<Session>,
			commit: &str,
			asked: &mut Option<Task<()>>,
			cx: &mut VisualTestContext,
		) -> SharedString {
			let view = cx.new(|_| ());
			let began = Instant::now();
			loop {
				cx.run_until_parked();
				let line = view.update(cx, |_, cx| Self::line(session, commit, asked, cx));
				if let Some(line) = line {
					return line;
				}
				assert!(began.elapsed() < Duration::from_secs(20), "no answer");
				cx.executor().advance_clock(Self::PAUSE);
				thread::sleep(Duration::from_millis(5));
			}
		}

		/// shows the commit as a view does that comes to it anew, until something is so
		fn shown_until(
			session: &Entity<Session>,
			commit: &str,
			cx: &mut VisualTestContext,
			is_so: impl Fn(&mut VisualTestContext) -> bool,
		) {
			let view = cx.new(|_| ());
			let mut asked = None;
			let began = Instant::now();
			while !{
				cx.run_until_parked();
				view.update(cx, |_, cx| Self::line(session, commit, &mut asked, cx));
				is_so(cx)
			} {
				assert!(began.elapsed() < Duration::from_secs(20), "it never was");
				cx.executor().advance_clock(Self::PAUSE);
				thread::sleep(Duration::from_millis(5));
			}
		}
	}

	#[gpui::test]
	fn line_test_github_is_asked_once_for_a_commit_and_again_only_for_one_that_it_did_not_know(cx: &mut TestAppContext) {
		cx.executor().allow_parking();
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("hosted", &[("file", b"1\n")]);
		let commit = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		let repository = sandbox.hosted(&folder);
		let session = cx.new(|cx| Session::new(repository, cx));
		let cx = cx.add_empty_window();
		let ready = |cx: &mut VisualTestContext| {
			let began = Instant::now();
			while {
				cx.run_until_parked();
				session.read_with(cx, |session, _| session.references.ready().is_none())
			} {
				assert!(began.elapsed() < Duration::from_secs(20), "never read");
				thread::sleep(Duration::from_millis(5));
			}
		};
		ready(cx);
		let view = cx.new(|_| ());
		let line = |asked: &mut Option<Task<()>>, cx: &mut VisualTestContext| {
			view.update(cx, |_, cx| HostedSignatures::line(&session, &commit, asked, cx))
		};
		// no remote is on github, so nobody there is told which commit is looked at
		let mut asked = None;
		assert_eq!(line(&mut asked, cx), None);
		HostedSignatures::linger(cx);
		assert_eq!((asked.is_some(), sandbox.asked_github()), (false, Vec::new()));
		let address = "git@github.com:owner/.dotfiles.git";
		sandbox.git(&folder, &["remote", "add", "origin", address]);
		session.update(cx, |session, cx| session.refresh(cx));
		let named = |session: &Session| {
			let references = session.references.ready();
			references.is_some_and(|references| references.github_name.is_some())
		};
		let began = Instant::now();
		while !session.read_with(cx, |session, _| named(session)) {
			cx.run_until_parked();
			assert!(began.elapsed() < Duration::from_secs(20), "never read");
			thread::sleep(Duration::from_millis(5));
		}
		// github does not have the commit yet: one question, however often the details are drawn
		for _ in 0..3 {
			assert_eq!(line(&mut asked, cx), None);
			HostedSignatures::linger(cx);
		}
		let question = format!("repos/owner/.dotfiles/commits/{commit}");
		assert_eq!((asked.is_some(), sandbox.asked_github()), (true, vec![question.clone()]));
		// it is pushed, and the next time the commit is shown github is asked again
		sandbox.github_has(&commit);
		let said = HostedSignatures::answered(&session, &commit, &mut None, cx);
		assert_eq!(said, "Not verified on GitHub (unknown key)");
		assert_eq!(sandbox.asked_github(), [question.clone(), question.clone()]);
		// from then on every view has the answer at once, and nobody asks
		let mut later = None;
		assert_eq!(line(&mut later, cx), Some(said));
		HostedSignatures::linger(cx);
		assert_eq!((later.is_some(), sandbox.asked_github().len()), (false, 2));
	}

	#[gpui::test]
	fn line_test_github_that_was_asked_too_much_is_left_alone_about_every_commit_for_a_while(cx: &mut TestAppContext) {
		cx.executor().allow_parking();
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("hosted", &[("file", b"1\n")]);
		let address = "https://github.com/owner/name.git";
		sandbox.git(&folder, &["remote", "add", "origin", address]);
		let gh = r#"echo "$8" >> asked
			[ -e pushed ] || { echo 'gh: API rate limit exceeded for user ID 1. (HTTP 403)' >&2; exit 1; }
			echo '{"verified":true,"reason":"valid"}'"#;
		let programs = sandbox.programs(Some(gh));
		let repository = Repository::new(folder, sandbox.searching(&programs));
		let session = cx.new(|cx| Session::new(repository, cx));
		let cx = cx.add_empty_window();
		HostedSignatures::shown_until(&session, "one", cx, |cx| {
			cx.update(|_, cx| cx.try_global::<HostedSignatures>().is_some_and(|known| known.rests))
		});
		sandbox.github_has("both");
		let view = cx.new(|_| ());
		let show = |commit: &str, cx: &mut VisualTestContext| {
			let mut asked = None;
			view.update(cx, |_, cx| HostedSignatures::line(&session, commit, &mut asked, cx));
			HostedSignatures::linger(cx);
		};
		for commit in ["one", "two"] {
			show(commit, cx);
		}
		assert_eq!(sandbox.asked_github().len(), 1);
		cx.executor().advance_clock(HostedSignatures::RESTS);
		cx.run_until_parked();
		for commit in ["one", "two"] {
			let said = HostedSignatures::answered(&session, commit, &mut None, cx);
			assert_eq!(said, "Verified on GitHub");
		}
		assert_eq!(sandbox.asked_github().len(), 3);
	}

	#[gpui::test]
	fn line_test_only_the_signed_commit_whose_details_show_is_asked_about(cx: &mut TestAppContext) {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("hosted", &[("file", b"1\n")]);
		let [mine, other, unsigned] = sandbox.signed(&folder);
		sandbox.github_has(&format!("{mine}\n{other}\n{unsigned}\n"));
		let (changeset, _, mut cx) = sandbox.shown_details(&folder, cx);
		let cx = &mut cx;
		let question = |commit: &str| format!("repos/owner/name/commits/{commit}");
		let show = |commit: &String, cx: &mut VisualTestContext| {
			let commit = Some(commit.clone());
			changeset.update(cx, |changeset, cx| changeset.show(commit, Vec::new(), cx));
		};
		let known = |commit: &str, cx: &mut VisualTestContext| HostedSignatures::known(commit, cx).is_some();
		// a commit that nobody signed has no line about its signature, so github is not asked about it
		show(&unsigned, cx);
		HostedSignatures::linger(cx);
		assert_eq!(sandbox.asked_github(), Vec::<String>::new());
		show(&mine, cx);
		HostedSignatures::until(cx, |cx| known(&mine, cx));
		HostedSignatures::linger(cx);
		assert_eq!(sandbox.asked_github(), [question(&mine)]);
		// the other signed commit is asked about once, and going back and forth asks nothing more
		show(&other, cx);
		HostedSignatures::until(cx, |cx| known(&other, cx));
		for commit in [&mine, &other, &unsigned, &mine] {
			show(commit, cx);
			HostedSignatures::linger(cx);
		}
		assert_eq!(sandbox.asked_github(), [question(&mine), question(&other)]);
	}

	#[gpui::test]
	fn line_test_commit_that_is_left_and_shown_again_before_the_answer_is_asked_about_once(cx: &mut TestAppContext) {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("hosted", &[("file", b"1\n")]);
		let [mine, other, _] = sandbox.signed(&folder);
		sandbox.github_has(&format!("{mine}\n{other}\n"));
		let (changeset, _, mut cx) = sandbox.shown_details(&folder, cx);
		let cx = &mut cx;
		let questions = [&mine, &other].map(|commit| format!("repos/owner/name/commits/{commit}"));
		// github takes its time, and meanwhile the other commit is looked at and then the first one again
		fs::write(sandbox.root().join("slow"), "").expect("written");
		for (asked, commit) in [(1, &mine), (2, &other), (2, &mine)] {
			let commit = Some(commit.clone());
			changeset.update(cx, |changeset, cx| changeset.show(commit, Vec::new(), cx));
			HostedSignatures::until(cx, |_| sandbox.asked_github().len() == asked);
			HostedSignatures::linger(cx);
		}
		fs::remove_file(sandbox.root().join("slow")).expect("removed");
		// the answer about the commit that was left is kept as well, because gh ran for it to its end
		let said = Some(SharedString::from("Not verified on GitHub (unknown key)"));
		for commit in [&mine, &other] {
			HostedSignatures::until(cx, |cx| HostedSignatures::known(commit, cx).is_some());
			assert_eq!(HostedSignatures::known(commit, cx), said);
		}
		HostedSignatures::linger(cx);
		assert_eq!(sandbox.asked_github(), questions);
		// both at once, so either can be first
		let mut answered = sandbox.noted("answered");
		answered.sort_by_key(|answered| *answered != questions[0]);
		assert_eq!(answered, questions);
	}

	#[gpui::test]
	fn line_test_commit_that_is_only_passed_on_the_way_through_the_history_starts_no_gh(cx: &mut TestAppContext) {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("hosted", &[("file", b"1\n")]);
		let [mine, other, _] = sandbox.signed(&folder);
		sandbox.github_has(&format!("{mine}\n{other}\n"));
		let (changeset, _, mut cx) = sandbox.shown_details(&folder, cx);
		let cx = &mut cx;
		let show = |commit: &String, cx: &mut VisualTestContext| {
			let commit = Some(commit.clone());
			changeset.update(cx, |changeset, cx| changeset.show(commit, Vec::new(), cx));
		};
		show(&mine, cx);
		// long enough for git to read the commit and its signature, and no time at all on the clock of the pause
		for _ in 0..40 {
			cx.run_until_parked();
			thread::sleep(Duration::from_millis(10));
		}
		show(&other, cx);
		HostedSignatures::until(cx, |cx| HostedSignatures::known(&other, cx).is_some());
		HostedSignatures::linger(cx);
		assert_eq!(sandbox.asked_github(), [format!("repos/owner/name/commits/{other}")]);
	}

	#[gpui::test]
	fn line_test_nothing_is_asked_while_the_tree_hides_the_details(cx: &mut TestAppContext) {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("hosted", &[("file", b"1\n")]);
		let [mine, _, unsigned] = sandbox.signed(&folder);
		sandbox.github_has(&mine);
		let (changeset, session, mut cx) = sandbox.shown_details(&folder, cx);
		let cx = &mut cx;
		let show = |commit: &String, cx: &mut VisualTestContext| {
			let commit = Some(commit.clone());
			changeset.update(cx, |changeset, cx| changeset.show(commit, Vec::new(), cx));
		};
		show(&unsigned, cx);
		changeset.update_in(cx, |changeset, window, cx| changeset.show_tree(window, cx));
		show(&mine, cx);
		// the signature is read, so nothing but the tree keeps the question back
		let signatures = session.read_with(cx, |session, _| session.signatures.clone());
		Preferences::until(cx, |cx| {
			let reason = signatures.update(cx, |signatures, cx| signatures.reason(&mine, cx));
			reason.is_some()
		});
		HostedSignatures::linger(cx);
		assert_eq!(sandbox.asked_github(), Vec::<String>::new());
		changeset.update(cx, |changeset, cx| changeset.show_changes(cx));
		HostedSignatures::until(cx, |_| !sandbox.noted("answered").is_empty());
		HostedSignatures::linger(cx);
		assert_eq!(sandbox.asked_github(), [format!("repos/owner/name/commits/{mine}")]);
	}

	#[gpui::test]
	fn line_test_every_window_that_shows_the_commit_draws_the_answer(cx: &mut TestAppContext) {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("hosted", &[("file", b"1\n")]);
		let [mine, _, _] = sandbox.signed(&folder);
		sandbox.github_has(&mine);
		let (first, session, mut cx) = sandbox.shown_details(&folder, cx);
		let second = cx.update(|_, cx| cx.new(|_| Changeset::new(session.clone())));
		let shown = second.clone();
		let (_, other) = cx.cx.add_window_view(|window, cx| Root::new(shown, window, cx));
		let other = other.clone();
		let mut windows = [cx.clone(), other];
		fs::write(sandbox.root().join("slow"), "").expect("written");
		for changeset in [&first, &second] {
			let commit = Some(mine.clone());
			changeset.update(&mut cx, |changeset, cx| changeset.show(commit, Vec::new(), cx));
		}
		HostedSignatures::until(&mut cx, |_| !sandbox.asked_github().is_empty());
		HostedSignatures::linger(&mut cx);
		// the message stands below the signature, so one more line there moves it down
		let mut below = || windows.each_mut().map(|cx| cx.debug_bounds("message").expect("drawn").top());
		let before = below();
		fs::remove_file(sandbox.root().join("slow")).expect("removed");
		HostedSignatures::until(&mut cx, |cx| HostedSignatures::known(&mine, cx).is_some());
		HostedSignatures::linger(&mut cx);
		let after = below();
		assert_eq!([after[0] > before[0], after[1] > before[1]], [true, true], "{before:?} {after:?}");
	}

	#[gpui::test]
	fn line_test_gh_that_is_missing_or_logged_out_is_warned_about_and_its_next_answer_ends_that(cx: &mut TestAppContext) {
		cx.executor().allow_parking();
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("hosted", &[("file", b"1\n")]);
		let commit = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		let address = "https://github.com/owner/name.git";
		sandbox.git(&folder, &["remote", "add", "origin", address]);
		let gh = r#"echo "$8" >> asked
			[ -e out ] && { echo 'You are not logged into any accounts on github.com' >&2; exit 1; }
			[ -e pushed ] || { echo 'gh: No commit found (HTTP 422)' >&2; exit 1; }
			echo '{"verified":true,"reason":"valid"}'"#;
		let programs = sandbox.programs(Some(gh));
		let repository = Repository::new(folder, sandbox.searching(&programs));
		let session = cx.new(|cx| Session::new(repository, cx));
		let cx = cx.add_empty_window();
		let known = |cx: &mut VisualTestContext| cx.update(|_, cx| cx.try_global::<GhWarning>().cloned());
		// a commit that github does not have yet says nothing about gh
		HostedSignatures::shown_until(&session, &commit, cx, |_| !sandbox.asked_github().is_empty());
		HostedSignatures::linger(cx);
		assert_eq!(known(cx), None);
		// gh is gone, which the list of github would say in its place, and the details of a commit have none
		let (there, away) = (programs.join("gh"), programs.join("away"));
		fs::rename(&there, &away).expect("moved");
		HostedSignatures::shown_until(&session, &commit, cx, |cx| known(cx) == Some(GhWarning::Shown(Unanswered::Missing)));
		// installed again, and without a login
		fs::rename(&away, &there).expect("moved");
		fs::write(sandbox.root().join("out"), "").expect("written");
		HostedSignatures::shown_until(&session, &commit, cx, |cx| {
			matches!(known(cx), Some(GhWarning::Shown(Unanswered::LoggedOut(_))))
		});
		// logged in from a terminal: the answer about the commit is the end of the warning as well
		fs::remove_file(sandbox.root().join("out")).expect("removed");
		sandbox.github_has(&commit);
		let said = HostedSignatures::answered(&session, &commit, &mut None, cx);
		assert_eq!(said, "Verified on GitHub");
		assert_eq!(known(cx), Some(GhWarning::Quiet));
	}

	#[gpui::test]
	fn line_test_answer_about_one_repository_is_never_shown_for_another_one(cx: &mut TestAppContext) {
		cx.executor().allow_parking();
		let sandbox = Sandbox::new();
		let gh = r#"case "$8" in
			repos/owner/*) echo '{"verified":true,"reason":"valid"}' ;;
			*) echo '{"verified":false,"reason":"unknown_key"}' ;;
			esac"#;
		let runner = sandbox.searching(&sandbox.programs(Some(gh)));
		let session = |name: &str, address: Option<&'static str>, cx: &mut TestAppContext| {
			let folder = sandbox.committed(name, &[("file", b"1\n")]);
			if let Some(address) = address {
				sandbox.git(&folder, &["remote", "add", "origin", address]);
			}
			let repository = Repository::new(folder, runner.clone());
			cx.new(|cx| Session::new(repository, cx))
		};
		let owner = session("owner", Some("https://github.com/owner/name.git"), cx);
		let fork = session("fork", Some("https://github.com/fork/name.git"), cx);
		let local = session("local", None, cx);
		let cx = cx.add_empty_window();
		let said = HostedSignatures::answered(&owner, "abc", &mut None, cx);
		assert_eq!(said, "Verified on GitHub");
		// no remote there is on github, so github said nothing about it
		let view = cx.new(|_| ());
		let line = view.update(cx, |_, cx| HostedSignatures::line(&local, "abc", &mut None, cx));
		assert_eq!(line, None);
		let said = HostedSignatures::answered(&fork, "abc", &mut None, cx);
		assert_eq!(said, "Not verified on GitHub (unknown key)");
	}

	#[gpui::test]
	fn line_test_no_from_github_is_asked_about_again_after_a_day_also_while_the_app_runs(cx: &mut TestAppContext) {
		cx.executor().allow_parking();
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("hosted", &[("file", b"1\n")]);
		let address = "https://github.com/owner/name.git";
		sandbox.git(&folder, &["remote", "add", "origin", address]);
		let gh = r#"[ -e pushed ] && { echo '{"verified":true,"reason":"valid"}'; exit; }
			echo '{"verified":false,"reason":"unknown_key"}'"#;
		let programs = sandbox.programs(Some(gh));
		let repository = Repository::new(folder, sandbox.searching(&programs));
		let session = cx.new(|cx| Session::new(repository, cx));
		let cx = cx.add_empty_window();
		let said = HostedSignatures::answered(&session, "abc", &mut None, cx);
		assert_eq!(said, "Not verified on GitHub (unknown key)");
		// the key is added on github, and two days pass for the app and for the disk
		sandbox.github_has("the key");
		let two_days = Duration::from_secs(2 * 24 * 60 * 60);
		let cache = sandbox.root().join("home/Library/Caches/Gooey/signatures");
		for file in fs::read_dir(cache).expect("kept") {
			let file = fs::File::options().write(true).open(file.expect("a file").path());
			let written = SystemTime::now() - two_days;
			file.and_then(|file| file.set_modified(written)).expect("a date");
		}
		cx.executor().advance_clock(two_days);
		cx.run_until_parked();
		let view = cx.new(|_| ());
		let mut asked = None;
		let mut line = None;
		for _ in 0..40 {
			line = view.update(cx, |_, cx| HostedSignatures::line(&session, "abc", &mut asked, cx));
			cx.executor().advance_clock(HostedSignatures::PAUSE);
			cx.run_until_parked();
			thread::sleep(Duration::from_millis(10));
		}
		assert_eq!(line.as_deref(), Some("Verified on GitHub"));
	}
}
