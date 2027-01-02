use {
	super::{Folder, ListError, Repositories, Unusable, protection::Protection},
	crate::{
		command::Runner,
		git::{Repository, Stays, Still, WorkingTree},
		settings::{SettingsError, SettingsFile},
		undo,
		vcs::{Failure, Tool},
	},
	rustix::fs::{
		CWD, RenameFlags, XattrFlags, fsync, lgetxattr, lgetxattr_query, llistxattr, llistxattr_query, lsetxattr,
		renameat_with,
	},
	serde::{Deserialize, Serialize},
	std::{
		collections::{BTreeMap, BTreeSet},
		ffi::{OsStr, OsString},
		fmt::{self, Display, Formatter},
		fs::{self, DirBuilder, File, OpenOptions, Permissions},
		io::{self, ErrorKind, Read, Write},
		os::unix::{
			ffi::OsStrExt,
			fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt, symlink},
		},
		path::{Path, PathBuf},
		sync::Arc,
	},
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MoveError {
	/// the repository is not in the list, or another one is listed with the new folder
	List(ListError),
	/// the new place is not a name inside a folder
	NoName,
	/// the folder that the repository goes into can't take it
	In(Unusable),
	/// something has the name already, or the name that a copy has until it is whole, and it is left exactly
	/// as it is
	Exists,
	IntoItself,
	/// the other workspaces of a repository of jj look for it in its old folder
	UsesJj,
	Stays(Stays),
	/// the folder would not open as a repository, or git would not take a working tree of its own elsewhere
	Git(Failure),
	/// a move that began earlier has not come to its end
	Unfinished,
	/// the notes that a move keeps of its steps could not be read or written
	Journal(ErrorKind),
	NotMoved(ErrorKind),
	/// the path at which copying, comparing or clearing away stopped, as when the disk is full
	Stopped(PathBuf, ErrorKind),
	/// a socket, a pipe or a device, of which there is no copy
	NoCopyOf(PathBuf),
	/// something that has a list of who may do what with it beside its mode, which no copy of it would have
	Guarded(PathBuf),
	/// the path at which the copy is not what the original is
	Differs(PathBuf),
	/// the move stopped for the reason inside, and the copy that it had begun under this name could not be
	/// cleared away
	NotCleared(PathBuf, Box<MoveError>),
	/// the repository is at its new place, and the settings that say so could not be saved
	NotSaved(SettingsError),
	/// the settings that name the new place could not be saved, so the repository was taken back from there
	TakenBack(SettingsError),
	/// a move from the first folder to the second never came to its end, and how far it came can't be told
	/// while the folder that one of the two stands in is missing
	OutOfSight(Folder, Folder),
}

impl Display for MoveError {
	fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
		match self {
			Self::List(error) => error.fmt(formatter),
			Self::NoName => {
				formatter.write_str("The new folder needs a name and a parent folder")
			}
			Self::In(unusable) => write!(
				formatter,
				"Can't move the repository there. {unusable}"
			),
			Self::Exists => formatter.write_str(
				"Something with this name is already there, or with this name plus .gooey-partial. Gooey never moves a repository over anything",
			),
			Self::IntoItself => {
				formatter.write_str("The new folder is inside the repository itself")
			}
			Self::UsesJj => formatter.write_str(
				"Gooey can't move a repository that uses jj, because its other workspaces wouldn't find it anymore",
			),
			Self::Stays(stays) => stays.fmt(formatter),
			Self::Git(error) => error.fmt(formatter),
			Self::Unfinished => formatter.write_str(
				"Another move hasn't finished. If it was interrupted, Gooey checks what it left behind the next time it starts",
			),
			Self::Journal(kind) => write!(
				formatter,
				"Couldn't read or write the journal Gooey keeps of each move: {kind}"
			),
			Self::NotMoved(kind) => write!(
				formatter,
				"Couldn't move the repository: {kind}. It's still where it was"
			),
			Self::Stopped(path, kind) => write!(
				formatter,
				"The move stopped at \u{201c}{}\u{201d}: {kind}. The repository is still where it was",
				path.display()
			),
			Self::NoCopyOf(path) => write!(
				formatter,
				"\u{201c}{}\u{201d} is a socket, a pipe or a device, and those can't be copied to another disk. Remove it, or stop the program that uses it. The repository is still where it was",
				path.display()
			),
			Self::Guarded(path) => write!(
				formatter,
				"\u{201c}{}\u{201d} has an access control list, and Gooey can't take that to another disk. Without it the copy would be open to people it's closed to now. The repository is still where it was. Remove the list with chmod -N, or move the folder yourself",
				path.display()
			),
			Self::NotCleared(copy, refusal) => write!(
				formatter,
				"{refusal}. Couldn't remove the unfinished copy \u{201c}{}\u{201d}. Gooey tries again the next time it starts, and won't start another move until then",
				copy.display()
			),
			Self::Differs(path) => write!(
				formatter,
				"The copy of \u{201c}{}\u{201d} doesn't match the original. It may have changed while it was being copied, or the other disk can't store it as it is. The repository is still where it was",
				path.display()
			),
			Self::NotSaved(error) => write!(
				formatter,
				"The repository is in its new folder, but the list still points to the old one. {error}. Gooey checks both again the next time it starts"
			),
			Self::TakenBack(error) => write!(
				formatter,
				"Couldn't save the list with the new folder in it, so the repository is back where it was. {error}"
			),
			Self::OutOfSight(from, to) => write!(
				formatter,
				"A move of \u{201c}{from}\u{201d} to \u{201c}{to}\u{201d} was interrupted, and Gooey can't tell how far it got, because the parent folder of one of them can't be found. If it's on a disk that isn't connected, connect it. If it's gone for good, make an empty folder where it was. Gooey looks again the next time it starts"
			),
		}
	}
}

impl std::error::Error for MoveError {}

impl From<SettingsError> for MoveError {
	fn from(error: SettingsError) -> Self {
		Self::NotSaved(error)
	}
}

/// what a move leaves for me to look at
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Remains {
	/// the copy at the new place, of a move that stopped before the list named it
	Copy(Folder),
	/// what could not be removed of the old folder, or was written there after it was copied, or something else
	/// that has its name since
	Original(Folder),
	/// what stands where the repository went to is not known to be it, so where the repository is can't be told
	Unsure { from: Folder, to: Folder },
	/// nothing stands anymore where the repository arrived, and its old folder may still hold it
	Lost { from: Folder, to: Folder },
	/// linked working trees that git could not point at the new place
	Unrepaired(Failure),
	/// a copy that was never put into place, of an original that is not known to be where it was
	/// it may be all there is of the repository, so it is left as it is and the move stays unfinished
	Unplaced {
		original: Folder,
		copy: PathBuf,
		/// whether it was compared with the original before the move stopped
		whole: bool,
	},
	/// the old folder of a repository that arrived, which can't be looked at while the folder it stood in is
	/// missing
	Unseen(Folder),
	/// a linked working tree of a repository that arrived, which can't be pointed at the new place while the
	/// folder it stands in is missing, as on a disk that is not connected
	UnseenTree(PathBuf),
}

impl Display for Remains {
	fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
		match self {
			Self::Copy(folder) => write!(
				formatter,
				"A move to another disk was interrupted. The repository is still in its old folder, and the list still points there. \u{201c}{folder}\u{201d} is the copy that was made, and Gooey leaves it alone. Nothing needs it unless you've worked in it since"
			),
			Self::Original(folder) => write!(
				formatter,
				"The repository was moved, but its old folder \u{201c}{folder}\u{201d} still has something in it: files that couldn't be removed, that changed after they were copied, or that were put there since. Gooey leaves it alone. Look through it before you delete anything"
			),
			Self::Unsure { from, to } => write!(
				formatter,
				"A move of \u{201c}{from}\u{201d} to \u{201c}{to}\u{201d} was interrupted, and Gooey can't tell what's in the two folders now. It leaves both alone. Check both before you remove anything"
			),
			Self::Lost { from, to } => write!(
				formatter,
				"The repository was moved to \u{201c}{to}\u{201d}, but that folder is gone. The move was interrupted, so the old folder \u{201c}{from}\u{201d} may still have the repository, or part of it. Gooey leaves it alone. Check it, and if the repository is all there, choose Locate in the list and point it at that folder"
			),
			Self::Unrepaired(error) => write!(
				formatter,
				"The repository was moved, but Git couldn't point its linked worktrees at the new folder. {error}. Run git worktree repair in the new folder"
			),
			Self::Unplaced { original, copy, whole } => write!(
				formatter,
				"A move to another disk was interrupted, and Gooey can't be sure the repository is still in its old folder \u{201c}{original}\u{201d}. \u{201c}{}\u{201d} is {}, and Gooey leaves it alone. Bring the old folder back, or rename the copy to keep it. Until then Gooey won't start another move. It looks again the next time it starts",
				copy.display(),
				if *whole { "a copy that was complete when it was made" } else { "a copy that may not be complete" }
			),
			Self::Unseen(folder) => write!(
				formatter,
				"The repository is in its new folder, but Gooey can't check the old folder \u{201c}{folder}\u{201d}, because its parent folder can't be found. If that's on a disk that isn't connected, look at what's left there before you delete it"
			),
			Self::UnseenTree(tree) => write!(
				formatter,
				"The repository was moved, but Git couldn't point its linked worktree \u{201c}{}\u{201d} at the new folder, because the worktree's parent folder can't be found. If it's on a disk that isn't connected, connect it and run git worktree repair with this path in the repository's new folder. If the worktree is gone for good, there's nothing to do",
				tree.display()
			),
		}
	}
}

/// the steps of a move, each of which is written down before it is taken
/// they stand in the order in which a move comes to them, and a start after a kill goes by that order
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Step {
	/// one rename, which the disk does whole or not at all
	Renaming,
	/// git takes a linked working tree elsewhere itself
	MovingWorktree,
	/// a copy under a name of its own, compared with the original
	Copying,
	/// the copy gets the name of the new place
	Placing,
	/// the list and the settings name the new place
	Listing,
	/// the original goes
	Removing,
	/// git brings the repository and its linked working trees together again
	Repairing,
}

impl Step {
	const ON_ONE_DISK: [Self; 3] = [Self::Renaming, Self::Listing, Self::Repairing];
	const TO_ANOTHER_DISK: [Self; 5] = [Self::Copying, Self::Placing, Self::Listing, Self::Removing, Self::Repairing];
	const OF_A_LINKED_TREE: [Self; 3] = [Self::MovingWorktree, Self::Listing, Self::Repairing];
}

/// whether the new place is on the disk of the old one, which decides between a rename and a copy
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Disk {
	Same,
	Other,
}

/// where a repository goes from and to, each as the list names it and as git names it, which knows no links
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Route {
	from: Folder,
	to: Folder,
	real_from: PathBuf,
	real_to: PathBuf,
	/// where its linked working trees stood before anything moved, when git could still find every one of them
	/// git has them under whatever name it was given, which the notes of a move hold also where it is no text
	trees: Vec<OsString>,
	/// the folders that the list names inside the repository by another road than the repository itself, as
	/// through a link, each with where it stands once the repository has arrived
	along: Vec<(Folder, Folder)>,
	/// what the repository is known by, and what its copy is once one was made, because another folder can have
	/// either name by the time the notes are read
	/// a rename and git both keep it, so without a copy it is the original that stands at the new place
	/// the notes of an older version have neither, and then nothing is known to be the repository
	#[serde(default)]
	original: Option<u64>,
	#[serde(default)]
	copy: Option<u64>,
}

impl Route {
	/// has the list name the new place of what it has inside the repository by another road
	fn relocate_along(&self, repositories: &mut Repositories) -> Result<(), MoveError> {
		for (listed, arrived) in &self.along {
			match repositories.relocate(listed, arrived.clone()) {
				// one that went along with another one, or that was taken off the list while the move ran
				Ok(()) | Err(ListError::NotListed) => {}
				Err(refusal) => return Err(MoveError::List(refusal)),
			}
		}
		Ok(())
	}

	/// the name that a copy has until it is whole, right beside the new place and so on the same disk
	fn partial(&self) -> PathBuf {
		let mut name = OsString::from(AsRef::<Path>::as_ref(&self.to));
		name.push(".gooey-partial");
		PathBuf::from(name)
	}

	/// makes the list and everything else that is kept for the repository name the new place, in the settings
	/// as they are at that moment, because the app goes on using them for as long as the move takes
	async fn list(&self, settings: &SettingsFile) -> Result<(), MoveError> {
		let listed = settings.change(|settings| {
			let repositories = &mut settings.repositories;
			let relocated = repositories.relocate(&self.from, self.to.clone());
			relocated.map_err(MoveError::List)?;
			self.relocate_along(repositories)?;
			settings.rekey(&self.real_from, &self.real_to);
			Ok(())
		});
		listed.await
	}

	fn is_listed(settings: &SettingsFile, folder: &Folder) -> bool {
		let settings = settings.newest();
		let mut listed = settings.repositories.listed().iter();
		listed.any(|listed| listed.folder == *folder)
	}

	/// whether the list names a folder or something inside it, by whatever road
	fn is_used(settings: &SettingsFile, folder: &Path) -> bool {
		let settings = settings.newest();
		let mut listed = settings.repositories.listed().iter();
		fs::canonicalize(folder).is_ok_and(|folder| {
			listed.any(|listed| fs::canonicalize(&listed.folder).is_ok_and(|listed| listed.starts_with(&folder)))
		})
	}

	/// has git bring the repository and its linked working trees together again, each where it is now, and says
	/// which of them it could not
	async fn repair(&self, runner: &Runner) -> Vec<Remains> {
		let (from, to): (&Path, &Path) = (&self.real_from, self.to.as_ref());
		// what stood inside the folder went along with it
		let arrived = |tree: &OsString| Folder::carried(Path::new(tree), from, to).unwrap_or_else(|| PathBuf::from(tree));
		let trees = self.trees.iter().map(arrived).collect::<Vec<_>>();
		// looked for only now, because a disk can come back while a copy is made or before the next start
		let unseen = trees.iter().filter(|tree| Found::at(tree, None) == Found::OutOfSight);
		let mut remains = unseen.cloned().map(Remains::UnseenTree).collect::<Vec<_>>();
		let repaired = Repository::repair_worktrees(runner, to, &trees).await;
		remains.extend(repaired.err().map(Remains::Unrepaired));
		remains
	}

	/// what a start after a kill can tell about the folder that the repository went from
	/// a disk that has one name for two spellings still answers to the old name after a rename to the other
	/// spelling, and what answers there is the repository at its new place, which is no original to look at
	/// or to delete
	fn left(&self) -> Found {
		let respelled = fs::canonicalize(&self.real_from)
			.is_ok_and(|real| real != self.real_from && fs::canonicalize(&self.to).is_ok_and(|to| to == real));
		if respelled { Found::Gone } else { Found::at(&self.real_from, self.original) }
	}

	/// the same about the folder that the repository, or its copy, goes to
	fn arrived(&self) -> Found {
		Found::at(self.to.as_ref(), self.copy.or(self.original))
	}
}

/// what a start after a kill can tell about one end of a move
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Found {
	/// what stands there is what the notes know
	There,
	/// something has the name, and it is something else or can't be told from that
	Other,
	/// the folder that it would stand in is there, and it is not
	Gone,
	/// nothing can be told, as while its disk is not connected
	OutOfSight,
}

impl Found {
	fn at(path: &Path, known: Option<u64>) -> Self {
		match fs::symlink_metadata(path) {
			Ok(_) if known.is_some() && known == Self::known_by(path) => Self::There,
			Ok(_) => Self::Other,
			Err(error) if error.kind() == ErrorKind::NotFound && path.parent().is_some_and(Path::exists) => Self::Gone,
			Err(_) => Self::OutOfSight,
		}
	}

	/// what tells a repository from every other one that has its name before or after it: the number that the
	/// disk has for its `.git`, which a folder that was only emptied has lost as well
	fn known_by(folder: &Path) -> Option<u64> {
		let kept = fs::symlink_metadata(folder.join(".git"));
		kept.ok().map(|kept| kept.ino())
	}
}

/// the notes of the one move that is underway, in a file beside the settings: a line for every step, written
/// and on disk before the step is taken
/// the file is locked for as long as the move runs, so that a second app that starts meanwhile leaves it alone
#[derive(Debug)]
struct Journal {
	file: File,
	path: PathBuf,
}

impl Journal {
	fn beside(settings_file: &Path) -> PathBuf {
		settings_file.with_file_name("moving.journal")
	}

	fn begin(settings_file: &Path) -> Result<Self, MoveError> {
		let failed = |error: io::Error| MoveError::Journal(error.kind());
		let path = Self::beside(settings_file);
		let mut new = OpenOptions::new();
		new.append(true).create_new(true).mode(0o600);
		// a program that the app starts must not hold the lock on in its place
		new.custom_flags(undo::Journal::CLOSED_IN_CHILDREN);
		let file = new.open(&path).map_err(|error| match error.kind() {
			ErrorKind::AlreadyExists => MoveError::Unfinished,
			kind => MoveError::Journal(kind),
		})?;
		file.try_lock().map_err(|_| MoveError::Unfinished)?;
		// the new name is only safe once the folder that holds it is on disk too
		if let Some(folder) = path.parent() {
			File::open(folder).and_then(|folder| folder.sync_all()).map_err(failed)?;
		}
		Ok(Self { file, path })
	}

	/// the notes of a move that never came to its end, and nothing where there are none or where that move
	/// still runs
	fn resume(settings_file: &Path) -> Result<Option<Self>, MoveError> {
		let path = Self::beside(settings_file);
		let mut notes = OpenOptions::new();
		// kept out of started programs as above, for a start that could not finish what it found and looks again
		notes.read(true).custom_flags(undo::Journal::CLOSED_IN_CHILDREN);
		match notes.open(&path) {
			Ok(file) => Ok(file.try_lock().is_ok().then_some(Self { file, path })),
			Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
			Err(error) => Err(MoveError::Journal(error.kind())),
		}
	}

	fn write(&mut self, step: Step, route: &Route) -> Result<(), MoveError> {
		let failed = |error: io::Error| MoveError::Journal(error.kind());
		let mut line = serde_json::to_vec(&(step, route)).map_err(|error| failed(error.into()))?;
		line.push(b'\n');
		self.file.write_all(&line).map_err(failed)?;
		self.file.sync_all().map_err(failed)
	}

	/// the last step that was written down whole
	/// a line that a kill cut short is of a step that was never taken, and counts for nothing
	fn last(&self) -> Result<Option<(Step, Route)>, MoveError> {
		let notes = fs::read(&self.path).map_err(|error| MoveError::Journal(error.kind()))?;
		let mut lines = notes.split(|byte| *byte == b'\n').rev();
		Ok(lines.find_map(|line| serde_json::from_slice(line).ok()))
	}

	fn end(&self) -> Result<(), MoveError> {
		fs::remove_file(&self.path).map_err(|error| MoveError::Journal(error.kind()))
	}
}

/// a folder with everything in it, as a move to another disk copies, compares and removes it
struct Tree;

impl Tree {
	/// as much of two files as is compared at once
	const CHUNK: u64 = 1 << 20;
	/// what the system itself writes on whatever an app makes, to know which app it was
	/// nobody else can set it, so it is never a part of what a copy has from its original
	const PROVENANCE: &'static [u8] = b"com.apple.provenance";
	/// the mark of a download, which the system words anew when it copies a file to another disk
	const QUARANTINE: &'static str = "com.apple.quarantine";

	fn stopped(path: &Path) -> impl Fn(io::Error) -> MoveError {
		move |error| MoveError::Stopped(path.to_path_buf(), error.kind())
	}

	fn is_there(path: &Path) -> bool {
		fs::symlink_metadata(path).is_ok()
	}

	/// one rename that fails where anything has the new name, instead of taking its place
	fn rename(from: &Path, to: &Path) -> Result<(), MoveError> {
		let renamed = renameat_with(CWD, from, CWD, to, RenameFlags::NOREPLACE);
		renamed.map_err(|refusal| match io::Error::from(refusal).kind() {
			ErrorKind::AlreadyExists => MoveError::Exists,
			kind => MoveError::NotMoved(kind),
		})
	}

	/// makes a copy of a folder under a name that nothing has, and takes it away again unless it came out as the
	/// original is
	fn duplicate(from: &Path, to: &Path) -> Result<(), MoveError> {
		Self::unguarded(from)?;
		// made first and by this alone, so that what is cleared away below was never there before
		let mut new = DirBuilder::new();
		new.mode(0o700).create(to).map_err(Self::stopped(to))?;
		let copied = Self::fill(from, to).and_then(|()| match Self::differing(from, to)? {
			Some(path) => Err(MoveError::Differs(path)),
			None => Ok(()),
		});
		copied.map_err(|refusal| Self::give_up(to, refusal))
	}

	/// refuses what has a list of who may do what with it, because its copy would come out without the list,
	/// and open to everybody whom only the list keeps out
	fn unguarded(path: &Path) -> Result<(), MoveError> {
		match Protection::has_access_list(path) {
			Ok(false) => Ok(()),
			Ok(true) => Err(MoveError::Guarded(path.to_path_buf())),
			Err(refusal) => Err(Self::stopped(path)(refusal)),
		}
	}

	/// takes away a copy that this app made, with everything in it
	/// a folder that is closed to writing and a file that is locked arrived so from the original, and each is
	/// opened before it goes
	fn clear(copy: &Path) -> Result<(), MoveError> {
		let stopped = Self::stopped(copy);
		let is_folder = fs::symlink_metadata(copy).map_err(&stopped)?.is_dir();
		// what is still locked or closed after this fails to go below, and that failure names it
		Protection::unlock(copy).ok();
		if is_folder {
			fs::set_permissions(copy, Permissions::from_mode(0o700)).ok();
			for name in Self::names(copy)? {
				Self::clear(&copy.join(name))?;
			}
			fs::remove_dir(copy).map_err(stopped)
		} else {
			fs::remove_file(copy).map_err(stopped)
		}
	}

	/// clears away the copy of a move that stopped, and gives back why it stopped
	/// a copy that would not go is said with it, so that the notes of the move stay for a start that tries again
	fn give_up(copy: &Path, refusal: MoveError) -> MoveError {
		match Self::clear(copy) {
			Ok(()) => refusal,
			Err(_) => MoveError::NotCleared(copy.to_path_buf(), Box::new(refusal)),
		}
	}

	/// whether a lock of git on an index stands anywhere in what git keeps below a folder: for a repository, for
	/// one of its submodules or linked trees, or for a repository of its own inside
	fn holds_a_lock(folder: &Path, kept: bool) -> Result<bool, MoveError> {
		for name in Self::names(folder)? {
			let path = folder.join(&name);
			let kept = kept || name == ".git";
			let found = fs::symlink_metadata(&path).map_err(Self::stopped(&path))?;
			if kept && name == "index.lock" || found.is_dir() && Self::holds_a_lock(&path, kept)? {
				return Ok(true);
			}
		}
		Ok(false)
	}

	/// copies what a folder holds into a folder that is there, which gets the mode of the first only at the end,
	/// because a folder that nothing can be written to could not be filled
	fn fill(from: &Path, to: &Path) -> Result<(), MoveError> {
		for name in Self::names(from)? {
			Self::copy(&from.join(&name), &to.join(&name))?;
		}
		let original = fs::symlink_metadata(from).map_err(Self::stopped(from))?;
		Self::label(from, to)?;
		fs::set_permissions(to, original.permissions()).map_err(Self::stopped(to))?;
		Self::settle(to)
	}

	/// what the disk keeps for a file, a folder or a link beside its content, under names of their own, such as
	/// the tags of the finder
	fn attributes(path: &Path) -> Result<BTreeMap<OsString, Vec<u8>>, MoveError> {
		let stopped = |refusal| Self::stopped(path)(io::Error::from(refusal));
		let mut names = vec![0; llistxattr_query(path).map_err(stopped)?];
		let listed = llistxattr(path, &mut names[..]).map_err(stopped)?;
		names.truncate(listed);
		let names = names.split(|byte| *byte == 0);
		let mut attributes = BTreeMap::new();
		for name in names.filter(|name| !name.is_empty() && *name != Self::PROVENANCE) {
			let name = OsStr::from_bytes(name);
			let mut value = vec![0; lgetxattr_query(path, name).map_err(stopped)?];
			let read = lgetxattr(path, name, &mut value[..]).map_err(stopped)?;
			value.truncate(read);
			attributes.insert(name.to_os_string(), value);
		}
		Ok(attributes)
	}

	/// hands the attributes of a folder or a link on to its copy, which the system does by itself only for a file
	fn label(from: &Path, to: &Path) -> Result<(), MoveError> {
		for (name, value) in Self::attributes(from)? {
			let set = lsetxattr(to, name.as_os_str(), &value, XattrFlags::empty());
			set.map_err(|refusal| Self::stopped(to)(io::Error::from(refusal)))?;
		}
		Ok(())
	}

	/// has the system hand a file or a folder to its disk, which a copy alone leaves for some later time
	fn settle(path: &Path) -> Result<(), MoveError> {
		let opened = File::open(path).map_err(Self::stopped(path))?;
		let handed = fsync(&opened).map_err(io::Error::from);
		handed.map_err(Self::stopped(path))
	}

	/// has the disk itself write down all that was handed to it, with the names in this folder, because only that
	/// outlasts a power cut or a pulled cable
	fn flush(folder: &Path) -> Result<(), MoveError> {
		let opened = File::open(folder).map_err(Self::stopped(folder))?;
		opened.sync_all().map_err(Self::stopped(folder))
	}

	fn copy(from: &Path, to: &Path) -> Result<(), MoveError> {
		let stopped = Self::stopped(from);
		let kind = fs::symlink_metadata(from).map_err(&stopped)?.file_type();
		Self::unguarded(from)?;
		if kind.is_symlink() {
			// a link is copied as the words it holds, wherever they lead
			let target = fs::read_link(from).map_err(&stopped)?;
			symlink(target, to).map_err(Self::stopped(to))?;
			Self::label(from, to)
		} else if kind.is_file() {
			// the system's own copy, which takes along the mode, the times and what else the disk keeps for a file
			fs::copy(from, to).map_err(stopped)?;
			Self::settle(to)
		} else if kind.is_dir() {
			let mut new = DirBuilder::new();
			new.mode(0o700).create(to).map_err(Self::stopped(to))?;
			Self::fill(from, to)
		} else {
			Err(MoveError::NoCopyOf(from.to_path_buf()))
		}
	}

	fn names(folder: &Path) -> Result<BTreeSet<OsString>, MoveError> {
		let stopped = Self::stopped(folder);
		let entries = fs::read_dir(folder).map_err(&stopped)?;
		let names = entries.map(|entry| entry.map(|entry| entry.file_name()));
		names.collect::<io::Result<_>>().map_err(stopped)
	}

	/// whether a copy is what the original is in everything but what it holds
	/// the mark of a download goes along and is not compared, or nothing that was downloaded could ever move
	fn is_alike(original: &Path, copy: &Path) -> Result<bool, MoveError> {
		// a list that the original got since is in no copy
		Self::unguarded(original)?;
		let one = fs::symlink_metadata(original).map_err(Self::stopped(original))?;
		let other = fs::symlink_metadata(copy).map_err(Self::stopped(copy))?;
		let labels = |path: &Path| {
			Self::attributes(path).map(|mut labels| {
				labels.remove(OsStr::new(Self::QUARANTINE));
				labels
			})
		};
		Ok(
			one.file_type() == other.file_type()
			// the mode of a link means nothing
			&& (one.is_symlink() || one.mode() == other.mode())
			&& labels(original)? == labels(copy)?,
		)
	}

	/// the first path at which a copy is not what the original is: another kind of thing, another mode, other
	/// attributes, other content, or a name that only one of the two has
	fn differing(original: &Path, copy: &Path) -> Result<Option<PathBuf>, MoveError> {
		let one = fs::symlink_metadata(original).map_err(Self::stopped(original))?;
		let same = if !Self::is_alike(original, copy)? {
			false
		} else if one.is_symlink() {
			let leads_to = |link: &Path| fs::read_link(link).map_err(Self::stopped(link));
			// two paths count as equal where only a slash or a dot differs, and here every letter counts
			leads_to(original)?.as_os_str() == leads_to(copy)?.as_os_str()
		} else if one.is_dir() {
			let (names, copied) = (Self::names(original)?, Self::names(copy)?);
			if let Some(name) = names.symmetric_difference(&copied).next() {
				return Ok(Some(original.join(name)));
			}
			for name in names {
				let inside = Self::differing(&original.join(&name), &copy.join(&name))?;
				if inside.is_some() {
					return Ok(inside);
				}
			}
			true
		} else {
			Self::hold_the_same(original, copy)?
		};
		Ok((!same).then(|| original.to_path_buf()))
	}

	fn hold_the_same(original: &Path, copy: &Path) -> Result<bool, MoveError> {
		let open = |file: &Path| File::open(file).map_err(Self::stopped(file));
		let (one, other) = (open(original)?, open(copy)?);
		let (mut left, mut right) = (Vec::new(), Vec::new());
		loop {
			left.clear();
			right.clear();
			let read = (&one).take(Self::CHUNK).read_to_end(&mut left);
			read.map_err(Self::stopped(original))?;
			let read = (&other).take(Self::CHUNK).read_to_end(&mut right);
			read.map_err(Self::stopped(copy))?;
			if left != right {
				return Ok(false);
			}
			if left.is_empty() {
				return Ok(true);
			}
		}
	}

	/// takes away of the original what the copy holds exactly so, name by name
	/// what was written to the original after the two were compared is in no copy, and stays
	fn remove_copied(original: &Path, copy: &Path) {
		// a link that came to stand where a folder was is never followed to what it leads to
		let is_folder = |path: &Path| fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_dir());
		// every write and every other file under the name moves the time of the last change, which no program can
		// set back
		let state = |path: &Path| {
			let metadata = fs::symlink_metadata(path).ok()?;
			Some((metadata.ino(), metadata.ctime(), metadata.ctime_nsec()))
		};
		if is_folder(original) && is_folder(copy) {
			for name in Self::names(copy).unwrap_or_default() {
				Self::remove_copied(&original.join(&name), &copy.join(&name));
			}
			// one that was closed or tagged after it was copied stays, because the copy knows nothing of that
			if matches!(Self::is_alike(original, copy), Ok(true)) {
				// this fails for a folder that still holds something, which is how such a folder stays
				fs::remove_dir(original).ok();
			}
		} else {
			// what is saved while the two are compared was not compared, and a large file takes seconds
			let compared = state(original);
			if matches!(Self::differing(original, copy), Ok(None)) && state(original) == compared {
				fs::remove_file(original).ok();
			}
		}
	}
}

/// a repository that is about to go to another folder
/// taking it back is a second move the other way, with every check of a move
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Move {
	/// the folder it is listed with
	pub from: Folder,
	/// the folder it becomes, which must not be there yet
	pub to: Folder,
}

impl Move {
	/// moves the repository in one step and makes the list name its new place, where its name, its group and
	/// what else is kept for it stay
	/// nothing at the new place is ever replaced, and whatever fails on the way, the folder that the list names
	/// is a whole repository
	pub async fn carry_out(&self, runner: &Arc<Runner>, settings: &SettingsFile) -> Result<Vec<Remains>, MoveError> {
		match self.carry_out_on(Disk::Same, runner, settings).await {
			// one rename can't lead from one disk to another, so the repository goes there as a copy
			Err(MoveError::NotMoved(ErrorKind::CrossesDevices)) => self.carry_out_on(Disk::Other, runner, settings).await,
			moved => moved,
		}
	}

	async fn carry_out_on(
		&self,
		disk: Disk,
		runner: &Arc<Runner>,
		settings: &SettingsFile,
	) -> Result<Vec<Remains>, MoveError> {
		let mut underway = self.begin(runner, settings).await?;
		let steps: &[Step] = match (underway.still.kind, disk) {
			// git takes a folder that is there for one to move into, and only the tree itself under another
			// spelling of its name was let through to here, which every path that git keeps still leads to
			(WorkingTree::Linked, _) if Tree::is_there(self.to.as_ref()) => &Step::ON_ONE_DISK,
			(WorkingTree::Linked, _) => &Step::OF_A_LINKED_TREE,
			(WorkingTree::Main, Disk::Same) => &Step::ON_ONE_DISK,
			(WorkingTree::Main, Disk::Other) => &Step::TO_ANOTHER_DISK,
		};
		underway.walk(steps).await?;
		// notes that can't be removed are read at the next start, which finds the move done
		underway.journal.end().ok();
		Ok(underway.remains)
	}

	/// checks everything that can be checked before anything moves, holds the working tree still and opens
	/// the journal
	async fn begin<'app>(
		&self,
		runner: &'app Arc<Runner>,
		settings: &'app SettingsFile,
	) -> Result<Underway<'app>, MoveError> {
		let (from, to): (&Path, &Path) = (self.from.as_ref(), self.to.as_ref());
		let now = settings.newest();
		let (mut listed, allowed) = (now.repositories, now.allowed);
		// what is listed inside the folder goes along, and a repository of its own among it has to be at rest
		// as well
		let goes_along = |folder: &&Folder| **folder != self.from && folder.carried_along(&self.from, &self.to).is_some();
		let folders = listed.listed().iter().map(|listed| listed.folder.clone());
		let folders = folders.collect::<Vec<_>>();
		let inside = folders.iter().filter(goes_along);
		let inside = inside.map(|folder| PathBuf::from(AsRef::<Path>::as_ref(folder)));
		let inside = inside.collect::<Vec<_>>();
		// the list is asked the way it is asked after the move, on a list that is thrown away
		let relocated = listed.relocate(&self.from, self.to.clone());
		relocated.map_err(MoveError::List)?;
		let (Some(parent), Some(name)) = (to.parent(), to.file_name()) else {
			return Err(MoveError::NoName);
		};
		// a folder that is missing is said to be missing, and never made anew
		let into = Folder::written(parent, Path::new("")).ok_or(MoveError::NoName)?;
		into.usable().map_err(MoveError::In)?;
		let not_moved = |error: io::Error| MoveError::NotMoved(error.kind());
		let real_from = fs::canonicalize(from).map_err(not_moved)?;
		let real_to = fs::canonicalize(parent).map_err(not_moved)?.join(name);
		// one that the list names inside by another road than the repository, as through a link, is found by
		// where it really stands, goes along as well and has to be at rest like the others
		let by_another_road = |folder: &Folder| {
			let real = fs::canonicalize(folder).ok()?;
			let arrived = Folder::carried(&real, &real_from, &real_to)?;
			let known = real == real_from || folder.carried_along(&self.from, &self.to).is_some();
			let arrived = Folder::written(&arrived, Path::new("")).filter(|_| !known)?;
			Some(((folder.clone(), arrived), real))
		};
		let found = folders.iter().filter_map(by_another_road);
		let (along, real) = found.unzip::<_, _, Vec<_>, Vec<_>>();
		let inside = [inside, real].concat();
		let route = Route {
			from: self.from.clone(),
			to: self.to.clone(),
			original: Found::known_by(&real_from),
			copy: None,
			real_from,
			real_to,
			trees: Vec::new(),
			along,
		};
		route.relocate_along(&mut listed)?;
		let own = fs::symlink_metadata(&route.real_from).map_err(not_moved)?;
		// the repository itself under another spelling of its name, on a disk that has one name for both, is not
		// in its own way
		let is_free = fs::symlink_metadata(to)
			.ok()
			.is_none_or(|there| (there.dev(), there.ino()) == (own.dev(), own.ino()) && route.real_to != route.real_from);
		if !is_free || Tree::is_there(&route.partial()) {
			return Err(MoveError::Exists);
		}
		if route.real_to.starts_with(&route.real_from) {
			return Err(MoveError::IntoItself);
		}
		if Tool::has_jj(&route.real_from).await || Tool::of(from).await == Some(Tool::Jj) {
			return Err(MoveError::UsesJj);
		}
		let opened = Repository::open(from, Arc::clone(runner), &allowed).await;
		let repository = opened.map_err(MoveError::Git)?;
		// a folder inside a repository is a part of it, and would leave a hole
		if repository.folder() != route.real_from {
			return Err(MoveError::Stays(Stays::KeptElsewhere));
		}
		let still = repository.stand_still(inside).await;
		let still = still.map_err(MoveError::Stays)?;
		// asked before anything moves, because git looks for a tree whose path it keeps as the way there from
		// the repository, and that way leads nowhere from the new place
		let listed = repository.worktrees().await.map_err(MoveError::Git)?;
		// the first is the one the repository was made with
		let linked = listed.into_iter().skip(1);
		let linked = linked.map(|tree| tree.path.into_os_string());
		// a repository that goes elsewhere is lost to every linked tree, also to one that can't be found now and
		// comes back with its disk, while a linked tree that goes elsewhere only takes along what is inside it
		let sought = |tree: &OsString| still.kind == WorkingTree::Main || Tree::is_there(Path::new(tree));
		let route = Route { trees: linked.filter(sought).collect(), ..route };
		Ok(Underway {
			journal: Journal::begin(settings.path())?,
			route,
			still,
			taken: None,
			runner,
			settings,
			remains: Vec::new(),
		})
	}

	/// looks at what a move left that never came to its end, as after a kill, and brings the list and the disk
	/// back together
	/// the one thing it removes is a copy that was never put into place and that the list does not name, while its
	/// original is known to stand
	/// everything else it only says, and what it can't see it leaves with its notes for the next start
	pub async fn recover(runner: &Runner, settings: &SettingsFile) -> Result<Vec<Remains>, MoveError> {
		let Some(journal) = Journal::resume(settings.path())? else {
			return Ok(Vec::new());
		};
		let mut remains = Vec::new();
		if let Some((step, route)) = journal.last()? {
			let partial = route.partial();
			let (original, new) = (route.left(), route.arrived());
			// neither a repository that arrived there nor a copy that did not is taken for missing while the
			// place only can't be seen
			if new == Found::OutOfSight {
				return Err(MoveError::OutOfSight(route.from, route.to));
			}
			// only a copy that was not put into place has this name, or one that was being taken back from there
			// because the list could not be made to follow, and then nothing stands at the new place
			let unplaced = Tree::is_there(&partial)
				&& match step {
					Step::Copying | Step::Placing => true,
					Step::Listing => new == Found::Gone,
					_ => false,
				};
			if unplaced && original != Found::There {
				// with its original away, as on a disk that failed, the copy may be all there is, whatever has the
				// name of the original by now
				return Ok(vec![Remains::Unplaced { original: route.from, copy: partial, whole: step == Step::Placing }]);
			}
			let (from, to) = (route.from.clone(), route.to.clone());
			if unplaced && Route::is_used(settings, &partial) {
				// i went on with the copy while the original was away, so it is the repository now
				if Route::is_listed(settings, &from) {
					remains.extend(Folder::try_from(partial).ok().map(Remains::Copy));
				} else {
					remains.push(Remains::Original(from.clone()));
				}
			} else if unplaced {
				// a copy can be as large as the repository, and the app is starting meanwhile
				smol::unblock(move || Tree::clear(&partial)).await?;
			}
			// something stands at the new place that can be the repository, or a whole copy of it
			let arrived = step != Step::Copying && !unplaced && new != Found::Gone;
			// the list follows a repository that is nowhere else anymore
			let follows = new == Found::There && matches!(original, Found::Gone | Found::Other);
			if arrived && follows && Route::is_listed(settings, &from) {
				route.list(settings).await?;
			}
			if arrived && Route::is_listed(settings, &from) {
				match original {
					// the list is not taken off a repository that may only be away for now, with work in it
					// that no copy has
					Found::OutOfSight => return Err(MoveError::OutOfSight(from, to)),
					// without a copy it never left, or was taken back, and what has the new name is not of the move
					Found::There if route.copy.is_none() => {}
					Found::There if new == Found::There => remains.push(Remains::Copy(to)),
					_ => remains.push(Remains::Unsure { from, to }),
				}
			} else if arrived && Route::is_listed(settings, &to) {
				if new == Found::There {
					match original {
						Found::Gone => {}
						Found::OutOfSight => remains.push(Remains::Unseen(from)),
						_ => remains.push(Remains::Original(from)),
					}
					remains.extend(route.repair(runner).await);
				} else {
					// git would point my linked trees at whatever repository stands there
					remains.push(Remains::Unsure { from, to });
				}
			} else if new == Found::Gone && original != Found::Gone && Route::is_listed(settings, &to) {
				remains.push(Remains::Lost { from, to });
			}
		}
		journal.end()?;
		Ok(remains)
	}
}

/// a move that has begun: everything was checked, the working tree is held still and the journal is open
struct Underway<'app> {
	route: Route,
	still: Still,
	journal: Journal,
	/// the step that was taken last, which is the one to take back where the list can't be made to follow
	taken: Option<Step>,
	runner: &'app Arc<Runner>,
	settings: &'app SettingsFile,
	remains: Vec<Remains>,
}

impl Underway<'_> {
	/// takes some steps in their order, each one written down before it starts, so that a start after a kill
	/// knows how far the move came
	async fn walk(&mut self, steps: &[Step]) -> Result<(), MoveError> {
		for step in steps {
			// a step that can't be written down is not taken
			let taken = match self.journal.write(*step, &self.route) {
				Ok(()) => self.take(*step).await,
				// and the copy that it was about goes, because nobody would know of it
				Err(unwritten) if *step == Step::Placing => {
					let partial = self.route.partial();
					Err(smol::unblock(move || Tree::give_up(&partial, unwritten)).await)
				}
				unwritten => unwritten,
			};
			let Err(refusal) = taken else {
				self.taken = Some(*step);
				continue;
			};
			// a list that can't be made to name the new place must not be left naming a folder that is gone
			let refusal = if *step == Step::Listing {
				// where that fails the notes stay, and the next start brings the list and the disk together
				self.go_back(refusal).await?
			} else {
				refusal
			};
			// up to there a step that fails leaves the repository where it was, with nothing to pick up later
			// unless a copy of it still stands, which the next start clears away
			if *step <= Step::Listing && !matches!(refusal, MoveError::NotCleared(..)) {
				self.journal.end().ok();
			}
			return Err(refusal);
		}
		Ok(())
	}

	/// takes back the step that brought the repository to its new place, or a copy of it, and says why the move
	/// ended there
	/// where the step can't be taken back, the refusal is the one that the move stopped with
	async fn go_back(&self, refusal: MoveError) -> Result<MoveError, MoveError> {
		let (from, to) = (self.route.real_from.clone(), PathBuf::from(self.route.to.as_ref()));
		let partial = self.route.partial();
		let back = match self.taken {
			Some(Step::Renaming) => Tree::rename(&to, &from),
			Some(Step::MovingWorktree) => {
				let moved = Repository::move_worktree(self.runner, &to, &from).await;
				moved.map_err(MoveError::Git)
			}
			// the copy that this move made and put there an instant ago, beside an original that is whole
			// it first gets back the name of a copy that is not in place, so that a start after a kill clears
			// away what is left of it instead of taking that for a whole copy
			Some(Step::Placing) => Tree::rename(&to, &partial),
			_ => Ok(()),
		};
		if back.is_err() {
			return Err(refusal);
		}
		let refusal = match refusal {
			MoveError::NotSaved(error) => MoveError::TakenBack(error),
			refusal => refusal,
		};
		if self.taken == Some(Step::Placing) {
			// a copy that would not go is no repository at its new place, and is not called one
			Ok(smol::unblock(move || Tree::give_up(&partial, refusal)).await)
		} else {
			Ok(refusal)
		}
	}

	async fn take(&mut self, step: Step) -> Result<(), MoveError> {
		let (from, to) = (self.route.real_from.clone(), PathBuf::from(self.route.to.as_ref()));
		let partial = self.route.partial();
		match step {
			Step::Renaming => Tree::rename(&from, &to),
			Step::MovingWorktree => {
				let moved = Repository::move_worktree(self.runner, &from, &to).await;
				// git can fail at what it writes down after the tree is there, which the repair does anew
				moved.or_else(|refusal| match self.route.arrived() {
					Found::There => Ok(()),
					_ => Err(MoveError::Git(refusal)),
				})
			}
			Step::Copying => {
				let copy = smol::unblock(move || {
					Tree::duplicate(&from, &partial)?;
					// git may have set to work on the original after it was looked at, in the repository, in a
					// submodule or in a linked tree, and its lock must not arrive at the new place as a file that
					// nobody would ever take away
					let unlocked = Tree::holds_a_lock(&partial, false)
						.and_then(|locked| if locked { Err(MoveError::Stays(Stays::IndexLocked)) } else { Ok(()) });
					unlocked.map(|()| Found::known_by(&partial)).map_err(|refusal| Tree::give_up(&partial, refusal))
				});
				self.route.copy = copy.await?;
				Ok(())
			}
			Step::Placing => {
				smol::unblock(move || {
					let placed = Tree::rename(&partial, &to).and_then(|()| {
						// the original goes only for a copy that is on the disk itself under its new name
						let folder = to.parent().ok_or(MoveError::NoName);
						folder.and_then(Tree::flush).inspect_err(|_| {
							Tree::rename(&to, &partial).ok();
						})
					});
					// a copy that could not be given back its unfinished name is not found there, and the notes that
					// stay for it make the next start say where it stands
					placed.map_err(|refusal| Tree::give_up(&partial, refusal))
				})
				.await
			}
			Step::Listing => self.route.list(self.settings).await,
			Step::Removing => {
				let left = smol::unblock(move || {
					Tree::remove_copied(&from, &to);
					Tree::is_there(&from)
				});
				if left.await {
					let original = Remains::Original(self.route.from.clone());
					self.remains.push(original);
				}
				Ok(())
			}
			Step::Repairing => {
				self.remains.extend(self.route.repair(self.runner).await);
				Ok(())
			}
		}
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{Disk, Journal, Move, MoveError, Protection, Remains, Step, Tree},
		crate::{
			command::{Effect, Invocation},
			git::{Action, Allowed, AtStake, Done, NamedProgram, NewWorktree, Repository, Stays, TreeBranch, Upto},
			repository::{Folder, ListError, Listed, Unusable},
			sandbox::{Sandbox, Snapshot},
			settings::{Settings, SettingsError, SettingsFile},
			undo,
			vcs::Failure,
		},
		rustix::{
			fs::{XattrFlags, lsetxattr},
			io::Errno,
		},
		std::{
			collections::BTreeMap,
			ffi::{OsStr, OsString},
			fs::{self, File, Permissions},
			hash::{DefaultHasher, Hasher},
			io::ErrorKind,
			os::unix::{
				ffi::OsStrExt,
				fs::{FileExt, MetadataExt, PermissionsExt, symlink},
				net::UnixListener,
			},
			path::{Path, PathBuf},
			sync::Arc,
			thread,
		},
	};

	impl Sandbox {
		const BOTH_WAYS: [Disk; 2] = [Disk::Same, Disk::Other];

		fn settings_file(&self) -> PathBuf {
			self.root().join("support/settings.json")
		}

		/// settings on disk that list some repositories, as the app has them when a move starts
		fn listing(&self, folders: &[&Path]) -> Settings {
			let mut settings = Settings::default();
			for folder in folders {
				settings.repositories.add(Folder::of(folder));
			}
			settings.save(&self.settings_file()).expect("saved");
			settings
		}

		/// the settings as the running app holds them, which can be ahead of the ones on disk
		fn held(&self, settings: &Settings) -> SettingsFile {
			let file = SettingsFile::open(self.settings_file()).expect("settings that load");
			file.edit(|held| *held = settings.clone());
			file
		}

		/// moves a repository the way the app does, or as if the new place were on another disk, and on a stack
		/// of half the size that the threads behind the interface have
		fn moved(&self, disk: Disk, from: &Path, to: &Path, settings: &mut Settings) -> Result<Vec<Remains>, MoveError> {
			let moving = Move { from: Folder::of(from), to: Folder::of(to) };
			let shared = self.held(settings);
			let run = || {
				smol::block_on(async {
					match disk {
						Disk::Same => moving.carry_out(self.runner(), &shared).await,
						Disk::Other => {
							let runner = self.runner();
							moving.carry_out_on(disk, runner, &shared).await
						}
					}
				})
			};
			let moved = thread::scope(|scope| {
				let small = thread::Builder::new().stack_size(256 * 1024);
				let running = small.spawn_scoped(scope, run);
				running.expect("a thread").join().expect("no panic")
			});
			*settings = shared.newest();
			moved
		}

		/// a move in which the app is killed: after some steps were taken, and after the next one was written
		/// down and not begun, if one is given
		fn killed(
			&self,
			(from, to): (&Path, &Path),
			settings: &mut Settings,
			taken: &[Step],
			written: Option<Step>,
		) -> Result<(), MoveError> {
			let moving = Move { from: Folder::of(from), to: Folder::of(to) };
			let shared = self.held(settings);
			let killed = smol::block_on(async {
				let mut underway = moving.begin(self.runner(), &shared).await?;
				underway.walk(taken).await?;
				if let Some(step) = written {
					underway.journal.write(step, &underway.route)?;
				}
				Ok(())
			});
			*settings = shared.newest();
			killed
		}

		/// what the app does when it starts: it reads its settings and looks at what a move left
		fn restarted(&self) -> (Settings, Result<Vec<Remains>, MoveError>) {
			let settings = SettingsFile::open(self.settings_file()).expect("settings that load");
			let found = smol::block_on(Move::recover(self.runner(), &settings));
			(settings.newest(), found)
		}

		/// the folder that the settings on disk name for the one repository they list
		fn listed_on_disk(&self) -> PathBuf {
			let settings = Settings::load(&self.settings_file()).expect("settings that load");
			let [listed] = settings.repositories.listed() else { panic!("one repository: {settings:?}") };
			PathBuf::from(AsRef::<Path>::as_ref(&listed.folder))
		}

		/// every name below a folder with what stands there: the mode, the length and a sum of the bytes of a
		/// file, the words of a link, the mode of a folder
		/// what a move makes in a repository for the lock of the app is left out: the lock, and the two folders
		/// around it, whose other content is looked at like everything else
		fn manifest(folder: &Path) -> BTreeMap<PathBuf, (u32, u64, u64)> {
			let mut all = BTreeMap::new();
			let mut folders = vec![folder.to_path_buf()];
			while let Some(inside) = folders.pop() {
				for entry in fs::read_dir(&inside).expect("a readable folder") {
					let path = entry.expect("a readable entry").path();
					if path.ends_with("gooey/lock") {
						continue;
					}
					let metadata = path.symlink_metadata().expect("something that is there");
					let (mode, held) = if metadata.is_symlink() {
						let target = path.read_link().expect("a readable link");
						(0, target.into_os_string().into_encoded_bytes())
					} else if metadata.is_dir() {
						folders.push(path.clone());
						if path.ends_with("gooey") || path.ends_with("gooey/undo") {
							continue;
						}
						(metadata.mode(), Vec::new())
					} else {
						(metadata.mode(), fs::read(&path).expect("a readable file"))
					};
					let mut sum = DefaultHasher::new();
					sum.write(&held);
					let name = path.strip_prefix(folder).expect("inside the folder");
					all.insert(name.to_path_buf(), (mode, held.len() as u64, sum.finish()));
				}
			}
			all
		}

		/// a repository that holds one of everything a move could lose or bend: commits, a second branch, a
		/// stash, staged and unstaged changes, files that git doesn't track or ignores, names of every kind,
		/// modes, links, folders that are empty or deep, a large file, hooks that say when they ran, and the
		/// address of a remote with a password in it
		fn rich(&self, name: &str) -> PathBuf {
			let folder = self.with_other_branch(name);
			let write = |name: &str, content: &[u8]| {
				fs::write(folder.join(name), content).expect("written");
			};
			write("file", b"put aside\n");
			self.git(&folder, &["stash", "push", "--quiet"]);
			write("staged", b"staged\r\n");
			self.git(&folder, &["add", "staged"]);
			write("file", b"changed, without a line feed");
			Self::ignoring(&folder, "ignored\n");
			write("ignored", b"TOKEN=only here\n");
			write("empty", b"");
			write("binary", &[0, 159, 146, 150, 255, 0]);
			write("large", &vec![7; Tree::CHUNK as usize * 2 + 1]);
			for name in [
				" space at both ends ",
				"-rf",
				"--force",
				"line\nfeed",
				"\u{fc}n\u{ef} c\u{f6}d\u{e9}",
				"cafe\u{301}",
				".hidden",
			] {
				write(name, name.as_bytes());
			}
			// a name that is no text, on a disk that takes one
			fs::write(folder.join(OsStr::from_bytes(b"not text \xff")), "8").ok();
			for (name, mode) in [("run", 0o755), ("mine", 0o600), ("read only", 0o444)] {
				write(name, b"#!/bin/sh\n");
				fs::set_permissions(folder.join(name), Permissions::from_mode(mode)).expect("a mode that can be set");
			}
			let deep = (0..60).fold(folder.join("deep"), |deep, level| deep.join(level.to_string()));
			for inside in [Path::new("empty folder"), Path::new("folder"), &deep] {
				fs::create_dir_all(folder.join(inside)).expect("new folders");
			}
			fs::write(deep.join("at the bottom"), "9").expect("written");
			write("folder/inside", b"inside\n");
			// what the app keeps to undo things, and work of mine under the same name
			for inside in [".git/gooey/undo", "gooey"] {
				fs::create_dir_all(folder.join(inside)).expect("new folders");
			}
			write(".git/gooey/undo/saved", b"what an undo needs\n");
			write("gooey/work", b"work\n");
			self.git(&folder, &["update-ref", "refs/gooey/saved", "HEAD"]);
			fs::set_permissions(folder.join("folder"), Permissions::from_mode(0o710)).expect("a mode that can be set");
			for (link, target) in [
				("link to a file", Path::new("file")),
				("link to a folder", Path::new("deep")),
				("link to itself", Path::new("link to itself")),
				("link to nothing", &self.root().join("nowhere")),
			] {
				symlink(target, folder.join(link)).expect("linked");
			}
			for hook in ["pre-commit", "post-checkout", "post-index-change", "reference-transaction"] {
				let ran = self.root().join("a hook ran");
				Self::with_hook(&folder, hook, &format!("touch '{}'", ran.display()));
			}
			let config = folder.join(".git/config");
			let mut settings = fs::read(&config).expect("readable");
			settings.extend_from_slice(b"[remote \"origin\"]\n\turl = https://me:hunter2@example.invalid/repository.git\n");
			fs::write(config, settings).expect("written");
			folder
		}

		/// what a linked working tree holds, without the file that says where its repository is
		fn held_by(&self, linked: &Path) -> Snapshot {
			let mut held = self.snapshot(linked);
			held.files.remove(Path::new(".git"));
			held
		}

		/// the folder in which a linked working tree finds its repository
		fn repository_of(&self, linked: &Path) -> PathBuf {
			let asked = ["rev-parse", "--path-format=absolute", "--git-common-dir"];
			PathBuf::from(self.text(linked, &asked))
		}

		/// sets an attribute on a file, a folder or a link itself, as the finder does for a tag
		fn tagged(path: &Path, name: &str, value: &[u8]) {
			lsetxattr(path, name, value, XattrFlags::empty()).expect("an attribute that can be set");
		}

		/// a new folder to move things into
		fn other_folder(&self) -> PathBuf {
			let folder = self.root().join("other folder");
			fs::create_dir(&folder).expect("a new folder");
			folder
		}
	}

	#[test]
	fn carry_out_test_one_rename_takes_everything_along_and_the_list_keeps_what_it_knew() {
		let sandbox = Sandbox::new();
		let from = sandbox.rich("project");
		sandbox.git(&from, &["config", "filter.crypt.clean", "cat"]);
		let to = sandbox.other_folder().join("--renamed\nwith \u{fc}n\u{ef} c\u{f6}d\u{e9} ");
		let (first, last) = (sandbox.repository("first"), sandbox.repository("last"));
		let mut settings = sandbox.listing(&[&first, &from, &last]);
		let listed = Folder::of(&from);
		assert_eq!(settings.repositories.rename(&listed, "My project"), Ok(()));
		assert_eq!(settings.repositories.set_group(&listed, Some("Work")), Ok(()));
		let program =
			|setting: &str, program: &str| NamedProgram { setting: String::from(setting), program: String::from(program) };
		settings.allowed = vec![
			Allowed { folder: from.clone(), programs: vec![program("filter.crypt.clean", "cat")] },
			Allowed {
				folder: to.clone(),
				programs: vec![program("core.sshcommand", "of a repository that stood here once")],
			},
		];
		settings.toggle(&from, "Branches/feature");
		settings.toggle(&to, "Branches/left behind");
		settings.save(&sandbox.settings_file()).expect("saved");
		let stashes = sandbox.text(&from, &["stash", "list", "--format=%H"]);
		let other = sandbox.text(&from, &["rev-parse", "other"]);
		let (git, files) = (sandbox.snapshot(&from), Sandbox::manifest(&from));
		let inode = fs::metadata(&from).expect("a folder").ino();
		assert_eq!(sandbox.moved(Disk::Same, &from, &to, &mut settings), Ok(Vec::new()));
		assert!(from.symlink_metadata().is_err(), "the old folder is there");
		assert_eq!(fs::metadata(&to).expect("a folder").ino(), inode, "a copy was made where one rename does it");
		assert_eq!(Sandbox::manifest(&to), files);
		assert_eq!(sandbox.snapshot(&to), git);
		assert_eq!(sandbox.text(&to, &["stash", "list", "--format=%H"]), stashes);
		assert_eq!(sandbox.text(&to, &["rev-parse", "other"]), other);
		// only the folder of the one entry is another
		assert_eq!(
			settings.repositories.listed(),
			[
				Listed { folder: Folder::of(&first), name: String::from("first"), group: None },
				Listed { folder: Folder::of(&to), name: String::from("My project"), group: Some(String::from("Work")) },
				Listed { folder: Folder::of(&last), name: String::from("last"), group: None },
			]
		);
		// what was kept for the repository is kept for it at its new place, and nothing else is
		assert_eq!(
			settings.allowed,
			[Allowed { folder: to.clone(), programs: vec![program("filter.crypt.clean", "cat")] }]
		);
		assert!(settings.is_toggled(&to, "Branches/feature"));
		assert!(!settings.is_toggled(&to, "Branches/left behind"));
		assert_eq!(settings.folders.len(), 1);
		assert_eq!(Settings::load(&sandbox.settings_file()), Ok(settings.clone()));
		let reopened = Repository::open(&to, Arc::clone(sandbox.runner()), &settings.allowed);
		assert!(smol::block_on(reopened).is_ok(), "the permission stayed behind");
		// nothing is left of the notes, no hook ran, and the password that the log keeps is not shown
		assert_eq!(Sandbox::names_in(&sandbox.root().join("support")), ["settings.json"]);
		assert!(!sandbox.root().join("a hook ran").exists());
		assert!(!sandbox.log_shows(b"hunter2"));
		let logged = sandbox.entries();
		let repair =
			logged.iter().find(|entry| entry.shown().command == "git worktree repair").expect("the command is in the log");
		assert_eq!(Path::new(&repair.folder), to);
		assert_eq!(repair.effect, Effect::Writes);
	}

	#[test]
	fn carry_out_test_whatever_stands_at_the_new_place_is_never_replaced_or_touched() {
		let sandbox = Sandbox::new();
		let from = sandbox.rich("project");
		let taken = sandbox.root().join("taken");
		let elsewhere = sandbox.root().join("elsewhere");
		for folder in [
			&taken,
			&elsewhere,
			&taken.join("an empty folder"),
			&taken.join("a folder with work"),
			// only the name that a copy has until it is whole is taken, by something of somebody else
			&taken.join("free.gooey-partial"),
		] {
			fs::create_dir(folder).expect("a new folder");
		}
		for file in
			["taken/a file", "taken/a folder with work/notes", "taken/free.gooey-partial/of somebody else", "elsewhere/kept"]
		{
			fs::write(sandbox.root().join(file), "work\n").expect("written");
		}
		symlink(&elsewhere, taken.join("a link to a folder")).expect("linked");
		symlink(taken.join("nowhere"), taken.join("a link to nothing")).expect("linked");
		sandbox.committed("taken/a repository", &[("file", b"1\n")]);
		let mut settings = sandbox.listing(&[&from]);
		let saved = fs::read(sandbox.settings_file()).expect("readable");
		let before = [&taken, &elsewhere, &from].map(|folder| Sandbox::manifest(folder));
		for disk in Sandbox::BOTH_WAYS {
			for name in [
				"a file",
				"an empty folder",
				"a folder with work",
				"a link to a folder",
				"a link to nothing",
				"a repository",
				"free",
			] {
				assert_eq!(
					sandbox.moved(disk, &from, &taken.join(name), &mut settings),
					Err(MoveError::Exists),
					"{name:?} {disk:?}"
				);
			}
		}
		assert_eq!([&taken, &elsewhere, &from].map(|folder| Sandbox::manifest(folder)), before);
		assert_eq!(fs::read(sandbox.settings_file()).expect("readable"), saved);
		assert_eq!(Settings::load(&sandbox.settings_file()), Ok(settings));
		assert_eq!(Sandbox::names_in(&sandbox.root().join("support")), ["settings.json"]);
		let logged = sandbox.entries();
		assert!(logged.iter().all(|entry| !entry.command.starts_with("git worktree")), "git was asked to change something");
	}

	#[test]
	fn carry_out_test_folder_to_go_into_that_is_missing_a_file_or_closed_is_said_so_and_stays_so() {
		let sandbox = Sandbox::new();
		let from = sandbox.rich("project");
		let mut settings = sandbox.listing(&[&from]);
		let whole = Sandbox::manifest(&from);
		fs::write(sandbox.root().join("a file"), "content\n").expect("written");
		let closed = sandbox.other_folder();
		fs::set_permissions(&closed, Permissions::from_mode(0o500)).expect("a mode");
		let mut refusals = Vec::new();
		for disk in Sandbox::BOTH_WAYS {
			for to in [
				sandbox.root().join("missing/project"),
				sandbox.root().join("a file/project"),
				closed.join("project"),
				// places that are no name inside a folder
				PathBuf::from("/"),
				sandbox.root().join("other folder/.."),
			] {
				refusals.push(sandbox.moved(disk, &from, &to, &mut settings));
			}
		}
		fs::set_permissions(&closed, Permissions::from_mode(0o700)).expect("open for cleanup");
		let once = [
			Err(MoveError::In(Unusable::Missing)),
			Err(MoveError::In(Unusable::NotAFolder)),
			Err(MoveError::In(Unusable::NotWritable)),
			Err(MoveError::NoName),
			Err(MoveError::NoName),
		];
		assert_eq!(refusals, [once.clone(), once].concat());
		assert!(
			sandbox.root().join("missing").symlink_metadata().is_err(),
			"the missing folder was made anew without a word"
		);
		assert_eq!(fs::read(sandbox.root().join("a file")).expect("readable"), b"content\n");
		assert_eq!(Sandbox::names_in(&closed), [""; 0]);
		assert_eq!(Sandbox::manifest(&from), whole);
		assert_eq!(sandbox.listed_on_disk(), from);
		assert_eq!(Sandbox::names_in(&sandbox.root().join("support")), ["settings.json"]);
	}

	#[test]
	fn carry_out_test_move_that_can_not_be_written_down_or_named_does_not_start() {
		let sandbox = Sandbox::new();
		let from = sandbox.rich("project");
		let parent = sandbox.other_folder();
		let mut settings = sandbox.listing(&[&from]);
		let whole = Sandbox::manifest(&from);
		// the notes of a move can't be made
		let support = sandbox.root().join("support");
		fs::set_permissions(&support, Permissions::from_mode(0o500)).expect("a mode");
		let refused = Sandbox::BOTH_WAYS.map(|disk| sandbox.moved(disk, &from, &parent.join("project"), &mut settings));
		fs::set_permissions(&support, Permissions::from_mode(0o700)).expect("open for cleanup");
		let no_notes = Err(MoveError::Journal(ErrorKind::PermissionDenied));
		assert_eq!(refused, [no_notes.clone(), no_notes]);
		// a name that is longer than this disk takes, and one that only is so with what a copy adds to it
		// until it is whole
		let (too_long, long) = ("x".repeat(256), "x".repeat(250));
		assert_eq!(
			sandbox.moved(Disk::Same, &from, &parent.join(&too_long), &mut settings),
			Err(MoveError::NotMoved(ErrorKind::InvalidFilename))
		);
		let partial = parent.join(format!("{long}.gooey-partial"));
		assert_eq!(
			sandbox.moved(Disk::Other, &from, &parent.join(&long), &mut settings),
			Err(MoveError::Stopped(partial, ErrorKind::InvalidFilename))
		);
		assert_eq!(Sandbox::names_in(&parent), [""; 0]);
		assert_eq!(Sandbox::manifest(&from), whole);
		assert_eq!(sandbox.listed_on_disk(), from);
		assert_eq!(Sandbox::names_in(&support), ["settings.json"]);
		// one rename has no use for the longer name
		assert_eq!(sandbox.moved(Disk::Same, &from, &parent.join(&long), &mut settings), Ok(Vec::new()));
		assert_eq!(Sandbox::manifest(&parent.join(&long)), whole);
	}

	#[test]
	fn carry_out_test_repository_never_goes_into_itself_under_whatever_spelling() {
		let sandbox = Sandbox::new();
		let from = sandbox.rich("Project");
		let link = sandbox.root().join("link");
		symlink(&from, &link).expect("linked");
		let mut settings = sandbox.listing(&[&from]);
		let whole = Sandbox::manifest(&from);
		// a disk with one name for both spellings has the folder under this one too
		let other_spelling = sandbox.root().join("PROJECT/folder");
		let in_other_spelling =
			if other_spelling.exists() { MoveError::IntoItself } else { MoveError::In(Unusable::Missing) };
		for disk in Sandbox::BOTH_WAYS {
			for into in [&from, &from.join("folder"), &from.join(".git"), &link] {
				assert_eq!(
					sandbox.moved(disk, &from, &into.join("new"), &mut settings),
					Err(MoveError::IntoItself),
					"{into:?} {disk:?}"
				);
			}
			assert_eq!(
				sandbox.moved(disk, &from, &other_spelling.join("new"), &mut settings),
				Err(in_other_spelling.clone()),
				"{disk:?}"
			);
		}
		assert_eq!(Sandbox::manifest(&from), whole);
		assert_eq!(sandbox.listed_on_disk(), from);
	}

	#[test]
	fn carry_out_test_other_spelling_of_its_own_name_is_a_rename_and_its_own_name_is_taken() {
		let sandbox = Sandbox::new();
		let from = sandbox.rich("Project");
		let to = sandbox.root().join("project");
		let link = sandbox.root().join("link");
		symlink(sandbox.root(), &link).expect("linked");
		let mut settings = sandbox.listing(&[&from]);
		let (files, inode) = (Sandbox::manifest(&from), fs::metadata(&from).expect("a folder").ino());
		// its own name, reached by another road, is the folder that is there
		assert_eq!(sandbox.moved(Disk::Same, &from, &link.join("Project"), &mut settings), Err(MoveError::Exists));
		assert_eq!(sandbox.moved(Disk::Same, &from, &from, &mut settings), Err(MoveError::List(ListError::FolderTaken)));
		assert_eq!(Sandbox::manifest(&from), files);
		// on a disk with one name for both spellings the folder itself stands at the new name, and is not in
		// its own way
		assert_eq!(sandbox.moved(Disk::Same, &from, &to, &mut settings), Ok(Vec::new()));
		let spellings = Sandbox::names_in(sandbox.root());
		let spellings = spellings.iter().filter(|name| name.eq_ignore_ascii_case("project"));
		assert_eq!(spellings.collect::<Vec<_>>(), ["project"]);
		assert_eq!(fs::metadata(&to).expect("a folder").ino(), inode);
		assert_eq!(Sandbox::manifest(&to), files);
		assert_eq!(sandbox.listed_on_disk(), to);
	}

	#[test]
	fn carry_out_test_listed_link_to_a_repository_moves_the_repository_and_leaves_the_link() {
		for disk in Sandbox::BOTH_WAYS {
			let sandbox = Sandbox::new();
			let real = sandbox.rich("project");
			let link = sandbox.root().join("link");
			symlink(&real, &link).expect("linked");
			let to = sandbox.other_folder().join("project");
			let mut settings = sandbox.listing(&[&link]);
			let whole = Sandbox::manifest(&real);
			assert_eq!(sandbox.moved(disk, &link, &to, &mut settings), Ok(Vec::new()), "{disk:?}");
			assert_eq!(Sandbox::manifest(&to), whole, "{disk:?}");
			assert!(real.symlink_metadata().is_err(), "{disk:?}");
			assert_eq!(link.read_link().expect("the link is there"), real);
			assert_eq!(sandbox.listed_on_disk(), to);
		}
	}

	#[test]
	fn carry_out_test_repository_that_is_not_at_rest_stays_where_it_is() {
		for disk in Sandbox::BOTH_WAYS {
			let sandbox = Sandbox::new();
			let from = sandbox.with_other_branch("project");
			sandbox.commit(&from, "file", "3\n");
			let to = sandbox.other_folder().join("project");
			let mut settings = sandbox.listing(&[&from]);
			// a change of the app that is running
			let changing = undo::Journal::new(&from.join(".git")).lock().expect("locked");
			let whole = Sandbox::manifest(&from);
			assert_eq!(sandbox.moved(disk, &from, &to, &mut settings), Err(MoveError::Stays(Stays::Changing)), "{disk:?}");
			drop(changing);
			// a lock of git, which is nobody's to take away
			let lock = from.join(".git/index.lock");
			fs::write(&lock, "of a git that was killed").expect("written");
			assert_eq!(sandbox.moved(disk, &from, &to, &mut settings), Err(MoveError::Stays(Stays::IndexLocked)), "{disk:?}");
			assert_eq!(fs::read(&lock).expect("the lock is still there"), b"of a git that was killed");
			fs::remove_file(&lock).expect("the lock of the test itself");
			assert_eq!(Sandbox::manifest(&from), whole);
			// a merge that stopped, and a search for a commit that is still on
			sandbox.run(Invocation::git(Effect::Writes, &from, &["merge", "other"]));
			assert_eq!(sandbox.moved(disk, &from, &to, &mut settings), Err(MoveError::Stays(Stays::Concluding)), "{disk:?}");
			sandbox.git(&from, &["merge", "--abort"]);
			sandbox.git(&from, &["bisect", "start"]);
			assert_eq!(sandbox.moved(disk, &from, &to, &mut settings), Err(MoveError::Stays(Stays::Bisecting)), "{disk:?}");
			assert!(to.symlink_metadata().is_err(), "{disk:?}");
			assert_eq!(Sandbox::names_in(&sandbox.root().join("other folder")), [""; 0]);
			assert_eq!(sandbox.listed_on_disk(), from);
			assert_eq!(Sandbox::names_in(&sandbox.root().join("support")), ["settings.json"]);
			// and once all of it has ended, the repository goes
			sandbox.git(&from, &["bisect", "reset"]);
			let git = sandbox.snapshot(&from);
			assert_eq!(sandbox.moved(disk, &from, &to, &mut settings), Ok(Vec::new()), "{disk:?}");
			assert_eq!(sandbox.snapshot(&to), git);
		}
	}

	#[test]
	fn carry_out_test_folder_that_is_no_whole_repository_of_its_own_is_never_torn_out() {
		let sandbox = Sandbox::new();
		let outer = sandbox.holding_a_submodule("outer");
		fs::create_dir(outer.join("part")).expect("a new folder");
		fs::write(outer.join("part/file"), "work\n").expect("written");
		let plain = sandbox.root().join("plain");
		fs::create_dir(&plain).expect("a new folder");
		fs::write(plain.join("file"), "work\n").expect("written");
		let gone = sandbox.root().join("gone");
		let named = sandbox.committed("names a program", &[("file", b"1\n")]);
		sandbox.git(&named, &["config", "filter.crypt.clean", "cat"]);
		let unlisted = sandbox.committed("unlisted", &[("file", b"1\n")]);
		let (inner, part) = (outer.join("inner"), outer.join("part"));
		let mut settings = sandbox.listing(&[&outer, &inner, &part, &plain, &gone, &named]);
		let to = sandbox.other_folder().join("project");
		let before = [&outer, &plain, &named, &unlisted].map(|folder| Sandbox::manifest(folder));
		for disk in Sandbox::BOTH_WAYS {
			let mut moved = |from: &Path, to: &Path| sandbox.moved(disk, from, to, &mut settings);
			assert_eq!(moved(&inner, &to), Err(MoveError::Stays(Stays::Submodule)), "{disk:?}");
			assert_eq!(moved(&part, &to), Err(MoveError::Stays(Stays::KeptElsewhere)), "{disk:?}");
			let refused = moved(&plain, &to);
			let Err(MoveError::Git(Failure::Refused(outcome))) = refused else { panic!("{refused:?}") };
			assert_eq!(outcome.exit, Some(128), "{disk:?}");
			assert_eq!(moved(&gone, &to), Err(MoveError::NotMoved(ErrorKind::NotFound)), "{disk:?}");
			// git runs nothing for a move that the repository names, and still nobody allowed these programs
			let refused = moved(&named, &to);
			assert!(matches!(refused, Err(MoveError::Git(Failure::NamesPrograms(_)))), "{refused:?}");
			assert_eq!(moved(&unlisted, &to), Err(MoveError::List(ListError::NotListed)), "{disk:?}");
			// the folder of another entry, also one that is gone from the disk
			assert_eq!(moved(&outer, &gone), Err(MoveError::List(ListError::FolderTaken)), "{disk:?}");
		}
		assert_eq!([&outer, &plain, &named, &unlisted].map(|folder| Sandbox::manifest(folder)), before);
		assert_eq!(Sandbox::names_in(&sandbox.root().join("other folder")), [""; 0]);
		assert!(gone.symlink_metadata().is_err());
	}

	#[test]
	fn carry_out_on_test_copy_on_another_disk_is_the_original_in_every_byte_mode_link_and_name() {
		let sandbox = Sandbox::new();
		let from = sandbox.rich("project");
		let parent = sandbox.other_folder();
		let to = parent.join(" --copied\n ");
		let mut settings = sandbox.listing(&[&from]);
		let listed = Folder::of(&from);
		assert_eq!(settings.repositories.rename(&listed, "My project"), Ok(()));
		assert_eq!(settings.repositories.set_group(&listed, Some("Work")), Ok(()));
		settings.toggle(&from, "Branches/feature");
		let stashes = sandbox.text(&from, &["stash", "list", "--format=%H"]);
		fs::set_permissions(&from, Permissions::from_mode(0o750)).expect("a mode that can be set");
		let (git, files) = (sandbox.snapshot(&from), Sandbox::manifest(&from));
		let inode = fs::metadata(&from).expect("a folder").ino();
		assert_eq!(sandbox.moved(Disk::Other, &from, &to, &mut settings), Ok(Vec::new()));
		assert!(from.symlink_metadata().is_err(), "the original is there");
		// the folder itself is closed to others while it is filled, and ends with the mode of the original
		assert_eq!(fs::metadata(&to).expect("a folder").mode() & 0o7777, 0o750);
		assert_ne!(fs::metadata(&to).expect("a folder").ino(), inode, "the test did not take the way of a copy");
		assert_eq!(Sandbox::manifest(&to), files);
		assert_eq!(sandbox.snapshot(&to), git);
		assert_eq!(sandbox.text(&to, &["stash", "list", "--format=%H"]), stashes);
		// the copy has the name of the new place and no other name is left beside it
		assert_eq!(Sandbox::names_in(&parent), [" --copied\n "]);
		assert_eq!(
			settings.repositories.listed(),
			[Listed { folder: Folder::of(&to), name: String::from("My project"), group: Some(String::from("Work")) }]
		);
		assert!(settings.is_toggled(&to, "Branches/feature"));
		assert_eq!(Settings::load(&sandbox.settings_file()), Ok(settings));
		assert_eq!(Sandbox::names_in(&sandbox.root().join("support")), ["settings.json"]);
		assert!(!sandbox.root().join("a hook ran").exists());
		assert!(!sandbox.log_shows(b"hunter2"));
		// and git finds nothing missing or damaged in what arrived
		sandbox.git(&to, &["fsck", "--strict", "--no-dangling"]);
	}

	#[test]
	fn carry_out_test_repository_without_a_commit_without_a_branch_or_with_long_hashes_arrives_as_it_was() {
		for disk in Sandbox::BOTH_WAYS {
			let sandbox = Sandbox::new();
			let unborn = sandbox.repository("no commit");
			fs::write(unborn.join("staged"), "staged\n").expect("written");
			sandbox.git(&unborn, &["add", "staged"]);
			fs::write(unborn.join("not tracked"), "work\n").expect("written");
			let detached = sandbox.with_other_branch("no branch");
			sandbox.git(&detached, &["checkout", "--quiet", "--detach", "other"]);
			let long = sandbox.root().join("long hashes");
			fs::create_dir(&long).expect("a new folder");
			sandbox.git(&long, &["init", "--quiet", "--object-format=sha256"]);
			sandbox.commit(&long, "file", "one\n");
			let empty = sandbox.repository("nothing at all");
			let parent = sandbox.other_folder();
			let mut settings = sandbox.listing(&[&unborn, &detached, &long, &empty]);
			for from in [&unborn, &detached, &long, &empty] {
				let to = parent.join(from.file_name().expect("a name"));
				let (git, files) = (sandbox.snapshot(from), Sandbox::manifest(from));
				assert_eq!(sandbox.moved(disk, from, &to, &mut settings), Ok(Vec::new()), "{from:?} {disk:?}");
				assert_eq!(sandbox.snapshot(&to), git, "{from:?} {disk:?}");
				assert_eq!(Sandbox::manifest(&to), files, "{from:?} {disk:?}");
				assert!(from.symlink_metadata().is_err(), "{from:?} {disk:?}");
			}
			let commit = sandbox.text(&parent.join("long hashes"), &["rev-parse", "HEAD"]);
			assert_eq!(commit.len(), 64, "{commit}");
			sandbox.git(&parent.join("long hashes"), &["fsck", "--strict"]);
			// and each of them is a repository that takes its first or its next commit
			for name in ["no commit", "no branch", "long hashes", "nothing at all"] {
				sandbox.commit(&parent.join(name), "more", "after the move\n");
			}
		}
	}

	#[test]
	fn carry_out_test_linked_working_trees_work_with_the_repository_at_its_new_place() {
		for disk in Sandbox::BOTH_WAYS {
			let sandbox = Sandbox::new();
			let main = sandbox.with_other_branch("main");
			let linked = sandbox.linked_tree(&main, "linked", "other");
			fs::write(linked.join("not committed"), "work\n").expect("written");
			// one whose folder is gone must not keep the others from being found
			let gone = sandbox.linked_tree(&main, "gone", "main~0");
			fs::remove_dir_all(&gone).expect("removed");
			// one inside the repository goes along with it, and git has to hear where it is now
			let inside = sandbox.linked_tree(&main, "main/trees/-inside\n", "main~0");
			fs::write(inside.join("not committed"), "work inside\n").expect("written");
			let to = sandbox.other_folder().join("main");
			let mut settings = sandbox.listing(&[&main, &linked]);
			let (before, before_inside) = (sandbox.held_by(&linked), sandbox.held_by(&inside));
			assert_eq!(sandbox.moved(disk, &main, &to, &mut settings), Ok(Vec::new()), "{disk:?}");
			let inside = to.join("trees/-inside\n");
			assert_eq!(sandbox.held_by(&linked), before, "{disk:?}");
			assert_eq!(sandbox.held_by(&inside), before_inside, "{disk:?}");
			for tree in [&linked, &inside] {
				assert_eq!(sandbox.repository_of(tree), to.join(".git"), "{disk:?}");
			}
			// a commit made in the linked tree is a commit of the repository where it is now
			sandbox.commit(&linked, "file", "from the linked tree\n");
			assert_eq!(sandbox.text(&to, &["rev-parse", "other"]), sandbox.text(&linked, &["rev-parse", "HEAD"]));
			assert_eq!(sandbox.trees_of(&to), [to.as_path(), &gone, &linked, &inside]);
			// the linked tree has an entry of its own in the list, which stays as it is
			let listed = settings.repositories.listed().iter();
			assert_eq!(listed.map(|listed| &listed.folder).collect::<Vec<_>>(), [&Folder::of(&to), &Folder::of(&linked)]);
		}
	}

	#[test]
	fn carry_out_test_linked_working_tree_is_taken_elsewhere_by_git_or_stays_whole() {
		let sandbox = Sandbox::new();
		let main = sandbox.with_other_branch("main");
		let linked = sandbox.linked_tree(&main, "linked", "other");
		fs::write(linked.join("not committed"), "work\n").expect("written");
		fs::write(linked.join("file"), "staged\n").expect("written");
		sandbox.git(&linked, &["add", "file"]);
		// a second linked tree that stands inside the first one goes wherever that one goes
		sandbox.linked_tree(&main, "linked/tree in a tree", "main~0");
		let parent = sandbox.other_folder();
		let to = parent.join("-linked elsewhere\n");
		let mut settings = sandbox.listing(&[&main, &linked]);
		let listed = Folder::of(&linked);
		assert_eq!(settings.repositories.rename(&listed, "Second tree"), Ok(()));
		assert_eq!(settings.repositories.set_group(&listed, Some("Work")), Ok(()));
		let before = sandbox.snapshot(&linked);
		assert_eq!(sandbox.moved(Disk::Same, &linked, &to, &mut settings), Ok(Vec::new()));
		assert_eq!(sandbox.snapshot(&to), before);
		assert!(linked.symlink_metadata().is_err(), "the old folder is there");
		let inner = to.join("tree in a tree");
		assert_eq!(sandbox.trees_of(&main), [main.as_path(), &to, &inner]);
		assert_eq!(sandbox.repository_of(&inner), main.join(".git"));
		assert_eq!(
			settings.repositories.listed()[1],
			Listed { folder: Folder::of(&to), name: String::from("Second tree"), group: Some(String::from("Work")) }
		);
		assert_eq!(Settings::load(&sandbox.settings_file()), Ok(settings.clone()));
		// one that i locked is git's to refuse, and git is never told to force it
		let lock = Invocation::git(Effect::Writes, &main, &["worktree", "lock"]).operand(&to);
		assert!(sandbox.run(lock.expect("a name")).succeeded());
		let again = parent.join("again");
		for disk in Sandbox::BOTH_WAYS {
			let refused = sandbox.moved(disk, &to, &again, &mut settings);
			let Err(MoveError::Git(Failure::Refused(outcome))) = refused else { panic!("{refused:?}") };
			let said = String::from_utf8_lossy(&outcome.errors);
			assert!(said.contains("cannot move a locked working tree"), "{said}");
		}
		assert_eq!(sandbox.snapshot(&to), before);
		assert_eq!(sandbox.trees_of(&main), [main.as_path(), &to, &inner]);
		assert_eq!(Sandbox::names_in(&parent), ["-linked elsewhere\n"]);
		assert_eq!(Settings::load(&sandbox.settings_file()), Ok(settings.clone()));
		assert_eq!(Sandbox::names_in(&sandbox.root().join("support")), ["settings.json"]);
		// something at the new place is in the way of a linked tree as of any other
		fs::create_dir(&again).expect("a new folder");
		assert_eq!(sandbox.moved(Disk::Same, &to, &again, &mut settings), Err(MoveError::Exists));
		assert_eq!(Sandbox::names_in(&again), [""; 0]);
		let logged = sandbox.entries();
		let commands = |start: &str| {
			let commands = logged.iter();
			commands.filter(|entry| entry.command.starts_with(start)).count()
		};
		assert_eq!(commands("git worktree move"), 3);
		// only a tree that went elsewhere has trees inside it that went along
		assert_eq!(commands("git worktree repair"), 1);
	}

	#[test]
	fn carry_out_test_working_tree_that_the_app_made_is_removed_at_its_new_place_and_stays_listed() {
		let sandbox = Sandbox::new();
		let main = sandbox.with_other_branch("main");
		let made = sandbox.root().join("made");
		let new = NewWorktree { folder: made.clone(), branch: TreeBranch::Existing(OsString::from("other")) };
		let created = sandbox.apply(&main, Action::CreateWorktree(new));
		assert_eq!(created, Ok(Done::Quietly));
		// opened as a repository of its own, which lists it
		assert_eq!(sandbox.open(&made).folder(), made);
		let mut settings = sandbox.listing(&[&main, &made]);
		let listed = Folder::of(&made);
		assert_eq!(settings.repositories.rename(&listed, "Second"), Ok(()));
		let to = sandbox.other_folder().join("moved");
		let moved = sandbox.moved(Disk::Same, &made, &to, &mut settings);
		assert_eq!(moved, Ok(Vec::new()));
		let start = sandbox.snapshot(&to);
		// the undo of making it is about the old folder, and the one that went elsewhere is not its to remove
		let undone = sandbox.apply(&main, Action::Undo(None));
		assert!(matches!(undone, Err(Failure::UndoStale(_))), "{undone:?}");
		assert_eq!(sandbox.snapshot(&to), start);
		let listed = settings.repositories.listed()[1].clone();
		assert_eq!((&listed.folder, &listed.name[..]), (&Folder::of(&to), "Second"));
		let remove = Action::RemoveWorktree(to.clone(), AtStake::default());
		let removed = sandbox.apply(&main, remove);
		assert!(matches!(removed, Ok(Done::Deleted(_))), "{removed:?}");
		assert_eq!(sandbox.trees_of(&main), [main.as_path()]);
		assert!(listed.folder.is_missing());
		let undone = sandbox.apply(&main, Action::Undo(None));
		assert!(matches!(undone, Ok(Done::Undone(_))), "{undone:?}");
		assert!(!listed.folder.is_missing());
		assert_eq!(sandbox.open(&to).folder(), to);
		assert_eq!(sandbox.text(&to, &["branch", "--show-current"]), "other");
	}

	#[test]
	fn carry_out_test_submodule_that_was_updated_and_listed_goes_along_with_the_undo_of_its_update() {
		let sandbox = Sandbox::new();
		let outer = sandbox.holding_a_submodule("outer");
		let inner = outer.join("inner");
		let recorded = sandbox.text(&inner, &["rev-parse", "HEAD"]);
		sandbox.commit(&inner, "file", "ahead of what is recorded\n");
		let ahead = sandbox.text(&inner, &["rev-parse", "HEAD"]);
		let update = Action::UpdateSubmodule(PathBuf::from("inner"));
		let updated = sandbox.apply(&outer, update);
		assert!(matches!(updated, Ok(Done::Updated(_))), "{updated:?}");
		assert_eq!(sandbox.text(&inner, &["rev-parse", "HEAD"]), recorded);
		let mut settings = sandbox.listing(&[&outer, &inner]);
		let to = sandbox.other_folder().join("moved");
		let moved = sandbox.moved(Disk::Same, &outer, &to, &mut settings);
		assert_eq!(moved, Ok(Vec::new()));
		let arrived = to.join("inner");
		let listed = settings.repositories.listed().iter();
		let listed = listed.map(|listed| &listed.folder).collect::<Vec<_>>();
		assert_eq!(listed, [&Folder::of(&to), &Folder::of(&arrived)]);
		assert_eq!(sandbox.open(&arrived).folder(), arrived);
		let undone = sandbox.apply(&to, Action::Undo(None));
		assert!(matches!(undone, Ok(Done::Undone(_))), "{undone:?}");
		assert_eq!(sandbox.text(&arrived, &["rev-parse", "HEAD"]), ahead);
	}

	#[test]
	fn carry_out_test_submodules_work_at_the_new_place() {
		for disk in Sandbox::BOTH_WAYS {
			let sandbox = Sandbox::new();
			let outer = sandbox.holding_a_submodule("outer");
			let recorded = sandbox.text(&outer, &["rev-parse", "HEAD:inner"]);
			// work in the submodule that the outer repository knows nothing of yet
			sandbox.commit(&outer.join("inner"), "file", "a commit in the submodule\n");
			fs::write(outer.join("inner/not committed"), "work\n").expect("written");
			let to = sandbox.other_folder().join("outer");
			let mut settings = sandbox.listing(&[&outer]);
			let status = sandbox.text(&outer, &["submodule", "status"]);
			let (whole, inner) = (Sandbox::manifest(&outer), sandbox.snapshot(&outer.join("inner")));
			assert_eq!(sandbox.moved(disk, &outer, &to, &mut settings), Ok(Vec::new()), "{disk:?}");
			assert_eq!(Sandbox::manifest(&to), whole, "{disk:?}");
			assert_eq!(sandbox.snapshot(&to.join("inner")), inner, "{disk:?}");
			assert_eq!(sandbox.text(&to, &["submodule", "status"]), status);
			assert_eq!(sandbox.repository_of(&to.join("inner")), to.join(".git/modules/inner"), "{disk:?}");
			// the submodule takes a commit there, and the outer repository can put it back to the one it records
			sandbox.commit(&to.join("inner"), "file", "after the move\n");
			sandbox.git(&to, &["submodule", "--quiet", "update", "--force"]);
			assert_eq!(sandbox.text(&to.join("inner"), &["rev-parse", "HEAD"]), recorded);
		}
	}

	#[test]
	fn carry_out_test_linked_working_trees_that_git_keeps_by_the_way_there_work_at_the_new_place() {
		// carried out to its end on both ways, and picked up by a start after a kill: after the rename, after
		// the list named the new place, and after the original of a copy was removed
		let ways =
			[(Disk::Same, None), (Disk::Other, None), (Disk::Same, Some(1)), (Disk::Same, Some(2)), (Disk::Other, Some(4))];
		for (disk, killed_after) in ways {
			let at = format!("{disk:?}, killed after {killed_after:?}");
			let sandbox = Sandbox::new();
			let main = sandbox.with_other_branch("main");
			// git then writes where a tree is as the way there from the repository, and the other way around
			sandbox.git(&main, &["config", "worktree.useRelativePaths", "true"]);
			let linked = sandbox.linked_tree(&main, "linked", "other");
			fs::write(linked.join("not committed"), "work\n").expect("written");
			let inside = sandbox.linked_tree(&main, "main/trees/inside", "main~0");
			fs::write(inside.join("not committed"), "work inside\n").expect("written");
			// one whose folder is gone, and one whose folder git has under a name that is no text
			let gone = sandbox.linked_tree(&main, "gone", "main~0");
			fs::remove_dir_all(&gone).expect("removed");
			let unnamed = sandbox.linked_tree(&main, "unnamed", "main~0");
			fs::remove_dir_all(&unnamed).expect("removed");
			let kept = main.join(".git/worktrees/unnamed/gitdir");
			fs::write(kept, b"/nowhere/\xff/.git\n").expect("written");
			let to = sandbox.other_folder().join("main");
			let mut settings = sandbox.listing(&[&main]);
			let (before, before_inside) = (sandbox.held_by(&linked), sandbox.held_by(&inside));
			let found = match killed_after {
				None => sandbox.moved(disk, &main, &to, &mut settings),
				Some(taken) => {
					let steps: &[Step] = match disk {
						Disk::Same => &Step::ON_ONE_DISK,
						Disk::Other => &Step::TO_ANOTHER_DISK,
					};
					assert_eq!(sandbox.killed((&main, &to), &mut settings, &steps[..taken], None), Ok(()), "{at}");
					sandbox.restarted().1
				}
			};
			// the one that can't be looked for is the one thing left to say
			let unseen = PathBuf::from(OsStr::from_bytes(b"/nowhere/\xff"));
			assert_eq!(found, Ok(vec![Remains::UnseenTree(unseen)]), "{at}");
			let inside = to.join("trees/inside");
			assert_eq!(sandbox.held_by(&linked), before, "{at}");
			assert_eq!(sandbox.held_by(&inside), before_inside, "{at}");
			for tree in [&linked, &inside] {
				assert_eq!(sandbox.repository_of(tree), to.join(".git"), "{at}");
			}
			let mut there = sandbox.trees_of(&to);
			there.retain(|tree| tree.exists());
			assert_eq!(there, [to.as_path(), &linked, &inside], "{at}");
			// a commit made in the linked tree is a commit of the repository where it is now
			sandbox.commit(&linked, "file", "from the linked tree\n");
			assert_eq!(sandbox.text(&to, &["rev-parse", "other"]), sandbox.text(&linked, &["rev-parse", "HEAD"]), "{at}");
		}
	}

	#[test]
	fn carry_out_test_submodule_with_linked_trees_of_its_own_keeps_the_repository_where_it_is() {
		for disk in Sandbox::BOTH_WAYS {
			let sandbox = Sandbox::new();
			let outer = sandbox.holding_a_submodule("outer");
			let inner = outer.join("inner");
			let sublinked = sandbox.linked_tree(&inner, "sublinked", "main~0");
			fs::write(sublinked.join("not committed"), "work\n").expect("written");
			let parent = sandbox.other_folder();
			let to = parent.join("outer");
			let mut settings = sandbox.listing(&[&outer]);
			let (whole, held) = (Sandbox::manifest(&outer), sandbox.held_by(&sublinked));
			assert_eq!(
				sandbox.moved(disk, &outer, &to, &mut settings),
				Err(MoveError::Stays(Stays::SubmoduleWithTrees)),
				"{disk:?}"
			);
			assert_eq!(Sandbox::manifest(&outer), whole, "{disk:?}");
			assert_eq!(sandbox.held_by(&sublinked), held, "{disk:?}");
			assert_eq!(sandbox.repository_of(&sublinked), outer.join(".git/modules/inner"), "{disk:?}");
			assert_eq!(sandbox.listed_on_disk(), outer, "{disk:?}");
			assert_eq!(Sandbox::names_in(&parent), [""; 0], "{disk:?}");
			assert_eq!(Sandbox::names_in(&sandbox.root().join("support")), ["settings.json"], "{disk:?}");
			// once the submodule has no tree but its own, the repository goes and the submodule works there
			fs::remove_file(sublinked.join("not committed")).expect("removed");
			sandbox.git(&inner, &["worktree", "remove", "../../sublinked"]);
			assert_eq!(sandbox.moved(disk, &outer, &to, &mut settings), Ok(Vec::new()), "{disk:?}");
			assert_eq!(sandbox.repository_of(&to.join("inner")), to.join(".git/modules/inner"), "{disk:?}");
		}
	}

	#[test]
	fn carry_out_test_linked_working_tree_on_a_disk_that_is_away_is_said_and_found_as_it_is_said() {
		// carried out to its end on both ways, and picked up by a start after a kill
		let ways = [(Disk::Same, None), (Disk::Other, None), (Disk::Same, Some(1)), (Disk::Other, Some(3))];
		for (disk, killed_after) in ways {
			let at = format!("{disk:?}, killed after {killed_after:?}");
			let sandbox = Sandbox::new();
			let main = sandbox.with_other_branch("main");
			fs::create_dir(sandbox.root().join("disk")).expect("a new folder");
			let tree = sandbox.linked_tree(&main, "disk/tree", "other");
			fs::write(tree.join("not committed"), "work\n").expect("written");
			// one that is gone for good from a folder that is there has nothing to find, and nothing is said
			let gone = sandbox.linked_tree(&main, "gone", "main~0");
			fs::remove_dir_all(&gone).expect("removed");
			let to = sandbox.other_folder().join("main");
			let mut settings = sandbox.listing(&[&main]);
			let held = sandbox.held_by(&tree);
			let (connected, away) = (sandbox.root().join("disk"), sandbox.root().join("away"));
			fs::rename(&connected, &away).expect("renamed");
			let found = match killed_after {
				None => sandbox.moved(disk, &main, &to, &mut settings),
				Some(taken) => {
					let steps: &[Step] = match disk {
						Disk::Same => &Step::ON_ONE_DISK,
						Disk::Other => &Step::TO_ANOTHER_DISK,
					};
					assert_eq!(sandbox.killed((&main, &to), &mut settings, &steps[..taken], None), Ok(()), "{at}");
					sandbox.restarted().1
				}
			};
			// a copy whose original was not removed before the kill has it beside it
			let mut left = match main.symlink_metadata() {
				Ok(_) => vec![Remains::Original(Folder::of(&main))],
				Err(_) => Vec::new(),
			};
			left.push(Remains::UnseenTree(tree.clone()));
			assert_eq!(found, Ok(left), "{at}");
			assert_eq!(sandbox.listed_on_disk(), to, "{at}");
			// with the disk back, the tree still names the old folder, as was said
			fs::rename(&away, &connected).expect("renamed");
			assert_eq!(
				fs::read_to_string(tree.join(".git")).expect("readable"),
				format!("gitdir: {}/.git/worktrees/tree\n", main.display()),
				"{at}"
			);
			// and the command that was named brings the two together
			let repair = Invocation::git(Effect::Writes, &to, &["worktree", "repair"]);
			let repair = repair.operand(&tree).expect("a name");
			assert!(sandbox.run(repair).succeeded(), "{at}");
			assert_eq!(sandbox.repository_of(&tree), to.join(".git"), "{at}");
			assert_eq!(sandbox.held_by(&tree), held, "{at}");
			assert_eq!(sandbox.trees_of(&to), [to.as_path(), &tree, &gone], "{at}");
		}
	}

	#[test]
	fn carry_out_test_linked_working_tree_on_a_disk_that_is_away_is_only_said_where_it_loses_something() {
		let sandbox = Sandbox::new();
		let main = sandbox.with_other_branch("main");
		fs::create_dir(sandbox.root().join("disk")).expect("a new folder");
		let tree = sandbox.linked_tree(&main, "disk/tree", "other");
		let beside = sandbox.linked_tree(&main, "beside", "main~0");
		let parent = sandbox.other_folder();
		let mut settings = sandbox.listing(&[&main, &beside]);
		let (connected, away) = (sandbox.root().join("disk"), sandbox.root().join("away"));
		// another linked tree goes elsewhere, which the one that is away never hears of
		fs::rename(&connected, &away).expect("renamed");
		let elsewhere = parent.join("beside");
		assert_eq!(sandbox.moved(Disk::Same, &beside, &elsewhere, &mut settings), Ok(Vec::new()));
		fs::rename(&away, &connected).expect("renamed");
		assert_eq!(sandbox.repository_of(&tree), main.join(".git"));
		// the repository goes elsewhere, and the disk is back before the start that picks the move up
		fs::rename(&connected, &away).expect("renamed");
		let to = parent.join("main");
		assert_eq!(sandbox.killed((&main, &to), &mut settings, &[Step::Renaming], None), Ok(()));
		fs::rename(&away, &connected).expect("renamed");
		assert_eq!(sandbox.restarted().1, Ok(Vec::new()));
		for linked in [&tree, &elsewhere] {
			assert_eq!(sandbox.repository_of(linked), to.join(".git"));
		}
	}

	#[test]
	fn carry_out_test_listed_repository_inside_that_is_not_at_rest_keeps_the_one_around_it_where_it_is() {
		for disk in Sandbox::BOTH_WAYS {
			let sandbox = Sandbox::new();
			let outer = sandbox.committed("outer", &[("file", b"1\n")]);
			// a repository of its own, which the outer one knows nothing of and takes along as it takes files
			let inner = sandbox.with_other_branch("outer/inner");
			sandbox.commit(&inner, "file", "3\n");
			// what goes on in a repository that stays where it is, is nothing to wait for
			let beside = sandbox.committed("outer beside", &[("file", b"1\n")]);
			fs::write(beside.join(".git/index.lock"), "of a git that was killed").expect("written");
			let parent = sandbox.other_folder();
			let to = parent.join("outer");
			let mut settings = sandbox.listing(&[&outer, &inner, &beside]);
			let mut moved = || sandbox.moved(disk, &outer, &to, &mut settings);
			// a change of the app that is running in it
			let changing = undo::Journal::new(&inner.join(".git")).lock().expect("locked");
			let whole = Sandbox::manifest(&outer);
			assert_eq!(moved(), Err(MoveError::Stays(Stays::Changing)), "{disk:?}");
			drop(changing);
			// a lock of git, which is nobody's to take away
			let lock = inner.join(".git/index.lock");
			fs::write(&lock, "of a git that was killed").expect("written");
			assert_eq!(moved(), Err(MoveError::Stays(Stays::IndexLocked)), "{disk:?}");
			assert_eq!(fs::read(&lock).expect("the lock is still there"), b"of a git that was killed");
			fs::remove_file(&lock).expect("the lock of the test itself");
			assert_eq!(Sandbox::manifest(&outer), whole, "{disk:?}");
			// a merge that stopped
			sandbox.run(Invocation::git(Effect::Writes, &inner, &["merge", "other"]));
			assert_eq!(moved(), Err(MoveError::Stays(Stays::Concluding)), "{disk:?}");
			sandbox.git(&inner, &["merge", "--abort"]);
			// a linked tree of it that stands outside, which nothing would point at the new place
			let outside = sandbox.linked_tree(&inner, "outside", "other");
			fs::write(outside.join("not committed"), "work\n").expect("written");
			assert_eq!(moved(), Err(MoveError::Stays(Stays::SubmoduleWithTrees)), "{disk:?}");
			assert_eq!(sandbox.repository_of(&outside), inner.join(".git"));
			assert_eq!(Sandbox::names_in(&parent), [""; 0], "{disk:?}");
			assert_eq!(sandbox.listed_on_disk_all(), [outer.clone(), inner.clone(), beside.clone()], "{disk:?}");
			assert_eq!(Sandbox::names_in(&sandbox.root().join("support")), ["settings.json"], "{disk:?}");
			// once all of it has ended, both go, and the one inside is what it was
			fs::remove_file(outside.join("not committed")).expect("removed");
			let remove = Invocation::git(Effect::Writes, &inner, &["worktree", "remove"]);
			let remove = remove.operand(&outside).expect("a name");
			assert!(sandbox.run(remove).succeeded(), "{disk:?}");
			let git = sandbox.snapshot(&inner);
			assert_eq!(moved(), Ok(Vec::new()), "{disk:?}");
			assert_eq!(sandbox.snapshot(&to.join("inner")), git, "{disk:?}");
			assert_eq!(sandbox.listed_on_disk_all(), [to.clone(), to.join("inner"), beside.clone()], "{disk:?}");
		}
	}

	#[test]
	fn carry_out_test_what_is_listed_or_allowed_inside_the_repository_goes_with_it_and_nothing_waits_there() {
		let program =
			|setting: &str, program: &str| NamedProgram { setting: String::from(setting), program: String::from(program) };
		for disk in Sandbox::BOTH_WAYS {
			let sandbox = Sandbox::new();
			let outer = sandbox.holding_a_submodule("outer");
			let inner = outer.join("inner");
			// the submodule is opened as a repository of its own, and names a program that i allowed it to run
			sandbox.git(&inner, &["config", "filter.crypt.clean", "cat"]);
			let to = sandbox.other_folder().join("outer");
			let arrived = to.join("inner");
			let mut settings = sandbox.listing(&[&outer, &inner]);
			let listed = Folder::of(&inner);
			assert_eq!(settings.repositories.rename(&listed, "Submodule"), Ok(()));
			assert_eq!(settings.repositories.set_group(&listed, Some("Work")), Ok(()));
			settings.allowed = vec![
				Allowed { folder: inner.clone(), programs: vec![program("filter.crypt.clean", "cat")] },
				// of a repository that stood inside the new place once
				Allowed { folder: arrived.clone(), programs: vec![program("core.sshcommand", "left behind")] },
			];
			settings.toggle(&inner, "Branches/feature");
			settings.toggle(&arrived, "Branches/left behind");
			settings.save(&sandbox.settings_file()).expect("saved");
			assert_eq!(sandbox.moved(disk, &outer, &to, &mut settings), Ok(Vec::new()), "{disk:?}");
			assert_eq!(
				settings.repositories.listed(),
				[
					Listed { folder: Folder::of(&to), name: String::from("outer"), group: None },
					Listed { folder: Folder::of(&arrived), name: String::from("Submodule"), group: Some(String::from("Work")) },
				],
				"{disk:?}"
			);
			let missing = settings.repositories.listed().iter();
			assert_eq!(missing.map(|listed| listed.folder.is_missing()).collect::<Vec<_>>(), [false, false], "{disk:?}");
			// the submodule may run what it was allowed and nothing that was allowed there before
			assert_eq!(
				settings.allowed,
				[Allowed { folder: arrived.clone(), programs: vec![program("filter.crypt.clean", "cat")] }],
				"{disk:?}"
			);
			assert!(settings.is_toggled(&arrived, "Branches/feature"), "{disk:?}");
			assert!(!settings.is_toggled(&arrived, "Branches/left behind"), "{disk:?}");
			assert_eq!(settings.folders.len(), 1, "{disk:?}");
			assert_eq!(Settings::load(&sandbox.settings_file()), Ok(settings.clone()), "{disk:?}");
			let reopened = Repository::open(&arrived, Arc::clone(sandbox.runner()), &settings.allowed);
			assert!(smol::block_on(reopened).is_ok(), "the permission stayed behind: {disk:?}");
		}
	}

	#[test]
	fn walk_test_kill_at_any_step_of_the_way_to_another_disk_leaves_the_listed_folder_whole() {
		let steps = Step::TO_ANOTHER_DISK;
		let kills = (0..=steps.len()).flat_map(|taken| [(taken, false), (taken, true)]);
		// after the last step there is none to write down
		for (taken, wrote_the_next) in kills.take(steps.len() * 2 + 1) {
			let at = format!("after {taken} steps, with the next one written down: {wrote_the_next}");
			let sandbox = Sandbox::new();
			let from = sandbox.rich("project");
			let linked = sandbox.linked_tree(&from, "linked", "other");
			let parent = sandbox.other_folder();
			let to = parent.join("project");
			let mut settings = sandbox.listing(&[&from]);
			let whole = Sandbox::manifest(&from);
			let written = wrote_the_next.then(|| steps[taken]);
			assert_eq!(sandbox.killed((&from, &to), &mut settings, &steps[..taken], written), Ok(()), "{at}");
			// the app is gone, and with it what it had in memory
			drop(settings);
			// whatever the settings on disk name at that moment is a whole repository
			let listed = if taken >= 3 { &to } else { &from };
			assert_eq!(&sandbox.listed_on_disk(), listed, "{at}");
			assert_eq!(Sandbox::manifest(listed), whole, "{at}");
			let (settings, found) = sandbox.restarted();
			let left = match taken {
				// the copy got its name and the list never heard of it
				2 => vec![Remains::Copy(Folder::of(&to))],
				// the list names the copy, and the original was not removed
				3 => vec![Remains::Original(Folder::of(&from))],
				_ => Vec::new(),
			};
			assert_eq!(found, Ok(left), "{at}");
			assert_eq!(&sandbox.listed_on_disk(), listed, "{at}");
			assert_eq!(Sandbox::manifest(listed), whole, "{at}");
			// a copy that was not put into place is gone, and nothing else is: neither a copy that got its name
			// nor an original that the list no longer names
			let arrived: &[&str] = if taken >= 2 { &["project"] } else { &[] };
			assert_eq!(Sandbox::names_in(&parent), arrived, "{at}");
			if taken >= 2 {
				assert_eq!(Sandbox::manifest(&to), whole, "{at}");
			}
			if taken <= 3 {
				assert_eq!(Sandbox::manifest(&from), whole, "{at}");
			} else {
				assert!(from.symlink_metadata().is_err(), "{at}");
			}
			assert_eq!(Sandbox::names_in(&sandbox.root().join("support")), ["settings.json"], "{at}");
			// the linked tree works with the repository that the list names
			assert_eq!(sandbox.repository_of(&linked), listed.join(".git"), "{at}");
			// and nothing that the kill left holds up the next move
			if taken < 2 {
				let mut settings = settings;
				assert_eq!(sandbox.moved(Disk::Other, &from, &to, &mut settings), Ok(Vec::new()), "{at}");
				assert_eq!(Sandbox::manifest(&to), whole, "{at}");
			}
		}
	}

	#[test]
	fn recover_test_copy_that_was_cut_short_goes_and_what_is_left_of_an_original_stays() {
		let sandbox = Sandbox::new();
		let from = sandbox.rich("project");
		let parent = sandbox.other_folder();
		let to = parent.join("project");
		let mut settings = sandbox.listing(&[&from]);
		let whole = Sandbox::manifest(&from);
		// killed in the middle of the copy
		let steps = Step::TO_ANOTHER_DISK;
		assert_eq!(sandbox.killed((&from, &to), &mut settings, &[], Some(Step::Copying)), Ok(()));
		let partial = parent.join("project.gooey-partial");
		fs::create_dir_all(partial.join("deep/0")).expect("new folders");
		fs::write(partial.join("file"), "half of i").expect("written");
		// half a copy that can't be cleared away is said at every start until it can
		// a folder in it that is closed to writing is the app's own to open, so what keeps it here is a rule of
		// the folder around it
		fs::set_permissions(partial.join("deep"), Permissions::from_mode(0o500)).expect("a mode");
		Sandbox::ruled(&parent, &["+a", "everyone deny delete_child"]);
		let found = sandbox.restarted().1;
		Sandbox::ruled(&parent, &["-N"]);
		assert_eq!(found, Err(MoveError::Stopped(partial.clone(), ErrorKind::PermissionDenied)));
		assert_eq!(Sandbox::names_in(&sandbox.root().join("support")), ["moving.journal", "settings.json"]);
		let (mut settings, found) = sandbox.restarted();
		assert_eq!(found, Ok(Vec::new()));
		assert_eq!(Sandbox::names_in(&parent), [""; 0]);
		assert_eq!(Sandbox::manifest(&from), whole);
		assert_eq!(sandbox.listed_on_disk(), from);
		// killed in the middle of removing the original
		assert_eq!(sandbox.killed((&from, &to), &mut settings, &steps[..3], Some(Step::Removing)), Ok(()));
		fs::remove_file(from.join("file")).expect("removed");
		fs::remove_dir_all(from.join(".git/objects")).expect("removed");
		let left = Sandbox::manifest(&from);
		let (_, found) = sandbox.restarted();
		assert_eq!(found, Ok(vec![Remains::Original(Folder::of(&from))]));
		assert_eq!(sandbox.listed_on_disk(), to);
		assert_eq!(Sandbox::manifest(&to), whole);
		assert_eq!(Sandbox::manifest(&from), left, "a start removed something");
		// what was found is said once
		assert_eq!(sandbox.restarted().1, Ok(Vec::new()));
	}

	#[test]
	fn recover_test_list_follows_a_repository_that_one_rename_or_git_took_elsewhere_before_the_kill() {
		let ways: [(&[Step], bool, &str, Option<&str>); 4] = [
			(&Step::ON_ONE_DISK, false, "project", None),
			(&Step::OF_A_LINKED_TREE, true, "project", None),
			// a new name that is the old one in other letters or with its accent written another way, which a
			// disk with one name for both answers to before the rename and after it
			(&Step::ON_ONE_DISK, false, "project", Some("PROJECT")),
			(&Step::ON_ONE_DISK, false, "caf\u{e9}", Some("cafe\u{301}")),
		];
		for (steps, moves_the_linked_tree, name, respelled) in ways {
			let kills = (0..=steps.len()).flat_map(|taken| [(taken, false), (taken, true)]);
			for (taken, wrote_the_next) in kills.take(steps.len() * 2 + 1) {
				let at = format!("{steps:?} after {taken}, next written down: {wrote_the_next}, to {respelled:?}");
				let sandbox = Sandbox::new();
				let main = sandbox.rich(name);
				let linked = sandbox.linked_tree(&main, "linked", "other");
				let from = if moves_the_linked_tree { &linked } else { &main };
				let to = match respelled {
					Some(respelled) => sandbox.root().join(respelled),
					None => sandbox.other_folder().join("project"),
				};
				let mut settings = sandbox.listing(&[from]);
				let listed = Folder::of(from);
				assert_eq!(settings.repositories.rename(&listed, "Mine"), Ok(()));
				assert_eq!(settings.repositories.set_group(&listed, Some("Work")), Ok(()));
				settings.toggle(from, "Branches/feature");
				settings.save(&sandbox.settings_file()).expect("saved");
				let (whole, git) = (Sandbox::manifest(from), sandbox.snapshot(from));
				let written = wrote_the_next.then(|| steps[taken]);
				assert_eq!(sandbox.killed((from, &to), &mut settings, &steps[..taken], written), Ok(()), "{at}");
				drop(settings);
				let (settings, found) = sandbox.restarted();
				assert_eq!(found, Ok(Vec::new()), "{at}");
				let now = if taken >= 1 { &to } else { from };
				assert_eq!(
					settings.repositories.listed(),
					[Listed { folder: Folder::of(now), name: String::from("Mine"), group: Some(String::from("Work")) }],
					"{at}"
				);
				assert!(settings.is_toggled(now, "Branches/feature"), "{at}");
				assert_eq!(Settings::load(&sandbox.settings_file()), Ok(settings), "{at}");
				assert_eq!(Sandbox::manifest(now), whole, "{at}");
				assert_eq!(sandbox.snapshot(now), git, "{at}");
				// the disk has the old name only for as long as the repository has it
				let old_name = from.file_name().expect("a name");
				let names = Sandbox::names_in(sandbox.root());
				assert_eq!(names.iter().any(|name| name == old_name), taken == 0, "{at}");
				// the linked tree and its repository find each other wherever the two are now
				let (main, linked) = match (moves_the_linked_tree, taken >= 1) {
					(false, true) => (&to, &linked),
					(true, true) => (&main, &to),
					(_, false) => (&main, &linked),
				};
				let repository = sandbox.repository_of(linked);
				// git writes no name anew that still leads to the repository, so the folder is asked for its
				// spelling
				let repository = match respelled {
					Some(_) => fs::canonicalize(repository).expect("a folder that is there"),
					None => repository,
				};
				assert_eq!(repository, main.join(".git"), "{at}");
				assert_eq!(sandbox.trees_of(main), [main.as_path(), linked], "{at}");
				assert_eq!(Sandbox::names_in(&sandbox.root().join("support")), ["settings.json"], "{at}");
			}
		}
	}

	#[test]
	fn recover_test_working_tree_inside_the_repository_is_found_again_after_a_kill() {
		let kills: [(&[Step], usize); 4] =
			[(&Step::ON_ONE_DISK, 1), (&Step::ON_ONE_DISK, 2), (&Step::TO_ANOTHER_DISK, 3), (&Step::TO_ANOTHER_DISK, 4)];
		for (steps, taken) in kills {
			let at = format!("{steps:?} after {taken}");
			let sandbox = Sandbox::new();
			let main = sandbox.with_other_branch("main");
			let inside = sandbox.linked_tree(&main, "main/trees/inside", "other");
			fs::write(inside.join("not committed"), "work\n").expect("written");
			let to = sandbox.other_folder().join("main");
			let mut settings = sandbox.listing(&[&main]);
			let held = sandbox.held_by(&inside);
			assert_eq!(sandbox.killed((&main, &to), &mut settings, &steps[..taken], None), Ok(()), "{at}");
			let (_, found) = sandbox.restarted();
			// a copy whose original was not removed yet has it beside it
			let left = match main.symlink_metadata() {
				Ok(_) => vec![Remains::Original(Folder::of(&main))],
				Err(_) => Vec::new(),
			};
			assert_eq!(left.len(), usize::from(taken == 3), "{at}");
			assert_eq!(found, Ok(left), "{at}");
			let arrived = to.join("trees/inside");
			assert_eq!(sandbox.repository_of(&arrived), to.join(".git"), "{at}");
			assert_eq!(sandbox.held_by(&arrived), held, "{at}");
			assert_eq!(sandbox.trees_of(&to), [to.as_path(), &arrived], "{at}");
		}
	}

	#[test]
	fn recover_test_link_that_the_list_names_is_no_sign_that_the_repository_stayed() {
		let sandbox = Sandbox::new();
		let real = sandbox.rich("project");
		let link = sandbox.root().join("link");
		symlink(&real, &link).expect("linked");
		let to = sandbox.other_folder().join("project");
		let mut settings = sandbox.listing(&[&link]);
		let whole = Sandbox::manifest(&real);
		// killed between the one rename and the save of the list
		assert_eq!(sandbox.killed((&link, &to), &mut settings, &[Step::Renaming], None), Ok(()));
		assert_eq!(link.read_link().expect("the link is there"), real);
		assert_eq!(sandbox.restarted().1, Ok(Vec::new()));
		assert_eq!(sandbox.listed_on_disk(), to);
		assert_eq!(Sandbox::manifest(&to), whole);
	}

	#[test]
	fn recover_test_notes_that_say_nothing_or_are_of_a_move_that_still_runs_change_nothing() {
		let sandbox = Sandbox::new();
		let from = sandbox.rich("project");
		let other = sandbox.committed("other", &[("file", b"1\n")]);
		let parent = sandbox.other_folder();
		let to = parent.join("project");
		let settings = sandbox.held(&sandbox.listing(&[&from, &other]));
		let saved = fs::read(sandbox.settings_file()).expect("readable");
		let whole = Sandbox::manifest(&from);
		let notes = Journal::beside(&sandbox.settings_file());
		assert_eq!(sandbox.restarted().1, Ok(Vec::new()), "there are no notes");
		// what a kill leaves of the first line, and words that are no notes of the app
		for cut_short in [
			&b""[..],
			b"[\"copying\",{\"from\":\"/a",
			b"not json\n\n",
			b"[\"flying\",{}]\n",
			b"[\"copying\",{\"from\":\"relative\",\"to\":\"/b\",\"real_from\":\"/a\",\"real_to\":\"/b\",\"trees\":[],\"along\":[]}]\n",
		] {
			fs::write(&notes, cut_short).expect("written");
			assert_eq!(sandbox.restarted().1, Ok(Vec::new()));
			assert!(notes.symlink_metadata().is_err(), "the notes are still there");
		}
		// a move that still runs, in this app or in a second one, with its copy made and not yet in place
		let file = sandbox.settings_file();
		let moving = Move { from: Folder::of(&from), to: Folder::of(&to) };
		let begun = smol::block_on(moving.begin(sandbox.runner(), &settings));
		let mut underway = begun.expect("a move that begins");
		assert_eq!(smol::block_on(underway.walk(&[Step::Copying])), Ok(()));
		assert_eq!(sandbox.restarted().1, Ok(Vec::new()));
		assert_eq!(Sandbox::names_in(&parent), ["project.gooey-partial"]);
		assert_eq!(Sandbox::manifest(&parent.join("project.gooey-partial")), whole);
		// the notes are for my eyes only, and hold no more than the folders and the step
		let written = fs::read_to_string(&notes).expect("the notes are still there");
		assert_eq!(written.lines().count(), 1, "{written}");
		assert!(written.starts_with("[\"copying\",{"), "{written}");
		assert!(!written.contains("hunter2"), "{written}");
		let mode = fs::metadata(&notes).expect("metadata").permissions().mode();
		assert_eq!(mode & 0o777, 0o600);
		// no second move starts beside it
		let mut second = Settings::load(&file).expect("settings that load");
		let elsewhere = parent.join("other");
		assert_eq!(sandbox.moved(Disk::Same, &other, &elsewhere, &mut second), Err(MoveError::Unfinished));
		assert!(other.join("file").exists() && elsewhere.symlink_metadata().is_err());
		// and the move that runs comes to its end as if nobody had looked
		assert_eq!(smol::block_on(underway.walk(&Step::after_copying())), Ok(()));
		drop(underway);
		assert_eq!(Sandbox::manifest(&to), whole);
		assert!(from.symlink_metadata().is_err());
		assert_ne!(fs::read(&file).expect("readable"), saved);
		assert_eq!(sandbox.listed_on_disk_all(), [to, other]);
	}

	impl Sandbox {
		fn listed_on_disk_all(&self) -> Vec<PathBuf> {
			let settings = Settings::load(&self.settings_file()).expect("settings that load");
			let listed = settings.repositories.listed().iter();
			listed.map(|listed| PathBuf::from(AsRef::<Path>::as_ref(&listed.folder))).collect()
		}
	}

	impl Step {
		fn after_copying() -> [Self; 4] {
			[Self::Placing, Self::Listing, Self::Removing, Self::Repairing]
		}
	}

	#[test]
	fn carry_out_on_test_copy_that_can_not_be_whole_is_taken_away_and_the_original_stays_listed() {
		let sandbox = Sandbox::new();
		let from = sandbox.rich("project");
		let parent = sandbox.other_folder();
		let to = parent.join("project");
		let mut settings = sandbox.listing(&[&from]);
		let saved = fs::read(sandbox.settings_file()).expect("readable");
		let whole = Sandbox::manifest(&from);
		let mode = |path: &Path, mode: u32| {
			fs::set_permissions(path, Permissions::from_mode(mode)).expect("a mode that can be set");
		};
		// a file that can't be read, deep among files that can, which stops a copy in the middle as a full disk
		// does
		let closed = from.join("deep/0/1/closed");
		fs::write(&closed, "nobody may read this").expect("written");
		mode(&closed, 0o000);
		let unreadable = sandbox.moved(Disk::Other, &from, &to, &mut settings);
		mode(&closed, 0o600);
		assert_eq!(unreadable, Err(MoveError::Stopped(closed.clone(), ErrorKind::PermissionDenied)));
		assert_eq!(Sandbox::names_in(&parent), [""; 0]);
		assert_eq!(fs::read(&closed).expect("readable"), b"nobody may read this");
		fs::remove_file(&closed).expect("removed");
		// a folder that can't be looked into
		let sealed = from.join("folder");
		mode(&sealed, 0o000);
		let unlisted = sandbox.moved(Disk::Other, &from, &to, &mut settings);
		mode(&sealed, 0o710);
		assert_eq!(unlisted, Err(MoveError::Stopped(sealed, ErrorKind::PermissionDenied)));
		assert_eq!(Sandbox::names_in(&parent), [""; 0]);
		// a mode that a copy does not keep: the system takes this mark off every file it copies
		let marked = from.join("run");
		mode(&marked, 0o4755);
		assert_eq!(sandbox.moved(Disk::Other, &from, &to, &mut settings), Err(MoveError::Differs(marked.clone())));
		assert_eq!(fs::metadata(&marked).expect("metadata").mode() & 0o7777, 0o4755);
		mode(&marked, 0o755);
		assert_eq!(Sandbox::names_in(&parent), [""; 0]);
		assert_eq!(Sandbox::manifest(&from), whole);
		// things that are no file, no folder and no link, of which there is no copy
		let pipe = from.join("deep/pipe");
		let made = std::process::Command::new("mkfifo").arg(&pipe).status();
		assert!(made.expect("mkfifo runs").success());
		assert_eq!(sandbox.moved(Disk::Other, &from, &to, &mut settings), Err(MoveError::NoCopyOf(pipe.clone())));
		fs::remove_file(&pipe).expect("removed");
		let socket = from.join("s");
		let listening = UnixListener::bind(&socket).expect("a socket");
		assert_eq!(sandbox.moved(Disk::Other, &from, &to, &mut settings), Err(MoveError::NoCopyOf(socket.clone())));
		assert_eq!(Sandbox::names_in(&parent), [""; 0]);
		assert_eq!(fs::read(sandbox.settings_file()).expect("readable"), saved);
		assert_eq!(Sandbox::names_in(&sandbox.root().join("support")), ["settings.json"]);
		// one rename on the same disk takes such a thing along like everything else
		assert_eq!(sandbox.moved(Disk::Same, &from, &to, &mut settings), Ok(Vec::new()));
		assert!(to.join("s").symlink_metadata().is_ok());
		drop(listening);
		fs::remove_file(to.join("s")).expect("removed");
		assert_eq!(Sandbox::manifest(&to), whole);
	}

	#[test]
	fn carry_out_on_test_folder_that_is_closed_to_writing_arrives_whole_and_what_stays_behind_is_said() {
		let sandbox = Sandbox::new();
		let from = sandbox.committed("project", &[("file", b"1\n")]);
		fs::create_dir(from.join("sealed")).expect("a new folder");
		fs::write(from.join("sealed/inside"), "work\n").expect("written");
		let seal = |folder: &Path, mode: u32| {
			fs::set_permissions(folder.join("sealed"), Permissions::from_mode(mode)).expect("a mode that can be set");
		};
		seal(&from, 0o555);
		let to = sandbox.other_folder().join("project");
		let mut settings = sandbox.listing(&[&from]);
		let whole = Sandbox::manifest(&from);
		let moved = sandbox.moved(Disk::Other, &from, &to, &mut settings);
		let (arrived, left) = (Sandbox::manifest(&to), Sandbox::manifest(&from));
		for folder in [&from, &to] {
			seal(folder, 0o755);
		}
		assert_eq!(moved, Ok(vec![Remains::Original(Folder::of(&from))]));
		assert_eq!(arrived, whole);
		// nothing can be taken out of such a folder, so it is all that is left
		assert_eq!(left.keys().collect::<Vec<_>>(), [Path::new("sealed"), Path::new("sealed/inside")]);
		assert_eq!(sandbox.listed_on_disk(), to);
	}

	#[test]
	fn differing_test_every_way_in_which_a_copy_is_not_the_original_is_found() {
		let sandbox = Sandbox::new();
		let large = Tree::CHUNK as usize * 2 + 1;
		let flip = |file: &Path, at: usize| {
			let mut content = fs::read(file).expect("readable");
			content[at] ^= 1;
			fs::write(file, content).expect("written");
		};
		let mode = |path: &Path, mode: u32| {
			fs::set_permissions(path, Permissions::from_mode(mode)).expect("a mode that can be set");
		};
		let twin = sandbox.root().join("twin");
		fs::write(&twin, "one\ntwo\n").expect("written");
		let tag = |path: &Path| Sandbox::tagged(path, "com.example.tag", b"red");
		type Change<'change> = &'change dyn Fn(&Path);
		let changes: [(&str, Change); 21] = [
			("file", &tag),
			("folder", &tag),
			// the attribute of a link is its own, and what it leads to has none
			("link", &tag),
			("file", &|file| flip(file, 0)),
			("large", &|file| flip(file, large - 1)),
			("large", &|file| flip(file, Tree::CHUNK as usize)),
			("large", &|file| flip(file, Tree::CHUNK as usize - 1)),
			("file", &|file| fs::write(file, "one\nmore\n").expect("written")),
			("file", &|file| fs::write(file, "").expect("written")),
			("file", &|file| mode(file, 0o755)),
			("folder", &|folder| mode(folder, 0o700)),
			("link", &|link| {
				fs::remove_file(link).expect("removed");
				symlink("folder", link).expect("linked");
			}),
			// words that lead to the same place in another spelling are other words, and a slash at the end leads
			// nowhere where a file stands
			("link", &|link| {
				fs::remove_file(link).expect("removed");
				symlink("file/", link).expect("linked");
			}),
			("link", &|link| {
				fs::remove_file(link).expect("removed");
				symlink("./file", link).expect("linked");
			}),
			// a link to a file with the very same bytes is still a link
			("file", &|file| {
				fs::remove_file(file).expect("removed");
				symlink(&twin, file).expect("linked");
			}),
			("file", &|file| {
				fs::remove_file(file).expect("removed");
				fs::create_dir(file).expect("a new folder");
			}),
			("folder/new", &|new| fs::write(new, "").expect("written")),
			("folder/new", &|new| fs::create_dir(new).expect("a new folder")),
			("folder/inside", &|file| fs::remove_file(file).expect("removed")),
			("empty folder", &|folder| fs::remove_dir(folder).expect("removed")),
			(".hidden", &|file| fs::write(file, "").expect("written")),
		];
		for (number, (name, change)) in changes.into_iter().enumerate() {
			let original = sandbox.root().join(format!("original {number}"));
			let copy = sandbox.root().join(format!("copy {number}"));
			for folder in ["folder", "empty folder"] {
				fs::create_dir_all(original.join(folder)).expect("new folders");
			}
			fs::write(original.join("file"), "one\ntwo\n").expect("written");
			fs::write(original.join("folder/inside"), "inside\n").expect("written");
			fs::write(original.join("large"), vec![7; large]).expect("written");
			symlink("file", original.join("link")).expect("linked");
			assert_eq!(Tree::duplicate(&original, &copy), Ok(()));
			assert_eq!(Tree::differing(&original, &copy), Ok(None), "{number}");
			change(&original.join(name));
			// seen from either side, and the copy is the one that is looked at
			for (one, other) in [(&original, &copy), (&copy, &original)] {
				assert_eq!(Tree::differing(one, other), Ok(Some(one.join(name))), "{number} {name}");
			}
		}
	}

	#[test]
	fn differing_test_mark_of_a_download_that_the_other_disk_words_anew_is_no_difference() {
		const MARK: &str = "com.apple.quarantine";
		let sandbox = Sandbox::new();
		let (original, copy) = (sandbox.root().join("one"), sandbox.root().join("other"));
		fs::create_dir_all(original.join("folder")).expect("new folders");
		fs::write(original.join("file"), "downloaded\n").expect("written");
		let marked = ["file", "folder"];
		for name in marked {
			let value = b"0083;65000000;Google Chrome;5F1B";
			Sandbox::tagged(&original.join(name), MARK, value);
		}
		assert_eq!(Tree::duplicate(&original, &copy), Ok(()));
		for name in marked {
			let arrived = Tree::attributes(&copy.join(name)).expect("readable");
			assert!(arrived.contains_key(OsStr::new(MARK)), "{name}");
			// what macos makes of the mark while it copies a file to a real second disk
			Sandbox::tagged(&copy.join(name), MARK, b"0083;6b2ff503;;5F1B");
		}
		assert_eq!(Tree::differing(&original, &copy), Ok(None));
		// whatever else the disk keeps for the same file still counts
		Sandbox::tagged(&copy.join("file"), "com.example.tag", b"red");
		assert_eq!(Tree::differing(&original, &copy), Ok(Some(original.join("file"))));
		Sandbox::tagged(&original.join("file"), "com.example.tag", b"red");
		Tree::remove_copied(&original, &copy);
		assert!(!Tree::is_there(&original));
	}

	#[test]
	fn walk_test_what_was_written_to_the_original_after_it_was_compared_does_not_go_with_it() {
		let sandbox = Sandbox::new();
		let from = sandbox.rich("project");
		let outside = sandbox.root().join("outside");
		fs::create_dir(&outside).expect("a new folder");
		fs::write(outside.join("inside"), "inside\n").expect("written");
		let to = sandbox.other_folder().join("project");
		let settings = sandbox.held(&sandbox.listing(&[&from]));
		let whole = Sandbox::manifest(&from);
		let moving = Move { from: Folder::of(&from), to: Folder::of(&to) };
		let remains = smol::block_on(async {
			let mut underway = moving.begin(sandbox.runner(), &settings).await?;
			underway.walk(&Step::TO_ANOTHER_DISK[..3]).await?;
			// an editor saves a file, a file is new, git writes, and a folder becomes a link to a folder that
			// holds a file of the same name with the same bytes
			fs::write(from.join("file"), "edited after the copy was made").expect("written");
			fs::write(from.join("new work"), "work\n").expect("written");
			fs::write(from.join(".git/ORIG_HEAD"), "written by git since\n").expect("written");
			fs::remove_file(from.join("folder/inside")).expect("removed");
			fs::remove_dir(from.join("folder")).expect("removed");
			symlink(&outside, from.join("folder")).expect("linked");
			underway.walk(&Step::TO_ANOTHER_DISK[3..]).await?;
			Ok::<_, MoveError>(underway.remains.clone())
		});
		assert_eq!(remains, Ok(vec![Remains::Original(Folder::of(&from))]));
		let left = Sandbox::manifest(&from);
		assert_eq!(
			left.keys().collect::<Vec<_>>(),
			[".git", ".git/ORIG_HEAD", "file", "folder", "new work"].map(Path::new)
		);
		assert_eq!(fs::read(from.join("file")).expect("readable"), b"edited after the copy was made");
		assert_eq!(fs::read(outside.join("inside")).expect("the file outside is still there"), b"inside\n");
		assert_eq!(Sandbox::manifest(&to), whole);
		assert_eq!(sandbox.listed_on_disk(), to);
	}

	#[test]
	fn walk_test_what_came_to_stand_in_the_way_while_the_copy_was_made_stops_the_move() {
		let sandbox = Sandbox::new();
		let from = sandbox.rich("project");
		let parent = sandbox.other_folder();
		let to = parent.join("project");
		let settings = sandbox.held(&sandbox.listing(&[&from]));
		let saved = fs::read(sandbox.settings_file()).expect("readable");
		let whole = Sandbox::manifest(&from);
		let file = sandbox.settings_file();
		let moving = Move { from: Folder::of(&from), to: Folder::of(&to) };
		// git sets to work on the original after the move looked at it, and its lock would arrive as a file
		// that nobody ever takes away
		let lock = from.join(".git/index.lock");
		let locked = smol::block_on(async {
			let mut underway = moving.begin(sandbox.runner(), &settings).await?;
			fs::write(&lock, "of a git that started meanwhile").expect("written");
			underway.walk(&Step::TO_ANOTHER_DISK).await
		});
		assert_eq!(locked, Err(MoveError::Stays(Stays::IndexLocked)));
		assert_eq!(fs::read(&lock).expect("the lock is still there"), b"of a git that started meanwhile");
		fs::remove_file(&lock).expect("the lock of the test itself");
		assert_eq!(Sandbox::names_in(&parent), [""; 0]);
		// something takes the name of the new place while the copy is made, be it an empty folder
		let taken = smol::block_on(async {
			let mut underway = moving.begin(sandbox.runner(), &settings).await?;
			underway.walk(&[Step::Copying]).await?;
			fs::create_dir(&to).expect("a new folder");
			underway.walk(&Step::after_copying()).await
		});
		assert_eq!(taken, Err(MoveError::Exists));
		assert_eq!(Sandbox::names_in(&parent), ["project"]);
		assert_eq!(Sandbox::names_in(&to), [""; 0]);
		// and on the way of one rename, which by itself would take the place of an empty folder without a word
		fs::remove_dir(&to).expect("removed");
		let taken = smol::block_on(async {
			let mut underway = moving.begin(sandbox.runner(), &settings).await?;
			fs::create_dir(&to).expect("a new folder");
			underway.walk(&Step::ON_ONE_DISK).await
		});
		assert_eq!(taken, Err(MoveError::Exists));
		assert_eq!(Sandbox::names_in(&parent), ["project"]);
		assert_eq!(Sandbox::names_in(&to), [""; 0]);
		assert_eq!(Sandbox::manifest(&from), whole);
		assert_eq!(fs::read(&file).expect("readable"), saved);
		assert_eq!(Sandbox::names_in(&sandbox.root().join("support")), ["settings.json"]);
	}

	#[test]
	fn resume_test_notes_of_a_move_that_was_killed_are_free_at_once_also_while_programs_are_started() {
		let sandbox = Sandbox::new();
		let file = sandbox.settings_file();
		fs::create_dir(sandbox.root().join("support")).expect("a new folder");
		let done = std::sync::atomic::AtomicBool::new(false);
		let mut taken_for_running = 0;
		thread::scope(|scope| {
			// a program that is being started has for an instant every file that the app has open
			for _ in 0..4 {
				scope.spawn(|| {
					while !done.load(std::sync::atomic::Ordering::Relaxed) {
						sandbox.git(sandbox.root(), &["version"]);
					}
				});
			}
			for _ in 0..300 {
				let running = Journal::begin(&file).expect("notes that begin");
				thread::sleep(std::time::Duration::from_micros(300));
				drop(running);
				// the next start looks at them and can't finish, and the one after that looks again
				for _ in 0..2 {
					let found = Journal::resume(&file).expect("notes that can be looked for");
					taken_for_running += usize::from(found.is_none());
				}
				fs::remove_file(Journal::beside(&file)).expect("removed");
			}
			done.store(true, std::sync::atomic::Ordering::Relaxed);
		});
		assert_eq!(taken_for_running, 0, "times that a killed move looked like a running one");
	}

	#[test]
	fn recover_test_folder_of_somebody_else_at_the_new_place_is_never_taken_for_the_repository() {
		let program = NamedProgram { setting: String::from("filter.crypt.clean"), program: String::from("cat") };
		// the app is killed before it did the step it wrote down, and then something else gets the name
		let kills: [(&[Step], Step, bool); 5] = [
			(&[], Step::Renaming, false),
			(&[], Step::MovingWorktree, false),
			(&[], Step::Copying, false),
			(&[], Step::Copying, true),
			(&[Step::Copying], Step::Placing, false),
		];
		for (taken, written, original_is_gone) in kills {
			let sandbox = Sandbox::new();
			let from = sandbox.committed("project", &[("file", b"1\n")]);
			let parent = sandbox.other_folder();
			let to = parent.join("project");
			let mut settings = sandbox.listing(&[&from]);
			settings.allowed = vec![Allowed { folder: from.clone(), programs: vec![program.clone()] }];
			settings.save(&sandbox.settings_file()).expect("saved");
			let saved = fs::read(sandbox.settings_file()).expect("readable");
			assert_eq!(sandbox.killed((&from, &to), &mut settings, taken, Some(written)), Ok(()), "{written:?}");
			let foreign = sandbox.committed("other folder/project", &[("file", b"not mine\n")]);
			sandbox.git(&foreign, &["config", "filter.crypt.clean", "cat"]);
			// a move that makes no copy has no claim to the name that a copy has until it is whole
			let makes_a_copy = written >= Step::Copying;
			if !makes_a_copy {
				fs::create_dir(parent.join("project.gooey-partial")).expect("a new folder");
			}
			if original_is_gone {
				fs::rename(&from, sandbox.root().join("taken away")).expect("renamed");
			}
			let there = Sandbox::manifest(&foreign);
			let (settings, found) = sandbox.restarted();
			// nothing is said about a copy, the list names the old folder, and what the repository may run is
			// not handed to the one that is there
			assert_eq!(found, Ok(Vec::new()), "{written:?}");
			assert_eq!(sandbox.listed_on_disk(), from, "{written:?}");
			assert_eq!(settings.allowed[0].folder, from, "{written:?}");
			assert_eq!(fs::read(sandbox.settings_file()).expect("readable"), saved);
			assert_eq!(Sandbox::manifest(&foreign), there, "{written:?}");
			let left: &[&str] = if makes_a_copy { &["project"] } else { &["project", "project.gooey-partial"] };
			assert_eq!(Sandbox::names_in(&parent), left, "{written:?}");
			assert_eq!(Sandbox::names_in(&sandbox.root().join("support")), ["settings.json"], "{written:?}");
		}
	}

	#[test]
	fn carry_out_test_git_that_can_not_repair_is_said_and_the_move_stands() {
		// a git that does everything but this
		let all_but_repair = "case \"$*\" in *'worktree repair'*) echo 'fatal: no' >&2; exit 1;; esac\nexec git \"$@\"";
		for disk in Sandbox::BOTH_WAYS {
			let sandbox = Sandbox::with_program(all_but_repair);
			let from = sandbox.committed("project", &[("file", b"1\n")]);
			let killed = sandbox.committed("killed", &[("file", b"1\n")]);
			let parent = sandbox.other_folder();
			let mut settings = sandbox.listing(&[&from, &killed]);
			let whole = Sandbox::manifest(&from);
			let moved = sandbox.moved(disk, &from, &parent.join("project"), &mut settings);
			let Ok([Remains::Unrepaired(Failure::Refused(outcome))]) = moved.as_deref() else { panic!("{moved:?}") };
			assert_eq!(outcome.errors, b"fatal: no\n", "{disk:?}");
			assert_eq!(Sandbox::manifest(&parent.join("project")), whole, "{disk:?}");
			assert!(from.symlink_metadata().is_err(), "{disk:?}");
			// a start that picks up a move after the list was saved says the same, once
			let steps = &Step::ON_ONE_DISK[..2];
			let to = parent.join("killed");
			assert_eq!(sandbox.killed((&killed, &to), &mut settings, steps, None), Ok(()));
			let (_, found) = sandbox.restarted();
			let Ok([Remains::Unrepaired(Failure::Refused(outcome))]) = found.as_deref() else { panic!("{found:?}") };
			assert_eq!(outcome.errors, b"fatal: no\n", "{disk:?}");
			assert_eq!(sandbox.restarted().1, Ok(Vec::new()));
			assert_eq!(sandbox.listed_on_disk_all(), [parent.join("project"), to], "{disk:?}");
			assert_eq!(Sandbox::names_in(&sandbox.root().join("support")), ["settings.json"], "{disk:?}");
		}
	}

	#[test]
	fn carry_out_test_settings_that_can_not_be_saved_leave_the_repository_where_the_list_names_it() {
		// every way on which a repository goes elsewhere: one rename, a copy, and git for a linked tree
		let ways = [(Disk::Same, false), (Disk::Other, false), (Disk::Same, true)];
		for (disk, moves_the_linked_tree) in ways {
			let at = format!("{disk:?}, the linked tree moves: {moves_the_linked_tree}");
			let sandbox = Sandbox::new();
			let main = sandbox.rich("project");
			let linked = sandbox.linked_tree(&main, "linked", "other");
			// a tree in the tree, which git has to find wherever the move ends
			let inner = sandbox.linked_tree(&main, "linked/tree in a tree", "main~0");
			let from = if moves_the_linked_tree { &linked } else { &main };
			let other = sandbox.committed("other", &[("file", b"1\n")]);
			let parent = sandbox.other_folder();
			let to = parent.join("project");
			let mut settings = sandbox.listing(&[from, &other]);
			let before = settings.clone();
			let (whole, git) = (Sandbox::manifest(from), sandbox.snapshot(from));
			// a folder stands where a save writes first
			let in_the_way = sandbox.root().join("support/settings.json.unfinished");
			fs::create_dir(&in_the_way).expect("a new folder");
			let not_saved = SettingsError::Write(ErrorKind::IsADirectory);
			assert_eq!(sandbox.moved(disk, from, &to, &mut settings), Err(MoveError::TakenBack(not_saved)), "{at}");
			// the repository is whole where it was, and that is where the list names it, in the app and on disk
			assert_eq!(settings, before, "{at}");
			assert_eq!(Settings::load(&sandbox.settings_file()), Ok(before), "{at}");
			assert_eq!(Sandbox::manifest(from), whole, "{at}");
			assert_eq!(sandbox.snapshot(from), git, "{at}");
			assert_eq!(Sandbox::names_in(&parent), [""; 0], "{at}");
			for tree in [&linked, &inner] {
				assert_eq!(sandbox.repository_of(tree), main.join(".git"), "{at}");
			}
			assert_eq!(sandbox.trees_of(&main), [main.as_path(), &linked, &inner], "{at}");
			// nothing is left to pick up, so no other move is held up, and a start finds nothing to say
			assert_eq!(
				Sandbox::names_in(&sandbox.root().join("support")),
				["settings.json", "settings.json.unfinished"],
				"{at}"
			);
			assert_eq!(
				sandbox.moved(disk, &other, &parent.join("other"), &mut settings),
				Err(MoveError::TakenBack(not_saved)),
				"{at}"
			);
			assert!(other.join("file").exists(), "{at}");
			assert_eq!(sandbox.restarted().1, Ok(Vec::new()), "{at}");
			// and once the settings can be saved, the same move goes through
			fs::remove_dir(&in_the_way).expect("removed");
			assert_eq!(sandbox.moved(disk, from, &to, &mut settings), Ok(Vec::new()), "{at}");
			assert_eq!(Sandbox::manifest(&to), whole, "{at}");
			assert_eq!(sandbox.listed_on_disk_all(), [to, other], "{at}");
		}
	}

	#[test]
	fn walk_test_repository_that_can_not_be_taken_back_keeps_its_notes_for_the_next_start() {
		let sandbox = Sandbox::new();
		let from = sandbox.rich("project");
		let to = sandbox.other_folder().join("project");
		let settings = sandbox.held(&sandbox.listing(&[&from]));
		let whole = Sandbox::manifest(&from);
		let moving = Move { from: Folder::of(&from), to: Folder::of(&to) };
		let in_the_way = sandbox.root().join("support/settings.json.unfinished");
		let listed = smol::block_on(async {
			let mut underway = moving.begin(sandbox.runner(), &settings).await?;
			underway.walk(&[Step::Renaming]).await?;
			// the settings can't be saved, and something has the old name before the repository can have it back
			fs::create_dir(&in_the_way).expect("a new folder");
			fs::create_dir(&from).expect("a new folder");
			fs::write(from.join("of somebody else"), "work\n").expect("written");
			underway.walk(&[Step::Listing, Step::Repairing]).await
		});
		// the repository is at its new place, which is what is said, and nothing was put over anything
		let not_saved = SettingsError::Write(ErrorKind::IsADirectory);
		assert_eq!(listed, Err(MoveError::NotSaved(not_saved)));
		assert_eq!(Sandbox::manifest(&to), whole);
		assert_eq!(Sandbox::names_in(&from), ["of somebody else"]);
		assert_eq!(
			Sandbox::names_in(&sandbox.root().join("support")),
			["moving.journal", "settings.json", "settings.json.unfinished"]
		);
		// the next start can save, and has the list name the repository and not what has its old name
		drop(settings);
		fs::remove_dir(&in_the_way).expect("removed");
		assert_eq!(sandbox.restarted().1, Ok(vec![Remains::Original(Folder::of(&from))]));
		assert_eq!(sandbox.listed_on_disk(), to);
		assert_eq!(Sandbox::manifest(&to), whole);
		assert_eq!(Sandbox::names_in(&from), ["of somebody else"]);
	}

	#[test]
	fn walk_test_step_to_the_list_that_can_not_be_written_down_sends_the_repository_back() {
		let sandbox = Sandbox::new();
		let from = sandbox.rich("project");
		let parent = sandbox.other_folder();
		let to = parent.join("project");
		let settings = sandbox.held(&sandbox.listing(&[&from]));
		let saved = fs::read(sandbox.settings_file()).expect("readable");
		let whole = Sandbox::manifest(&from);
		let file = sandbox.settings_file();
		let moving = Move { from: Folder::of(&from), to: Folder::of(&to) };
		let listed = smol::block_on(async {
			let mut underway = moving.begin(sandbox.runner(), &settings).await?;
			underway.walk(&[Step::Renaming]).await?;
			// the notes take no more lines, as on a disk that is full
			underway.journal.file = File::open(&underway.journal.path).expect("notes to read");
			underway.walk(&[Step::Listing, Step::Repairing]).await
		});
		assert_eq!(listed, Err(MoveError::Journal(Errno::BADF.kind())));
		assert_eq!(Sandbox::manifest(&from), whole);
		assert_eq!(Sandbox::names_in(&parent), [""; 0]);
		assert_eq!(fs::read(&file).expect("readable"), saved);
		assert_eq!(Sandbox::names_in(&sandbox.root().join("support")), ["settings.json"]);
	}

	#[test]
	fn walk_test_what_the_app_does_with_its_settings_while_a_move_runs_is_kept() {
		let sandbox = Sandbox::new();
		let from = sandbox.rich("project");
		let other = sandbox.committed("other", &[("file", b"1\n")]);
		let to = sandbox.other_folder().join("project");
		let settings = sandbox.held(&sandbox.listing(&[&from]));
		let file = sandbox.settings_file();
		let moving = Move { from: Folder::of(&from), to: Folder::of(&to) };
		let moved = smol::block_on(async {
			let mut underway = moving.begin(sandbox.runner(), &settings).await?;
			underway.walk(&Step::TO_ANOTHER_DISK[..2]).await?;
			// a copy takes minutes, in which i open a folder of branches here and add a repository there
			{
				let mut mine = settings.newest();
				mine.toggle(&from, "Branches/feature");
				mine.repositories.add(Folder::of(&other));
				settings.edit(|held| *held = mine);
				settings.save().await.expect("saved");
			}
			underway.walk(&Step::TO_ANOTHER_DISK[2..]).await
		});
		assert_eq!(moved, Ok(()));
		let settings = settings.newest();
		assert!(settings.is_toggled(&to, "Branches/feature"));
		assert_eq!(settings.folders.len(), 1);
		let listed = settings.repositories.listed().iter();
		assert_eq!(listed.map(|listed| &listed.folder).collect::<Vec<_>>(), [&Folder::of(&to), &Folder::of(&other)]);
		assert_eq!(Settings::load(&file), Ok(settings));
	}

	#[test]
	fn recover_test_copy_whose_original_can_not_be_found_may_be_all_there_is_and_stays() {
		let kills: [(&[Step], Step); 2] = [(&[], Step::Copying), (&[Step::Copying], Step::Placing)];
		for (taken, written) in kills {
			let sandbox = Sandbox::new();
			let from = sandbox.rich("project");
			let parent = sandbox.other_folder();
			let to = parent.join("project");
			let partial = parent.join("project.gooey-partial");
			let mut settings = sandbox.listing(&[&from]);
			let saved = fs::read(sandbox.settings_file()).expect("readable");
			let whole = Sandbox::manifest(&from);
			assert_eq!(sandbox.killed((&from, &to), &mut settings, taken, Some(written)), Ok(()), "{written:?}");
			let is_whole = written == Step::Placing;
			if !is_whole {
				// killed in the middle of the copy
				fs::create_dir(&partial).expect("a new folder");
				fs::write(partial.join("file"), "half of i").expect("written");
			}
			let copied = Sandbox::manifest(&partial);
			assert_eq!(copied == whole, is_whole, "{written:?}");
			// the disk of the original fails, or somebody takes the folder away
			let away = sandbox.root().join("taken away");
			fs::rename(&from, &away).expect("renamed");
			let left = vec![Remains::Unplaced { original: Folder::of(&from), copy: partial.clone(), whole: is_whole }];
			// that is said at every start, and nothing is removed, the notes neither
			for _ in 0..2 {
				assert_eq!(sandbox.restarted().1, Ok(left.clone()), "{written:?}");
				assert_eq!(Sandbox::manifest(&partial), copied, "{written:?}");
				assert_eq!(Sandbox::names_in(&parent), ["project.gooey-partial"], "{written:?}");
				assert_eq!(fs::read(sandbox.settings_file()).expect("readable"), saved);
				assert_eq!(
					Sandbox::names_in(&sandbox.root().join("support")),
					["moving.journal", "settings.json"],
					"{written:?}"
				);
			}
			// with the original back, the copy is one that nothing needs
			fs::rename(&away, &from).expect("renamed");
			assert_eq!(sandbox.restarted().1, Ok(Vec::new()), "{written:?}");
			assert_eq!(Sandbox::names_in(&parent), [""; 0], "{written:?}");
			assert_eq!(Sandbox::manifest(&from), whole, "{written:?}");
			assert_eq!(sandbox.listed_on_disk(), from, "{written:?}");
			assert_eq!(Sandbox::names_in(&sandbox.root().join("support")), ["settings.json"], "{written:?}");
		}
	}

	#[test]
	fn recover_test_new_place_on_a_disk_that_is_away_keeps_the_notes_until_it_is_back() {
		// one rename took the repository there and the list never heard of it, or a copy was made there and
		// never got its name
		let kills: [(&[Step], Option<Step>); 2] = [(&[Step::Renaming], None), (&[Step::Copying], Some(Step::Placing))];
		for (taken, written) in kills {
			let sandbox = Sandbox::new();
			let from = sandbox.rich("project");
			let disk = sandbox.other_folder();
			let to = disk.join("project");
			let mut settings = sandbox.listing(&[&from]);
			let whole = Sandbox::manifest(&from);
			assert_eq!(sandbox.killed((&from, &to), &mut settings, taken, written), Ok(()), "{taken:?}");
			let arrived = Sandbox::names_in(&disk);
			let away = sandbox.root().join("away");
			fs::rename(&disk, &away).expect("renamed");
			// nothing is taken for gone, nothing changes, and the notes stay, at every start
			for _ in 0..2 {
				assert_eq!(sandbox.restarted().1, Err(MoveError::OutOfSight(Folder::of(&from), Folder::of(&to))), "{taken:?}");
				assert_eq!(sandbox.listed_on_disk(), from, "{taken:?}");
				assert_eq!(Sandbox::names_in(&away), arrived, "{taken:?}");
				assert_eq!(
					Sandbox::names_in(&sandbox.root().join("support")),
					["moving.journal", "settings.json"],
					"{taken:?}"
				);
			}
			// the start with the disk back finishes it
			fs::rename(&away, &disk).expect("renamed");
			assert_eq!(sandbox.restarted().1, Ok(Vec::new()), "{taken:?}");
			let now = if written.is_none() { &to } else { &from };
			assert_eq!(&sandbox.listed_on_disk(), now, "{taken:?}");
			assert_eq!(Sandbox::manifest(now), whole, "{taken:?}");
			let left: &[&str] = if written.is_none() { &["project"] } else { &[] };
			assert_eq!(Sandbox::names_in(&disk), left, "{taken:?}");
			assert_eq!(Sandbox::names_in(&sandbox.root().join("support")), ["settings.json"], "{taken:?}");
		}
	}

	#[test]
	fn recover_test_old_folder_on_a_disk_that_is_away_is_said_and_not_taken_for_gone() {
		// killed after the copy got its name, and after the list named it
		for taken in [2, 3] {
			let sandbox = Sandbox::new();
			let disk = sandbox.root().join("old disk");
			fs::create_dir(&disk).expect("a new folder");
			let from = sandbox.rich("old disk/project");
			let to = sandbox.other_folder().join("project");
			let mut settings = sandbox.listing(&[&from]);
			let whole = Sandbox::manifest(&from);
			let steps = &Step::TO_ANOTHER_DISK[..taken];
			assert_eq!(sandbox.killed((&from, &to), &mut settings, steps, None), Ok(()), "{taken}");
			let listed = if taken == 3 { &to } else { &from };
			let away = sandbox.root().join("away");
			fs::rename(&disk, &away).expect("renamed");
			let (_, found) = sandbox.restarted();
			if taken == 3 {
				// the list names the copy, which is whole, and the folder that can't be looked at is said once
				assert_eq!(found, Ok(vec![Remains::Unseen(Folder::of(&from))]));
				assert_eq!(sandbox.restarted().1, Ok(Vec::new()));
			} else {
				// the list stays with the original, which may have work that the copy never got, and the
				// start with the disk back says what the copy is
				let unseen = MoveError::OutOfSight(Folder::of(&from), Folder::of(&to));
				assert_eq!(found, Err(unseen.clone()));
				assert_eq!(sandbox.restarted().1, Err(unseen));
				assert_eq!(sandbox.listed_on_disk(), from);
				assert_eq!(Sandbox::names_in(&sandbox.root().join("support")), ["moving.journal", "settings.json"]);
				fs::rename(&away, &disk).expect("renamed");
				let (_, found) = sandbox.restarted();
				assert_eq!(found, Ok(vec![Remains::Copy(Folder::of(&to))]));
				fs::rename(&disk, &away).expect("renamed");
			}
			assert_eq!(&sandbox.listed_on_disk(), listed, "{taken}");
			assert_eq!(Sandbox::names_in(&sandbox.root().join("support")), ["settings.json"], "{taken}");
			// and nothing was done to the copy or to the original, wherever that is
			assert_eq!(Sandbox::manifest(&to), whole, "{taken}");
			assert_eq!(Sandbox::manifest(&away.join("project")), whole, "{taken}");
		}
	}

	#[test]
	fn carry_out_on_test_copy_that_the_disk_can_not_be_told_to_write_down_costs_no_original() {
		let sandbox = Sandbox::new();
		let from = sandbox.rich("project");
		let parent = sandbox.other_folder();
		let to = parent.join("project");
		let mut settings = sandbox.listing(&[&from]);
		let saved = fs::read(sandbox.settings_file()).expect("readable");
		let whole = Sandbox::manifest(&from);
		// a folder that takes new names and can't be opened, so the disk can't be asked to write down what
		// arrived in it
		fs::set_permissions(&parent, Permissions::from_mode(0o300)).expect("a mode");
		let moved = sandbox.moved(Disk::Other, &from, &to, &mut settings);
		fs::set_permissions(&parent, Permissions::from_mode(0o700)).expect("open for cleanup");
		assert_eq!(moved, Err(MoveError::Stopped(parent.clone(), ErrorKind::PermissionDenied)));
		assert_eq!(Sandbox::names_in(&parent), [""; 0]);
		assert_eq!(Sandbox::manifest(&from), whole);
		assert_eq!(fs::read(sandbox.settings_file()).expect("readable"), saved);
		assert_eq!(Sandbox::names_in(&sandbox.root().join("support")), ["settings.json"]);
	}

	#[test]
	fn attributes_test_only_what_somebody_set_is_among_them_with_every_byte_of_it() {
		let sandbox = Sandbox::new();
		let file = sandbox.root().join("file");
		fs::write(&file, "content\n").expect("written");
		// what the system notes on a new file by itself is none of them
		assert_eq!(Tree::attributes(&file), Ok(BTreeMap::new()));
		let large = vec![7; 70_000];
		let set: [(&str, &[u8]); 3] =
			[("com.example.empty", b""), ("com.example.not text", &[0, 255, b'\n', 0]), ("com.example.large", &large)];
		for (name, value) in set {
			Sandbox::tagged(&file, name, value);
		}
		let named = set.map(|(name, value)| (OsString::from(name), value.to_vec()));
		assert_eq!(Tree::attributes(&file), Ok(BTreeMap::from(named)));
		// a link has its own, which are not those of the file that it leads to
		let link = sandbox.root().join("link");
		symlink(&file, &link).expect("linked");
		assert_eq!(Tree::attributes(&link), Ok(BTreeMap::new()));
		let missing = sandbox.root().join("missing");
		assert_eq!(Tree::attributes(&missing), Err(MoveError::Stopped(missing, ErrorKind::NotFound)));
	}

	#[test]
	fn carry_out_on_test_attributes_of_files_folders_and_links_arrive_with_the_copy() {
		let sandbox = Sandbox::new();
		let from = sandbox.committed("project", &[("file", b"1\n")]);
		fs::create_dir_all(from.join("folder/empty folder")).expect("new folders");
		fs::write(from.join("folder/inside"), "inside\n").expect("written");
		symlink("nowhere", from.join("link")).expect("linked");
		let tagged = ["", "file", "folder", "folder/empty folder", "link", ".git"];
		for name in tagged {
			Sandbox::tagged(&from.join(name), "com.example.tag", name.as_bytes());
		}
		// a folder that nothing can be written to has them all the same
		fs::set_permissions(from.join("folder"), Permissions::from_mode(0o555)).expect("a mode");
		let to = sandbox.other_folder().join("project");
		let mut settings = sandbox.listing(&[&from]);
		let moved = sandbox.moved(Disk::Other, &from, &to, &mut settings);
		for folder in [&from, &to] {
			let open = Permissions::from_mode(0o755);
			fs::set_permissions(folder.join("folder"), open).ok();
		}
		assert_eq!(moved, Ok(vec![Remains::Original(Folder::of(&from))]));
		for name in tagged {
			let tag = (OsString::from("com.example.tag"), name.as_bytes().to_vec());
			assert_eq!(Tree::attributes(&to.join(name)), Ok(BTreeMap::from([tag])), "{name:?}");
		}
		assert_eq!(Tree::attributes(&to.join("folder/inside")), Ok(BTreeMap::new()));
	}

	#[test]
	fn carry_out_test_move_back_is_a_move_like_any_other_and_leaves_everything_as_it_was() {
		let ways =
			[(Disk::Same, Disk::Same), (Disk::Other, Disk::Other), (Disk::Same, Disk::Other), (Disk::Other, Disk::Same)];
		for (there, back) in ways {
			let sandbox = Sandbox::new();
			let from = sandbox.rich("project");
			let linked = sandbox.linked_tree(&from, "linked", "other");
			fs::remove_file(sandbox.root().join("a hook ran")).expect("a hook ran when the test made the linked tree");
			let to = sandbox.other_folder().join("elsewhere");
			let mut settings = sandbox.listing(&[&linked, &from]);
			let listed = Folder::of(&from);
			assert_eq!(settings.repositories.rename(&listed, "Mine"), Ok(()));
			assert_eq!(settings.repositories.set_group(&listed, Some("Work")), Ok(()));
			settings.toggle(&from, "Branches/feature");
			settings.toggle(&linked, "Branches/feature");
			settings.save(&sandbox.settings_file()).expect("saved");
			let saved = fs::read(sandbox.settings_file()).expect("readable");
			let (whole, git) = (Sandbox::manifest(&from), sandbox.snapshot(&from));
			let in_the_linked_tree = sandbox.held_by(&linked);
			assert_eq!(sandbox.moved(there, &from, &to, &mut settings), Ok(Vec::new()), "{there:?}");
			assert_eq!(sandbox.moved(back, &to, &from, &mut settings), Ok(Vec::new()), "{there:?} {back:?}");
			assert_eq!(Sandbox::manifest(&from), whole, "{there:?} {back:?}");
			assert_eq!(sandbox.snapshot(&from), git, "{there:?} {back:?}");
			assert_eq!(sandbox.held_by(&linked), in_the_linked_tree);
			assert_eq!(sandbox.repository_of(&linked), from.join(".git"));
			assert_eq!(fs::read(sandbox.settings_file()).expect("readable"), saved);
			assert_eq!(Sandbox::names_in(&sandbox.root().join("other folder")), [""; 0]);
			assert!(!sandbox.root().join("a hook ran").exists());
		}
	}

	impl Sandbox {
		/// closes a folder with a file in it to writing, as a tool does with what it downloaded, or opens it again
		/// where it is there
		fn sealed(folder: &Path, mode: u32) {
			if folder.exists() {
				fs::set_permissions(folder, Permissions::from_mode(mode)).expect("a mode");
			}
		}
	}

	#[test]
	fn recover_test_copy_of_a_repository_with_a_folder_closed_to_writing_goes_after_a_kill() {
		let sandbox = Sandbox::new();
		let from = sandbox.committed("project", &[("file", b"1\n")]);
		fs::create_dir(from.join("sealed")).expect("a new folder");
		fs::write(from.join("sealed/inside"), "work\n").expect("written");
		Sandbox::sealed(&from.join("sealed"), 0o555);
		let parent = sandbox.other_folder();
		let mut settings = sandbox.listing(&[&from]);
		let to = parent.join("project");
		let killed = sandbox.killed((&from, &to), &mut settings, &[Step::Copying], None);
		let found = sandbox.restarted().1;
		let left = Sandbox::names_in(&parent);
		for folder in [&from, &parent.join("project.gooey-partial")] {
			Sandbox::sealed(&folder.join("sealed"), 0o755);
		}
		assert_eq!(killed, Ok(()));
		// the app closed that folder itself, so it can't take it for something that somebody else put there
		assert_eq!(
			(found, left),
			(Ok(Vec::new()), Vec::new()),
			"the partial copy stays, and no repository can be moved anymore"
		);
	}

	#[test]
	fn carry_out_on_test_copy_that_stopped_behind_a_folder_closed_to_writing_leaves_nothing() {
		let sandbox = Sandbox::new();
		let from = sandbox.committed("project", &[("file", b"1\n")]);
		fs::create_dir(from.join("sealed")).expect("a new folder");
		fs::write(from.join("sealed/inside"), "work\n").expect("written");
		Sandbox::sealed(&from.join("sealed"), 0o555);
		// its name comes after the one of the folder, so the copy stops when the folder is done
		let _listening = UnixListener::bind(from.join("socket")).expect("a socket");
		let parent = sandbox.other_folder();
		let to = parent.join("project");
		let mut settings = sandbox.listing(&[&from]);
		let stopped = sandbox.moved(Disk::Other, &from, &to, &mut settings);
		let restarted = sandbox.restarted().1;
		let left = Sandbox::names_in(&parent);
		for folder in [&from, &parent.join("project.gooey-partial")] {
			Sandbox::sealed(&folder.join("sealed"), 0o755);
		}
		assert_eq!(stopped, Err(MoveError::NoCopyOf(from.join("socket"))));
		assert_eq!(
			(restarted, left),
			(Ok(Vec::new()), Vec::new()),
			"nothing tells of the partial copy, no start removes it, and it stops every later try"
		);
	}

	#[test]
	fn recover_test_copy_that_was_half_taken_back_is_never_called_complete() {
		let sandbox = Sandbox::new();
		let from = sandbox.committed("project", &[("file", b"1\n")]);
		// the disk gives names in whatever order it likes, and some of these come before the closed folder
		for number in 0..40 {
			fs::write(from.join(format!("work {number}")), "work\n").expect("written");
		}
		fs::create_dir(from.join("sealed")).expect("a new folder");
		fs::write(from.join("sealed/inside"), "work\n").expect("written");
		Sandbox::sealed(&from.join("sealed"), 0o555);
		let to = sandbox.other_folder().join("project");
		let mut settings = sandbox.listing(&[&from]);
		let whole = Sandbox::manifest(&from);
		// the settings can't be saved, so the copy that is in place has to go again
		let in_the_way = sandbox.root().join("support/settings.json.unfinished");
		fs::create_dir(&in_the_way).expect("a new folder");
		let moved = sandbox.moved(Disk::Other, &from, &to, &mut settings);
		let found = sandbox.restarted().1;
		let original = Sandbox::manifest(&from);
		let copy = to.exists().then(|| Sandbox::manifest(&to));
		for folder in [&from, &to] {
			Sandbox::sealed(&folder.join("sealed"), 0o755);
		}
		assert!(moved.is_err(), "{moved:?}");
		assert_eq!(original, whole);
		if found == Ok(vec![Remains::Copy(Folder::of(&to))]) {
			let copy = copy.unwrap_or_default();
			let lacks = whole.keys().filter(|name| !copy.contains_key(*name));
			assert_eq!(lacks.count(), 0, "names that a complete copy lacks");
		}
	}

	#[test]
	fn carry_out_on_test_folder_that_is_closed_to_somebody_stays_closed_to_them() {
		let sandbox = Sandbox::new();
		let from = sandbox.committed("project", &[("file", b"1\n")]);
		let private = from.join("private");
		fs::create_dir(&private).expect("a new folder");
		// beside its mode a folder can have a list of who may do what, which the system shows with the mode
		let rule = "user:nobody deny list,search";
		let set = std::process::Command::new("/bin/chmod").args(["+a", rule]).arg(&private).status();
		assert!(set.expect("chmod runs").success());
		let rules = |folder: &Path| {
			let shown = std::process::Command::new("/bin/ls").arg("-lden").arg(folder).output();
			let shown = shown.expect("ls runs").stdout;
			let lines = String::from_utf8_lossy(&shown).into_owned();
			let lines = lines.lines().skip(1).map(String::from);
			lines.collect::<Vec<_>>()
		};
		let before = rules(&private);
		// by the number of nobody, because the name can't always be looked up in time
		assert_eq!(before, [" 0: FFFFEEEE-DDDD-CCCC-BBBB-AAAAFFFFFFFE deny list,search"]);
		let to = sandbox.other_folder().join("project");
		let mut settings = sandbox.listing(&[&from]);
		let moved = sandbox.moved(Disk::Other, &from, &to, &mut settings);
		if moved == Ok(Vec::new()) {
			assert_eq!(rules(&to.join("private")), before, "the original is gone");
		} else {
			assert_eq!(rules(&private), before, "{moved:?}");
		}
	}

	#[test]
	fn carry_out_test_submodule_in_a_linked_working_tree_works_with_the_repository_at_its_new_place() {
		for disk in Sandbox::BOTH_WAYS {
			let sandbox = Sandbox::new();
			let outer = sandbox.holding_a_submodule("outer");
			sandbox.git(&outer, &["branch", "other"]);
			let linked = sandbox.linked_tree(&outer, "linked", "other");
			sandbox.git(&linked, &["submodule", "--quiet", "update", "--init"]);
			let inner = linked.join("inner");
			sandbox.commit(&inner, "file", "only in the linked tree\n");
			let mine = sandbox.text(&inner, &["rev-parse", "HEAD"]);
			let to = sandbox.other_folder().join("outer");
			let mut settings = sandbox.listing(&[&outer]);
			let moved = sandbox.moved(disk, &outer, &to, &mut settings);
			if moved.is_err() {
				// a move that is refused is no loss, as long as everything works where it was
				assert_eq!(sandbox.text(&inner, &["rev-parse", "HEAD"]), mine);
				continue;
			}
			let asked = Invocation::git(Effect::Reads, &inner, &["rev-parse", "HEAD"]);
			let asked = sandbox.run(asked);
			assert_eq!(
				(String::from_utf8_lossy(&asked.output).trim_end(), String::from_utf8_lossy(&asked.errors).trim_end()),
				(mine.as_str(), ""),
				"{disk:?}: {moved:?}"
			);
		}
	}

	#[test]
	fn carry_out_test_submodule_that_names_its_git_folder_from_the_top_of_the_disk_works_at_the_new_place() {
		for disk in Sandbox::BOTH_WAYS {
			let sandbox = Sandbox::new();
			let outer = sandbox.holding_a_submodule("outer");
			let inner = outer.join("inner");
			let head = sandbox.text(&inner, &["rev-parse", "HEAD"]);
			// as older versions of git wrote it, and as git still reads it
			let kept = outer.join(".git/modules/inner");
			fs::write(inner.join(".git"), format!("gitdir: {}\n", kept.display())).expect("written");
			assert_eq!(sandbox.text(&inner, &["rev-parse", "HEAD"]), head);
			let to = sandbox.other_folder().join("outer");
			let mut settings = sandbox.listing(&[&outer]);
			let moved = sandbox.moved(disk, &outer, &to, &mut settings);
			if moved.is_err() {
				assert_eq!(sandbox.text(&inner, &["rev-parse", "HEAD"]), head);
				continue;
			}
			let asked = ["rev-parse", "HEAD"];
			let asked = Invocation::git(Effect::Reads, &to.join("inner"), &asked);
			let asked = sandbox.run(asked);
			assert_eq!(
				(String::from_utf8_lossy(&asked.output).trim_end(), String::from_utf8_lossy(&asked.errors).trim_end()),
				(head.as_str(), ""),
				"{disk:?}: {moved:?}"
			);
		}
	}

	#[test]
	fn walk_test_lock_that_git_takes_in_a_submodule_or_a_linked_tree_does_not_arrive_with_the_copy() {
		for kept in ["modules/inner", "worktrees/linked"] {
			let sandbox = Sandbox::new();
			let from = sandbox.holding_a_submodule("outer");
			sandbox.git(&from, &["branch", "other"]);
			sandbox.linked_tree(&from, "linked", "other");
			let to = sandbox.other_folder().join("outer");
			let settings = sandbox.held(&sandbox.listing(&[&from]));
			let moving = Move { from: Folder::of(&from), to: Folder::of(&to) };
			let lock = Path::new(".git").join(kept).join("index.lock");
			let walked = smol::block_on(async {
				let mut underway = moving.begin(sandbox.runner(), &settings).await?;
				fs::write(from.join(&lock), "of a git that started meanwhile").expect("written");
				underway.walk(&Step::TO_ANOTHER_DISK).await
			});
			assert!(!to.join(&lock).exists(), "{kept}: {walked:?}, with a lock that nobody will ever take away");
		}
	}

	#[test]
	fn carry_out_test_repository_listed_inside_by_another_road_stays_in_the_list_where_it_is_now() {
		let sandbox = Sandbox::new();
		sandbox.committed("outer", &[("file", b"1\n")]);
		let inner = sandbox.committed("outer/inner", &[("file", b"2\n")]);
		let link = sandbox.root().join("link");
		symlink(sandbox.root(), &link).expect("linked");
		let to = sandbox.other_folder().join("outer");
		let mut settings = sandbox.listing(&[&link.join("outer"), &inner]);
		assert_eq!(sandbox.moved(Disk::Same, &link.join("outer"), &to, &mut settings), Ok(Vec::new()));
		assert!(to.join("inner/file").exists());
		let listed = settings.repositories.listed().iter();
		let missing = listed.filter(|listed| listed.folder.is_missing());
		let missing = missing.map(|listed| listed.name.as_str());
		assert_eq!(missing.collect::<Vec<_>>(), [""; 0]);
	}

	#[test]
	fn carry_out_test_repositories_inside_each_other_by_another_road_go_along_in_any_order() {
		for order in [["inner", "inner/deep"], ["inner/deep", "inner"]] {
			let sandbox = Sandbox::new();
			let outer = sandbox.committed("outer", &[("file", b"1\n")]);
			sandbox.committed("outer/inner", &[("file", b"2\n")]);
			sandbox.committed("outer/inner/deep", &[("file", b"3\n")]);
			let link = sandbox.root().join("link");
			symlink(sandbox.root(), &link).expect("linked");
			let from = link.join("outer");
			let to = sandbox.other_folder().join("outer");
			let [first, second] = order;
			let mut settings = sandbox.listing(&[&from, &outer.join(first), &outer.join(second)]);
			assert_eq!(sandbox.moved(Disk::Same, &from, &to, &mut settings), Ok(Vec::new()), "{order:?}");
			assert_eq!(sandbox.listed_on_disk_all(), [to.clone(), to.join(first), to.join(second)]);
		}
	}

	#[test]
	fn carry_out_test_linked_working_tree_takes_another_spelling_of_its_own_name() {
		let sandbox = Sandbox::new();
		let main = sandbox.with_other_branch("main");
		let from = sandbox.linked_tree(&main, "Linked", "other");
		fs::write(from.join("not committed"), "work\n").expect("written");
		let to = sandbox.root().join("linked");
		let mut settings = sandbox.listing(&[&from]);
		let held = sandbox.snapshot(&from);
		assert_eq!(sandbox.moved(Disk::Same, &from, &to, &mut settings), Ok(Vec::new()));
		let names = Sandbox::names_in(sandbox.root());
		assert!(names.contains(&OsString::from("linked")), "{names:?}");
		assert_eq!(sandbox.snapshot(&to), held);
		assert_eq!(sandbox.listed_on_disk(), to);
	}

	#[test]
	fn recover_test_copy_of_a_repository_with_a_locked_file_goes_after_a_kill() {
		let sandbox = Sandbox::new();
		let from = sandbox.committed("project", &[("file", b"1\n")]);
		// as the finder locks a file, which its copy is then as well
		let flag = |flag: &str, file: &Path| {
			let set = std::process::Command::new("/usr/bin/chflags").arg(flag).arg(file).status();
			set.is_ok_and(|status| status.success())
		};
		assert!(flag("uchg", &from.join("file")));
		let parent = sandbox.other_folder();
		let to = parent.join("project");
		let mut settings = sandbox.listing(&[&from]);
		let killed = sandbox.killed((&from, &to), &mut settings, &[Step::Copying], None);
		let found = sandbox.restarted().1;
		let left = Sandbox::names_in(&parent);
		flag("nouchg", &from.join("file"));
		if !left.is_empty() {
			flag("nouchg", &parent.join("project.gooey-partial/file"));
		}
		assert_eq!(killed, Ok(()));
		assert_eq!(
			(found, left),
			(Ok(Vec::new()), Vec::new()),
			"the partial copy stays, and no repository can be moved anymore"
		);
	}

	#[test]
	fn carry_out_test_discard_from_before_the_move_is_undone_at_the_new_place() {
		for disk in Sandbox::BOTH_WAYS {
			let sandbox = Sandbox::new();
			let from = sandbox.committed("project", &[("file", b"1\n"), ("gone", b"2\n")]);
			fs::write(from.join("file"), "precious\r\n").expect("written");
			fs::remove_file(from.join("gone")).expect("removed");
			let before = sandbox.snapshot(&from);
			let paths = ["file", "gone"].map(PathBuf::from).to_vec();
			let done = sandbox.apply(&from, Action::Discard(paths, Upto::Commit));
			assert!(matches!(done, Ok(Done::Discarded(_))), "{done:?}");
			let to = sandbox.other_folder().join("project");
			let mut settings = sandbox.listing(&[&from]);
			assert_eq!(sandbox.moved(disk, &from, &to, &mut settings), Ok(Vec::new()));
			let undone = sandbox.apply(&to, Action::Undo(None));
			assert!(matches!(undone, Ok(Done::Undone(_))), "{undone:?}");
			assert_eq!(sandbox.snapshot(&to), before);
		}
	}

	#[test]
	fn carry_out_test_window_that_still_has_the_old_folder_open_makes_nothing_there() {
		for disk in Sandbox::BOTH_WAYS {
			let sandbox = Sandbox::new();
			let from = sandbox.committed("project", &[("file", b"1\n")]);
			let open = sandbox.open(&from);
			let to = sandbox.other_folder().join("project");
			let mut settings = sandbox.listing(&[&from]);
			assert_eq!(sandbox.moved(disk, &from, &to, &mut settings), Ok(Vec::new()), "{disk:?}");
			let refused = smol::block_on(open.apply(Action::StageAll));
			assert!(refused.is_err(), "{disk:?}: {refused:?}");
			assert!(
				from.symlink_metadata().is_err(),
				"{disk:?}: the old folder is back, with {:?}",
				Sandbox::names_in(&from)
			);
		}
	}

	impl Sandbox {
		/// has the system keep for a path, beside its mode, who may do what with it, or forget that again
		/// a link is meant itself, and never what it leads to
		fn ruled(path: &Path, rule: &[&str]) {
			let set = std::process::Command::new("/bin/chmod").arg("-h").args(rule).arg(path).status();
			assert!(set.expect("chmod runs").success(), "{rule:?} {path:?}");
		}
	}

	#[test]
	fn walk_test_copy_that_can_not_be_cleared_away_is_said_and_keeps_its_notes_for_a_start_that_can() {
		let sandbox = Sandbox::new();
		let from = sandbox.committed("project", &[("file", b"1\n")]);
		let _listening = UnixListener::bind(from.join("socket")).expect("a socket");
		let parent = sandbox.other_folder();
		let to = parent.join("project");
		let settings = sandbox.held(&sandbox.listing(&[&from]));
		let moving = Move { from: Folder::of(&from), to: Folder::of(&to) };
		let walked = smol::block_on(async {
			let mut underway = moving.begin(sandbox.runner(), &settings).await?;
			// from here on nothing may be taken out of the folder that the copy is made in
			Sandbox::ruled(&parent, &["+a", "everyone deny delete_child"]);
			underway.walk(&Step::TO_ANOTHER_DISK).await
		});
		let partial = parent.join("project.gooey-partial");
		let socket = Box::new(MoveError::NoCopyOf(from.join("socket")));
		assert_eq!(walked, Err(MoveError::NotCleared(partial, socket)));
		assert_eq!(Sandbox::names_in(&parent), ["project.gooey-partial"]);
		// the notes stay for as long as the copy stands, and with them no other move starts
		assert_eq!(Sandbox::names_in(&sandbox.root().join("support")), ["moving.journal", "settings.json"]);
		Sandbox::ruled(&parent, &["-N"]);
		assert_eq!(sandbox.restarted().1, Ok(Vec::new()));
		assert_eq!(Sandbox::names_in(&parent), [""; 0]);
		assert_eq!(Sandbox::names_in(&sandbox.root().join("support")), ["settings.json"]);
		assert_eq!(sandbox.listed_on_disk(), from);
	}

	#[test]
	fn recover_test_copy_that_could_not_be_taken_back_whole_is_never_called_complete_and_goes() {
		let sandbox = Sandbox::new();
		let from = sandbox.committed("project", &[("file", b"1\n")]);
		for number in 0..40 {
			fs::write(from.join(format!("work {number}")), "work\n").expect("written");
		}
		fs::create_dir(from.join("folder")).expect("a new folder");
		fs::write(from.join("folder/inside"), "work\n").expect("written");
		let whole = Sandbox::manifest(&from);
		let parent = sandbox.other_folder();
		let to = parent.join("project");
		let settings = sandbox.held(&sandbox.listing(&[&from]));
		let moving = Move { from: Folder::of(&from), to: Folder::of(&to) };
		let in_the_way = sandbox.root().join("support/settings.json.unfinished");
		let walked = smol::block_on(async {
			let mut underway = moving.begin(sandbox.runner(), &settings).await?;
			underway.walk(&[Step::Copying, Step::Placing]).await?;
			// the settings can't be saved, so the copy has to go again, and one folder of it lets nothing go
			fs::create_dir(&in_the_way).expect("a new folder");
			Sandbox::ruled(&to.join("folder"), &["+a", "everyone deny delete_child"]);
			underway.walk(&[Step::Listing]).await
		});
		let partial = parent.join("project.gooey-partial");
		// the repository never left, so nobody is told that it is at its new place
		let taken_back = MoveError::TakenBack(SettingsError::Write(ErrorKind::IsADirectory));
		assert_eq!(walked, Err(MoveError::NotCleared(partial.clone(), Box::new(taken_back))));
		// what is left of the copy has the name of a copy that is not whole, at this start and at every later one
		for _ in 0..2 {
			assert_eq!(
				sandbox.restarted().1,
				Err(MoveError::Stopped(partial.join("folder/inside"), ErrorKind::PermissionDenied))
			);
			assert_eq!(Sandbox::names_in(&parent), ["project.gooey-partial"]);
		}
		Sandbox::ruled(&partial.join("folder"), &["-N"]);
		assert_eq!(sandbox.restarted().1, Ok(Vec::new()));
		assert_eq!(Sandbox::names_in(&parent), [""; 0]);
		assert_eq!(Sandbox::manifest(&from), whole);
		assert_eq!(sandbox.listed_on_disk(), from);
		fs::remove_dir(&in_the_way).expect("removed");
		assert_eq!(smol::block_on(moving.carry_out_on(Disk::Other, sandbox.runner(), &settings)), Ok(Vec::new()));
		assert_eq!(Sandbox::manifest(&to), whole);
	}

	#[test]
	fn carry_out_on_test_whatever_has_a_list_of_who_may_do_what_keeps_the_repository_where_it_is() {
		// the folder itself, and a file, a link and something deeper inside it
		for name in ["", "file", "link", "folder/inside"] {
			let sandbox = Sandbox::new();
			let from = sandbox.committed("project", &[("file", b"1\n")]);
			symlink("file", from.join("link")).expect("linked");
			fs::create_dir(from.join("folder")).expect("a new folder");
			fs::write(from.join("folder/inside"), "work\n").expect("written");
			let guarded = from.join(name);
			Sandbox::ruled(&guarded, &["+a", "user:nobody deny read"]);
			let whole = Sandbox::manifest(&from);
			let parent = sandbox.other_folder();
			let to = parent.join("project");
			let mut settings = sandbox.listing(&[&from]);
			let moved = sandbox.moved(Disk::Other, &from, &to, &mut settings);
			assert_eq!(moved, Err(MoveError::Guarded(guarded.clone())));
			assert_eq!(Sandbox::names_in(&parent), [""; 0], "{guarded:?}");
			assert_eq!(sandbox.restarted().1, Ok(Vec::new()), "{guarded:?}");
			assert_eq!(Sandbox::manifest(&from), whole, "{guarded:?}");
			assert_eq!(sandbox.listed_on_disk(), from);
			// one rename takes the list along with everything else, so the same repository goes where that does
			assert_eq!(sandbox.moved(Disk::Same, &from, &to, &mut settings), Ok(Vec::new()), "{guarded:?}");
			let arrived = to.join(name);
			assert!(matches!(Protection::has_access_list(&arrived), Ok(true)), "{arrived:?}");
		}
	}

	#[test]
	fn carry_out_on_test_file_of_mine_that_is_named_like_a_lock_of_git_is_no_lock() {
		let sandbox = Sandbox::new();
		let from = sandbox.committed("project", &[("file", b"1\n"), ("index.lock", b"2\n")]);
		fs::create_dir(from.join("folder")).expect("a new folder");
		fs::write(from.join("folder/index.lock"), "mine too\n").expect("written");
		let whole = Sandbox::manifest(&from);
		let to = sandbox.other_folder().join("project");
		let mut settings = sandbox.listing(&[&from]);
		assert_eq!(sandbox.moved(Disk::Other, &from, &to, &mut settings), Ok(Vec::new()));
		assert_eq!(Sandbox::manifest(&to), whole);
	}

	#[test]
	fn carry_out_test_repository_listed_inside_by_another_road_that_is_not_at_rest_keeps_the_one_around_it() {
		for disk in Sandbox::BOTH_WAYS {
			let sandbox = Sandbox::new();
			let outer = sandbox.committed("outer", &[("file", b"1\n")]);
			let inner = sandbox.with_other_branch("outer/inner");
			sandbox.commit(&inner, "file", "3\n");
			let link = sandbox.root().join("link");
			symlink(sandbox.root(), &link).expect("linked");
			let to = sandbox.other_folder().join("outer");
			let mut settings = sandbox.listing(&[&link.join("outer"), &inner]);
			sandbox.run(Invocation::git(Effect::Writes, &inner, &["merge", "other"]));
			let waiting = sandbox.snapshot(&inner);
			assert_eq!(
				sandbox.moved(disk, &link.join("outer"), &to, &mut settings),
				Err(MoveError::Stays(Stays::Concluding)),
				"{disk:?}"
			);
			assert_eq!(sandbox.snapshot(&inner), waiting, "{disk:?}");
			assert!(outer.join("file").exists() && to.symlink_metadata().is_err());
			// with the merge over both go, and the list names each of them where it stands
			sandbox.git(&inner, &["merge", "--abort"]);
			assert_eq!(sandbox.moved(disk, &link.join("outer"), &to, &mut settings), Ok(Vec::new()), "{disk:?}");
			let listed = settings.repositories.listed().iter();
			let folders = listed.map(|listed| AsRef::<Path>::as_ref(&listed.folder));
			assert_eq!(folders.collect::<Vec<_>>(), [to.as_path(), &to.join("inner")]);
			assert_eq!(sandbox.restarted().0.repositories, settings.repositories);
		}
	}

	#[test]
	fn recover_test_folder_of_somebody_else_under_the_name_of_a_copy_stays_beside_a_copy_that_is_whole() {
		let sandbox = Sandbox::new();
		let from = sandbox.committed("project", &[("file", b"1\n")]);
		let parent = sandbox.other_folder();
		let to = parent.join("project");
		let mut settings = sandbox.listing(&[&from]);
		let steps = [Step::Copying, Step::Placing];
		let killed = sandbox.killed((&from, &to), &mut settings, &steps, Some(Step::Listing));
		assert_eq!(killed, Ok(()));
		// the copy of the move has the name of the new place by now, so this is nothing that the move made
		let theirs = parent.join("project.gooey-partial");
		fs::create_dir(&theirs).expect("a new folder");
		fs::write(theirs.join("work"), "of somebody else\n").expect("written");
		assert_eq!(sandbox.restarted().1, Ok(vec![Remains::Copy(Folder::of(&to))]));
		assert_eq!(fs::read(theirs.join("work")).expect("still there"), b"of somebody else\n");
		assert_eq!(Sandbox::manifest(&to), Sandbox::manifest(&from));
		assert_eq!(sandbox.listed_on_disk(), from);
	}

	#[test]
	fn walk_test_repository_inside_that_left_the_list_while_the_move_ran_does_not_take_the_move_back() {
		let sandbox = Sandbox::new();
		sandbox.committed("outer", &[("file", b"1\n")]);
		let inner = sandbox.committed("outer/inner", &[("file", b"2\n")]);
		let link = sandbox.root().join("link");
		symlink(sandbox.root(), &link).expect("linked");
		let to = sandbox.other_folder().join("outer");
		let settings = sandbox.held(&sandbox.listing(&[&link.join("outer"), &inner]));
		let moving = Move { from: Folder::of(link.join("outer")), to: Folder::of(&to) };
		let walked = smol::block_on(async {
			let mut underway = moving.begin(sandbox.runner(), &settings).await?;
			let mut mine = settings.newest();
			let removed = mine.repositories.remove(&Folder::of(&inner));
			assert!(removed.is_ok(), "{removed:?}");
			settings.edit(|held| *held = mine);
			underway.walk(&Step::ON_ONE_DISK).await
		});
		assert_eq!(walked, Ok(()));
		assert!(to.join("inner/file").exists());
		assert_eq!(sandbox.listed_on_disk(), to);
	}

	#[test]
	fn carry_out_test_setting_that_names_the_folder_of_the_files_keeps_the_repository_where_it_is() {
		for disk in Sandbox::BOTH_WAYS {
			let sandbox = Sandbox::new();
			let from = sandbox.committed("project", &[("file", b"1\n")]);
			fs::write(from.join("untracked"), "work\n").expect("written");
			let parent = sandbox.other_folder();
			let to = parent.join("project");
			let mut settings = sandbox.listing(&[&from]);
			let name = |way: &Path| {
				let set = Invocation::git(Effect::Writes, &from, &["config"]);
				assert!(sandbox.run(set.option("core.worktree", way)).succeeded());
			};
			// at the new place git would look for the files in the folder that is gone, or in what was left of it
			name(&from);
			let whole = Sandbox::manifest(&from);
			assert_eq!(
				sandbox.moved(disk, &from, &to, &mut settings),
				Err(MoveError::Stays(Stays::NamesItsFolder)),
				"{disk:?}"
			);
			assert_eq!(Sandbox::manifest(&from), whole, "{disk:?}");
			assert_eq!(Sandbox::names_in(&parent), [""; 0], "{disk:?}");
			assert_eq!(sandbox.listed_on_disk(), from, "{disk:?}");
			assert_eq!(Sandbox::names_in(&sandbox.root().join("support")), ["settings.json"], "{disk:?}");
			// the way from the git folder to the folder it stands in leads to the files there too
			name(Path::new(".."));
			let git = sandbox.snapshot(&from);
			assert_eq!(sandbox.moved(disk, &from, &to, &mut settings), Ok(Vec::new()), "{disk:?}");
			assert_eq!(sandbox.snapshot(&to), git, "{disk:?}");
			assert_eq!(sandbox.text(&to, &["status", "--porcelain"]), "?? untracked", "{disk:?}");
		}
	}

	#[test]
	fn carry_out_test_repository_that_borrows_history_by_a_way_from_its_folder_still_has_it() {
		for disk in Sandbox::BOTH_WAYS {
			let sandbox = Sandbox::new();
			let lender = sandbox.committed("lender", &[("file", b"1\n")]);
			let clone = Invocation::git(Effect::Writes, sandbox.root(), &["clone", "--quiet", "--shared"]);
			let from = sandbox.root().join("project");
			let clone = clone.operand(&lender).and_then(|clone| clone.operand(&from));
			assert!(sandbox.run(clone.expect("names")).succeeded());
			// git reads such a way from the folder of the objects
			fs::write(from.join(".git/objects/info/alternates"), "../../../lender/.git/objects\n").expect("written");
			let check = ["fsck", "--no-progress"];
			sandbox.git(&from, &check);
			let to = sandbox.other_folder().join("project");
			let mut settings = sandbox.listing(&[&from]);
			let moved = sandbox.moved(disk, &from, &to, &mut settings);
			let stands = if moved.is_ok() { &to } else { &from };
			let checked = sandbox.run(Invocation::git(Effect::Reads, stands, &check));
			assert!(checked.succeeded(), "{disk:?}: {moved:?}, and then {}", String::from_utf8_lossy(&checked.errors));
		}
	}

	impl Sandbox {
		/// the notes of a move as a version wrote them that knew the folders only by their names
		fn age_the_notes(&self) {
			let notes = Journal::beside(&self.settings_file());
			let written = fs::read_to_string(&notes).expect("notes");
			let aged = written.lines().map(|line| {
				let mut line = serde_json::from_str::<serde_json::Value>(line).expect("a line");
				let route = line[1].as_object_mut().expect("a route");
				route.remove("original");
				route.remove("copy");
				format!("{line}\n")
			});
			fs::write(&notes, aged.collect::<String>()).expect("written");
		}

		fn unfinished_copy_in(parent: &Path) {
			let partial = parent.join("project.gooey-partial");
			fs::create_dir(&partial).expect("a new folder");
			fs::write(partial.join("file"), "half of i").expect("written");
		}
	}

	#[test]
	fn recover_test_copy_stays_where_another_folder_has_the_name_of_the_original() {
		let kills: [(&[Step], Step); 2] = [(&[], Step::Copying), (&[Step::Copying], Step::Placing)];
		for (taken, written) in kills {
			for stands_there in ["an empty folder", "another repository", "the old folder, emptied"] {
				let at = format!("{written:?}, {stands_there}");
				let sandbox = Sandbox::new();
				let from = sandbox.rich("project");
				let parent = sandbox.other_folder();
				let to = parent.join("project");
				let partial = parent.join("project.gooey-partial");
				let mut settings = sandbox.listing(&[&from]);
				assert_eq!(sandbox.killed((&from, &to), &mut settings, taken, Some(written)), Ok(()), "{at}");
				if written == Step::Copying {
					Sandbox::unfinished_copy_in(&parent);
				}
				let copied = Sandbox::manifest(&partial);
				let away = sandbox.root().join("taken away");
				fs::rename(&from, &away).expect("renamed");
				match stands_there {
					"another repository" => {
						sandbox.committed("project", &[("file", b"cloned anew\n")]);
					}
					"an empty folder" => fs::create_dir(&from).expect("a new folder"),
					_ => {
						// the very same folder, with everything in it somewhere else
						fs::rename(&away, &from).expect("renamed back");
						fs::create_dir(&away).expect("a new folder");
						for name in Sandbox::names_in(&from) {
							fs::rename(from.join(&name), away.join(&name)).expect("renamed");
						}
					}
				}
				let there = Sandbox::manifest(&from);
				for _ in 0..2 {
					assert_eq!(
						sandbox.restarted().1,
						Ok(vec![Remains::Unplaced {
							original: Folder::of(&from),
							copy: partial.clone(),
							whole: written == Step::Placing,
						}]),
						"{at}"
					);
					assert_eq!(Sandbox::manifest(&partial), copied, "{at}");
					assert_eq!(Sandbox::manifest(&from), there, "{at}");
					assert_eq!(Sandbox::names_in(&sandbox.root().join("support")), ["moving.journal", "settings.json"], "{at}");
				}
			}
		}
	}

	#[test]
	fn recover_test_folder_of_somebody_else_at_the_old_place_is_never_taken_for_the_original() {
		let kills: [(&[Step], Option<Step>); 5] = [
			(&[Step::Renaming], None),
			(&[Step::Renaming], Some(Step::Listing)),
			(&[Step::Copying, Step::Placing], None),
			(&[Step::Copying, Step::Placing], Some(Step::Listing)),
			(&[Step::Copying, Step::Placing, Step::Listing], None),
		];
		for (taken, written) in kills {
			let at = format!("{taken:?}, {written:?}");
			let sandbox = Sandbox::new();
			let from = sandbox.rich("project");
			let to = sandbox.other_folder().join("project");
			let mut settings = sandbox.listing(&[&from]);
			let whole = Sandbox::manifest(&from);
			assert_eq!(sandbox.killed((&from, &to), &mut settings, taken, written), Ok(()), "{at}");
			// after one rename the original is gone already
			fs::rename(&from, sandbox.root().join("taken away")).ok();
			sandbox.committed("project", &[("file", b"cloned anew\n")]);
			let there = Sandbox::manifest(&from);
			assert_eq!(sandbox.restarted().1, Ok(vec![Remains::Original(Folder::of(&from))]), "{at}");
			assert_eq!(sandbox.listed_on_disk(), to, "{at}");
			assert_eq!(Sandbox::manifest(&to), whole, "{at}");
			assert_eq!(Sandbox::manifest(&from), there, "{at}");
		}
	}

	#[test]
	fn recover_test_folder_of_somebody_else_at_the_new_place_is_never_called_a_copy_or_listed() {
		// a copy that i took away, and one rename that was never taken before the original went elsewhere
		let kills: [(&[Step], Step); 2] = [(&[Step::Copying, Step::Placing], Step::Listing), (&[], Step::Renaming)];
		for (taken, written) in kills {
			let sandbox = Sandbox::new();
			let from = sandbox.rich("project");
			let to = sandbox.other_folder().join("project");
			let mut settings = sandbox.listing(&[&from]);
			assert_eq!(sandbox.killed((&from, &to), &mut settings, taken, Some(written)), Ok(()), "{written:?}");
			let gone = if taken.is_empty() { &from } else { &to };
			fs::rename(gone, sandbox.root().join("taken away")).expect("renamed");
			sandbox.committed("other folder/project", &[("file", b"not mine\n")]);
			let there = Sandbox::manifest(&to);
			assert_eq!(
				sandbox.restarted().1,
				Ok(vec![Remains::Unsure { from: Folder::of(&from), to: Folder::of(&to) }]),
				"{written:?}"
			);
			assert_eq!(sandbox.listed_on_disk(), from, "{written:?}");
			assert_eq!(Sandbox::manifest(&to), there, "{written:?}");
		}
	}

	#[test]
	fn recover_test_linked_tree_is_never_pointed_at_the_repository_of_somebody_else() {
		let sandbox = Sandbox::new();
		let from = sandbox.with_other_branch("project");
		let linked = sandbox.linked_tree(&from, "linked", "other");
		let to = sandbox.other_folder().join("project");
		let mut settings = sandbox.listing(&[&from]);
		assert_eq!(
			sandbox.killed((&from, &to), &mut settings, &[Step::Renaming, Step::Listing], Some(Step::Repairing),),
			Ok(())
		);
		fs::rename(&to, sandbox.root().join("taken away")).expect("renamed");
		// it has a linked tree of the same name, so git would find an entry for mine in it
		let foreign = sandbox.with_other_branch("other folder/project");
		sandbox.linked_tree(&foreign, "other folder/linked", "other");
		let named = fs::read_to_string(linked.join(".git")).expect("readable");
		let there = Sandbox::manifest(&foreign);
		let (_, found) = sandbox.restarted();
		assert_eq!(fs::read_to_string(linked.join(".git")).expect("readable"), named);
		assert_eq!(Sandbox::manifest(&foreign), there);
		assert_eq!(found, Ok(vec![Remains::Unsure { from: Folder::of(&from), to: Folder::of(&to) }]));
		assert_eq!(sandbox.listed_on_disk(), to);
	}

	#[test]
	fn recover_test_notes_of_an_older_version_remove_nothing_and_say_where_both_folders_are() {
		let steps = Step::TO_ANOTHER_DISK;
		for taken in 0..=3 {
			let sandbox = Sandbox::new();
			let from = sandbox.rich("project");
			let parent = sandbox.other_folder();
			let to = parent.join("project");
			let mut settings = sandbox.listing(&[&from]);
			let whole = Sandbox::manifest(&from);
			let killed = sandbox.killed((&from, &to), &mut settings, &steps[..taken], Some(steps[taken]));
			assert_eq!(killed, Ok(()), "{taken}");
			if taken == 0 {
				Sandbox::unfinished_copy_in(&parent);
			}
			sandbox.age_the_notes();
			let names = Sandbox::names_in(&parent);
			let (listed, copied) = (sandbox.listed_on_disk(), Sandbox::manifest(&parent));
			let said = if taken < 2 {
				Remains::Unplaced { original: Folder::of(&from), copy: parent.join("project.gooey-partial"), whole: taken == 1 }
			} else {
				Remains::Unsure { from: Folder::of(&from), to: Folder::of(&to) }
			};
			assert_eq!(sandbox.restarted().1, Ok(vec![said]), "{taken}");
			assert_eq!(Sandbox::names_in(&parent), names, "{taken}");
			assert_eq!(Sandbox::manifest(&parent), copied, "{taken}");
			assert_eq!(Sandbox::manifest(&from), whole, "{taken}");
			assert_eq!(sandbox.listed_on_disk(), listed, "{taken}");
		}
	}

	#[test]
	fn fmt_test_nothing_that_a_move_leaves_is_called_free_to_delete() {
		let folder = Folder::of("/there");
		for whole in [true, false] {
			let unplaced = Remains::Unplaced { original: folder.clone(), copy: PathBuf::from("/copy"), whole };
			assert!(!unplaced.to_string().contains("delete"), "{unplaced}");
		}
		let unsure = Remains::Unsure { from: folder.clone(), to: Folder::of("/copy") };
		for remains in [Remains::Copy(folder), unsure] {
			assert!(!remains.to_string().contains("delete"), "{remains}");
		}
	}

	#[test]
	fn remove_copied_test_file_that_was_saved_anew_while_it_was_compared_stays() {
		let sandbox = Sandbox::new();
		// an editor puts a new file under the name, and a database writes where the comparison was already
		// both say whether they came in time, which they may not on a mac that has much else to do
		type Save<'save> = &'save (dyn Fn(&Path) -> bool + Sync);
		let saves: [(&str, Save); 2] = [
			("renamed over it", &|file| {
				let new = file.with_extension("new");
				fs::write(&new, "saved").expect("written");
				fs::rename(new, file).is_ok()
			}),
			("written in place", &|file| {
				let file = File::options().write(true).open(file);
				file.is_ok_and(|file| file.write_at(b"saved", 0).is_ok())
			}),
		];
		for (way, save) in saves {
			let [original, copy] = ["original", "copy"].map(|name| sandbox.root().join(name));
			// a larger file each time, until the save comes while the two are still compared
			let came_in_time = (0..5).any(|attempt| {
				for file in [&original, &copy] {
					let file = File::create(file).expect("a new file");
					file.set_len(1 << (29 + attempt)).expect("a large file");
				}
				let in_time = thread::scope(|scope| {
					scope.spawn(|| Tree::remove_copied(&original, &copy));
					// far shorter than it takes to compare as much
					thread::sleep(std::time::Duration::from_millis(20));
					// a new file under a name that is free again would only look like a save that was kept
					Tree::is_there(&original) && save(&original)
				});
				if in_time {
					let mut kept = [0; 5];
					let file = File::open(&original).unwrap_or_else(|gone| panic!("{way}: {gone}"));
					file.read_exact_at(&mut kept, 0).expect("readable");
					assert_eq!(&kept, b"saved", "{way}");
				}
				in_time
			});
			assert!(came_in_time, "{way}: no save came while the two were compared, so nothing was tested");
		}
	}

	#[test]
	fn fmt_test_copy_that_was_never_compared_is_not_called_complete() {
		for whole in [true, false] {
			let unplaced = Remains::Unplaced { original: Folder::of("/there"), copy: PathBuf::from("/copy"), whole };
			let is_doubted = unplaced.to_string().contains("may not be complete");
			assert_eq!(is_doubted, !whole, "{unplaced}");
		}
	}

	#[test]
	fn carry_out_test_linked_working_tree_that_git_moved_and_then_failed_is_listed_where_it_is() {
		// the folder arrives, and what git keeps for the tree still names the old one
		let sandbox = Sandbox::with_program(
			"case \"$*\" in\n*'worktree move'*) while [ $# -gt 2 ]; do shift; done; mv \"$@\"; exit 1;;\nesac\nexec git \"$@\"",
		);
		let main = sandbox.with_other_branch("main");
		let linked = sandbox.linked_tree(&main, "linked", "other");
		let to = sandbox.other_folder().join("linked");
		let mut settings = sandbox.listing(&[&linked]);
		assert_eq!(sandbox.moved(Disk::Same, &linked, &to, &mut settings), Ok(Vec::new()));
		assert_eq!(sandbox.listed_on_disk(), to);
		assert_eq!(sandbox.trees_of(&main), [main, to]);
		assert_eq!(Sandbox::names_in(&sandbox.root().join("support")), ["settings.json"]);
	}

	#[test]
	fn walk_test_step_into_place_that_can_not_be_written_down_leaves_no_copy() {
		let sandbox = Sandbox::new();
		let from = sandbox.rich("project");
		let parent = sandbox.other_folder();
		let to = parent.join("project");
		let settings = sandbox.held(&sandbox.listing(&[&from]));
		let whole = Sandbox::manifest(&from);
		let moving = Move { from: Folder::of(&from), to: Folder::of(&to) };
		let walked = smol::block_on(async {
			let mut underway = moving.begin(sandbox.runner(), &settings).await?;
			underway.walk(&[Step::Copying]).await?;
			// the notes take no more lines, as on a disk that is full
			underway.journal.file = File::open(&underway.journal.path).expect("notes to read");
			underway.walk(&Step::after_copying()).await
		});
		assert_eq!(walked, Err(MoveError::Journal(Errno::BADF.kind())));
		assert_eq!(Sandbox::names_in(&parent), [""; 0]);
		assert_eq!(Sandbox::manifest(&from), whole);
		assert_eq!(Sandbox::names_in(&sandbox.root().join("support")), ["settings.json"]);
		assert_eq!(smol::block_on(moving.carry_out_on(Disk::Other, sandbox.runner(), &settings)), Ok(Vec::new()));
		assert_eq!(Sandbox::manifest(&to), whole);
	}

	#[test]
	fn recover_test_copy_that_the_list_names_by_now_is_never_cleared_away() {
		let kills: [(&[Step], Step); 2] = [(&[], Step::Copying), (&[Step::Copying], Step::Placing)];
		for (taken, written) in kills {
			let sandbox = Sandbox::new();
			let from = sandbox.committed("project", &[("file", b"1\n")]);
			let parent = sandbox.other_folder();
			let partial = parent.join("project.gooey-partial");
			let mut settings = sandbox.listing(&[&from]);
			let to = parent.join("project");
			assert_eq!(sandbox.killed((&from, &to), &mut settings, taken, Some(written)), Ok(()), "{written:?}");
			if written == Step::Copying {
				// killed while the copy, which has everything by then, was compared
				assert_eq!(Tree::duplicate(&from, &partial), Ok(()));
			}
			// the disk of the old folder is away, and i go on with the copy, which locate puts into the list
			let away = sandbox.root().join("away");
			fs::rename(&from, &away).expect("renamed");
			let said =
				Remains::Unplaced { original: Folder::of(&from), copy: partial.clone(), whole: written == Step::Placing };
			assert_eq!(sandbox.restarted().1, Ok(vec![said]), "{written:?}");
			let located = settings.repositories.relocate(&Folder::of(&from), Folder::of(&partial));
			assert_eq!(located, Ok(()), "{written:?}");
			settings.save(&sandbox.settings_file()).expect("saved");
			sandbox.commit(&partial, "file", "days of work\n");
			let worked = Sandbox::manifest(&partial);
			// and then the old folder is back, as the message asked for
			fs::rename(&away, &from).expect("renamed back");
			sandbox.restarted().1.ok();
			assert!(partial.exists(), "{written:?}: the listed repository is gone");
			assert_eq!(Sandbox::manifest(&partial), worked, "{written:?}");
			assert_eq!(sandbox.listed_on_disk(), partial, "{written:?}");
		}
	}

	#[test]
	fn recover_test_original_is_said_or_listed_where_the_copy_that_the_list_names_is_lost() {
		let steps = Step::TO_ANOTHER_DISK;
		// killed once the list was saved, before anything of the original was removed
		for written in [None, Some(Step::Removing)] {
			let sandbox = Sandbox::new();
			let from = sandbox.rich("project");
			let disk = sandbox.other_folder();
			let to = disk.join("project");
			let mut settings = sandbox.listing(&[&from]);
			let whole = Sandbox::manifest(&from);
			assert_eq!(sandbox.killed((&from, &to), &mut settings, &steps[..3], written), Ok(()), "{written:?}");
			// the disk with the copy is gone for good
			fs::rename(&disk, sandbox.root().join("away")).expect("renamed");
			assert_eq!(sandbox.restarted().1, Err(MoveError::OutOfSight(Folder::of(&from), Folder::of(&to))), "{written:?}");
			// and i make an empty folder in its place, as that message says
			fs::create_dir(&disk).expect("a new folder");
			let (_, found) = sandbox.restarted();
			assert_eq!(Sandbox::manifest(&from), whole, "{written:?}");
			let said = match &found {
				Ok(remains) => remains.iter().map(Remains::to_string).collect(),
				Err(refusal) => refusal.to_string(),
			};
			let old = format!("\u{201c}{}\u{201d}", from.display());
			assert!(
				sandbox.listed_on_disk() == from || said.contains(&old),
				"{written:?}: the list names a folder that is gone, and all that is said is {found:?}"
			);
		}
	}

	#[test]
	fn walk_test_folder_that_was_closed_or_tagged_after_it_was_compared_stays_and_is_said() {
		type Change = fn(&Path);
		let changes: [(&str, Change); 2] = [
			("closed to everybody else", |folder| {
				fs::set_permissions(folder, Permissions::from_mode(0o700)).expect("a mode");
			}),
			("tagged", |folder| Sandbox::tagged(folder, "tag", b"red")),
		];
		for (change, make) in changes {
			let sandbox = Sandbox::new();
			let from = sandbox.rich("project");
			let to = sandbox.other_folder().join("project");
			let settings = sandbox.held(&sandbox.listing(&[&from]));
			let moving = Move { from: Folder::of(&from), to: Folder::of(&to) };
			let remains = smol::block_on(async {
				let mut underway = moving.begin(sandbox.runner(), &settings).await?;
				let (copying, removing) = Step::TO_ANOTHER_DISK.split_at(3);
				underway.walk(copying).await?;
				make(&from.join("folder"));
				underway.walk(removing).await?;
				Ok::<_, MoveError>(underway.remains)
			});
			assert_eq!(remains, Ok(vec![Remains::Original(Folder::of(&from))]), "{change}");
			assert!(from.join("folder").exists(), "{change}");
		}
	}

	#[test]
	fn recover_test_copy_that_is_listed_beside_its_original_or_past_a_link_stays_and_is_said() {
		for beside in [true, false] {
			let sandbox = Sandbox::new();
			let from = sandbox.committed("project", &[("file", b"1\n")]);
			let parent = sandbox.other_folder();
			let to = parent.join("project");
			let partial = parent.join("project.gooey-partial");
			let mut settings = sandbox.listing(&[&from]);
			let (taken, written) = (&[Step::Copying], Some(Step::Placing));
			assert_eq!(sandbox.killed((&from, &to), &mut settings, taken, written), Ok(()), "{beside}");
			let said = if beside {
				settings.repositories.add(Folder::of(&partial));
				Remains::Copy(Folder::of(&partial))
			} else {
				let link = sandbox.root().join("link");
				symlink(&parent, &link).expect("a link");
				let past = Folder::of(link.join("project.gooey-partial"));
				let located = settings.repositories.relocate(&Folder::of(&from), past);
				assert_eq!(located, Ok(()));
				Remains::Original(Folder::of(&from))
			};
			settings.save(&sandbox.settings_file()).expect("saved");
			let whole = Sandbox::manifest(&partial);
			assert_eq!(sandbox.restarted().1, Ok(vec![said]), "{beside}");
			assert_eq!(Sandbox::manifest(&partial), whole, "{beside}");
			assert_eq!(Sandbox::manifest(&from), whole, "{beside}");
			// and the move is over
			assert_eq!(sandbox.restarted().1, Ok(Vec::new()), "{beside}");
		}
	}

	#[test]
	fn walk_test_what_got_a_list_of_who_may_do_what_after_it_was_compared_stays_and_is_said() {
		for name in ["file", "folder"] {
			let sandbox = Sandbox::new();
			let from = sandbox.rich("project");
			let to = sandbox.other_folder().join("project");
			let settings = sandbox.held(&sandbox.listing(&[&from]));
			let moving = Move { from: Folder::of(&from), to: Folder::of(&to) };
			let remains = smol::block_on(async {
				let mut underway = moving.begin(sandbox.runner(), &settings).await?;
				let (copying, removing) = Step::TO_ANOTHER_DISK.split_at(3);
				underway.walk(copying).await?;
				Sandbox::ruled(&from.join(name), &["+a", "user:nobody deny read"]);
				underway.walk(removing).await?;
				Ok::<_, MoveError>(underway.remains)
			});
			assert_eq!(remains, Ok(vec![Remains::Original(Folder::of(&from))]), "{name}");
			assert_eq!(Sandbox::names_in(&from), [name]);
		}
	}

	#[test]
	fn recover_test_lost_copy_is_said_with_the_old_folder_only_where_that_can_still_hold_something() {
		for original_is_gone in [false, true] {
			let sandbox = Sandbox::new();
			let from = sandbox.committed("project", &[("file", b"1\n")]);
			let to = sandbox.other_folder().join("project");
			let mut settings = sandbox.listing(&[&from]);
			let taken = &Step::TO_ANOTHER_DISK[..3];
			assert_eq!(sandbox.killed((&from, &to), &mut settings, taken, Some(Step::Removing)), Ok(()));
			fs::rename(&to, sandbox.root().join("away")).expect("renamed");
			let said = if original_is_gone {
				fs::rename(&from, sandbox.root().join("removed")).expect("renamed");
				Vec::new()
			} else {
				vec![Remains::Lost { from: Folder::of(&from), to: Folder::of(&to) }]
			};
			assert_eq!(sandbox.restarted().1, Ok(said), "{original_is_gone}");
			assert_eq!(sandbox.listed_on_disk(), to, "{original_is_gone}");
		}
	}

	#[test]
	fn carry_out_test_repository_of_jj_stays_where_its_workspaces_look_for_it() {
		let sandbox = Sandbox::new();
		let from = sandbox.jj_repository("shared");
		let to = sandbox.root().join("elsewhere");
		let mut settings = sandbox.listing(&[&from]);
		for disk in Sandbox::BOTH_WAYS {
			assert_eq!(sandbox.moved(disk, &from, &to, &mut settings), Err(MoveError::UsesJj), "{disk:?}");
			assert!(from.join(".jj").exists() && !to.exists());
		}
		// it is no different where i chose git for it
		fs::create_dir_all(from.join(".git/gooey")).expect("a folder");
		fs::write(from.join(".git/gooey/uses-git"), "").expect("written");
		for disk in Sandbox::BOTH_WAYS {
			assert_eq!(sandbox.moved(disk, &from, &to, &mut settings), Err(MoveError::UsesJj), "{disk:?}");
		}
	}
}
