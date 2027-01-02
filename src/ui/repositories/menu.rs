use {
	super::RepositoriesView,
	crate::{
		repository::{Folder, Listed, Repositories},
		ui::off::Off,
		vcs::Tool,
	},
	gpui::{Context, WeakEntity, Window},
	gpui_component::menu::{PopupMenu, PopupMenuItem},
	std::fmt::{self, Display, Formatter},
};

/// what the menu of a repository in the list offers
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RepositoryMenu {
	Open,
	OpenInNewWindow,
	ShowInFinder,
	OpenInTerminal,
	Locate,
	MoveTo,
	UseJj,
	UseGit,
	Rename,
	Group,
	Remove,
}

impl RepositoryMenu {
	/// the entries, in the groups that a line stands between
	const ALL: [&'static [Self]; 5] = [
		&[Self::Open, Self::OpenInNewWindow],
		&[Self::ShowInFinder, Self::OpenInTerminal],
		&[Self::Rename, Self::Group],
		// this one moves it on the disk, and the one above only in the list
		&[Self::Locate, Self::MoveTo, Self::UseJj, Self::UseGit],
		&[Self::Remove],
	];

	/// whether a repository has the entry, of which the ones about a tool are only for one that can be worked on with
	/// another
	fn is_there(self, to: Option<Tool>) -> bool {
		match self {
			Self::UseJj => to == Some(Tool::Jj),
			Self::UseGit => to == Some(Tool::Git),
			_ => true,
		}
	}

	/// whether the entry can be chosen, where a folder that is gone can only be looked for, and one that is there
	/// needs no looking for
	fn is_on(self, is_missing: bool, can_move: bool) -> bool {
		match self {
			Self::Rename | Self::Group | Self::Remove => true,
			Self::Locate => is_missing,
			Self::MoveTo => can_move,
			_ => !is_missing,
		}
	}

	pub fn filled(
		menu: PopupMenu,
		folder: &Folder,
		view: &WeakEntity<RepositoriesView>,
		window: &mut Window,
		cx: &mut Context<PopupMenu>,
	) -> PopupMenu {
		// the list or the repository in it may be gone by the time the menu opens
		let Ok(Some((listed, is_missing, can_move, to, repositories))) = view.read_with(cx, |view, _| {
			let listed = view.listed(folder)?.clone();
			let repositories = view.settings.repositories.clone();
			let is_missing = view.is_missing(folder);
			Some((listed, is_missing, view.can_move(folder), view.can_use(folder), repositories))
		}) else {
			return menu;
		};
		Self::ALL.into_iter().fold(menu, |menu, entries| {
			let menu = menu.separator();
			entries.iter().filter(|entry| entry.is_there(to)).fold(menu, |menu, entry| match entry {
				Self::Group => {
					let (listed, view) = (listed.clone(), view.clone());
					let repositories = repositories.clone();
					menu
						.submenu(entry.to_string(), window, cx, move |menu, _, _| Self::groups(menu, &listed, &repositories, &view))
				}
				entry => {
					let (entry, folder, view) = (*entry, listed.folder.clone(), view.clone());
					let item = PopupMenuItem::new(entry.to_string());
					let item = item.off(!entry.is_on(is_missing, can_move));
					menu.item(item.on_click(move |_, window, cx| {
						view.update(cx, |view, cx| view.follow(entry, &folder, window, cx)).ok();
					}))
				}
			})
		})
	}

	/// the groups that there are, a new one, and none
	fn groups(
		menu: PopupMenu,
		listed: &Listed,
		repositories: &Repositories,
		view: &WeakEntity<RepositoriesView>,
	) -> PopupMenu {
		let groups = repositories.groups().iter().cloned();
		let put = |label: String, group: Option<String>| {
			let (folder, view) = (listed.folder.clone(), view.clone());
			let is_in = listed.group == group;
			let item = PopupMenuItem::new(label).checked(is_in);
			item.on_click(move |_, _, cx| {
				view.update(cx, |view, cx| view.put_into(&folder, group.as_deref(), cx)).ok();
			})
		};
		let menu = groups.fold(menu, |menu, group| menu.item(put(group.clone(), Some(group))));
		let menu = menu.separator();
		let menu = menu.item(put(String::from("No Folder"), None));
		let (folder, view) = (listed.folder.clone(), view.clone());
		let new = PopupMenuItem::new("New Folder\u{2026}");
		menu.item(new.on_click(move |_, window, cx| {
			view.update(cx, |view, cx| view.new_group(Some(&folder), window, cx)).ok();
		}))
	}
}

impl Display for RepositoryMenu {
	/// an entry that asks something first ends in three dots, as on a mac
	fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
		formatter.write_str(match self {
			Self::Open => "Open",
			Self::OpenInNewWindow => "Open in New Window",
			Self::ShowInFinder => "Reveal in Finder",
			Self::OpenInTerminal => "Open in Terminal",
			Self::Locate => "Locate\u{2026}",
			Self::MoveTo => "Move to\u{2026}",
			Self::UseJj => "Use Jujutsu Here\u{2026}",
			Self::UseGit => "Use Git Here\u{2026}",
			Self::Rename => "Rename",
			Self::Group => "Move to Folder",
			Self::Remove => "Remove from List",
		})
	}
}
