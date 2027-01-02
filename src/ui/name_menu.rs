use {
	super::{
		branch_menu::BranchMenu,
		commit_menu::Chosen,
		push_view::PushWanted,
		question::{Field, Question},
		remote_questions::RemoteTask,
		screen::Topic,
		session::Session,
		sidebar::{BranchKind, BranchRow},
	},
	crate::{
		jj::{self, Moved, Named, Naming, Target},
		vcs::{Branch, References, RemoteBranch},
	},
	gpui::{Context, WeakEntity, Window, px},
	gpui_component::menu::{PopupMenu, PopupMenuItem},
	std::ffi::{OsStr, OsString},
};

/// what the menu of a bookmark, a tag or a remote of jj offers in the sidebar, in this order
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NameMenu {
	New,
	Edit,
	Move,
	Push,
	/// opens a menu of its own with the remotes that have a bookmark of this name
	Tracking,
	Track,
	Merge,
	RebaseOnto,
	Rename,
	Delete,
	CreateBookmark,
	CreateTag,
	AddWorkspace,
	Fetch,
	EditUrls,
}

/// a row of the sidebar with all that its menu goes by
struct NameRow<'references> {
	row: &'references BranchRow,
	references: &'references References,
	target: Option<Target>,
	/// the bookmark that the row is, where it is one that is here
	mine: Option<&'references Branch>,
}

impl<'references> NameRow<'references> {
	fn new(row: &'references BranchRow, references: &'references References) -> Self {
		let mine = match &row.kind {
			BranchKind::Local(name) => references.branches.iter().find(|branch| branch.name == *name),
			_ => None,
		};
		Self { row, references, target: Target::named(&row.reference, references), mine }
	}

	/// the remote and the name there, for the row of a bookmark on a remote
	fn place(&self) -> Option<(&OsStr, &OsStr)> {
		match &self.target {
			Some(Target::RemoteBookmark { remote, name }) => Some((remote, name)),
			_ => None,
		}
	}

	fn there(&self, name: &OsStr) -> impl Iterator<Item = (OsString, &'references RemoteBranch)> {
		let references = self.references;
		let name = References::full("refs/heads", name);
		references.remote_branches.iter().filter_map(move |there| {
			let place = references.place_of(there).filter(|place| place.branch == name)?;
			Some((place.remote, there))
		})
	}

	/// the remotes whose bookmark goes along with the one of this name here
	fn tracked(&self, name: &OsStr) -> Vec<OsString> {
		self.there(name).filter(|(_, there)| there.is_tracked).map(|(remote, _)| remote).collect()
	}

	/// the remote that a push most likely goes to
	fn usual(&self, tracked: &[OsString]) -> OsString {
		let remotes = || tracked.iter().chain(&self.references.remotes);
		remotes().find(|remote| *remote == "origin").or(remotes().next()).cloned().unwrap_or_default()
	}
}

impl NameMenu {
	/// what the entry does for a row, and nothing where it is off
	pub fn of_row(self, row: &BranchRow, references: &References) -> Option<Chosen> {
		self.chosen(&NameRow::new(row, references))
	}

	fn groups(row: &BranchRow) -> &'static [&'static [Self]] {
		match row.kind {
			BranchKind::Local(_) => &[
				&[Self::New, Self::Edit],
				&[Self::Move],
				&[Self::Push, Self::Tracking],
				&[Self::Merge, Self::RebaseOnto],
				&[Self::Rename, Self::Delete],
				&[Self::CreateBookmark, Self::CreateTag, Self::AddWorkspace],
			],
			BranchKind::Remote => &[
				&[Self::New],
				&[Self::Track],
				&[Self::Merge, Self::RebaseOnto],
				&[Self::Delete],
				&[Self::CreateBookmark, Self::CreateTag, Self::AddWorkspace],
			],
			BranchKind::Tag(_) => &[&[Self::New], &[Self::Push], &[Self::Delete], &[Self::CreateBookmark]],
			BranchKind::Server(_) => &[&[Self::Fetch], &[Self::EditUrls], &[Self::Rename, Self::Delete]],
			BranchKind::Commit | BranchKind::Gone(_) => &[],
		}
	}

	fn label(self, about: &NameRow) -> String {
		let name = BranchMenu::shortened(&about.row.name);
		let named = |words: &str| format!("{words} \u{201c}{name}\u{201d}");
		let asks = |words: &str| format!("{}\u{2026}", named(words));
		match self {
			Self::New => String::from("New Change on Top"),
			Self::Edit => named("Edit"),
			Self::Move => format!("{} to the Current Change", named("Move")),
			Self::Push => asks("Push"),
			Self::Tracking => String::from("Tracking"),
			Self::Track => match about.is_tracked() {
				true => named("Untrack"),
				false => named("Track"),
			},
			Self::Merge => format!("{} into the Current Change", named("Merge")),
			Self::RebaseOnto => asks("Rebase @ onto"),
			Self::Rename => asks("Rename"),
			Self::Delete => match about.row.kind {
				BranchKind::Server(_) => asks("Remove"),
				_ => asks("Delete"),
			},
			Self::CreateBookmark => asks("Create New Bookmark at"),
			Self::CreateTag => asks("Create New Tag at"),
			Self::AddWorkspace => asks("Add New Workspace at"),
			Self::Fetch => named("Fetch"),
			Self::EditUrls => String::from("Edit Remote URLs\u{2026}"),
		}
	}

	/// nothing for an entry that is off
	fn chosen(self, about: &NameRow) -> Option<Chosen> {
		let act = |action: jj::Action| Some(Chosen::Act(action.into()));
		let ask = |question: Question| Some(Chosen::Ask(Box::new(question)));
		let target = || about.target.clone();
		let place = || format!("\u{201c}{}\u{201d}", about.row.name);
		match (self, &about.row.kind) {
			(Self::New, _) => act(jj::Action::New(target()?)),
			(Self::Edit, _) => {
				about.mine.filter(|mine| mine.immutable.is_none())?;
				act(jj::Action::Edit(target()?))
			}
			(Self::Move, BranchKind::Local(name)) => match about.mine?.is_below {
				true => act(jj::Action::Name(Naming::Move { name: name.clone(), to: Target::Latest, anyway: false })),
				false => ask(Question::move_bookmark(name, Target::Latest, "your current change")),
			},
			(Self::Push, _) if about.references.remotes.is_empty() => None,
			(Self::Push, BranchKind::Local(name)) => {
				// jj pushes none that stands at two places
				if about.mine?.also_at.is_some() {
					return Some(Chosen::Show(Topic::Repair(jj::About::Bookmark(name.clone()))));
				}
				let picked = Some((name.clone(), about.usual(&about.tracked(name))));
				Some(Chosen::Show(Topic::Push(Some(PushWanted { change: target()?, picked }))))
			}
			(Self::Push, BranchKind::Tag(name)) => ask(Question::push_tag_jj(name, &about.usual(&about.on(name)))),
			(Self::Track, _) => {
				let (remote, name) = about.place()?;
				let tracks = !about.is_tracked();
				let (name, remote) = (name.to_owned(), remote.to_owned());
				act(jj::Action::Name(Naming::Track { name, remote, tracks }))
			}
			(Self::Merge, _) => {
				if about.mine.is_some_and(|mine| mine.is_below) {
					return None;
				}
				act(jj::Action::Merge { onto: Target::Latest, other: target()? })
			}
			(Self::RebaseOnto, _) => {
				let onto = about.references.shown(&about.row.reference)?;
				let question = Question::rebase_jj(Moved::Branch(Target::Current), "the branch of your current change");
				ask(question.with(Field::Bookmark, &onto))
			}
			(Self::Rename, BranchKind::Local(name)) => ask(Question::rename_bookmark(name, !about.tracked(name).is_empty())),
			(Self::Rename, BranchKind::Server(remote)) => ask(Question::rename_remote_jj(remote)),
			(Self::Delete, BranchKind::Local(name)) => {
				ask(Question::delete_name(Named::Bookmark(name.clone()), about.tracked(name)))
			}
			(Self::Delete, BranchKind::Tag(name)) => ask(Question::delete_name(Named::Tag(name.clone()), about.on(name))),
			(Self::Delete, BranchKind::Remote) => {
				let (remote, name) = about.place()?;
				let is_here = about.references.branches.iter().any(|mine| mine.name == name);
				// another one of the same name here is none of its business, and jj would take both for one
				if is_here && !about.is_tracked() {
					return None;
				}
				ask(Question::delete_remote_bookmark(name, remote, is_here))
			}
			(Self::Delete, BranchKind::Server(remote)) => ask(Question::remove_remote_jj(remote)),
			(Self::CreateBookmark, _) => ask(Question::create_name(Named::Bookmark(OsString::new()), target()?, &place())),
			(Self::CreateTag, _) => ask(Question::create_name(Named::Tag(OsString::new()), target()?, &place())),
			(Self::AddWorkspace, _) => Some(Chosen::Workspace(target()?, about.references.shown(&about.row.reference)?)),
			(Self::Fetch, BranchKind::Server(remote)) => act(jj::Action::Fetch(vec![remote.clone()])),
			(Self::EditUrls, BranchKind::Server(remote)) => Some(Chosen::AboutRemote(RemoteTask::Edit, remote.clone())),
			_ => None,
		}
	}

	/// the remotes that have a bookmark of this name, each with whether the one here goes along with it
	fn to_track(mut menu: PopupMenu, name: &OsStr, about: &NameRow, session: &WeakEntity<Session>) -> PopupMenu {
		for (remote, there) in about.there(name) {
			let tracks = !there.is_tracked;
			let label = remote.to_string_lossy().into_owned();
			let action = jj::Action::Name(Naming::Track { name: name.to_owned(), remote, tracks });
			let session = session.clone();
			menu = menu.item(PopupMenuItem::new(label).checked(there.is_tracked).on_click(move |_, window, cx| {
				Session::begin(&session, action.clone(), window, cx);
			}));
		}
		menu
	}
}

impl NameRow<'_> {
	fn is_tracked(&self) -> bool {
		let Some(short) = self.row.short() else {
			return false;
		};
		self.references.remote_branches.iter().any(|there| there.name == short && there.is_tracked)
	}

	/// the remotes that have a tag of this name too
	fn on(&self, tag: &OsStr) -> Vec<OsString> {
		let tag = self.references.tags.iter().find(|known| known.name == tag);
		tag.map(|tag| tag.remotes.clone()).unwrap_or_default()
	}
}

impl BranchMenu {
	/// the menu of one row in a repository of jj
	pub fn filled_for_jj(
		mut menu: PopupMenu,
		row: &BranchRow,
		session: &WeakEntity<Session>,
		window: &mut Window,
		cx: &mut Context<PopupMenu>,
	) -> PopupMenu {
		let references = session.read_with(cx, |session, _| session.references.ready().cloned());
		let Some(references) = references.ok().flatten() else {
			return menu;
		};
		menu = menu.max_w(px(540.));
		if let BranchKind::Gone(gone) = &row.kind {
			for remote in &gone.remotes {
				let label = format!("Push the Deletion to \u{201c}{}\u{201d}", remote.display());
				let push = Naming::Push { name: gone.name.clone(), remote: remote.clone(), deletes: true };
				let chosen = move || Some(Chosen::Act(jj::Action::Name(push.clone()).into()));
				menu = menu.item(Self::item(label, chosen, session));
			}
			return menu;
		}
		for (number, group) in NameMenu::groups(row).iter().enumerate() {
			if number > 0 {
				menu = menu.separator();
			}
			for entry in *group {
				let about = NameRow::new(row, &references);
				let label = entry.label(&about);
				if let (NameMenu::Tracking, BranchKind::Local(name)) = (entry, &row.kind)
					&& about.there(name).next().is_some()
				{
					let (name, row, references, session) = (name.clone(), row.clone(), references.clone(), session.clone());
					menu = menu.submenu(label, window, cx, move |menu, _, _| {
						NameMenu::to_track(menu, &name, &NameRow::new(&row, &references), &session)
					});
					continue;
				}
				let (entry, row, references) = (*entry, row.clone(), references.clone());
				let chosen = move || entry.chosen(&NameRow::new(&row, &references));
				menu = menu.item(Self::item(label, chosen, session));
			}
		}
		menu
	}
}

#[cfg(test)]
mod tests {
	use {super::*, crate::sandbox::Sandbox};

	impl BranchRow {
		/// the menu of this row in jj, where an entry that is off has a minus in front and a line divides two groups
		fn menu_in_jj(&self, references: &References) -> Vec<String> {
			let about = NameRow::new(self, references);
			let groups = NameMenu::groups(self).iter().map(|group| {
				let entries = group.iter().map(|entry| {
					let has_choices = *entry == NameMenu::Tracking && about.there(OsStr::new(&self.name)).next().is_some();
					let sign = if has_choices || entry.chosen(&about).is_some() { "" } else { "-" };
					format!("{sign}{}", entry.label(&about))
				});
				entries.collect::<Vec<_>>()
			});
			groups.collect::<Vec<_>>().join(&[String::from("|")][..])
		}

		/// the row of a name among everything that the sidebar lists
		fn listed(name: &str, references: &References) -> Self {
			let rows = Self::local(None, references).into_iter();
			let mut rows = rows.chain(Self::tags(references)).chain(Self::remote(references));
			rows.find(|row| row.name == name).expect("a row")
		}
	}

	#[test]
	fn groups_test_each_kind_of_name_has_its_own_entries_and_what_jj_would_refuse_is_off() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.jj_clone();
		sandbox.jj(&folder, &["bookmark", "track", "topic@origin"]);
		sandbox.jj(&folder, &["bookmark", "create", "theirs", "--revision=@"]);
		sandbox.jj(&folder, &["tag", "set", "v1", "--revision=main"]);
		let references = sandbox.jj_references(&folder);
		let menu = |name: &str| BranchRow::listed(name, &references).menu_in_jj(&references);
		assert_eq!(
			menu("topic"),
			[
				"New Change on Top",
				"-Edit \u{201c}topic\u{201d}",
				"|",
				"Move \u{201c}topic\u{201d} to the Current Change",
				"|",
				"Push \u{201c}topic\u{201d}\u{2026}",
				"Tracking",
				"|",
				"-Merge \u{201c}topic\u{201d} into the Current Change",
				"Rebase @ onto \u{201c}topic\u{201d}\u{2026}",
				"|",
				"Rename \u{201c}topic\u{201d}\u{2026}",
				"Delete \u{201c}topic\u{201d}\u{2026}",
				"|",
				"Create New Bookmark at \u{201c}topic\u{201d}\u{2026}",
				"Create New Tag at \u{201c}topic\u{201d}\u{2026}",
				"Add New Workspace at \u{201c}topic\u{201d}\u{2026}",
			]
		);
		assert!(menu("theirs").contains(&String::from("Edit \u{201c}theirs\u{201d}")));
		assert_eq!(
			menu("origin/topic"),
			[
				"New Change on Top",
				"|",
				"Untrack \u{201c}origin/topic\u{201d}",
				"|",
				"Merge \u{201c}origin/topic\u{201d} into the Current Change",
				"Rebase @ onto \u{201c}origin/topic\u{201d}\u{2026}",
				"|",
				"Delete \u{201c}origin/topic\u{201d}\u{2026}",
				"|",
				"Create New Bookmark at \u{201c}origin/topic\u{201d}\u{2026}",
				"Create New Tag at \u{201c}origin/topic\u{201d}\u{2026}",
				"Add New Workspace at \u{201c}origin/topic\u{201d}\u{2026}",
			]
		);
		// another one of that name is here, which jj would take for the same one
		let beside = menu("origin/theirs");
		assert!(beside.contains(&String::from("-Delete \u{201c}origin/theirs\u{201d}\u{2026}")), "{beside:?}");
		assert!(beside.contains(&String::from("Track \u{201c}origin/theirs\u{201d}")), "{beside:?}");
		assert_eq!(
			menu("v1"),
			[
				"New Change on Top",
				"|",
				"Push \u{201c}v1\u{201d}\u{2026}",
				"|",
				"Delete \u{201c}v1\u{201d}\u{2026}",
				"|",
				"Create New Bookmark at \u{201c}v1\u{201d}\u{2026}",
			]
		);
		let remote = BranchRow::server(OsStr::new("origin")).menu_in_jj(&references);
		assert_eq!(
			remote,
			[
				"Fetch \u{201c}origin\u{201d}",
				"|",
				"Edit Remote URLs\u{2026}",
				"|",
				"Rename \u{201c}origin\u{201d}\u{2026}",
				"Remove \u{201c}origin\u{201d}\u{2026}",
			]
		);
		// nothing can be pushed where there is no remote
		let lonely = References { remotes: Vec::new(), ..references.clone() };
		let menu = BranchRow::listed("topic", &lonely).menu_in_jj(&lonely);
		assert!(menu.contains(&String::from("-Push \u{201c}topic\u{201d}\u{2026}")), "{menu:?}");
	}

	#[test]
	fn chosen_test_bookmark_beside_my_change_asks_before_it_moves() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.jj_clone();
		sandbox.jj_commit(&folder, "aside");
		sandbox.jj(&folder, &["bookmark", "create", "aside", "--revision=@-"]);
		sandbox.jj(&folder, &["new", "main"]);
		let references = sandbox.jj_references(&folder);
		let chosen = |name: &str| NameMenu::Move.of_row(&BranchRow::listed(name, &references), &references);
		assert!(matches!(chosen("main"), Some(Chosen::Act(_))));
		let Some(Chosen::Ask(question)) = chosen("aside") else { panic!("a question") };
		let moves = Naming::Move { name: OsString::from("aside"), to: Target::Latest, anyway: true };
		assert_eq!(question.chosen(&[], &[]), Some(jj::Action::Name(moves).into()));
		// a push of it shows what the remote gets and loses before anything goes
		let push = NameMenu::Push.of_row(&BranchRow::listed("aside", &references), &references);
		let Some(Chosen::Show(Topic::Push(Some(PushWanted { picked: Some(picked), .. })))) = push else {
			panic!("the view: {push:?}")
		};
		assert_eq!(picked, (OsString::from("aside"), OsString::from("origin")));
	}
}
