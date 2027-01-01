use {
	super::{
		question::{Field, Question},
		session::Session,
	},
	crate::git::{Action, Repository, Risk},
	gpui::{App, WeakEntity, Window},
	std::ffi::OsString,
};

/// what is checked out goes to another commit
impl Question {
	pub fn reset(revision: &str) -> Self {
		Self {
			fields: vec![(Field::Revision, String::from(revision))],
			..Self::plain(
				"Reset to a Revision",
				"Resets \0 to the revision you pick. Changes you haven't committed stay. Undo brings back the commits this takes off \0.",
				"Reset",
				Action::Reset {
					to: OsString::from(revision),
					keeps_changes: true,
					// what it means for others is asked once the revision is known
					asked: Risk::NeverPushed,
				},
			)
		}
	}

	/// asks once more before commits leave the branch that others may have, and not for commits that are mine alone
	pub(super) fn reset_anyway(risk: Risk, reset: Action) -> Option<Self> {
		let (title, text, confirm) = match risk {
			Risk::NeverPushed => return None,
			Risk::Pushed => (
				"Take Pushed Commits off \0?",
				"Some of the commits you're taking off \0 may already be on a remote, so others may have them too. This reset only removes them here. After that \0 may be behind the remote, and once it diverges, Git will reject a push. Others keep the commits until someone overwrites the remote branch, and then whatever they built on them no longer fits. Undo brings the commits back here.",
				"Reset Anyway",
			),
			Risk::Main => (
				"Rewrite the History of a Main Branch?",
				"This reset takes commits off a main branch that others build on. It only removes them here. After that \0 may be behind the remote, and once it diverges, Git will reject a push. Overwriting a main branch on the remote takes those commits out from under everyone who has them. Undo brings the commits back here.",
				"Rewrite History",
			),
		};
		Some(Self::plain(title, text, confirm, reset))
	}
}

impl Session {
	/// resets what is checked out, and asks first where that takes commits off it that others may have
	pub fn reset(this: &WeakEntity<Self>, to: OsString, keeps_changes: bool, window: &mut Window, cx: &mut App) {
		let (session, asked) = (this.clone(), to.clone());
		let look = |repository: Repository| async move { repository.reset_risk(&asked).await };
		Self::look(this, "Reset", window, cx, look, move |risk, window, cx| {
			let reset = Action::Reset { to, keeps_changes, asked: risk };
			let question = Question::reset_anyway(risk, reset.clone());
			Self::act_after(&session, reset, question, window, cx);
		});
	}
}

#[cfg(test)]
mod tests {
	use {
		crate::{
			git::{Action, Done, Risk},
			sandbox::Sandbox,
			ui::{question::Question, session::Session},
			vcs::Failure,
		},
		gpui::{AppContext, Context, IntoElement, Render, TestAppContext, Window, div},
		gpui_component::{Root, WindowExt, button::ButtonVariant},
		std::{
			ffi::OsString,
			fs, thread,
			time::{Duration, Instant},
		},
	};

	struct Nothing;

	impl Render for Nothing {
		fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
			div()
		}
	}

	#[test]
	fn reset_test_changes_are_kept_unless_i_say_otherwise_and_never_go_for_good() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("sheet", &[("file", b"1\n"), ("other", b"1\n")]);
		// on a branch whose name says nothing about others, where nobody is to be warned of
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "topic"]);
		let first = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		sandbox.commit(&folder, "file", "2\n");
		fs::write(folder.join("other"), b"mine\n").expect("written");
		let start = sandbox.snapshot(&folder);
		let question = Question::reset(&first);
		assert_eq!(question.variant(), ButtonVariant::Primary);
		assert_eq!(
			question.boxes_at_first(&mut Default::default()),
			[(String::from("Keep Changes"), true, "The changes of the removed commits stay in your working tree.")]
		);
		assert!(question.answered(&[true], &["  "]).is_none());
		for (keeps, file) in [(true, "2\n"), (false, "1\n")] {
			let reset = question.answered(&[keeps], &[&first]).expect("an answer");
			let reset = sandbox.apply(&folder, reset);
			assert!(matches!(reset, Ok(Done::Reset(_))), "{reset:?}");
			assert_eq!(sandbox.text(&folder, &["rev-parse", "HEAD"]), first);
			let holds = |name: &str| fs::read_to_string(folder.join(name)).expect("readable");
			assert_eq!(holds("file"), file);
			assert_eq!(holds("other"), "mine\n");
			assert!(sandbox.apply(&folder, Action::Undo(None)).is_ok());
			assert_eq!(sandbox.snapshot(&folder), start);
		}
	}

	#[test]
	fn reset_test_name_of_a_branch_of_mine_is_never_taken_for_a_tag() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("name");
		sandbox.git(&folder, &["tag", "other", "main"]);
		let references = smol::block_on(sandbox.open(&folder).references()).expect("references");
		let question = Question::reset("").among(references);
		for (typed, meant) in [("other", "refs/heads/other"), ("HEAD~1", "HEAD~1")] {
			assert!(matches!(
				question.answered(&[true], &[typed]),
				Some(Action::Reset { to, keeps_changes: true, .. }) if to == meant
			));
		}
	}

	#[test]
	fn reset_anyway_test_only_commits_that_nobody_else_can_have_go_without_a_warning() {
		let ask = |risk| {
			let reset = Action::Reset { to: OsString::from("to"), keeps_changes: false, asked: risk };
			Question::reset_anyway(risk, reset)
		};
		assert!(ask(Risk::NeverPushed).is_none());
		for (risk, words) in
			[(Risk::Pushed, "others may have them too"), (Risk::Main, "a main branch that others build on")]
		{
			let question = ask(risk).expect("a warning");
			assert!(question.text.contains(words), "{}", question.text);
			// return says no yes to it
			assert_eq!(question.variant(), ButtonVariant::Danger);
			assert!(matches!(
				question.answered(&[], &[]),
				Some(Action::Reset { to, keeps_changes: false, asked }) if to == "to" && asked == risk
			));
		}
	}

	#[test]
	fn reset_test_commit_of_mine_goes_at_once_and_a_pushed_one_only_after_a_yes() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("window");
		// without a default of the remote every branch there counts as a main one
		sandbox.git(&folder, &["remote", "set-head", "origin", "main"]);
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "topic"]);
		sandbox.commit(&folder, "file", "pushed\n");
		sandbox.git(&folder, &["push", "--quiet", "origin", "topic"]);
		let pushed = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		sandbox.commit(&folder, "file", "mine\n");
		let mut app = TestAppContext::single();
		app.update(gpui_component::init);
		let repository = sandbox.open(&folder);
		let session = app.new(|cx| Session::new(repository, cx));
		let (_, cx) = app.add_window_view(|window, cx| Root::new(cx.new(|_| Nothing), window, cx));
		let head = || sandbox.text(&folder, &["rev-parse", "HEAD"]);
		let mut reset = |to: &str| {
			let to = OsString::from(to);
			cx.update(|window, cx| Session::reset(&session.downgrade(), to, true, window, cx));
			let (before, began) = (head(), Instant::now());
			// ends with the question or with the reset itself, whichever comes
			loop {
				cx.run_until_parked();
				let asks = cx.update(|window, cx| window.has_active_dialog(cx));
				if asks || head() != before {
					return asks;
				}
				assert!(began.elapsed() < Duration::from_secs(20), "nothing came");
				thread::sleep(Duration::from_millis(5));
			}
		};
		assert!(!reset("HEAD~1"));
		assert_eq!(head(), pushed);
		assert!(reset("HEAD~1"));
		assert_eq!(head(), pushed);
		// and git's side of it refuses what nobody was asked about
		let unasked = Action::Reset { to: OsString::from("HEAD~1"), keeps_changes: true, asked: Risk::NeverPushed };
		assert_eq!(sandbox.apply(&folder, unasked), Err(Failure::ResetsAnother));
	}
}
