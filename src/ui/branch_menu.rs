use {
	super::{
		Merge, Pull, Push, Rebase,
		commit_menu::Chosen,
		off::Off,
		question::{Field, Question},
		remote_questions::RemoteTask,
		session::Session,
		sidebar::{BranchKind, BranchRow, Mark},
	},
	crate::{
		git::{Action, FetchFrom},
		vcs::References,
	},
	gpui::{Context, WeakEntity, Window, px},
	gpui_component::menu::{PopupMenu, PopupMenuItem},
	std::ffi::{OsStr, OsString},
	unicode_segmentation::UnicodeSegmentation,
};

/// what the menu of a branch, a tag or a remote in the sidebar offers, in this order
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BranchMenu {
	CheckOut,
	Pull,
	Push,
	Publish,
	PushTo,
	/// opens a menu of its own with what a branch of mine can follow
	Tracking,
	Track,
	/// a merge and a rebase that ask for the other branch, for the one that is checked out
	MergeWith,
	RebaseOn,
	/// and the same with this branch as the other one
	MergeInto,
	RebaseOnto,
	Rename,
	Delete,
	CreateBranch,
	CreateTag,
	CreateWorktree,
	Fetch,
	Prune,
	PushAllTags,
	EditConnection,
}

/// an entry of the menu with what a branch of mine can follow
struct Followable {
	label: String,
	/// whether it is what the branch follows now
	is_followed: bool,
	/// the full name of a remote branch, and none for following nothing
	reference: Option<OsString>,
}

impl BranchMenu {
	/// the entries for a row that stand together, with a line between one group and the next
	fn groups(row: &BranchRow) -> &'static [&'static [Self]] {
		match row.kind {
			BranchKind::Local(_) if row.marks.contains(&Mark::Head) => &[
				&[Self::CheckOut],
				&[Self::Pull, Self::Push],
				&[Self::Publish, Self::PushTo],
				&[Self::Tracking],
				&[Self::MergeWith, Self::RebaseOn],
				&[Self::Rename, Self::Delete],
				&[Self::CreateBranch, Self::CreateTag, Self::CreateWorktree],
			],
			BranchKind::Local(_) => &[
				&[Self::CheckOut],
				&[Self::Publish, Self::PushTo],
				&[Self::Tracking],
				&[Self::MergeInto, Self::RebaseOnto],
				&[Self::Rename, Self::Delete],
				&[Self::CreateBranch, Self::CreateTag, Self::CreateWorktree],
			],
			BranchKind::Remote => &[
				&[Self::Pull],
				&[Self::MergeInto, Self::RebaseOnto],
				&[Self::Track, Self::CreateBranch, Self::CreateWorktree],
				&[Self::Rename, Self::Delete],
			],
			BranchKind::Server(_) => {
				&[&[Self::Fetch, Self::Prune], &[Self::PushAllTags], &[Self::EditConnection], &[Self::Delete, Self::Rename]]
			}
			BranchKind::Tag(_) => &[&[Self::CheckOut], &[Self::Publish], &[Self::Delete], &[Self::CreateBranch]],
			// only jj has one of these, which has a menu of its own
			BranchKind::Gone(_) => &[],
			BranchKind::Commit => &[&[Self::CreateBranch, Self::CreateTag]],
		}
	}

	/// a name without its middle where it is long, because a menu cuts what doesn't fit off the end of an entry
	/// it is cut between whole letters, whose count is what is limited
	pub fn shortened(name: &str) -> String {
		const LONGEST: usize = 28;
		let letters = name.graphemes(true).collect::<Vec<_>>();
		if letters.len() <= LONGEST {
			return String::from(name);
		}
		let start = letters[..LONGEST / 2].concat();
		let end = letters[letters.len() + 1 - LONGEST / 2..].concat();
		format!("{start}\u{2026}{end}")
	}

	/// an entry that asks something first ends in three dots, as on a mac, and `head` is what is checked out
	fn label(self, row: &BranchRow, head: &str) -> String {
		let named = |words: &str| format!("{words} \u{201c}{}\u{201d}", row.name);
		let asks = |words: String| format!("{words}\u{2026}");
		let (name, head) = (Self::shortened(&row.name), Self::shortened(head));
		match self {
			Self::CheckOut => named("Check Out"),
			Self::Pull => match row.kind {
				BranchKind::Local(_) => String::from("Pull\u{2026}"),
				_ => asks(named("Pull")),
			},
			Self::Push => String::from("Push\u{2026}"),
			// two entries push a branch, and this one asks for a remote while the other one asks for a branch there
			Self::Publish => match row.kind {
				BranchKind::Tag(_) => asks(named("Push")),
				_ => format!("{} to Remote\u{2026}", named("Push")),
			},
			Self::PushTo => format!("{} To\u{2026}", named("Push")),
			Self::Tracking => String::from("Tracking"),
			Self::Track => asks(named("Track")),
			Self::MergeWith => String::from("Merge\u{2026}"),
			Self::RebaseOn => String::from("Rebase\u{2026}"),
			Self::MergeInto => format!("Merge \u{201c}{name}\u{201d} into {head}\u{2026}"),
			Self::RebaseOnto => format!("Rebase {head} onto \u{201c}{name}\u{201d}\u{2026}"),
			Self::Rename => asks(named("Rename")),
			Self::Delete => match row.kind {
				BranchKind::Server(_) => asks(named("Remove")),
				_ => asks(named("Delete")),
			},
			Self::CreateBranch => asks(named("Create New Branch from")),
			Self::CreateTag => asks(named("Create New Tag from")),
			Self::CreateWorktree => asks(named("Add New Worktree from")),
			Self::Fetch => asks(named("Fetch")),
			Self::Prune => String::from("Prune Stale Remote Branches"),
			Self::PushAllTags => named("Push All Tags to"),
			Self::EditConnection => String::from("Edit Remote URLs\u{2026}"),
		}
	}

	/// whether it merges or rebases, which has to wait while a rebase does
	fn joins(self) -> bool {
		matches!(self, Self::MergeWith | Self::RebaseOn | Self::MergeInto | Self::RebaseOnto)
	}

	/// nothing for an entry that is off
	fn chosen(self, row: &BranchRow) -> Option<Chosen> {
		let ask = |question: Question| {
			let question = question.about(row.reference.clone());
			Some(Chosen::Ask(Box::new(question)))
		};
		match (self, &row.kind) {
			(Self::CheckOut, _) => row.checks_out().map(|action| Chosen::Act(action.into())),
			(Self::Pull, BranchKind::Local(_)) => Some(Chosen::Same(Box::new(Pull))),
			(Self::Pull, _) => ask(Question::pull_from(&row.name)),
			(Self::Push, _) => Some(Chosen::Same(Box::new(Push))),
			(Self::Publish, BranchKind::Tag(_)) => ask(Question::publish_tag(&row.name)),
			(Self::Publish, _) => ask(Question::publish(&row.name)),
			(Self::PushTo, _) => ask(Question::push_branch(&row.name, "")),
			(Self::Track, _) => ask(Question::track(&row.name)),
			(Self::MergeWith, _) => Some(Chosen::Same(Box::new(Merge))),
			(Self::RebaseOn, _) => Some(Chosen::Same(Box::new(Rebase))),
			(Self::MergeInto, _) => ask(Question::merge(&row.name)),
			(Self::RebaseOnto, _) => ask(Question::rebase(&row.name)),
			(Self::Rename, BranchKind::Local(branch)) => ask(Question::rename_branch(branch)),
			(Self::Delete, BranchKind::Local(branch)) if !row.marks.contains(&Mark::Head) => {
				Some(Chosen::Delete(vec![branch.clone()]))
			}
			(Self::Delete, BranchKind::Tag(tag)) => ask(Question::delete_tag(tag)),
			(Self::CreateBranch, _) => ask(Question::create_branch(&row.revision())),
			(Self::CreateTag, _) => ask(Question::create_tag(&row.revision())),
			(Self::CreateWorktree, _) => Some(Chosen::Worktree(row.reference.clone())),
			(Self::Fetch, _) => ask(Question::fetch().with(Field::Remote, &row.name)),
			(Self::Prune, BranchKind::Server(remote)) => {
				let fetch = FetchFrom { remote: Some(remote.clone()), prunes: true };
				Some(Chosen::Act(Action::Fetch(fetch).into()))
			}
			(Self::PushAllTags, BranchKind::Server(remote)) => Some(Chosen::Act(Question::all_tags(remote).into())),
			(Self::EditConnection, BranchKind::Server(remote)) => Some(Chosen::AboutRemote(RemoteTask::Edit, remote.clone())),
			(Self::Rename, BranchKind::Server(remote)) => Some(Chosen::AboutRemote(RemoteTask::Rename, remote.clone())),
			(Self::Delete, BranchKind::Server(remote)) => Some(Chosen::AboutRemote(RemoteTask::Delete, remote.clone())),
			(Self::Rename, BranchKind::Remote) => Some(Chosen::AboutRemote(RemoteTask::RenameBranch, row.short()?)),
			(Self::Delete, BranchKind::Remote) => Some(Chosen::AboutRemote(RemoteTask::DeleteBranch, row.short()?)),
			(Self::Rename | Self::Delete | Self::Prune | Self::PushAllTags | Self::EditConnection | Self::Tracking, _) => {
				None
			}
		}
	}

	/// one entry, which is gray where there is nothing to choose
	pub(super) fn item(
		label: String,
		chosen: impl Fn() -> Option<Chosen> + 'static,
		session: &WeakEntity<Session>,
	) -> PopupMenuItem {
		let session = session.clone();
		let item = PopupMenuItem::new(label).off(chosen().is_none());
		item.on_click(move |_, window, cx| {
			if let Some(chosen) = chosen() {
				chosen.follow(&session, window, cx);
			}
		})
	}

	/// the menu of one row, where a rebase that waits leaves nothing to merge, and a switch nothing that has to do
	/// with what is checked out
	pub fn filled(
		mut menu: PopupMenu,
		row: &BranchRow,
		session: &WeakEntity<Session>,
		window: &mut Window,
		cx: &mut Context<PopupMenu>,
	) -> PopupMenu {
		let rests = session.read_with(cx, |session, _| (session.rebase_waits(), session.moves_head()));
		let (rebase_waits, moves_head) = rests.unwrap_or_default();
		let head = Session::head_in_words(session, cx);
		// a menu is too narrow for two shortened names by itself
		menu = menu.max_w(px(540.));
		for (number, group) in Self::groups(row).iter().enumerate() {
			if number > 0 {
				menu = menu.separator();
			}
			for entry in *group {
				if let (Self::Tracking, BranchKind::Local(branch)) = (entry, &row.kind) {
					let (label, branch, session) = (entry.label(row, &head), branch.clone(), session.clone());
					menu = menu.submenu(label, window, cx, move |menu, _, cx| {
						let references = session.read_with(cx, |session, _| {
							let references = session.references.ready();
							references.map(|references| Self::followable(&branch, references))
						});
						let entries = references.ok().flatten().unwrap_or_default();
						Self::to_follow(menu, &branch, entries, &session)
					});
					continue;
				}
				let (label, row) = (entry.label(row, &head), row.clone());
				let is_off = match entry {
					Self::Push => moves_head,
					entry => entry.joins() && (rebase_waits || moves_head),
				};
				let chosen = move || entry.chosen(&row).filter(|_| !is_off);
				menu = menu.item(Self::item(label, chosen, session));
			}
		}
		menu
	}

	/// what a branch of mine can follow, nothing or one of the remote branches
	fn followable(branch: &OsStr, references: &References) -> Vec<Followable> {
		let mut mine = references.branches.iter();
		let mine = mine.find(|mine| mine.name == branch);
		let upstream = mine.and_then(|mine| mine.upstream.as_ref());
		// a branch can follow another one of mine too, which has no entry here
		let followed = upstream.filter(|_| mine.is_some_and(|mine| mine.follows.is_some()));
		let nothing = Followable { label: String::from("No Tracking"), is_followed: upstream.is_none(), reference: None };
		let theirs = references.remote_branches.iter().map(|theirs| Followable {
			label: theirs.name.to_string_lossy().into_owned(),
			is_followed: followed.is_some_and(|followed| followed.name == theirs.name),
			reference: Some(References::full("refs/remotes", &theirs.name)),
		});
		[nothing].into_iter().chain(theirs).collect()
	}

	/// the entries of the menu inside the menu, where the one that is ticked already changes nothing
	fn to_follow(
		mut menu: PopupMenu,
		branch: &OsStr,
		entries: Vec<Followable>,
		session: &WeakEntity<Session>,
	) -> PopupMenu {
		for entry in entries {
			let (is_followed, is_nothing) = (entry.is_followed, entry.reference.is_none());
			let track = Action::Track { branch: branch.to_owned(), followed: entry.reference };
			let session = session.clone();
			let item = PopupMenuItem::new(entry.label).checked(is_followed);
			menu = menu.item(item.on_click(move |_, window, cx| {
				if !is_followed {
					Session::begin(&session, track.clone(), window, cx);
				}
			}));
			if is_nothing {
				menu = menu.separator();
			}
		}
		menu
	}

	/// the menu of several branches of mine, which can only go together
	pub fn of_several(menu: PopupMenu, branches: &[OsString], session: &WeakEntity<Session>) -> PopupMenu {
		let label = format!("Delete {} Branches\u{2026}", branches.len());
		let branches = branches.to_vec();
		let chosen = move || Some(Chosen::Delete(branches.clone()));
		menu.item(Self::item(label, chosen, session))
	}
}

#[cfg(test)]
mod tests {
	use {
		super::BranchMenu,
		crate::{
			git::{Action, Done},
			sandbox::Sandbox,
			ui::{
				commit_menu::Chosen,
				question::Field,
				remote_questions::RemoteTask,
				sidebar::{BranchKind, BranchRow, Mark},
			},
			vcs,
		},
		std::{
			ffi::{OsStr, OsString},
			os::unix::ffi::OsStringExt,
		},
		unicode_segmentation::UnicodeSegmentation,
	};

	impl BranchRow {
		fn sample(name: &str, marks: Vec<Mark>, kind: BranchKind) -> Self {
			Self { name: String::from(name), reference: OsString::new(), marks, kind }
		}

		/// the menu of this row, each entry that is off behind a minus, with a line between two groups
		fn menu(&self) -> Vec<String> {
			let groups = BranchMenu::groups(self).iter().map(|group| {
				let entries = group.iter().map(|entry| {
					let sign = match entry.chosen(self) {
						// it opens a menu of its own
						_ if *entry == BranchMenu::Tracking => "",
						Some(_) => "",
						None => "-",
					};
					format!("{sign}{}", entry.label(self, "\u{201c}main\u{201d}"))
				});
				entries.collect::<Vec<_>>()
			});
			groups.collect::<Vec<_>>().join(&[String::from("|")][..])
		}
	}

	#[test]
	fn label_test_menus_in_order_and_what_is_checked_out_can_neither_be_checked_out_nor_deleted() {
		let local = BranchKind::Local(OsString::from("topic"));
		assert_eq!(
			BranchRow::sample("topic", vec![Mark::Head], local.clone()).menu(),
			[
				"-Check Out \u{201c}topic\u{201d}",
				"|",
				"Pull\u{2026}",
				"Push\u{2026}",
				"|",
				"Push \u{201c}topic\u{201d} to Remote\u{2026}",
				"Push \u{201c}topic\u{201d} To\u{2026}",
				"|",
				"Tracking",
				"|",
				"Merge\u{2026}",
				"Rebase\u{2026}",
				"|",
				"Rename \u{201c}topic\u{201d}\u{2026}",
				"-Delete \u{201c}topic\u{201d}\u{2026}",
				"|",
				"Create New Branch from \u{201c}topic\u{201d}\u{2026}",
				"Create New Tag from \u{201c}topic\u{201d}\u{2026}",
				"Add New Worktree from \u{201c}topic\u{201d}\u{2026}",
			]
		);
		assert_eq!(
			BranchRow::sample("topic", Vec::new(), local).menu(),
			[
				"Check Out \u{201c}topic\u{201d}",
				"|",
				"Push \u{201c}topic\u{201d} to Remote\u{2026}",
				"Push \u{201c}topic\u{201d} To\u{2026}",
				"|",
				"Tracking",
				"|",
				"Merge \u{201c}topic\u{201d} into \u{201c}main\u{201d}\u{2026}",
				"Rebase \u{201c}main\u{201d} onto \u{201c}topic\u{201d}\u{2026}",
				"|",
				"Rename \u{201c}topic\u{201d}\u{2026}",
				"Delete \u{201c}topic\u{201d}\u{2026}",
				"|",
				"Create New Branch from \u{201c}topic\u{201d}\u{2026}",
				"Create New Tag from \u{201c}topic\u{201d}\u{2026}",
				"Add New Worktree from \u{201c}topic\u{201d}\u{2026}",
			]
		);
		assert_eq!(
			BranchRow {
				reference: OsString::from("refs/remotes/origin/topic"),
				..BranchRow::sample("origin/topic", Vec::new(), BranchKind::Remote)
			}
			.menu(),
			[
				"Pull \u{201c}origin/topic\u{201d}\u{2026}",
				"|",
				"Merge \u{201c}origin/topic\u{201d} into \u{201c}main\u{201d}\u{2026}",
				"Rebase \u{201c}main\u{201d} onto \u{201c}origin/topic\u{201d}\u{2026}",
				"|",
				"Track \u{201c}origin/topic\u{201d}\u{2026}",
				"Create New Branch from \u{201c}origin/topic\u{201d}\u{2026}",
				"Add New Worktree from \u{201c}origin/topic\u{201d}\u{2026}",
				"|",
				"Rename \u{201c}origin/topic\u{201d}\u{2026}",
				"Delete \u{201c}origin/topic\u{201d}\u{2026}",
			]
		);
		assert_eq!(
			BranchRow::server(OsStr::new("origin")).menu(),
			[
				"Fetch \u{201c}origin\u{201d}\u{2026}",
				"Prune Stale Remote Branches",
				"|",
				"Push All Tags to \u{201c}origin\u{201d}",
				"|",
				"Edit Remote URLs\u{2026}",
				"|",
				"Remove \u{201c}origin\u{201d}\u{2026}",
				"Rename \u{201c}origin\u{201d}\u{2026}",
			]
		);
		assert_eq!(
			BranchRow::tag(OsStr::new("v1"), None).menu(),
			[
				"Check Out \u{201c}v1\u{201d}",
				"|",
				"Push \u{201c}v1\u{201d}\u{2026}",
				"|",
				"Delete \u{201c}v1\u{201d}\u{2026}",
				"|",
				"Create New Branch from \u{201c}v1\u{201d}\u{2026}",
			]
		);
	}

	#[test]
	fn chosen_test_remote_and_its_branches_are_asked_about_by_the_names_that_git_has() {
		let remote = OsString::from_vec(b"caf\xE9".to_vec());
		let server = BranchRow::server(&remote);
		let branch = BranchRow {
			reference: OsString::from_vec(b"refs/remotes/caf\xE9/-d".to_vec()),
			..BranchRow::sample("shown", Vec::new(), BranchKind::Remote)
		};
		let on_it = OsString::from_vec(b"caf\xE9/-d".to_vec());
		for (entry, row, task, name) in [
			(BranchMenu::EditConnection, &server, RemoteTask::Edit, &remote),
			(BranchMenu::Rename, &server, RemoteTask::Rename, &remote),
			(BranchMenu::Delete, &server, RemoteTask::Delete, &remote),
			(BranchMenu::Rename, &branch, RemoteTask::RenameBranch, &on_it),
			(BranchMenu::Delete, &branch, RemoteTask::DeleteBranch, &on_it),
		] {
			let Some(Chosen::AboutRemote(asked, about)) = entry.chosen(row) else {
				panic!("{entry:?} asks nothing");
			};
			assert_eq!((asked, &about), (task, name));
		}
	}

	#[test]
	fn followable_test_the_one_that_is_followed_is_ticked_and_nothing_is_where_none_is() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("tracking");
		sandbox.git(&folder, &["push", "--quiet", "origin", "main:refs/heads/topic"]);
		sandbox.git(&folder, &["branch", "topic"]);
		let entries = |branch: &str| {
			let references = smol::block_on(sandbox.open(&folder).references());
			let references = references.expect("references");
			BranchMenu::followable(OsStr::new(branch), &references)
		};
		let ticked = |branch: &str| {
			let ticked = entries(branch).into_iter().filter(|entry| entry.is_followed);
			ticked.map(|entry| entry.label).collect::<Vec<_>>()
		};
		let labels = entries("main").into_iter().map(|entry| entry.label);
		assert_eq!(labels.collect::<Vec<_>>(), ["No Tracking", "origin/main", "origin/topic"]);
		assert_eq!(ticked("main"), ["origin/main"]);
		assert_eq!(ticked("topic"), ["No Tracking"]);
		// what an entry stands for is what makes its tick true
		for entry in entries("topic").into_iter().rev() {
			let track = Action::Track { branch: OsString::from("topic"), followed: entry.reference };
			assert!(sandbox.apply(&folder, track).is_ok(), "{}", entry.label);
			assert_eq!(ticked("topic"), [entry.label]);
		}
		// one that follows a branch of mine follows no remote branch, and can stop
		sandbox.git(&folder, &["branch", "--quiet", "--set-upstream-to=main", "topic"]);
		assert!(ticked("topic").is_empty());
	}

	#[test]
	fn label_test_two_long_names_that_differ_only_at_their_ends_are_both_told_apart() {
		// signs of several bytes and of several letters, which no cut may go through
		for filler in ["x", "\u{e4}", "e\u{301}", "\u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467}"] {
			let long = |end: &str| filler.repeat(200 - end.len()) + end;
			let (mine, other) = (long("mine"), long("other"));
			let head = format!("\u{201c}{mine}\u{201d}");
			for kind in [BranchKind::Local(OsString::from(&other)), BranchKind::Remote] {
				let row = BranchRow::sample(&other, Vec::new(), kind);
				let merge = BranchMenu::MergeInto.label(&row, &head);
				let rebase = BranchMenu::RebaseOnto.label(&row, &head);
				for label in [&merge, &rebase] {
					assert!(label.graphemes(true).count() <= 75, "{label}");
					// the filler is whole wherever it stands
					let rest = label.replace(filler, "");
					assert!(!rest.contains(['\u{301}', '\u{200d}']), "{label}");
				}
				assert!(merge.contains("other\u{201d} into \u{201c}"), "{merge}");
				assert!(merge.ends_with("mine\u{201d}\u{2026}"), "{merge}");
				assert!(rebase.contains("mine\u{201d} onto \u{201c}"), "{rebase}");
				assert!(rebase.ends_with("other\u{201d}\u{2026}"), "{rebase}");
			}
		}
	}

	#[test]
	fn joins_test_only_what_a_waiting_rebase_would_be_disturbed_by_is_off_meanwhile() {
		let local = |marks| BranchRow::sample("topic", marks, BranchKind::Local(OsString::from("topic")));
		let remote = BranchRow::sample("origin/topic", Vec::new(), BranchKind::Remote);
		let joining = |row: &BranchRow| {
			let entries = BranchMenu::groups(row).iter().flat_map(|group| group.iter());
			let joining = entries.filter(|entry| entry.joins());
			joining.map(|entry| entry.label(row, "")).collect::<Vec<_>>()
		};
		assert_eq!(joining(&local(vec![Mark::Head])), ["Merge\u{2026}", "Rebase\u{2026}"]);
		assert_eq!(joining(&local(Vec::new())).len(), 2);
		assert_eq!(joining(&remote).len(), 2);
		assert!(joining(&BranchRow::tag(OsStr::new("v1"), None)).is_empty());
		assert!(joining(&BranchRow::server(OsStr::new("origin"))).is_empty());
	}

	#[test]
	fn chosen_test_tag_is_named_as_one_where_a_branch_has_its_name() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("same", &[("file", b"1\n")]);
		let tagged = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		sandbox.git(&folder, &["tag", "v1"]);
		sandbox.commit(&folder, "file", "2\n");
		sandbox.git(&folder, &["branch", "v1"]);
		let references = smol::block_on(sandbox.open(&folder).references()).expect("references");
		let row = BranchRow::tag(OsStr::new("v1"), None);
		let Some(Chosen::Ask(question)) = BranchMenu::CreateBranch.chosen(&row) else {
			panic!("a new branch needs a name");
		};
		let start = question.fields[1].1.clone();
		let question = question.among(references);
		let made = question.answered(&[false, false], &["new", &start]).expect("a name");
		assert_eq!(sandbox.apply(&folder, made), Ok(Done::Quietly));
		assert_eq!(sandbox.text(&folder, &["rev-parse", "new"]), tagged);
		// and the tag itself is what is checked out and deleted
		let Some(Chosen::Act(vcs::Action::Git(check_out))) = BranchMenu::CheckOut.chosen(&row) else {
			panic!("nothing to ask");
		};
		assert!(matches!(sandbox.apply(&folder, check_out), Ok(Done::CheckedOut(_))));
		assert_eq!(sandbox.text(&folder, &["rev-parse", "HEAD"]), tagged);
		let Some(Chosen::Ask(delete)) = BranchMenu::Delete.chosen(&row) else {
			panic!("a deletion asks");
		};
		let delete = delete.answered(&[], &[]).expect("nothing is missing");
		assert!(sandbox.apply(&folder, delete).is_ok());
		assert_eq!(
			sandbox.text(&folder, &["for-each-ref", "--format=%(refname)", "refs/heads", "refs/tags"]),
			"refs/heads/main\nrefs/heads/new\nrefs/heads/v1"
		);
	}

	#[test]
	fn chosen_test_check_out_acts_and_everything_that_makes_a_branch_asks_first() {
		// the name as git has it, where the row only shows what can be read of it
		let branch = OsString::from("--orphan");
		let row = BranchRow::sample("shown", Vec::new(), BranchKind::Local(branch.clone()));
		assert!(matches!(
			BranchMenu::CheckOut.chosen(&row),
			Some(Chosen::Act(vcs::Action::Git(Action::Switch(name)))) if name == branch
		));
		let row = BranchRow::sample("origin/topic", Vec::new(), BranchKind::Remote);
		assert!(BranchMenu::CheckOut.chosen(&row).is_none());
		for (entry, field) in [
			(BranchMenu::Publish, Field::LocalBranch),
			(BranchMenu::Track, Field::RemoteBranch),
			(BranchMenu::CreateBranch, Field::StartingPoint),
			(BranchMenu::CreateTag, Field::Revision),
			(BranchMenu::MergeInto, Field::Branch),
			(BranchMenu::RebaseOnto, Field::Branch),
			(BranchMenu::Pull, Field::RemoteBranch),
			(BranchMenu::PushTo, Field::LocalBranch),
			(BranchMenu::Fetch, Field::Remote),
		] {
			let Some(Chosen::Ask(question)) = entry.chosen(&row) else {
				panic!("{entry:?} asks nothing");
			};
			assert!(question.fields.contains(&(field, String::from("origin/topic"))));
		}
	}
}
