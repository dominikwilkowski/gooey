use {
	super::Folder,
	serde::{Deserialize, Serialize},
	std::{
		collections::BTreeMap,
		fmt::{self, Display, Formatter},
		path::Path,
	},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ListError {
	/// the folder is not one of the repositories in the list
	NotListed,
	/// a name without a letter, which nobody could tell from no name
	EmptyName,
	NoSuchGroup,
	/// another group has the name, and the two would become one that nothing could take apart again
	NameTaken,
	/// another repository is listed with the folder, and nobody could tell the two entries apart again
	FolderTaken,
}

impl Display for ListError {
	fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
		formatter.write_str(match self {
			Self::NotListed => "This repository isn't in the list",
			Self::EmptyName => "The name can't be blank",
			Self::NoSuchGroup => "There's no folder with this name in the list",
			Self::NameTaken => "Another folder in the list already has this name",
			Self::FolderTaken => "Another repository in the list has this folder. Remove that one from the list first",
		})
	}
}

impl std::error::Error for ListError {}

/// one repository that the app knows
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Listed {
	pub folder: Folder,
	/// the name of the folder until i give it another one
	pub name: String,
	pub group: Option<String>,
}

impl Listed {
	/// a repository under the name of its folder
	fn new(folder: Folder) -> Self {
		let path = AsRef::<Path>::as_ref(&folder);
		// the top of a disk has no name of its own
		let name = path.file_name().unwrap_or(path.as_os_str());
		Self { name: name.to_string_lossy().into_owned(), folder, group: None }
	}
}

/// a group that was taken off the list, with what it takes to put it back
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemovedGroup {
	pub name: String,
	/// the group that it stood before
	before: Option<String>,
	/// the number that the list keeps what was in it under
	number: usize,
}

/// the repositories that the app knows, in the order they are listed in, and where new ones go
/// a repository leaves the list only when i remove it, so one whose folder is gone stays and is marked
/// with what `Folder::is_missing` says
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Repositories {
	listed: Vec<Listed>,
	/// the groups in their order, also the ones that nothing is in
	/// on screen they are folders, which is the word for a place on the disk here
	#[serde(default)]
	groups: Vec<String>,
	/// where clones and new repositories go unless another folder is picked, and nothing until i chose one
	pub default_folder: Option<Folder>,
	/// the ones that were opened, the last one first
	#[serde(default)]
	opened: Vec<Folder>,
	/// what was in the groups that were taken off the list since the app started, which can move on the disk before
	/// a group is put back
	#[serde(skip)]
	left: BTreeMap<usize, Vec<Folder>>,
}

impl Repositories {
	pub fn listed(&self) -> &[Listed] {
		&self.listed
	}

	pub fn groups(&self) -> &[String] {
		&self.groups
	}

	/// takes in the groups that only their members name, as in a file from before a group could be empty
	pub fn adopt_groups(&mut self) {
		for group in self.listed.iter().filter_map(|listed| listed.group.clone()) {
			Self::know(&mut self.groups, group);
		}
	}

	fn know(groups: &mut Vec<String>, name: String) {
		if !groups.contains(&name) {
			groups.push(name);
		}
	}

	/// lists a repository at the end, under the name of its folder
	/// one that is listed already stays as it is, with its name, its group and its place
	pub fn add(&mut self, folder: Folder) {
		if self.position(&folder).is_err() {
			self.listed.push(Listed::new(folder));
		}
	}

	/// takes a repository off the list and gives back what the list knew about it
	/// the folder itself is not looked at and not touched
	pub fn remove(&mut self, folder: &Folder) -> Result<Listed, ListError> {
		let position = self.position(folder)?;
		Ok(self.listed.remove(position))
	}

	/// lists a repository that was just opened, and remembers that it is the last one
	pub fn open(&mut self, folder: Folder) {
		self.add(folder.clone());
		let listed = &self.listed;
		self.opened.retain(|opened| *opened != folder && listed.iter().any(|listed| listed.folder == *opened));
		self.opened.insert(0, folder);
	}

	/// every repository, first the ones that were opened, the last one before all others, and then the rest in
	/// the order of the list
	pub fn recent_first(&self) -> Vec<&Listed> {
		let mut listed = self.listed.iter().collect::<Vec<_>>();
		listed.sort_by_key(|listed| {
			let mut opened = self.opened.iter();
			opened.position(|opened| *opened == listed.folder).unwrap_or(usize::MAX)
		});
		listed
	}

	/// puts back what `remove` gave, before the repository that it stood before, or at the end where that one is
	/// not listed anymore
	/// one that was listed anew meanwhile keeps the name and the group that it was given since
	pub fn put_back(&mut self, removed: Listed, before: Option<&Folder>) {
		let folder = removed.folder.clone();
		if let Some(group) = removed.group.clone() {
			Self::know(&mut self.groups, group);
		}
		match self.position(&folder) {
			Ok(position) => {
				let listed = &mut self.listed[position];
				if listed.name == Listed::new(folder.clone()).name {
					listed.name = removed.name;
				}
				listed.group = listed.group.take().or(removed.group);
			}
			Err(_) => self.listed.push(removed),
		}
		if before.is_some() {
			self.reorder(&folder, before).ok();
		}
	}

	pub fn rename(&mut self, folder: &Folder, name: &str) -> Result<(), ListError> {
		let position = self.position(folder)?;
		self.listed[position].name = Self::named(name)?;
		Ok(())
	}

	/// gives a repository another folder, where its name, its group and its place in the list stay as they are
	/// what is listed inside its folder, as a submodule that was opened by itself, went there with it
	pub fn relocate(&mut self, from: &Folder, to: Folder) -> Result<(), ListError> {
		self.position(from)?;
		let folders = self.listed.iter().map(|listed| &listed.folder);
		let arrived = folders.map(|folder| folder.carried_along(from, &to));
		let arrived = arrived.collect::<Vec<_>>();
		let mut new = arrived.iter().flatten();
		if new.any(|folder| self.position(folder).is_ok()) {
			return Err(ListError::FolderTaken);
		}
		for (listed, arrived) in self.listed.iter_mut().zip(arrived) {
			if let Some(arrived) = arrived {
				listed.folder = arrived;
			}
		}
		let left = self.left.values_mut().flatten();
		for kept in self.opened.iter_mut().chain(left) {
			if let Some(arrived) = kept.carried_along(from, &to) {
				*kept = arrived;
			}
		}
		Ok(())
	}

	/// puts a repository into a group, which is made where it is not there yet, or with no group back among the
	/// ones that have none
	pub fn set_group(&mut self, folder: &Folder, group: Option<&str>) -> Result<(), ListError> {
		let position = self.position(folder)?;
		let group = group.map(Self::named).transpose()?;
		if let Some(group) = group.clone() {
			Self::know(&mut self.groups, group);
		}
		self.listed[position].group = group;
		Ok(())
	}

	/// makes a group without anything in it, behind all others
	pub fn add_group(&mut self, name: &str) -> Result<(), ListError> {
		let name = Self::named(name)?;
		if self.groups.contains(&name) {
			return Err(ListError::NameTaken);
		}
		self.groups.push(name);
		Ok(())
	}

	/// takes a group off the list, where the repositories in it stay in the list outside of every group
	pub fn remove_group(&mut self, name: &str) -> Result<RemovedGroup, ListError> {
		let position = self.group_position(name)?;
		let name = self.groups.remove(position);
		let mut members = Vec::new();
		for member in &mut self.listed {
			if member.group.as_ref() == Some(&name) {
				member.group = None;
				members.push(member.folder.clone());
			}
		}
		let last = self.left.last_key_value();
		let number = last.map_or(0, |(last, _)| last + 1);
		self.left.insert(number, members);
		Ok(RemovedGroup { before: self.groups.get(position).cloned(), name, number })
	}

	/// puts back what `remove_group` gave, with the repositories that went into no other group since
	pub fn put_group_back(&mut self, removed: RemovedGroup) {
		let RemovedGroup { name, before, number } = removed;
		let members = self.left.remove(&number).unwrap_or_default();
		if self.add_group(&name).is_ok() {
			// at the end where the one behind it is gone too
			self.reorder_group(&name, before.as_deref()).ok();
		}
		for member in &mut self.listed {
			if member.group.is_none() && members.contains(&member.folder) {
				member.group = Some(name.clone());
			}
		}
	}

	/// moves a group with everything in it to the place right before another one, or behind all others
	pub fn reorder_group(&mut self, name: &str, before: Option<&str>) -> Result<(), ListError> {
		let from = self.group_position(name)?;
		let to = before.map(|before| self.group_position(before));
		Self::carry(&mut self.groups, from, to.transpose()?);
		Ok(())
	}

	/// gives a group another name, which is refused where it would join two groups
	pub fn rename_group(&mut self, from: &str, to: &str) -> Result<(), ListError> {
		let to = Self::named(to)?;
		let position = self.group_position(from)?;
		if from != to && self.groups.contains(&to) {
			return Err(ListError::NameTaken);
		}
		self.groups[position].clone_from(&to);
		let members = self.listed.iter_mut();
		for member in members.filter(|listed| listed.group.as_deref() == Some(from)) {
			member.group = Some(to.clone());
		}
		Ok(())
	}

	/// moves a repository to the place right before another one, or to the end
	pub fn reorder(&mut self, folder: &Folder, before: Option<&Folder>) -> Result<(), ListError> {
		let from = self.position(folder)?;
		// both are looked up before anything moves, so that a place that is not there loses no entry
		let to = before.map(|before| self.position(before)).transpose()?;
		Self::carry(&mut self.listed, from, to);
		Ok(())
	}

	/// moves an entry to the place right before another one, or to the end
	fn carry<Entry>(entries: &mut Vec<Entry>, from: usize, to: Option<usize>) {
		let moved = entries.remove(from);
		let to = match to {
			// everything behind the gap has moved up by one
			Some(to) if to > from => to - 1,
			Some(to) => to,
			None => entries.len(),
		};
		entries.insert(to, moved);
	}

	fn group_position(&self, name: &str) -> Result<usize, ListError> {
		let mut groups = self.groups.iter();
		groups.position(|group| group == name).ok_or(ListError::NoSuchGroup)
	}

	fn position(&self, folder: &Folder) -> Result<usize, ListError> {
		let mut folders = self.listed.iter().map(|listed| &listed.folder);
		folders.position(|listed| listed == folder).ok_or(ListError::NotListed)
	}

	fn named(name: &str) -> Result<String, ListError> {
		if name.trim().is_empty() { Err(ListError::EmptyName) } else { Ok(String::from(name)) }
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{ListError, Listed, Repositories},
		crate::{repository::Folder, sandbox::Sandbox},
		std::{fs, path::Path},
	};

	impl Repositories {
		/// four repositories, two of them in a group
		fn sample() -> Self {
			let mut repositories = Self::default();
			for folder in ["/code/a", "/code/b", "/work/c", "/work/d"] {
				repositories.add(Folder::of(folder));
			}
			for folder in ["/work/c", "/work/d"] {
				let grouped = repositories.set_group(&Folder::of(folder), Some("Work"));
				assert_eq!(grouped, Ok(()));
			}
			repositories
		}

		fn names(&self) -> Vec<&str> {
			let names = self.listed.iter().map(|listed| listed.name.as_str());
			names.collect()
		}

		fn group_of_each(&self) -> Vec<Option<&str>> {
			let groups = self.listed.iter().map(|listed| listed.group.as_deref());
			groups.collect()
		}

		/// the folders letter by letter, because two folders count as equal where only a slash at the end differs
		fn folders(&self) -> Vec<&str> {
			let folders = self.listed.iter().map(|listed| listed.folder.as_ref());
			folders.map(|folder: &Path| folder.to_str().expect("letters")).collect()
		}
	}

	#[test]
	fn add_test_folder_in_any_spelling_is_one_entry_under_the_name_of_the_folder() {
		let home = Path::new("/Users/me");
		let mut repositories = Repositories::default();
		for spelling in
			["~/Code/my project", "Code/my project/", "/Users/me/Code/my project", "/Users/me//Code/./my project///"]
		{
			repositories.add(Folder::written(Path::new(spelling), home).expect("a folder"));
		}
		assert_eq!(
			repositories.listed(),
			[Listed { folder: Folder::of("/Users/me/Code/my project"), name: String::from("my project"), group: None }]
		);
		// names that look like something else are names, and the same name in two places is two repositories
		for folder in ["/-rf", "/Volumes/disk/my project", "/line\nfeed", "/"] {
			repositories.add(Folder::of(folder));
		}
		assert_eq!(repositories.names(), ["my project", "-rf", "my project", "line\nfeed", "/"]);
	}

	#[test]
	fn add_test_repository_that_is_listed_keeps_its_name_group_and_place() {
		let mut repositories = Repositories::sample();
		let folder = Folder::of("/work/c");
		assert_eq!(repositories.rename(&folder, "Client"), Ok(()));
		let before = repositories.clone();
		repositories.add(folder);
		assert_eq!(repositories, before);
		assert_eq!(repositories.names(), ["a", "b", "Client", "d"]);
	}

	#[test]
	fn remove_test_only_the_entry_goes_and_the_folder_with_its_files_stays() {
		let sandbox = Sandbox::new();
		let path = sandbox.committed("kept", &[("file", b"work\n")]);
		fs::write(path.join("not committed"), "more work\n").expect("written");
		let on_disk = sandbox.snapshot(&path);
		let mut repositories = Repositories::sample();
		repositories.add(Folder::of(&path));
		assert_eq!(repositories.rename(&Folder::of(&path), "Renamed"), Ok(()));
		let removed = repositories.remove(&Folder::of(&path));
		assert_eq!(removed, Ok(Listed { folder: Folder::of(&path), name: String::from("Renamed"), group: None }));
		assert_eq!(repositories, Repositories::sample());
		assert_eq!(sandbox.snapshot(&path), on_disk);
		assert_eq!(sandbox.text(&path, &["rev-list", "--count", "HEAD"]), "1");
		// what is not in the list can't leave it, and nothing else leaves in its place
		assert_eq!(repositories.remove(&Folder::of(&path)), Err(ListError::NotListed));
		assert_eq!(repositories.remove(&Folder::of("/code")), Err(ListError::NotListed));
		assert_eq!(repositories, Repositories::sample());
		assert_eq!(repositories.remove(&Folder::of("/code/b")).map(|listed| listed.name), Ok(String::from("b")));
		assert_eq!(repositories.names(), ["a", "c", "d"]);
	}

	#[test]
	fn rename_test_name_is_kept_as_written_and_an_empty_one_changes_nothing() {
		let mut repositories = Repositories::sample();
		let folder = Folder::of("/code/b");
		for name in ["", " ", "\t\n", "\u{a0}"] {
			assert_eq!(repositories.rename(&folder, name), Err(ListError::EmptyName), "{name:?}");
		}
		assert_eq!(repositories.rename(&Folder::of("/code/missing"), "Name"), Err(ListError::NotListed));
		assert_eq!(repositories, Repositories::sample());
		// a name is only ever shown, so it can be anything, also the name of another repository
		for name in ["--force", " two\nlines ", "\u{fc}n\u{ef} c\u{f6}d\u{e9}", "a"] {
			assert_eq!(repositories.rename(&folder, name), Ok(()));
			assert_eq!(repositories.names(), ["a", name, "c", "d"]);
		}
		assert_eq!(repositories.group_of_each(), [None, None, Some("Work"), Some("Work")]);
		// the name is no longer the name of the folder, and the folder is the same
		assert_eq!(repositories.listed()[1].folder, folder);
	}

	#[test]
	fn relocate_test_only_the_folder_changes_and_two_entries_never_get_the_same_one() {
		let mut repositories = Repositories::sample();
		let (b, c) = (Folder::of("/code/b"), Folder::of("/work/c"));
		assert_eq!(repositories.rename(&c, "Client\n-x"), Ok(()));
		let before = repositories.clone();
		for (from, to, refusal) in [
			("/code/x", "/code/y", ListError::NotListed),
			("/code/x", "/code/b", ListError::NotListed),
			// the folder of another entry, which may be one that is gone from the disk
			("/work/c", "/code/b", ListError::FolderTaken),
			("/work/c", "/work/c", ListError::FolderTaken),
		] {
			assert_eq!(repositories.relocate(&Folder::of(from), Folder::of(to)), Err(refusal), "{from} to {to}");
			assert_eq!(repositories, before);
		}
		// the name it was given stays, and so does a name that was the name of the old folder
		for (from, to) in [(&c, "/Volumes/disk/-rf"), (&b, "/code/B")] {
			assert_eq!(repositories.relocate(from, Folder::of(to)), Ok(()));
		}
		assert_eq!(
			repositories.listed()[1..3],
			[
				Listed { folder: Folder::of("/code/B"), name: String::from("b"), group: None },
				Listed {
					folder: Folder::of("/Volumes/disk/-rf"),
					name: String::from("Client\n-x"),
					group: Some(String::from("Work")),
				},
			]
		);
		assert_eq!(repositories.names(), ["a", "b", "Client\n-x", "d"]);
		assert_eq!(repositories.default_folder, before.default_folder);
		// the old folders are free for other repositories
		for folder in [b, c] {
			repositories.add(folder);
		}
		assert_eq!(repositories.listed().len(), 6);
	}

	#[test]
	fn relocate_test_what_is_listed_inside_the_folder_follows_and_nothing_lands_on_another_entry() {
		let mut repositories = Repositories::default();
		let listed = [
			"/code/outer",
			"/code/outer/inner",
			"/code/outer/deep/-x\n",
			// names that only look as if they were inside
			"/code/outer2",
			"/code/outer/../b",
			"/Volumes/disk/taken/inner",
		];
		for folder in listed {
			repositories.add(Folder::of(folder));
		}
		let inner = Folder::of("/code/outer/inner");
		assert_eq!(repositories.rename(&inner, "Submodule"), Ok(()));
		assert_eq!(repositories.set_group(&inner, Some("Work")), Ok(()));
		let before = repositories.clone();
		for to in [
			// where the submodule would arrive another entry is listed, which may be gone from the disk
			"/Volumes/disk/taken",
			// a place inside itself, and its own
			"/code/outer/inner",
			"/code/outer",
		] {
			assert_eq!(
				repositories.relocate(&Folder::of("/code/outer"), Folder::of(to)),
				Err(ListError::FolderTaken),
				"{to}"
			);
			assert_eq!(repositories, before, "{to}");
		}
		let outer = Folder::of("/code/outer");
		assert_eq!(repositories.relocate(&outer, Folder::of("/Volumes/disk/-new")), Ok(()));
		assert_eq!(
			repositories.folders(),
			[
				"/Volumes/disk/-new",
				"/Volumes/disk/-new/inner",
				"/Volumes/disk/-new/deep/-x\n",
				"/code/outer2",
				"/code/outer/../b",
				"/Volumes/disk/taken/inner",
			]
		);
		assert_eq!(repositories.names(), ["outer", "Submodule", "-x\n", "outer2", "b", "inner"]);
		assert_eq!(repositories.group_of_each(), [None, Some("Work"), None, None, None, None]);
		// one that is listed inside goes elsewhere alone, as a linked working tree does
		let inner = Folder::of("/Volumes/disk/-new/inner");
		assert_eq!(repositories.relocate(&inner, Folder::of("/code/linked")), Ok(()));
		assert_eq!(
			repositories.folders(),
			[
				"/Volumes/disk/-new",
				"/code/linked",
				"/Volumes/disk/-new/deep/-x\n",
				"/code/outer2",
				"/code/outer/../b",
				"/Volumes/disk/taken/inner",
			]
		);
	}

	#[test]
	fn set_group_test_one_repository_moves_between_groups_and_out_of_them() {
		let mut repositories = Repositories::sample();
		let (a, c) = (Folder::of("/code/a"), Folder::of("/work/c"));
		assert_eq!(repositories.set_group(&a, Some("Work")), Ok(()));
		assert_eq!(repositories.set_group(&c, None), Ok(()));
		assert_eq!(repositories.group_of_each(), [Some("Work"), None, None, Some("Work")]);
		assert_eq!(repositories.set_group(&c, Some("-x / \u{fc}")), Ok(()));
		assert_eq!(repositories.group_of_each(), [Some("Work"), None, Some("-x / \u{fc}"), Some("Work")]);
		// clearing twice is the same as once
		assert_eq!(repositories.set_group(&a, None), Ok(()));
		assert_eq!(repositories.set_group(&a, None), Ok(()));
		let before = repositories.clone();
		for group in ["", "  "] {
			assert_eq!(repositories.set_group(&c, Some(group)), Err(ListError::EmptyName));
		}
		assert_eq!(repositories.set_group(&Folder::of("/work"), Some("Work")), Err(ListError::NotListed));
		assert_eq!(repositories, before);
		assert_eq!(repositories.names(), ["a", "b", "c", "d"]);
	}

	#[test]
	fn rename_group_test_every_member_follows_and_two_groups_never_become_one() {
		let mut repositories = Repositories::sample();
		assert_eq!(repositories.set_group(&Folder::of("/code/a"), Some("Play")), Ok(()));
		let before = repositories.clone();
		for (from, to, refusal) in [
			("Work", "Play", ListError::NameTaken),
			("Work", "", ListError::EmptyName),
			("Work", " ", ListError::EmptyName),
			("work", "Other", ListError::NoSuchGroup),
			("", "Other", ListError::NoSuchGroup),
			// a repository named like the group is no group
			("b", "Other", ListError::NoSuchGroup),
		] {
			assert_eq!(repositories.rename_group(from, to), Err(refusal), "{from:?} to {to:?}");
			assert_eq!(repositories, before);
		}
		// confirming the name it has is no clash with itself
		assert_eq!(repositories.rename_group("Work", "Work"), Ok(()));
		assert_eq!(repositories, before);
		assert_eq!(repositories.rename_group("Work", "work"), Ok(()));
		assert_eq!(repositories.group_of_each(), [Some("Play"), None, Some("work"), Some("work")]);
		assert_eq!(repositories.names(), ["a", "b", "c", "d"]);
	}

	#[test]
	fn add_group_test_empty_one_stays_and_no_name_is_there_twice() {
		let mut repositories = Repositories::sample();
		assert_eq!(repositories.add_group("Play"), Ok(()));
		assert_eq!(repositories.groups(), ["Work", "Play"]);
		for (name, refusal) in [("Play", ListError::NameTaken), ("Work", ListError::NameTaken), (" ", ListError::EmptyName)]
		{
			assert_eq!(repositories.add_group(name), Err(refusal), "{name:?}");
		}
		assert_eq!(repositories.rename_group("Play", "Later"), Ok(()));
		// the last repository leaves, also the list, and its group is still there for the next one
		for folder in ["/work/c", "/work/d"] {
			repositories.remove(&Folder::of(folder)).expect("listed");
		}
		assert_eq!(repositories.groups(), ["Work", "Later"]);
		assert_eq!(repositories.names(), ["a", "b"]);
	}

	#[test]
	fn remove_group_test_repositories_stay_and_undo_brings_back_only_the_ones_that_went_nowhere_else() {
		let mut start = Repositories::sample();
		assert_eq!(start.add_group("Play"), Ok(()));
		let mut repositories = start.clone();
		let removed = repositories.remove_group("Work").expect("a group");
		assert_eq!(repositories.groups(), ["Play"]);
		assert_eq!(repositories.names(), ["a", "b", "c", "d"]);
		assert_eq!(repositories.group_of_each(), [None; 4]);
		assert_eq!(repositories.remove_group("Work"), Err(ListError::NoSuchGroup));
		let mut changed = repositories.clone();
		repositories.put_group_back(removed.clone());
		assert_eq!(repositories, start);
		// a second undo changes nothing
		repositories.put_group_back(removed.clone());
		assert_eq!(repositories, start);
		let c = Folder::of("/work/c");
		assert_eq!(changed.set_group(&c, Some("Play")), Ok(()));
		// the group that it stood before is gone meanwhile, and one has its name again
		changed.remove_group("Play").expect("a group");
		assert_eq!(changed.set_group(&c, Some("New")), Ok(()));
		changed.put_group_back(removed);
		assert_eq!(changed.groups(), ["New", "Work"]);
		assert_eq!(changed.group_of_each(), [None, None, Some("New"), Some("Work")]);
	}

	#[test]
	fn put_group_back_test_repository_that_moved_since_is_found_and_not_the_one_in_its_old_folder() {
		let mut repositories = Repositories::sample();
		let (c, d) = (Folder::of("/work/c"), Folder::of("/work/d"));
		let first = repositories.remove_group("Work").expect("a group");
		// another one of the same name is deleted too, with only one repository in it
		assert_eq!(repositories.set_group(&d, Some("Work")), Ok(()));
		let second = repositories.remove_group("Work").expect("a group");
		// the folder around both goes elsewhere, and one of the two goes on from there
		repositories.add(Folder::of("/work"));
		for (from, to) in [("/work", "/new"), ("/new/c", "/else/c")] {
			let moved = repositories.relocate(&Folder::of(from), Folder::of(to));
			assert_eq!(moved, Ok(()));
		}
		repositories.add(c);
		repositories.put_group_back(second);
		let grouped = |repositories: &Repositories| {
			let listed = repositories.listed().iter();
			let grouped = listed.filter(|listed| listed.group.as_deref() == Some("Work"));
			let folders = grouped.map(|listed| listed.folder.to_string());
			folders.collect::<Vec<_>>()
		};
		assert_eq!(grouped(&repositories), ["/new/d"]);
		repositories.put_group_back(first);
		assert_eq!(grouped(&repositories), ["/else/c", "/new/d"]);
		assert_eq!(repositories.groups(), ["Work"]);
	}

	#[test]
	fn reorder_group_test_group_goes_before_another_or_to_the_end_and_none_is_lost() {
		let mut start = Repositories::default();
		for name in ["a", "b", "c"] {
			assert_eq!(start.add_group(name), Ok(()));
		}
		for (moved, before, order) in [
			("c", Some("a"), ["c", "a", "b"]),
			("a", Some("c"), ["b", "a", "c"]),
			("a", None, ["b", "c", "a"]),
			("b", Some("b"), ["a", "b", "c"]),
		] {
			let mut repositories = start.clone();
			assert_eq!(repositories.reorder_group(moved, before), Ok(()));
			assert_eq!(repositories.groups(), order, "{moved} before {before:?}");
		}
		let mut repositories = start.clone();
		for (moved, before) in [("x", None), ("a", Some("x"))] {
			assert_eq!(repositories.reorder_group(moved, before), Err(ListError::NoSuchGroup));
			assert_eq!(repositories, start);
		}
	}

	#[test]
	fn reorder_test_one_repository_moves_and_none_is_lost_or_listed_twice() {
		let (a, b, c, d) = ("/code/a", "/code/b", "/work/c", "/work/d");
		for (moved, before, order) in [
			(a, Some(c), ["b", "a", "c", "d"]),
			(a, Some(d), ["b", "c", "a", "d"]),
			(a, None, ["b", "c", "d", "a"]),
			(d, Some(a), ["d", "a", "b", "c"]),
			(c, Some(b), ["a", "c", "b", "d"]),
			(b, None, ["a", "c", "d", "b"]),
			// places that it has already
			(a, Some(b), ["a", "b", "c", "d"]),
			(c, Some(c), ["a", "b", "c", "d"]),
			(d, None, ["a", "b", "c", "d"]),
		] {
			let mut repositories = Repositories::sample();
			let reordered = repositories.reorder(&Folder::of(moved), before.map(Folder::of).as_ref());
			assert_eq!(reordered, Ok(()), "{moved} before {before:?}");
			assert_eq!(repositories.names(), order, "{moved} before {before:?}");
			// the group goes along with the repository
			let work = repositories.listed().iter().filter(|listed| listed.group.is_some());
			let mut work = work.map(|listed| listed.name.as_str()).collect::<Vec<_>>();
			work.sort_unstable();
			assert_eq!(work, ["c", "d"]);
		}
		for (moved, before) in [("/code/x", Some(a)), (a, Some("/code/x")), ("/code/x", None)] {
			let mut repositories = Repositories::sample();
			assert_eq!(repositories.reorder(&Folder::of(moved), before.map(Folder::of).as_ref()), Err(ListError::NotListed));
			assert_eq!(repositories, Repositories::sample());
		}
	}

	#[test]
	fn recent_first_test_last_opened_comes_first_and_the_rest_keeps_its_order() {
		let mut repositories = Repositories::sample();
		for folder in ["/work/d", "/code/b", "/work/d"] {
			repositories.open(Folder::of(folder));
		}
		let names = |repositories: &Repositories| {
			let recent = repositories.recent_first().into_iter();
			recent.map(|listed| listed.name.clone()).collect::<Vec<_>>()
		};
		assert_eq!(names(&repositories), ["d", "b", "a", "c"]);
		assert_eq!(repositories.names(), ["a", "b", "c", "d"], "the list stays");
		// a move takes the place among them along, and one that left the list is not counted
		let moved = repositories.relocate(&Folder::of("/work/d"), Folder::of("/else/d"));
		assert_eq!(moved, Ok(()));
		repositories.remove(&Folder::of("/code/b")).expect("listed");
		assert_eq!(names(&repositories), ["d", "a", "c"]);
		// one that was not listed is listed by being opened
		repositories.open(Folder::of("/code/new"));
		assert_eq!(names(&repositories), ["new", "d", "a", "c"]);
	}

	#[test]
	fn put_back_test_entry_returns_to_its_place_with_its_name_and_group() {
		let start = Repositories::sample();
		let mut repositories = start.clone();
		let folder = Folder::of("/work/c");
		let removed = repositories.remove(&folder).expect("listed");
		repositories.put_back(removed.clone(), Some(&Folder::of("/work/d")));
		assert_eq!(repositories, start);
		// a second undo lists nothing twice
		repositories.put_back(removed.clone(), None);
		assert_eq!(repositories, start);
		// the one that it stood before is gone too
		repositories.remove(&folder).expect("listed");
		repositories.remove(&Folder::of("/work/d")).expect("listed");
		repositories.put_back(removed, Some(&Folder::of("/work/d")));
		assert_eq!(repositories.names(), ["a", "b", "c"]);
	}

	#[test]
	fn put_back_test_entry_that_was_listed_anew_loses_nothing_that_it_was_given_since() {
		let mut start = Repositories::sample();
		let folder = Folder::of("/code/a");
		assert_eq!(start.rename(&folder, "Mine"), Ok(()));
		assert_eq!(start.set_group(&folder, Some("Play")), Ok(()));
		let mut repositories = start.clone();
		let removed = repositories.remove(&folder).expect("listed");
		repositories.add(folder.clone());
		let mut renamed = repositories.clone();
		let before = Folder::of("/code/b");
		repositories.put_back(removed.clone(), Some(&before));
		assert_eq!(repositories, start);
		assert_eq!(renamed.rename(&folder, "Newer"), Ok(()));
		assert_eq!(renamed.set_group(&folder, Some("Work")), Ok(()));
		renamed.put_back(removed, Some(&before));
		assert_eq!(renamed.names(), ["Newer", "b", "c", "d"]);
		assert_eq!(renamed.listed()[0].group.as_deref(), Some("Work"));
	}
}
