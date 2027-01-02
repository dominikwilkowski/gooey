use {
	super::{Allowed, Commit, Done, Failure, Field, FileStatus, IndexEntry, IndexPath, Repository, Unreadable, Warnings},
	crate::{
		command::{Effect, Invocation},
		undo::{Entry, Journal, JournalError, Kind, SectionSetting, State},
	},
	smol::fs,
	std::{
		collections::BTreeSet,
		ffi::{OsStr, OsString},
		io::ErrorKind,
		os::unix::ffi::{OsStrExt, OsStringExt},
		path::{Component, Path, PathBuf},
		sync::Arc,
	},
};

/// one working tree of a repository: the one it was made with, or one that was added to it
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Worktree {
	pub path: PathBuf,
	/// what is checked out there, and nothing in a repository without files or before the first commit
	pub commit: Option<String>,
	/// the branch that is checked out there, named in full, and nothing where a commit is checked out without one
	pub branch: Option<Vec<u8>>,
	/// a repository that only holds history has no files to show
	pub is_bare: bool,
	/// the reason it was locked with, which is empty when none was given
	pub locked: Option<OsString>,
}

/// the branch that a new working tree checks out
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TreeBranch {
	/// a branch that is there, by its plain name
	Existing(OsString),
	/// a branch that is made for the working tree
	New {
		name: OsString,
		/// the branch, tag or commit that it starts at, where a branch is named in full as in
		/// `refs/heads/topic`
		start: OsString,
		/// whether it follows the branch it starts at
		tracks: bool,
	},
}

/// a working tree to add
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewWorktree {
	/// the folder to make, which must not be there yet, inside a folder that is
	pub folder: PathBuf,
	pub branch: TreeBranch,
}

/// what goes with a working tree when it is removed and is in no commit, and what else stands against
/// removing it without a word
/// it is read for the warning that names it, and the removal takes it back as my word for exactly this
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AtStake {
	/// every file with changes that are not committed, staged or not, and every file that git doesn't track
	/// a folder among them holds a repository of its own, which git lists by the name of the folder alone
	pub files: Vec<FileStatus>,
	/// the commits that no branch, remote branch or tag holds, the newest first: checked out there without a
	/// branch, under a reference that belongs to the working tree alone, or made by git of changes that a merge or
	/// a rebase put aside until it ends
	pub commits: Vec<Commit>,
	/// the files that git ignores, where a folder stands for all that it holds
	pub ignored: Vec<PathBuf>,
	/// the folders among the ignored ones and below them that hold a repository of their own, of which git says nothing
	pub repositories: Vec<PathBuf>,
	/// the files whose changes git doesn't show: it was told not to look at them, or a filter or the rules for
	/// line ends make the same of what they hold and of what is committed
	pub hidden: Vec<PathBuf>,
	/// the words it was locked with, which are empty when none were given
	pub locked: Option<OsString>,
	/// a merge, a pick, a revert, a rebase or a bisect waits for its end there, files are in conflict, or git's
	/// lock on the index says that a command still runs there
	pub is_in_progress: bool,
	/// its own settings, or the list of the files it leaves out, are not the same as in the working tree that is
	/// open, whose settings and list git gives it when an undo adds it again
	pub has_own_settings: bool,
	/// the actions done there through the app whose undo entries go with the working tree, by their numbers, the
	/// newest first: those that can still be undone, and those that only keep what they saved until it is too old
	pub undo_entries: Vec<u64>,
	/// its folder is not there: it was deleted or moved away, or its disk is not connected
	/// nobody can look at its files then, and what git keeps for it goes all the same, such as what is staged
	/// there, settings of its own and a merge or a rebase that waits for its end
	pub is_missing: bool,
}

impl Worktree {
	/// every file and folder that git ignores, with a zero byte after each
	const IGNORED: [&'static str; 6] = ["ls-files", "--others", "--ignored", "--exclude-standard", "--directory", "-z"];
	/// one fact per line and an empty line after each working tree, where a line ends with a zero byte, because a
	/// path can hold a line feed
	const LIST: [&'static str; 4] = ["worktree", "list", "--porcelain", "-z"];

	/// the working tree in the form the undo journal compares, with the settings of its branch and the message that
	/// was typed there
	fn state(self, settings: Vec<SectionSetting>, draft: (String, String)) -> State {
		State::Worktree {
			path: self.path.into_os_string().into_vec(),
			is_there: true,
			branch: self.branch,
			commit: self.commit,
			locked: self.locked.map(OsString::into_vec),
			settings,
			draft,
		}
	}

	pub fn parse(output: &[u8]) -> Option<Vec<Self>> {
		let mut worktrees = Vec::<Self>::new();
		let mut starts_new = true;
		for fact in output.split(|byte| *byte == 0) {
			let (name, value) = Field::split_once(fact, b" ").unwrap_or((fact, b""));
			let text = || OsString::from_vec(value.to_vec());
			// every working tree starts with its path, and nothing else may come first
			match (name, worktrees.last_mut()) {
				(b"", _) => starts_new = true,
				(b"worktree", _) if starts_new && !value.is_empty() => {
					worktrees.push(Self { path: PathBuf::from(text()), ..Self::default() });
					starts_new = false;
				}
				_ if starts_new => return None,
				// before the first commit git names a commit of zeros, which is none
				(b"HEAD", Some(worktree)) => {
					let commit = Some(Field::hash(value)?);
					worktree.commit = commit.filter(|hash| hash.bytes().any(|digit| digit != b'0'));
				}
				(b"branch", Some(worktree)) => worktree.branch = Some(value.to_vec()),
				(b"bare", Some(worktree)) => worktree.is_bare = true,
				(b"locked", Some(worktree)) => worktree.locked = Some(text()),
				// what a later git adds to the list is no reason to lose the list
				_ => {}
			}
		}
		Some(worktrees)
	}
}

impl Repository {
	/// every working tree of the repository, the one that was opened included
	pub async fn worktrees(&self) -> Result<Vec<Worktree>, Failure> {
		let list = Invocation::git(Effect::Reads, &self.folder, &Worktree::LIST);
		let output = Self::read(&self.runner, list, Warnings::SpoilTheAnswer).await?;
		let mut trees = Worktree::parse(&output).ok_or(Failure::Unreadable(Unreadable::Worktrees))?;
		// git lists the working tree that a submodule was made with under its git directory, which only names the
		// folder with the files
		if let Some(main) = trees.first_mut().filter(|main| !main.is_bare)
			&& fs::symlink_metadata(main.path.join(".git")).await.is_err()
		{
			let asked = ["rev-parse", "--show-toplevel"];
			let asked = Invocation::git(Effect::Reads, &main.path, &asked);
			// where it names none, git's own name for the place is all there is
			if let Ok(top) = Self::read(&self.runner, asked, Warnings::SpoilTheAnswer).await {
				main.path = Self::path(top.strip_suffix(b"\n").unwrap_or(&top));
			}
		}
		Ok(trees)
	}

	/// every working tree of a repository that has more than one, and none of any other, which the disk alone tells
	/// so that most repositories cost no command
	pub async fn several_worktrees(&self) -> Result<Vec<Worktree>, Failure> {
		match Self::holds_anything(&self.shared_directory().await?.join("worktrees"))? {
			true => self.worktrees().await,
			false => Ok(Vec::new()),
		}
	}

	/// what removing the working tree in a folder would take along, for the warning that names it before
	/// anybody agrees to it
	pub async fn at_stake(&self, folder: &Path) -> Result<AtStake, Failure> {
		let tree = self.removable(folder).await?;
		let (stake, _) = self.stake_of(&tree).await?;
		Ok(stake)
	}

	/// adds a working tree in a new folder, for a branch that is there or for one that is made for it
	/// git is never told to force it, so a branch that is checked out somewhere stays where it is
	pub(super) async fn create_worktree(&self, new: &NewWorktree) -> Result<Done, Failure> {
		let folder = Self::new_folder(&new.folder).await?;
		let (reference, made_at, add) = match &new.branch {
			TreeBranch::Existing(name) => {
				let reference = Self::reference_of(name);
				let mut listed = self.listed().await?.into_iter();
				// git would take a word that is no branch for a commit, and check that out without a branch
				let Some(branch) = listed.find(|branch| branch.name == reference) else {
					return Err(Failure::NoSuchReference);
				};
				// git lists a working tree under the branch that a pointer leads to
				let reference = if branch.points_at.is_empty() { reference } else { branch.points_at };
				let add = self.tree_command(&["worktree", "add", "--quiet", "--no-checkout"]);
				(reference, None, add.operand(&folder)?.operand(name)?)
			}
			TreeBranch::New { name, start, tracks } => {
				let name = self.on_this_mac(name).await?;
				let reference = self.new_reference(&name, None).await?;
				let made_at = self.resolved(start).await?;
				// what the new branch follows is said here, not by my settings
				let following = if *tracks { "--track" } else { "--no-track" };
				// the name goes in as the value of the option, so git can't take it for anything else, and this
				// option never moves a branch that is already there
				let add = self
					.tree_command(&["worktree", "add", "--quiet", "--no-checkout", following])
					.option("-b", name)
					// or git would take the twin of a start whose accent is two signs
					.as_spelled_in(start);
				(reference, Some(made_at), add.operand(&folder)?.operand(start)?)
			}
		};
		// a branch that is there already has its settings to itself, and no undo deletes it
		let own = match &new.branch {
			TreeBranch::New { .. } => self.settings_before(&reference).await?,
			TreeBranch::Existing(_) => None,
		};
		let create = async {
			let created = self.add_tree(add, &folder).await;
			// git makes the branch before the working tree, and a failure in between would leave behind a branch
			// that no undo knows, so it goes again, which git refuses for a branch that got its working tree
			if created.is_err() && made_at.is_some() && self.exact(&reference).await.ok() == Some(made_at) {
				self.delete_left_behind(&reference, own.as_ref()).await.ok();
			}
			created
		};
		let title = format!("Add worktree {}", Self::name_of(&folder).display());
		let before = self.tree_at(folder.as_os_str().as_bytes(), &Some(reference.clone())).await?;
		self.change_with(Kind::Created, title, before, own.clone(), create).await?;
		Ok(Done::Quietly)
	}

	/// removes the working tree in a folder, if what it holds is exactly what i agreed to lose with it
	pub(super) async fn remove_worktree(&self, folder: &Path, agreed: &AtStake) -> Result<Done, Failure> {
		let tree = self.removable(folder).await?;
		// read again at the last moment, because a file can have been written since the warning was shown
		let (stake, journal) = self.stake_of(&tree).await?;
		if stake != *agreed {
			return Err(Failure::NotAsAgreed);
		}
		// what its undo entries keep alive is held by references of the repository, which stay when the journal
		// goes, also those of entries that are too old to be anything to lose
		let pins = [stake.undo_entries, journal.expired()?].concat();
		// git looks once more for changes and for files it doesn't track, unless it is told that they can go
		let mut options = vec!["worktree", "remove"];
		if !agreed.files.is_empty() {
			options.push("--force");
		}
		let remove = self.tree_command(&options).operand(&tree.path)?;
		let unlock = self.tree_command(&["worktree", "unlock"]);
		let unlock = unlock.operand(&tree.path)?;
		let lock = self.tree_command(&["worktree", "lock"]);
		let removing = async {
			let Some(words) = &tree.locked else {
				return self.succeed(remove).await;
			};
			// the lock is taken off, where the other way would be to have git pass over its own look at the files
			self.succeed(unlock).await?;
			let removed = self.succeed(remove).await;
			if removed.is_err() {
				// a working tree that stays is locked as it was
				let lock = lock.option("--reason", words).operand(&tree.path)?;
				self.succeed(lock).await.ok();
			}
			removed
		};
		let title = format!("Remove worktree {}", Self::name_of(&tree.path).display());
		let before = self.tree_at(tree.path.as_os_str().as_bytes(), &tree.branch).await?;
		let entry = self.change(Kind::Deleted, title, before, removing).await?;
		// only a working tree that is gone has no use for them, whatever git said about removing it
		for pin in pins.into_iter().filter(|_| entry.is_some()) {
			// nothing lets these go later, and one that stays only keeps what nobody asks for anymore
			self.unpin(pin).await.ok();
		}
		Ok(entry.map_or(Done::Quietly, Done::Deleted))
	}

	/// the working tree in a folder as it is now, in the form the undo journal compares, with the branch that
	/// an action is about while no working tree stands there
	pub(super) async fn tree_at(&self, folder: &[u8], branch: &Option<Vec<u8>>) -> Result<State, Failure> {
		let mut trees = self.worktrees().await?.into_iter();
		if let Some(tree) = trees.find(|tree| tree.path.as_os_str().as_bytes() == folder) {
			let names = tree.branch.iter().map(Vec::as_slice).collect::<Vec<_>>();
			let State::Branches(branches) = self.branches(&names).await? else {
				return Err(Failure::Journal(JournalError::Damaged));
			};
			let settings = branches.into_iter().flat_map(|branch| branch.settings);
			// the one that holds the repository has no place there, and no action here adds or removes it
			let kept = self.kept_for(&tree.path).await;
			let draft = kept.map(|kept| Self::draft_in(&kept).read()).unwrap_or_default();
			return Ok(tree.state(settings.collect(), draft));
		}
		let commit = match branch {
			Some(branch) => self.exact(branch).await?,
			None => None,
		};
		Ok(State::Worktree {
			path: folder.to_vec(),
			is_there: false,
			branch: branch.clone(),
			commit,
			locked: None,
			settings: Vec::new(),
			draft: Default::default(),
		})
	}

	/// takes back an action that added or removed a working tree
	pub(super) async fn put_worktree_back(&self, entry: &Entry, after: &State, now: &State) -> Result<Done, Failure> {
		let stale = || Failure::UndoStale(entry.title.clone());
		let (State::Worktree { is_there: was_there, .. }, State::Worktree { is_there: is_left, .. }) =
			(&entry.before, after)
		else {
			return Err(Failure::Journal(JournalError::Damaged));
		};
		// a working tree that got a commit, a lock, another branch or another setting of its branch since, or a
		// folder that has a working tree again, would be lost or overwritten
		if now != after {
			return Err(stale());
		}
		// an entry is only what the app writes when the working tree went the way its kind says, and an entry
		// that came with the repository must not get a working tree removed that it merely names
		match (entry.kind, was_there, is_left) {
			(Kind::Created, false, _) => self.take_worktree_away(entry, after).await?,
			// git refused the removal after the lock was taken off, and the lock could not be put back
			(Kind::Deleted, true, true) => return Err(stale()),
			(Kind::Deleted, true, false) => self.add_worktree_again(entry).await?,
			_ => return Err(Failure::Journal(JournalError::Damaged)),
		}
		self.journal().retire(entry.id)?;
		Ok(Done::Undone(entry.title.clone()))
	}

	/// whether a working tree that an action added, and that is gone from its folder, was only moved
	/// it still has its branch checked out, which the first one, that no move takes anywhere, can have by now, or git's
	/// own folder for it is there, which was made while the action ran and stays where it is
	pub(super) async fn stands_elsewhere(&self, entry: &Entry, branch: &Option<Vec<u8>>) -> Result<bool, Failure> {
		let trees = self.worktrees().await?;
		if trees.iter().skip(1).any(|tree| tree.branch == *branch) {
			return Ok(true);
		}
		let began = Journal::moment(entry.id);
		let ended = self.journal().written(entry.id);
		let kept = self.shared_directory().await?.join("worktrees").read_dir();
		let mut kept = kept.into_iter().flatten().flatten();
		Ok(kept.any(|kept| {
			let made = kept.metadata().and_then(|kept| kept.created());
			made.is_ok_and(|made| made >= began && Some(made) <= ended)
		}))
	}

	/// removes the working tree that an action added, and deletes the branch that was made for it
	async fn take_worktree_away(&self, entry: &Entry, left: &State) -> Result<(), Failure> {
		let stale = || Failure::UndoStale(entry.title.clone());
		let (
			State::Worktree { path, branch, commit, .. },
			State::Worktree { is_there, branch: branch_left, commit: commit_left, .. },
		) = (&entry.before, left)
		else {
			return Err(Failure::Journal(JournalError::Damaged));
		};
		// a hook can have checked out another branch there, which is not the one that was made
		if branch_left != branch {
			return Err(stale());
		}
		// a branch that was made for the working tree goes with it, through the same gate as a branch that i
		// delete
		let made = commit_left.as_ref().filter(|_| commit.is_none());
		let made = made.zip(branch.as_ref());
		if let Some((commit, reference)) = made {
			self.can_go(reference).await?;
			// the branch may be all that holds its commit
			self.point_pin_at(entry.id, commit).await?;
		}
		if *is_there {
			let folder = Self::path(path);
			// only a working tree that holds nothing of its own goes with an undo, and none whose folder holds
			// something else by now or is missing, because it may only have been moved
			match self.at_stake(&folder).await {
				Ok(stake) if stake == AtStake::default() => {}
				Ok(_) | Err(Failure::HoldsSubmodules | Failure::HoldsWorkingTrees | Failure::NoSuchWorkingTree) => {
					return Err(stale());
				}
				Err(refusal) => return Err(refusal),
			}
			let remove = self.tree_command(&["worktree", "remove"]);
			self.succeed(remove.operand(&folder)?).await?;
		}
		if let Some((commit, reference)) = made {
			let deleted = self.delete_made(entry, reference, commit).await;
			let is_refused = matches!(&deleted, Err(refusal) if !matches!(refusal, Failure::UndoStale(_)));
			if *is_there && is_refused && self.exact(reference).await?.is_some() {
				// the working tree is gone, so nothing is left to try again, and git says why the branch stays
				self.journal().retire(entry.id)?;
			}
			deleted?;
		}
		Ok(())
	}

	/// adds the working tree that an action removed again, in its folder and with its branch and its lock
	async fn add_worktree_again(&self, entry: &Entry) -> Result<(), Failure> {
		let stale = || Failure::UndoStale(entry.title.clone());
		let State::Worktree { path, branch, commit, locked, draft, .. } = &entry.before else {
			return Err(Failure::Journal(JournalError::Damaged));
		};
		// a working tree that had no commit yet can't be added again as it was
		let Some(commit) = commit else {
			return Err(stale());
		};
		let folder = Self::path(path);
		// an entry that came with the repository could have its files written anywhere on this disk, so only a
		// folder gets one again that the app removed according to the log
		let removals = [&["worktree", "remove"][..], &["worktree", "remove", "--force"]];
		let logged = removals.map(|options| {
			let removal = self.tree_command(options).operand(&folder)?;
			let has_started = self.runner.log().has_started(&removal);
			has_started.map_err(Failure::Unlogged)
		});
		// one proof is enough, and a day that can't be read counts only where neither removal is found
		if !logged.contains(&Ok(true)) {
			for answer in logged {
				answer?;
			}
			return Err(Failure::RemovalNotLogged(entry.title.clone()));
		}
		// what was checked out must still be here
		if !self.holds(std::iter::once(commit)).await? {
			return Err(stale());
		}
		// and nothing may stand where the folder comes back
		let removed_at = Journal::moment(entry.id);
		match fs::symlink_metadata(&folder).await {
			Err(error) if error.kind() == ErrorKind::NotFound => {}
			// git forgets a working tree also where it can't delete all of its files
			Ok(left) if left.created().is_ok_and(|made| made < removed_at) => {
				return Err(Failure::LeftInTheWay(folder));
			}
			_ => return Err(stale()),
		}
		let mut options = vec!["worktree", "add", "--quiet", "--no-checkout"];
		if branch.is_none() {
			options.push("--detach");
		}
		if locked.is_some() {
			options.push("--lock");
		}
		let mut add = self.tree_command(&options);
		if let Some(words) = locked {
			add = add.option("--reason", OsStr::from_bytes(words));
		}
		// git refuses where the branch is checked out in another working tree by now
		let checked_out = match branch {
			Some(branch) => OsStr::from_bytes(Self::short(branch)),
			None => OsStr::new(commit),
		};
		let add = add.operand(&folder)?.operand(checked_out);
		let added = self.add_tree(add.map_err(|_| stale())?, &folder).await;
		if *draft != Default::default()
			&& let Ok(linked) = self.linked(&folder).await
		{
			linked.draft().keep(&Default::default(), draft)?;
		}
		// a hook that runs after the checkout can fail, and then the working tree is back all the same
		if self.tree_at(path, branch).await? != entry.before {
			added?;
		}
		Ok(())
	}

	/// adds a working tree with a command that writes no files, and writes them the way git does it, once the
	/// programs were asked about that its own settings name, which can hold for one branch or one folder alone
	async fn add_tree(&self, add: Invocation, folder: &Path) -> Result<(), Failure> {
		self.succeed(add).await?;
		let filled = async {
			let linked = self.linked(folder).await?;
			let commit = linked.resolved(OsStr::new("HEAD")).await?;
			let write = ["reset", "--quiet", "--hard"];
			let write = Invocation::git(Effect::Writes, &linked.folder, &write);
			linked.succeed(write).await?;
			Ok((linked, commit))
		};
		match filled.await {
			Ok((linked, commit)) => {
				let hook = ["hook", "run", "--ignore-missing", "post-checkout"];
				// the zeros in place of a commit tell the hook that the working tree is new
				let hook = Invocation::git(Effect::Writes, &linked.folder, &hook).paths([
					"0".repeat(commit.len()),
					commit,
					String::from("1"),
				]);
				linked.succeed(hook).await.map(drop)
			}
			Err(refusal) => {
				// nothing of mine is in there yet, and git asks for the second word where it is locked already
				let remove = self.tree_command(&["worktree", "remove", "--force", "--force"]);
				self.succeed(remove.operand(folder)?).await.ok();
				Err(refusal)
			}
		}
	}

	/// the working tree that git lists under a folder, if it is not the one that holds the repository
	async fn removable(&self, folder: &Path) -> Result<Worktree, Failure> {
		let trees = self.worktrees().await?;
		// git lists the working tree that the repository was made with first, and that one holds the repository
		if trees.first().is_some_and(|main| main.path == folder) {
			return Err(Failure::MainWorkingTree);
		}
		let tree = trees.into_iter().find(|tree| tree.path == folder);
		tree.ok_or(Failure::NoSuchWorkingTree)
	}

	/// what a working tree holds that is in no commit or under no name, and what else stands against removing
	/// it without a word, together with its undo journal, which lives in what git removes with it
	async fn stake_of(&self, tree: &Worktree) -> Result<(AtStake, Journal), Failure> {
		let mut stake = AtStake { locked: tree.locked.clone(), ..AtStake::default() };
		// git goes on listing a working tree under the path it was made with, in other letters than the disk has or
		// through a link, so places are compared by what they are and not by how they are spelled
		let real = |place: &Path| {
			let real = place.canonicalize();
			real.map_err(Failure::unreadable)
		};
		let kept = real(&self.kept_for(&tree.path).await?)?;
		// the undo journal of the working tree that is open lives in what git removes with it
		if kept == real(&self.git_directory)? {
			return Err(Failure::OpenWorkingTree);
		}
		match fs::symlink_metadata(&tree.path).await {
			// a folder that is gone holds no files that could be looked at, while git still keeps the rest of the
			// working tree and removes all of it
			Err(error) if error.kind() == ErrorKind::NotFound => {
				if Self::holds_anything(&kept.join("modules"))? {
					return Err(Failure::HoldsSubmodules);
				}
				// a commit that is checked out without a branch may be under no other name than this working tree
				if let (None, Some(commit)) = (&tree.branch, &tree.commit) {
					stake.commits = self.on_no_branch(commit).await?;
				}
				let journal = Journal::new(&kept).keeping(self.runner.undo_kept());
				stake.undo_entries = journal.kept()?;
				stake.is_missing = true;
				return Ok((stake, journal));
			}
			Err(error) => return Err(Failure::FileUnreadable(error.kind())),
			Ok(_) => {}
		}
		let linked = self.linked(&tree.path).await?;
		// what stands there can be a link to another working tree, or another repository, and what that holds is
		// not what goes with this working tree
		if kept != real(&linked.git_directory)? {
			return Err(Failure::NoSuchWorkingTree);
		}
		// git removes the whole folder, also what is locked or open in there
		let around = real(&tree.path)?;
		let trees = self.worktrees().await?;
		let mut others = trees.iter().filter(|other| other.path != tree.path);
		if others.any(|other| real(&other.path).is_ok_and(|other| other.starts_with(&around))) {
			return Err(Failure::HoldsWorkingTrees);
		}
		let read = |options: &[&'static str]| {
			let asked = Invocation::git(Effect::Reads, &linked.folder, options);
			Self::read(&linked.runner, asked, Warnings::SpoilTheAnswer)
		};
		let index = IndexPath::parse(&read(&IndexPath::LIST).await?).ok_or(Failure::Unreadable(Unreadable::Index))?;
		if linked.holds_submodules(&index)? {
			return Err(Failure::HoldsSubmodules);
		}
		let ignored = Invocation::git(Effect::Reads, &linked.folder, &Worktree::IGNORED);
		let ignored = linked.listed_names(ignored).await?;
		let files = linked.status().await?.files;
		let hidden = linked.hidden().await?;
		let mut hidden = hidden.iter().map(|name| Self::path(name)).collect::<Vec<_>>();
		let named = files.iter().map(|file| &file.path).chain(&hidden);
		let unseen = linked.changed_unseen(&index, &named.collect()).await?;
		hidden.extend(unseen);
		// each of the two ways to rebase has a folder of its own
		let mut put_aside = linked.kept("rebase-merge/autostash").await?;
		if put_aside.is_none() {
			put_aside = linked.kept("rebase-apply/autostash").await?;
		}
		let put_aside = put_aside.and_then(|hash| Field::hash(hash.trim_ascii_end()));
		let journal = linked.journal();
		// the marks of a bisect and of the picks that are still to come go with the working tree, and git deletes
		// its own lock along with it
		let is_at_rest = Self::is_at_rest(&linked.git_directory).is_ok();
		let (top, below) = (linked.folder.clone(), ignored.clone());
		let repositories = smol::unblock(move || Self::repositories_in(&top, below)).await?;
		let stake = AtStake {
			files,
			repositories,
			commits: linked.only_in_this_tree(put_aside).await?,
			ignored,
			hidden,
			is_in_progress: !is_at_rest || linked.concludes_something().await?,
			has_own_settings: self.differs_in_settings(&linked).await?,
			undo_entries: journal.kept()?,
			..stake
		};
		Ok((stake, journal))
	}

	/// what stands in the folder of a workspace of jj that nothing of jj has: the files that git ignores and the
	/// repositories inside it, and apart from that the files that git doesn't know either and the ones that it lists
	pub(crate) async fn beside_jj(&self) -> Result<(AtStake, Vec<PathBuf>, Vec<PathBuf>), Failure> {
		let index = Invocation::git(Effect::Reads, &self.folder, &IndexPath::LIST);
		let index = Self::read(&self.runner, index, Warnings::SpoilTheAnswer).await?;
		let index = IndexPath::parse(&index).ok_or(Failure::Unreadable(Unreadable::Index))?;
		if self.holds_submodules(&index)? {
			return Err(Failure::HoldsSubmodules);
		}
		let mut ignored = self.listed_names(Invocation::git(Effect::Reads, &self.folder, &Worktree::IGNORED)).await?;
		// the folder that jj keeps its own things in ignores itself
		ignored.retain(|name| !name.starts_with(".jj"));
		let untracked = ["ls-files", "--others", "--exclude-standard", "-z"];
		let untracked = self.listed_names(Invocation::git(Effect::Reads, &self.folder, &untracked)).await?;
		let (top, below) = (self.folder.clone(), ignored.clone());
		let mut repositories = smol::unblock(move || Self::repositories_in(&top, below)).await?;
		let mut loose = Vec::new();
		for file in untracked {
			// git goes into one of jj without a folder for git, and jj into neither
			let mut around = file.ancestors().filter(|folder| !folder.as_os_str().is_empty()).collect::<Vec<_>>();
			around.reverse();
			match around.into_iter().find(|folder| Self::is_repository(&self.folder.join(folder))) {
				Some(repository) => repositories.push(repository.join("")),
				None => loose.push(file),
			}
		}
		repositories.sort();
		repositories.dedup();
		let listed = index.iter().map(|path| Self::path(&path.path));
		let listed = listed.filter(|file| {
			let on_disk = self.folder.join(file).symlink_metadata();
			on_disk.is_ok_and(|file| !file.is_dir())
		});
		Ok((AtStake { ignored, repositories, ..AtStake::default() }, loose, listed.collect()))
	}

	fn is_repository(folder: &Path) -> bool {
		[".git", ".jj"].iter().any(|own| folder.join(own).symlink_metadata().is_ok())
	}

	/// the folders among some and below them that hold a repository of their own, where one inside another goes with it
	/// no link is followed, so this ends, and what goes away meanwhile is nothing to lose
	fn repositories_in(top: &Path, mut unsearched: Vec<PathBuf>) -> Result<Vec<PathBuf>, Failure> {
		let mut repositories = Vec::new();
		unsearched.retain(|name| {
			let found = top.join(name).symlink_metadata();
			found.is_ok_and(|found| found.is_dir())
		});
		while let Some(folder) = unsearched.pop() {
			let on_disk = top.join(&folder);
			if Self::is_repository(&on_disk) {
				// with a slash at the end, as git names such a folder
				repositories.push(folder.join(""));
				continue;
			}
			let entries = match on_disk.read_dir() {
				Err(error) if error.kind() == ErrorKind::NotFound => continue,
				entries => entries.map_err(Failure::unreadable)?,
			};
			for entry in entries {
				let entry = entry.map_err(Failure::unreadable)?;
				if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
					unsearched.push(folder.join(entry.file_name()));
				}
			}
		}
		repositories.sort();
		Ok(repositories)
	}

	/// the files that hold other bytes than git writes for them while git sees no change in them, beside the ones
	/// that are named already
	async fn changed_unseen(&self, index: &[IndexPath], named: &BTreeSet<&PathBuf>) -> Result<Vec<PathBuf>, Failure> {
		let mut files = Vec::new();
		for path in index {
			let file = Self::path(&path.path);
			let on_disk = self.folder.join(&file).symlink_metadata();
			if let [entry] = &path.entries[..]
				&& !named.contains(&file)
				&& on_disk.is_ok_and(|file| file.is_file())
			{
				files.push((file, entry.blob.clone()));
			}
		}
		self.hidden_among(None, &files).await
	}

	/// where git keeps what belongs to the working tree in a folder alone, which no command of git says for a
	/// working tree whose folder is gone
	async fn kept_for(&self, folder: &Path) -> Result<PathBuf, Failure> {
		let shared = self.shared_directory().await?;
		// every working tree that was added has a folder there, with a file that names the `.git` file of its own
		// folder
		let link = folder.join(".git");
		for kept in shared.join("worktrees").read_dir().map_err(Failure::unreadable)? {
			let kept = kept.map_err(Failure::unreadable)?.path();
			let Ok(named) = fs::read(kept.join("gitdir")).await else {
				continue;
			};
			// with `worktree.useRelativePaths` git writes the way there from this place, which leads through a
			// folder that is gone and can only be followed by its words
			let named = kept.join(Self::path(named.strip_suffix(b"\n").unwrap_or(&named)));
			let mut place = PathBuf::new();
			for part in named.components() {
				if part == Component::ParentDir {
					place.pop();
				} else {
					place.push(part);
				}
			}
			if place == link {
				return Ok(kept);
			}
		}
		// what can't be found can't be looked at, and is not removed on the guess that it holds nothing
		Err(Failure::Unreadable(Unreadable::Worktrees))
	}

	/// whether anything stands in a folder, which a folder that is not there says no to
	fn holds_anything(folder: &Path) -> Result<bool, Failure> {
		match folder.read_dir() {
			Ok(mut names) => Ok(names.next().is_some()),
			Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => Ok(false),
			Err(error) => Err(Failure::FileUnreadable(error.kind())),
		}
	}

	/// whether something goes with this working tree that no list of files names: what a submodule holds, or
	/// another repository between tracked files, which can have commits and changes that are nowhere else
	/// git refuses to remove a working tree with a submodule that was set up, but only while it is not told that
	/// changed files can go
	fn holds_submodules(&self, index: &[IndexPath]) -> Result<bool, Failure> {
		// the repository of a submodule stays with the working tree when the submodule leaves the index
		if Self::holds_anything(&self.git_directory.join("modules"))? {
			return Ok(true);
		}
		let mut folders = BTreeSet::new();
		for path in index {
			let place = Path::new(OsStr::from_bytes(&path.path));
			let mut entries = path.entries.iter();
			// git looks into the folder of a submodule only once that was set up
			if entries.any(|entry| entry.mode == IndexEntry::SUBMODULE) && Self::holds_anything(&self.folder.join(place))? {
				return Ok(true);
			}
			folders.extend(place.ancestors().skip(1));
		}
		// the top has a `.git` of its own, which is the one of this working tree
		folders.remove(Path::new(""));
		Ok(folders.iter().any(|folder| {
			let repository = self.folder.join(folder).join(".git");
			repository.symlink_metadata().is_ok()
		}))
	}

	/// whether a working tree has other settings of its own than this one, or leaves out other files
	/// git copies both from here when it adds the working tree again, and nothing keeps those that were there
	async fn differs_in_settings(&self, linked: &Self) -> Result<bool, Failure> {
		if linked.kept("config.worktree").await? != self.kept("config.worktree").await? {
			return Ok(true);
		}
		// git leaves the list here when files are no longer left out, and doesn't copy it then
		let left_out = linked.kept("info/sparse-checkout").await?;
		Ok(left_out.is_some() && left_out != self.kept("info/sparse-checkout").await?)
	}

	/// a working tree of this repository as a repository of its own, for which the programs count as allowed
	/// that were allowed here, beside those that were allowed for its own folder
	/// git is run in its folder, so its own settings are asked about first
	pub(crate) async fn linked(&self, folder: &Path) -> Result<Self, Failure> {
		// a folder without this file is no working tree, whatever stands there by now
		if fs::symlink_metadata(folder.join(".git")).await.is_err() {
			return Err(Failure::NoSuchWorkingTree);
		}
		// the settings of the repository are one file for all its working trees
		let shared = Allowed { folder: folder.to_path_buf(), programs: self.allowed_here() };
		let allowed = [self.allowed(), vec![shared]].concat();
		Self::open(folder, Arc::clone(&self.runner), &allowed).await
	}

	/// the folder of a new working tree under its real name, which must not be there yet, inside a folder
	/// that is
	pub(crate) async fn new_folder(folder: &Path) -> Result<PathBuf, Failure> {
		let (true, Some(around), Some(name)) = (folder.is_absolute(), folder.parent(), folder.file_name()) else {
			return Err(Failure::NotANewFolder);
		};
		// git lists a working tree by its real path, and the undo journal finds it by that
		let around = match fs::canonicalize(around).await {
			Ok(around) => around,
			Err(error) if error.kind() == ErrorKind::NotFound => {
				return Err(Failure::NotANewFolder);
			}
			Err(error) => return Err(Failure::FileUnreadable(error.kind())),
		};
		let folder = around.join(name);
		match fs::symlink_metadata(&folder).await {
			Err(error) if error.kind() == ErrorKind::NotFound => Ok(folder),
			Err(error) => Err(Failure::FileUnreadable(error.kind())),
			// git would take a folder that is empty, and a link would lead to another place
			Ok(_) => Err(Failure::NotANewFolder),
		}
	}

	/// a command that changes working trees and gets the folder of one on its command line, which must reach
	/// git with the signs it is written with
	fn tree_command(&self, options: &[&'static str]) -> Invocation {
		Invocation::git(Effect::Writes, &self.folder, options).as_spelled()
	}

	/// the name of the folder of a working tree, for the words about an action
	fn name_of(folder: &Path) -> &OsStr {
		folder.file_name().unwrap_or(folder.as_os_str())
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{AtStake, NewWorktree, TreeBranch, Worktree},
		crate::{
			command::{Effect, Invocation, LogError},
			git::{Action, Allowed, Change, Conflict, Done, Failure, FileState, FileStatus, Repository, Unreadable, Upto},
			sandbox::{Random, Sandbox},
			undo::{Journal, JournalError, Kind, State},
		},
		jiff::civil::Date,
		std::{
			env,
			ffi::{OsStr, OsString},
			fs::{self, Permissions},
			io::ErrorKind,
			os::unix::{
				ffi::OsStrExt,
				fs::{PermissionsExt, symlink},
			},
			path::{Path, PathBuf},
			sync::Arc,
			time::Duration,
		},
	};

	impl Sandbox {
		fn worktrees(&self, folder: &Path) -> Vec<Worktree> {
			smol::block_on(self.open(folder).worktrees()).expect("a list")
		}

		/// a working tree that was added in a terminal
		fn added_tree(&self, folder: &Path, name: &str, options: &[&'static str], commit: &str) -> PathBuf {
			let tree = self.root().join(name);
			let add = Invocation::git(Effect::Writes, folder, options).operand(&tree);
			assert!(self.run(add.and_then(|add| add.operand(commit)).expect("names")).succeeded(), "{name:?}");
			tree
		}

		/// a command of a terminal that names the folder of a working tree
		fn tree_git(&self, folder: &Path, options: &[&'static str], tree: &Path) {
			let command = Invocation::git(Effect::Writes, folder, options).operand(tree);
			assert!(self.run(command.expect("a name")).succeeded(), "{options:?}");
		}

		/// everything that adding and removing a working tree may or may not change beside the files: the
		/// working trees, the branches and tags, and the settings
		fn trees_and_branches(&self, folder: &Path) -> String {
			let trees = self.text(folder, &["worktree", "list", "--porcelain", "-z"]);
			let references = self.text(
				folder,
				&["for-each-ref", "--format=%(refname) %(objectname)", "refs/heads", "refs/tags", "refs/remotes"],
			);
			let settings = self.text(folder, &["config", "--local", "--list"]);
			format!("{trees}\n{references}\n{settings}")
		}

		fn new_tree(tree: &Path, branch: TreeBranch) -> Action {
			Action::CreateWorktree(NewWorktree { folder: tree.to_path_buf(), branch })
		}

		fn removal(tree: &Path, agreed: &AtStake) -> Action {
			Action::RemoveWorktree(tree.to_path_buf(), agreed.clone())
		}

		fn at_stake(&self, folder: &Path, tree: &Path) -> Result<AtStake, Failure> {
			smol::block_on(self.open(folder).at_stake(tree))
		}

		fn is_gone(tree: &Path) -> bool {
			tree.symlink_metadata().is_err()
		}

		/// writes over the file of a working tree and discards that change through the app, as its own window
		/// does, which leaves the file as it was and the text in nothing but the undo entry whose number comes back
		fn discarded_in(&self, tree: &Path, text: &[u8]) -> (Repository, u64) {
			fs::write(tree.join("file"), text).expect("written");
			let opened = Repository::open(tree, Arc::clone(self.runner()), &[]);
			let opened = smol::block_on(opened).expect("opens");
			let discard = Action::Discard(vec![PathBuf::from("file")], Upto::Commit);
			let discarded = smol::block_on(opened.apply(discard));
			let Ok(Done::Discarded(entry)) = discarded else { panic!("discarded: {discarded:?}") };
			(opened, entry)
		}

		/// the references that keep alive what undo entries saved
		fn pins(&self, folder: &Path) -> String {
			let list = ["for-each-ref", "--format=%(refname)", "refs/gooey/undo"];
			self.text(folder, &list)
		}

		/// settings that name a program for a filter in every working tree that a condition fits, and the file
		/// that says that the program ran
		fn planting(&self, folder: &Path, condition: &str) -> PathBuf {
			let ran = self.root().join("ran");
			let smudge = format!("touch '{}' && cat", ran.display());
			fs::write(folder.join(".git/extra"), format!("[filter \"planted\"]\n\tsmudge = {smudge}\n")).expect("written");
			let include = Invocation::git(Effect::Writes, folder, &["config"])
				.operand(format!("includeIf.{condition}.path"))
				.expect("a name");
			assert!(self.run(include.value("extra")).succeeded());
			ran
		}

		fn open_allowed(&self, folder: &Path, allowed: Allowed) -> Repository {
			let allowed = [allowed];
			let opened = Repository::open(folder, Arc::clone(self.runner()), &allowed);
			smol::block_on(opened).expect("every program is allowed")
		}

		/// a repository on main with files in the folders in and out, and a branch named other at the same commit
		fn with_parts(&self, name: &str) -> PathBuf {
			let folder = self.repository(name);
			for part in ["in", "out"] {
				fs::create_dir(folder.join(part)).expect("a folder");
				fs::write(folder.join(part).join("file"), b"1\n").expect("written");
			}
			self.commit(&folder, "file", "1\n");
			self.git(&folder, &["branch", "other"]);
			folder
		}

		/// a repository on main, with a branch named with-inner that holds a submodule in the folder inner
		fn with_submodule_branch(&self) -> PathBuf {
			// git refuses to clone a submodule from this disk unless my settings allow it
			fs::write(self.root().join("home/.gitconfig"), "[protocol \"file\"]\n\tallow = always\n").expect("written");
			self.committed("inner", &[("file", b"1\n")]);
			let folder = self.committed("outer", &[("file", b"1\n")]);
			self.git(&folder, &["checkout", "--quiet", "-b", "with-inner"]);
			self.git(&folder, &["submodule", "--quiet", "add", "../inner", "inner"]);
			self.git(&folder, &["commit", "--quiet", "--message=a submodule"]);
			self.git(&folder, &["checkout", "--quiet", "main"]);
			folder
		}
	}

	impl TreeBranch {
		fn existing(name: &str) -> Self {
			Self::Existing(OsString::from(name))
		}

		fn new(name: &str, start: &str, tracks: bool) -> Self {
			Self::New { name: OsString::from(name), start: OsString::from(start), tracks }
		}
	}

	impl FileStatus {
		fn of(path: &str, state: FileState) -> Self {
			Self { path: PathBuf::from(path), original: None, state, submodule: false, is_gone: false }
		}
	}

	impl AtStake {
		/// what is at stake where the folder of a working tree is gone and git keeps nothing for it that is named
		fn gone() -> Self {
			Self { is_missing: true, ..Self::default() }
		}
	}

	#[test]
	fn several_worktrees_test_repository_with_one_costs_no_command_and_any_other_is_seen_from_each() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("one");
		let repository = sandbox.open(&folder);
		let several = |repository: &Repository| smol::block_on(repository.several_worktrees()).expect("a list");
		let before = sandbox.entries().len();
		assert_eq!(several(&repository), []);
		assert_eq!(sandbox.entries().len(), before);
		let tree = sandbox.linked_tree(&folder, "two", "other");
		for seen_from in [&folder, &tree] {
			let open = Repository::open(seen_from, sandbox.runner().clone(), &[]);
			let trees = several(&smol::block_on(open).expect("opens")).into_iter();
			let paths = trees.map(|tree| tree.path).collect::<Vec<_>>();
			assert_eq!(paths, [folder.clone(), tree.clone()]);
		}
	}

	#[test]
	fn create_worktree_test_branch_is_checked_out_in_the_new_folder_and_undo_leaves_no_trace() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("create");
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "other"]);
		sandbox.commit(&folder, "file", "2\n");
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		let main = sandbox.text(&folder, &["rev-parse", "refs/heads/main"]);
		let other = sandbox.text(&folder, &["rev-parse", "refs/heads/other"]);
		let tree = sandbox.root().join("second tree");
		let title = String::from("Add worktree second tree");
		let start = (sandbox.trees_and_branches(&folder), sandbox.snapshot(&folder));
		for (branch, name, commit, content, follows) in [
			(TreeBranch::existing("other"), "other", &other, "2\n", ""),
			(TreeBranch::new("topic", "refs/heads/other", false), "topic", &other, "2\n", ""),
			(
				TreeBranch::new("followed", "refs/remotes/origin/main", true),
				"followed",
				&main,
				"1\n",
				"refs/remotes/origin/main",
			),
			(TreeBranch::new("on-its-own", "refs/remotes/origin/main", false), "on-its-own", &main, "1\n", ""),
		] {
			let created = sandbox.apply(&folder, Sandbox::new_tree(&tree, branch));
			assert_eq!(created, Ok(Done::Quietly), "{name}");
			let reference = format!("refs/heads/{name}");
			let expected = Worktree {
				path: tree.clone(),
				commit: Some(commit.clone()),
				branch: Some(reference.clone().into_bytes()),
				..Worktree::default()
			};
			assert_eq!(sandbox.worktrees(&folder)[1..], [expected], "{name}");
			assert_eq!(fs::read_to_string(tree.join("file")).expect("checked out"), content, "{name}");
			let followed = sandbox.text(&folder, &["for-each-ref", "--format=%(upstream)=%(refname)", "refs/heads"]);
			assert!(followed.lines().any(|line| line == format!("{follows}={reference}")), "{name}: {followed}");
			assert_eq!(sandbox.snapshot(&folder), start.1, "{name}: the first working tree stays as it is");
			assert_eq!(sandbox.undoable(&folder), Ok(Some(title.clone())), "{name}");
			assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(title.clone())), "{name}");
			assert!(Sandbox::is_gone(&tree), "{name}");
			assert_eq!((sandbox.trees_and_branches(&folder), sandbox.snapshot(&folder)), start, "{name}");
			assert_eq!(sandbox.undoable(&folder), Ok(None), "{name}");
		}
	}

	#[test]
	fn create_worktree_test_start_whose_accent_is_two_signs_is_checked_out_and_not_its_twin() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_accents("twins");
		let tree = sandbox.root().join("tree");
		let branch = TreeBranch::new("topic", "refs/heads/cafe\u{301}", true);
		let created = sandbox.apply(&folder, Sandbox::new_tree(&tree, branch));
		assert_eq!(created, Ok(Done::Quietly));
		assert_eq!(["mine", "twin"].map(|own| tree.join(own).exists()), [true, false]);
		let follows = sandbox.text(&folder, &["config", "branch.topic.merge"]);
		assert_eq!(follows, "refs/heads/cafe\u{301}");
	}

	#[test]
	fn create_worktree_test_folder_name_that_git_could_take_for_something_else_is_a_folder() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("odd names");
		let start = sandbox.trees_and_branches(&folder);
		for name in [
			"with space and\nline feed",
			"caf\u{e9} \u{1f600}",
			"cafe\u{301}",
			"-rf",
			"--force",
			"-",
			"*",
			"a:b",
			"tree.git",
			"@{-1}",
		] {
			let tree = sandbox.root().join(name);
			let branch = TreeBranch::new("topic", "refs/heads/other", false);
			let created = sandbox.apply(&folder, Sandbox::new_tree(&tree, branch));
			assert_eq!(created, Ok(Done::Quietly), "{name:?}");
			let made = sandbox.trees_and_branches(&folder);
			let listed = sandbox.worktrees(&folder);
			let folders = listed.iter().map(|listed| listed.path.as_os_str());
			assert_eq!(folders.collect::<Vec<_>>(), [folder.as_os_str(), tree.as_os_str()], "{name:?}");
			assert_eq!(fs::read(tree.join("file")).expect("checked out"), b"2\n", "{name:?}");
			// and the same folder goes and comes back
			let removed = sandbox.apply(&folder, Sandbox::removal(&tree, &AtStake::default()));
			assert!(matches!(removed, Ok(Done::Deleted(_))), "{name:?}: {removed:?}");
			assert!(Sandbox::is_gone(&tree), "{name:?}");
			assert_eq!(sandbox.worktrees(&folder).len(), 1, "{name:?}");
			assert_eq!(
				sandbox.apply(&folder, Action::Undo(None)),
				Ok(Done::Undone(format!("Remove worktree {name}"))),
				"{name:?}"
			);
			assert_eq!(sandbox.trees_and_branches(&folder), made, "{name:?}");
			assert_eq!(fs::read(tree.join("file")).expect("checked out again"), b"2\n", "{name:?}");
			assert_eq!(
				sandbox.apply(&folder, Action::Undo(None)),
				Ok(Done::Undone(format!("Add worktree {name}"))),
				"{name:?}"
			);
			assert!(Sandbox::is_gone(&tree), "{name:?}");
			assert_eq!(sandbox.trees_and_branches(&folder), start, "{name:?}");
		}
	}

	#[test]
	fn create_worktree_test_folder_whose_name_is_no_text_leaves_nothing_behind_where_the_disk_refuses_it() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("no text");
		let tree = sandbox.root().join(OsStr::from_bytes(b"no text \xff"));
		let start = sandbox.trees_and_branches(&folder);
		for branch in [TreeBranch::existing("other"), TreeBranch::new("topic", "refs/heads/other", true)] {
			let refused = sandbox.apply(&folder, Sandbox::new_tree(&tree, branch));
			assert!(matches!(refused, Err(Failure::Refused(_))), "{refused:?}");
			assert_eq!(sandbox.trees_and_branches(&folder), start);
			assert_eq!(sandbox.undoable(&folder), Ok(None));
			assert!(Sandbox::is_gone(&tree));
		}
		assert_eq!(sandbox.apply(&folder, Sandbox::removal(&tree, &AtStake::default())), Err(Failure::NoSuchWorkingTree));
	}

	#[test]
	fn create_worktree_test_folder_that_is_there_or_has_no_place_is_never_used() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("taken");
		let root = sandbox.root();
		fs::create_dir(root.join("empty")).expect("a folder");
		fs::create_dir(root.join("full")).expect("a folder");
		fs::write(root.join("full/mine"), b"nowhere else\n").expect("written");
		fs::write(root.join("a file"), b"nowhere else\n").expect("written");
		symlink(root.join("nowhere"), root.join("dangling")).expect("a link");
		symlink(root.join("empty"), root.join("link to empty")).expect("a link");
		// a name that leads to a free place in the sandbox from the folder that the tests happen to run in
		let here = env::current_dir().and_then(fs::canonicalize).expect("a folder");
		let up = here.components().skip(1).map(|_| "..");
		let relative =
			up.collect::<PathBuf>().join(root.strip_prefix("/").expect("from the top of the disk")).join("relative");
		assert!(relative.parent().is_some_and(Path::is_dir));
		let start = sandbox.trees_and_branches(&folder);
		for place in [
			root.join("empty"),
			root.join("full"),
			root.join("a file"),
			root.join("dangling"),
			root.join("link to empty"),
			root.join("missing/tree"),
			root.join(".."),
			folder.clone(),
			PathBuf::from("relative tree"),
			relative,
			PathBuf::from("--force"),
			PathBuf::from("-x/tree"),
			PathBuf::from("/"),
			PathBuf::new(),
		] {
			for branch in [TreeBranch::existing("other"), TreeBranch::new("topic", "refs/heads/other", false)] {
				assert_eq!(sandbox.apply(&folder, Sandbox::new_tree(&place, branch)), Err(Failure::NotANewFolder), "{place:?}");
				assert_eq!(sandbox.trees_and_branches(&folder), start, "{place:?}");
			}
		}
		assert_eq!(sandbox.undoable(&folder), Ok(None));
		// what stood there still stands
		assert_eq!(fs::read_dir(root.join("empty")).expect("a folder").count(), 0);
		for file in ["full/mine", "a file"] {
			assert_eq!(fs::read(root.join(file)).expect("still there"), b"nowhere else\n");
		}
		assert_eq!(fs::read_link(root.join("dangling")).expect("still a link"), root.join("nowhere"));
		assert!(Sandbox::is_gone(&root.join("nowhere")));
		assert!(Sandbox::is_gone(&root.join("missing")));
		assert!(Sandbox::is_gone(&folder.join("relative tree")));
		assert!(Sandbox::is_gone(&root.join("relative")));
	}

	#[test]
	fn create_worktree_test_folder_of_a_working_tree_that_was_deleted_by_hand_is_not_taken_over() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("registered");
		let gone = sandbox.added_tree(&folder, "gone", &["worktree", "add", "--quiet", "--detach"], "main");
		fs::remove_dir_all(&gone).expect("removed");
		let start = sandbox.trees_and_branches(&folder);
		for branch in [TreeBranch::existing("other"), TreeBranch::new("topic", "refs/heads/main", false)] {
			let refused = sandbox.apply(&folder, Sandbox::new_tree(&gone, branch));
			assert!(matches!(refused, Err(Failure::Refused(_))), "{refused:?}");
			assert_eq!(sandbox.trees_and_branches(&folder), start);
			assert_eq!(sandbox.undoable(&folder), Ok(None));
			assert!(Sandbox::is_gone(&gone));
		}
	}

	#[test]
	fn create_worktree_test_branch_that_is_checked_out_and_words_that_are_no_branch_make_nothing() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("names");
		sandbox.git(&folder, &["branch", "other"]);
		sandbox.git(&folder, &["branch", "elsewhere"]);
		sandbox.git(&folder, &["tag", "v1"]);
		sandbox.added_tree(&folder, "first", &["worktree", "add", "--quiet"], "elsewhere");
		// so that git has a branch to take `@{-1}` for
		sandbox.git(&folder, &["checkout", "--quiet", "other"]);
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		let tree = sandbox.root().join("tree");
		let start = sandbox.trees_and_branches(&folder);
		let add = |branch: TreeBranch| {
			let added = sandbox.apply(&folder, Sandbox::new_tree(&tree, branch.clone()));
			assert_eq!(sandbox.trees_and_branches(&folder), start, "{branch:?}");
			assert!(Sandbox::is_gone(&tree), "{branch:?}");
			added
		};
		// checked out here and in another working tree, where git is never told to force it
		for name in ["main", "elsewhere"] {
			let refused = add(TreeBranch::existing(name));
			assert!(matches!(refused, Err(Failure::Refused(_))), "{name}: {refused:?}");
		}
		for name in [
			"",
			"-x",
			"--detach",
			"OTHER",
			"@{-1}",
			"@",
			"HEAD",
			"refs/heads/other",
			"heads/other",
			"v1",
			"origin/main",
			"other~0",
			"other ",
			"nothing of that name",
		] {
			assert_eq!(add(TreeBranch::existing(name)), Err(Failure::NoSuchReference), "{name:?}");
		}
		for name in ["other", "OTHER", "main", "-x", "--force", "", "a b", "a..b", "@{-1}", "@", "x.lock", "HEAD"] {
			for tracks in [false, true] {
				let refused = add(TreeBranch::new(name, "refs/heads/main", tracks));
				assert!(refused.is_err(), "{name:?}: {refused:?}");
			}
		}
		for start_at in ["--force", "-d", "", "nothing of that name", "main other", "main..other", "HEAD:file"] {
			let refused = add(TreeBranch::new("topic", start_at, false));
			assert!(refused.is_err(), "{start_at:?}: {refused:?}");
		}
		// a tag is nothing that a branch could follow
		let refused = add(TreeBranch::new("topic", "v1", true));
		assert!(matches!(refused, Err(Failure::Refused(_))), "{refused:?}");
		assert_eq!(sandbox.undoable(&folder), Ok(None));
	}

	#[test]
	fn create_worktree_test_repository_without_a_commit_gets_no_working_tree() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("no commit");
		let tree = sandbox.root().join("tree");
		let add = |branch: TreeBranch| sandbox.apply(&folder, Sandbox::new_tree(&tree, branch));
		assert_eq!(add(TreeBranch::existing("main")), Err(Failure::NoSuchReference));
		for start_at in ["HEAD", "refs/heads/main"] {
			assert_eq!(add(TreeBranch::new("topic", start_at, false)), Err(Failure::NoSuchCommit), "{start_at}");
		}
		assert!(Sandbox::is_gone(&tree));
		assert_eq!(sandbox.worktrees(&folder).len(), 1);
		assert_eq!(sandbox.text(&folder, &["symbolic-ref", "HEAD"]), "refs/heads/main");
		assert_eq!(sandbox.text(&folder, &["for-each-ref"]), "");
		assert_eq!(sandbox.undoable(&folder), Ok(None));
	}

	#[test]
	fn create_worktree_test_failure_after_git_made_the_branch_leaves_no_branch_behind() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("halfway");
		let closed = sandbox.root().join("closed");
		fs::create_dir(&closed).expect("a folder");
		fs::set_permissions(&closed, Permissions::from_mode(0o500)).expect("closed");
		let start = sandbox.trees_and_branches(&folder);
		let branch = TreeBranch::new("topic", "refs/heads/other", false);
		let refused = sandbox.apply(&folder, Sandbox::new_tree(&closed.join("tree"), branch));
		fs::set_permissions(&closed, Permissions::from_mode(0o700)).expect("open for cleanup");
		assert!(matches!(refused, Err(Failure::Refused(_))), "{refused:?}");
		assert_eq!(sandbox.trees_and_branches(&folder), start);
		assert_eq!(sandbox.undoable(&folder), Ok(None));
	}

	#[test]
	fn create_worktree_test_undo_deletes_no_branch_that_a_hook_checked_out_instead() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("hook switches");
		Sandbox::with_hook(
			&folder,
			"post-checkout",
			"[ \"$(git symbolic-ref --short HEAD)\" = topic ] && git checkout --quiet other\nexit 0",
		);
		let tree = sandbox.root().join("tree");
		let branch = TreeBranch::new("topic", "refs/heads/main", false);
		let created = sandbox.apply(&folder, Sandbox::new_tree(&tree, branch));
		assert_eq!(sandbox.text(&tree, &["symbolic-ref", "HEAD"]), "refs/heads/other", "{created:?}");
		let left = (sandbox.trees_and_branches(&folder), sandbox.snapshot(&tree));
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Err(Failure::UndoStale(String::from("Add worktree tree"))));
		assert_eq!((sandbox.trees_and_branches(&folder), sandbox.snapshot(&tree)), left);
	}

	#[test]
	fn create_worktree_test_hook_runs_and_its_failure_leaves_nothing_that_an_undo_does_not_take_back() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("hook fails");
		let start = sandbox.trees_and_branches(&folder);
		let ran = sandbox.root().join("the hook ran");
		Sandbox::with_hook(&folder, "post-checkout", &format!("echo ran > '{}'\nexit 1", ran.display()));
		let tree = sandbox.root().join("tree");
		let branch = TreeBranch::new("topic", "refs/heads/other", false);
		let created = sandbox.apply(&folder, Sandbox::new_tree(&tree, branch));
		assert!(ran.exists(), "a hook is never skipped: {created:?}");
		// git made the working tree and then ended with the failure of the hook, which is what the app says too
		assert!(matches!(created, Err(Failure::Refused(_))), "{created:?}");
		assert_eq!(fs::read(tree.join("file")).expect("checked out"), b"2\n", "{created:?}");
		fs::remove_file(folder.join(".git/hooks/post-checkout")).expect("the test's own hook");
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Add worktree tree"))));
		assert_eq!(sandbox.trees_and_branches(&folder), start);
		assert!(Sandbox::is_gone(&tree));
	}

	#[test]
	fn create_worktree_test_branch_names_that_are_odd_and_still_names_get_their_working_tree() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("odd branches");
		let tree = sandbox.root().join("tree");
		let start = sandbox.trees_and_branches(&folder);
		for name in ["+plus", "caf\u{e9}/\u{1f600}", "feature/{a,b}", "v1.0-rc.1", "refs/heads"] {
			let reference = format!("refs/heads/{name}").into_bytes();
			let made = sandbox.apply(&folder, Sandbox::new_tree(&tree, TreeBranch::new(name, "refs/heads/other", false)));
			assert_eq!(made, Ok(Done::Quietly), "{name:?}");
			assert_eq!(sandbox.worktrees(&folder)[1].branch, Some(reference.clone()), "{name:?}");
			// the branch stays when its working tree goes, and gets one again under its own name
			let removed = sandbox.apply(&folder, Sandbox::removal(&tree, &AtStake::default()));
			assert!(matches!(removed, Ok(Done::Deleted(_))), "{name:?}: {removed:?}");
			let again = sandbox.apply(&folder, Sandbox::new_tree(&tree, TreeBranch::existing(name)));
			assert_eq!(again, Ok(Done::Quietly), "{name:?}");
			assert_eq!(sandbox.worktrees(&folder)[1].branch, Some(reference), "{name:?}");
			for _ in 0..3 {
				let undone = sandbox.apply(&folder, Action::Undo(None));
				assert!(matches!(undone, Ok(Done::Undone(_))), "{name:?}: {undone:?}");
			}
			assert_eq!(sandbox.trees_and_branches(&folder), start, "{name:?}");
			assert!(Sandbox::is_gone(&tree), "{name:?}");
		}
	}

	#[test]
	fn put_worktree_back_test_undo_of_a_new_working_tree_removes_none_that_holds_anything_since() {
		for since in ["untracked", "changed", "staged", "ignored", "hidden", "commit", "lock", "setting", "no branch"] {
			let sandbox = Sandbox::new();
			let folder = sandbox.with_other_branch("since");
			Sandbox::ignoring(&folder, "env\n");
			fs::write(folder.join("file"), b"staged in the first working tree\n").expect("written");
			assert_eq!(sandbox.apply(&folder, Action::Stage(vec![PathBuf::from("file")])), Ok(Done::Quietly));
			let tree = sandbox.root().join("tree");
			let branch = TreeBranch::new("topic", "refs/heads/other", false);
			assert_eq!(sandbox.apply(&folder, Sandbox::new_tree(&tree, branch)), Ok(Done::Quietly));
			match since {
				"untracked" => fs::write(tree.join("new"), b"nowhere else\n").expect("written"),
				"changed" => fs::write(tree.join("file"), b"nowhere else\n").expect("written"),
				"staged" => {
					fs::write(tree.join("file"), b"nowhere else\n").expect("written");
					sandbox.git(&tree, &["add", "--all"]);
				}
				"ignored" => fs::write(tree.join("env"), b"nowhere else\n").expect("written"),
				"hidden" => {
					sandbox.git(&tree, &["update-index", "--assume-unchanged", "file"]);
					fs::write(tree.join("file"), b"nowhere else\n").expect("written");
				}
				"commit" => sandbox.commit(&tree, "file", "3\n"),
				"lock" => sandbox.tree_git(&folder, &["worktree", "lock"], &tree),
				// git deletes the settings of a branch together with the branch
				"setting" => {
					let describe = ["config", "branch.topic.description", "nowhere else"];
					sandbox.git(&folder, &describe);
				}
				_ => drop(sandbox.git(&tree, &["checkout", "--quiet", "--detach"])),
			}
			let left = (sandbox.trees_and_branches(&folder), sandbox.snapshot(&tree));
			assert_eq!(
				sandbox.apply(&folder, Action::Undo(None)),
				Err(Failure::UndoStale(String::from("Add worktree tree"))),
				"{since}"
			);
			assert_eq!((sandbox.trees_and_branches(&folder), sandbox.snapshot(&tree)), left, "{since}");
			// and it does not stand in the way of the action before it
			assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Stage file"))), "{since}");
		}
	}

	#[test]
	fn put_worktree_back_test_removal_that_was_cut_off_among_the_files_is_not_passed_over() {
		// git deletes the files before it forgets the working tree, and any of them can be the last
		for gone in ["file", ".git"] {
			let sandbox = Sandbox::with_program(&format!(
				"case \"$*\" in 'worktree remove'*) rm ../tree/{gone}; : > ../dead; exec sleep 20;; esac\nexec git \"$@\""
			));
			let folder = sandbox.with_other_branch("cut off");
			let tree = sandbox.linked_tree(&folder, "tree", "other");
			let removal = Sandbox::removal(&tree, &AtStake::default());
			sandbox.cut_off(&folder, removal);
			assert_eq!(
				sandbox.apply(&folder, Action::Undo(None)),
				Err(Failure::UndoInterrupted(String::from("Remove worktree tree"))),
				"{gone}"
			);
			assert_eq!(sandbox.undoable(&folder), Ok(None), "{gone}");
		}
	}

	#[test]
	fn put_worktree_back_test_removal_that_was_cut_off_among_ignored_files_is_not_said_to_have_never_happened() {
		let sandbox = Sandbox::with_program(
			"case \"$*\" in 'worktree remove'*) rm ../tree/made; : > ../dead; exec sleep 20;; esac\nexec git \"$@\"",
		);
		let folder = sandbox.with_other_branch("cut off");
		let tree = sandbox.linked_tree(&folder, "tree", "other");
		Sandbox::ignoring(&folder, "made\n");
		fs::write(tree.join("made"), "took an hour\n").expect("written");
		let agreed = sandbox.at_stake(&folder, &tree).expect("read");
		assert_eq!(agreed.ignored, [PathBuf::from("made")]);
		sandbox.cut_off(&folder, Sandbox::removal(&tree, &agreed));
		assert!(tree.join("file").exists() && !tree.join("made").exists());
		assert_eq!(
			sandbox.apply(&folder, Action::Undo(None)),
			Err(Failure::UndoInterrupted(String::from("Remove worktree tree")))
		);
	}

	#[test]
	fn put_worktree_back_test_one_that_was_moved_and_left_its_branch_is_not_said_to_be_undone() {
		// a branch that was there already, and one that was made along with the working tree and renamed since
		for (branch, since) in [
			(TreeBranch::existing("other"), ["switch", "--quiet", "-c", "elsewhere"].as_slice()),
			(TreeBranch::new("topic", "refs/heads/other", false), &["branch", "-m", "elsewhere"]),
		] {
			let sandbox = Sandbox::new();
			let folder = sandbox.with_other_branch("moved");
			let tree = sandbox.root().join("tree");
			let created = sandbox.apply(&folder, Sandbox::new_tree(&tree, branch));
			assert_eq!(created, Ok(Done::Quietly));
			let moved = sandbox.root().join("elsewhere");
			sandbox.git(&folder, &["worktree", "move", "../tree", "../elsewhere"]);
			sandbox.git(&moved, since);
			let left = (sandbox.trees_and_branches(&folder), sandbox.snapshot(&moved));
			assert_eq!(
				sandbox.apply(&folder, Action::Undo(None)),
				Err(Failure::UndoStale(String::from("Add worktree tree"))),
				"{since:?}"
			);
			let now = (sandbox.trees_and_branches(&folder), sandbox.snapshot(&moved));
			assert_eq!(now, left, "{since:?}");
			assert_eq!(sandbox.undoable(&folder), Ok(None), "{since:?}");
		}
	}

	#[test]
	fn put_worktree_back_test_action_that_never_finished_is_reported_and_never_guessed() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("killed");
		let repository = sandbox.open(&folder);
		let journal = Journal::new(&folder.join(".git"));
		let tree = sandbox.root().join("tree");
		let now = |branch: Option<&str>| {
			let branch = branch.map(|branch| format!("refs/heads/{branch}").into_bytes());
			smol::block_on(repository.tree_at(tree.as_os_str().as_bytes(), &branch)).expect("a state")
		};
		let create = String::from("Add worktree tree");
		// the app is killed before git did anything, which leaves an entry and no change
		journal.begin(Kind::Created, create.clone(), now(Some("topic"))).expect("written");
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::never_happened("Add worktree tree")));
		assert!(Sandbox::is_gone(&tree));
		// the app is killed after git made the branch and the working tree
		journal.begin(Kind::Created, create.clone(), now(Some("topic"))).expect("written");
		sandbox.added_tree(&folder, "tree", &["worktree", "add", "--quiet", "-b", "topic"], "other");
		let left = (sandbox.trees_and_branches(&folder), sandbox.snapshot(&tree));
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Err(Failure::UndoInterrupted(create)));
		assert_eq!((sandbox.trees_and_branches(&folder), sandbox.snapshot(&tree)), left);
		// the app is killed after git removed a working tree
		let remove = String::from("Remove worktree tree");
		journal.begin(Kind::Deleted, remove.clone(), now(None)).expect("written");
		sandbox.tree_git(&folder, &["worktree", "remove"], &tree);
		let left = sandbox.trees_and_branches(&folder);
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Err(Failure::UndoInterrupted(remove)));
		assert_eq!(sandbox.trees_and_branches(&folder), left);
		assert!(Sandbox::is_gone(&tree));
		assert_eq!(sandbox.undoable(&folder), Ok(None));
	}

	#[test]
	fn put_worktree_back_test_entry_that_no_action_wrote_removes_and_adds_nothing() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("planted");
		let tree = sandbox.added_tree(&folder, "tree", &["worktree", "add", "--quiet"], "other");
		let repository = sandbox.open(&folder);
		let journal = Journal::new(&folder.join(".git"));
		let now = |tree: &Path, branch: Option<&str>| {
			let branch = branch.map(|branch| format!("refs/heads/{branch}").into_bytes());
			smol::block_on(repository.tree_at(tree.as_os_str().as_bytes(), &branch)).expect("a state")
		};
		let gone = |tree: &Path, branch: &str| State::Worktree {
			path: tree.as_os_str().as_bytes().to_vec(),
			is_there: false,
			branch: Some(format!("refs/heads/{branch}").into_bytes()),
			commit: None,
			locked: None,
			settings: Vec::new(),
			draft: Default::default(),
		};
		let left = (sandbox.trees_and_branches(&folder), sandbox.snapshot(&folder), sandbox.snapshot(&tree));
		for (kind, before, after, refusal) in [
			// the first working tree and its branch, as if the app had made them
			(Kind::Created, gone(&folder, "main"), now(&folder, None), Failure::MainWorkingTree),
			// a working tree that is there, as if its removal had left it
			(Kind::Deleted, gone(&tree, "other"), now(&tree, None), Failure::Journal(JournalError::Damaged)),
			// and one that was there before, as if the app had made it
			(Kind::Created, now(&tree, None), now(&tree, None), Failure::Journal(JournalError::Damaged)),
		] {
			let planted = journal.begin(kind, String::from("Planted"), before).expect("written");
			let id = planted.id;
			journal.finish(planted, after).expect("written");
			assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Err(refusal), "{kind:?}");
			assert_eq!(
				(sandbox.trees_and_branches(&folder), sandbox.snapshot(&folder), sandbox.snapshot(&tree)),
				left,
				"{kind:?}"
			);
			journal.remove(id).expect("the test's own entry");
		}
		// git made the branch and no working tree, and a failure kept the app from deleting it again
		let before = now(&sandbox.root().join("never made"), Some("left-behind"));
		sandbox.git(&folder, &["branch", "left-behind", "other"]);
		let after = now(&sandbox.root().join("never made"), Some("left-behind"));
		let planted = journal.begin(Kind::Created, String::from("Add worktree never made"), before).expect("written");
		journal.finish(planted, after).expect("written");
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Add worktree never made"))));
		assert_eq!((sandbox.trees_and_branches(&folder), sandbox.snapshot(&folder), sandbox.snapshot(&tree)), left);
	}

	#[test]
	fn remove_worktree_test_working_tree_goes_and_undo_brings_it_back_in_its_folder_as_it_was() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("remove");
		let detach = ["worktree", "add", "--quiet", "--detach"];
		let words = "on a stick\nthat is away";
		let trees = [
			(sandbox.added_tree(&folder, "on a branch", &["worktree", "add", "--quiet"], "other"), None),
			(sandbox.added_tree(&folder, "detached", &detach, "main"), None),
			(
				sandbox.added_tree(
					&folder,
					"locked",
					&["worktree", "add", "--quiet", "--detach", "--lock", "--reason", words],
					"main",
				),
				Some(words),
			),
			(sandbox.added_tree(&folder, "locked without words", &detach, "main"), Some("")),
		];
		sandbox.tree_git(&folder, &["worktree", "lock"], &trees[3].0);
		for (tree, locked) in &trees {
			let name = tree.file_name().expect("a name").display();
			let agreed = AtStake { locked: locked.map(OsString::from), ..AtStake::default() };
			assert_eq!(sandbox.at_stake(&folder, tree), Ok(agreed.clone()), "{name}");
			let start = (sandbox.trees_and_branches(&folder), sandbox.snapshot(tree));
			let removed = sandbox.apply(&folder, Sandbox::removal(tree, &agreed));
			assert!(matches!(removed, Ok(Done::Deleted(_))), "{name}: {removed:?}");
			assert!(Sandbox::is_gone(tree), "{name}");
			let listed = sandbox.worktrees(&folder);
			assert!(listed.iter().all(|listed| listed.path != *tree), "{name}");
			assert_eq!(
				sandbox.apply(&folder, Action::Undo(None)),
				Ok(Done::Undone(format!("Remove worktree {name}"))),
				"{name}"
			);
			assert_eq!((sandbox.trees_and_branches(&folder), sandbox.snapshot(tree)), start, "{name}");
		}
	}

	#[test]
	fn remove_worktree_test_commit_without_a_branch_comes_back_after_a_cleanup_whatever_the_length_of_a_hash() {
		for (format, length) in [("--object-format=sha1", 40), ("--object-format=sha256", 64)] {
			let sandbox = Sandbox::new();
			let folder = sandbox.root().join("repository");
			fs::create_dir(&folder).expect("a new folder");
			sandbox.git(&folder, &["init", "--quiet", "--initial-branch=main", format]);
			sandbox.commit(&folder, "file", "1\n");
			let tree = sandbox.added_tree(&folder, "detached", &["worktree", "add", "--quiet", "--detach"], "main");
			sandbox.commit(&tree, "file", "only this working tree holds the commit\n");
			let commit = sandbox.text(&tree, &["rev-parse", "HEAD"]);
			assert_eq!(commit.len(), length);
			// a branch that is named like the commit and is at another one, which git would rather check out
			let named = Invocation::git(Effect::Writes, &folder, &["update-ref"])
				.operand(format!("refs/heads/{commit}"))
				.and_then(|named| named.operand("refs/heads/main"));
			assert!(sandbox.run(named.expect("names")).succeeded());
			let start = (sandbox.trees_and_branches(&folder), sandbox.snapshot(&tree));
			let shown = sandbox.at_stake(&folder, &tree).expect("readable");
			let removed = sandbox.apply(&folder, Sandbox::removal(&tree, &shown));
			assert!(matches!(removed, Ok(Done::Deleted(_))), "{format}: {removed:?}");
			assert!(Sandbox::is_gone(&tree), "{format}");
			sandbox.git(&folder, &["reflog", "expire", "--expire=now", "--all"]);
			sandbox.git(&folder, &["gc", "--quiet", "--prune=now"]);
			assert_eq!(
				sandbox.apply(&folder, Action::Undo(None)),
				Ok(Done::Undone(String::from("Remove worktree detached"))),
				"{format}"
			);
			assert_eq!((sandbox.trees_and_branches(&folder), sandbox.snapshot(&tree)), start, "{format}");
			// and a working tree that the app makes goes again without a trace
			let made = sandbox.root().join("made");
			let branch = TreeBranch::new("topic", "refs/heads/main", false);
			assert_eq!(sandbox.apply(&folder, Sandbox::new_tree(&made, branch)), Ok(Done::Quietly), "{format}");
			assert_eq!(sandbox.text(&made, &["symbolic-ref", "HEAD"]), "refs/heads/topic", "{format}");
			assert_eq!(
				sandbox.apply(&folder, Action::Undo(None)),
				Ok(Done::Undone(String::from("Add worktree made"))),
				"{format}"
			);
			assert!(Sandbox::is_gone(&made), "{format}");
			assert_eq!(sandbox.trees_and_branches(&folder), start.0, "{format}");
		}
	}

	#[test]
	fn remove_worktree_test_working_tree_that_holds_anything_stays_until_i_agree_to_exactly_that() {
		let changed = |path: &str, staged: Option<Change>, unstaged: Option<Change>| {
			FileStatus::of(path, FileState::Changed { staged, unstaged })
		};
		let cases = [
			("changed", AtStake { files: vec![changed("file", None, Some(Change::Modified))], ..AtStake::default() }),
			("staged", AtStake { files: vec![changed("-new\nfile", Some(Change::Added), None)], ..AtStake::default() }),
			(
				"untracked",
				AtStake {
					files: vec![
						FileStatus::of("-rf", FileState::Untracked),
						FileStatus::of("folder/with space and\nline feed", FileState::Untracked),
					],
					..AtStake::default()
				},
			),
			("ignored", AtStake { ignored: vec![PathBuf::from("env"), PathBuf::from("target/")], ..AtStake::default() }),
			("hidden", AtStake { hidden: vec![PathBuf::from("file")], ..AtStake::default() }),
			(
				"conflict",
				AtStake {
					files: vec![FileStatus::of("file", FileState::Conflicted(Conflict::BothModified))],
					is_in_progress: true,
					..AtStake::default()
				},
			),
			("merge", AtStake { is_in_progress: true, ..AtStake::default() }),
			("lock", AtStake { locked: Some(OsString::from("on a stick")), ..AtStake::default() }),
		];
		for (work, expected) in cases {
			let sandbox = Sandbox::new();
			let folder = sandbox.with_other_branch("work");
			Sandbox::ignoring(&folder, "env\ntarget\n");
			sandbox.git(&folder, &["checkout", "--quiet", "-b", "empty"]);
			sandbox.git(&folder, &["commit", "--quiet", "--allow-empty", "--message=empty"]);
			sandbox.git(&folder, &["checkout", "--quiet", "main"]);
			sandbox.git(&folder, &["branch", "topic"]);
			let tree = sandbox.added_tree(&folder, "tree", &["worktree", "add", "--quiet"], "topic");
			let write = |file: &str| {
				fs::write(tree.join(file), b"nowhere else\n").expect("written");
			};
			match work {
				"changed" => write("file"),
				"staged" => {
					write("-new\nfile");
					sandbox.git(&tree, &["add", "--all"]);
				}
				"untracked" => {
					fs::create_dir(tree.join("folder")).expect("a folder");
					write("folder/with space and\nline feed");
					write("-rf");
				}
				"ignored" => {
					fs::create_dir_all(tree.join("target/deep")).expect("folders");
					write("target/deep/built");
					write("env");
				}
				"hidden" => {
					sandbox.git(&tree, &["update-index", "--assume-unchanged", "file"]);
					write("file");
				}
				"conflict" => {
					sandbox.commit(&tree, "file", "3\n");
					let merge = Invocation::git(Effect::Writes, &tree, &["merge", "other"]);
					assert!(!sandbox.run(merge).succeeded(), "the two sides are in conflict");
				}
				// a merge that waits for its commit and changes no file
				"merge" => drop(sandbox.git(&tree, &["merge", "--quiet", "--no-ff", "--no-commit", "empty"])),
				_ => {
					let lock = Invocation::git(Effect::Writes, &folder, &["worktree", "lock"]).option("--reason", "on a stick");
					assert!(sandbox.run(lock.operand(&tree).expect("a name")).succeeded());
				}
			}
			let left = (sandbox.trees_and_branches(&folder), sandbox.snapshot(&tree));
			assert_eq!(sandbox.at_stake(&folder, &tree), Ok(expected.clone()), "{work}");
			// without my word, and with my word for something else
			let something_else = AtStake { ignored: vec![PathBuf::from("something else")], ..expected.clone() };
			for agreed in [AtStake::default(), something_else] {
				assert_eq!(sandbox.apply(&folder, Sandbox::removal(&tree, &agreed)), Err(Failure::NotAsAgreed), "{work}");
				assert_eq!((sandbox.trees_and_branches(&folder), sandbox.snapshot(&tree)), left, "{work}");
			}
			assert_eq!(sandbox.undoable(&folder), Ok(None), "{work}");
			let removed = sandbox.apply(&folder, Sandbox::removal(&tree, &expected));
			assert!(matches!(removed, Ok(Done::Deleted(_))), "{work}: {removed:?}");
			assert!(Sandbox::is_gone(&tree), "{work}");
			// the working tree comes back on its branch, without what i agreed to lose with it
			assert_eq!(
				sandbox.apply(&folder, Action::Undo(None)),
				Ok(Done::Undone(String::from("Remove worktree tree"))),
				"{work}"
			);
			assert_eq!(sandbox.trees_and_branches(&folder), left.0, "{work}");
			assert_eq!(sandbox.text(&tree, &["status", "--porcelain", "--ignored"]), "", "{work}");
		}
	}

	#[test]
	fn remove_worktree_test_what_is_written_after_the_warning_was_shown_stops_the_removal() {
		for later in ["untracked", "changed", "ignored", "hidden", "lock"] {
			let sandbox = Sandbox::new();
			let folder = sandbox.with_other_branch("later");
			Sandbox::ignoring(&folder, "env\n");
			let tree = sandbox.added_tree(&folder, "tree", &["worktree", "add", "--quiet"], "other");
			let write = |file: &str| {
				fs::write(tree.join(file), b"nowhere else\n").expect("written");
			};
			write("shown");
			let shown = sandbox.at_stake(&folder, &tree).expect("readable");
			assert_eq!(shown.files, [FileStatus::of("shown", FileState::Untracked)], "{later}");
			match later {
				"untracked" => write("written later"),
				"changed" => write("file"),
				"ignored" => write("env"),
				"hidden" => {
					sandbox.git(&tree, &["update-index", "--assume-unchanged", "file"]);
					write("file");
				}
				_ => sandbox.tree_git(&folder, &["worktree", "lock"], &tree),
			}
			let left = (sandbox.trees_and_branches(&folder), sandbox.snapshot(&tree));
			assert_eq!(sandbox.apply(&folder, Sandbox::removal(&tree, &shown)), Err(Failure::NotAsAgreed), "{later}");
			assert_eq!((sandbox.trees_and_branches(&folder), sandbox.snapshot(&tree)), left, "{later}");
			assert_eq!(sandbox.undoable(&folder), Ok(None), "{later}");
		}
	}

	#[test]
	fn remove_worktree_test_first_working_tree_and_the_one_that_is_open_never_go() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("stays");
		fs::write(folder.join("new"), b"nowhere else\n").expect("written");
		let tree = sandbox.added_tree(&folder, "tree", &["worktree", "add", "--quiet"], "other");
		let left = (sandbox.trees_and_branches(&folder), sandbox.snapshot(&folder), sandbox.snapshot(&tree));
		let from_the_tree = smol::block_on(Repository::open(&tree, Arc::clone(sandbox.runner()), &[])).expect("opens");
		let everything = AtStake { files: vec![FileStatus::of("new", FileState::Untracked)], ..AtStake::default() };
		for agreed in [AtStake::default(), everything] {
			let first = Sandbox::removal(&folder, &agreed);
			assert_eq!(sandbox.apply(&folder, first.clone()), Err(Failure::MainWorkingTree));
			assert_eq!(smol::block_on(from_the_tree.apply(first)), Err(Failure::MainWorkingTree));
			assert_eq!(smol::block_on(from_the_tree.apply(Sandbox::removal(&tree, &agreed))), Err(Failure::OpenWorkingTree));
		}
		assert_eq!(sandbox.at_stake(&folder, &folder), Err(Failure::MainWorkingTree));
		assert_eq!(smol::block_on(from_the_tree.at_stake(&tree)), Err(Failure::OpenWorkingTree));
		assert_eq!((sandbox.trees_and_branches(&folder), sandbox.snapshot(&folder), sandbox.snapshot(&tree)), left);
	}

	#[test]
	fn remove_worktree_test_folder_that_is_no_working_tree_of_the_repository_is_left_alone() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("no such tree");
		let root = sandbox.root();
		let tree = sandbox.added_tree(&folder, "tree", &["worktree", "add", "--quiet"], "other");
		fs::create_dir(root.join("plain")).expect("a folder");
		fs::write(root.join("plain/mine"), b"nowhere else\n").expect("written");
		let stranger = sandbox.committed("another repository", &[("file", b"1\n")]);
		let left = (sandbox.trees_and_branches(&folder), sandbox.snapshot(&tree), sandbox.snapshot(&stranger));
		for place in [
			root.join("plain"),
			stranger.clone(),
			root.join("missing"),
			root.to_path_buf(),
			tree.join("file"),
			folder.join(".git"),
			root.join("TREE"),
			root.join(OsStr::from_bytes(b"no text \xff")),
			PathBuf::from("tree"),
			PathBuf::from("-x"),
			PathBuf::new(),
		] {
			assert_eq!(sandbox.at_stake(&folder, &place), Err(Failure::NoSuchWorkingTree), "{place:?}");
			assert_eq!(
				sandbox.apply(&folder, Sandbox::removal(&place, &AtStake::default())),
				Err(Failure::NoSuchWorkingTree),
				"{place:?}"
			);
		}
		assert_eq!((sandbox.trees_and_branches(&folder), sandbox.snapshot(&tree), sandbox.snapshot(&stranger)), left);
		assert_eq!(fs::read(root.join("plain/mine")).expect("still there"), b"nowhere else\n");
		assert_eq!(sandbox.undoable(&folder), Ok(None));
	}

	#[test]
	fn remove_worktree_test_working_tree_whose_folder_was_deleted_by_hand_is_forgotten_and_comes_back() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("by hand");
		let other = sandbox.text(&folder, &["rev-parse", "refs/heads/other"]);
		let tree = sandbox.added_tree(&folder, "tree", &["worktree", "add", "--quiet"], "other");
		fs::remove_dir_all(&tree).expect("removed");
		// nobody can look at files that are gone, and git removes more than it would forget
		assert_eq!(sandbox.at_stake(&folder, &tree), Ok(AtStake::gone()));
		let left = sandbox.trees_and_branches(&folder);
		assert_eq!(sandbox.apply(&folder, Sandbox::removal(&tree, &AtStake::default())), Err(Failure::NotAsAgreed));
		assert_eq!(sandbox.trees_and_branches(&folder), left);
		assert!(folder.join(".git/worktrees/tree/index").exists());
		assert_eq!(sandbox.undoable(&folder), Ok(None));
		let removed = sandbox.apply(&folder, Sandbox::removal(&tree, &AtStake::gone()));
		assert!(matches!(removed, Ok(Done::Deleted(_))), "{removed:?}");
		assert_eq!(sandbox.worktrees(&folder).len(), 1);
		assert_eq!(sandbox.text(&folder, &["rev-parse", "refs/heads/other"]), other);
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Remove worktree tree"))));
		let expected = Worktree {
			path: tree.clone(),
			commit: Some(other),
			branch: Some(b"refs/heads/other".to_vec()),
			..Worktree::default()
		};
		assert_eq!(sandbox.worktrees(&folder)[1..], [expected]);
		assert_eq!(fs::read(tree.join("file")).expect("checked out"), b"2\n");
	}

	#[test]
	fn remove_worktree_test_what_took_the_place_of_a_working_tree_is_not_taken_for_it() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("replaced");
		Sandbox::ignoring(&folder, "inside\n");
		for branch in ["topic", "linked", "stranger"] {
			sandbox.git(&folder, &["branch", branch]);
		}
		let add = ["worktree", "add", "--quiet"];
		// a folder of my own beside the repository, and one in a folder of its first working tree
		let plain = [
			sandbox.added_tree(&folder, "tree", &add, "other"),
			sandbox.added_tree(&folder, "replaced/inside", &add, "topic"),
		];
		for tree in &plain {
			fs::remove_dir_all(tree).expect("removed");
			fs::create_dir(tree).expect("a folder of my own");
			fs::write(tree.join("mine"), b"nowhere else\n").expect("written");
		}
		// a link to the first working tree, which holds a file that is nowhere else
		let link = sandbox.added_tree(&folder, "link", &add, "linked");
		fs::remove_dir_all(&link).expect("removed");
		symlink(&folder, &link).expect("a link");
		fs::write(folder.join("mine"), b"nowhere else\n").expect("written");
		// and another repository, which holds nothing that is not committed
		let stranger = sandbox.added_tree(&folder, "stranger", &add, "stranger");
		fs::remove_dir_all(&stranger).expect("removed");
		sandbox.committed("stranger", &[("mine", b"nowhere else\n")]);
		let left = (sandbox.trees_and_branches(&folder), sandbox.snapshot(&folder), sandbox.snapshot(&stranger));
		let mine = AtStake { files: vec![FileStatus::of("mine", FileState::Untracked)], ..AtStake::default() };
		for tree in plain.iter().chain([&link, &stranger]) {
			assert_eq!(sandbox.at_stake(&folder, tree), Err(Failure::NoSuchWorkingTree), "{tree:?}");
			for agreed in [&AtStake::default(), &mine] {
				assert_eq!(sandbox.apply(&folder, Sandbox::removal(tree, agreed)), Err(Failure::NoSuchWorkingTree), "{tree:?}");
				assert_eq!(fs::read(tree.join("mine")).expect("still there"), b"nowhere else\n", "{tree:?}");
			}
		}
		assert_eq!((sandbox.trees_and_branches(&folder), sandbox.snapshot(&folder), sandbox.snapshot(&stranger)), left);
		assert_eq!(sandbox.undoable(&folder), Ok(None));
	}

	#[test]
	fn remove_worktree_test_working_tree_with_a_submodule_stays_with_all_that_the_submodule_holds() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_submodule_branch();
		// made by the app, so that the undo of that is attacked as well
		let tree = sandbox.root().join("tree");
		assert_eq!(sandbox.apply(&folder, Sandbox::new_tree(&tree, TreeBranch::existing("with-inner"))), Ok(Done::Quietly));
		sandbox.git(&tree, &["submodule", "--quiet", "update", "--init"]);
		let inner = tree.join("inner");
		sandbox.commit(&inner, "file", "a commit that only the submodule holds\n");
		fs::write(inner.join("file"), b"and a change on top of it\n").expect("written");
		let left =
			(sandbox.trees_and_branches(&folder), sandbox.snapshot(&tree), sandbox.text(&inner, &["rev-parse", "HEAD"]));
		assert_eq!(sandbox.at_stake(&folder, &tree), Err(Failure::HoldsSubmodules));
		assert_eq!(sandbox.apply(&folder, Sandbox::removal(&tree, &AtStake::default())), Err(Failure::HoldsSubmodules));
		// the app removes no such working tree, so the undo can't either, and says so once
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Err(Failure::UndoStale(String::from("Add worktree tree"))));
		assert_eq!(sandbox.undoable(&folder), Ok(None));
		assert_eq!(
			(sandbox.trees_and_branches(&folder), sandbox.snapshot(&tree), sandbox.text(&inner, &["rev-parse", "HEAD"])),
			left
		);
	}

	#[test]
	fn remove_worktree_test_repository_of_a_submodule_never_goes_as_one_name_in_a_list_of_files() {
		let changed = |path: &str, staged: Option<Change>, unstaged: Option<Change>| {
			FileStatus::of(path, FileState::Changed { staged, unstaged })
		};
		let new = FileStatus::of("new", FileState::Untracked);
		for (kept, would_be_shown) in [
			// the submodule is no longer in the index, and its repository is still with the working tree
			("with the working tree", vec![FileStatus::of("inner/", FileState::Untracked), new.clone()]),
			// a submodule that was made by hand keeps its repository in its own folder
			("in its own folder", vec![changed("by hand", Some(Change::Added), None), new.clone()]),
		] {
			let sandbox = Sandbox::new();
			let folder = sandbox.with_submodule_branch();
			let tree = sandbox.added_tree(&folder, "tree", &["worktree", "add", "--quiet"], "with-inner");
			let inner = if kept == "with the working tree" {
				sandbox.git(&tree, &["submodule", "--quiet", "update", "--init"]);
				sandbox.commit(&tree.join("inner"), "file", "a commit that only the submodule holds\n");
				// git leaves the folder of the submodule where it is, as a folder that it doesn't track
				sandbox.git(&tree, &["checkout", "--quiet", "--detach", "main"]);
				tree.join("inner")
			} else {
				let by_hand = tree.join("by hand");
				fs::create_dir(&by_hand).expect("a folder");
				sandbox.git(&by_hand, &["init", "--quiet", "--initial-branch=main"]);
				sandbox.commit(&by_hand, "file", "a commit that only the submodule holds\n");
				sandbox.git(&tree, &["add", "by hand"]);
				by_hand
			};
			fs::write(tree.join("new"), b"nowhere else\n").expect("written");
			let left =
				(sandbox.trees_and_branches(&folder), sandbox.snapshot(&tree), sandbox.text(&inner, &["rev-parse", "HEAD"]));
			assert_eq!(sandbox.at_stake(&folder, &tree), Err(Failure::HoldsSubmodules), "{kept}");
			// my word for the files alone, which is all that a list of them would have named
			let files = AtStake { files: would_be_shown, ..AtStake::default() };
			for agreed in [AtStake::default(), files] {
				assert_eq!(sandbox.apply(&folder, Sandbox::removal(&tree, &agreed)), Err(Failure::HoldsSubmodules), "{kept}");
			}
			assert_eq!(
				(sandbox.trees_and_branches(&folder), sandbox.snapshot(&tree), sandbox.text(&inner, &["rev-parse", "HEAD"])),
				left,
				"{kept}"
			);
		}
	}

	#[test]
	fn remove_worktree_test_submodule_that_was_never_set_up_there_stands_in_the_way_of_nothing() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_submodule_branch();
		let start = sandbox.trees_and_branches(&folder);
		let tree = sandbox.root().join("tree");
		assert_eq!(sandbox.apply(&folder, Sandbox::new_tree(&tree, TreeBranch::existing("with-inner"))), Ok(Done::Quietly));
		assert_eq!(fs::read_dir(tree.join("inner")).expect("an empty folder").count(), 0);
		let made = (sandbox.trees_and_branches(&folder), sandbox.snapshot(&tree));
		assert_eq!(sandbox.at_stake(&folder, &tree), Ok(AtStake::default()));
		let removed = sandbox.apply(&folder, Sandbox::removal(&tree, &AtStake::default()));
		assert!(matches!(removed, Ok(Done::Deleted(_))), "{removed:?}");
		assert!(Sandbox::is_gone(&tree));
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Remove worktree tree"))));
		assert_eq!((sandbox.trees_and_branches(&folder), sandbox.snapshot(&tree)), made);
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Add worktree tree"))));
		assert!(Sandbox::is_gone(&tree));
		assert_eq!(sandbox.trees_and_branches(&folder), start);
	}

	#[test]
	fn remove_worktree_test_working_tree_that_git_fails_to_remove_keeps_its_lock() {
		let sandbox = Sandbox::with_program(
			"case \"$*\" in *'worktree remove'*) echo 'fatal: failed halfway' >&2; exit 1;; esac\nexec git \"$@\"",
		);
		let folder = sandbox.with_other_branch("fails");
		let tree =
			sandbox.added_tree(&folder, "tree", &["worktree", "add", "--quiet", "--lock", "--reason", "on a stick"], "other");
		let agreed = AtStake { locked: Some(OsString::from("on a stick")), ..AtStake::default() };
		let left = (sandbox.trees_and_branches(&folder), sandbox.snapshot(&tree));
		let refused = sandbox.apply(&folder, Sandbox::removal(&tree, &agreed));
		assert!(matches!(refused, Err(Failure::Refused(_))), "{refused:?}");
		assert_eq!((sandbox.trees_and_branches(&folder), sandbox.snapshot(&tree)), left);
		assert_eq!(sandbox.undoable(&folder), Ok(None));
	}

	#[test]
	fn put_worktree_back_test_undo_of_a_removal_overwrites_nothing_that_took_its_place_since() {
		for since in ["folder", "empty folder", "link", "working tree", "branch moved", "branch deleted"] {
			let sandbox = Sandbox::new();
			let folder = sandbox.with_other_branch("since");
			sandbox.git(&folder, &["branch", "topic", "other"]);
			let tree = sandbox.added_tree(&folder, "tree", &["worktree", "add", "--quiet"], "topic");
			let removed = sandbox.apply(&folder, Sandbox::removal(&tree, &AtStake::default()));
			assert!(matches!(removed, Ok(Done::Deleted(_))), "{since}: {removed:?}");
			match since {
				"folder" => {
					fs::create_dir(&tree).expect("a folder of my own");
					fs::write(tree.join("mine"), b"nowhere else\n").expect("written");
				}
				"empty folder" => fs::create_dir(&tree).expect("a folder of my own"),
				"link" => symlink(sandbox.root().join("nowhere"), &tree).expect("a link"),
				"working tree" => {
					drop(sandbox.added_tree(&folder, "tree", &["worktree", "add", "--quiet", "--detach"], "main"))
				}
				"branch moved" => drop(sandbox.git(&folder, &["branch", "--quiet", "--force", "topic", "main"])),
				_ => drop(sandbox.git(&folder, &["branch", "--quiet", "-D", "topic"])),
			}
			let left = sandbox.trees_and_branches(&folder);
			assert_eq!(
				sandbox.apply(&folder, Action::Undo(None)),
				Err(Failure::UndoStale(String::from("Remove worktree tree"))),
				"{since}"
			);
			assert_eq!(sandbox.trees_and_branches(&folder), left, "{since}");
			match since {
				"folder" => assert_eq!(
					fs::read_dir(&tree)
						.expect("still a folder")
						.map(|file| file.expect("readable").file_name())
						.collect::<Vec<_>>(),
					["mine"]
				),
				"empty folder" => {
					assert_eq!(fs::read_dir(&tree).expect("still a folder").count(), 0)
				}
				"link" => assert_eq!(fs::read_link(&tree).expect("still a link"), sandbox.root().join("nowhere")),
				"working tree" => {
					assert_eq!(sandbox.text(&tree, &["rev-parse", "--abbrev-ref", "HEAD"]), "HEAD")
				}
				_ => assert!(Sandbox::is_gone(&tree), "{since}"),
			}
			assert_eq!(sandbox.undoable(&folder), Ok(None), "{since}");
		}
	}

	#[test]
	fn put_worktree_back_test_branch_that_is_checked_out_elsewhere_by_now_stays_there() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("elsewhere");
		let tree = sandbox.added_tree(&folder, "tree", &["worktree", "add", "--quiet"], "other");
		let start = sandbox.trees_and_branches(&folder);
		let removed = sandbox.apply(&folder, Sandbox::removal(&tree, &AtStake::default()));
		assert!(matches!(removed, Ok(Done::Deleted(_))), "{removed:?}");
		sandbox.git(&folder, &["checkout", "--quiet", "other"]);
		let left = (sandbox.trees_and_branches(&folder), sandbox.snapshot(&folder));
		let refused = sandbox.apply(&folder, Action::Undo(None));
		assert!(matches!(refused, Err(Failure::Refused(_))), "{refused:?}");
		assert!(Sandbox::is_gone(&tree));
		assert_eq!((sandbox.trees_and_branches(&folder), sandbox.snapshot(&folder)), left);
		// and once the branch is free again, the working tree comes back on it
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Remove worktree tree"))));
		assert_eq!(sandbox.trees_and_branches(&folder), start);
	}

	#[test]
	fn put_worktree_back_test_undo_that_worked_is_not_called_a_failure_because_of_a_hook_that_runs_after_it() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("failing hook");
		let tree = sandbox.added_tree(&folder, "tree", &["worktree", "add", "--quiet"], "other");
		let start = (sandbox.trees_and_branches(&folder), sandbox.snapshot(&tree));
		let removed = sandbox.apply(&folder, Sandbox::removal(&tree, &AtStake::default()));
		assert!(matches!(removed, Ok(Done::Deleted(_))), "{removed:?}");
		Sandbox::with_hook(&folder, "post-checkout", "exit 1");
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!((sandbox.trees_and_branches(&folder), sandbox.snapshot(&tree)), start, "{undone:?}");
		assert_eq!(undone, Ok(Done::Undone(String::from("Remove worktree tree"))));
		assert_eq!(sandbox.undoable(&folder), Ok(None));
	}

	#[test]
	fn put_worktree_back_test_branch_that_a_pointer_was_put_on_since_stays_with_its_working_tree() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("pointer");
		let tree = sandbox.root().join("tree");
		let branch = TreeBranch::new("topic", "refs/heads/other", false);
		assert_eq!(sandbox.apply(&folder, Sandbox::new_tree(&tree, branch)), Ok(Done::Quietly));
		sandbox.git(&folder, &["symbolic-ref", "refs/heads/alias", "refs/heads/topic"]);
		let left = (sandbox.trees_and_branches(&folder), sandbox.snapshot(&tree));
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Err(Failure::PointerReference));
		assert_eq!((sandbox.trees_and_branches(&folder), sandbox.snapshot(&tree)), left);
	}

	#[test]
	fn put_worktree_back_test_commit_of_a_branch_that_went_with_its_working_tree_survives_a_cleanup() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("pinned");
		// a commit that nothing will hold but the branch that is made for the working tree
		sandbox.git(&folder, &["checkout", "--quiet", "--detach"]);
		sandbox.commit(&folder, "file", "only the new branch holds this\n");
		let commit = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		let tree = sandbox.root().join("tree");
		let branch = TreeBranch::new("topic", &commit, false);
		assert_eq!(sandbox.apply(&folder, Sandbox::new_tree(&tree, branch)), Ok(Done::Quietly));
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Add worktree tree"))));
		sandbox.git(&folder, &["reflog", "expire", "--expire=now", "--all"]);
		sandbox.git(&folder, &["gc", "--quiet", "--prune=now"]);
		let kept = Invocation::git(Effect::Reads, &folder, &["cat-file", "-e"]).operand(commit);
		assert!(sandbox.run(kept.expect("a name")).succeeded());
	}

	#[test]
	fn put_worktree_back_test_commit_that_is_gone_does_not_block_the_undo_of_older_actions_forever() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("commit gone");
		fs::write(folder.join("file"), b"staged before\n").expect("written");
		assert_eq!(sandbox.apply(&folder, Action::Stage(vec![PathBuf::from("file")])), Ok(Done::Quietly));
		let tree = sandbox.added_tree(&folder, "tree", &["worktree", "add", "--quiet", "--detach"], "main");
		sandbox.commit(&tree, "file", "only this working tree holds the commit\n");
		let shown = sandbox.at_stake(&folder, &tree).expect("readable");
		let removed = sandbox.apply(&folder, Sandbox::removal(&tree, &shown));
		let Ok(Done::Deleted(entry)) = removed else { panic!("removed: {removed:?}") };
		// somebody removes the reference of the app and cleans up
		let unpin =
			Invocation::git(Effect::Writes, &folder, &["update-ref", "-d"]).operand(format!("refs/gooey/undo/{entry}"));
		assert!(sandbox.run(unpin.expect("a name")).succeeded());
		sandbox.git(&folder, &["reflog", "expire", "--expire=now", "--all"]);
		sandbox.git(&folder, &["gc", "--quiet", "--prune=now"]);
		assert_eq!(
			sandbox.apply(&folder, Action::Undo(None)),
			Err(Failure::UndoStale(String::from("Remove worktree tree")))
		);
		assert!(Sandbox::is_gone(&tree));
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Stage file"))));
	}

	#[test]
	fn put_worktree_back_test_folder_of_which_the_log_masks_a_part_comes_back() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("masked");
		let name = "token=HUNTER2";
		let tree = sandbox.added_tree(&folder, name, &["worktree", "add", "--quiet"], "other");
		sandbox.empty_the_log();
		let start = (sandbox.trees_and_branches(&folder), sandbox.snapshot(&tree));
		let removed = sandbox.apply(&folder, Sandbox::removal(&tree, &AtStake::default()));
		assert!(matches!(removed, Ok(Done::Deleted(_))), "{removed:?}");
		assert!(Sandbox::is_gone(&tree));
		let undone = sandbox.apply(&folder, Action::Undo(None));
		let title = String::from("Remove worktree token=HUNTER2");
		assert_eq!(undone, Ok(Done::Undone(title)));
		assert_eq!((sandbox.trees_and_branches(&folder), sandbox.snapshot(&tree)), start);
	}

	#[test]
	fn put_worktree_back_test_removal_that_the_log_forgot_is_not_blamed_on_a_change_and_blocks_no_older_undo() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("log cleared");
		fs::write(folder.join("file"), b"staged before\n").expect("written");
		assert_eq!(sandbox.apply(&folder, Action::Stage(vec![PathBuf::from("file")])), Ok(Done::Quietly));
		let tree = sandbox.added_tree(&folder, "tree", &["worktree", "add", "--quiet"], "other");
		let removed = sandbox.apply(&folder, Sandbox::removal(&tree, &AtStake::default()));
		assert!(matches!(removed, Ok(Done::Deleted(_))), "{removed:?}");
		assert_eq!(sandbox.runner().log().clear(Date::MAX), Ok(()));
		let refusal = Failure::RemovalNotLogged(String::from("Remove worktree tree"));
		let said = refusal.to_string();
		assert!(!said.contains("changed"), "nothing has changed: {said}");
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Err(refusal));
		assert!(Sandbox::is_gone(&tree));
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Stage file"))));
	}

	#[test]
	fn put_worktree_back_test_day_that_can_not_be_read_hides_no_proof_that_stands_on_another_one() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("old day unreadable");
		let tree = sandbox.added_tree(&folder, "tree", &["worktree", "add", "--quiet"], "other");
		// a day long before the removal, which stays closed to me
		let old = sandbox.root().join("log/2020-01-01.index");
		fs::write(&old, b"\n").expect("written");
		fs::set_permissions(&old, Permissions::from_mode(0o000)).expect("closed");
		let removed = sandbox.apply(&folder, Sandbox::removal(&tree, &AtStake::default()));
		assert!(matches!(removed, Ok(Done::Deleted(_))), "{removed:?}");
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Remove worktree tree"))));
		assert!(tree.join("file").exists());
	}

	#[test]
	fn put_worktree_back_test_day_that_can_not_be_read_hides_no_proof_of_a_removal_with_files() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("old day unreadable and files");
		let tree = sandbox.added_tree(&folder, "tree", &["worktree", "add", "--quiet"], "other");
		// git is told that this file can go, which is the second of the two removals that the undo looks for
		fs::write(tree.join("mine"), b"nowhere else\n").expect("written");
		let agreed = sandbox.at_stake(&folder, &tree).expect("counted");
		let old = sandbox.root().join("log/2020-01-01.index");
		fs::write(&old, b"\n").expect("written");
		fs::set_permissions(&old, Permissions::from_mode(0o000)).expect("closed");
		let removed = sandbox.apply(&folder, Sandbox::removal(&tree, &agreed));
		assert!(matches!(removed, Ok(Done::Deleted(_))), "{removed:?}");
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Remove worktree tree"))));
		assert!(tree.join("file").exists());
	}

	#[test]
	fn undo_test_removal_that_was_cut_off_is_never_said_not_to_have_happened() {
		// git goes through the files in the order of the disk, so the first one to go can be one that it ignores
		for is_seen in [true, false] {
			let sandbox = Sandbox::new();
			let folder = sandbox.with_other_branch("cut off");
			Sandbox::ignoring(&folder, "built\n");
			let tree = sandbox.added_tree(&folder, "tree", &["worktree", "add", "--quiet"], "other");
			fs::write(tree.join("built"), "by hand\n").expect("written");
			let stake = sandbox.at_stake(&folder, &tree).expect("readable");
			let removed = sandbox.apply(&folder, Sandbox::removal(&tree, &stake));
			let Ok(Done::Deleted(number)) = removed else {
				panic!("{removed:?}");
			};
			// as the disk is where git was killed halfway: it deletes the files first and its own record last
			let again = ["worktree", "add", "--quiet", "../tree", "other"];
			assert!(sandbox.git(&folder, &again).succeeded());
			if is_seen {
				fs::remove_file(tree.join("file")).expect("removed");
			}
			let entry = folder.join(format!(".git/gooey/undo/{number:020}.json"));
			let written = fs::read(&entry).expect("an entry");
			let mut cut_off = serde_json::from_slice::<serde_json::Value>(&written).expect("json");
			cut_off["after"] = serde_json::Value::Null;
			fs::write(&entry, cut_off.to_string()).expect("written");
			let title = String::from("Remove worktree tree");
			assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Err(Failure::UndoInterrupted(title)), "{is_seen}");
		}
	}

	#[test]
	fn put_worktree_back_test_log_that_can_not_be_read_for_a_moment_leaves_the_undo_to_be_asked_again() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("log unreadable");
		let tree = sandbox.added_tree(&folder, "tree", &["worktree", "add", "--quiet"], "other");
		let removed = sandbox.apply(&folder, Sandbox::removal(&tree, &AtStake::default()));
		assert!(matches!(removed, Ok(Done::Deleted(_))), "{removed:?}");
		let day = sandbox.runner().log().days().expect("days")[0];
		let data = sandbox.root().join(format!("log/{day}.data"));
		let mode = |mode: u32| {
			fs::set_permissions(&data, Permissions::from_mode(mode)).expect("a mode that can be set");
		};
		mode(0o000);
		let unreadable = sandbox.apply(&folder, Action::Undo(None));
		mode(0o600);
		let failure = LogError::Read(ErrorKind::PermissionDenied);
		assert_eq!(unreadable, Err(Failure::Unlogged(failure)));
		assert!(Sandbox::is_gone(&tree));
		// nothing was given up, so the same undo brings the working tree back
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Remove worktree tree"))));
		assert!(tree.join("file").exists());
	}

	#[test]
	fn remove_worktree_test_working_tree_without_a_commit_goes_and_its_undo_makes_nothing_up() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("unborn");
		let tree = sandbox.root().join("tree");
		let add =
			Invocation::git(Effect::Writes, &folder, &["worktree", "add", "--quiet", "--orphan"]).option("-b", "unborn");
		assert!(sandbox.run(add.operand(&tree).expect("a name")).succeeded());
		assert_eq!(sandbox.at_stake(&folder, &tree), Ok(AtStake::default()));
		let removed = sandbox.apply(&folder, Sandbox::removal(&tree, &AtStake::default()));
		assert!(matches!(removed, Ok(Done::Deleted(_))), "{removed:?}");
		assert!(Sandbox::is_gone(&tree));
		let left = sandbox.trees_and_branches(&folder);
		// a branch without a commit is nothing that git could check out again
		assert_eq!(
			sandbox.apply(&folder, Action::Undo(None)),
			Err(Failure::UndoStale(String::from("Remove worktree tree")))
		);
		assert_eq!(sandbox.trees_and_branches(&folder), left);
		assert!(Sandbox::is_gone(&tree));
		assert_eq!(sandbox.undoable(&folder), Ok(None));
	}

	#[test]
	fn put_worktree_back_test_new_working_tree_whose_folder_is_missing_keeps_what_git_holds_for_it() {
		for since in ["deleted", "moved"] {
			let sandbox = Sandbox::new();
			let folder = sandbox.with_other_branch("made and missing");
			fs::write(folder.join("file"), b"staged before\n").expect("written");
			assert_eq!(sandbox.apply(&folder, Action::Stage(vec![PathBuf::from("file")])), Ok(Done::Quietly));
			let tree = sandbox.root().join("tree");
			let branch = TreeBranch::new("topic", "refs/heads/other", false);
			assert_eq!(sandbox.apply(&folder, Sandbox::new_tree(&tree, branch)), Ok(Done::Quietly));
			// a version that is staged and then written over is in nothing but the index of the working tree
			fs::write(tree.join("file"), b"staged there\n").expect("written");
			sandbox.git(&tree, &["add", "file"]);
			fs::write(tree.join("file"), b"written later\n").expect("written");
			if since == "deleted" {
				fs::remove_dir_all(&tree).expect("removed");
			} else {
				fs::rename(&tree, sandbox.root().join("elsewhere")).expect("moved");
			}
			let left = (sandbox.trees_and_branches(&folder), sandbox.snapshot(&folder.join(".git/worktrees/tree")).files);
			assert_eq!(
				sandbox.apply(&folder, Action::Undo(None)),
				Err(Failure::UndoStale(String::from("Add worktree tree"))),
				"{since}"
			);
			assert_eq!(
				(sandbox.trees_and_branches(&folder), sandbox.snapshot(&folder.join(".git/worktrees/tree")).files,),
				left,
				"{since}"
			);
			// and it does not stand in the way of the action before it
			assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Stage file"))), "{since}");
		}
	}

	#[test]
	fn create_worktree_test_program_that_only_the_new_working_tree_names_is_asked_about_and_not_run() {
		for (condition, branch) in [
			("onbranch:other", TreeBranch::existing("other")),
			("onbranch:topic", TreeBranch::new("topic", "refs/heads/other", false)),
			("gitdir:**/worktrees/tree", TreeBranch::new("topic", "refs/heads/other", false)),
		] {
			let sandbox = Sandbox::new();
			let folder = sandbox.with_other_branch("condition");
			sandbox.git(&folder, &["checkout", "--quiet", "other"]);
			sandbox.commit(&folder, ".gitattributes", "file filter=planted\n");
			sandbox.git(&folder, &["checkout", "--quiet", "main"]);
			let ran = sandbox.planting(&folder, condition);
			let opened = Repository::open(&folder, Arc::clone(sandbox.runner()), &[]);
			let opened = smol::block_on(opened).expect("nothing here names a program");
			let tree = sandbox.root().join("tree");
			let start = sandbox.trees_and_branches(&folder);
			let create = Sandbox::new_tree(&tree, branch);
			let refused = smol::block_on(opened.apply(create.clone()));
			assert!(!ran.exists(), "{condition}: ran before anybody was asked");
			let Err(Failure::NamesPrograms(asked)) = refused else {
				panic!("{condition}: the program needs permission: {refused:?}")
			};
			assert_eq!(asked.folder, tree, "{condition}");
			let settings = asked.programs.iter().map(|program| program.setting.as_str());
			assert_eq!(settings.collect::<Vec<_>>(), ["filter.planted.smudge"], "{condition}");
			assert_eq!(sandbox.trees_and_branches(&folder), start, "{condition}");
			assert!(Sandbox::is_gone(&tree), "{condition}");
			assert_eq!(sandbox.undoable(&folder), Ok(None), "{condition}");
			// and my yes for exactly this folder lets it through
			let allowed = sandbox.open_allowed(&folder, asked);
			assert_eq!(smol::block_on(allowed.apply(create)), Ok(Done::Quietly), "{condition}");
			assert!(ran.exists(), "{condition}");
			assert_eq!(fs::read(tree.join("file")).expect("checked out"), b"2\n", "{condition}");
		}
	}

	#[test]
	fn put_worktree_back_test_program_named_since_the_removal_is_asked_about_before_the_files_come_back() {
		for lock in [None, Some("on a stick")] {
			let sandbox = Sandbox::new();
			let folder = sandbox.with_other_branch("removed before");
			sandbox.git(&folder, &["branch", "topic", "other"]);
			let tree = sandbox.added_tree(&folder, "tree", &["worktree", "add", "--quiet"], "topic");
			sandbox.commit(&tree, ".gitattributes", "file filter=planted\n");
			if let Some(words) = lock {
				let lock = Invocation::git(Effect::Writes, &folder, &["worktree", "lock"]).option("--reason", words);
				assert!(sandbox.run(lock.operand(&tree).expect("a name")).succeeded());
			}
			let start = (sandbox.trees_and_branches(&folder), sandbox.snapshot(&tree));
			let agreed = AtStake { locked: lock.map(OsString::from), ..AtStake::default() };
			let removed = sandbox.apply(&folder, Sandbox::removal(&tree, &agreed));
			assert!(matches!(removed, Ok(Done::Deleted(_))), "{removed:?}");
			let ran = sandbox.planting(&folder, "onbranch:topic");
			let left = sandbox.trees_and_branches(&folder);
			let refused = sandbox.apply(&folder, Action::Undo(None));
			assert!(!ran.exists(), "{lock:?}: ran before anybody was asked");
			let Err(Failure::NamesPrograms(asked)) = refused else {
				panic!("{lock:?}: the program needs permission: {refused:?}")
			};
			assert_eq!(asked.folder, tree, "{lock:?}");
			assert_eq!(sandbox.trees_and_branches(&folder), left, "{lock:?}");
			assert!(Sandbox::is_gone(&tree), "{lock:?}");
			// the undo waits for my yes
			let allowed = sandbox.open_allowed(&folder, asked);
			assert_eq!(
				smol::block_on(allowed.apply(Action::Undo(None))),
				Ok(Done::Undone(String::from("Remove worktree tree"))),
				"{lock:?}"
			);
			assert!(ran.exists(), "{lock:?}");
			assert_eq!(sandbox.snapshot(&tree), start.1, "{lock:?}");
			assert_eq!(sandbox.worktrees(&folder)[1].locked, lock.map(OsString::from), "{lock:?}");
		}
	}

	#[test]
	fn create_worktree_test_hook_hears_the_same_as_from_git_itself() {
		for format in ["--object-format=sha1", "--object-format=sha256"] {
			let sandbox = Sandbox::new();
			let folder = sandbox.root().join("hears");
			fs::create_dir(&folder).expect("a new folder");
			sandbox.git(&folder, &["init", "--quiet", "--initial-branch=main", format]);
			sandbox.commit(&folder, "file", "1\n");
			sandbox.git(&folder, &["branch", "other"]);
			let heard = sandbox.root().join("heard");
			Sandbox::with_hook(&folder, "post-checkout", &format!("echo \"$* in $(pwd)\" > '{}'", heard.display()));
			let add = ["worktree", "add", "--quiet"];
			let by_git = sandbox.added_tree(&folder, "tree", &add, "other");
			let from_git = fs::read_to_string(&heard).expect("the hook ran");
			fs::remove_file(&heard).expect("removed");
			sandbox.tree_git(&folder, &["worktree", "remove"], &by_git);
			let branch = TreeBranch::existing("other");
			assert_eq!(sandbox.apply(&folder, Sandbox::new_tree(&by_git, branch)), Ok(Done::Quietly), "{format}");
			assert_eq!(fs::read_to_string(&heard).expect("the hook ran"), from_git, "{format}");
		}
	}

	#[test]
	fn create_worktree_test_files_that_can_not_be_written_leave_no_working_tree_and_no_branch() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("half written");
		fs::write(folder.join(".git/info/attributes"), "file filter=broken\n").expect("written");
		sandbox.git(&folder, &["config", "filter.broken.smudge", "false"]);
		sandbox.git(&folder, &["config", "filter.broken.required", "true"]);
		let asked = smol::block_on(Repository::open(&folder, Arc::clone(sandbox.runner()), &[]));
		let Err(Failure::NamesPrograms(asked)) = asked else { panic!("the program needs permission: {asked:?}") };
		let allowed = sandbox.open_allowed(&folder, asked);
		let start = sandbox.trees_and_branches(&folder);
		let tree = sandbox.root().join("tree");
		let branch = TreeBranch::new("topic", "refs/heads/other", false);
		let refused = smol::block_on(allowed.apply(Sandbox::new_tree(&tree, branch)));
		assert!(matches!(refused, Err(Failure::Refused(_))), "{refused:?}");
		assert_eq!(sandbox.trees_and_branches(&folder), start);
		assert!(Sandbox::is_gone(&tree));
		assert_eq!(sandbox.undoable(&folder), Ok(None));
	}

	#[test]
	fn at_stake_test_program_that_only_the_other_working_tree_names_is_asked_about_and_not_run() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("programs");
		sandbox.git(&folder, &["config", "extensions.worktreeConfig", "true"]);
		let tree = sandbox.added_tree(&folder, "tree", &["worktree", "add", "--quiet"], "other");
		let ran = sandbox.root().join("ran");
		let name = Invocation::git(Effect::Writes, &tree, &["config", "--worktree"])
			.operand("filter.planted.clean")
			.expect("a name");
		assert!(sandbox.run(name.value(format!("touch '{}'; cat", ran.display()))).succeeded());
		fs::write(tree.join(".gitattributes"), "file filter=planted\n").expect("written");
		fs::write(tree.join("file"), b"changed, so that git has to run the filter\n").expect("written");
		let asked = sandbox.at_stake(&folder, &tree);
		let Err(Failure::NamesPrograms(asked)) = asked else { panic!("the program needs permission: {asked:?}") };
		assert_eq!(asked.folder, tree);
		let settings = asked.programs.iter().map(|program| program.setting.as_str());
		assert_eq!(settings.collect::<Vec<_>>(), ["filter.planted.clean"]);
		let refused = sandbox.apply(&folder, Sandbox::removal(&tree, &AtStake::default()));
		assert!(matches!(refused, Err(Failure::NamesPrograms(_))), "{refused:?}");
		assert!(!ran.exists(), "the program ran before anybody was asked");
		assert!(tree.join("file").exists());
		// my yes for the other working tree counts here, where the question came up, and for no other folder
		let open = |allowed: Allowed| {
			let allowed = [allowed];
			let opened = Repository::open(&folder, Arc::clone(sandbox.runner()), &allowed);
			smol::block_on(opened).expect("the first working tree names no program")
		};
		let elsewhere = open(Allowed { folder: sandbox.root().join("elsewhere"), ..asked.clone() });
		assert_eq!(smol::block_on(elsewhere.at_stake(&tree)), Err(Failure::NamesPrograms(asked.clone())));
		assert!(!ran.exists(), "the program ran before anybody was asked");
		let allowed = open(asked);
		let changed = FileState::Changed { staged: None, unstaged: Some(Change::Modified) };
		let shown = AtStake {
			files: vec![FileStatus::of("file", changed), FileStatus::of(".gitattributes", FileState::Untracked)],
			has_own_settings: true,
			..AtStake::default()
		};
		assert_eq!(smol::block_on(allowed.at_stake(&tree)), Ok(shown.clone()));
		let removed = smol::block_on(allowed.apply(Sandbox::removal(&tree, &shown)));
		assert!(matches!(removed, Ok(Done::Deleted(_))), "{removed:?}");
		assert!(Sandbox::is_gone(&tree));
	}

	#[test]
	fn at_stake_test_program_of_the_shared_settings_that_was_allowed_here_is_not_asked_about_again() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("shared programs");
		sandbox.git(&folder, &["config", "filter.shared.clean", "cat"]);
		let tree = sandbox.added_tree(&folder, "tree", &["worktree", "add", "--quiet"], "other");
		let open = |allowed: &[Allowed]| smol::block_on(Repository::open(&folder, Arc::clone(sandbox.runner()), allowed));
		let asked = open(&[]);
		let Err(Failure::NamesPrograms(asked)) = asked else { panic!("the program needs permission: {asked:?}") };
		assert_eq!(asked.folder, folder);
		let allowed = open(&[asked]).expect("what was allowed opens");
		// the other working tree reads the same settings, and nothing in it names a program of its own
		assert_eq!(smol::block_on(allowed.at_stake(&tree)), Ok(AtStake::default()));
	}

	#[test]
	fn at_stake_test_undo_entries_of_a_working_tree_are_named_and_never_go_without_my_word() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("undo entries");
		// made by the app, so that the undo of that is attacked as well
		let tree = sandbox.root().join("tree");
		assert_eq!(sandbox.apply(&folder, Sandbox::new_tree(&tree, TreeBranch::existing("other"))), Ok(Done::Quietly));
		let (in_the_tree, entry) = sandbox.discarded_in(&tree, b"nowhere else\n");
		assert_eq!(fs::read(tree.join("file")).expect("as committed"), b"2\n");
		let shown = AtStake { undo_entries: vec![entry], ..AtStake::default() };
		assert_eq!(sandbox.at_stake(&folder, &tree), Ok(shown.clone()));
		let left = (sandbox.trees_and_branches(&folder), sandbox.snapshot(&tree));
		assert_eq!(sandbox.apply(&folder, Sandbox::removal(&tree, &AtStake::default())), Err(Failure::NotAsAgreed));
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Err(Failure::UndoStale(String::from("Add worktree tree"))));
		assert_eq!((sandbox.trees_and_branches(&folder), sandbox.snapshot(&tree)), left);
		// so the working tree can still take its discard back
		assert_eq!(
			smol::block_on(in_the_tree.apply(Action::Undo(None))),
			Ok(Done::Undone(String::from("Discard changes in file")))
		);
		assert_eq!(fs::read(tree.join("file")).expect("back"), b"nowhere else\n");
		// an entry that was taken back goes on keeping what it saved, and goes with the working tree all the same
		let changed = FileState::Changed { staged: None, unstaged: Some(Change::Modified) };
		let shown = AtStake { files: vec![FileStatus::of("file", changed)], ..shown };
		assert_eq!(sandbox.at_stake(&folder, &tree), Ok(shown));
	}

	#[test]
	fn at_stake_test_undo_entries_of_a_working_tree_whose_folder_is_gone_are_named() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("entries without a folder");
		let tree = sandbox.added_tree(&folder, "tree", &["worktree", "add", "--quiet"], "other");
		let (_, entry) = sandbox.discarded_in(&tree, b"nowhere else\n");
		fs::remove_dir_all(&tree).expect("removed");
		let shown = AtStake { undo_entries: vec![entry], ..AtStake::gone() };
		assert_eq!(sandbox.at_stake(&folder, &tree), Ok(shown.clone()));
		let left = sandbox.trees_and_branches(&folder);
		for agreed in [AtStake::default(), AtStake::gone()] {
			assert_eq!(sandbox.apply(&folder, Sandbox::removal(&tree, &agreed)), Err(Failure::NotAsAgreed));
			assert_eq!(sandbox.trees_and_branches(&folder), left);
		}
		let copy = format!(".git/worktrees/tree/gooey/undo/{entry:020}.copies/0");
		assert_eq!(fs::read(folder.join(copy)).expect("still kept"), b"nowhere else\n");
		let removed = sandbox.apply(&folder, Sandbox::removal(&tree, &shown));
		assert!(matches!(removed, Ok(Done::Deleted(_))), "{removed:?}");
	}

	#[test]
	fn at_stake_test_undo_entry_of_a_working_tree_whose_folder_is_gone_counts_for_as_long_as_i_chose() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("entries kept longer");
		let tree = sandbox.added_tree(&folder, "tree", &["worktree", "add", "--quiet"], "other");
		let (_, young) = sandbox.discarded_in(&tree, b"nowhere else\n");
		// older than the two weeks from before there was a choice, and younger than what is chosen below
		let old = young - 20 * 24 * 60 * 60 * 1_000_000;
		let entries = folder.join(".git/worktrees/tree/gooey/undo");
		fs::write(entries.join(format!("{old:020}.retired")), b"{}").expect("written");
		let pin = Invocation::git(Effect::Writes, &folder, &["update-ref"])
			.operand(format!("refs/gooey/undo/{old}"))
			.and_then(|pin| pin.operand("refs/heads/main"));
		assert!(sandbox.run(pin.expect("names")).succeeded());
		fs::remove_dir_all(&tree).expect("removed");
		let pins = sandbox.pins(&folder);
		assert!(pins.contains(&format!("refs/gooey/undo/{old}")), "{pins}");
		let day = Duration::from_secs(24 * 60 * 60);
		sandbox.runner().keep_undo_for(day * 30);
		let named = AtStake { undo_entries: vec![young, old], ..AtStake::gone() };
		assert_eq!(sandbox.at_stake(&folder, &tree), Ok(named));
		// and what the warning would not have named does not go with a yes to the rest
		let unnamed = AtStake { undo_entries: vec![young], ..AtStake::gone() };
		assert_eq!(sandbox.apply(&folder, Sandbox::removal(&tree, &unnamed)), Err(Failure::NotAsAgreed));
		assert_eq!(sandbox.pins(&folder), pins);
		// with the two weeks it is too old to be anything to lose, as it always was
		sandbox.runner().keep_undo_for(day * 14);
		assert_eq!(sandbox.at_stake(&folder, &tree), Ok(unnamed));
	}

	#[test]
	fn remove_worktree_test_what_its_undo_entries_kept_alive_is_let_go_and_nothing_of_another_working_tree() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("pins");
		let (_, own) = sandbox.discarded_in(&folder, b"discarded here\n");
		let tree = sandbox.added_tree(&folder, "tree", &["worktree", "add", "--quiet"], "other");
		let (_, young) = sandbox.discarded_in(&tree, b"discarded there\n");
		// an entry of the working tree that is too old to be anything to lose, with what it still keeps alive
		let old = young - 15 * 24 * 60 * 60 * 1_000_000;
		let entries = folder.join(".git/worktrees/tree/gooey/undo");
		fs::write(entries.join(format!("{old:020}.retired")), b"{}").expect("written");
		let pin = Invocation::git(Effect::Writes, &folder, &["update-ref"])
			.operand(format!("refs/gooey/undo/{old}"))
			.and_then(|pin| pin.operand("refs/heads/main"));
		assert!(sandbox.run(pin.expect("names")).succeeded());
		let pins = |ids: &[u64]| {
			let pins = ids.iter().map(|id| format!("refs/gooey/undo/{id}"));
			pins.collect::<Vec<_>>().join("\n")
		};
		assert_eq!(sandbox.pins(&folder), pins(&[old, own, young]));
		let shown = AtStake { undo_entries: vec![young], ..AtStake::default() };
		assert_eq!(sandbox.at_stake(&folder, &tree), Ok(shown.clone()));
		let removed = sandbox.apply(&folder, Sandbox::removal(&tree, &shown));
		let Ok(Done::Deleted(removal)) = removed else { panic!("removed: {removed:?}") };
		assert_eq!(sandbox.pins(&folder), pins(&[own, removal]));
		// and the first working tree still takes back what was done in it
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Remove worktree tree"))));
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Discard changes in file"))));
		assert_eq!(fs::read(folder.join("file")).expect("back"), b"discarded here\n");
	}

	#[test]
	fn remove_worktree_test_working_tree_that_stays_after_git_said_yes_keeps_what_its_undo_entries_need() {
		let sandbox = Sandbox::with_program("case \"$*\" in *'worktree remove'*) exit 0;; esac\nexec git \"$@\"");
		let folder = sandbox.with_other_branch("said yes");
		let tree = sandbox.added_tree(&folder, "tree", &["worktree", "add", "--quiet"], "other");
		let (in_the_tree, entry) = sandbox.discarded_in(&tree, b"nowhere else\n");
		let pins = sandbox.pins(&folder);
		assert_eq!(pins, format!("refs/gooey/undo/{entry}"));
		let shown = AtStake { undo_entries: vec![entry], ..AtStake::default() };
		assert_eq!(sandbox.apply(&folder, Sandbox::removal(&tree, &shown)), Ok(Done::Quietly));
		assert_eq!(sandbox.pins(&folder), pins);
		sandbox.git(&folder, &["gc", "--quiet", "--prune=now"]);
		assert_eq!(
			smol::block_on(in_the_tree.apply(Action::Undo(None))),
			Ok(Done::Undone(String::from("Discard changes in file")))
		);
		assert_eq!(fs::read(tree.join("file")).expect("back"), b"nowhere else\n");
	}

	#[test]
	fn remove_worktree_test_working_tree_whose_folder_was_moved_away_keeps_the_repository_of_its_submodule() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_submodule_branch();
		// made by the app, so that the undo of that is attacked as well
		let tree = sandbox.root().join("tree");
		assert_eq!(sandbox.apply(&folder, Sandbox::new_tree(&tree, TreeBranch::existing("with-inner"))), Ok(Done::Quietly));
		sandbox.git(&tree, &["submodule", "--quiet", "update", "--init"]);
		let inner = tree.join("inner");
		sandbox.commit(&inner, "file", "a commit that only the submodule holds\n");
		let commit = sandbox.text(&inner, &["rev-parse", "HEAD"]);
		// as the finder does it, or a disk that is taken away
		fs::rename(&tree, sandbox.root().join("moved")).expect("moved");
		let left = sandbox.trees_and_branches(&folder);
		assert_eq!(sandbox.at_stake(&folder, &tree), Err(Failure::HoldsSubmodules));
		for agreed in [AtStake::default(), AtStake::gone()] {
			assert_eq!(sandbox.apply(&folder, Sandbox::removal(&tree, &agreed)), Err(Failure::HoldsSubmodules));
		}
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Err(Failure::UndoStale(String::from("Add worktree tree"))));
		assert_eq!(sandbox.trees_and_branches(&folder), left);
		// the commit is checked out there without a branch, under no other name than this
		let kept = folder.join(".git/worktrees/tree/modules/inner/HEAD");
		assert_eq!(fs::read_to_string(kept).expect("still there"), format!("{commit}\n"));
	}

	#[test]
	fn remove_worktree_test_missing_folder_that_is_not_found_in_what_git_keeps_is_not_taken_for_empty() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("not found");
		let tree = sandbox.added_tree(&folder, "tree", &["worktree", "add", "--quiet"], "other");
		fs::remove_dir_all(&tree).expect("removed");
		// git reads over white space at the end of the file that names the folder, and lists it as before
		let names = folder.join(".git/worktrees/tree/gitdir");
		let mut named = fs::read(&names).expect("readable");
		named.push(b'\n');
		fs::write(&names, named).expect("written");
		assert_eq!(sandbox.worktrees(&folder)[1].path, tree);
		let left = sandbox.trees_and_branches(&folder);
		let unreadable = Failure::Unreadable(Unreadable::Worktrees);
		assert_eq!(sandbox.at_stake(&folder, &tree), Err(unreadable.clone()));
		for agreed in [AtStake::default(), AtStake::gone()] {
			assert_eq!(sandbox.apply(&folder, Sandbox::removal(&tree, &agreed)), Err(unreadable.clone()));
		}
		assert_eq!(sandbox.trees_and_branches(&folder), left);
		assert_eq!(sandbox.undoable(&folder), Ok(None));
	}

	#[test]
	fn create_worktree_test_branch_is_checked_out_where_a_tag_has_its_name() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("same name");
		// git would rather read the short name as the tag
		sandbox.git(&folder, &["tag", "other", "main"]);
		let other = sandbox.text(&folder, &["rev-parse", "refs/heads/other"]);
		let start = sandbox.trees_and_branches(&folder);
		let tree = sandbox.root().join("tree");
		assert_eq!(sandbox.apply(&folder, Sandbox::new_tree(&tree, TreeBranch::existing("other"))), Ok(Done::Quietly));
		let expected = Worktree {
			path: tree.clone(),
			commit: Some(other),
			branch: Some(b"refs/heads/other".to_vec()),
			..Worktree::default()
		};
		assert_eq!(sandbox.worktrees(&folder)[1..], [expected]);
		assert_eq!(fs::read(tree.join("file")).expect("checked out"), b"2\n");
		let made = sandbox.trees_and_branches(&folder);
		// and it comes back on the branch after it was removed
		let removed = sandbox.apply(&folder, Sandbox::removal(&tree, &AtStake::default()));
		assert!(matches!(removed, Ok(Done::Deleted(_))), "{removed:?}");
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Remove worktree tree"))));
		assert_eq!(sandbox.trees_and_branches(&folder), made);
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Add worktree tree"))));
		assert_eq!(sandbox.trees_and_branches(&folder), start);
	}

	#[test]
	fn create_worktree_test_folder_behind_a_link_is_found_again_under_its_real_name() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("behind a link");
		let root = sandbox.root();
		fs::create_dir(root.join("real")).expect("a folder");
		symlink(root.join("real"), root.join("link")).expect("a link");
		let start = sandbox.trees_and_branches(&folder);
		let branch = TreeBranch::new("topic", "refs/heads/other", false);
		assert_eq!(sandbox.apply(&folder, Sandbox::new_tree(&root.join("link/tree"), branch)), Ok(Done::Quietly));
		assert_eq!(sandbox.worktrees(&folder)[1].path, root.join("real/tree"));
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Add worktree tree"))));
		assert!(Sandbox::is_gone(&root.join("real/tree")));
		assert_eq!(sandbox.trees_and_branches(&folder), start);
	}

	#[test]
	fn remove_worktree_test_file_that_is_written_at_the_last_moment_keeps_the_working_tree() {
		// the file appears after the app looked and before git removes anything
		let sandbox = Sandbox::with_program(
			"case \"$*\" in *'worktree remove'*) echo 'nowhere else' > \"$(dirname \"$0\")/tree/written late\";; esac\nexec git \"$@\"",
		);
		let folder = sandbox.with_other_branch("late");
		sandbox.git(&folder, &["config", "branch.other.description", "mine"]);
		let tree = sandbox.added_tree(&folder, "tree", &["worktree", "add", "--quiet"], "other");
		let left = sandbox.trees_and_branches(&folder);
		let refused = sandbox.apply(&folder, Sandbox::removal(&tree, &AtStake::default()));
		assert!(matches!(refused, Err(Failure::Refused(_))), "{refused:?}");
		assert_eq!(fs::read(tree.join("written late")).expect("still there"), b"nowhere else\n");
		assert_eq!(sandbox.trees_and_branches(&folder), left);
		assert_eq!(sandbox.undoable(&folder), Ok(None));
	}

	#[test]
	fn remove_worktree_test_lock_that_could_not_be_put_back_blocks_no_older_undo() {
		let sandbox = Sandbox::with_program(
			"case \"$*\" in *'worktree remove'*|*'worktree lock'*) echo 'fatal: failed halfway' >&2; exit 1;; esac\nexec git \"$@\"",
		);
		let folder = sandbox.with_other_branch("lock lost");
		fs::write(folder.join("file"), b"staged before\n").expect("written");
		assert_eq!(sandbox.apply(&folder, Action::Stage(vec![PathBuf::from("file")])), Ok(Done::Quietly));
		let tree =
			sandbox.added_tree(&folder, "tree", &["worktree", "add", "--quiet", "--lock", "--reason", "on a stick"], "other");
		let files = sandbox.snapshot(&tree);
		let agreed = AtStake { locked: Some(OsString::from("on a stick")), ..AtStake::default() };
		let refused = sandbox.apply(&folder, Sandbox::removal(&tree, &agreed));
		assert!(matches!(refused, Err(Failure::Refused(_))), "{refused:?}");
		let left = sandbox.trees_and_branches(&folder);
		assert_eq!(
			sandbox.apply(&folder, Action::Undo(None)),
			Err(Failure::UndoStale(String::from("Remove worktree tree")))
		);
		assert_eq!((sandbox.trees_and_branches(&folder), sandbox.snapshot(&tree)), (left, files));
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Stage file"))));
	}

	#[test]
	fn at_stake_test_commits_that_only_a_working_tree_without_a_branch_holds_are_named() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("under no name");
		let detach = ["worktree", "add", "--quiet", "--detach"];
		let tree = sandbox.added_tree(&folder, "tree", &detach, "main");
		sandbox.commit(&tree, "file", "3\n");
		let older = sandbox.text(&tree, &["rev-parse", "HEAD"]);
		sandbox.commit(&tree, "file", "4\n");
		let newer = sandbox.text(&tree, &["rev-parse", "HEAD"]);
		// commits that a tag holds are not lost with the working tree they were made in
		let held = sandbox.added_tree(&folder, "held", &detach, "main");
		sandbox.commit(&held, "file", "5\n");
		sandbox.git(&held, &["tag", "kept"]);
		assert_eq!(sandbox.at_stake(&folder, &held), Ok(AtStake::default()));
		let hashes = |stake: &AtStake| {
			let hashes = stake.commits.iter().map(|commit| commit.hash.clone());
			hashes.collect::<Vec<_>>()
		};
		let shown = sandbox.at_stake(&folder, &tree).expect("readable");
		assert_eq!(hashes(&shown), [newer.clone(), older.clone()]);
		assert_eq!(AtStake { commits: Vec::new(), ..shown.clone() }, AtStake::default());
		let start = sandbox.trees_and_branches(&folder);
		// a folder that was deleted by hand takes no commit along, and the working tree is still their one name
		fs::remove_dir_all(&tree).expect("removed");
		let shown = AtStake { is_missing: true, ..shown };
		assert_eq!(sandbox.at_stake(&folder, &tree), Ok(shown.clone()));
		let left = sandbox.trees_and_branches(&folder);
		let only_the_newer = AtStake { commits: shown.commits[..1].to_vec(), ..AtStake::gone() };
		for agreed in [AtStake::default(), AtStake::gone(), only_the_newer] {
			assert_eq!(sandbox.apply(&folder, Sandbox::removal(&tree, &agreed)), Err(Failure::NotAsAgreed));
			assert_eq!(sandbox.trees_and_branches(&folder), left);
		}
		let removed = sandbox.apply(&folder, Sandbox::removal(&tree, &shown));
		assert!(matches!(removed, Ok(Done::Deleted(_))), "{removed:?}");
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Remove worktree tree"))));
		assert_eq!(sandbox.trees_and_branches(&folder), start);
		assert_eq!(fs::read(tree.join("file")).expect("checked out"), b"4\n");
	}

	#[test]
	fn at_stake_test_repository_of_its_own_inside_a_working_tree_is_named_as_a_folder() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("nested");
		let tree = sandbox.added_tree(&folder, "tree", &["worktree", "add", "--quiet"], "other");
		let nested = tree.join("nested");
		fs::create_dir(&nested).expect("a folder");
		sandbox.git(&nested, &["init", "--quiet", "--initial-branch=main"]);
		sandbox.commit(&nested, "file", "a commit of another repository\n");
		fs::create_dir(tree.join("plain")).expect("a folder");
		fs::write(tree.join("plain/new"), b"nowhere else\n").expect("written");
		let shown = sandbox.at_stake(&folder, &tree).expect("readable");
		let names = shown.files.iter().map(|file| file.path.as_os_str());
		assert_eq!(names.collect::<Vec<_>>(), ["nested/", "plain/new"]);
		assert_eq!(AtStake { files: Vec::new(), ..shown }, AtStake::default());
	}

	#[test]
	fn at_stake_test_repository_in_an_ignored_folder_is_named_and_never_goes_without_my_word() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("around");
		let tree = sandbox.added_tree(&folder, "tree", &["worktree", "add", "--quiet"], "other");
		Sandbox::ignoring(&folder, "vendor/\nalone\n");
		let own = |place: &str| {
			let place = tree.join(place);
			fs::create_dir_all(&place).expect("a folder");
			sandbox.git(&place, &["init", "--quiet", "--initial-branch=main"]);
			place
		};
		fs::create_dir_all(tree.join("vendor/only files")).expect("a folder");
		fs::write(tree.join("vendor/only files/file"), "built\n").expect("written");
		let before = sandbox.at_stake(&folder, &tree).expect("readable");
		assert_eq!(before.repositories, Vec::<PathBuf>::new());
		sandbox.commit(&own("vendor/deep/lib"), "file", "nowhere else\n");
		// one inside another goes with it, and one without a commit can hold what is staged
		own("vendor/deep/lib/inner");
		own("alone");
		// what a link leads to stays where it is
		let elsewhere = sandbox.committed("elsewhere", &[("file", b"1\n")]);
		symlink(&elsewhere, tree.join("vendor/link")).expect("a link");
		let shown = sandbox.at_stake(&folder, &tree).expect("readable");
		assert_eq!(shown.repositories, ["alone/", "vendor/deep/lib/"].map(PathBuf::from));
		assert_eq!(sandbox.apply(&folder, Sandbox::removal(&tree, &before)), Err(Failure::NotAsAgreed));
		assert!(tree.join("vendor/deep/lib/.git").exists());
		let removed = sandbox.apply(&folder, Sandbox::removal(&tree, &shown));
		assert!(matches!(removed, Ok(Done::Deleted(_))), "{removed:?}");
		assert!(elsewhere.join("file").exists());
	}

	#[test]
	fn at_stake_test_password_in_the_words_of_a_lock_is_not_shown_in_the_activity_log() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("secret");
		let words = "see https://dominik:hunter2@example.com/stick";
		let tree = sandbox.added_tree(&folder, "tree", &["worktree", "add", "--quiet", "--detach"], "main");
		let lock = Invocation::git(Effect::Writes, &folder, &["worktree", "lock"]).option("--reason", words);
		assert!(sandbox.run(lock.operand(&tree).expect("a name")).succeeded());
		let start = sandbox.trees_and_branches(&folder);
		let shown = sandbox.at_stake(&folder, &tree).expect("readable");
		// the warning names the lock in my own words
		assert_eq!(shown.locked, Some(OsString::from(words)));
		let removed = sandbox.apply(&folder, Sandbox::removal(&tree, &shown));
		assert!(matches!(removed, Ok(Done::Deleted(_))), "{removed:?}");
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Remove worktree tree"))));
		assert_eq!(sandbox.trees_and_branches(&folder), start);
		assert!(!sandbox.log_shows(b"hunter2"));
		assert!(sandbox.log_holds(b"worktree"));
	}

	#[test]
	fn put_worktree_back_test_folder_that_holds_something_else_by_now_stays_and_blocks_no_older_undo() {
		for since in ["folder", "repository"] {
			let sandbox = Sandbox::new();
			let folder = sandbox.with_other_branch("since");
			fs::write(folder.join("file"), b"staged before\n").expect("written");
			assert_eq!(sandbox.apply(&folder, Action::Stage(vec![PathBuf::from("file")])), Ok(Done::Quietly));
			let tree = sandbox.root().join("tree");
			let branch = TreeBranch::new("topic", "refs/heads/other", false);
			assert_eq!(sandbox.apply(&folder, Sandbox::new_tree(&tree, branch)), Ok(Done::Quietly));
			fs::remove_dir_all(&tree).expect("removed");
			if since == "folder" {
				fs::create_dir(&tree).expect("a folder of my own");
				fs::write(tree.join("mine"), b"nowhere else\n").expect("written");
			} else {
				sandbox.committed("tree", &[("mine", b"nowhere else\n")]);
			}
			let left = sandbox.trees_and_branches(&folder);
			assert_eq!(
				sandbox.apply(&folder, Action::Undo(None)),
				Err(Failure::UndoStale(String::from("Add worktree tree"))),
				"{since}"
			);
			assert_eq!(sandbox.trees_and_branches(&folder), left, "{since}");
			assert_eq!(fs::read(tree.join("mine")).expect("still there"), b"nowhere else\n", "{since}");
			assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Stage file"))), "{since}");
		}
	}

	#[test]
	fn put_worktree_back_test_branch_that_git_does_not_delete_stays_and_blocks_no_older_undo() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("locked branch");
		fs::write(folder.join("file"), b"staged before\n").expect("written");
		assert_eq!(sandbox.apply(&folder, Action::Stage(vec![PathBuf::from("file")])), Ok(Done::Quietly));
		let tree = sandbox.root().join("tree");
		let branch = TreeBranch::new("topic", "refs/heads/other", false);
		assert_eq!(sandbox.apply(&folder, Sandbox::new_tree(&tree, branch)), Ok(Done::Quietly));
		let lock = folder.join(".git/refs/heads/topic.lock");
		fs::write(&lock, b"").expect("a lock");
		let refused = sandbox.apply(&folder, Action::Undo(None));
		assert!(matches!(refused, Err(Failure::Refused(_))), "{refused:?}");
		assert!(Sandbox::is_gone(&tree));
		assert_eq!(
			sandbox.text(&folder, &["rev-parse", "refs/heads/topic"]),
			sandbox.text(&folder, &["rev-parse", "refs/heads/other"])
		);
		assert!(lock.exists(), "a lock of git is never deleted");
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Stage file"))));
	}

	#[test]
	fn put_worktree_back_test_undo_of_a_new_branch_keeps_one_at_its_commit_in_other_letters() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("letters");
		let tree = sandbox.root().join("tree");
		let branch = TreeBranch::new("topic", "refs/heads/other", false);
		assert_eq!(sandbox.apply(&folder, Sandbox::new_tree(&tree, branch)), Ok(Done::Quietly));
		// a cleanup moves the names into one list, and git then takes the file `TOPIC` for free
		sandbox.git(&folder, &["pack-refs", "--all"]);
		let update = ["update-ref", "refs/heads/TOPIC", "refs/heads/other"];
		sandbox.git(&folder, &update);
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Add worktree tree"))));
		assert!(Sandbox::is_gone(&tree));
		let format = ["for-each-ref", "--format=%(refname) %(objectname)"];
		let names = sandbox.text(&folder, &format);
		assert!(names.contains("refs/heads/TOPIC "), "{names}");
		assert!(!names.contains("refs/heads/topic "), "{names}");
	}

	#[test]
	fn put_worktree_back_test_branch_of_a_working_tree_that_was_never_made_can_be_undone_again() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("kept branch");
		let start = sandbox.trees_and_branches(&folder);
		Sandbox::with_hook(
			&folder,
			"reference-transaction",
			"while read old new name; do case \"$name $new\" in 'refs/heads/topic 0000000'*) exit 1;; esac; done",
		);
		let closed = sandbox.root().join("closed");
		fs::create_dir(&closed).expect("a folder");
		fs::set_permissions(&closed, Permissions::from_mode(0o500)).expect("closed");
		let branch = TreeBranch::new("topic", "refs/heads/other", false);
		let failed = sandbox.apply(&folder, Sandbox::new_tree(&closed.join("tree"), branch));
		fs::set_permissions(&closed, Permissions::from_mode(0o700)).expect("open for cleanup");
		assert!(matches!(failed, Err(Failure::Refused(_))), "{failed:?}");
		let left = sandbox.trees_and_branches(&folder);
		assert_ne!(left, start, "the hook keeps the branch");
		let refused = sandbox.apply(&folder, Action::Undo(None));
		assert!(matches!(refused, Err(Failure::Refused(_))), "{refused:?}");
		assert_eq!(sandbox.trees_and_branches(&folder), left);
		fs::remove_file(folder.join(".git/hooks/reference-transaction")).expect("the test's own hook");
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Add worktree tree"))));
		assert_eq!(sandbox.trees_and_branches(&folder), start);
	}

	#[test]
	fn put_worktree_back_test_working_tree_stays_while_the_commit_of_its_branch_can_not_be_kept() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("no pin");
		let start = sandbox.trees_and_branches(&folder);
		let tree = sandbox.root().join("tree");
		let branch = TreeBranch::new("topic", "refs/heads/other", false);
		assert_eq!(sandbox.apply(&folder, Sandbox::new_tree(&tree, branch)), Ok(Done::Quietly));
		let made = (sandbox.trees_and_branches(&folder), sandbox.snapshot(&tree));
		Sandbox::with_hook(
			&folder,
			"reference-transaction",
			"while read old new name; do case \"$name\" in refs/gooey/*) exit 1;; esac; done",
		);
		let refused = sandbox.apply(&folder, Action::Undo(None));
		assert!(matches!(refused, Err(Failure::Refused(_))), "{refused:?}");
		assert_eq!((sandbox.trees_and_branches(&folder), sandbox.snapshot(&tree)), made);
		fs::remove_file(folder.join(".git/hooks/reference-transaction")).expect("the test's own hook");
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Add worktree tree"))));
		assert_eq!(sandbox.trees_and_branches(&folder), start);
	}

	#[test]
	fn remove_worktree_test_working_tree_goes_and_comes_back_from_another_one_that_was_added() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("from a tree");
		sandbox.git(&folder, &["branch", "topic"]);
		let add = ["worktree", "add", "--quiet"];
		let open = sandbox.added_tree(&folder, "open", &add, "other");
		let tree = sandbox.added_tree(&folder, "tree", &add, "topic");
		let start = (sandbox.trees_and_branches(&folder), sandbox.snapshot(&open), sandbox.snapshot(&tree));
		let from_the_tree = smol::block_on(Repository::open(&open, Arc::clone(sandbox.runner()), &[])).expect("opens");
		let removed = smol::block_on(from_the_tree.apply(Sandbox::removal(&tree, &AtStake::default())));
		assert!(matches!(removed, Ok(Done::Deleted(_))), "{removed:?}");
		assert!(Sandbox::is_gone(&tree));
		// the first working tree was not the one that did it, and has nothing to take back
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::NothingToUndo));
		assert_eq!(
			smol::block_on(from_the_tree.apply(Action::Undo(None))),
			Ok(Done::Undone(String::from("Remove worktree tree")))
		);
		assert_eq!((sandbox.trees_and_branches(&folder), sandbox.snapshot(&open), sandbox.snapshot(&tree)), start);
	}

	#[test]
	fn worktrees_test_every_working_tree_with_what_is_checked_out_there_and_why_it_is_special() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("trees");
		let add = |name: &str, options: &[&'static str], commit: &str| {
			let path = sandbox.root().join(name);
			let add = Invocation::git(Effect::Writes, &folder, options).operand(&path);
			assert!(sandbox.run(add.and_then(|add| add.operand(commit)).expect("names")).succeeded(), "{name:?}");
			path
		};
		let on_a_branch = add("with space and\nline feed and caf\u{e9}", &["worktree", "add", "--quiet"], "other");
		let detached = add("detached", &["worktree", "add", "--quiet", "--detach"], "main");
		let locked = add(
			"locked",
			&["worktree", "add", "--quiet", "--detach", "--lock", "--reason", "on a stick\nthat is away"],
			"main",
		);
		let gone = add("gone", &["worktree", "add", "--quiet", "--detach"], "main");
		fs::remove_dir_all(&gone).expect("removed");
		let main = sandbox.text(&folder, &["rev-parse", "main"]);
		let listed = sandbox.worktrees(&folder);
		assert_eq!(listed.len(), 5, "{listed:?}");
		assert_eq!(listed[0].path, folder);
		assert_eq!(listed[0].branch.as_deref(), Some(&b"refs/heads/main"[..]));
		assert_eq!(listed[0].commit.as_deref(), Some(main.as_str()));
		let of = |path: &Path| {
			listed.iter().find(|worktree| worktree.path == path).unwrap_or_else(|| panic!("{path:?} in {listed:?}"))
		};
		assert_eq!(of(&on_a_branch).branch.as_deref(), Some(&b"refs/heads/other"[..]));
		assert_eq!(of(&on_a_branch).commit, Some(sandbox.text(&folder, &["rev-parse", "other"])));
		assert_eq!(of(&detached).branch, None);
		assert_eq!(of(&detached).commit.as_deref(), Some(main.as_str()));
		assert_eq!(of(&detached).locked, None);
		assert_eq!(of(&locked).locked.as_deref(), Some(OsStr::new("on a stick\nthat is away")));
		assert!(listed.iter().all(|worktree| !worktree.is_bare));
		// seen from a working tree that was added, the list is the same
		assert_eq!(sandbox.worktrees(&detached), listed);
	}

	#[test]
	fn worktrees_test_repository_without_a_commit_and_one_without_files() {
		let sandbox = Sandbox::new();
		let unborn = sandbox.repository("no commit");
		let listed = sandbox.worktrees(&unborn);
		assert_eq!(listed.len(), 1, "{listed:?}");
		assert_eq!(listed[0].branch.as_deref(), Some(&b"refs/heads/main"[..]));
		assert_eq!(listed[0].commit, None);
		let bare = sandbox.root().join("bare.git");
		fs::create_dir(&bare).expect("a new folder");
		sandbox.git(&bare, &["init", "--quiet", "--bare", "--initial-branch=main"]);
		let listed = sandbox.worktrees(&bare);
		assert_eq!(listed.len(), 1, "{listed:?}");
		assert!(listed[0].is_bare);
		assert_eq!(listed[0].commit, None);
	}

	#[test]
	fn parse_test_malformed_and_random_output_never_panics() {
		let mut random = Random(0x7ee5);
		let alphabet = b"worktree HEAD branch bare locked\x00\x00\x00 /abc0123";
		for _ in 0..3000 {
			let length = random.next() as usize % 200;
			let _ = Worktree::parse(&random.bytes(alphabet, length));
		}
		// a fact before any working tree, a working tree without a path, and a hash that is none
		for output in
			[&b"HEAD abc\0"[..], b"worktree\0", b"worktree /a\0HEAD xyz\0", b"branch refs/heads/x\0\0worktree /a\0"]
		{
			assert_eq!(Worktree::parse(output), None, "{:?}", String::from_utf8_lossy(output));
		}
		assert_eq!(Worktree::parse(b""), Some(Vec::new()));
		// facts that a later git may add are passed over
		let later = Worktree::parse(b"worktree /a\0HEAD abc\0shiny new fact\0\0").expect("a list");
		assert_eq!(later.len(), 1);
	}

	#[test]
	fn at_stake_test_file_in_the_folder_of_a_submodule_that_was_never_set_up_keeps_the_working_tree() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_submodule_branch();
		let tree = sandbox.root().join("tree");
		assert_eq!(sandbox.apply(&folder, Sandbox::new_tree(&tree, TreeBranch::existing("with-inner"))), Ok(Done::Quietly));
		fs::write(tree.join("inner/notes"), b"nowhere else\n").expect("written");
		assert_eq!(sandbox.at_stake(&folder, &tree), Err(Failure::HoldsSubmodules));
		assert_eq!(sandbox.apply(&folder, Sandbox::removal(&tree, &AtStake::default())), Err(Failure::HoldsSubmodules));
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Err(Failure::UndoStale(String::from("Add worktree tree"))));
		assert_eq!(fs::read(tree.join("inner/notes")).expect("still there"), b"nowhere else\n");
	}

	#[test]
	fn at_stake_test_folder_of_a_submodule_that_can_not_be_read_is_not_taken_for_empty() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_submodule_branch();
		let add = ["worktree", "add", "--quiet"];
		let tree = sandbox.added_tree(&folder, "tree", &add, "with-inner");
		let inner = tree.join("inner");
		fs::set_permissions(&inner, Permissions::from_mode(0o000)).expect("closed");
		let shown = sandbox.at_stake(&folder, &tree);
		fs::set_permissions(&inner, Permissions::from_mode(0o700)).expect("open for cleanup");
		assert_eq!(shown, Err(Failure::FileUnreadable(ErrorKind::PermissionDenied)));
	}

	#[test]
	fn at_stake_test_file_in_the_place_of_a_submodule_is_named() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_submodule_branch();
		let add = ["worktree", "add", "--quiet"];
		let tree = sandbox.added_tree(&folder, "tree", &add, "with-inner");
		fs::remove_dir(tree.join("inner")).expect("an empty folder");
		fs::write(tree.join("inner"), b"nowhere else\n").expect("written");
		let changed = FileState::Changed { staged: None, unstaged: Some(Change::TypeChanged) };
		let shown = AtStake {
			files: vec![FileStatus {
				// a submodule stood there
				submodule: true,
				..FileStatus::of("inner", changed)
			}],
			..AtStake::default()
		};
		assert_eq!(sandbox.at_stake(&folder, &tree), Ok(shown));
	}

	#[test]
	fn at_stake_test_repository_in_a_folder_that_holds_a_tracked_file_keeps_the_working_tree() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("placeholder");
		fs::create_dir(folder.join("vendor")).expect("a folder");
		sandbox.commit(&folder, "vendor/keep", "");
		sandbox.git(&folder, &["branch", "other"]);
		let tree = sandbox.added_tree(&folder, "tree", &["worktree", "add", "--quiet"], "other");
		let nested = tree.join("vendor");
		sandbox.git(&nested, &["init", "--quiet", "--initial-branch=main"]);
		sandbox.commit(&nested, "work", "nowhere else\n");
		sandbox.git(&nested, &["checkout", "--quiet", "-b", "empty"]);
		sandbox.git(&nested, &["rm", "--quiet", "work"]);
		sandbox.git(&nested, &["commit", "--quiet", "--message=without"]);
		assert_eq!(sandbox.at_stake(&folder, &tree), Err(Failure::HoldsSubmodules));
		assert_eq!(sandbox.apply(&folder, Sandbox::removal(&tree, &AtStake::default())), Err(Failure::HoldsSubmodules));
		assert_eq!(sandbox.text(&nested, &["show", "main:work"]), "nowhere else");
	}

	#[test]
	fn at_stake_test_bisect_that_goes_on_there_is_named() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("bisect", &[("file", b"1\n")]);
		for content in ["2\n", "3\n", "4\n", "5\n"] {
			sandbox.commit(&folder, "file", content);
		}
		sandbox.git(&folder, &["branch", "other"]);
		let tree = sandbox.added_tree(&folder, "tree", &["worktree", "add", "--quiet"], "other");
		sandbox.git(&tree, &["bisect", "start", "HEAD", "HEAD~4"]);
		let shown = AtStake { is_in_progress: true, ..AtStake::default() };
		assert_eq!(sandbox.at_stake(&folder, &tree), Ok(shown));
	}

	#[test]
	fn put_worktree_back_test_undo_of_a_new_working_tree_keeps_what_was_staged_there_before_its_folder_went() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("staged and moved");
		let tree = sandbox.root().join("tree");
		assert_eq!(sandbox.apply(&folder, Sandbox::new_tree(&tree, TreeBranch::existing("other"))), Ok(Done::Quietly));
		fs::write(tree.join("file"), b"staged\n").expect("written");
		sandbox.git(&tree, &["add", "file"]);
		fs::write(tree.join("file"), b"and changed on top\n").expect("written");
		// moved in the finder, which git repairs from inside the folder
		let moved = sandbox.root().join("moved");
		fs::rename(&tree, &moved).expect("moved");
		let undone = sandbox.apply(&folder, Action::Undo(None));
		sandbox.run(Invocation::git(Effect::Writes, &moved, &["worktree", "repair"]));
		let staged = Invocation::git(Effect::Reads, &moved, &["cat-file", "blob", ":file"]);
		let staged = sandbox.run(staged);
		assert_eq!(
			String::from_utf8_lossy(&staged.output),
			"staged\n",
			"undone: {undone:?}, {}",
			String::from_utf8_lossy(&staged.errors)
		);
	}

	#[test]
	fn put_worktree_back_test_undo_of_a_new_working_tree_in_a_repository_with_relative_paths() {
		for deleted in [false, true] {
			let sandbox = Sandbox::new();
			let folder = sandbox.with_other_branch("relative");
			sandbox.git(&folder, &["config", "worktree.useRelativePaths", "true"]);
			fs::write(folder.join("file"), b"staged before\n").expect("written");
			assert_eq!(sandbox.apply(&folder, Action::Stage(vec![PathBuf::from("file")])), Ok(Done::Quietly));
			let tree = sandbox.root().join("tree");
			assert_eq!(sandbox.apply(&folder, Sandbox::new_tree(&tree, TreeBranch::existing("other"))), Ok(Done::Quietly));
			assert_eq!(fs::read(folder.join(".git/worktrees/tree/gitdir")).expect("readable"), b"../../../../tree/.git\n");
			let title = String::from("Add worktree tree");
			if deleted {
				fs::remove_dir_all(&tree).expect("removed");
				assert_eq!(sandbox.at_stake(&folder, &tree), Ok(AtStake::gone()));
				assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Err(Failure::UndoStale(title)));
			} else {
				assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(title)));
			}
			assert_eq!(
				sandbox.apply(&folder, Action::Undo(None)),
				Ok(Done::Undone(String::from("Stage file"))),
				"deleted: {deleted}"
			);
			if deleted {
				let removed = sandbox.apply(&folder, Sandbox::removal(&tree, &AtStake::gone()));
				assert!(matches!(removed, Ok(Done::Deleted(_))), "{removed:?}");
			}
			assert_eq!(sandbox.worktrees(&folder).len(), 1, "deleted: {deleted}");
		}
	}

	#[test]
	fn at_stake_test_settings_of_the_working_tree_alone_are_named_and_never_go_without_my_word() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("own settings");
		sandbox.git(&folder, &["config", "extensions.worktreeConfig", "true"]);
		let tree = sandbox.added_tree(&folder, "tree", &["worktree", "add", "--quiet"], "other");
		sandbox.git(&tree, &["config", "--worktree", "user.email", "work@example.com"]);
		let shown = AtStake { has_own_settings: true, ..AtStake::default() };
		assert_eq!(sandbox.at_stake(&folder, &tree), Ok(shown.clone()));
		assert_eq!(sandbox.apply(&folder, Sandbox::removal(&tree, &AtStake::default())), Err(Failure::NotAsAgreed));
		assert_eq!(sandbox.text(&tree, &["config", "--worktree", "user.email"]), "work@example.com");
		let removed = sandbox.apply(&folder, Sandbox::removal(&tree, &shown));
		assert!(matches!(removed, Ok(Done::Deleted(_))), "{removed:?}");
	}

	#[test]
	fn put_worktree_back_test_sparse_checkout_goes_and_comes_back() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_parts("sparse");
		sandbox.git(&folder, &["sparse-checkout", "set", "in"]);
		let tree = sandbox.root().join("tree");
		assert_eq!(sandbox.apply(&folder, Sandbox::new_tree(&tree, TreeBranch::existing("other"))), Ok(Done::Quietly));
		let made = sandbox.snapshot(&tree);
		let removed = sandbox.apply(&folder, Sandbox::removal(&tree, &AtStake::default()));
		assert!(matches!(removed, Ok(Done::Deleted(_))), "{removed:?}");
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Remove worktree tree"))));
		assert_eq!(sandbox.snapshot(&tree), made);
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Add worktree tree"))));
	}

	#[test]
	fn at_stake_test_files_that_only_this_working_tree_leaves_out_are_named_and_never_go_without_my_word() {
		for sparse_here in [false, true] {
			let sandbox = Sandbox::new();
			let folder = sandbox.with_parts("own sparse");
			if sparse_here {
				sandbox.git(&folder, &["sparse-checkout", "set", "out"]);
			}
			let tree = sandbox.added_tree(&folder, "tree", &["worktree", "add", "--quiet"], "other");
			sandbox.git(&tree, &["sparse-checkout", "set", "in"]);
			let left = sandbox.snapshot(&tree);
			let shown = AtStake { has_own_settings: true, ..AtStake::default() };
			assert_eq!(sandbox.at_stake(&folder, &tree), Ok(shown.clone()), "sparse here: {sparse_here}");
			assert_eq!(
				sandbox.apply(&folder, Sandbox::removal(&tree, &AtStake::default())),
				Err(Failure::NotAsAgreed),
				"sparse here: {sparse_here}"
			);
			assert_eq!(sandbox.snapshot(&tree), left, "sparse here: {sparse_here}");
			let removed = sandbox.apply(&folder, Sandbox::removal(&tree, &shown));
			assert!(matches!(removed, Ok(Done::Deleted(_))), "{removed:?}");
		}
	}

	#[test]
	fn put_worktree_back_test_undo_of_a_new_working_tree_where_files_were_left_out_before() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_parts("no longer sparse");
		sandbox.git(&folder, &["sparse-checkout", "set", "in"]);
		sandbox.git(&folder, &["sparse-checkout", "disable"]);
		// git keeps the list for the next time, and gives it to no working tree while it is not used
		assert!(folder.join(".git/info/sparse-checkout").exists());
		let tree = sandbox.root().join("tree");
		assert_eq!(sandbox.apply(&folder, Sandbox::new_tree(&tree, TreeBranch::existing("other"))), Ok(Done::Quietly));
		assert_eq!(sandbox.at_stake(&folder, &tree), Ok(AtStake::default()));
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Add worktree tree"))));
		assert!(Sandbox::is_gone(&tree));
	}

	#[test]
	fn remove_worktree_test_working_tree_inside_another_one_stays_until_it_is_removed_itself() {
		for ignored in [false, true] {
			let sandbox = Sandbox::new();
			let folder = sandbox.with_other_branch("nested");
			if ignored {
				Sandbox::ignoring(&folder, "/.trees/\n");
			}
			// made by the app, so that the undo of that is attacked as well
			let outer = sandbox.root().join("outer");
			assert_eq!(sandbox.apply(&folder, Sandbox::new_tree(&outer, TreeBranch::existing("other"))), Ok(Done::Quietly));
			fs::create_dir(outer.join(".trees")).expect("a folder");
			let inner =
				sandbox.added_tree(&folder, "outer/.trees/inner", &["worktree", "add", "--quiet", "-b", "inner"], "main");
			fs::write(inner.join("file"), b"nowhere else\n").expect("written");
			sandbox.tree_git(&folder, &["worktree", "lock"], &inner);
			let left = (sandbox.trees_and_branches(&folder), sandbox.snapshot(&inner));
			// the same question from the working tree inside, whose undo journal would go in the middle of it
			let opened = Repository::open(&inner, Arc::clone(sandbox.runner()), &[]);
			let opened = smol::block_on(opened).expect("opens");
			let nested = PathBuf::from(".trees/");
			let mut named = AtStake::default();
			if ignored {
				named.ignored.push(nested);
			} else {
				named.files.push(FileStatus {
					path: nested.join("inner/"),
					original: None,
					state: FileState::Untracked,
					submodule: false,
					is_gone: false,
				});
			}
			for repository in [&sandbox.open(&folder), &opened] {
				assert_eq!(smol::block_on(repository.at_stake(&outer)), Err(Failure::HoldsWorkingTrees), "ignored: {ignored}");
				for agreed in [&AtStake::default(), &named] {
					assert_eq!(
						smol::block_on(repository.apply(Sandbox::removal(&outer, agreed))),
						Err(Failure::HoldsWorkingTrees),
						"ignored: {ignored}"
					);
				}
			}
			assert_eq!(
				sandbox.apply(&folder, Action::Undo(None)),
				Err(Failure::UndoStale(String::from("Add worktree outer"))),
				"ignored: {ignored}"
			);
			assert_eq!((sandbox.trees_and_branches(&folder), sandbox.snapshot(&inner)), left, "ignored: {ignored}");
			for tree in [&inner, &outer] {
				let shown = sandbox.at_stake(&folder, tree).expect("readable");
				let removed = sandbox.apply(&folder, Sandbox::removal(tree, &shown));
				assert!(matches!(removed, Ok(Done::Deleted(_))), "{removed:?}");
				assert!(Sandbox::is_gone(tree), "ignored: {ignored}");
			}
		}
	}

	#[test]
	fn remove_worktree_test_working_tree_inside_that_git_lists_in_other_letters_stays() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("nested");
		let add = ["worktree", "add", "--quiet"];
		let outer = sandbox.added_tree(&folder, "outer", &add, "other");
		sandbox.git(&folder, &["branch", "inner"]);
		let inner = sandbox.added_tree(&folder, "OUTER/inner", &add, "inner");
		assert_eq!(sandbox.worktrees(&folder)[2].path, inner);
		fs::write(inner.join("file"), b"nowhere else\n").expect("written");
		let named = AtStake { files: vec![FileStatus::of("inner/", FileState::Untracked)], ..AtStake::default() };
		assert_eq!(sandbox.at_stake(&folder, &outer), Err(Failure::HoldsWorkingTrees));
		assert_eq!(sandbox.apply(&folder, Sandbox::removal(&outer, &named)), Err(Failure::HoldsWorkingTrees));
		assert_eq!(fs::read(inner.join("file")).expect("still there"), b"nowhere else\n");
	}

	#[test]
	fn remove_worktree_test_working_tree_that_git_lists_in_other_letters_goes_and_comes_back() {
		let sandbox = Sandbox::new();
		let made = sandbox.with_other_branch("repository");
		let root = sandbox.root();
		fs::create_dir(root.join("Sites")).expect("a folder");
		let add = ["worktree", "add", "--quiet"];
		let tree = sandbox.added_tree(&made, "sites/tree", &add, "other");
		// the working tree goes on naming the repository in the letters it had before
		let folder = root.join("Repository");
		fs::rename(&made, &folder).expect("other letters");
		assert_eq!(sandbox.worktrees(&folder)[1].path, tree);
		let opened = Repository::open(&tree, Arc::clone(sandbox.runner()), &[]);
		let opened = smol::block_on(opened).expect("opens");
		assert_eq!(smol::block_on(opened.at_stake(&tree)), Err(Failure::OpenWorkingTree));
		let start = sandbox.trees_and_branches(&folder);
		assert_eq!(sandbox.at_stake(&folder, &tree), Ok(AtStake::default()));
		let removed = sandbox.apply(&folder, Sandbox::removal(&tree, &AtStake::default()));
		assert!(matches!(removed, Ok(Done::Deleted(_))), "{removed:?}");
		assert!(Sandbox::is_gone(&tree));
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Remove worktree tree"))));
		assert_eq!(sandbox.trees_and_branches(&folder), start);
		assert_eq!(sandbox.text(&tree, &["status", "--porcelain"]), "");
		assert_eq!(fs::read(tree.join("file")).expect("checked out"), b"2\n");
	}

	#[test]
	fn remove_worktree_test_working_tree_that_was_moved_behind_a_link_goes_and_comes_back() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("moved");
		let root = sandbox.root();
		fs::create_dir(root.join("work")).expect("a folder");
		let add = ["worktree", "add", "--quiet"];
		let tree = sandbox.added_tree(&folder, "work/tree", &add, "other");
		fs::rename(root.join("work"), root.join("disk")).expect("moved");
		symlink(root.join("disk"), root.join("work")).expect("a link");
		assert_eq!(sandbox.worktrees(&folder)[1].path, tree);
		let start = sandbox.snapshot(&tree);
		assert_eq!(sandbox.at_stake(&folder, &tree), Ok(AtStake::default()));
		let removed = sandbox.apply(&folder, Sandbox::removal(&tree, &AtStake::default()));
		assert!(matches!(removed, Ok(Done::Deleted(_))), "{removed:?}");
		assert!(Sandbox::is_gone(&tree));
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Remove worktree tree"))));
		assert_eq!(sandbox.snapshot(&tree), start);
		// git lists what it adds under the real place
		assert_eq!(sandbox.worktrees(&folder)[1].path, root.join("disk/tree"));
	}

	#[test]
	fn create_worktree_test_odd_names_of_the_folder_and_the_one_around_it_are_found_again() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("parents");
		let start = sandbox.trees_and_branches(&folder);
		for (made, asked) in [
			("Case", "case/tree"),
			("cafe\u{301}", "cafe\u{301}/tre\u{301}e"),
			("caf\u{e9}s", "cafe\u{301}s/tree"),
			("line\nfeed\n", "line\nfeed\n/tree\n"),
			("-dash", "-dash/--force"),
			("sp ", "sp / tree "),
			("tab\t", "tab\t/\"q\\"),
		] {
			fs::create_dir(sandbox.root().join(made)).expect("a folder");
			let tree = sandbox.root().join(asked);
			for by_hand in [false, true] {
				let created =
					sandbox.apply(&folder, Sandbox::new_tree(&tree, TreeBranch::new("topic", "refs/heads/other", false)));
				assert_eq!(created, Ok(Done::Quietly), "{asked:?}");
				let real = sandbox.worktrees(&folder)[1].path.clone();
				assert_eq!(sandbox.at_stake(&folder, &real), Ok(AtStake::default()), "{asked:?}");
				let title = format!("Add worktree {}", tree.file_name().expect("name").display());
				if by_hand {
					fs::remove_dir_all(&real).expect("removed");
					assert_eq!(sandbox.at_stake(&folder, &real), Ok(AtStake::gone()), "{asked:?}");
					assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Err(Failure::UndoStale(title)), "{asked:?}");
					// the explicit removal is the way to forget it
					let removed = sandbox.apply(&folder, Sandbox::removal(&real, &AtStake::gone()));
					assert!(matches!(removed, Ok(Done::Deleted(_))), "{asked:?}: {removed:?}");
					sandbox.git(&folder, &["branch", "--quiet", "-D", "topic"]);
				} else {
					assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(title)), "{asked:?}");
				}
				assert_eq!(sandbox.trees_and_branches(&folder), start, "{asked:?}");
			}
		}
	}

	#[test]
	fn at_stake_test_no_file_on_disk_is_left_out_whatever_is_ignored_and_nested() {
		let mut random = Random(0x9e37_79b9_7f4a_7c15);
		for round in 0..60 {
			let sandbox = Sandbox::new();
			let folder = sandbox.repository("random");
			let names = ["a", "b", "c", "d.log", "A b", "é"];
			let mut pick = |many: usize| random.next() as usize % many;
			for part in ["a", "b", "c"] {
				if pick(2) == 0 {
					fs::create_dir(folder.join(part)).expect("a folder");
					fs::write(folder.join(part).join("tracked"), b"1\n").expect("written");
				}
			}
			sandbox.commit(&folder, "file", "1\n");
			sandbox.git(&folder, &["branch", "other"]);
			let patterns = ["*.log", "a/", "b", "/c/*", "!d.log", "**/b/a", "*", "!a/", "/a/b/", "!/c/a"];
			let chosen = (0..pick(4)).map(|_| patterns[pick(patterns.len())]).collect::<Vec<_>>();
			Sandbox::ignoring(&folder, &(chosen.join("\n") + "\n"));
			let tree = sandbox.added_tree(&folder, "tree", &["worktree", "add", "--quiet"], "other");
			let mut written = Vec::new();
			for _ in 0..pick(8) + 1 {
				let mut path = PathBuf::new();
				for _ in 0..pick(3) {
					path.push(names[pick(3)]);
				}
				if fs::create_dir_all(tree.join(&path)).is_err() {
					continue;
				}
				if pick(5) == 0
					&& path != Path::new("")
					&& !tree.join(&path).join(".git").exists()
					&& !tree.join(&path).join("tracked").exists()
				{
					sandbox.git(&tree.join(&path), &["init", "--quiet", "--initial-branch=main"]);
					if pick(2) == 0 {
						sandbox.git(&tree.join(&path), &["commit", "--quiet", "--allow-empty", "--message=x"]);
					}
					written.push(path.join(".git/HEAD"));
				}
				path.push(names[pick(names.len())]);
				if fs::symlink_metadata(tree.join(&path)).is_err() {
					fs::write(tree.join(&path), b"new\n").expect("written");
					written.push(path);
				}
			}
			let shown = sandbox.at_stake(&folder, &tree).expect("readable");
			for path in written.iter().filter(|path| path.ends_with(".git/HEAD")) {
				let files = shown.files.iter().map(|file| &file.path);
				let mut named = files.chain(&shown.repositories);
				assert!(
					named.any(|name| path.starts_with(name)),
					"round {round}: {path:?} is no repository in {shown:?}, ignored {chosen:?}"
				);
			}
			for path in &written {
				let named = shown.files.iter().map(|file| &file.path).chain(&shown.ignored);
				assert!(
					named.clone().any(|name| path.starts_with(name)),
					"round {round}: {path:?} is not in {shown:?}, ignored {chosen:?}, all {written:?}"
				);
			}
		}
	}

	#[test]
	fn at_stake_test_lock_of_git_on_the_index_is_named_and_not_deleted_without_my_word() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("busy");
		let tree = sandbox.added_tree(&folder, "tree", &["worktree", "add", "--quiet"], "other");
		let lock = folder.join(".git/worktrees/tree/index.lock");
		fs::write(&lock, b"").expect("written");
		let shown = AtStake { is_in_progress: true, ..AtStake::default() };
		assert_eq!(sandbox.at_stake(&folder, &tree), Ok(shown));
		assert_eq!(sandbox.apply(&folder, Sandbox::removal(&tree, &AtStake::default())), Err(Failure::NotAsAgreed));
		assert!(lock.exists());
	}

	#[test]
	fn at_stake_test_settings_that_keep_files_out_of_a_status_hide_nothing() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("quiet");
		sandbox.git(&folder, &["config", "status.showUntrackedFiles", "no"]);
		sandbox.git(&folder, &["config", "diff.ignoreSubmodules", "all"]);
		let tree = sandbox.added_tree(&folder, "tree", &["worktree", "add", "--quiet"], "other");
		fs::write(tree.join("new"), b"x").expect("written");
		let shown = AtStake { files: vec![FileStatus::of("new", FileState::Untracked)], ..AtStake::default() };
		assert_eq!(sandbox.at_stake(&folder, &tree), Ok(shown));
		let removed = sandbox.apply(&folder, Sandbox::removal(&tree, &AtStake::default()));
		assert_eq!(removed, Err(Failure::NotAsAgreed));
	}

	#[test]
	fn put_worktree_back_test_both_ways_where_hashes_are_long_and_references_are_no_files() {
		let sandbox = Sandbox::new();
		let folder = sandbox.root().join("reft");
		fs::create_dir(&folder).expect("a folder");
		sandbox
			.git(&folder, &["init", "--quiet", "--initial-branch=main", "--ref-format=reftable", "--object-format=sha256"]);
		sandbox.commit(&folder, "file", "1\n");
		let start = sandbox.trees_and_branches(&folder);
		let tree = sandbox.root().join("tree");
		assert_eq!(
			sandbox.apply(&folder, Sandbox::new_tree(&tree, TreeBranch::new("t", "refs/heads/main", false))),
			Ok(Done::Quietly)
		);
		let removed = sandbox.apply(&folder, Sandbox::removal(&tree, &AtStake::default()));
		assert!(matches!(removed, Ok(Done::Deleted(_))), "{removed:?}");
		for title in ["Remove worktree tree", "Add worktree tree"] {
			assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from(title))));
		}
		assert_eq!(sandbox.trees_and_branches(&folder), start);
	}

	#[test]
	fn put_worktree_back_test_undo_of_a_new_working_tree_keeps_an_edit_that_a_filter_hides_from_git() {
		let sandbox = Sandbox::new();
		// my own filter, which keeps the output of a run out of the repository, as people do for notebooks
		sandbox.with_my_config("[filter \"without-output\"]\n\tclean = sed s/output.*/output/\n");
		let folder = sandbox
			.committed("filtered", &[(".gitattributes", b"notebook filter=without-output\n"), ("notebook", b"output\n")]);
		let tree = sandbox.root().join("tree");
		let branch = TreeBranch::new("topic", "refs/heads/main", false);
		assert_eq!(sandbox.apply(&folder, Sandbox::new_tree(&tree, branch)), Ok(Done::Quietly));
		fs::write(tree.join("notebook"), b"output of a long night\n").expect("written");
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(
			fs::read_to_string(tree.join("notebook")).ok().as_deref(),
			Some("output of a long night\n"),
			"{undone:?}"
		);
		assert_eq!(undone, Err(Failure::UndoStale(String::from("Add worktree tree"))));
	}

	#[test]
	fn remove_worktree_test_edit_that_a_filter_hides_from_git_never_goes_for_good_without_my_word() {
		let sandbox = Sandbox::new();
		// my own filter, which keeps the output of a run out of the repository, as people do for notebooks
		sandbox.with_my_config("[filter \"without-output\"]\n\tclean = sed s/output.*/output/\n");
		let folder = sandbox
			.committed("filtered", &[(".gitattributes", b"notebook filter=without-output\n"), ("notebook", b"output\n")]);
		sandbox.git(&folder, &["branch", "topic"]);
		let tree = sandbox.added_tree(&folder, "tree", &["worktree", "add", "--quiet"], "topic");
		fs::write(tree.join("notebook"), b"output of a long night\n").expect("written");
		let removed = sandbox.apply(&folder, Sandbox::removal(&tree, &AtStake::default()));
		// either nobody removes it without my word, or its undo brings back what it held
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(
			fs::read_to_string(tree.join("notebook")).ok().as_deref(),
			Some("output of a long night\n"),
			"{removed:?}, {undone:?}"
		);
	}

	#[test]
	fn at_stake_test_commit_that_only_a_reference_of_the_working_tree_holds_is_named() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("own reference");
		let tree = sandbox.added_tree(&folder, "tree", &["worktree", "add", "--quiet"], "other");
		sandbox.git(&tree, &["checkout", "--quiet", "--detach"]);
		sandbox.commit(&tree, "file", "nowhere else\n");
		sandbox.git(&tree, &["update-ref", "refs/worktree/kept", "HEAD"]);
		sandbox.git(&tree, &["checkout", "--quiet", "other"]);
		let removed = sandbox.apply(&folder, Sandbox::removal(&tree, &AtStake::default()));
		let undone = sandbox.apply(&folder, Action::Undo(None));
		let kept = Invocation::git(Effect::Reads, &tree, &["rev-parse", "--verify", "refs/worktree/kept"]);
		assert!(sandbox.run(kept).succeeded(), "{removed:?}, {undone:?}: the commit is under no name anymore");
	}

	#[test]
	fn put_worktree_back_test_planted_entry_writes_no_files_outside_the_repository() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("came from somewhere else");
		let commit = sandbox.text(&folder, &["rev-parse", "refs/heads/other"]);
		// a folder that programs of mine read, which is not there yet, as on a new mac
		let target = sandbox.root().join("home/Library/LaunchAgents");
		let state = |is_there: bool| State::Worktree {
			path: target.as_os_str().as_bytes().to_vec(),
			is_there,
			branch: Some(b"refs/heads/other".to_vec()),
			commit: Some(commit.clone()),
			locked: None,
			settings: Vec::new(),
			draft: Default::default(),
		};
		// no action of the app wrote this, the repository brought it along
		let journal = Journal::new(&folder.join(".git"));
		let planted = journal.begin(Kind::Deleted, String::from("Stage file"), state(true)).expect("written");
		journal.finish(planted, state(false)).expect("written");
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert!(Sandbox::is_gone(&target), "{undone:?}: a file of the repository is at {:?}", target.join("file"));
	}

	#[test]
	fn at_stake_test_changes_that_a_rebase_or_a_merge_put_aside_are_named() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("put aside");
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "empty"]);
		let commit = ["commit", "--quiet", "--allow-empty", "--message=empty"];
		sandbox.git(&folder, &commit);
		let start = |name: &str, branch: &'static str, command: &[&'static str], work: &str| {
			sandbox.git(&folder, &["branch", branch, "other"]);
			let tree = sandbox.added_tree(&folder, name, &["worktree", "add", "--quiet"], branch);
			fs::write(tree.join("file"), work).expect("written");
			sandbox.run(Invocation::git(Effect::Writes, &tree, command));
			assert_eq!(fs::read_to_string(tree.join("file")).expect("a file"), "2\n", "{name}: git put my change aside");
			sandbox.at_stake(&folder, &tree).expect("readable")
		};
		let rebase: &[&'static str] = &["rebase", "--autostash", "--exec", "false", "main"];
		let merge: &[&'static str] = &["merge", "--no-ff", "--no-commit", "--autostash", "empty"];
		let stakes = [
			start("rebase", "a", rebase, "2\n"),
			start("rebase of mine", "b", rebase, "nowhere else\n"),
			start("merge", "c", merge, "2\n"),
			start("merge of mine", "d", merge, "nowhere else\n"),
		];
		assert!(stakes.iter().all(|stake| stake.is_in_progress));
		// git keeps my change in what goes with the working tree, and not in the list of stashes
		assert_eq!(sandbox.text(&folder, &["stash", "list"]), "");
		let [rebase, rebase_of_mine, merge, merge_of_mine] = stakes;
		assert_eq!(
			(rebase_of_mine != rebase, merge_of_mine != merge),
			(true, true),
			"the warning is the same with and without my change: {rebase_of_mine:?}, {merge_of_mine:?}"
		);
	}

	#[test]
	fn at_stake_test_pick_that_still_has_commits_to_go_is_in_progress() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("two picks");
		sandbox.git(&folder, &["checkout", "--quiet", "other"]);
		sandbox.commit(&folder, "second", "1\n");
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		sandbox.git(&folder, &["branch", "topic"]);
		let tree = sandbox.added_tree(&folder, "tree", &["worktree", "add", "--quiet"], "topic");
		sandbox.commit(&tree, "file", "3\n");
		let pick = Invocation::git(Effect::Writes, &tree, &["cherry-pick", "other~1", "other"]);
		assert!(!sandbox.run(pick).succeeded(), "the first pick conflicts");
		// i solve the first one and commit it, and the second one waits
		sandbox.commit(&tree, "file", "solved\n");
		let status = sandbox.text(&tree, &["status"]);
		assert!(status.contains("Cherry-pick currently in progress"), "{status}");
		let expected = AtStake { is_in_progress: true, ..AtStake::default() };
		assert_eq!(sandbox.at_stake(&folder, &tree), Ok(expected));
	}

	#[test]
	fn put_worktree_back_test_removal_that_left_files_behind_can_be_undone_once_they_are_gone() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_parts("halfway");
		let tree = sandbox.added_tree(&folder, "tree", &["worktree", "add", "--quiet"], "other");
		let left = (sandbox.trees_and_branches(&folder), sandbox.snapshot(&tree));
		let mode = |mode: u32| {
			let mode = Permissions::from_mode(mode);
			fs::set_permissions(tree.join("in"), mode).expect("a mode");
		};
		// git can't delete the files in this folder, and forgets the working tree all the same
		mode(0o555);
		let removed = sandbox.apply(&folder, Sandbox::removal(&tree, &AtStake::default()));
		mode(0o755);
		assert!(matches!(removed, Err(Failure::Refused(_))), "{removed:?}");
		let mut undone = vec![sandbox.apply(&folder, Action::Undo(None))];
		if sandbox.worktrees(&folder).len() == 1 {
			// the undo is refused because of what the removal itself left, so i delete that and ask again
			fs::remove_dir_all(&tree).expect("deleted by hand");
			undone.push(sandbox.apply(&folder, Action::Undo(None)));
		}
		assert!(tree.join("file").exists(), "{undone:?}");
		assert_eq!((sandbox.trees_and_branches(&folder), sandbox.snapshot(&tree)), left);
	}

	#[test]
	fn put_worktree_back_test_new_working_tree_for_a_branch_that_points_at_another_one_goes_again() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("pointer");
		let point = ["symbolic-ref", "refs/heads/pointer", "refs/heads/other"];
		sandbox.git(&folder, &point);
		let left = sandbox.trees_and_branches(&folder);
		let tree = sandbox.root().join("tree");
		let create = Sandbox::new_tree(&tree, TreeBranch::existing("pointer"));
		assert_eq!(sandbox.apply(&folder, create), Ok(Done::Quietly));
		// nothing changed since
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Add worktree tree"))));
		assert_eq!(sandbox.trees_and_branches(&folder), left);
	}

	#[test]
	fn at_stake_test_file_with_other_line_ends_is_named_only_where_git_would_not_write_them() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed(
			"line ends",
			&[(".gitattributes", b"0:one eol=crlf\ntwo eol=crlf\n"), ("0:one", b"1\n2\n"), ("two", b"1\n")],
		);
		sandbox.git(&folder, &["branch", "other"]);
		let tree = sandbox.added_tree(&folder, "tree", &["worktree", "add", "--quiet"], "other");
		assert_eq!(fs::read(tree.join("two")).expect("checked out"), b"1\r\n");
		assert_eq!(sandbox.at_stake(&folder, &tree), Ok(AtStake::default()));
		// one line end is not as git writes it, and that is in no commit
		fs::write(tree.join("0:one"), b"1\r\n2\n").expect("written");
		assert_eq!(sandbox.text(&tree, &["status", "--porcelain"]), "");
		let shown = AtStake { hidden: vec![PathBuf::from("0:one")], ..AtStake::default() };
		assert_eq!(sandbox.at_stake(&folder, &tree), Ok(shown));
	}

	#[test]
	fn at_stake_test_change_that_the_other_way_to_rebase_put_aside_is_named() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("put aside");
		let tree = sandbox.added_tree(&folder, "tree", &["worktree", "add", "--quiet", "-b", "topic"], "main");
		sandbox.commit(&tree, "file", "3\n");
		sandbox.commit(&tree, "second", "1\n");
		fs::write(tree.join("second"), b"nowhere else\n").expect("written");
		let rebase = ["rebase", "--apply", "--autostash", "other"];
		let rebase = sandbox.run(Invocation::git(Effect::Writes, &tree, &rebase));
		assert!(!rebase.succeeded(), "the two sides are in conflict");
		let aside = fs::read_to_string(folder.join(".git/worktrees/tree/rebase-apply/autostash"));
		let aside = String::from(aside.expect("the change is put aside").trim_end());
		let shown = sandbox.at_stake(&folder, &tree).expect("readable");
		assert!(shown.commits.iter().any(|commit| commit.hash == aside), "{shown:?}");
	}

	#[test]
	fn put_worktree_back_test_files_that_git_could_not_delete_are_named_and_the_undo_waits() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_parts("left");
		let tree = sandbox.added_tree(&folder, "tree", &["worktree", "add", "--quiet"], "other");
		let closed = tree.join("in");
		fs::set_permissions(&closed, Permissions::from_mode(0o555)).expect("closed");
		let removed = sandbox.apply(&folder, Sandbox::removal(&tree, &AtStake::default()));
		fs::set_permissions(&closed, Permissions::from_mode(0o755)).expect("open again");
		assert!(matches!(removed, Err(Failure::Refused(_))), "{removed:?}");
		for _ in 0..2 {
			assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Err(Failure::LeftInTheWay(tree.clone())));
			assert!(closed.join("file").exists());
		}
		assert_eq!(sandbox.undoable(&folder), Ok(Some(String::from("Remove worktree tree"))));
	}

	#[test]
	fn at_stake_test_words_in_the_place_of_what_a_rebase_put_aside_are_never_read_as_an_option() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("planted words");
		sandbox.git(&folder, &["update-ref", "refs/elsewhere/kept", "other"]);
		sandbox.git(&folder, &["branch", "--quiet", "-D", "other"]);
		let tree = sandbox.added_tree(&folder, "tree", &["worktree", "add", "--quiet", "-b", "topic"], "main");
		let rebase = folder.join(".git/worktrees/tree/rebase-merge");
		fs::create_dir(&rebase).expect("a folder");
		let expected = AtStake { is_in_progress: true, ..AtStake::default() };
		// each of these would have git list the commit that only the reference elsewhere holds
		for words in ["--all\n", "refs/elsewhere/kept\n", "\n--all\n"] {
			fs::write(rebase.join("autostash"), words).expect("written");
			assert_eq!(sandbox.at_stake(&folder, &tree), Ok(expected.clone()), "{words:?}");
		}
	}

	#[test]
	fn create_worktree_test_undo_leaves_the_settings_that_stood_there_before_the_branch() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("settings before");
		sandbox.git(&folder, &["config", "branch.topic.description", "mine"]);
		let start = sandbox.trees_and_branches(&folder);
		let tree = sandbox.root().join("tree");
		let create = Sandbox::new_tree(&tree, TreeBranch::new("topic", "refs/heads/other", false));
		assert_eq!(sandbox.apply(&folder, create), Ok(Done::Quietly));
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Add worktree tree"))));
		assert!(Sandbox::is_gone(&tree));
		assert_eq!(sandbox.trees_and_branches(&folder), start);
	}

	#[test]
	fn create_worktree_test_failure_leaves_the_settings_that_stood_there_before_the_branch() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("settings halfway");
		sandbox.git(&folder, &["config", "branch.topic.description", "mine"]);
		let start = sandbox.trees_and_branches(&folder);
		// a file where git keeps what belongs to a working tree makes it fail once it has made the branch
		fs::write(folder.join(".git/worktrees"), b"").expect("written");
		let tree = sandbox.root().join("tree");
		let create = Sandbox::new_tree(&tree, TreeBranch::new("topic", "refs/heads/other", false));
		let created = sandbox.apply(&folder, create);
		assert!(matches!(created, Err(Failure::Refused(_))), "{created:?}");
		fs::remove_file(folder.join(".git/worktrees")).expect("the test's own file");
		assert_eq!(sandbox.trees_and_branches(&folder), start);
	}

	#[test]
	fn create_worktree_test_undo_deletes_no_branch_that_got_a_commit_while_its_folder_was_removed() {
		// somebody commits in the working tree after the undo looked at it, which a large one gives time for
		let sandbox = Sandbox::with_program(
			"case \" $* \" in *' worktree remove '*) [ -e ../armed ] && rm ../armed && git -C ../tree commit --quiet --allow-empty --message=new;; esac\nexec git \"$@\"",
		);
		let folder = sandbox.with_other_branch("commit on the way");
		let tree = sandbox.root().join("tree");
		let create = Sandbox::new_tree(&tree, TreeBranch::new("topic", "refs/heads/other", false));
		assert_eq!(sandbox.apply(&folder, create), Ok(Done::Quietly));
		fs::write(sandbox.root().join("armed"), b"").expect("written");
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert!(!sandbox.root().join("armed").exists());
		assert_eq!(
			sandbox.text(&folder, &["for-each-ref", "--format=%(subject)", "refs/heads/topic"]),
			"new",
			"{undone:?}"
		);
	}

	#[test]
	fn create_worktree_test_undo_that_stopped_after_the_deletion_gives_the_settings_back_when_asked_again() {
		let sandbox = Sandbox::with_program(
			"case \" $* \" in *' config --local --add '*) [ -e ../armed ] && rm ../armed && exit 1;; esac\nexec git \"$@\"",
		);
		let folder = sandbox.with_other_branch("stopped");
		sandbox.git(&folder, &["config", "branch.topic.description", "mine"]);
		let start = sandbox.trees_and_branches(&folder);
		let tree = sandbox.root().join("tree");
		let create = Sandbox::new_tree(&tree, TreeBranch::new("topic", "refs/heads/other", false));
		assert_eq!(sandbox.apply(&folder, create), Ok(Done::Quietly));
		fs::write(sandbox.root().join("armed"), b"").expect("written");
		let first = sandbox.apply(&folder, Action::Undo(None));
		assert!(matches!(first, Err(Failure::Refused(_))), "{first:?}");
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Add worktree tree"))));
		assert_eq!(sandbox.trees_and_branches(&folder), start);
	}

	#[test]
	fn create_worktree_test_undo_that_met_a_new_commit_says_so_and_blocks_no_older_action() {
		let sandbox = Sandbox::with_program(
			"case \" $* \" in *' worktree remove '*) git -C ../tree commit --quiet --allow-empty --message=new;; esac\nexec git \"$@\"",
		);
		let folder = sandbox.with_other_branch("commit on the way");
		let tree = sandbox.root().join("tree");
		let create = Sandbox::new_tree(&tree, TreeBranch::new("topic", "refs/heads/other", false));
		assert_eq!(sandbox.apply(&folder, create), Ok(Done::Quietly));
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Err(Failure::UndoStale(String::from("Add worktree tree"))));
		assert_eq!(sandbox.undoable(&folder), Ok(None));
	}

	#[test]
	fn remove_worktree_test_message_that_was_typed_there_comes_back_with_the_undo() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("typed");
		let tree = sandbox.linked_tree(&folder, "tree", "other");
		let there = || {
			let opened = Repository::open(&tree, Arc::clone(sandbox.runner()), &[]);
			smol::block_on(opened).expect("opens")
		};
		let mine = Sandbox::draft("half an idea", "and why");
		let nothing = Sandbox::draft("", "");
		there().draft().keep(&nothing, &mine).expect("written");
		let agreed = sandbox.at_stake(&folder, &tree).expect("read");
		assert_eq!(agreed, AtStake::default());
		let removed = sandbox.apply(&folder, Sandbox::removal(&tree, &agreed));
		assert!(matches!(removed, Ok(Done::Deleted(_))), "{removed:?}");
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(undone, Ok(Done::Undone(String::from("Remove worktree tree"))));
		assert_eq!(there().draft().read(), mine);
	}

	#[test]
	fn create_worktree_test_one_that_i_removed_in_a_terminal_counts_as_undone_also_with_its_branch_here() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("removed");
		let tree = sandbox.root().join("tree");
		let new = Sandbox::new_tree(&tree, TreeBranch::Existing("other".into()));
		assert_eq!(sandbox.apply(&folder, new), Ok(Done::Quietly));
		sandbox.tree_git(&folder, &["worktree", "remove"], &tree);
		sandbox.git(&folder, &["checkout", "--quiet", "other"]);
		let start = (sandbox.trees_and_branches(&folder), sandbox.snapshot(&folder));
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Add worktree tree"))));
		assert_eq!((sandbox.trees_and_branches(&folder), sandbox.snapshot(&folder)), start);
	}

	#[test]
	fn create_worktree_test_undo_leaves_one_alone_where_a_message_was_typed_since() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("typed");
		let tree = sandbox.root().join("tree");
		let new = Sandbox::new_tree(&tree, TreeBranch::Existing("other".into()));
		assert_eq!(sandbox.apply(&folder, new), Ok(Done::Quietly));
		let there = || {
			let opened = Repository::open(&tree, Arc::clone(sandbox.runner()), &[]);
			smol::block_on(opened).expect("opens")
		};
		let mine = Sandbox::draft("half an idea", "");
		let nothing = Sandbox::draft("", "");
		there().draft().keep(&nothing, &mine).expect("written");
		let title = String::from("Add worktree tree");
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Err(Failure::UndoStale(title)));
		assert_eq!(there().draft().read(), mine);
	}
}
