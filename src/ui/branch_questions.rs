use {
	super::{
		question::{Field, Question},
		session::Session,
	},
	crate::{
		git::{Action, Hooks, MergeCommit, NewTag, OwnCommits, PushTo, Repository, Risk},
		jj::{self, Moved, Target},
		vcs::{Commit, Head, Place, References},
	},
	gpui::{App, WeakEntity, Window},
	std::ffi::{OsStr, OsString},
};

/// the questions about branches and tags
impl Question {
	/// asks which branch to merge into the one that is checked out
	pub fn merge(branch: &str) -> Self {
		Self {
			fields: vec![(Field::Branch, String::from(branch))],
			..Self::plain(
				"Merge",
				"Merges the branch you pick into \0.",
				"Merge",
				Action::Merge(OsString::new(), MergeCommit::Always),
			)
		}
	}

	/// asks on top of which branch the commits of the one that is checked out are made anew
	pub fn rebase(branch: &str) -> Self {
		Self {
			fields: vec![(Field::Branch, String::from(branch))],
			..Self::plain(
				"Rebase",
				"Rebases \0 onto the branch you pick. The rebased commits get new hashes. Undo brings the old ones back.",
				"Rebase",
				// what it means for others is asked once the branch is known
				Action::Rebase(OsString::new(), Risk::NeverPushed),
			)
		}
	}

	/// asks once more before a rebase makes commits anew that others may have, and not for commits that are mine alone
	pub fn rebase_anyway(risk: Risk, rebase: Action) -> Option<Self> {
		let (title, text, confirm) = match risk {
			Risk::NeverPushed => return None,
			Risk::Pushed => (
				"Rebase Pushed Commits?",
				"Some of the commits you're rebasing may already be on a remote, so others may have them too. This rebase only replaces them here. After that \0 and the remote may have diverged, and if so, Git will reject a push. Others keep the old commits until someone overwrites the remote branch, and then whatever they built on them no longer fits. Undo brings the old commits back here.",
				"Rebase Anyway",
			),
			Risk::Main => (
				"Rewrite the History of a Main Branch?",
				"This rebase rewrites commits on a main branch that others build on. It only replaces them here. After that \0 and the remote may have diverged, and if so, Git will reject a push. Overwriting a main branch on the remote takes those commits out from under everyone who has them. Undo brings the old commits back here.",
				"Rewrite History",
			),
		};
		Some(Self::plain(title, text, confirm, rebase))
	}

	/// asks where changes of jj are moved to, which `what` names
	pub fn rebase_jj(moved: Moved, what: &str) -> Self {
		Self {
			fields: vec![(Field::Bookmark, String::new())],
			..Self::plain(
				"Rebase",
				format!("Rebases {what} onto the bookmark you pick. Undo takes it back."),
				"Rebase",
				jj::Action::Rebase { moved, onto: Target::Current },
			)
		}
	}

	/// asks before changes move that others may have, where `reason` says why jj wouldn't do it by itself
	/// it also asks where they go unless there is a place for them already, with what its sentence calls that
	pub fn rebase_immutable(moved: Target, onto: Option<(Target, &str)>, what: &str, reason: &str) -> Self {
		let fields = if onto.is_none() { vec![(Field::Bookmark, String::new())] } else { Vec::new() };
		let (onto, place) = onto.unwrap_or((Target::Current, "the bookmark you pick"));
		let question = Self::plain(
			"Rebase Immutable Changes?",
			format!(
				"Moves {what} onto {place}. {reason}. Once you push this, everyone who has the old version ends up with both, and has to move their work over to the new one. Tags stay on the old version. Undo takes it back here."
			),
			"Rebase Anyway",
			jj::Action::Rebase { moved: Moved::Immutable(moved), onto },
		);
		Self { fields, ..question }
	}

	/// asks where a copy of a change goes, which is empty right below the current one where that has all of it already
	pub fn duplicate(target: Target, name: &str, is_below: bool) -> Self {
		Self {
			fields: vec![(Field::Bookmark, String::from(if is_below { "" } else { "@" }))],
			..Self::plain(
				"Duplicate Change",
				format!(
					"Puts a copy of \u{201c}{name}\u{201d} on top of the bookmark you pick. With @ it goes right below your current change, so its edits show up in your files."
				),
				"Duplicate",
				jj::Action::Duplicate { target, onto: Target::Current },
			)
		}
	}

	/// asks for another name of a branch of mine
	pub fn rename_branch(branch: &OsStr) -> Self {
		Self {
			fields: vec![(Field::Name, branch.to_string_lossy().into_owned())],
			..Self::plain(
				"Rename Branch",
				format!("Renames the branch \u{201c}{}\u{201d}.", branch.display()),
				"Rename",
				Action::RenameBranch { from: OsString::from(branch), to: OsString::from(branch) },
			)
		}
	}

	/// asks before some branches of mine go, where the action of the question is the one for the first of them
	pub fn delete_branches(branches: &[OsString]) -> Option<Self> {
		let first = branches.first()?;
		let delete = Action::DeleteBranch(first.clone(), OwnCommits::Keep);
		Some(match branches {
			[only] => Self::plain(
				"Delete Branch",
				format!("Deletes the local branch \u{201c}{}\u{201d}. Remote branches stay.", only.display()),
				"Delete Branch",
				delete,
			),
			several => Self {
				items: several.iter().map(|branch| branch.to_string_lossy().into_owned()).collect(),
				..Self::plain(
					"Delete Branches",
					"Deletes these local branches. Remote branches stay.",
					"Delete Branches",
					delete,
				)
			},
		})
	}

	/// asks for the name of a tag at a branch or a commit
	pub fn create_tag(revision: &str) -> Self {
		Self {
			fields: vec![
				(Field::Name, String::new()),
				(Field::Revision, String::from(revision)),
				(Field::TagMessage, String::new()),
			],
			..Self::plain(
				"Create New Tag",
				"Creates a local tag at the revision you enter.",
				"Create Tag",
				Action::CreateTag(NewTag { name: OsString::new(), revision: OsString::from(revision), message: None }),
			)
		}
	}

	pub fn delete_tag(tag: &OsStr) -> Self {
		let text = format!("Deletes the local tag \u{201c}{}\u{201d}. It stays on any remote that has it.", tag.display());
		Self::plain("Delete Tag", text, "Delete Tag", Action::DeleteTag(OsString::from(tag)))
	}

	/// asks which tag goes to which remote
	pub fn publish_tag(tag: &str) -> Self {
		Self {
			fields: vec![
				(Field::LocalTag, String::from(tag)),
				// the usual name of the one remote that most repositories have
				(Field::Remote, String::from("origin")),
			],
			..Self::plain(
				"Push Tag",
				"Pushes a local tag to the remote you pick.",
				"Push Tag",
				Self::pushing(OsString::new(), OsString::new()),
			)
		}
	}

	/// asks which remote branch to pull, starting with one of them
	pub fn pull_from(remote_branch: &str) -> Self {
		Self::pull(&References::default()).with(Field::RemoteBranch, remote_branch)
	}

	/// asks which branch of mine goes to which one on a remote
	pub fn push_branch(branch: &str, remote_branch: &str) -> Self {
		Self {
			fields: vec![(Field::LocalBranch, String::from(branch)), (Field::RemoteBranch, String::from(remote_branch))],
			..Self::plain(
				"Push Branch",
				"Pushes a local branch to a remote branch.",
				"Push Branch",
				Self::pushing(OsString::new(), OsString::new()),
			)
		}
	}

	/// a push of something to the same name on a remote, which the question fills in once it is answered
	fn pushing(remote: OsString, name: OsString) -> Action {
		Action::Push(PushTo {
			branch: name.clone(),
			place: Place { remote, branch: name },
			fetched_as: None,
			tags: false,
			follows: false,
			hooks: Hooks::Run,
		})
	}

	/// every tag of mine goes to a remote, which has no question
	pub fn all_tags(remote: &OsStr) -> Action {
		Self::pushing(OsString::from(remote), OsString::from("refs/tags/*"))
	}
}

impl Session {
	/// the name of what is checked out as the sheets and menus have it: a branch in quotes, or else the short hash
	pub fn head_in_words(this: &WeakEntity<Self>, cx: &App) -> String {
		let head = this.read_with(cx, |session, _| {
			let status = session.status.ready()?;
			Some(match &status.head {
				Head::Unborn { branch } | Head::Branch { branch, .. } => {
					format!("\u{201c}{}\u{201d}", branch.display())
				}
				Head::Detached { commit } => String::from(Commit::short(commit)),
				Head::Change { .. } => status.head.to_string(),
			})
		});
		let head = head.ok().flatten();
		// git was not asked yet or gave no answer
		head.unwrap_or_else(|| String::from("the checked-out commit"))
	}

	/// rebases what is checked out, and asks first where that makes commits anew that others may have
	pub fn rebase(this: &WeakEntity<Self>, onto: OsString, window: &mut Window, cx: &mut App) {
		let (session, asked) = (this.clone(), onto.clone());
		let look = |repository: Repository| async move { repository.rebase_risk(&asked).await };
		Self::look(this, "Rebase", window, cx, look, move |risk, window, cx| {
			let rebase = Action::Rebase(onto, risk);
			let question = Question::rebase_anyway(risk, rebase.clone());
			Self::act_after(&session, rebase, question, window, cx);
		});
	}

	/// deletes some branches of mine after a yes, each as a change of its own that undo brings back
	/// the first one that git keeps ends it, because what waits behind a failure is dropped
	pub fn delete_branches(this: &WeakEntity<Self>, branches: Vec<OsString>, window: &mut Window, cx: &mut App) {
		let Some(question) = Question::delete_branches(&branches) else {
			return;
		};
		let act = Self::acting(this);
		question.ask(this, window, cx, move |answer, _, cx| {
			if let Some(&Action::DeleteBranch(_, own_commits)) = answer.action.git() {
				for branch in &branches {
					act(Action::DeleteBranch(branch.clone(), own_commits).into(), cx);
				}
			}
		});
	}
}

#[cfg(test)]
mod tests {
	use {
		crate::{
			git::{Action, Done, MergeCommit, OwnCommits, Rewrite, Risk},
			sandbox::Sandbox,
			settings::Ticks,
			ui::{
				question::{Field, Question},
				session::Opened,
			},
			vcs::{Failure, References},
		},
		gpui::TestAppContext,
		std::{
			ffi::{OsStr, OsString},
			os::unix::ffi::OsStrExt,
			path::Path,
		},
	};

	impl Question {
		/// the question as it stands in the window of this repository
		fn in_folder(self, sandbox: &Sandbox, folder: &Path) -> Self {
			let references = smol::block_on(sandbox.open(folder).references());
			self.among(references.expect("references"))
		}
	}

	#[test]
	fn naming_test_every_sheet_about_what_is_checked_out_names_what_is_so_now_and_never_just_points_at_it() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("names");
		let long: &str = ("a-long-name/".repeat(12) + "topic").leak();
		sandbox.git(&folder, &["branch", long]);
		let mut opened = Opened::new(&sandbox, &folder);
		let rebase = Action::Rebase(OsString::from("onto"), Risk::Main);
		let reset = Question::reset("to").action.git().expect("an action of git").clone();
		let amend = |rewrite| Question::amend(&rewrite, rebase.clone());
		let names = vec![String::from("origin/main")];
		let warnings = [
			Question::rebase_anyway(Risk::Pushed, rebase.clone()),
			Question::rebase_anyway(Risk::Main, rebase.clone()),
			Question::reset_anyway(Risk::Pushed, reset.clone()),
			Question::reset_anyway(Risk::Main, reset),
			amend(Rewrite::Shared(names.clone())),
			amend(Rewrite::Main(names)),
		];
		let sheets = [
			Question::merge(""),
			Question::rebase(""),
			Question::pull(&References::default()),
			Question::revert("abc"),
			Question::cherry_pick("abc"),
			Question::reset("abc"),
			Question::check_out_revision("abc"),
		];
		let sheets = Vec::from_iter(sheets.into_iter().chain(warnings.into_iter().flatten()));
		let push = opened
			.session
			.read_with(&opened.cx, |session, _| Question::push(session.references.ready().expect("references")));
		let push = push.expect("a branch is checked out");
		let words = |sheet: &Question, opened: &mut Opened| {
			let boxes = sheet.boxes_at_first(&mut Ticks::default());
			let boxes = boxes.into_iter().map(|(label, _, purpose)| label + purpose);
			let words = [String::from(sheet.title), sheet.text.clone()];
			let words = Vec::from_iter(words.into_iter().chain(boxes)).join("\n");
			let session = opened.session.downgrade();
			let words = opened.cx.update(|cx| Question::naming(&words, &session, cx));
			for vague in
				["your current head", "your local head", "local head branch", "your branch", "the current branch", "\0"]
			{
				assert!(!words.to_lowercase().contains(vague), "{vague}: {words}");
			}
			words
		};
		let commit = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		// the sheets stay open while something else is checked out in terminal
		for (checked_out, name) in
			[("main", "\u{201c}main\u{201d}"), (long, &format!("\u{201c}{long}\u{201d}")), ("--detach", &commit[..8])]
		{
			sandbox.git(&folder, &["checkout", "--quiet", checked_out]);
			let session = opened.session.clone();
			session.update(&mut opened.cx, |session, cx| session.refresh(cx));
			opened.until(|session| {
				let head = session.status.ready().map(|status| status.head.to_string());
				head.is_some_and(|head| name.contains(head.trim_end_matches(" (detached)")))
			});
			for sheet in &sheets {
				let words = words(sheet, &mut opened);
				assert!(words.contains(name), "{name}: {words}");
			}
			// this one pushes the branch that it was opened for, whatever is checked out by now
			let words = words(&push, &mut opened);
			assert!(words.contains("\u{201c}main\u{201d}"), "{words}");
		}
		// and nobody knows a name once the repository is closed
		let closed = opened.session.downgrade();
		drop(opened);
		let app = TestAppContext::single();
		let words = app.update(|cx| Question::naming(&sheets[0].text, &closed, cx));
		assert!(words.ends_with("into the checked-out commit."), "{words}");
	}

	#[test]
	fn merge_test_branch_goes_in_full_and_the_ticks_decide_which_commit_is_made() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("merge");
		sandbox.git(&folder, &["branch", "topic"]);
		let question = Question::merge("topic").in_folder(&sandbox, &folder);
		for (branch, full) in [("topic", "refs/heads/topic"), ("origin/main", "refs/remotes/origin/main")] {
			for (ticked, commit) in [
				([false, true], MergeCommit::Always),
				([false, false], MergeCommit::WhenNeeded),
				([true, false], MergeCommit::Never),
			] {
				let merge = question.answered(&ticked, &[branch]);
				assert!(matches!(&merge, Some(Action::Merge(name, way)) if name == full && *way == commit), "{merge:?}");
			}
		}
		// nothing is merged while no branch is chosen or the one that was is gone
		for nothing in ["", "gone"] {
			assert!(question.answered(&[false, true], &[nothing]).is_none());
		}
	}

	#[test]
	fn rebase_anyway_test_only_commits_that_nobody_else_can_have_go_without_a_warning() {
		let ask = |risk| Question::rebase_anyway(risk, Action::Rebase(OsString::from("onto"), risk));
		assert!(ask(Risk::NeverPushed).is_none());
		for (risk, title, words) in [
			(Risk::Pushed, "Rebase Pushed Commits?", "others may have them too"),
			(Risk::Main, "Rewrite the History of a Main Branch?", "a main branch that others build on"),
		] {
			let question = ask(risk).expect("a warning");
			assert_eq!(question.title, title);
			assert!(question.text.contains(words), "{}", question.text);
			let rebase = question.answered(&[], &[]);
			assert!(matches!(rebase, Some(Action::Rebase(onto, asked)) if onto == "onto" && asked == risk));
		}
	}

	#[test]
	fn rename_branch_test_nothing_to_do_until_the_name_changes() {
		let question = Question::rename_branch(OsStr::new("topic"));
		assert_eq!(question.fields, [(Field::Name, String::from("topic"))]);
		for same in ["topic", " topic ", ""] {
			assert!(question.answered(&[], &[same]).is_none(), "{same}");
		}
		assert!(matches!(
			question.answered(&[], &["other"]),
			Some(Action::RenameBranch { from, to }) if from == "topic" && to == "other"
		));
	}

	#[test]
	fn delete_branches_test_every_branch_is_named_and_commits_only_go_with_the_tick() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("delete");
		assert!(Question::delete_branches(&[]).is_none());
		let other = [OsString::from("other")];
		let question = Question::delete_branches(&other).expect("a question");
		assert_eq!(question.text, "Deletes the local branch \u{201c}other\u{201d}. Remote branches stay.");
		// it holds a commit that no other branch does
		let kept = question.answered(&[false], &[]).expect("an answer");
		assert_eq!(sandbox.apply(&folder, kept), Err(Failure::OnlyOnThisBranch(OsString::from("other"))));
		let gone = question.answered(&[true], &[]).expect("an answer");
		assert!(matches!(sandbox.apply(&folder, gone), Ok(Done::Deleted(_))));
		let branches = ["--format=%(refname:short)", "refs/heads"];
		let branches = [&["for-each-ref"][..], &branches].concat();
		assert_eq!(sandbox.text(&folder, &branches), "main");
		assert!(sandbox.apply(&folder, Action::Undo(None)).is_ok());
		assert_eq!(sandbox.text(&folder, &branches), "main\nother");
		let several = ["one", "two"].map(OsString::from);
		let question = Question::delete_branches(&several).expect("a question");
		assert_eq!(question.items, ["one", "two"]);
		assert!(matches!(
			question.answered(&[false], &[]),
			Some(Action::DeleteBranch(first, OwnCommits::Keep)) if first == "one"
		));
	}

	#[test]
	fn create_tag_test_words_make_it_more_than_a_name_and_a_branch_wins_over_a_tag_of_its_name() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("tag", &[("file", b"1\n")]);
		sandbox.git(&folder, &["tag", "topic"]);
		sandbox.commit(&folder, "file", "2\n");
		sandbox.git(&folder, &["branch", "topic"]);
		let newest = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		let question = Question::create_tag("topic").in_folder(&sandbox, &folder);
		assert_eq!(question.fields[1], (Field::Revision, String::from("topic")));
		for incomplete in [["", "topic", ""], ["v1", "", ""]] {
			assert!(question.answered(&[], &incomplete).is_none());
		}
		for (name, commit, message, kind) in
			[("v1", "v1^{commit}", "", "commit"), ("v2", "v2^{commit}", "# one\n\ntwo", "tag")]
		{
			let tag = question.answered(&[], &[name, "topic", message]).expect("a name and a revision");
			assert_eq!(sandbox.apply(&folder, tag), Ok(Done::Quietly));
			assert_eq!(sandbox.text(&folder, &["cat-file", "-t", name]), kind);
			assert_eq!(sandbox.text(&folder, &["rev-parse", commit]), newest);
		}
		let words = ["for-each-ref", "--format=%(contents)", "refs/tags/v2"];
		assert_eq!(sandbox.text(&folder, &words).trim_end(), "# one\n\ntwo", "every line, as it was written");
	}

	#[test]
	fn publish_tag_test_one_tag_goes_and_no_branch_or_other_tag_with_it() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("publish");
		let remote = sandbox.root().join("publish.git");
		sandbox.commit(&folder, "mine", "1\n");
		for tag in ["v1", "v2", "v3"] {
			sandbox.git(&folder, &["tag", tag]);
		}
		// a branch of the same name must not go in its place
		sandbox.git(&folder, &["branch", "v2"]);
		let start = sandbox.text(&remote, &["for-each-ref"]);
		let question = Question::publish_tag("v2").in_folder(&sandbox, &folder);
		let push = question.answered(&[], &["v2", "origin"]).expect("a tag and a remote");
		assert_eq!(sandbox.apply(&folder, push), Ok(Done::Pushed));
		let now = sandbox.text(&remote, &["for-each-ref"]);
		let new = now.strip_prefix(&start).expect("nothing else changed");
		assert!(new.trim().ends_with("refs/tags/v2"), "{new}");
		assert_eq!(new.trim().lines().count(), 1);
		// and all of them with the entry of the remote
		let all = Question::all_tags(OsStr::new("origin"));
		assert_eq!(sandbox.apply(&folder, all), Ok(Done::Pushed));
		let names = ["for-each-ref", "--format=%(refname)"];
		assert_eq!(sandbox.text(&remote, &names), "refs/heads/main\nrefs/tags/v1\nrefs/tags/v2\nrefs/tags/v3");
	}

	#[test]
	fn push_branch_test_goes_to_the_branch_that_was_chosen_and_follows_it_no_more_than_before() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("push");
		let remote = sandbox.root().join("push.git");
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "topic"]);
		sandbox.commit(&folder, "mine", "1\n");
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		let question = Question::push_branch("topic", "origin/main").in_folder(&sandbox, &folder);
		// without a place on the remote there is nothing to push to
		assert!(question.answered(&[], &["topic", ""]).is_none());
		let push = question.answered(&[], &["topic", "origin/main"]).expect("two branches");
		assert_eq!(sandbox.apply(&folder, push), Ok(Done::Pushed));
		assert_eq!(sandbox.text(&remote, &["rev-parse", "main"]), sandbox.text(&folder, &["rev-parse", "topic"]));
		let follows = ["for-each-ref", "--format=%(upstream)", "refs/heads/topic"];
		assert_eq!(sandbox.text(&folder, &follows), "");
	}

	#[test]
	fn pull_from_test_starts_with_the_branch_that_was_meant_and_not_with_the_followed_one() {
		let question = Question::pull_from("origin/other").among(References::default());
		assert_eq!(question.fields, [(Field::RemoteBranch, String::from("origin/other"))]);
	}

	#[test]
	fn rename_branch_test_name_that_no_text_can_show_is_not_changed_by_a_dialog_i_did_not_touch() {
		let branch = OsStr::from_bytes(b"caf\xe9");
		let question = Question::rename_branch(branch);
		let untouched = question.fields[0].1.clone();
		let renamed = question.answered(&[], &[&untouched]);
		assert!(renamed.is_none(), "{renamed:?}");
	}
}
