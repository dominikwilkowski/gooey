use {
	super::{
		branch_menu::BranchMenu,
		describe_area::DescribeWanted,
		history::When,
		off::Off,
		push_view::PushWanted,
		question::Question,
		remote_questions::RemoteTask,
		resolve_view::ResolveWanted,
		rewrite_view::Way,
		screen::{ScreenWanted, Topic},
		session::Session,
		worktree_sheet::WorktreeSheet,
	},
	crate::{
		git::Action,
		jj::{self, Target},
		vcs::{self, Commit, Head, Tool},
	},
	gpui::{App, ClipboardItem, Entity, WeakEntity, Window},
	gpui_component::menu::{PopupMenu, PopupMenuItem},
	jiff::tz::TimeZone,
	std::ffi::OsString,
};

/// what the menu of a commit offers, in this order
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommitMenu {
	/// only jj has changes
	CopyChange,
	CopyHash,
	CopyInfo,
	/// begins a change on top, which only jj does without a name
	New,
	/// goes on with a change that is there, which only jj does
	Edit,
	Describe,
	/// shows the files that a change has in conflict
	Resolve,
	Split,
	Squash,
	Rebase,
	Merge,
	Abandon,
	Duplicate,
	Evolution,
	CheckOut,
	Reset,
	Revert,
	CherryPick,
	CreateBranch,
	CreateTag,
	/// pushes this and what is below it, while the rest waits
	Push,
	/// the ways out for a change that has several versions
	Solve,
	/// another folder for the repository, which only jj offers for any change
	AddWorkspace,
}

/// what an entry of a menu leads to
#[derive(Debug)]
pub enum Chosen {
	Copy(String),
	Act(vcs::Action),
	/// nothing changes before the dialog was answered
	Ask(Box<Question>),
	/// the description of this change stands in fields from then on
	Describe(String),
	/// something takes the place of the views
	Show(Topic),
	/// asks which remote branch gets this commit and what is below it
	PushTo(String),
	/// asks before some branches of mine go
	Delete(Vec<OsString>),
	/// asks for a worktree that has to do with a branch
	Worktree(OsString),
	/// a new workspace on top of something, with what its dialog calls that
	Workspace(Target, String),
	/// asks about the remote or the remote branch of this name, after a look at what goes with it
	AboutRemote(RemoteTask, OsString),
	/// the same as the button of the toolbar or the item in the menu bar
	Same(Box<dyn gpui::Action>),
}

impl Chosen {
	pub fn follow(self, session: &WeakEntity<Session>, window: &mut Window, cx: &mut App) {
		match self {
			Self::Copy(text) => cx.write_to_clipboard(ClipboardItem::new_string(text)),
			Self::Act(action) => Session::begin(session, action, window, cx),
			Self::Ask(question) => Session::ask(session, *question, window, cx),
			Self::Describe(commit) => {
				session.update(cx, |_, cx| cx.emit(DescribeWanted(commit))).ok();
			}
			Self::Show(topic) => {
				session.update(cx, |_, cx| cx.emit(ScreenWanted(topic))).ok();
			}
			Self::PushTo(commit) => Session::ask_to_push_to(session, commit, window, cx),
			Self::Delete(branches) => Session::delete_branches(session, branches, window, cx),
			Self::Worktree(branch) => WorktreeSheet::ask(session, branch, window, cx),
			Self::Workspace(onto, shown) => WorktreeSheet::ask_jj(session, Some((onto, shown)), window, cx),
			Self::AboutRemote(task, name) => Session::ask_about_remote(session, task, name, window, cx),
			Self::Same(action) => window.dispatch_action(action, cx),
		}
	}
}

impl CommitMenu {
	/// the entries that stand together, with a line between one group and the next
	const GROUPS: [&'static [Self]; 5] = [
		&[Self::CopyHash, Self::CopyInfo],
		&[Self::CheckOut],
		&[Self::Reset, Self::Revert, Self::CherryPick],
		&[Self::CreateBranch, Self::CreateTag],
		&[Self::Push],
	];
	const OF_JJ: [&'static [Self]; 8] = [
		&[Self::CopyChange, Self::CopyHash, Self::CopyInfo],
		&[Self::Solve],
		&[Self::New, Self::Edit],
		&[Self::Resolve, Self::Describe, Self::Split, Self::Squash, Self::Rebase, Self::Merge, Self::Abandon],
		&[Self::Revert, Self::Duplicate],
		&[Self::Evolution],
		&[Self::CreateBranch, Self::CreateTag, Self::AddWorkspace],
		&[Self::Push],
	];

	fn groups(tool: Tool) -> &'static [&'static [Self]] {
		match tool {
			Tool::Git => &Self::GROUPS,
			Tool::Jj => &Self::OF_JJ,
		}
	}

	/// an entry that asks something first ends in three dots, as on a mac, and `head` is what is checked out
	fn label(self, commit: &Commit, head: &str) -> String {
		let named = |words: &str| format!("{words} \u{201c}{}\u{201d}", Commit::short(&commit.hash));
		let of_change = |words: &str| format!("{words} \u{201c}{}\u{201d}", Self::short(commit));
		match self {
			Self::CopyChange => String::from("Copy Change ID"),
			Self::CopyHash if commit.revision.is_some() => String::from("Copy Commit ID"),
			Self::CopyHash => String::from("Copy Commit Hash"),
			Self::CopyInfo => String::from("Copy Commit Details"),
			Self::New => String::from("New Change on Top"),
			Self::Edit => of_change("Edit"),
			Self::Describe => format!("{}\u{2026}", of_change("Describe")),
			Self::Resolve => String::from("Resolve Conflicts\u{2026}"),
			Self::Split => format!("{}\u{2026}", of_change("Split")),
			Self::Squash => format!("{}\u{2026}", of_change("Squash")),
			Self::Rebase => format!("{}\u{2026}", of_change("Rebase")),
			Self::Merge => format!("{} into the Current Change", of_change("Merge")),
			Self::Abandon => of_change("Abandon"),
			Self::Duplicate => format!("{}\u{2026}", of_change("Duplicate")),
			Self::Evolution => String::from("Evolution Log"),
			Self::CheckOut => named("Check Out"),
			Self::Reset => format!("{}\u{2026}", named(&format!("Reset {} to", BranchMenu::shortened(head)))),
			// it is asked about in git alone, which can also leave it staged
			Self::Revert if commit.revision.is_some() => of_change("Revert"),
			Self::Revert => format!("{}\u{2026}", named("Revert")),
			Self::CherryPick => format!("{}\u{2026}", named("Cherry-Pick")),
			Self::CreateBranch if commit.revision.is_some() => {
				format!("{}\u{2026}", of_change("Create New Bookmark at"))
			}
			Self::CreateTag if commit.revision.is_some() => format!("{}\u{2026}", of_change("Create New Tag at")),
			Self::Solve => format!("{}\u{2026}", of_change("Solve")),
			Self::AddWorkspace => format!("{}\u{2026}", of_change("Add New Workspace at")),
			Self::CreateBranch => format!("{}\u{2026}", named("Create New Branch from")),
			Self::CreateTag => format!("{}\u{2026}", named("Create New Tag from")),
			Self::Push => String::from("Push to Here\u{2026}"),
		}
	}

	/// every action names the commit by its whole hash, which no branch, tag or file can stand in for
	fn chosen(self, commit: &Commit, zone: &TimeZone) -> Chosen {
		match self {
			Self::CopyChange => Chosen::Copy(Self::change(commit).unwrap_or_default()),
			Self::CopyHash => Chosen::Copy(commit.hash.clone()),
			Self::CopyInfo => Chosen::Copy(Self::info(commit, zone)),
			Self::New => Chosen::Act(jj::Action::New(Self::target(commit)).into()),
			Self::Edit => Chosen::Act(jj::Action::Edit(Self::target(commit)).into()),
			Self::Describe => Chosen::Describe(commit.hash.clone()),
			Self::Resolve => Chosen::Show(Topic::Resolve(ResolveWanted { target: Self::target(commit), path: None })),
			Self::Split => Chosen::Show(Topic::Rewrite(Way::Split, Self::target(commit))),
			Self::Squash => Chosen::Show(Topic::Rewrite(Way::Squash, Self::target(commit))),
			Self::Evolution => Chosen::Show(Topic::Evolution(Self::target(commit))),
			Self::Rebase => {
				let what = format!("\u{201c}{}\u{201d} and everything on top of it", Self::short(commit));
				let (moved, immutable) = (Self::target(commit), commit.revision.as_ref().and_then(|own| own.immutable));
				Chosen::Ask(Box::new(match immutable {
					Some(immutable) => Question::rebase_immutable(moved, None, &what, &immutable.reason(None)),
					None => Question::rebase_jj(jj::Moved::Source(moved), &what),
				}))
			}
			Self::Merge => Chosen::Act(jj::Action::Merge { onto: Target::Latest, other: Self::target(commit) }.into()),
			Self::Abandon => Chosen::Act(jj::Action::Abandon(Self::target(commit)).into()),
			Self::Duplicate => {
				let is_below = commit.revision.as_ref().is_some_and(|revision| revision.is_below);
				Chosen::Ask(Box::new(Question::duplicate(Self::target(commit), &Self::short(commit), is_below)))
			}
			Self::Revert if commit.revision.is_some() => Chosen::Act(jj::Action::Revert(Self::target(commit)).into()),
			Self::CheckOut => Chosen::Act(Action::CheckOut(OsString::from(&commit.hash)).into()),
			Self::Reset => Chosen::Ask(Box::new(Question::reset(&commit.hash))),
			Self::Revert => Chosen::Ask(Box::new(Question::revert(&commit.hash))),
			Self::CherryPick => Chosen::Ask(Box::new(Question::cherry_pick(&commit.hash))),
			Self::CreateBranch => Chosen::Ask(Box::new(Question::create_branch(&commit.hash))),
			Self::CreateTag => Chosen::Ask(Box::new(Question::create_tag(&commit.hash))),
			Self::Push if commit.revision.is_some() => {
				Chosen::Show(Topic::Push(Some(PushWanted { change: Self::target(commit), picked: None })))
			}
			Self::Push => Chosen::PushTo(commit.hash.clone()),
			Self::Solve => {
				let revision = commit.revision.as_ref();
				let letters = revision.map(|own| own.change.letters.clone()).unwrap_or_default();
				Chosen::Show(Topic::Repair(jj::About::Divergent(letters)))
			}
			Self::AddWorkspace => Chosen::Workspace(Self::target(commit), Self::short(commit)),
		}
	}

	/// the change id as jj takes it, also where the change has several versions
	fn change(commit: &Commit) -> Option<String> {
		commit.revision.as_ref().map(|revision| revision.change.to_string())
	}

	/// what a change is for jj, and how a dialog names it
	pub fn of_change(commit: &Commit) -> (Target, String) {
		(Self::target(commit), format!("\u{201c}{}\u{201d}", Self::short(commit)))
	}

	/// the start of the change id, as far as the lists show it
	fn short(commit: &Commit) -> String {
		commit.revision.as_ref().map(|revision| revision.change.short().to_string()).unwrap_or_default()
	}

	fn target(commit: &Commit) -> Target {
		let change = commit.revision.as_ref().map(|revision| revision.change.target(&commit.hash));
		change.unwrap_or_else(|| Target::Commit(commit.hash.clone()))
	}

	/// whether the entry has nothing to offer for this commit, where `head` is what is checked out
	/// the reset waits for a switch, because it would move the branch that the switch brings
	fn is_off(self, commit: &Commit, head: Option<&Head>, moves_head: bool) -> bool {
		let is_head = || matches!(head, Some(Head::Change { commit: current, .. }) if *current == commit.hash);
		let is_immutable = || commit.revision.as_ref().is_some_and(|revision| revision.immutable.is_some());
		match self {
			Self::Reset => moves_head,
			Self::Edit => is_immutable() || is_head(),
			// nothing of it is missing there, and the opposite of the current change would be undone by that very change
			Self::Merge => commit.revision.as_ref().is_some_and(|revision| revision.is_below),
			Self::Revert => commit.revision.is_some() && is_head(),
			Self::Describe | Self::Resolve | Self::Split | Self::Squash | Self::Abandon => is_immutable(),
			_ => false,
		}
	}

	/// whether the entry has anything to do with this commit
	fn is_about(self, commit: &Commit) -> bool {
		let revision = commit.revision.as_ref();
		match self {
			Self::Solve => revision.is_some_and(|revision| revision.is_divergent()),
			Self::Resolve => revision.is_some_and(|revision| revision.is_conflicted),
			// nobody made the first change of all, and nothing but a new one on top can come of it
			_ => self.is_for_root() || revision.is_none_or(|revision| !revision.change.is_root()),
		}
	}

	fn is_for_root(self) -> bool {
		matches!(self, Self::CopyChange | Self::CopyHash | Self::CopyInfo | Self::New)
	}

	/// what the list shows of a commit, as text to paste somewhere
	fn info(commit: &Commit, zone: &TimeZone) -> String {
		let change = Self::change(commit).map(|change| format!("{change}\n"));
		format!(
			"{}{}\n{} <{}>\n{}\n\n{}\n",
			change.unwrap_or_default(),
			commit.hash,
			commit.author.to_string_lossy(),
			commit.email.to_string_lossy(),
			When::exact(commit.authored, zone),
			commit.subject.to_string_lossy()
		)
	}

	/// the menu of one commit, where everything that changes the repository goes through its session
	pub fn filled(menu: PopupMenu, commit: &Commit, session: &Entity<Session>, cx: &App) -> PopupMenu {
		let mut menu = menu;
		let open = session.read(cx);
		let groups = Self::groups(open.repository.tool());
		let (moves_head, checked_out) = (open.moves_head(), open.status.ready().map(|status| &status.head));
		let session = session.downgrade();
		let head = Session::head_in_words(&session, cx);
		let groups = groups.iter().map(|group| group.iter().filter(|entry| entry.is_about(commit)).collect::<Vec<_>>());
		for (number, group) in groups.filter(|group| !group.is_empty()).enumerate() {
			if number > 0 {
				menu = menu.separator();
			}
			for entry in group {
				let (commit, session) = (commit.clone(), session.clone());
				let is_off = entry.is_off(&commit, checked_out, moves_head);
				let item = PopupMenuItem::new(entry.label(&commit, &head)).off(is_off);
				menu = menu.item(
					item.on_click(move |_, window, cx| entry.chosen(&commit, &TimeZone::system()).follow(&session, window, cx)),
				);
			}
		}
		menu
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{Chosen, CommitMenu},
		crate::{
			command::{Effect, Invocation},
			git::{Action, Done},
			jj::{self, Target},
			sandbox::Sandbox,
			ui::{question::Field, screen::Topic},
			vcs::{self, ChangeId, Commit, Head, Immutable, Revision, Tool},
		},
		jiff::tz::TimeZone,
		std::{ffi::OsString, os::unix::ffi::OsStringExt},
	};

	impl CommitMenu {
		/// a commit whose every part would be something else if a command took it for a word of its own
		fn odd() -> Commit {
			Commit {
				hash: "0123456789abcdef".repeat(4),
				edges: Vec::new(),
				author: OsString::from("--author main"),
				email: OsString::from("a b@example.org"),
				subject: OsString::from("-rf HEAD~1 \u{201c}quoted\u{201d}"),
				authored: Some(0),
				revision: None,
			}
		}
	}

	#[test]
	fn label_test_entries_in_their_order_with_dots_only_where_something_is_asked() {
		let labels = CommitMenu::GROUPS.map(|group| {
			let labels = group.iter().map(|entry| entry.label(&CommitMenu::odd(), "\u{201c}main\u{201d}"));
			labels.collect::<Vec<_>>()
		});
		assert_eq!(
			labels,
			[
				vec![String::from("Copy Commit Hash"), String::from("Copy Commit Details")],
				vec![String::from("Check Out \u{201c}01234567\u{201d}")],
				vec![
					String::from("Reset \u{201c}main\u{201d} to \u{201c}01234567\u{201d}\u{2026}"),
					String::from("Revert \u{201c}01234567\u{201d}\u{2026}"),
					String::from("Cherry-Pick \u{201c}01234567\u{201d}\u{2026}")
				],
				vec![
					String::from("Create New Branch from \u{201c}01234567\u{201d}\u{2026}"),
					String::from("Create New Tag from \u{201c}01234567\u{201d}\u{2026}")
				],
				vec![String::from("Push to Here\u{2026}")],
			]
		);
	}

	#[test]
	fn groups_test_jj_has_copies_and_what_goes_on_with_one_version_of_a_change() {
		let change = ChangeId { letters: "k".repeat(32), unique: 2, offset: Some(1) };
		let revision =
			Revision { change, immutable: None, is_empty: false, is_conflicted: false, is_hidden: false, is_below: false };
		let commit = Commit { revision: Some(Box::new(revision)), ..CommitMenu::odd() };
		let entries = CommitMenu::groups(Tool::Jj).concat();
		let labels = entries.iter().map(|entry| entry.label(&commit, "")).collect::<Vec<_>>();
		let edit = "Edit \u{201c}kkkkkkkk/1\u{201d}";
		let describe = "Describe \u{201c}kkkkkkkk/1\u{201d}\u{2026}";
		assert_eq!(
			labels,
			[
				"Copy Change ID",
				"Copy Commit ID",
				"Copy Commit Details",
				"Solve \u{201c}kkkkkkkk/1\u{201d}\u{2026}",
				"New Change on Top",
				edit,
				"Resolve Conflicts\u{2026}",
				describe,
				"Split \u{201c}kkkkkkkk/1\u{201d}\u{2026}",
				"Squash \u{201c}kkkkkkkk/1\u{201d}\u{2026}",
				"Rebase \u{201c}kkkkkkkk/1\u{201d}\u{2026}",
				"Merge \u{201c}kkkkkkkk/1\u{201d} into the Current Change",
				"Abandon \u{201c}kkkkkkkk/1\u{201d}",
				"Revert \u{201c}kkkkkkkk/1\u{201d}",
				"Duplicate \u{201c}kkkkkkkk/1\u{201d}\u{2026}",
				"Evolution Log",
				"Create New Bookmark at \u{201c}kkkkkkkk/1\u{201d}\u{2026}",
				"Create New Tag at \u{201c}kkkkkkkk/1\u{201d}\u{2026}",
				"Add New Workspace at \u{201c}kkkkkkkk/1\u{201d}\u{2026}",
				"Push to Here\u{2026}",
			]
		);
		let (copies, actions) = entries.split_at(3);
		let (solve, actions) = actions.split_at(1);
		let solve = solve[0].chosen(&commit, &TimeZone::UTC);
		assert!(
			matches!(&solve, Chosen::Show(Topic::Repair(jj::About::Divergent(letters))) if *letters == "k".repeat(32)),
			"{solve:?}"
		);
		let version = || Target::Commit(commit.hash.clone());
		for (entry, expected) in actions.iter().zip([jj::Action::New(version()), jj::Action::Edit(version())]) {
			let chosen = entry.chosen(&commit, &TimeZone::UTC);
			assert!(matches!(&chosen, Chosen::Act(vcs::Action::Jj(action)) if *action == expected), "{chosen:?}");
		}
		let copied = copies.iter().map(|entry| match entry.chosen(&commit, &TimeZone::UTC) {
			Chosen::Copy(text) => text,
			other => panic!("{entry:?} does {other:?}"),
		});
		let [change, hash, info] = &copied.collect::<Vec<_>>()[..] else { panic!("three entries") };
		// with its number, without which jj takes it for both versions
		assert_eq!(*change, format!("{}/1", "k".repeat(32)));
		assert_eq!(*hash, commit.hash);
		assert!(info.starts_with(&format!("{change}\n{hash}\n--author main")), "{info}");
	}

	#[test]
	fn groups_test_menu_of_an_immutable_change_has_no_edit() {
		let change = ChangeId { letters: "k".repeat(32), unique: 2, offset: None };
		let revision =
			Revision { change, immutable: None, is_empty: false, is_conflicted: false, is_hidden: false, is_below: false };
		let of = |revision| Commit { revision: Some(Box::new(revision)), ..CommitMenu::odd() };
		let mine = of(revision.clone());
		let locked = of(Revision { immutable: Some(Immutable::InTrunk), ..revision });
		let head = |commit: &str| Head::Change { commit: String::from(commit), change: "k".repeat(32), unique: 2 };
		let (here, elsewhere) = (head(&mine.hash), head("other"));
		for (commit, head, expected) in [(&mine, &elsewhere, false), (&mine, &here, true), (&locked, &elsewhere, true)] {
			assert_eq!(CommitMenu::Edit.is_off(commit, Some(head), false), expected);
			// one on top is always possible
			assert!(!CommitMenu::New.is_off(commit, Some(head), true));
		}
		assert!(matches!(
			CommitMenu::Edit.chosen(&mine, &TimeZone::UTC),
			Chosen::Act(vcs::Action::Jj(jj::Action::Edit(Target::Change(letters)))) if letters == "k".repeat(32)
		));
	}

	#[test]
	fn is_off_test_change_below_the_current_one_is_not_merged_and_the_current_one_is_not_reverted() {
		let change = ChangeId { letters: "k".repeat(32), unique: 2, offset: None };
		let revision =
			Revision { change, immutable: None, is_empty: false, is_conflicted: false, is_hidden: false, is_below: true };
		let of =
			|is_below| Commit { revision: Some(Box::new(Revision { is_below, ..revision.clone() })), ..CommitMenu::odd() };
		let (below, beside) = (of(true), of(false));
		let head = |commit: &str| Head::Change { commit: String::from(commit), change: "k".repeat(32), unique: 2 };
		let (here, elsewhere) = (head(&below.hash), head("other"));
		let is_off = |entry: CommitMenu, commit, head| entry.is_off(commit, Some(head), false);
		assert!(is_off(CommitMenu::Merge, &below, &elsewhere) && !is_off(CommitMenu::Merge, &beside, &elsewhere));
		assert!(is_off(CommitMenu::Revert, &below, &here) && !is_off(CommitMenu::Revert, &below, &elsewhere));
		// in git both are there for every commit
		assert!(!is_off(CommitMenu::Revert, &CommitMenu::odd(), &here));
		for (commit, holds) in [(&below, ""), (&beside, "@")] {
			let Chosen::Ask(question) = CommitMenu::Duplicate.chosen(commit, &TimeZone::UTC) else { panic!("a question") };
			assert_eq!(question.holds(), [holds]);
		}
	}

	#[test]
	fn label_test_reset_of_a_long_branch_still_says_to_which_commit() {
		let head = format!("\u{201c}{}end\u{201d}", "x".repeat(200));
		let reset = CommitMenu::Reset.label(&CommitMenu::odd(), &head);
		assert!(reset.chars().count() <= 50, "{reset}");
		assert!(reset.ends_with("end\u{201d} to \u{201c}01234567\u{201d}\u{2026}"), "{reset}");
	}

	#[test]
	fn chosen_test_every_action_names_the_whole_hash_and_nothing_else_of_the_commit() {
		let commit = CommitMenu::odd();
		let chosen = |entry: CommitMenu| entry.chosen(&commit, &TimeZone::UTC);
		// a hash of a sha-256 repository is copied whole
		assert!(matches!(chosen(CommitMenu::CopyHash), Chosen::Copy(text) if text == commit.hash && text.len() == 64));
		assert!(matches!(
			chosen(CommitMenu::CheckOut),
			Chosen::Act(vcs::Action::Git(Action::CheckOut(hash))) if hash == commit.hash.as_str()
		));
		// none of these may change anything before its dialog was answered
		for entry in
			[CommitMenu::Reset, CommitMenu::Revert, CommitMenu::CherryPick, CommitMenu::CreateBranch, CommitMenu::CreateTag]
		{
			let Chosen::Ask(question) = chosen(entry) else {
				panic!("{entry:?} asks nothing");
			};
			let hash = match question.action.git().expect("an action of git") {
				Action::Revert(hash, _) => hash,
				Action::Reset { to, .. } => {
					assert_eq!(question.fields, [(Field::Revision, commit.hash.clone())]);
					to
				}
				Action::CherryPick(hashes, _) if hashes.len() == 1 => &hashes[0],
				Action::CreateBranch(branch) => {
					assert_eq!(question.fields[1], (Field::StartingPoint, commit.hash.clone()));
					&branch.start
				}
				Action::CreateTag(tag) => {
					assert_eq!(question.fields[1], (Field::Revision, commit.hash.clone()));
					&tag.revision
				}
				other => panic!("{entry:?} asks about {other:?}"),
			};
			assert_eq!(*hash, commit.hash.as_str(), "{entry:?}");
		}
	}

	#[test]
	fn chosen_test_reverted_commit_is_picked_again_from_the_history_it_is_still_in() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("again", &[("base", b"1\n")]);
		sandbox.commit(&folder, "file", "wanted\n");
		let listed = smol::block_on(sandbox.open(&folder).history(0, 1)).expect("a list");
		for (entry, is_there) in [(CommitMenu::Revert, false), (CommitMenu::CherryPick, true)] {
			let Chosen::Ask(question) = entry.chosen(&listed[0], &TimeZone::UTC) else {
				panic!("{entry:?} asks nothing");
			};
			let action = question.answered(&[true], &[]).expect("no name is needed");
			let done = sandbox.apply(&folder, action);
			assert!(matches!(done, Ok(Done::Picked(_) | Done::Reverted(_))), "{done:?}");
			assert_eq!(folder.join("file").exists(), is_there, "{entry:?}");
		}
	}

	#[test]
	fn info_test_text_of_a_commit_with_odd_parts_and_without_a_date() {
		let mut commit = CommitMenu::odd();
		let hash = commit.hash.clone();
		assert_eq!(
			CommitMenu::info(&commit, &TimeZone::UTC),
			format!(
				"{hash}\n--author main <a b@example.org>\n1 January 1970 at 12:00:00 AM UTC\n\n-rf HEAD~1 \u{201c}quoted\u{201d}\n"
			)
		);
		// a commit without a readable date, and a name that is no valid text
		commit.authored = None;
		commit.author = OsString::from_vec(b"caf\xE9".to_vec());
		assert_eq!(
			CommitMenu::info(&commit, &TimeZone::UTC),
			format!("{hash}\ncaf\u{FFFD} <a b@example.org>\n\n\n-rf HEAD~1 \u{201c}quoted\u{201d}\n")
		);
	}

	#[test]
	fn chosen_test_branch_named_like_the_whole_hash_does_not_take_the_place_of_the_commit() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("impostor");
		sandbox.commit(&folder, "file", "one\n");
		sandbox.commit(&folder, "file", "two\n");
		let listed = smol::block_on(sandbox.open(&folder).history(0, 10)).expect("a list");
		let (newest, oldest) = (&listed[0], &listed[1]);
		// a repository from elsewhere can hold any name
		let impostor = Invocation::git(Effect::Writes, &folder, &["update-ref"])
			.operand(format!("refs/heads/{}", oldest.hash))
			.and_then(|impostor| impostor.operand(&newest.hash));
		assert!(sandbox.run(impostor.expect("names")).succeeded());
		let shown = smol::block_on(sandbox.open(&folder).details(oldest.hash.as_ref()));
		assert_eq!(shown.expect("details").hash, oldest.hash);
		let Chosen::Act(vcs::Action::Git(action)) = CommitMenu::CheckOut.chosen(oldest, &TimeZone::UTC) else {
			panic!("a check out asks nothing");
		};
		let checked_out = sandbox.apply(&folder, action);
		assert!(matches!(checked_out, Ok(Done::CheckedOut(_))), "{checked_out:?}");
		assert_eq!(sandbox.text(&folder, &["rev-parse", "HEAD"]), oldest.hash);
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		let Chosen::Ask(question) = CommitMenu::CreateBranch.chosen(oldest, &TimeZone::UTC) else {
			panic!("a new branch needs a name");
		};
		let branch = question.answered(&[false, false], &["topic", &oldest.hash]).expect("a name");
		let created = sandbox.apply(&folder, branch);
		assert!(created.is_ok(), "{created:?}");
		assert_eq!(sandbox.text(&folder, &["rev-parse", "refs/heads/topic"]), oldest.hash);
	}

	#[test]
	fn chosen_test_revert_and_pick_of_a_merge_that_is_refused_changes_nothing() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("merge");
		sandbox.git(&folder, &["merge", "--quiet", "--no-ff", "--message=merge", "other"]);
		let listed = smol::block_on(sandbox.open(&folder).history(0, 1)).expect("a list");
		assert_eq!(listed[0].edges.len(), 2);
		let start = sandbox.snapshot(&folder);
		let ways = [CommitMenu::Revert, CommitMenu::CherryPick];
		for (entry, commits) in ways.into_iter().flat_map(|way| [(way, true), (way, false)]) {
			let Chosen::Ask(question) = entry.chosen(&listed[0], &TimeZone::UTC) else {
				panic!("{entry:?} asks nothing");
			};
			let action = question.answered(&[commits], &[]).expect("no name is needed");
			let name = format!("{action:?}");
			let refused = sandbox.apply(&folder, action);
			assert!(refused.is_err(), "{name}: {refused:?}");
			assert_eq!(sandbox.snapshot(&folder), start, "{name}");
			assert_eq!(sandbox.undoable(&folder), Ok(None), "{name}");
			for mark in ["REVERT_HEAD", "CHERRY_PICK_HEAD", "sequencer"] {
				assert!(!folder.join(".git").join(mark).exists(), "{name}: {mark}");
			}
		}
	}

	#[test]
	fn chosen_test_rebase_of_an_immutable_change_asks_in_red_and_guesses_no_place() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.jj_clone();
		let references = sandbox.jj_references(&folder);
		let change = ChangeId { letters: "k".repeat(32), unique: 2, offset: None };
		let of = |immutable| {
			let change = change.clone();
			let revision =
				Revision { change, immutable, is_empty: false, is_conflicted: false, is_hidden: false, is_below: false };
			let commit = Commit { revision: Some(Box::new(revision)), ..CommitMenu::odd() };
			assert!(!CommitMenu::Rebase.is_off(&commit, None, false));
			let Chosen::Ask(question) = CommitMenu::Rebase.chosen(&commit, &TimeZone::UTC) else { panic!("a question") };
			question.among(references.clone())
		};
		let moved = Target::Change("k".repeat(32));
		for (immutable, title, yes, holds, moved) in [
			(None, "Rebase", "Rebase", "main", jj::Moved::Source(moved.clone())),
			(Some(Immutable::InTrunk), "Rebase Immutable Changes?", "Rebase Anyway", "", jj::Moved::Immutable(moved)),
		] {
			let question = of(immutable);
			assert_eq!((question.title, question.confirm, &question.holds()[..]), (title, yes, &[holds][..]));
			assert_eq!(question.text.contains("Already in trunk(), so it's immutable"), immutable.is_some());
			let onto = Target::Bookmark(OsString::from("main"));
			assert_eq!(question.chosen(&[], &["main"]), Some(jj::Action::Rebase { moved, onto }.into()));
			assert_eq!(question.chosen(&[], &[""]), None);
		}
	}
}
