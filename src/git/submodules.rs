use {
	super::{
		Allowed, Done, FetchFrom, Field, GitError, Head, IndexEntry, IndexPath, NamedProgram, PushTo, Repository,
		Unreadable, Warnings,
	},
	crate::{
		command::{Effect, Invocation},
		undo::{Entry, JournalError, Kind, Own, State},
	},
	smol::{fs, future},
	std::{
		collections::BTreeSet,
		ffi::{OsStr, OsString},
		io::ErrorKind,
		os::unix::ffi::{OsStrExt, OsStringExt},
		path::{Path, PathBuf},
		sync::{Arc, Mutex},
	},
};

/// what the folder of a submodule holds, measured against the commit that the repository records for it
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SubmoduleState {
	/// the settings of the repository hold no address for it, and its folder holds no repository
	NotInitialized,
	/// its address is in the settings, and its folder is gone or holds no repository
	MissingFromDisk,
	/// the two sides of a merge record different commits for it, whether or not its folder holds a repository
	InConflict {
		is_cloned: bool,
	},
	AtRecordedCommit,
	/// with the commit that is checked out there, which is none before the first commit of the submodule
	AtAnotherCommit(Option<String>),
	/// files in it are changed, staged or not tracked, at whatever commit is checked out there
	WithLocalChanges(Option<String>),
	/// nothing could look inside, for the reason given, such as programs that its own config names and that
	/// nobody allowed
	CanNotBeRead(GitError),
}

/// a repository inside the repository, of which the index records one commit
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Submodule {
	/// its folder from the top of the repository, which is also where it opens as a repository of its own
	pub path: PathBuf,
	/// the name that `.gitmodules` gives it, and none where that file has no name for the folder or several
	pub name: Option<OsString>,
	/// the address that git clones it from: the one in the settings of the repository once it is initialized,
	/// and until then the one that `.gitmodules` gives, which anybody can have written
	pub address: Option<OsString>,
	/// the commit that the index records for it, and none while it is in conflict
	pub recorded: Option<String>,
	pub state: SubmoduleState,
}

impl Submodule {
	/// a submodule as the index, `.gitmodules` and the settings have it, before anybody looked into its folder
	fn recorded(link: IndexPath, mappings: &[Mapping], settings: &[u8]) -> Self {
		// git knows a folder by one name, and two names for one folder are nobody's to choose from
		let mut named = mappings.iter().filter(|mapping| mapping.path.as_deref() == Some(&link.path[..]));
		let mapping = match (named.next(), named.next()) {
			(Some(only), None) => Some(only),
			_ => None,
		};
		// where a setting is there more than once, git goes by the last
		let key = mapping.map(|mapping| [b"submodule.", &mapping.name[..], b".url"].concat());
		let initialized = key.and_then(|key| {
			let named = Repository::each_setting(settings).filter(|(name, _)| *name == &key[..]);
			named.map(|(_, address)| address).last()
		});
		// the sides of a conflict are entries of their own, each above the stage of a settled path
		let recorded = match &link.entries[..] {
			[only] if only.stage == 0 => Some(only.blob.clone()),
			_ => None,
		};
		let state = match (&recorded, initialized) {
			(None, _) => SubmoduleState::InConflict { is_cloned: false },
			(Some(_), Some(_)) => SubmoduleState::MissingFromDisk,
			(Some(_), None) => SubmoduleState::NotInitialized,
		};
		let address = initialized.or(mapping.and_then(|mapping| mapping.address.as_deref()));
		Self {
			path: PathBuf::from(OsString::from_vec(link.path)),
			name: mapping.map(|mapping| OsString::from_vec(mapping.name.clone())),
			address: address.map(|address| OsString::from_vec(address.to_vec())),
			recorded,
			state,
		}
	}
}

/// what `.gitmodules` says about one name, a file that travels with the repository and that anybody can have
/// written
#[derive(Clone, Debug, PartialEq, Eq)]
struct Mapping {
	name: Vec<u8>,
	path: Option<Vec<u8>>,
	address: Option<Vec<u8>>,
}

impl Mapping {
	/// the file alone, without what it includes, which is how git reads it
	const LIST: [&'static str; 4] = ["config", "--file=.gitmodules", "--null", "--list"];
	/// the file as the index has it, which is what git reads where the file is not on disk
	const STAGED: [&'static str; 4] = ["config", "--blob=:.gitmodules", "--null", "--list"];

	/// reads what the options above print: each setting as its name, a line feed and its value
	fn parse(listed: &[u8]) -> Vec<Self> {
		let mut mappings = Vec::<Self>::new();
		for setting in listed.split(|byte| *byte == 0) {
			let (key, value) = Field::split_once(setting, b"\n").unwrap_or((setting, b""));
			let parts = key.strip_prefix(b"submodule.").and_then(Field::split_setting);
			let Some((name, variable)) = parts else {
				continue;
			};
			// git passes over a name that would lead out of the folder in which it keeps submodules
			let leads_out = name.split(|byte| b"/\\".contains(byte)).any(|part| part == b"..");
			if name.is_empty() || leads_out {
				continue;
			}
			let position = mappings.iter().position(|mapping| mapping.name == name);
			let position = position.unwrap_or_else(|| {
				mappings.push(Self { name: name.to_vec(), path: None, address: None });
				mappings.len() - 1
			});
			// git takes a value with a dash in front for an option and passes over it
			if value.starts_with(b"-") {
				continue;
			}
			// where a name says something twice, git goes by the last
			let said = match variable {
				b"path" => &mut mappings[position].path,
				b"url" => &mut mappings[position].address,
				_ => continue,
			};
			*said = Some(value.to_vec());
		}
		mappings
	}
}

impl Repository {
	/// every submodule that the index records, with what its folder holds
	pub async fn submodules(&self) -> Result<Vec<Submodule>, GitError> {
		let mut submodules = self.recorded_submodules().await?;
		for submodule in &mut submodules {
			let Some(recorded) = &submodule.recorded else {
				let inside = self.inside(&submodule.path).await;
				let is_cloned = !matches!(inside, Ok(None) | Err(GitError::WorkingTreeElsewhere));
				submodule.state = SubmoduleState::InConflict { is_cloned };
				continue;
			};
			// one submodule that can't be looked into is no reason to show none of them
			match self.state_inside(&submodule.path, recorded).await {
				Ok(Some(state)) => submodule.state = state,
				Ok(None) => {}
				Err(reason) => submodule.state = SubmoduleState::CanNotBeRead(reason),
			}
		}
		Ok(submodules)
	}

	/// the submodules of a repository that names some, and none of any other, which the disk alone tells so that
	/// most repositories cost no command
	pub async fn named_submodules(&self) -> Result<Vec<Submodule>, GitError> {
		match fs::symlink_metadata(self.folder.join(".gitmodules")).await {
			Err(error) if error.kind() == ErrorKind::NotFound => Ok(Vec::new()),
			_ => self.submodules().await,
		}
	}

	/// writes the address of a submodule into the settings of the repository, which is what git calls
	/// initializing it, and clones nothing
	pub(super) async fn initialize_submodule(&self, path: &Path) -> Result<Done, GitError> {
		let (_, name) = self.submodule_to_change(path).await?;
		let options = ["submodule", "--quiet", "init"];
		let init = Invocation::git(Effect::Writes, &self.folder, &options).paths([path]);
		let title = format!("Initialize submodule {}", path.display());
		let section = [b"submodule.", name.as_bytes()].concat();
		let before = Self::settings_of(&section, &self.own_settings().await?);
		let state = State::SubmoduleSettings { name: name.as_bytes().to_vec(), settings: before.clone() };
		let init = async {
			self.succeed(init).await?;
			// git joins an address that begins with dots with the one of the remote, and only what it made of the
			// two says whether that starts a program
			let checked = self.check_programs().await;
			if checked.is_err() {
				let now = Self::settings_of(&section, &self.own_settings().await?);
				self.put_section_back(&section, &now, &before).await?;
			}
			checked
		};
		let entry = self.change(Kind::Initialized, title, state, init);
		Ok(entry.await?.map_or(Done::Quietly, Done::Initialized))
	}

	/// checks out the commit that the repository records for a submodule, after cloning it where its folder holds
	/// nothing yet
	pub(super) async fn update_submodule(&self, path: &Path) -> Result<Done, GitError> {
		let (submodule, name) = self.submodule_to_change(path).await?;
		let Some(recorded) = &submodule.recorded else {
			return Err(GitError::SubmoduleInConflict);
		};
		// a slash at the end names the same folder, and the undo journal takes a path only as the index has it
		let path = &submodule.path;
		match self.inside(path).await? {
			Some(inside) => self.check_out_recorded(path, &inside, recorded).await,
			None => self.clone_submodule(path, &name).await,
		}
	}

	/// what is checked out in the folder of a submodule, in the form the undo journal compares
	pub(super) async fn submodule_checkout(&self, path: &[u8]) -> Result<State, GitError> {
		let inside = match self.inside(Path::new(OsStr::from_bytes(path))).await {
			// a folder that became a link, or whose repository git no longer finds, has nothing of this submodule
			// checked out
			Err(GitError::WorkingTreeElsewhere | GitError::Refused(_)) => None,
			inside => inside?,
		};
		let checkout = match inside {
			Some(inside) => Some(Box::new(inside.checked_out().await?)),
			None => None,
		};
		Ok(State::Submodule { path: path.to_vec(), checkout })
	}

	/// what the repository's own settings say about a submodule, in the form the undo journal compares
	pub(super) async fn submodule_settings(&self, name: &[u8]) -> Result<State, GitError> {
		let section = [b"submodule.", name].concat();
		Ok(State::SubmoduleSettings {
			name: name.to_vec(),
			settings: Self::settings_of(&section, &self.own_settings().await?),
		})
	}

	/// takes back the initializing of a submodule: its settings are made exactly what they were, also the one
	/// that tells git to pass it over, which initializing turns around
	pub(super) async fn put_submodule_settings_back(
		&self,
		entry: &Entry,
		after: &State,
		now: &State,
	) -> Result<Done, GitError> {
		let State::SubmoduleSettings { name, settings: before } = &entry.before else {
			return Err(GitError::Journal(JournalError::Damaged));
		};
		let State::SubmoduleSettings { settings: left, .. } = now else {
			return Err(GitError::Journal(JournalError::Damaged));
		};
		// a setting that was changed since would go without a trace
		// an undo that stopped halfway left the first of the old settings, and goes on from there
		let begun = entry.own == Some(Own::Undoing) && before.starts_with(left);
		if now != after && !begun {
			return Err(GitError::UndoStale(entry.title.clone()));
		}
		let section = [b"submodule.", &name[..]].concat();
		self.undo_section(entry, after, &section, left, before).await
	}

	/// takes back the update of a submodule: what was checked out in its folder before is checked out again
	pub(super) async fn put_submodule_back(&self, entry: &Entry, after: &State) -> Result<Done, GitError> {
		let stale = || GitError::UndoStale(entry.title.clone());
		let State::Submodule { path, checkout: Some(before) } = &entry.before else {
			return Err(GitError::Journal(JournalError::Damaged));
		};
		let State::Head { branch, commit, index, .. } = &**before else {
			return Err(GitError::Journal(JournalError::Damaged));
		};
		// a folder that is gone, became a link or lost its repository is not what the update left, and an entry
		// that can never be undone must not stand in the way of the ones before it
		let inside = match self.inside(Path::new(OsStr::from_bytes(path))).await {
			Ok(Some(inside)) => inside,
			Ok(None) | Err(GitError::WorkingTreeElsewhere | GitError::Refused(_)) => {
				return Err(stale());
			}
			Err(unreadable) => return Err(unreadable),
		};
		let _alone = inside.alone().await?;
		// read while nothing else can change the submodule: a commit that was made there since, or something
		// that was staged, would be left behind or carried off
		let State::Submodule { checkout: Some(left), .. } = after else {
			return Err(stale());
		};
		if self.submodule_checkout(path).await? != *after {
			return Err(stale());
		}
		if inside.concludes_something().await? {
			return Err(GitError::OperationInProgress);
		}
		// nothing in the submodule holds them, so its git can have cleaned them up, and then there is no way back
		if !inside.holds(commit.iter().chain(index)).await? {
			return Err(stale());
		}
		let way = if before.has_the_checkout_of(left) {
			// git had stopped after it moved the files and before it moved what is checked out
			None
		} else {
			let back = inside.way_back(branch, commit).await?.ok_or_else(stale)?;
			let goes_to = inside.tree_or_none(commit).await?;
			// the way back writes files like the way there
			inside.overlooks_nothing(&inside.leaves_from().await?, &goes_to).await?;
			Some((back, goes_to))
		};
		inside.go_back(entry, before, left, way, async { Ok(()) }).await?;
		self.journal().retire(entry.id)?;
		Ok(Done::Undone(entry.title.clone()))
	}

	/// the submodules as the index, `.gitmodules` and the settings have them
	async fn recorded_submodules(&self) -> Result<Vec<Submodule>, GitError> {
		let read = |options: &[&'static str]| {
			let asked = Invocation::git(Effect::Reads, &self.folder, options);
			Self::read(&self.runner, asked, Warnings::SpoilTheAnswer)
		};
		let (index, settings) = future::zip(read(&IndexPath::LIST), self.own_settings()).await;
		let (index, settings) = (index?, settings?);
		let paths = IndexPath::parse(&index).ok_or(GitError::Unreadable(Unreadable::Index))?;
		let is_staged = paths.iter().any(|path| path.path == b".gitmodules");
		// a link in the place of the file would have git read, and the activity log keep, a file from anywhere
		let mappings = match fs::symlink_metadata(self.folder.join(".gitmodules")).await {
			Ok(file) if file.is_file() => read(&Mapping::LIST).await?,
			Err(error) if error.kind() == ErrorKind::NotFound && is_staged => read(&Mapping::STAGED).await?,
			_ => Vec::new(),
		};
		let mappings = Mapping::parse(&mappings);
		let links = paths.into_iter().filter(|path| {
			let mut modes = path.entries.iter().map(|entry| entry.mode.as_str());
			modes.any(|mode| mode == IndexEntry::SUBMODULE)
		});
		Ok(links.map(|link| Submodule::recorded(link, &mappings, &settings)).collect())
	}

	/// what the repository in the folder of a submodule holds, and nothing where the folder holds none
	async fn state_inside(&self, path: &Path, recorded: &str) -> Result<Option<SubmoduleState>, GitError> {
		let Some(inside) = self.inside(path).await? else {
			return Ok(None);
		};
		let status = inside.status().await?;
		let commit = match status.head {
			Head::Unborn { .. } => None,
			Head::Branch { commit, .. } | Head::Detached { commit } => Some(commit),
		};
		Ok(Some(if !status.files.is_empty() {
			SubmoduleState::WithLocalChanges(commit)
		} else if commit.as_deref() == Some(recorded) {
			SubmoduleState::AtRecordedCommit
		} else {
			SubmoduleState::AtAnotherCommit(commit)
		}))
	}

	/// the repository in the folder of a submodule, and none where the folder holds none
	/// it is opened like any other repository, so nothing looks into it before the programs that its own config
	/// names were allowed
	pub(super) async fn inside(&self, path: &Path) -> Result<Option<Self>, GitError> {
		// a link on the way would lead to a repository that the index says nothing about
		let mut folder = self.folder.clone();
		for part in path.components() {
			folder.push(part);
			match fs::symlink_metadata(&folder).await {
				Ok(metadata) if metadata.is_symlink() => {
					return Err(GitError::WorkingTreeElsewhere);
				}
				_ => {}
			}
		}
		match fs::symlink_metadata(folder.join(".git")).await {
			Ok(_) => {}
			// a file where the folder was holds no repository either
			Err(error) if [ErrorKind::NotFound, ErrorKind::NotADirectory].contains(&error.kind()) => {
				return Ok(None);
			}
			Err(error) => return Err(GitError::unreadable(error)),
		}
		let runner = Arc::clone(&self.runner);
		let inside = Box::pin(Self::open(&folder, runner, &self.allowed())).await?;
		// where the folder holds no repository of its own, git finds the one around it, and a file in the folder can
		// name that one too, or another working tree of it, whose lock a running change holds already
		let (own, around) = (inside.shared_directory().await?, self.shared_directory().await?);
		let is_around = Self::is_one_folder(&own, &around).await?;
		if !is_around && Self::is_one_folder(&inside.folder, &folder).await? {
			Ok(Some(inside))
		} else {
			Err(GitError::WorkingTreeElsewhere)
		}
	}

	/// what each commit on the input changes, where a merge shows what it has from none of its sides, which is how
	/// a push finds the submodules that it looks into
	/// my own settings can add signature checks to the output, show a moved file as one change, or pass over
	/// submodules
	const CHANGED_BY: [&'static str; 10] = [
		"log",
		"--format=",
		"--raw",
		"-z",
		"--cc",
		"--no-renames",
		"--no-abbrev",
		"--ignore-submodules=none",
		"--no-show-signature",
		"--stdin",
	];

	/// asks about the programs that the config of a submodule names, for a push that has git work inside every
	/// submodule that a commit on its way changes, whether or not the index still has it
	/// where no commit changes one, git looks into none, and nothing is opened
	pub(super) async fn check_programs_of_submodules(&self, sends: &[u8], push: &PushTo) -> Result<(), GitError> {
		// on its way is what no branch of the remote has here, and every tag where the tags go along
		let tags: &[u8] = if push.tags { b"\n--tags" } else { b"" };
		let remote = push.place.remote.as_bytes();
		let unsent = [sends, tags, b"\n--not\n--remotes=", remote, b"\n"].concat();
		let changed = Invocation::git(Effect::Reads, &self.folder, &Self::CHANGED_BY).input(unsent);
		// git goes on after a warning where it looks at these commits itself
		let changed = Self::read(&self.runner, changed, Warnings::AreBesideThePoint).await?;
		// git answers with a line of modes and hashes and then the name, each ended by a zero byte
		let mut parts = changed.split(|byte| *byte == 0);
		let mut submodules = BTreeSet::new();
		while let (Some(sides), Some(path)) = (parts.next(), parts.next()) {
			// a colon and a mode stand in front for every parent, of which a merge has several, and the mode
			// after them is the one of the commit itself
			let parents = sides.iter().take_while(|byte| **byte == b':').count();
			let mut modes = sides[parents..].split(|byte| *byte == b' ');
			let mode = modes.nth(parents).filter(|_| parents > 0);
			let mode = mode.ok_or(GitError::Unreadable(Unreadable::Diff))?;
			if mode == IndexEntry::SUBMODULE.as_bytes() {
				submodules.insert(PathBuf::from(OsStr::from_bytes(path)));
			}
		}
		if submodules.is_empty() {
			return Ok(());
		}
		for path in &submodules {
			self.inside(path).await?;
		}
		// git goes by the name that the commit has for the submodule, which is another folder once it moved, so
		// the ones in the index are asked about as well
		// the push may have nothing to do with one of those, so one that can't be opened is passed over
		for submodule in self.recorded_submodules().await? {
			if let Err(GitError::NamesPrograms(asked)) = self.inside(&submodule.path).await {
				return Err(GitError::NamesPrograms(asked));
			}
		}
		Ok(())
	}

	/// whether two paths lead to the same folder, which this disk can know in more than one spelling
	async fn is_one_folder(one: &Path, other: &Path) -> Result<bool, GitError> {
		let real = future::try_zip(fs::canonicalize(one), fs::canonicalize(other)).await;
		real.map(|(one, other)| one == other).map_err(GitError::unreadable)
	}

	/// the submodule in a folder, with its name, for an action that has git use its name, its folder and the
	/// address it would clone from, all of which come from files that anybody can have written
	async fn submodule_to_change(&self, path: &Path) -> Result<(Submodule, OsString), GitError> {
		let mut recorded = self.recorded_submodules().await?.into_iter();
		let submodule = recorded.find(|submodule| submodule.path == path).ok_or(GitError::NoSuchSubmodule)?;
		let (Some(name), Some(address)) = (submodule.name.clone(), &submodule.address) else {
			return Err(GitError::SubmoduleNotNamed);
		};
		// initializing makes a setting of the address, and a setting that has git start a program needs my
		// permission for exactly that program, before it stands in the config as much as afterwards
		let setting = [b"submodule.", name.as_bytes(), b".url"].concat();
		let setting = NamedProgram::new(&setting, address.as_bytes());
		if NamedProgram::runs_a_program(&setting.setting, &setting.program) && !self.allowed_here().contains(&setting) {
			// the question is about every program at once, and what the config names is told by asking as if
			// nothing were allowed yet
			let unasked = Self { allowed: Arc::default(), ..self.clone() };
			let mut programs = match unasked.check_programs().await {
				Err(GitError::NamesPrograms(asked)) => asked.programs,
				checked => checked.map(|()| Vec::new())?,
			};
			programs.push(setting);
			return Err(GitError::NamesPrograms(Allowed { folder: self.folder.clone(), programs }));
		}
		Ok((submodule, name))
	}

	/// moves the repository in the folder of a submodule to the commit that is recorded for it, where git carries
	/// changed files along and refuses where one of them is in the way
	async fn check_out_recorded(&self, path: &Path, inside: &Self, recorded: &str) -> Result<Done, GitError> {
		// the submodule can be open as a repository of its own, where a change takes the same lock
		let _alone = inside.alone().await?;
		let commit = inside.commit_id().await?;
		if commit.as_deref() == Some(recorded) {
			return Ok(Done::Quietly);
		}
		if inside.concludes_something().await? {
			return Err(GitError::OperationInProgress);
		}
		// the repository's own fetch leaves submodules out, so the commit is fetched when it is asked for
		let wanted = String::from(recorded);
		if !inside.holds(std::iter::once(&wanted)).await? {
			let fetched = inside.fetch(&FetchFrom::default()).await;
			if !inside.holds(std::iter::once(&wanted)).await? {
				// one remote that is out of reach says nothing about the one that is asked below
				if fetched.as_ref().is_err_and(|error| !error.is_from_git()) {
					return fetched;
				}
				// a commit that no branch of the remote holds, such as the one of a pull request, is asked for
				// by its hash, which is the second step of git's own update
				let alone = Invocation::git(Effect::Writes, &inside.folder, &Self::FETCH)
					.operand(self.default_remote(path).await?)?
					.operand(recorded)?;
				match inside.succeed(alone).await {
					Err(refusal) if refusal.is_from_git() => {
						fetched?;
						return Err(GitError::RecordedCommitMissing);
					}
					asked => asked?,
				};
			}
		}
		// git's own update would check out over a file that the submodule ignores
		let options = ["switch", "--quiet", "--detach", "--no-overwrite-ignore"];
		// a branch can be named like the hash, and git would take the word for the branch
		let switch = Invocation::git(Effect::Writes, &inside.folder, &options).operand(Self::as_commit(recorded))?;
		// this keeps no copies of what git would write over without a word, so it goes nowhere over such a file
		inside.overlooks_nothing(&inside.leaves_from().await?, recorded).await?;
		let title = format!("Update submodule {}", path.display());
		let before = self.submodule_checkout(path.as_os_str().as_bytes()).await?;
		if let State::Submodule { checkout: Some(checkout), .. } = &before {
			inside.keep_for_another(title.clone(), checkout).await?;
		}
		let entry = self.change(Kind::Updated, title, before, inside.move_files(switch));
		Ok(entry.await?.map_or(Done::Quietly, Done::Updated))
	}

	/// the remote that git itself asks for a commit of a submodule
	async fn default_remote(&self, path: &Path) -> Result<OsString, GitError> {
		let options = ["submodule--helper", "get-default-remote"];
		let asked = Invocation::git(Effect::Reads, &self.folder, &options).paths([path]);
		match Self::read(&self.runner, asked, Warnings::SpoilTheAnswer).await {
			Ok(remote) => {
				let remote = remote.strip_suffix(b"\n").unwrap_or(&remote);
				Ok(OsString::from_vec(remote.to_vec()))
			}
			// a git from before it could be asked goes by this name
			Err(GitError::Refused(_)) => Ok(OsString::from("origin")),
			Err(unreadable) => Err(unreadable),
		}
	}

	/// has git clone a submodule into its folder, or bring back the files of one that it cloned before
	/// this is not undone, because taking it back would delete a folder
	async fn clone_submodule(&self, path: &Path, name: &OsStr) -> Result<Done, GitError> {
		// git checks out over a file that the repository it kept of the submodule ignores
		let folder = self.folder.join(path);
		let standing = smol::unblock(move || match std::fs::read_dir(folder) {
			Ok(mut inside) => inside.next().transpose(),
			Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
			Err(error) => Err(error),
		});
		match standing.await {
			Ok(None) => {}
			Ok(Some(standing)) => {
				return Err(GitError::UntrackedInTheWay(path.join(standing.file_name())));
			}
			// a file took the place of the folder, or of a folder on the way to it
			Err(error) if error.kind() == ErrorKind::NotADirectory => {
				return Err(GitError::UntrackedInTheWay(path.to_path_buf()));
			}
			Err(error) => return Err(GitError::FileUnreadable(error.kind())),
		}
		self.check_kept(path, name).await?;
		// the commit is checked out whatever the settings say about merging or rebasing instead, which also keeps
		// a command that they name from running
		let options = ["submodule", "--quiet", "update", "--checkout"];
		let update = Invocation::git(Effect::Writes, &self.folder, &options);
		let update = update.as_spelled_in(path.as_os_str());
		self.succeed(update.plain_paths([path])).await?;
		// git passes over a submodule that its settings switch off, and says nothing
		match self.inside(path).await? {
			Some(_) => Ok(Done::Quietly),
			None => Err(GitError::SubmoduleNotInitialized),
		}
	}

	/// refuses where the repository that git kept of a submodule, whose folder is gone, names a program that
	/// bringing the folder back would run and that nobody allowed, or where it still serves another folder with
	/// work in it
	async fn check_kept(&self, path: &Path, name: &OsStr) -> Result<(), GitError> {
		let directory = self.module_directory(name).await?;
		match fs::symlink_metadata(&directory).await {
			Ok(_) => {}
			Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
			Err(error) => return Err(GitError::FileUnreadable(error.kind())),
		}
		// git answers for a repository only while the folder for its files is there, and an empty folder is what
		// its own update makes first
		let top = self.folder.join(path);
		fs::create_dir_all(&top).await.map_err(GitError::unwritable)?;
		self.check_former_folder(&top, &directory).await?;
		// what was allowed for the submodule was allowed for its folder, which is where it opens
		let mut allowed = self.allowed();
		allowed.retain(|allowed| allowed.folder == top);
		for allowed in &mut allowed {
			allowed.folder.clone_from(&directory);
		}
		let kept = Self {
			folder: directory.clone(),
			allowed: Arc::new(Mutex::new(allowed)),
			git_directory: directory,
			..self.clone()
		};
		match kept.check_programs().await {
			Err(GitError::NamesPrograms(asked)) => Err(GitError::NamesPrograms(Allowed { folder: top, ..asked })),
			checked => checked,
		}
	}

	/// refuses where the repository that git kept serves another folder, as after a pull that moved the submodule,
	/// and git would take it from there without a word about changes, or about a commit that is checked out without
	/// a branch and that no remote has
	async fn check_former_folder(&self, top: &Path, directory: &Path) -> Result<(), GitError> {
		let config = directory.join("config");
		let git = |effect: Effect, options: &[&'static str]| {
			Invocation::git(effect, &self.folder, options).option("--file", &config)
		};
		let asked = git(Effect::Reads, &["config", "--null"]).option("--get", "core.worktree");
		let Some(former) = self.optional(asked).await? else {
			return Ok(());
		};
		let former = former.strip_suffix(b"\0").unwrap_or(&former);
		// the empty part at the end asks for a folder, where a file can stand by now
		let former = directory.join(OsStr::from_bytes(former)).join("");
		let former = match fs::metadata(&former).await {
			Ok(_) => fs::canonicalize(&former).await.map_err(GitError::unreadable)?,
			// git answers for the repository only while its folder is there, and names the new one itself later on
			Err(error) if [ErrorKind::NotFound, ErrorKind::NotADirectory].contains(&error.kind()) => {
				let set = git(Effect::Writes, &["config"]).operand("core.worktree")?;
				return self.succeed(set.value(top)).await.map(drop);
			}
			Err(error) => return Err(GitError::unreadable(error)),
		};
		let Ok(path) = former.strip_prefix(&self.folder) else {
			return Ok(());
		};
		let inside = match self.inside(path).await {
			Ok(Some(inside)) => inside,
			// a folder without a repository that git finds has nothing to leave behind
			Ok(None) | Err(GitError::WorkingTreeElsewhere | GitError::Refused(_)) => return Ok(()),
			Err(unreadable) => return Err(unreadable),
		};
		if !Self::is_one_folder(&inside.git_directory, directory).await? {
			return Ok(());
		}
		let status = inside.status().await?;
		let is_held = match &status.head {
			Head::Detached { commit } => inside.is_on_a_remote(commit).await?,
			Head::Branch { .. } | Head::Unborn { .. } => true,
		};
		if is_held && status.files.is_empty() { Ok(()) } else { Err(GitError::WorkInFormerFolder(path.to_path_buf())) }
	}

	/// the folder in which git keeps, or would keep, the repository of a submodule
	async fn module_directory(&self, name: &OsStr) -> Result<PathBuf, GitError> {
		// git itself knows best where that is, and a git from before it could be asked has one place only
		// a name with a dash in front is a name to this command like any other, and a git that refuses one is
		// asked like a git from before
		let asked = Invocation::git(Effect::Reads, &self.folder, &["submodule--helper"]).option("gitdir", name);
		let answer = match Self::read(&self.runner, asked, Warnings::SpoilTheAnswer).await {
			Err(GitError::Refused(_)) => {
				let place = [b"modules/", name.as_bytes()].concat();
				let asked =
					Invocation::git(Effect::Reads, &self.folder, &["rev-parse"]).option("--git-path", OsStr::from_bytes(&place));
				Self::read(&self.runner, asked, Warnings::SpoilTheAnswer).await?
			}
			answer => answer?,
		};
		let answer = answer.strip_suffix(b"\n").unwrap_or(&answer);
		Ok(self.folder.join(OsStr::from_bytes(answer)))
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{Mapping, Submodule, SubmoduleState},
		crate::{
			command::{Effect, Invocation},
			git::{Action, Allowed, Done, FetchFrom, GitError, NamedProgram, PullFrom, Repository},
			sandbox::{Random, Sandbox},
			undo::{Journal, Kind},
		},
		std::{
			ffi::{OsStr, OsString},
			fs::{self, File, TryLockError},
			os::unix::{ffi::OsStrExt, fs::symlink},
			path::{Path, PathBuf},
			sync::Arc,
			time::Duration,
		},
	};

	impl Sandbox {
		/// git refuses to clone a submodule from a folder of this disk unless my settings allow it
		pub(crate) fn allowing_local_clones(self) -> Self {
			fs::write(self.root().join("home/.gitconfig"), "[protocol \"file\"]\n\tallow = always\n").expect("written");
			self
		}

		/// a git command of the test's own whose last words are only known while the test runs
		pub(crate) fn git_with(&self, folder: &Path, options: &[&'static str], words: &[&OsStr]) {
			let outcome = self.run(Invocation::git(Effect::Writes, folder, options).paths(words));
			assert!(outcome.succeeded(), "git {options:?} {words:?} failed: {}", String::from_utf8_lossy(&outcome.errors));
		}

		/// a repository that records a submodule in a folder, cloned into `outer`, where nothing is initialized yet
		/// the submodule comes from `inner origin`, which has a newer commit than the recorded one
		pub(crate) fn with_submodule_in(&self, path: &str) -> PathBuf {
			self.with_submodule_added(&["submodule", "--quiet", "add"], path)
		}

		/// the same with the words that add the submodule, which can give it another name than its folder
		fn with_submodule_added(&self, add: &[&'static str], path: &str) -> PathBuf {
			let inner = self.committed("inner origin", &[("file", b"1\n")]);
			let origin = self.committed("origin", &[("file", b"1\n")]);
			self.git_with(&origin, add, &[OsStr::new("../inner origin"), OsStr::new(path)]);
			self.git(&origin, &["commit", "--quiet", "--message=a submodule"]);
			self.commit(&inner, "file", "2\n");
			self.git_with(self.root(), &["clone", "--quiet"], &[origin.as_os_str(), OsStr::new("outer")]);
			self.root().join("outer")
		}

		/// the same with the submodule cloned and checked out at the recorded commit
		pub(crate) fn with_cloned_submodule(&self, path: &str) -> PathBuf {
			let outer = self.with_submodule_in(path);
			self.git(&outer, &["submodule", "--quiet", "update", "--init"]);
			outer
		}

		fn submodules(&self, folder: &Path) -> Vec<Submodule> {
			smol::block_on(self.open(folder).submodules()).expect("a list of submodules")
		}

		/// the state of the one submodule that a repository has
		fn state(&self, folder: &Path) -> SubmoduleState {
			let mut submodules = self.submodules(folder);
			assert_eq!(submodules.len(), 1, "{submodules:?}");
			submodules.remove(0).state
		}

		fn local_settings(&self, folder: &Path) -> String {
			self.text(folder, &["config", "--local", "--list"])
		}

		/// opens a repository the way the app does, with what was allowed for it and for its submodules
		fn opened_with(&self, folder: &Path, allowed: &[Allowed]) -> Repository {
			smol::block_on(Repository::open(folder, Arc::clone(self.runner()), allowed)).expect("a repository that opens")
		}

		/// has the repository of a submodule run a program whenever git reads or writes its file, and gives back
		/// the file that the program leaves behind when it ran
		fn plant_program(&self, inner: &Path) -> PathBuf {
			let ran = self.root().join("ran");
			let directory = PathBuf::from(self.text(inner, &["rev-parse", "--absolute-git-dir"]));
			let program = format!("touch '{}'; cat", ran.display());
			for setting in ["filter.planted.clean", "filter.planted.smudge"] {
				let set = Invocation::git(Effect::Writes, inner, &["config"]);
				assert!(self.run(set.option(setting, &program)).succeeded());
			}
			fs::write(directory.join("info/attributes"), "file filter=planted\n").expect("written");
			ran
		}

		/// records a commit for a submodule in a folder, the way a pull brings it
		fn record(&self, folder: &Path, path: &[u8], commit: &str) {
			let entry = [format!("160000,{commit},").as_bytes(), path].concat();
			let record = Invocation::git(Effect::Writes, folder, &["update-index", "--add"])
				.option("--cacheinfo", OsStr::from_bytes(&entry));
			let outcome = self.run(record);
			assert!(outcome.succeeded(), "{}", String::from_utf8_lossy(&outcome.errors));
		}

		/// what `.gitmodules` of a repository says from now on
		fn map(folder: &Path, mappings: &[u8]) {
			fs::write(folder.join(".gitmodules"), mappings).expect("written");
		}

		/// the address that `.gitmodules` gives the submodule in `inner` from now on
		fn map_address(folder: &Path, address: &str) {
			let mapping = format!("[submodule \"inner\"]\n\tpath = inner\n\turl = \"{address}\"\n");
			Self::map(folder, mapping.as_bytes());
		}

		/// the address that the settings of a repository give the submodule named `inner`, in place of what they
		/// said or after it
		fn set_address(&self, folder: &Path, how: &'static str, address: &OsStr) {
			let set = Invocation::git(Effect::Writes, folder, &["config", how]);
			let set = set.operand("submodule.inner.url").expect("a name");
			assert!(self.run(set.value(address)).succeeded());
		}

		/// a cloned submodule that stands at the newest commit of its remote, one after the recorded one
		pub(crate) fn with_submodule_ahead(&self) -> (PathBuf, PathBuf) {
			let outer = self.with_cloned_submodule("inner");
			let inner = outer.join("inner");
			self.git(&inner, &["checkout", "--quiet", "--detach", "origin/main"]);
			(outer, inner)
		}

		fn update(&self, outer: &Path) -> Result<Done, GitError> {
			self.apply(outer, Action::UpdateSubmodule(PathBuf::from("inner")))
		}

		/// the number of the newest undo entry of a repository, which is the one a report offers to take back
		fn entry(&self, folder: &Path) -> u64 {
			let directory = self.text(folder, &["rev-parse", "--absolute-git-dir"]);
			let ids = Journal::new(Path::new(&directory)).ids().expect("a journal");
			*ids.first().expect("an entry to undo")
		}
	}

	impl Submodule {
		/// a submodule that is recorded and nothing more
		fn listed(path: &[u8], name: Option<&str>, address: Option<&str>, commit: &str) -> Self {
			Self {
				path: PathBuf::from(OsStr::from_bytes(path)),
				name: name.map(OsString::from),
				address: address.map(OsString::from),
				recorded: Some(String::from(commit)),
				state: SubmoduleState::NotInitialized,
			}
		}
	}

	#[test]
	fn named_submodules_test_repository_without_any_costs_no_command_and_all_of_another_are_listed() {
		let sandbox = Sandbox::new().allowing_local_clones();
		let outer = sandbox.with_cloned_submodule("inner");
		let none = sandbox.open(&outer.join("inner"));
		let before = sandbox.entries().len();
		assert_eq!(smol::block_on(none.named_submodules()), Ok(Vec::new()));
		assert_eq!(sandbox.entries().len(), before);
		assert_eq!(smol::block_on(sandbox.open(&outer).named_submodules()), Ok(sandbox.submodules(&outer)));
	}

	#[test]
	fn submodules_test_every_state_of_a_submodule_is_told_apart() {
		let sandbox = Sandbox::new().allowing_local_clones();
		let outer = sandbox.with_submodule_in("inner");
		let inner = outer.join("inner");
		assert_eq!(sandbox.state(&outer), SubmoduleState::NotInitialized);
		sandbox.git(&outer, &["submodule", "--quiet", "init"]);
		assert_eq!(sandbox.state(&outer), SubmoduleState::MissingFromDisk);
		sandbox.git(&outer, &["submodule", "--quiet", "update"]);
		assert_eq!(sandbox.state(&outer), SubmoduleState::AtRecordedCommit);
		let recorded = sandbox.text(&inner, &["rev-parse", "HEAD"]);
		sandbox.git(&inner, &["checkout", "--quiet", "origin/main"]);
		let tip = sandbox.text(&inner, &["rev-parse", "HEAD"]);
		assert_eq!(sandbox.state(&outer), SubmoduleState::AtAnotherCommit(Some(tip.clone())));
		fs::write(inner.join("file"), "edited\n").expect("written");
		assert_eq!(sandbox.state(&outer), SubmoduleState::WithLocalChanges(Some(tip)));
		sandbox.git(&inner, &["checkout", "--quiet", "--force", "HEAD~1"]);
		assert_eq!(sandbox.state(&outer), SubmoduleState::AtRecordedCommit);
		fs::write(inner.join("not tracked"), "new\n").expect("written");
		assert_eq!(sandbox.state(&outer), SubmoduleState::WithLocalChanges(Some(recorded.clone())));
		fs::remove_file(inner.join("not tracked")).expect("removed");
		fs::write(inner.join("file"), "staged\n").expect("written");
		sandbox.git(&inner, &["add", "--all"]);
		assert_eq!(sandbox.state(&outer), SubmoduleState::WithLocalChanges(Some(recorded)));
		fs::remove_dir_all(&inner).expect("removed");
		assert_eq!(sandbox.state(&outer), SubmoduleState::MissingFromDisk);
	}

	#[test]
	fn initialize_submodule_test_address_reaches_the_settings_and_undo_takes_it_out_again() {
		let sandbox = Sandbox::new().allowing_local_clones();
		let outer = sandbox.with_submodule_in("inner");
		let (settings, start) = (sandbox.local_settings(&outer), sandbox.snapshot(&outer));
		let action = Action::InitializeSubmodule(PathBuf::from("inner"));
		assert_eq!(sandbox.apply(&outer, action.clone()), Ok(Done::Initialized(sandbox.entry(&outer))));
		assert_eq!(sandbox.state(&outer), SubmoduleState::MissingFromDisk);
		let address = sandbox.root().join("inner origin");
		assert_eq!(sandbox.text(&outer, &["config", "--local", "submodule.inner.url"]), address.to_string_lossy());
		assert!(!outer.join("inner/.git").exists(), "nothing is cloned yet");
		// a second time changes nothing and leaves nothing more to undo
		assert_eq!(sandbox.apply(&outer, action), Ok(Done::Quietly));
		assert_eq!(sandbox.apply(&outer, Action::Undo(None)), Ok(Done::Undone(String::from("Initialize submodule inner"))));
		assert_eq!(sandbox.local_settings(&outer), settings);
		assert_eq!(sandbox.snapshot(&outer), start);
		assert_eq!(sandbox.state(&outer), SubmoduleState::NotInitialized);
		assert_eq!(sandbox.apply(&outer, Action::Undo(None)), Ok(Done::NothingToUndo));
		// settings of mine that were there before are there afterwards, with what they said
		// together with the settings of another submodule, whose name begins with the name of this one
		sandbox.git(&outer, &["config", "submodule.inner.more.url", "../kept"]);
		sandbox.git(&outer, &["config", "submodule.inner.active", "false"]);
		sandbox.git(&outer, &["config", "submodule.inner.note", "kept"]);
		let settings = sandbox.local_settings(&outer);
		let action = Action::InitializeSubmodule(PathBuf::from("inner"));
		assert_eq!(sandbox.apply(&outer, action), Ok(Done::Initialized(sandbox.entry(&outer))));
		assert_eq!(sandbox.text(&outer, &["config", "--local", "submodule.inner.active"]), "true");
		assert_eq!(sandbox.apply(&outer, Action::Undo(None)), Ok(Done::Undone(String::from("Initialize submodule inner"))));
		assert_eq!(sandbox.local_settings(&outer), settings);
	}

	#[test]
	fn update_submodule_test_missing_submodule_is_cloned_at_the_recorded_commit_and_not_at_the_newest() {
		let sandbox = Sandbox::new().allowing_local_clones();
		let outer = sandbox.with_submodule_in("inner");
		let update = Action::UpdateSubmodule(PathBuf::from("inner"));
		// git would pass over a submodule that is not initialized and say nothing
		assert_eq!(sandbox.apply(&outer, update.clone()), Err(GitError::SubmoduleNotInitialized));
		assert!(!outer.join("inner/.git").exists());
		let initialize = Action::InitializeSubmodule(PathBuf::from("inner"));
		assert_eq!(sandbox.apply(&outer, initialize), Ok(Done::Initialized(sandbox.entry(&outer))));
		assert_eq!(sandbox.apply(&outer, update), Ok(Done::Quietly));
		assert_eq!(sandbox.state(&outer), SubmoduleState::AtRecordedCommit);
		assert_eq!(fs::read(outer.join("inner/file")).expect("checked out"), b"1\n");
		assert_eq!(
			sandbox.text(&outer.join("inner"), &["rev-parse", "HEAD"]),
			sandbox.text(&outer, &["rev-parse", "HEAD:inner"])
		);
		// a clone that doesn't say how this disk spells accents lists such files as new ones in a terminal
		let spells = ["config", "--local", "core.precomposeUnicode"];
		assert_eq!(sandbox.text(&outer.join("inner"), &spells), "true");
		// the clone is not undone, so the newest thing to undo is still the initializing
		assert_eq!(sandbox.undoable(&outer), Ok(Some(String::from("Initialize submodule inner"))));
	}

	#[test]
	fn update_submodule_test_branch_or_commit_that_was_checked_out_comes_back_with_undo() {
		let sandbox = Sandbox::new().allowing_local_clones();
		let outer = sandbox.with_cloned_submodule("inner");
		let inner = outer.join("inner");
		let recorded = sandbox.text(&inner, &["rev-parse", "HEAD"]);
		// the newer commit of the remote, on a branch of the submodule and then without one
		for checkout in
			[&["checkout", "--quiet", "-b", "work", "origin/main"][..], &["checkout", "--quiet", "--detach", "origin/main"]]
		{
			sandbox.git(&inner, checkout);
			let start = (sandbox.snapshot(&inner), sandbox.snapshot(&outer));
			assert_eq!(sandbox.update(&outer), Ok(Done::Updated(sandbox.entry(&outer))), "{checkout:?}");
			assert_eq!(sandbox.text(&inner, &["rev-parse", "HEAD"]), recorded);
			assert_eq!(sandbox.state(&outer), SubmoduleState::AtRecordedCommit);
			assert_eq!(fs::read(inner.join("file")).expect("readable"), b"1\n");
			assert_eq!(
				sandbox.apply(&outer, Action::Undo(None)),
				Ok(Done::Undone(String::from("Update submodule inner"))),
				"{checkout:?}"
			);
			assert_eq!((sandbox.snapshot(&inner), sandbox.snapshot(&outer)), start, "{checkout:?}");
			assert_eq!(sandbox.apply(&outer, Action::Undo(None)), Ok(Done::NothingToUndo));
		}
	}

	#[test]
	fn update_submodule_test_folder_written_with_a_slash_at_the_end_does_not_damage_the_undo() {
		let sandbox = Sandbox::new().allowing_local_clones();
		let (outer, inner) = sandbox.with_submodule_ahead();
		let start = sandbox.snapshot(&inner);
		assert_eq!(
			sandbox.apply(&outer, Action::UpdateSubmodule(PathBuf::from("inner/"))),
			Ok(Done::Updated(sandbox.entry(&outer)))
		);
		assert_eq!(sandbox.state(&outer), SubmoduleState::AtRecordedCommit);
		assert_eq!(sandbox.apply(&outer, Action::Undo(None)), Ok(Done::Undone(String::from("Update submodule inner"))));
		assert_eq!(sandbox.snapshot(&inner), start);
	}

	#[test]
	fn update_submodule_test_branch_named_like_a_commit_is_not_taken_for_it_on_the_way_there_or_back() {
		let sandbox = Sandbox::new().allowing_local_clones();
		let (outer, inner) = sandbox.with_submodule_ahead();
		let recorded = sandbox.text(&outer, &["rev-parse", "HEAD:inner"]);
		let left = sandbox.text(&inner, &["rev-parse", "HEAD"]);
		// each of the two commits has a branch of its name that stands at the other one
		for (named, at) in [(&recorded, &left), (&left, &recorded)] {
			let branch = format!("refs/heads/{named}");
			sandbox.git_with(&inner, &["update-ref"], &[branch.as_ref(), at.as_ref()]);
		}
		let start = sandbox.snapshot(&inner);
		assert_eq!(sandbox.update(&outer), Ok(Done::Updated(sandbox.entry(&outer))));
		assert_eq!(sandbox.state(&outer), SubmoduleState::AtRecordedCommit);
		assert_eq!(sandbox.apply(&outer, Action::Undo(None)), Ok(Done::Undone(String::from("Update submodule inner"))));
		assert_eq!(sandbox.snapshot(&inner), start);
	}

	#[test]
	fn update_submodule_test_folder_that_was_deleted_comes_back_from_the_repository_git_kept() {
		let sandbox = Sandbox::new().allowing_local_clones();
		let outer = sandbox.with_cloned_submodule("inner");
		let inner = outer.join("inner");
		// on a branch of its own with a commit that the remote doesn't have, which must still be there afterwards
		sandbox.git(&inner, &["checkout", "--quiet", "-b", "work"]);
		sandbox.commit(&inner, "mine", "only here\n");
		let mine = sandbox.text(&inner, &["rev-parse", "HEAD"]);
		let start = sandbox.snapshot(&outer);
		fs::remove_dir_all(&inner).expect("removed");
		assert_eq!(sandbox.state(&outer), SubmoduleState::MissingFromDisk);
		let update = Action::UpdateSubmodule(PathBuf::from("inner"));
		assert_eq!(sandbox.apply(&outer, update), Ok(Done::Quietly));
		assert_eq!(sandbox.state(&outer), SubmoduleState::AtRecordedCommit);
		assert_eq!(fs::read(inner.join("file")).expect("back"), b"1\n");
		assert_eq!(sandbox.text(&inner, &["rev-parse", "refs/heads/work"]), mine);
		assert_eq!(sandbox.snapshot(&outer).index, start.index);
	}

	#[test]
	fn update_submodule_test_program_named_by_the_kept_repository_of_a_deleted_folder_needs_permission() {
		let sandbox = Sandbox::new().allowing_local_clones();
		let outer = sandbox.with_cloned_submodule("inner");
		let inner = outer.join("inner");
		let ran = sandbox.plant_program(&inner);
		fs::remove_dir_all(&inner).expect("removed");
		let update = Action::UpdateSubmodule(PathBuf::from("inner"));
		let refused = smol::block_on(sandbox.opened_with(&outer, &[]).apply(update.clone()));
		let Err(GitError::NamesPrograms(asked)) = refused else { panic!("the program needs permission: {refused:?}") };
		assert!(!ran.exists(), "the program ran before anybody was asked");
		assert_eq!(fs::read_dir(&inner).expect("a folder").count(), 0);
		// the question is about the folder of the submodule, which is where it opens as a repository
		assert_eq!(asked.folder, inner);
		let settings = asked.programs.iter().map(|program| program.setting.as_str());
		assert_eq!(settings.collect::<Vec<_>>(), ["filter.planted.clean", "filter.planted.smudge"]);
		// what was allowed for another folder does not count
		let elsewhere = Allowed { folder: outer.clone(), ..asked.clone() };
		let refused = smol::block_on(sandbox.opened_with(&outer, &[elsewhere]).apply(update.clone()));
		assert!(matches!(refused, Err(GitError::NamesPrograms(_))), "{refused:?}");
		assert!(!ran.exists());
		let allowed = smol::block_on(sandbox.opened_with(&outer, &[asked]).apply(update));
		assert_eq!(allowed, Ok(Done::Quietly));
		assert!(ran.exists(), "what was allowed runs");
		assert_eq!(fs::read(inner.join("file")).expect("back"), b"1\n");
	}

	#[test]
	fn update_submodule_test_commit_without_a_branch_in_a_deleted_folder_stays_in_what_git_kept() {
		let sandbox = Sandbox::new().allowing_local_clones();
		let outer = sandbox.with_cloned_submodule("inner");
		let inner = outer.join("inner");
		sandbox.commit(&inner, "mine", "on no branch\n");
		let mine = sandbox.text(&inner, &["rev-parse", "HEAD"]);
		fs::remove_dir_all(&inner).expect("removed");
		// git brings the folder back at the recorded commit, as its own update does, and this has no undo
		let update = Action::UpdateSubmodule(PathBuf::from("inner"));
		assert_eq!(sandbox.apply(&outer, update), Ok(Done::Quietly));
		assert_eq!(sandbox.state(&outer), SubmoduleState::AtRecordedCommit);
		assert_eq!(sandbox.undoable(&outer), Ok(None));
		// the commit is where git says what was checked out before
		assert_eq!(sandbox.text(&inner, &["rev-parse", "HEAD@{1}"]), mine);
	}

	#[test]
	fn update_submodule_test_changes_that_were_only_staged_in_a_deleted_folder_stay_among_the_objects() {
		let sandbox = Sandbox::new().allowing_local_clones();
		let outer = sandbox.with_cloned_submodule("inner");
		let inner = outer.join("inner");
		fs::write(inner.join("file"), "staged and nowhere else\n").expect("written");
		sandbox.git(&inner, &["add", "--all"]);
		let staged = sandbox.text(&inner, &["rev-parse", ":file"]);
		fs::remove_dir_all(&inner).expect("removed");
		// git starts the index of the repository it kept anew, as its own update does, and this has no undo
		let update = Action::UpdateSubmodule(PathBuf::from("inner"));
		assert_eq!(sandbox.apply(&outer, update), Ok(Done::Quietly));
		assert_eq!(sandbox.state(&outer), SubmoduleState::AtRecordedCommit);
		assert_eq!(fs::read(inner.join("file")).expect("back"), b"1\n");
		let kept = Invocation::git(Effect::Reads, &inner, &["cat-file", "blob"]);
		assert_eq!(sandbox.run(kept.operand(staged).expect("a hash")).output, b"staged and nowhere else\n");
	}

	#[test]
	fn update_submodule_test_files_in_a_folder_without_a_repository_are_not_checked_out_over() {
		let sandbox = Sandbox::new().allowing_local_clones();
		let outer = sandbox.with_cloned_submodule("inner");
		let inner = outer.join("inner");
		// the repository that git keeps ignores the file, so git would write over it without a word
		let directory = PathBuf::from(sandbox.text(&inner, &["rev-parse", "--absolute-git-dir"]));
		fs::write(directory.join("info/exclude"), "file\n").expect("written");
		fs::remove_dir_all(&inner).expect("removed");
		fs::create_dir(&inner).expect("a folder");
		fs::write(inner.join("file"), "nowhere else\n").expect("written");
		let update = Action::UpdateSubmodule(PathBuf::from("inner"));
		assert_eq!(sandbox.apply(&outer, update), Err(GitError::UntrackedInTheWay(PathBuf::from("inner/file"))));
		assert_eq!(fs::read(inner.join("file")).expect("still there"), b"nowhere else\n");
	}

	#[test]
	fn submodules_test_names_with_spaces_line_feeds_dashes_and_bytes_that_are_no_text_come_back_exactly() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("odd names", &[("file", b"1\n")]);
		let commit = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		let paths: [&[u8]; 7] = [
			b"-dash",
			b"dashed address",
			b"line\nfeed",
			b"not text \xFF",
			b"sub dir/caf\xC3\xA9",
			b"tab\there \"quoted\"",
			b"unnamed",
		];
		for path in paths {
			sandbox.record(&folder, path, &commit);
		}
		Sandbox::map(
			&folder,
			b"[submodule \"-n\"]\n\tpath = -dash\n\turl = --upload-pack=evil\n\
			[submodule \"two\nlines\"]\n\tpath = \"line\\nfeed\"\n\turl = \"a\\nb\"\n\
			[submodule \"bytes\"]\n\tpath = not text \xFF\n\turl = ../\xFF\n\
			[submodule \"name with space.and.dots\"]\n\tpath = sub dir/caf\xC3\xA9\n\turl = ../a b\n\
			[submodule \"quoted\"]\n\tpath = \"tab\\there \\\"quoted\\\"\"\n\turl = https://host.example/x.git\n",
		);
		let listed = smol::block_on(sandbox.open(&folder).submodules());
		// a name can't hold a line feed, so git reads none of the file, which is said and not passed over
		assert!(matches!(listed, Err(GitError::Refused(_))), "{listed:?}");
		Sandbox::map(
			&folder,
			b"[submodule \"dashed\"]\n\tpath = -dash\n\turl = ../dash\n\
			[submodule \"-n\"]\n\tpath = dashed address\n\turl = --upload-pack=evil\n\
			[submodule \"lines\"]\n\tpath = \"line\\nfeed\"\n\turl = \"a\\nb\"\n\
			[submodule \"bytes\"]\n\tpath = not text \xFF\n\turl = ../\xFF\n\
			[submodule \"name with space.and.dots\"]\n\tpath = sub dir/caf\xC3\xA9\n\turl = ../a b\n\
			[submodule \"quoted\"]\n\tpath = \"tab\\there \\\"quoted\\\"\"\n\turl = https://host.example/x.git\n",
		);
		let mut bytes = Submodule::listed(b"not text \xFF", Some("bytes"), None, &commit);
		bytes.address = Some(OsString::from(OsStr::from_bytes(b"../\xFF")));
		assert_eq!(
			sandbox.submodules(&folder),
			[
				// git takes neither a folder nor an address with a dash in front from the file
				Submodule::listed(b"-dash", None, None, &commit),
				Submodule::listed(b"dashed address", Some("-n"), None, &commit),
				Submodule::listed(b"line\nfeed", Some("lines"), Some("a\nb"), &commit),
				bytes,
				Submodule::listed(b"sub dir/caf\xC3\xA9", Some("name with space.and.dots"), Some("../a b"), &commit),
				Submodule::listed(b"tab\there \"quoted\"", Some("quoted"), Some("https://host.example/x.git"), &commit),
				Submodule::listed(b"unnamed", None, None, &commit),
			]
		);
	}

	#[test]
	fn submodules_test_repository_without_a_commit_or_without_submodules_has_none() {
		let sandbox = Sandbox::new();
		let empty = sandbox.repository("empty");
		assert_eq!(sandbox.submodules(&empty), []);
		let plain = sandbox.committed("plain", &[("file", b"1\n")]);
		// a file that only says so makes no submodule
		Sandbox::map(&plain, b"[submodule \"ghost\"]\n\tpath = file\n\turl = ../ghost\n");
		assert_eq!(sandbox.submodules(&plain), []);
		for path in ["file", "ghost", "", ".", "/", ".."] {
			for action in [Action::InitializeSubmodule, Action::UpdateSubmodule] {
				assert_eq!(sandbox.apply(&plain, action(PathBuf::from(path))), Err(GitError::NoSuchSubmodule), "{path:?}");
			}
		}
	}

	#[test]
	fn submodule_to_change_test_submodule_without_one_name_and_address_is_neither_initialized_nor_updated() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("not named", &[("file", b"1\n")]);
		let commit = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		sandbox.record(&folder, b"inner", &commit);
		let settings = sandbox.local_settings(&folder);
		// a file somewhere else, which a link in the place of `.gitmodules` would have git read
		let elsewhere = sandbox.root().join("elsewhere");
		fs::write(&elsewhere, "[submodule \"linked\"]\n\tpath = inner\n\turl = ../linked\n[service]\n\ttoken = HUNTER2\n")
			.expect("written");
		let mappings: [Option<&[u8]>; 6] = [
			// no file at all
			None,
			// nothing about this folder
			Some(b"[submodule \"other\"]\n\tpath = other\n\turl = ../other\n"),
			// two names for the one folder
			Some(
				b"[submodule \"one\"]\n\tpath = inner\n\turl = ../one\n\
				[submodule \"two\"]\n\tpath = inner\n\turl = ../two\n",
			),
			// a name without an address
			Some(b"[submodule \"inner\"]\n\tpath = inner\n"),
			// a name that leads out of the folder in which git keeps submodules
			Some(b"[submodule \"../../outside\"]\n\tpath = inner\n\turl = ../inner\n"),
			// a link, made below
			Some(b""),
		];
		for (number, mapping) in mappings.into_iter().enumerate() {
			fs::remove_file(folder.join(".gitmodules")).ok();
			match (number, mapping) {
				(5, _) => symlink(&elsewhere, folder.join(".gitmodules")).expect("a link"),
				(_, Some(mapping)) => Sandbox::map(&folder, mapping),
				(_, None) => {}
			}
			for action in [Action::InitializeSubmodule, Action::UpdateSubmodule] {
				assert_eq!(
					sandbox.apply(&folder, action(PathBuf::from("inner"))),
					Err(GitError::SubmoduleNotNamed),
					"{number}"
				);
			}
			assert_eq!(sandbox.local_settings(&folder), settings, "{number}");
			assert!(!folder.join("inner").exists(), "{number}");
		}
		assert!(!sandbox.log_holds(b"HUNTER2"), "a file from somewhere else reached the activity log");
		assert_eq!(sandbox.undoable(&folder), Ok(None));
	}

	#[test]
	fn submodules_test_file_that_is_gone_from_disk_is_read_from_the_index_and_a_link_in_its_place_is_not() {
		let sandbox = Sandbox::new().allowing_local_clones();
		let outer = sandbox.with_submodule_in("inner");
		let recorded = sandbox.text(&outer, &["rev-parse", "HEAD:inner"]);
		let listed = [Submodule::listed(b"inner", Some("inner"), Some("../inner origin"), &recorded)];
		fs::remove_file(outer.join(".gitmodules")).expect("removed");
		assert_eq!(sandbox.submodules(&outer), listed);
		// a file somewhere else, which a link in the place of `.gitmodules` would have git read
		let elsewhere = sandbox.root().join("elsewhere");
		fs::write(&elsewhere, "[submodule \"linked\"]\n\tpath = inner\n\turl = ../linked\n").expect("written");
		symlink(&elsewhere, outer.join(".gitmodules")).expect("a link");
		assert_eq!(sandbox.submodules(&outer), [Submodule::listed(b"inner", None, None, &recorded)]);
		let initialize = Action::InitializeSubmodule(PathBuf::from("inner"));
		assert_eq!(sandbox.apply(&outer, initialize.clone()), Err(GitError::SubmoduleNotNamed));
		// with the link gone, the actions go by the index the way git itself does
		fs::remove_file(outer.join(".gitmodules")).expect("removed");
		assert_eq!(sandbox.apply(&outer, initialize), Ok(Done::Initialized(sandbox.entry(&outer))));
		assert_eq!(sandbox.update(&outer), Ok(Done::Quietly));
		assert_eq!(sandbox.state(&outer), SubmoduleState::AtRecordedCommit);
		// and once the file is gone from the index as well, there is no name to go by
		sandbox.git(&outer, &["rm", "--quiet", "--cached", ".gitmodules"]);
		assert_eq!(
			sandbox.apply(&outer, Action::UpdateSubmodule(PathBuf::from("inner"))),
			Err(GitError::SubmoduleNotNamed)
		);
	}

	#[test]
	fn submodules_test_submodule_that_two_sides_record_differently_is_in_conflict_and_stays_where_it_is() {
		let sandbox = Sandbox::new().allowing_local_clones();
		let outer = sandbox.with_cloned_submodule("inner");
		let inner = outer.join("inner");
		// two commits of the submodule of which neither holds the other, each recorded on a branch of its own
		sandbox.git(&inner, &["checkout", "--quiet", "-b", "ours"]);
		sandbox.commit(&inner, "ours", "ours\n");
		sandbox.git(&outer, &["commit", "--quiet", "--all", "--message=ours"]);
		sandbox.git(&outer, &["checkout", "--quiet", "-b", "theirs", "HEAD~1"]);
		sandbox.git(&inner, &["checkout", "--quiet", "-b", "theirs", "HEAD~1"]);
		sandbox.commit(&inner, "theirs", "theirs\n");
		let theirs = sandbox.text(&inner, &["rev-parse", "HEAD"]);
		sandbox.git(&outer, &["commit", "--quiet", "--all", "--message=theirs"]);
		let merge = sandbox.run(Invocation::git(Effect::Writes, &outer, &["merge", "main"]));
		assert!(!merge.succeeded(), "the two sides are in conflict");
		let listed = sandbox.submodules(&outer);
		assert_eq!(listed.len(), 1, "{listed:?}");
		assert_eq!(listed[0].state, SubmoduleState::InConflict { is_cloned: true });
		assert_eq!(listed[0].recorded, None);
		let start = sandbox.snapshot(&outer);
		assert_eq!(
			sandbox.apply(&outer, Action::UpdateSubmodule(PathBuf::from("inner"))),
			Err(GitError::SubmoduleInConflict)
		);
		assert_eq!(sandbox.text(&inner, &["rev-parse", "HEAD"]), theirs);
		assert_eq!(sandbox.snapshot(&outer), start);
	}

	#[test]
	fn inside_test_folder_without_a_repository_of_its_own_is_never_taken_for_the_repository_around_it() {
		let sandbox = Sandbox::new().allowing_local_clones();
		let outer = sandbox.with_cloned_submodule("inner");
		let inner = outer.join("inner");
		sandbox.git(&inner, &["checkout", "--quiet", "--detach", "origin/main"]);
		// the repository around has a change, which is no change of the submodule
		fs::write(outer.join("file"), "changed outside\n").expect("written");
		let link = fs::read(inner.join(".git")).expect("the file that names the repository");
		let update = Action::UpdateSubmodule(PathBuf::from("inner"));
		// a folder named like git's own that holds nothing, where git goes on to look further up
		fs::remove_file(inner.join(".git")).expect("removed");
		fs::create_dir(inner.join(".git")).expect("a folder");
		let start = sandbox.snapshot(&outer);
		let elsewhere = SubmoduleState::CanNotBeRead(GitError::WorkingTreeElsewhere);
		assert_eq!(sandbox.state(&outer), elsewhere);
		assert_eq!(sandbox.apply(&outer, update.clone()), Err(GitError::WorkingTreeElsewhere));
		assert_eq!(sandbox.snapshot(&outer), start);
		// and a file that names a repository which is not there
		fs::remove_dir(inner.join(".git")).expect("removed");
		fs::write(inner.join(".git"), "gitdir: ../.git/modules/gone\n").expect("written");
		let start = sandbox.snapshot(&outer);
		let state = sandbox.state(&outer);
		assert!(matches!(state, SubmoduleState::CanNotBeRead(GitError::Refused(_))), "{state:?}");
		let refused = sandbox.apply(&outer, update.clone());
		assert!(matches!(refused, Err(GitError::Refused(_))), "{refused:?}");
		assert_eq!(sandbox.snapshot(&outer), start);
		// with the file as git wrote it, the submodule is itself again
		fs::write(inner.join(".git"), link).expect("written");
		assert_eq!(sandbox.apply(&outer, update), Ok(Done::Updated(sandbox.entry(&outer))));
		assert_eq!(sandbox.state(&outer), SubmoduleState::AtRecordedCommit);
	}

	#[test]
	fn inside_test_link_on_the_way_to_the_folder_leads_to_no_other_repository() {
		for linked in ["deep/inner", "deep"] {
			let sandbox = Sandbox::new().allowing_local_clones();
			let outer = sandbox.with_cloned_submodule("deep/inner");
			// another repository at another commit, in a folder that has the same shape
			let other = sandbox.committed("other", &[("file", b"other\n")]);
			fs::create_dir(other.join("inner")).expect("a folder");
			sandbox.git(&other.join("inner"), &["init", "--quiet", "--initial-branch=main"]);
			sandbox.commit(&other.join("inner"), "file", "other inner\n");
			let target = match linked {
				"deep" => other.clone(),
				_ => other.join("inner"),
			};
			fs::remove_dir_all(outer.join(linked)).expect("removed");
			symlink(&target, outer.join(linked)).expect("a link");
			let start = (sandbox.snapshot(&other), sandbox.snapshot(&other.join("inner")));
			assert_eq!(sandbox.state(&outer), SubmoduleState::CanNotBeRead(GitError::WorkingTreeElsewhere), "{linked}");
			assert_eq!(
				sandbox.apply(&outer, Action::UpdateSubmodule(PathBuf::from("deep/inner"))),
				Err(GitError::WorkingTreeElsewhere),
				"{linked}"
			);
			assert_eq!((sandbox.snapshot(&other), sandbox.snapshot(&other.join("inner"))), start, "{linked}");
		}
	}

	#[test]
	fn inside_test_program_named_by_a_submodule_runs_for_no_look_and_no_update_until_it_is_allowed() {
		let sandbox = Sandbox::new().allowing_local_clones();
		let outer = sandbox.with_cloned_submodule("inner");
		let inner = outer.join("inner");
		sandbox.git(&inner, &["checkout", "--quiet", "--detach", "origin/main"]);
		let tip = sandbox.text(&inner, &["rev-parse", "HEAD"]);
		let ran = sandbox.plant_program(&inner);
		// written anew with what it held, so that git has to read the file to know that nothing changed
		fs::write(inner.join("file"), "2\n").expect("written");
		let update = Action::UpdateSubmodule(PathBuf::from("inner"));
		let unasked = sandbox.opened_with(&outer, &[]);
		let listed = smol::block_on(unasked.submodules()).expect("a list");
		let SubmoduleState::CanNotBeRead(GitError::NamesPrograms(asked)) = &listed[0].state else {
			panic!("the program needs permission: {listed:?}")
		};
		assert_eq!(asked.folder, inner);
		assert_eq!(smol::block_on(unasked.apply(update.clone())), Err(GitError::NamesPrograms(asked.clone())));
		assert!(!ran.exists(), "the program ran before anybody was asked");
		assert_eq!(sandbox.text(&inner, &["rev-parse", "HEAD"]), tip);
		let allowed = sandbox.opened_with(&outer, std::slice::from_ref(asked));
		let listed = smol::block_on(allowed.submodules()).expect("a list");
		assert_eq!(listed[0].state, SubmoduleState::AtAnotherCommit(Some(tip.clone())));
		assert!(ran.exists(), "what was allowed runs");
		assert_eq!(smol::block_on(allowed.apply(update)), Ok(Done::Updated(sandbox.entry(&outer))));
		// the way back needs the permission as well
		assert_eq!(smol::block_on(unasked.apply(Action::Undo(None))), Err(GitError::NamesPrograms(asked.clone())));
		assert_eq!(
			smol::block_on(allowed.apply(Action::Undo(None))),
			Ok(Done::Undone(String::from("Update submodule inner")))
		);
		assert_eq!(sandbox.text(&inner, &["rev-parse", "HEAD"]), tip);
	}

	#[test]
	fn submodule_to_change_test_address_that_starts_a_program_reaches_no_command() {
		let sandbox = Sandbox::new().allowing_local_clones();
		let outer = sandbox.with_submodule_in("inner");
		let ran = sandbox.root().join("ran");
		let plant = |address: &str| address.replace("RAN", &ran.to_string_lossy());
		let addresses = [
			"ext::sh -c 'touch RAN' %S",
			"EXT::touch RAN",
			"fd::3",
			"evil://host.invalid/RAN",
			"hg::https://host.invalid/RAN",
		];
		let refuses = |address: &str, place: &str| {
			let expected = GitError::NamesPrograms(Allowed {
				folder: outer.clone(),
				programs: vec![NamedProgram { setting: String::from("submodule.inner.url"), program: plant(address) }],
			});
			for action in [Action::InitializeSubmodule, Action::UpdateSubmodule] {
				assert_eq!(
					sandbox.apply(&outer, action(PathBuf::from("inner"))),
					Err(expected.clone()),
					"{address} in the {place}"
				);
			}
			assert!(!ran.exists(), "{address} in the {place}");
			assert!(!outer.join("inner/.git").exists(), "{address} in the {place}");
			assert_eq!(sandbox.undoable(&outer), Ok(None), "{address} in the {place}");
		};
		// in the file that travels with the repository, which is where git takes the address from at first
		let settings = sandbox.local_settings(&outer);
		for address in addresses {
			Sandbox::map_address(&outer, &plant(address));
			refuses(address, "file");
			assert_eq!(sandbox.local_settings(&outer), settings, "{address}");
		}
		// and in the settings, which is where git takes it from once it is there
		sandbox.git(&outer, &["restore", ".gitmodules"]);
		sandbox.git(&outer, &["submodule", "--quiet", "init"]);
		for address in addresses {
			sandbox.set_address(&outer, "--replace-all", OsStr::new(&plant(address)));
			refuses(address, "settings");
		}
		// where the settings say it twice, git goes by the last
		let harmless = sandbox.root().join("inner origin");
		sandbox.set_address(&outer, "--replace-all", harmless.as_os_str());
		sandbox.set_address(&outer, "--add", OsStr::new(&plant("fd::3")));
		refuses("fd::3", "settings a second time");
		assert_eq!(sandbox.submodules(&outer).remove(0).address, Some(OsString::from("fd::3")));
		// a harmless address in the settings is the one that counts, whatever the file says by then
		sandbox.set_address(&outer, "--replace-all", harmless.as_os_str());
		Sandbox::map_address(&outer, &plant("ext::sh -c 'touch RAN' %S"));
		assert_eq!(sandbox.update(&outer), Ok(Done::Quietly));
		assert_eq!(fs::read(outer.join("inner/file")).expect("cloned"), b"1\n");
		assert!(!ran.exists());
	}

	#[test]
	fn submodule_to_change_test_address_written_several_times_is_asked_about_the_way_git_takes_it() {
		let sandbox = Sandbox::new().allowing_local_clones();
		let outer = sandbox.with_submodule_in("inner");
		let initialize = Action::InitializeSubmodule(PathBuf::from("inner"));
		let settings = sandbox.local_settings(&outer);
		let twice = "[submodule \"inner\"]\n\tpath = other\n\tpath = inner\n\
			\turl = ../inner origin\n\turl = ext::true %S\n";
		let and_a_dash = format!("{twice}\tpath = -other\n\turl = -other\n");
		let asked = GitError::NamesPrograms(Allowed {
			folder: outer.clone(),
			programs: vec![NamedProgram {
				setting: String::from("submodule.inner.url"),
				program: String::from("ext::true %S"),
			}],
		});
		for mapping in [twice, &and_a_dash] {
			Sandbox::map(&outer, mapping.as_bytes());
			assert_eq!(sandbox.submodules(&outer).remove(0).address, Some(OsString::from("ext::true %S")), "{mapping}");
			for action in [initialize.clone(), Action::UpdateSubmodule(PathBuf::from("inner"))] {
				assert_eq!(sandbox.apply(&outer, action), Err(asked.clone()), "{mapping}");
			}
			assert_eq!(sandbox.local_settings(&outer), settings, "{mapping}");
			assert_eq!(sandbox.undoable(&outer), Ok(None), "{mapping}");
			// git itself would have registered exactly the address that was asked about
			sandbox.git(&outer, &["submodule", "--quiet", "init"]);
			assert_eq!(sandbox.text(&outer, &["config", "--local", "submodule.inner.url"]), "ext::true %S", "{mapping}");
			sandbox.git(&outer, &["config", "--remove-section", "submodule.inner"]);
		}
	}

	#[test]
	fn initialize_submodule_test_address_above_the_top_of_the_remote_is_refused_and_undo_takes_out_what_is_left() {
		let sandbox = Sandbox::new().allowing_local_clones();
		let outer = sandbox.with_submodule_in("inner");
		let settings = sandbox.local_settings(&outer);
		Sandbox::map_address(&outer, &"../".repeat(100));
		let initialize = Action::InitializeSubmodule(PathBuf::from("inner"));
		let refused = sandbox.apply(&outer, initialize);
		assert!(matches!(refused, Err(GitError::Refused(_))), "{refused:?}");
		// git has switched the submodule on by the time it refuses
		assert_ne!(sandbox.local_settings(&outer), settings);
		assert_eq!(sandbox.apply(&outer, Action::Undo(None)), Ok(Done::Undone(String::from("Initialize submodule inner"))));
		assert_eq!(sandbox.local_settings(&outer), settings);
		assert_eq!(sandbox.undoable(&outer), Ok(None));
	}

	#[test]
	fn update_submodule_test_address_with_a_dash_in_front_or_before_its_host_is_no_option_to_anybody() {
		let sandbox = Sandbox::new().allowing_local_clones();
		let outer = sandbox.with_submodule_in("inner");
		let ran = sandbox.root().join("ran");
		let plant = |address: &str| address.replace("RAN", &ran.to_string_lossy());
		// each address with whether git takes it from the file, where it passes over the others
		let addresses = [
			("-u./RAN", false),
			("--upload-pack=touch RAN", false),
			("ssh://-oProxyCommand=touch RAN/x", true),
			("ssh://git@-oProxyCommand=touch RAN/x", true),
			("git@-oProxyCommand=touch RAN:x", true),
		];
		let initialize = Action::InitializeSubmodule(PathBuf::from("inner"));
		// in the file that travels with the repository, which is where git takes the address from at first
		let settings = sandbox.local_settings(&outer);
		for (address, is_taken) in addresses {
			Sandbox::map_address(&outer, &plant(address));
			let initialized = sandbox.apply(&outer, initialize.clone());
			let updated = sandbox.update(&outer);
			if is_taken {
				assert_eq!(initialized, Ok(Done::Initialized(sandbox.entry(&outer))), "{address}");
				assert!(matches!(updated, Err(GitError::Refused(_))), "{address}: {updated:?}");
				assert_eq!(
					sandbox.apply(&outer, Action::Undo(None)),
					Ok(Done::Undone(String::from("Initialize submodule inner"))),
					"{address}"
				);
			} else {
				assert_eq!(initialized, Err(GitError::SubmoduleNotNamed), "{address}");
				assert_eq!(updated, Err(GitError::SubmoduleNotNamed), "{address}");
			}
			assert!(!ran.exists(), "{address}");
			assert!(!outer.join("inner/.git").exists(), "{address}");
			assert_eq!(sandbox.local_settings(&outer), settings, "{address}");
			assert_eq!(sandbox.undoable(&outer), Ok(None), "{address}");
		}
		// and in the settings, which is where git takes it from once it is there
		sandbox.git(&outer, &["restore", ".gitmodules"]);
		sandbox.git(&outer, &["submodule", "--quiet", "init"]);
		for (address, _) in addresses {
			sandbox.set_address(&outer, "--replace-all", OsStr::new(&plant(address)));
			let settings = sandbox.local_settings(&outer);
			assert_eq!(sandbox.apply(&outer, initialize.clone()), Ok(Done::Quietly), "{address}");
			let updated = sandbox.update(&outer);
			assert!(matches!(updated, Err(GitError::Refused(_))), "{address}: {updated:?}");
			assert!(!ran.exists(), "{address}");
			assert!(!outer.join("inner/.git").exists(), "{address}");
			assert_eq!(sandbox.local_settings(&outer), settings, "{address}");
			assert_eq!(sandbox.undoable(&outer), Ok(None), "{address}");
		}
	}

	#[test]
	fn update_submodule_test_name_or_folder_with_a_dash_in_front_is_no_option_and_a_command_as_update_never_runs() {
		let sandbox = Sandbox::new().allowing_local_clones();
		let folder = sandbox.committed("dashes", &[("file", b"1\n")]);
		let inner = sandbox.committed("inner origin", &[("file", b"1\n")]);
		let commit = sandbox.text(&inner, &["rev-parse", "HEAD"]);
		for path in ["-folder", "named", "commanded"] {
			sandbox.record(&folder, path.as_bytes(), &commit);
		}
		let dashes = "[submodule \"plain\"]\n\tpath = -folder\n\turl = \"../inner origin\"\n\
			[submodule \"--name\"]\n\tpath = named\n\turl = \"../inner origin\"\n";
		Sandbox::map(&folder, dashes.as_bytes());
		let settings = sandbox.local_settings(&folder);
		// git takes no folder with a dash in front from the file, so it has no name for this one
		for action in [Action::InitializeSubmodule, Action::UpdateSubmodule] {
			assert_eq!(sandbox.apply(&folder, action(PathBuf::from("-folder"))), Err(GitError::SubmoduleNotNamed));
		}
		assert_eq!(sandbox.local_settings(&folder), settings);
		assert!(!folder.join("-folder").exists());
		assert_eq!(sandbox.undoable(&folder), Ok(None));
		// a name with dashes in front is a name like any other, to git and to every command the app runs with it
		let named = PathBuf::from("named");
		assert_eq!(
			sandbox.apply(&folder, Action::InitializeSubmodule(named.clone())),
			Ok(Done::Initialized(sandbox.entry(&folder)))
		);
		assert_eq!(sandbox.apply(&folder, Action::UpdateSubmodule(named.clone())), Ok(Done::Quietly));
		assert_eq!(fs::read(folder.join("named/file")).expect("cloned"), b"1\n");
		assert!(folder.join(".git/modules/--name/HEAD").exists());
		// and the folder comes back from the repository that git kept under that name
		fs::remove_dir_all(folder.join("named")).expect("removed");
		assert_eq!(sandbox.apply(&folder, Action::UpdateSubmodule(named)), Ok(Done::Quietly));
		assert_eq!(fs::read(folder.join("named/file")).expect("back"), b"1\n");
		assert_eq!(
			sandbox.apply(&folder, Action::Undo(None)),
			Ok(Done::Undone(String::from("Initialize submodule named")))
		);
		// git itself takes no command from a file that travels with the repository, also where the address is in
		// the settings already
		let ran = sandbox.root().join("ran");
		let command = format!(
			"[submodule \"command\"]\n\tpath = commanded\n\turl = \"../inner origin\"\n\tupdate = \"!touch '{}'\"\n",
			ran.display()
		);
		Sandbox::map(&folder, command.as_bytes());
		let commanded = PathBuf::from("commanded");
		let refused = sandbox.apply(&folder, Action::InitializeSubmodule(commanded.clone()));
		assert!(matches!(refused, Err(GitError::Refused(_))), "{refused:?}");
		assert_eq!(sandbox.local_settings(&folder), settings);
		sandbox.git(&folder, &["config", "submodule.command.url", "../inner origin"]);
		let refused = sandbox.apply(&folder, Action::UpdateSubmodule(commanded));
		assert!(matches!(refused, Err(GitError::Refused(_))), "{refused:?}");
		assert!(!ran.exists());
		assert!(!folder.join("commanded").exists());
		assert_eq!(sandbox.undoable(&folder), Ok(None));
	}

	#[test]
	fn submodule_to_change_test_address_that_was_allowed_as_a_program_is_registered_as_it_is() {
		let sandbox = Sandbox::new().allowing_local_clones();
		let outer = sandbox.with_submodule_in("inner");
		Sandbox::map(&outer, b"[submodule \"inner\"]\n\tpath = inner\n\turl = ext::true %S\n");
		// a program that the repository names already, and that was allowed
		sandbox.git(&outer, &["config", "filter.kept.clean", "cat"]);
		let program =
			|setting: &str, program: &str| NamedProgram { setting: String::from(setting), program: String::from(program) };
		let allowed = |programs: Vec<NamedProgram>| Allowed { folder: outer.clone(), programs };
		let kept = program("filter.kept.clean", "cat");
		let initialize = Action::InitializeSubmodule(PathBuf::from("inner"));
		let try_with = |allowed: Allowed| smol::block_on(sandbox.opened_with(&outer, &[allowed]).apply(initialize.clone()));
		// the question holds what was allowed before as well, because its answer takes the place of all that was
		// allowed for the repository
		let asked = allowed(vec![kept.clone(), program("submodule.inner.url", "ext::true %S")]);
		assert_eq!(try_with(allowed(vec![kept.clone()])), Err(GitError::NamesPrograms(asked.clone())));
		// permission for another program is none for this one
		let other = program("submodule.inner.url", "ext::false %S");
		assert_eq!(try_with(allowed(vec![kept, other])), Err(GitError::NamesPrograms(asked.clone())));
		assert_eq!(try_with(asked.clone()), Ok(Done::Initialized(sandbox.entry(&outer))));
		assert_eq!(sandbox.text(&outer, &["config", "--local", "submodule.inner.url"]), "ext::true %S");
		// and the settings now name exactly what was allowed, so the repository still opens without a question
		sandbox.opened_with(&outer, &[asked]);
	}

	#[test]
	fn update_submodule_test_settings_that_say_not_to_check_out_do_not_leave_the_folder_empty() {
		let sandbox = Sandbox::new().allowing_local_clones();
		let outer = sandbox.with_submodule_in("inner");
		sandbox.git(&outer, &["submodule", "--quiet", "init"]);
		sandbox.git(&outer, &["config", "submodule.inner.update", "none"]);
		assert_eq!(sandbox.apply(&outer, Action::UpdateSubmodule(PathBuf::from("inner"))), Ok(Done::Quietly));
		assert_eq!(sandbox.state(&outer), SubmoduleState::AtRecordedCommit);
		// what git does not take for a submodule of interest is said and not passed over
		let sandbox = Sandbox::new().allowing_local_clones();
		let outer = sandbox.with_submodule_in("inner");
		sandbox.git(&outer, &["submodule", "--quiet", "init"]);
		sandbox.git(&outer, &["config", "submodule.inner.active", "false"]);
		assert_eq!(
			sandbox.apply(&outer, Action::UpdateSubmodule(PathBuf::from("inner"))),
			Err(GitError::SubmoduleNotInitialized)
		);
	}

	#[test]
	fn update_submodule_test_change_in_the_way_is_refused_by_git_and_any_other_comes_back_with_undo() {
		let sandbox = Sandbox::new().allowing_local_clones();
		let (outer, inner) = sandbox.with_submodule_ahead();
		// the file differs between the two commits, so git would have to write over the change
		for is_staged in [false, true] {
			fs::write(inner.join("file"), "work of mine\n").expect("written");
			if is_staged {
				sandbox.git(&inner, &["add", "--all"]);
			}
			let start = sandbox.snapshot(&inner);
			let refused = sandbox.update(&outer);
			assert!(matches!(refused, Err(GitError::Refused(_))), "staged {is_staged}: {refused:?}");
			assert_eq!(sandbox.snapshot(&inner), start, "staged {is_staged}");
			assert_eq!(sandbox.undoable(&outer), Ok(None), "staged {is_staged}");
			sandbox.git(&inner, &["reset", "--quiet", "--hard"]);
		}
		// a new file is in nobody's way, and a staged version that is the recorded one goes out of the index
		// with the update, so the undo has to stage it again
		for (file, content, is_staged) in
			[("not tracked", "new\n", false), ("staged", "new\n", true), ("file", "1\n", true)]
		{
			fs::write(inner.join(file), content).expect("written");
			if is_staged {
				sandbox.git(&inner, &["add", "--all"]);
			}
			let start = sandbox.snapshot(&inner);
			assert_eq!(sandbox.update(&outer), Ok(Done::Updated(sandbox.entry(&outer))), "{file}");
			assert_eq!(fs::read(inner.join(file)).expect("still there"), content.as_bytes());
			assert_eq!(
				sandbox.apply(&outer, Action::Undo(None)),
				Ok(Done::Undone(String::from("Update submodule inner"))),
				"{file}"
			);
			assert_eq!(sandbox.snapshot(&inner), start, "{file}");
		}
	}

	#[test]
	fn update_submodule_test_commit_that_no_branch_holds_comes_back_with_undo() {
		let sandbox = Sandbox::new().allowing_local_clones();
		let outer = sandbox.with_cloned_submodule("inner");
		let inner = outer.join("inner");
		let recorded = sandbox.text(&inner, &["rev-parse", "HEAD"]);
		// made without a branch, so nothing but the undo entry says where it is once the update moved on
		sandbox.commit(&inner, "mine", "made without a branch\n");
		let start = sandbox.snapshot(&inner);
		assert_eq!(sandbox.update(&outer), Ok(Done::Updated(sandbox.entry(&outer))));
		assert_eq!(sandbox.text(&inner, &["rev-parse", "HEAD"]), recorded);
		assert!(!inner.join("mine").exists());
		assert_eq!(sandbox.apply(&outer, Action::Undo(None)), Ok(Done::Undone(String::from("Update submodule inner"))));
		assert_eq!(sandbox.snapshot(&inner), start);
	}

	#[test]
	fn update_submodule_test_file_that_the_submodule_ignores_is_not_written_over() {
		let sandbox = Sandbox::new().allowing_local_clones();
		let outer = sandbox.with_cloned_submodule("inner");
		let inner = outer.join("inner");
		// on a branch where the file is gone from the commits, and ignored, and holds what no commit has
		sandbox.git(&inner, &["checkout", "--quiet", "-b", "work"]);
		sandbox.git(&inner, &["rm", "--quiet", "file"]);
		sandbox.git(&inner, &["commit", "--quiet", "--message=without the file"]);
		let directory = PathBuf::from(sandbox.text(&inner, &["rev-parse", "--absolute-git-dir"]));
		fs::write(directory.join("info/exclude"), "file\n").expect("written");
		fs::write(inner.join("file"), "nowhere else\n").expect("written");
		let start = sandbox.snapshot(&inner);
		assert_eq!(sandbox.update(&outer), Err(GitError::IgnoredInTheWay(PathBuf::from("file"))));
		assert_eq!(sandbox.snapshot(&inner), start);
		assert_eq!(sandbox.undoable(&outer), Ok(None));
	}

	#[test]
	fn update_submodule_test_commit_that_the_submodule_has_not_got_yet_is_fetched_when_it_is_asked_for() {
		let sandbox = Sandbox::new().allowing_local_clones();
		let outer = sandbox.with_cloned_submodule("inner");
		let inner = outer.join("inner");
		let old = sandbox.text(&inner, &["rev-parse", "HEAD"]);
		// a commit that was made after the submodule was cloned, recorded the way a pull brings it
		let remote = sandbox.root().join("inner origin");
		sandbox.commit(&remote, "file", "3\n");
		let new = sandbox.text(&remote, &["rev-parse", "HEAD"]);
		sandbox.record(&outer, b"inner", &new);
		sandbox.git(&outer, &["commit", "--quiet", "--message=moved"]);
		let has = |commit: &str| {
			let asked = Invocation::git(Effect::Reads, &inner, &["cat-file", "-e"]);
			sandbox.run(asked.operand(commit).expect("a hash")).succeeded()
		};
		// the repository's own fetch goes into no submodule, whatever a setting of the repository says
		sandbox.git(&outer, &["config", "fetch.recurseSubmodules", "true"]);
		assert_eq!(sandbox.apply(&outer, Action::Fetch(FetchFrom::default())), Ok(Done::Quietly));
		assert!(!has(&new));
		assert_eq!(sandbox.update(&outer), Ok(Done::Updated(sandbox.entry(&outer))));
		assert_eq!(sandbox.text(&inner, &["rev-parse", "HEAD"]), new);
		assert_eq!(sandbox.state(&outer), SubmoduleState::AtRecordedCommit);
		assert_eq!(sandbox.apply(&outer, Action::Undo(None)), Ok(Done::Undone(String::from("Update submodule inner"))));
		assert_eq!(sandbox.text(&inner, &["rev-parse", "HEAD"]), old);
		// a commit that no remote of the submodule has is said to be missing, and nothing moves
		let nowhere = sandbox.committed("nowhere", &[("file", b"nowhere\n")]);
		let missing = sandbox.text(&nowhere, &["rev-parse", "HEAD"]);
		sandbox.record(&outer, b"inner", &missing);
		assert_eq!(sandbox.update(&outer), Err(GitError::RecordedCommitMissing));
		assert_eq!(sandbox.text(&inner, &["rev-parse", "HEAD"]), old);
		// and where the remote can't be reached, git's own words say so
		fs::rename(&remote, sandbox.root().join("moved away")).expect("moved");
		let refused = sandbox.update(&outer);
		assert!(matches!(refused, Err(GitError::Refused(_))), "{refused:?}");
		assert_eq!(sandbox.text(&inner, &["rev-parse", "HEAD"]), old);
		assert_eq!(sandbox.undoable(&outer), Ok(None));
	}

	#[test]
	fn update_submodule_test_commit_that_no_branch_of_the_remote_holds_is_fetched_by_its_hash_and_prunes_nothing() {
		let sandbox = Sandbox::new().allowing_local_clones();
		let outer = sandbox.with_cloned_submodule("inner");
		let inner = outer.join("inner");
		// a commit that the remote keeps the way a pull request is kept, which a fetch of its branches leaves out
		let remote = sandbox.root().join("inner origin");
		sandbox.git(&remote, &["checkout", "--quiet", "--detach"]);
		sandbox.commit(&remote, "file", "proposed\n");
		let proposed = sandbox.text(&remote, &["rev-parse", "HEAD"]);
		sandbox.git(&remote, &["update-ref", "refs/pull/1/head", "HEAD"]);
		sandbox.git(&remote, &["checkout", "--quiet", "main"]);
		sandbox.record(&outer, b"inner", &proposed);
		// a tag of mine that the remote doesn't have, and settings that have a fetch remove such tags
		let old = sandbox.text(&inner, &["rev-parse", "HEAD"]);
		sandbox.git(&inner, &["tag", "mine"]);
		sandbox.git(&inner, &["config", "fetch.prune", "true"]);
		sandbox.git(&inner, &["config", "fetch.pruneTags", "true"]);
		let start = sandbox.snapshot(&inner);
		assert_eq!(sandbox.update(&outer), Ok(Done::Updated(sandbox.entry(&outer))));
		assert_eq!(sandbox.text(&inner, &["rev-parse", "HEAD"]), proposed);
		assert_eq!(fs::read(inner.join("file")).expect("readable"), b"proposed\n");
		assert_eq!(sandbox.text(&inner, &["rev-parse", "refs/tags/mine"]), old);
		assert_eq!(sandbox.state(&outer), SubmoduleState::AtRecordedCommit);
		assert_eq!(sandbox.apply(&outer, Action::Undo(None)), Ok(Done::Undone(String::from("Update submodule inner"))));
		assert_eq!(sandbox.snapshot(&inner), start);
	}

	#[test]
	fn put_submodule_back_test_submodule_that_changed_since_the_update_is_left_as_it_is() {
		let sandbox = Sandbox::new().allowing_local_clones();
		let outer = sandbox.with_cloned_submodule("inner");
		let inner = outer.join("inner");
		let other = sandbox.committed("other", &[("file", b"other\n")]);
		let aside = sandbox.root().join("aside");
		let elsewhere = sandbox.snapshot(&other);
		for since in ["commit", "staged", "branch moved", "branch gone", "checked out", "a link", "folder gone"] {
			let on_a_branch = ["checkout", "--quiet", "--force", "-B", "work", "origin/main"];
			sandbox.git(&inner, &on_a_branch);
			assert_eq!(sandbox.update(&outer), Ok(Done::Updated(sandbox.entry(&outer))), "{since}");
			match since {
				"commit" => sandbox.commit(&inner, "new", "made after the update\n"),
				"staged" => {
					fs::write(inner.join("new"), "staged after the update\n").expect("written");
					sandbox.git(&inner, &["add", "--all"]);
				}
				"branch moved" => {
					sandbox.git(&inner, &["branch", "--quiet", "--force", "work", "HEAD"]);
				}
				"branch gone" => {
					sandbox.git(&inner, &["branch", "--quiet", "-D", "work"]);
				}
				"checked out" => {
					sandbox.git(&inner, &["checkout", "--quiet", "-B", "another"]);
				}
				// the folder is moved away, and its name leads to another repository from then on
				"a link" => {
					fs::rename(&inner, &aside).expect("moved");
					symlink(&other, &inner).expect("a link");
				}
				_ => fs::remove_dir_all(&inner).expect("removed"),
			}
			let start = sandbox.snapshot(&outer);
			let head = fs::read(outer.join(".git/modules/inner/HEAD")).expect("readable");
			assert_eq!(
				sandbox.apply(&outer, Action::Undo(None)),
				Err(GitError::UndoStale(String::from("Update submodule inner"))),
				"{since}"
			);
			assert_eq!(sandbox.snapshot(&outer), start, "{since}");
			assert_eq!(fs::read(outer.join(".git/modules/inner/HEAD")).expect("readable"), head, "{since}");
			// said once, and then it no longer stands in the way of what was done before
			assert_eq!(sandbox.apply(&outer, Action::Undo(None)), Ok(Done::NothingToUndo), "{since}");
			if since == "a link" {
				assert_eq!(sandbox.snapshot(&other), elsewhere);
				fs::remove_file(&inner).expect("removed");
				fs::rename(&aside, &inner).expect("moved back");
			}
		}
	}

	#[test]
	fn put_submodule_back_test_submodule_whose_kept_repository_is_gone_does_not_stand_in_the_way_of_older_undos() {
		let sandbox = Sandbox::new().allowing_local_clones();
		let outer = sandbox.with_submodule_in("inner");
		let inner = outer.join("inner");
		let settings = sandbox.local_settings(&outer);
		let initialize = Action::InitializeSubmodule(PathBuf::from("inner"));
		assert_eq!(sandbox.apply(&outer, initialize), Ok(Done::Initialized(sandbox.entry(&outer))));
		assert_eq!(sandbox.update(&outer), Ok(Done::Quietly));
		sandbox.git(&inner, &["checkout", "--quiet", "--detach", "origin/main"]);
		assert_eq!(sandbox.update(&outer), Ok(Done::Updated(sandbox.entry(&outer))));
		// the folder still says where its repository is, and nothing is there anymore
		fs::remove_dir_all(outer.join(".git/modules/inner")).expect("removed");
		let start = sandbox.snapshot(&outer);
		assert_eq!(
			sandbox.apply(&outer, Action::Undo(None)),
			Err(GitError::UndoStale(String::from("Update submodule inner")))
		);
		assert_eq!(sandbox.snapshot(&outer), start);
		// said once, and then the action before it is the one to take back
		assert_eq!(sandbox.apply(&outer, Action::Undo(None)), Ok(Done::Undone(String::from("Initialize submodule inner"))));
		assert_eq!(sandbox.local_settings(&outer), settings);
	}

	#[test]
	fn put_submodule_back_test_file_that_was_edited_since_the_update_is_carried_along_or_stops_the_undo() {
		let sandbox = Sandbox::new().allowing_local_clones();
		let (outer, inner) = sandbox.with_submodule_ahead();
		let tip = sandbox.text(&inner, &["rev-parse", "HEAD"]);
		assert_eq!(sandbox.update(&outer), Ok(Done::Updated(sandbox.entry(&outer))));
		// the file differs between the two commits, so going back would write over the edit
		fs::write(inner.join("file"), "edited after the update\n").expect("written");
		let start = sandbox.snapshot(&inner);
		let refused = sandbox.apply(&outer, Action::Undo(None));
		assert!(matches!(refused, Err(GitError::Refused(_))), "{refused:?}");
		assert_eq!(sandbox.snapshot(&inner), start);
		// a new file is in nobody's way and is still there after the undo
		fs::write(inner.join("file"), "1\n").expect("written");
		fs::write(inner.join("new"), "made after the update\n").expect("written");
		assert_eq!(sandbox.apply(&outer, Action::Undo(None)), Ok(Done::Undone(String::from("Update submodule inner"))));
		assert_eq!(sandbox.text(&inner, &["rev-parse", "HEAD"]), tip);
		assert_eq!(fs::read(inner.join("new")).expect("still there"), b"made after the update\n");
	}

	#[test]
	fn put_submodule_back_test_update_that_was_cut_off_among_the_files_is_not_passed_over() {
		let sandbox = Sandbox::with_program(
			"case \"$*\" in switch*) echo half > file; : > ../../dead; exec sleep 20;; esac\nexec git \"$@\"",
		);
		let sandbox = sandbox.allowing_local_clones();
		let (outer, inner) = sandbox.with_submodule_ahead();
		let update = Action::UpdateSubmodule(PathBuf::from("inner"));
		sandbox.cut_off(&outer, update);
		let left = sandbox.snapshot(&inner);
		let refusal = GitError::UndoInterrupted(String::from("Update submodule inner"));
		assert_eq!(sandbox.apply(&outer, Action::Undo(None)), Err(refusal));
		assert_eq!(sandbox.snapshot(&inner), left);
	}

	#[test]
	fn put_submodule_back_test_update_that_the_app_did_not_live_to_write_down_is_not_guessed_at() {
		let sandbox = Sandbox::new().allowing_local_clones();
		let (outer, inner) = sandbox.with_submodule_ahead();
		let journal = Journal::new(&outer.join(".git"));
		let begin = || {
			let before = smol::block_on(sandbox.open(&outer).submodule_checkout(b"inner"));
			let title = String::from("Update submodule inner");
			journal.begin(Kind::Updated, title, before.expect("a state")).expect("written");
		};
		// the app was killed before git did anything, which leaves an entry and no change
		begin();
		assert_eq!(sandbox.apply(&outer, Action::Undo(None)), Ok(Done::never_happened("Update submodule inner")));
		assert_eq!(sandbox.undoable(&outer), Ok(None));
		// and after git was done, which leaves an entry that doesn't say what happened
		begin();
		sandbox.git(&inner, &["checkout", "--quiet", "--detach", "HEAD~1"]);
		let start = sandbox.snapshot(&inner);
		assert_eq!(
			sandbox.apply(&outer, Action::Undo(None)),
			Err(GitError::UndoInterrupted(String::from("Update submodule inner")))
		);
		assert_eq!(sandbox.snapshot(&inner), start);
		assert_eq!(sandbox.undoable(&outer), Ok(None));
	}

	#[test]
	fn put_submodule_settings_back_test_initializing_that_was_not_written_down_or_was_changed_since() {
		let sandbox = Sandbox::new().allowing_local_clones();
		let outer = sandbox.with_submodule_in("inner");
		let before = smol::block_on(sandbox.open(&outer).submodule_settings(b"inner"));
		let title = String::from("Initialize submodule inner");
		Journal::new(&outer.join(".git"))
			.begin(Kind::Initialized, title.clone(), before.expect("a state"))
			.expect("written");
		sandbox.git(&outer, &["submodule", "--quiet", "init"]);
		let settings = sandbox.local_settings(&outer);
		assert_eq!(sandbox.apply(&outer, Action::Undo(None)), Err(GitError::UndoInterrupted(title.clone())));
		assert_eq!(sandbox.local_settings(&outer), settings);
		// an address that i changed after initializing is not taken out with the rest
		sandbox.git(&outer, &["submodule", "--quiet", "deinit", "--all"]);
		let initialize = Action::InitializeSubmodule(PathBuf::from("inner"));
		assert_eq!(sandbox.apply(&outer, initialize), Ok(Done::Initialized(sandbox.entry(&outer))));
		sandbox.git(&outer, &["config", "submodule.inner.url", "../a fork of mine"]);
		let settings = sandbox.local_settings(&outer);
		assert_eq!(sandbox.apply(&outer, Action::Undo(None)), Err(GitError::UndoStale(title)));
		assert_eq!(sandbox.local_settings(&outer), settings);
	}

	#[test]
	fn put_submodule_settings_back_test_undo_that_stopped_halfway_goes_on_and_loses_no_setting() {
		// a git that fails once, at the first or the second setting that an undo writes back
		let failing = "case \"$*\" in \"config --local --add\"*)\n\
			echo >> \"$HOME/written\"\n\
			[ $(($(wc -l < \"$HOME/written\"))) -eq $(cat \"$HOME/fails\") ] && exit 1;;\n\
			esac\nexec git \"$@\"";
		for fails in ["1", "2"] {
			let sandbox = Sandbox::with_program(failing).allowing_local_clones();
			fs::write(sandbox.root().join("home/fails"), fails).expect("written");
			let outer = sandbox.with_submodule_in("inner");
			// settings of mine that initializing turns around or leaves, and that the undo takes out to put back
			sandbox.git(&outer, &["config", "submodule.inner.active", "false"]);
			sandbox.git(&outer, &["config", "submodule.inner.ignore", "dirty"]);
			let settings = sandbox.local_settings(&outer);
			let initialize = Action::InitializeSubmodule(PathBuf::from("inner"));
			assert_eq!(sandbox.apply(&outer, initialize), Ok(Done::Initialized(sandbox.entry(&outer))), "{fails}");
			let refused = sandbox.apply(&outer, Action::Undo(None));
			assert!(matches!(refused, Err(GitError::Refused(_))), "{fails}: {refused:?}");
			assert_ne!(sandbox.local_settings(&outer), settings, "{fails}");
			assert_eq!(
				sandbox.apply(&outer, Action::Undo(None)),
				Ok(Done::Undone(String::from("Initialize submodule inner"))),
				"{fails}"
			);
			assert_eq!(sandbox.local_settings(&outer), settings, "{fails}");
			assert_eq!(sandbox.apply(&outer, Action::Undo(None)), Ok(Done::NothingToUndo), "{fails}");
		}
	}

	#[test]
	fn update_submodule_test_hook_of_the_submodule_runs_and_its_failure_hides_neither_the_update_nor_the_way_back() {
		let sandbox = Sandbox::new().allowing_local_clones();
		let (outer, inner) = sandbox.with_submodule_ahead();
		let tip = sandbox.text(&inner, &["rev-parse", "HEAD"]);
		let ran = sandbox.root().join("hook ran");
		let hook = outer.join(".git/modules/inner/hooks/post-checkout");
		fs::create_dir_all(hook.parent().expect("a folder")).expect("a folder");
		fs::write(&hook, format!("#!/bin/sh\necho ran >> '{}'\nexit 1\n", ran.display())).expect("written");
		Sandbox::make_executable(&hook);
		let refused = sandbox.update(&outer);
		assert!(matches!(refused, Err(GitError::Refused(_))), "{refused:?}");
		assert_eq!(fs::read(&ran).expect("the hook ran"), b"ran\n");
		assert_eq!(sandbox.state(&outer), SubmoduleState::AtRecordedCommit);
		assert_eq!(sandbox.apply(&outer, Action::Undo(None)), Ok(Done::Undone(String::from("Update submodule inner"))));
		assert_eq!(fs::read(&ran).expect("the hook ran"), b"ran\nran\n");
		assert_eq!(sandbox.text(&inner, &["rev-parse", "HEAD"]), tip);
	}

	#[test]
	fn update_submodule_test_merge_that_waits_for_its_end_in_the_submodule_is_not_walked_away_from() {
		let sandbox = Sandbox::new().allowing_local_clones();
		let (outer, inner) = sandbox.with_submodule_ahead();
		// a merge that changes no file and was not committed yet
		sandbox.git(&inner, &["branch", "side", "HEAD~1"]);
		sandbox.git(&inner, &["checkout", "--quiet", "side"]);
		sandbox.commit(&inner, "side", "side\n");
		sandbox.git(&inner, &["checkout", "--quiet", "--detach", "origin/main"]);
		sandbox.git(&inner, &["merge", "--quiet", "--no-commit", "--no-ff", "--strategy=ours", "side"]);
		let waiting = outer.join(".git/modules/inner/MERGE_HEAD");
		assert!(waiting.exists());
		let start = sandbox.snapshot(&inner);
		assert_eq!(sandbox.update(&outer), Err(GitError::OperationInProgress));
		assert_eq!(sandbox.snapshot(&inner), start);
		assert!(waiting.exists());
		// and an undo doesn't walk away from one either
		sandbox.git(&inner, &["merge", "--abort"]);
		assert_eq!(sandbox.update(&outer), Ok(Done::Updated(sandbox.entry(&outer))));
		sandbox.git(&inner, &["merge", "--quiet", "--no-commit", "--no-ff", "--strategy=ours", "side"]);
		assert_eq!(sandbox.apply(&outer, Action::Undo(None)), Err(GitError::OperationInProgress));
		assert!(waiting.exists());
	}

	#[test]
	fn update_submodule_test_no_other_change_of_the_submodule_runs_while_it_is_updated_or_put_back() {
		let sandbox = Sandbox::new().allowing_local_clones();
		let (outer, inner) = sandbox.with_submodule_ahead();
		let tip = sandbox.text(&inner, &["rev-parse", "HEAD"]);
		// a hook that says when git is in the middle of the change, and waits there until it is let go
		let (started, held) = (sandbox.root().join("started"), sandbox.root().join("held"));
		let hook = outer.join(".git/modules/inner/hooks/post-checkout");
		fs::create_dir_all(hook.parent().expect("a folder")).expect("a folder");
		let script = format!(
			"#!/bin/sh\ntouch '{}'\n{}\n",
			started.display(),
			Sandbox::waits_while(&format!("[ -e '{}' ]", held.display()))
		);
		fs::write(&hook, script).expect("written");
		Sandbox::make_executable(&hook);
		// the lock that a change takes in the window where the submodule is open as a repository of its own
		let lock = outer.join(".git/modules/inner/gooey/lock");
		for action in [Action::UpdateSubmodule(PathBuf::from("inner")), Action::Undo(None)] {
			fs::write(&held, b"").expect("written");
			let repository = sandbox.open(&outer);
			let running = std::thread::spawn(move || smol::block_on(repository.apply(action)));
			while !started.exists() {
				assert!(!running.is_finished(), "the hook never ran");
				std::thread::sleep(Duration::from_millis(20));
			}
			let is_taken = File::open(&lock).is_ok_and(|lock| matches!(lock.try_lock(), Err(TryLockError::WouldBlock)));
			fs::remove_file(&started).expect("removed");
			fs::remove_file(&held).expect("removed");
			assert!(running.join().expect("no panic").is_ok());
			assert!(is_taken, "another change of the submodule could have run meanwhile");
		}
		assert_eq!(sandbox.text(&inner, &["rev-parse", "HEAD"]), tip);
	}

	#[test]
	fn update_submodule_test_submodule_of_a_linked_working_tree_without_a_branch_is_handled_there() {
		let sandbox = Sandbox::new().allowing_local_clones();
		let outer = sandbox.with_submodule_in("inner");
		sandbox.git(&outer, &["worktree", "add", "--quiet", "--detach", "../linked"]);
		let linked = sandbox.root().join("linked");
		let inner = linked.join("inner");
		let repository = sandbox.opened_with(&linked, &[]);
		let apply = |action: Action| smol::block_on(repository.apply(action));
		let state = || {
			let mut submodules = smol::block_on(repository.submodules()).expect("a list");
			submodules.remove(0).state
		};
		assert_eq!(state(), SubmoduleState::NotInitialized);
		assert_eq!(
			apply(Action::InitializeSubmodule(PathBuf::from("inner"))),
			Ok(Done::Initialized(sandbox.entry(&linked)))
		);
		let update = Action::UpdateSubmodule(PathBuf::from("inner"));
		assert_eq!(apply(update.clone()), Ok(Done::Quietly));
		assert_eq!(state(), SubmoduleState::AtRecordedCommit);
		// the working tree that the repository was made with has a folder of its own, where nothing was cloned
		assert_eq!(sandbox.state(&outer), SubmoduleState::MissingFromDisk);
		sandbox.git(&inner, &["checkout", "--quiet", "--detach", "origin/main"]);
		let tip = sandbox.text(&inner, &["rev-parse", "HEAD"]);
		assert_eq!(apply(update), Ok(Done::Updated(sandbox.entry(&linked))));
		assert_eq!(state(), SubmoduleState::AtRecordedCommit);
		// the folder that was deleted comes back from where git keeps it for this working tree
		fs::remove_dir_all(&inner).expect("removed");
		assert_eq!(apply(Action::UpdateSubmodule(PathBuf::from("inner"))), Ok(Done::Quietly));
		assert_eq!(state(), SubmoduleState::AtRecordedCommit);
		sandbox.git(&inner, &["checkout", "--quiet", "--detach", "origin/main"]);
		assert_eq!(apply(Action::UpdateSubmodule(PathBuf::from("inner"))), Ok(Done::Updated(sandbox.entry(&linked))));
		for title in ["Update submodule inner", "Update submodule inner"] {
			assert_eq!(apply(Action::Undo(None)), Ok(Done::Undone(String::from(title))));
			assert_eq!(sandbox.text(&inner, &["rev-parse", "HEAD"]), tip);
			sandbox.git(&inner, &["checkout", "--quiet", "--detach", "HEAD~1"]);
		}
	}

	#[test]
	fn update_submodule_test_repositories_with_long_hashes_are_read_cloned_updated_and_undone() {
		let sandbox = Sandbox::new();
		fs::write(
			sandbox.root().join("home/.gitconfig"),
			"[protocol \"file\"]\n\tallow = always\n[init]\n\tdefaultObjectFormat = sha256\n",
		)
		.expect("written");
		let outer = sandbox.with_submodule_in("inner");
		let recorded = sandbox.text(&outer, &["rev-parse", "HEAD:inner"]);
		assert_eq!(recorded.len(), 64);
		assert_eq!(
			sandbox.submodules(&outer),
			[Submodule::listed(b"inner", Some("inner"), Some("../inner origin"), &recorded)]
		);
		let initialize = Action::InitializeSubmodule(PathBuf::from("inner"));
		assert_eq!(sandbox.apply(&outer, initialize), Ok(Done::Initialized(sandbox.entry(&outer))));
		assert_eq!(sandbox.update(&outer), Ok(Done::Quietly));
		let inner = outer.join("inner");
		assert_eq!(sandbox.text(&inner, &["rev-parse", "HEAD"]), recorded);
		sandbox.git(&inner, &["checkout", "--quiet", "--detach", "origin/main"]);
		let tip = sandbox.text(&inner, &["rev-parse", "HEAD"]);
		assert_eq!(sandbox.state(&outer), SubmoduleState::AtAnotherCommit(Some(tip.clone())));
		assert_eq!(sandbox.update(&outer), Ok(Done::Updated(sandbox.entry(&outer))));
		assert_eq!(sandbox.state(&outer), SubmoduleState::AtRecordedCommit);
		assert_eq!(sandbox.apply(&outer, Action::Undo(None)), Ok(Done::Undone(String::from("Update submodule inner"))));
		assert_eq!(sandbox.text(&inner, &["rev-parse", "HEAD"]), tip);
	}

	#[test]
	fn module_directory_test_repository_that_git_keeps_in_a_place_named_by_the_settings_is_asked_about() {
		let sandbox = Sandbox::new().allowing_local_clones();
		let outer = sandbox.with_cloned_submodule("inner");
		let inner = outer.join("inner");
		let ran = sandbox.plant_program(&inner);
		fs::remove_dir_all(&inner).expect("removed");
		// the settings of the repository say where git keeps the submodule, and that is not under its name
		let modules = outer.join(".git/modules");
		fs::rename(modules.join("inner"), modules.join("elsewhere")).expect("moved");
		sandbox.git(&outer, &["config", "core.repositoryFormatVersion", "1"]);
		sandbox.git(&outer, &["config", "extensions.submodulePathConfig", "true"]);
		sandbox.git(&outer, &["config", "submodule.inner.gitdir", ".git/modules/elsewhere"]);
		let refused = sandbox.update(&outer);
		let Err(GitError::NamesPrograms(asked)) = refused else { panic!("the program needs permission: {refused:?}") };
		assert_eq!(asked.folder, inner);
		assert!(!ran.exists(), "the program ran before anybody was asked");
		let allowed = sandbox.opened_with(&outer, &[asked]);
		assert_eq!(smol::block_on(allowed.apply(Action::UpdateSubmodule(PathBuf::from("inner")))), Ok(Done::Quietly));
		assert!(ran.exists(), "git used the repository that it kept in the other place");
	}

	#[test]
	fn module_directory_test_git_that_can_not_be_asked_still_has_the_kept_repository_looked_at() {
		// a git from before the question existed
		let old = "case \"$1\" in submodule--helper) echo 'usage: git submodule--helper <command>' >&2; exit 129;; esac\nexec git \"$@\"";
		let sandbox = Sandbox::with_program(old).allowing_local_clones();
		let outer = sandbox.with_cloned_submodule("inner");
		let inner = outer.join("inner");
		let ran = sandbox.plant_program(&inner);
		fs::remove_dir_all(&inner).expect("removed");
		let refused = sandbox.update(&outer);
		let Err(GitError::NamesPrograms(asked)) = refused else { panic!("the program needs permission: {refused:?}") };
		assert!(!ran.exists(), "the program ran before anybody was asked");
		let allowed = sandbox.opened_with(&outer, &[asked]);
		assert_eq!(smol::block_on(allowed.apply(Action::UpdateSubmodule(PathBuf::from("inner")))), Ok(Done::Quietly));
		assert_eq!(fs::read(inner.join("file")).expect("back"), b"1\n");
	}

	#[test]
	fn update_submodule_test_file_that_git_was_told_not_to_look_at_in_the_submodule_is_not_written_over() {
		for mark in ["--assume-unchanged", "--skip-worktree"] {
			let sandbox = Sandbox::new().allowing_local_clones();
			let (outer, inner) = sandbox.with_submodule_ahead();
			let tip = sandbox.text(&inner, &["rev-parse", "HEAD"]);
			// the file differs between the two commits, and git no longer says that it was changed
			sandbox.git(&inner, &["update-index", mark, "file"]);
			fs::write(inner.join("file"), "work of mine\n").expect("written");
			assert_eq!(sandbox.state(&outer), SubmoduleState::AtAnotherCommit(Some(tip.clone())), "{mark}");
			assert_eq!(sandbox.update(&outer), Err(GitError::HiddenInTheWay(PathBuf::from("file"))), "{mark}");
			assert_eq!(fs::read(inner.join("file")).expect("still there"), b"work of mine\n", "{mark}");
			assert_eq!(sandbox.text(&inner, &["rev-parse", "HEAD"]), tip, "{mark}");
			assert_eq!(sandbox.undoable(&outer), Ok(None), "{mark}");
		}
	}

	#[test]
	fn update_submodule_test_file_that_took_the_place_of_the_folder_is_not_cloned_over() {
		let sandbox = Sandbox::new().allowing_local_clones();
		let outer = sandbox.with_cloned_submodule("deep/inner");
		for (taken, in_the_way) in [("deep/inner", "deep/inner"), ("deep", "deep/inner")] {
			fs::remove_dir_all(outer.join(taken)).expect("removed");
			fs::write(outer.join(taken), "nowhere else\n").expect("written");
			assert_eq!(sandbox.state(&outer), SubmoduleState::MissingFromDisk, "{taken}");
			assert_eq!(
				sandbox.apply(&outer, Action::UpdateSubmodule(PathBuf::from("deep/inner"))),
				Err(GitError::UntrackedInTheWay(PathBuf::from(in_the_way))),
				"{taken}"
			);
			assert_eq!(fs::read(outer.join(taken)).expect("still there"), b"nowhere else\n", "{taken}");
		}
	}

	#[test]
	fn initialize_submodule_test_password_in_an_address_is_never_shown_in_the_activity_log_or_an_error() {
		let sandbox = Sandbox::new();
		let outer = sandbox.committed("secret address", &[("file", b"1\n")]);
		let commit = sandbox.text(&outer, &["rev-parse", "HEAD"]);
		sandbox.record(&outer, b"inner", &commit);
		// nothing listens there, so git gives up at once and nothing leaves this machine
		Sandbox::map(
			&outer,
			b"[submodule \"inner\"]\n\tpath = inner\n\turl = http://somebody:HUNTER2@127.0.0.1:1/inner.git\n",
		);
		for file in fs::read_dir(sandbox.root().join("log")).expect("the log folder") {
			fs::write(file.expect("a log file").path(), b"").expect("emptied");
		}
		assert_eq!(sandbox.state(&outer), SubmoduleState::NotInitialized);
		let initialize = Action::InitializeSubmodule(PathBuf::from("inner"));
		assert_eq!(sandbox.apply(&outer, initialize), Ok(Done::Initialized(sandbox.entry(&outer))));
		assert_eq!(sandbox.state(&outer), SubmoduleState::MissingFromDisk);
		// the undo notes keep the address that the action wrote, and no window shows its password
		assert!(Sandbox::journal_holds(&outer, b"http://somebody:HUNTER2@127.0.0.1:1/inner.git"));
		let past = format!("{:?}", sandbox.open(&outer).past());
		assert!(past.contains("Initialize submodule inner") && !past.contains("HUNTER2"), "{past}");
		let refused = sandbox.update(&outer).expect_err("nobody answers");
		assert!(!refused.to_string().contains("HUNTER2"), "{refused}");
		assert!(!format!("{refused:?}").contains("HUNTER2"), "{refused:?}");
		assert_eq!(sandbox.apply(&outer, Action::Undo(None)), Ok(Done::Undone(String::from("Initialize submodule inner"))));
		assert!(!sandbox.log_shows(b"HUNTER2"), "the password is shown in the activity log");
		assert!(sandbox.log_holds(b"127.0.0.1"), "what was read and done is logged");
	}

	#[test]
	fn parse_test_names_with_dots_last_values_without_a_dash_and_names_that_lead_out_of_the_folder() {
		let listed = b"submodule.a.b.path\nsub dir\0submodule.a.b.url\n../first\0submodule.a.b.url\n../second\0\
			submodule.a.b.path\nother\0submodule.a.b.path\n-dash\0submodule.a.b.url\n--dash\0\
			submodule.a.b.update\n!evil\0core.bare\nfalse\0submodule.path\nno name\0\
			submodule..url\nempty name\0submodule.../x.path\nout\0submodule.a\\..\\b.url\nout\0\
			submodule.valueless.path\0submodule.only.url\nline\nfeed\0";
		let mapping = |name: &str, path: Option<&str>, address: Option<&str>| Mapping {
			name: name.as_bytes().to_vec(),
			path: path.map(|path| path.as_bytes().to_vec()),
			address: address.map(|address| address.as_bytes().to_vec()),
		};
		assert_eq!(
			Mapping::parse(listed),
			[
				mapping("a.b", Some("other"), Some("../second")),
				mapping("valueless", Some(""), None),
				mapping("only", None, Some("line\nfeed")),
			]
		);
		assert_eq!(Mapping::parse(b""), []);
	}

	#[test]
	fn parse_test_malformed_and_random_output_never_panics() {
		let real = b"submodule.inner.path\ninner\0submodule.inner.url\n../inner\0";
		let mut random = Random(0x5ab);
		for _ in 0..5000 {
			let mut damaged = real.to_vec();
			let position = random.next() as usize % damaged.len();
			damaged[position] = random.next() as u8;
			Mapping::parse(&damaged);
			let length = random.next() as usize % 80;
			Mapping::parse(&random.bytes(b"submodule.path.url\0\0\n\n../\\x", length));
		}
	}

	#[test]
	fn update_submodule_test_submodule_at_the_recorded_commit_is_left_alone_with_what_was_changed_in_it() {
		let sandbox = Sandbox::new().allowing_local_clones();
		let outer = sandbox.with_cloned_submodule("inner");
		let inner = outer.join("inner");
		// on a branch of its own, which git's own update doesn't leave either
		sandbox.git(&inner, &["checkout", "--quiet", "-b", "work"]);
		fs::write(inner.join("file"), "work of mine\n").expect("written");
		let start = sandbox.snapshot(&inner);
		assert_eq!(start.branch, "refs/heads/work\n");
		assert_eq!(sandbox.update(&outer), Ok(Done::Quietly));
		assert_eq!(sandbox.snapshot(&inner), start);
		assert_eq!(sandbox.undoable(&outer), Ok(None));
	}

	#[test]
	fn update_submodule_test_failure_halfway_does_not_leave_the_files_of_the_other_commit_staged() {
		let sandbox = Sandbox::new().allowing_local_clones();
		let (outer, inner) = sandbox.with_submodule_ahead();
		let start = sandbox.snapshot(&inner);
		// git moves the files first and what is checked out last, which a lock that was left behind stops
		let lock = outer.join(".git/modules/inner/HEAD.lock");
		fs::write(&lock, b"").expect("a lock");
		let refused = sandbox.update(&outer);
		assert!(matches!(refused, Err(GitError::Refused(_))), "{refused:?}");
		assert!(lock.exists(), "a lock is nobody's to remove");
		assert_eq!(sandbox.snapshot(&inner), start);
		assert_eq!(sandbox.undoable(&outer), Ok(None));
	}

	#[test]
	fn put_submodule_back_test_failure_halfway_does_not_leave_the_files_of_the_other_commit_staged() {
		let sandbox = Sandbox::new().allowing_local_clones();
		let (outer, inner) = sandbox.with_submodule_ahead();
		let tip = sandbox.text(&inner, &["rev-parse", "HEAD"]);
		assert_eq!(sandbox.update(&outer), Ok(Done::Updated(sandbox.entry(&outer))));
		let start = sandbox.snapshot(&inner);
		// git moves the files first and what is checked out last, which a lock that was left behind stops
		let lock = outer.join(".git/modules/inner/HEAD.lock");
		fs::write(&lock, b"").expect("a lock");
		let refused = sandbox.apply(&outer, Action::Undo(None));
		assert!(matches!(refused, Err(GitError::Refused(_))), "{refused:?}");
		assert!(lock.exists(), "a lock is nobody's to remove");
		assert_eq!(sandbox.snapshot(&inner), start);
		// once whoever left the lock took it away, the way back is still known
		fs::remove_file(&lock).expect("removed");
		assert_eq!(sandbox.apply(&outer, Action::Undo(None)), Ok(Done::Undone(String::from("Update submodule inner"))));
		assert_eq!(sandbox.text(&inner, &["rev-parse", "HEAD"]), tip);
	}

	#[test]
	fn put_submodule_back_test_update_that_stopped_halfway_for_good_has_its_staged_files_taken_back() {
		// a git that can't put the index back while the flag is there
		let failing = "case \"$*\" in \"read-tree -m -u\"*) [ -e \"$HOME/fails\" ] && exit 1;; esac\n\
			exec git \"$@\"";
		let sandbox = Sandbox::with_program(failing).allowing_local_clones();
		let (outer, inner) = sandbox.with_submodule_ahead();
		let start = sandbox.snapshot(&inner);
		// git moves the files first and what is checked out last, which a lock that was left behind stops
		let lock = outer.join(".git/modules/inner/HEAD.lock");
		let flag = sandbox.root().join("home/fails");
		fs::write(&lock, b"").expect("a lock");
		fs::write(&flag, b"").expect("a flag");
		let refused = sandbox.update(&outer);
		assert!(matches!(refused, Err(GitError::Refused(_))), "{refused:?}");
		let halfway = sandbox.snapshot(&inner);
		assert_eq!(halfway.head, start.head);
		assert_ne!(halfway.index, start.index);
		fs::remove_file(&lock).expect("removed");
		fs::remove_file(&flag).expect("removed");
		assert_eq!(sandbox.apply(&outer, Action::Undo(None)), Ok(Done::Undone(String::from("Update submodule inner"))));
		assert_eq!(sandbox.snapshot(&inner), start);
		assert_eq!(sandbox.apply(&outer, Action::Undo(None)), Ok(Done::NothingToUndo));
	}

	#[test]
	fn put_submodule_back_test_commit_or_staged_files_that_are_gone_do_not_stand_in_the_way_of_older_undos() {
		for gone in ["commit", "empty commit", "staged files"] {
			let sandbox = Sandbox::new().allowing_local_clones();
			let outer = sandbox.with_submodule_in("inner");
			let inner = outer.join("inner");
			let settings = sandbox.local_settings(&outer);
			let initialize = Action::InitializeSubmodule(PathBuf::from("inner"));
			assert_eq!(sandbox.apply(&outer, initialize), Ok(Done::Initialized(sandbox.entry(&outer))));
			assert_eq!(sandbox.update(&outer), Ok(Done::Quietly));
			match gone {
				// with the bytes of the newest commit of its remote, and made in the same second, it would be that
				// very commit, which the branch of the remote holds
				"commit" => sandbox.commit(&inner, "file", "mine\n"),
				// its files are the ones of the recorded commit, so they stay when it goes
				"empty commit" => {
					let empty = ["commit", "--quiet", "--allow-empty", "--message=empty"];
					sandbox.git(&inner, &empty);
				}
				// a branch holds the commit, and only the undo entry knows what was staged on top of it
				_ => {
					sandbox.git(&inner, &["checkout", "--quiet", "-b", "work"]);
					fs::write(inner.join("extra"), "extra\n").expect("written");
					sandbox.commit(&inner, "file", "2\n");
					fs::write(inner.join("file"), "1\n").expect("written");
					sandbox.git(&inner, &["add", "--all"]);
				}
			}
			assert_eq!(sandbox.update(&outer), Ok(Done::Updated(sandbox.entry(&outer))), "{gone}");
			// the app holds both for as long as it offers the undo, and somebody can take that away as well
			for pin in sandbox.pins_inside(&inner) {
				sandbox.git_with(&inner, &["update-ref", "-d"], &[OsStr::new(&pin)]);
			}
			sandbox.git(&inner, &["reflog", "expire", "--expire=now", "--all"]);
			sandbox.git(&inner, &["gc", "--quiet", "--prune=now"]);
			let start = sandbox.snapshot(&inner);
			assert_eq!(
				sandbox.apply(&outer, Action::Undo(None)),
				Err(GitError::UndoStale(String::from("Update submodule inner"))),
				"{gone}"
			);
			assert_eq!(sandbox.snapshot(&inner), start, "{gone}");
			// said once, and then the action before it is the one to take back
			assert_eq!(
				sandbox.apply(&outer, Action::Undo(None)),
				Ok(Done::Undone(String::from("Initialize submodule inner"))),
				"{gone}"
			);
			assert_eq!(sandbox.local_settings(&outer), settings);
		}
	}

	#[test]
	fn put_submodule_back_test_what_a_hook_of_the_submodule_staged_on_the_way_back_stays() {
		let sandbox = Sandbox::new().allowing_local_clones();
		let (outer, inner) = sandbox.with_submodule_ahead();
		assert_eq!(sandbox.update(&outer), Ok(Done::Updated(sandbox.entry(&outer))));
		let hook = outer.join(".git/modules/inner/hooks/post-checkout");
		fs::create_dir_all(hook.parent().expect("a folder")).expect("a folder");
		fs::write(&hook, "#!/bin/sh\necho from the hook > notes\ngit add notes\n").expect("written");
		Sandbox::make_executable(&hook);
		assert_eq!(sandbox.apply(&outer, Action::Undo(None)), Ok(Done::Undone(String::from("Update submodule inner"))));
		assert_eq!(sandbox.staged(&inner, "notes"), b"from the hook\n");
		assert_eq!(fs::read(inner.join("notes")).expect("still there"), b"from the hook\n");
	}

	#[test]
	fn update_submodule_test_kept_repository_without_an_index_is_no_reason_to_refuse_forever() {
		let sandbox = Sandbox::new().allowing_local_clones();
		let outer = sandbox.with_cloned_submodule("inner");
		let inner = outer.join("inner");
		// what an update leaves that was stopped after git started the index anew
		fs::remove_dir_all(&inner).expect("removed");
		fs::remove_file(outer.join(".git/modules/inner/index")).expect("removed");
		assert_eq!(sandbox.update(&outer), Ok(Done::Quietly));
		assert_eq!(fs::read(inner.join("file")).expect("back"), b"1\n");
		assert_eq!(sandbox.state(&outer), SubmoduleState::AtRecordedCommit);
	}

	#[test]
	fn put_submodule_back_test_submodule_without_a_commit_of_its_own_is_one_again_after_the_undo() {
		let sandbox = Sandbox::new().allowing_local_clones();
		let outer = sandbox.with_submodule_in("inner");
		let inner = outer.join("inner");
		// a repository that was made by hand in the folder and has fetched nothing yet
		sandbox.git(&inner, &["init", "--quiet", "--initial-branch=mine"]);
		sandbox.git(&inner, &["remote", "add", "origin", "../../inner origin"]);
		let start = sandbox.snapshot(&inner);
		assert_eq!(sandbox.state(&outer), SubmoduleState::AtAnotherCommit(None));
		assert_eq!(sandbox.update(&outer), Ok(Done::Updated(sandbox.entry(&outer))));
		assert_eq!(sandbox.state(&outer), SubmoduleState::AtRecordedCommit);
		assert_eq!(sandbox.apply(&outer, Action::Undo(None)), Ok(Done::Undone(String::from("Update submodule inner"))));
		assert_eq!(sandbox.snapshot(&inner), start);
		assert_eq!(sandbox.text(&inner, &["symbolic-ref", "HEAD"]), "refs/heads/mine");
	}

	#[test]
	fn update_submodule_test_folder_with_spaces_a_line_feed_and_letters_beyond_the_plain_ones_goes_all_the_way() {
		let folders: [(&[&'static str], &str); 2] = [
			// an accent that is written as two signs, which git on a mac likes to turn into one
			(&["submodule", "--quiet", "add"], "sub dir/cafe\u{301} \u{1f600}"),
			// a name can't hold a line feed, and a folder can
			(&["submodule", "--quiet", "add", "--name", "lines"], "line\nfeed \"quoted\""),
		];
		for (add, path) in folders {
			let sandbox = Sandbox::new().allowing_local_clones();
			let outer = sandbox.with_submodule_added(add, path);
			let inner = outer.join(path);
			let initialize = Action::InitializeSubmodule(PathBuf::from(path));
			let update = Action::UpdateSubmodule(PathBuf::from(path));
			assert_eq!(sandbox.apply(&outer, initialize), Ok(Done::Initialized(sandbox.entry(&outer))));
			assert_eq!(sandbox.apply(&outer, update.clone()), Ok(Done::Quietly));
			assert_eq!(sandbox.state(&outer), SubmoduleState::AtRecordedCommit);
			sandbox.git(&inner, &["checkout", "--quiet", "--detach", "origin/main"]);
			let tip = sandbox.text(&inner, &["rev-parse", "HEAD"]);
			assert_eq!(sandbox.state(&outer), SubmoduleState::AtAnotherCommit(Some(tip.clone())));
			assert_eq!(sandbox.apply(&outer, update), Ok(Done::Updated(sandbox.entry(&outer))));
			assert_eq!(sandbox.state(&outer), SubmoduleState::AtRecordedCommit);
			assert_eq!(sandbox.apply(&outer, Action::Undo(None)), Ok(Done::Undone(format!("Update submodule {path}"))));
			assert_eq!(sandbox.text(&inner, &["rev-parse", "HEAD"]), tip);
		}
	}

	#[test]
	fn put_submodule_back_test_file_that_the_submodule_ignores_is_not_written_over_on_the_way_back() {
		// the way back to a branch and to a commit without one, which a tag holds
		for checkout in [&["checkout", "--quiet", "-b", "work"][..], &["checkout", "--quiet", "--detach"]] {
			let sandbox = Sandbox::new().allowing_local_clones();
			let outer = sandbox.with_cloned_submodule("inner");
			let inner = outer.join("inner");
			// a commit of the submodule with a file that the recorded commit doesn't have
			sandbox.git(&inner, checkout);
			sandbox.commit(&inner, "extra", "committed\n");
			sandbox.git(&inner, &["tag", "kept"]);
			assert_eq!(sandbox.update(&outer), Ok(Done::Updated(sandbox.entry(&outer))), "{checkout:?}");
			assert!(!inner.join("extra").exists(), "{checkout:?}");
			// since the update the name is ignored, and holds what no commit has
			let directory = PathBuf::from(sandbox.text(&inner, &["rev-parse", "--absolute-git-dir"]));
			fs::write(directory.join("info/exclude"), "extra\n").expect("written");
			fs::write(inner.join("extra"), "nowhere else\n").expect("written");
			let start = sandbox.snapshot(&inner);
			assert_eq!(
				sandbox.apply(&outer, Action::Undo(None)),
				Err(GitError::IgnoredInTheWay(PathBuf::from("extra"))),
				"{checkout:?}"
			);
			assert_eq!(sandbox.snapshot(&inner), start, "{checkout:?}");
		}
	}

	#[test]
	fn put_submodule_back_test_commit_without_a_branch_is_held_for_as_long_as_its_undo_is_offered() {
		let sandbox = Sandbox::new().allowing_local_clones();
		let outer = sandbox.with_cloned_submodule("inner");
		let inner = outer.join("inner");
		sandbox.commit(&inner, "mine", "made without a branch\n");
		let start = sandbox.snapshot(&inner);
		assert_eq!(sandbox.update(&outer), Ok(Done::Updated(sandbox.entry(&outer))));
		// nothing was changed since, and git only throws away what nothing holds
		sandbox.git(&inner, &["reflog", "expire", "--expire=now", "--all"]);
		sandbox.git(&inner, &["gc", "--quiet", "--prune=now"]);
		assert_eq!(sandbox.apply(&outer, Action::Undo(None)), Ok(Done::Undone(String::from("Update submodule inner"))));
		assert_eq!(sandbox.snapshot(&inner), start);
	}

	#[test]
	fn update_submodule_test_work_in_the_folder_that_a_submodule_had_before_a_pull_moved_it_is_not_left_behind() {
		let sandbox = Sandbox::new().allowing_local_clones();
		let outer = sandbox.with_cloned_submodule("inner");
		let inner = outer.join("inner");
		// a commit without a branch, and a staged version that is nowhere else, not even in the file
		sandbox.commit(&inner, "mine", "made without a branch\n");
		let mine = sandbox.text(&inner, &["rev-parse", "HEAD"]);
		fs::write(inner.join("file"), "staged\n").expect("written");
		sandbox.git(&inner, &["add", "--all"]);
		fs::write(inner.join("file"), "changed again\n").expect("written");
		// somebody else moves the submodule to another folder, where git goes on with the same kept repository
		let origin = sandbox.root().join("origin");
		sandbox.git(&origin, &["mv", "inner", "moved"]);
		sandbox.git(&origin, &["commit", "--quiet", "--message=moved"]);
		assert_eq!(sandbox.apply(&outer, Action::Pull(PullFrom::default())), Ok(Done::Pulled(sandbox.entry(&outer))));
		assert_eq!(sandbox.text(&inner, &["rev-parse", "HEAD"]), mine);
		assert_eq!(sandbox.staged(&inner, "file"), b"staged\n");
		assert_eq!(sandbox.update_moved(&outer), Err(GitError::WorkInFormerFolder(PathBuf::from("inner"))));
		assert_eq!(sandbox.text(&inner, &["rev-parse", "HEAD"]), mine);
		assert_eq!(sandbox.staged(&inner, "file"), b"staged\n");
	}

	#[test]
	fn update_submodule_test_name_that_differs_only_in_case_takes_no_repository_from_another_submodule() {
		let sandbox = Sandbox::new().allowing_local_clones();
		let outer = sandbox.with_cloned_submodule("inner");
		let inner = outer.join("inner");
		let recorded = sandbox.text(&inner, &["rev-parse", "HEAD"]);
		sandbox.commit(&inner, "mine", "made without a branch\n");
		let mine = sandbox.text(&inner, &["rev-parse", "HEAD"]);
		// a second submodule, whose repository this disk keeps in the folder of the first
		sandbox.record(&outer, b"other", &recorded);
		Sandbox::map(
			&outer,
			b"[submodule \"inner\"]\n\tpath = inner\n\turl = \"../inner origin\"\n\
			[submodule \"INNER\"]\n\tpath = other\n\turl = \"../inner origin\"\n",
		);
		let other = PathBuf::from("other");
		sandbox.apply(&outer, Action::InitializeSubmodule(other.clone())).expect("initialized");
		// whether it is refused or cloned to a place of its own, the first one is none of its business
		sandbox.apply(&outer, Action::UpdateSubmodule(other)).ok();
		assert_eq!(sandbox.submodules(&outer).remove(0).state, SubmoduleState::AtAnotherCommit(Some(mine)));
	}

	#[test]
	fn put_submodule_settings_back_test_settings_that_i_took_out_since_do_not_come_back() {
		let sandbox = Sandbox::new().allowing_local_clones();
		let outer = sandbox.with_submodule_in("inner");
		sandbox.git(&outer, &["config", "submodule.inner.ignore", "dirty"]);
		assert_eq!(
			sandbox.apply(&outer, Action::InitializeSubmodule(PathBuf::from("inner"))),
			Ok(Done::Initialized(sandbox.entry(&outer)))
		);
		// git's own way to let go of a submodule takes out everything the settings say about it
		sandbox.git(&outer, &["submodule", "--quiet", "deinit", "inner"]);
		let settings = sandbox.local_settings(&outer);
		assert!(!settings.contains("submodule.inner"), "{settings}");
		assert_eq!(
			sandbox.apply(&outer, Action::Undo(None)),
			Err(GitError::UndoStale(String::from("Initialize submodule inner")))
		);
		assert_eq!(sandbox.local_settings(&outer), settings);
	}

	#[test]
	fn initialize_submodule_test_address_that_names_a_program_once_it_is_resolved_is_asked_about() {
		let sandbox = Sandbox::new().allowing_local_clones();
		let outer = sandbox.with_submodule_in("inner");
		// an address over ssh with a short name for the host, which git joins with the one in the file
		sandbox.git(&outer, &["config", "remote.origin.url", "work:team/app.git"]);
		Sandbox::map_address(&outer, "../../:command");
		let settings = sandbox.local_settings(&outer);
		let initialize = Action::InitializeSubmodule(PathBuf::from("inner"));
		let refused = sandbox.apply(&outer, initialize);
		assert!(
			matches!(refused, Err(GitError::NamesPrograms(_))),
			"{refused:?} registered {}",
			sandbox.local_settings(&outer)
		);
		assert_eq!(sandbox.local_settings(&outer), settings);
		assert_eq!(sandbox.undoable(&outer), Ok(None));
	}

	#[test]
	fn update_submodule_test_commit_is_asked_for_by_its_hash_wherever_git_itself_would_ask() {
		// the only remote has another name, and a second remote is out of reach
		for change in [&["remote", "rename", "origin", "upstream"][..], &["remote", "add", "fork", "../nowhere"]] {
			let sandbox = Sandbox::new().allowing_local_clones();
			let outer = sandbox.with_cloned_submodule("inner");
			let inner = outer.join("inner");
			sandbox.git(&inner, change);
			// a commit that the remote keeps the way a pull request is kept, on none of its branches
			let remote = sandbox.root().join("inner origin");
			sandbox.git(&remote, &["checkout", "--quiet", "--detach"]);
			sandbox.commit(&remote, "file", "proposed\n");
			let proposed = sandbox.text(&remote, &["rev-parse", "HEAD"]);
			sandbox.git(&remote, &["update-ref", "refs/pull/1/head", "HEAD"]);
			sandbox.git(&remote, &["checkout", "--quiet", "main"]);
			sandbox.record(&outer, b"inner", &proposed);
			let updated = sandbox.update(&outer);
			let head = sandbox.text(&inner, &["rev-parse", "HEAD"]);
			// git's own update of the same submodule brings the commit
			sandbox.git(&outer, &["submodule", "--quiet", "update", "--checkout"]);
			assert_eq!(sandbox.text(&inner, &["rev-parse", "HEAD"]), proposed);
			assert_eq!(head, proposed, "{change:?}: {updated:?}");
		}
	}

	#[test]
	fn update_submodule_test_folder_whose_repository_is_the_one_around_it_does_not_wait_forever() {
		let sandbox = Sandbox::new().allowing_local_clones();
		let outer = sandbox.with_submodule_in("inner");
		// a repository that came in an archive can hold this file, and the update would then lock itself out
		fs::write(outer.join("inner/.git"), "gitdir: ../.git\n").expect("written");
		let start = sandbox.snapshot(&outer);
		let repository = sandbox.open(&outer);
		let running =
			std::thread::spawn(move || smol::block_on(repository.apply(Action::UpdateSubmodule(PathBuf::from("inner")))));
		for _ in 0..600 {
			if running.is_finished() {
				break;
			}
			std::thread::sleep(Duration::from_millis(50));
		}
		assert!(running.is_finished(), "the update waits for its own lock");
		let refused = running.join().expect("no panic");
		assert!(refused.is_err(), "{refused:?}");
		assert_eq!(sandbox.snapshot(&outer), start);
	}

	impl Sandbox {
		/// somebody else moves the submodule to the folder `moved`, and i pull that
		fn pull_a_move(&self, outer: &Path) {
			let origin = self.root().join("origin");
			self.git(&origin, &["mv", "inner", "moved"]);
			self.git(&origin, &["commit", "--quiet", "--message=moved"]);
			assert_eq!(self.apply(outer, Action::Pull(PullFrom::default())), Ok(Done::Pulled(self.entry(outer))));
		}

		fn update_moved(&self, outer: &Path) -> Result<Done, GitError> {
			self.apply(outer, Action::UpdateSubmodule(PathBuf::from("moved")))
		}

		/// a setting of a repository whose value is only known while the test runs
		fn put_setting(&self, folder: &Path, setting: &str, value: &OsStr) {
			let set = Invocation::git(Effect::Writes, folder, &["config"]).operand(setting);
			let outcome = self.run(set.expect("a name").value(value));
			assert!(outcome.succeeded(), "{}", String::from_utf8_lossy(&outcome.errors));
		}

		/// what the app keeps for undo in the repository of a submodule, each by the name of its reference
		fn pins_inside(&self, inner: &Path) -> Vec<String> {
			let pins = ["for-each-ref", "--format=%(refname)", "refs/gooey/undo"];
			let pins = self.text(inner, &pins);
			pins.lines().map(String::from).collect()
		}
	}

	#[test]
	fn check_former_folder_test_each_kind_of_work_alone_stops_the_update_until_a_branch_holds_it() {
		for work in ["commit", "staged", "changed"] {
			let sandbox = Sandbox::new().allowing_local_clones();
			let outer = sandbox.with_cloned_submodule("inner");
			let inner = outer.join("inner");
			match work {
				"commit" => sandbox.commit(&inner, "file", "mine\n"),
				"staged" => {
					fs::write(inner.join("file"), "mine\n").expect("written");
					sandbox.git(&inner, &["add", "--all"]);
				}
				_ => fs::write(inner.join("file"), "mine\n").expect("written"),
			}
			sandbox.pull_a_move(&outer);
			let start = sandbox.snapshot(&inner);
			assert_eq!(sandbox.update_moved(&outer), Err(GitError::WorkInFormerFolder(PathBuf::from("inner"))), "{work}");
			assert_eq!(sandbox.snapshot(&inner), start, "{work}");
			// what the message asks for is enough
			sandbox.git(&inner, &["checkout", "--quiet", "-b", "work"]);
			if work != "commit" {
				sandbox.commit(&inner, "file", "mine\n");
			}
			let mine = sandbox.text(&inner, &["rev-parse", "HEAD"]);
			assert_eq!(sandbox.update_moved(&outer), Ok(Done::Quietly), "{work}");
			assert_eq!(sandbox.state(&outer), SubmoduleState::AtRecordedCommit);
			assert_eq!(sandbox.text(&outer.join("moved"), &["rev-parse", "refs/heads/work"]), mine, "{work}");
		}
	}

	#[test]
	fn check_former_folder_test_folder_that_holds_nothing_of_the_submodule_does_not_stop_the_update() {
		for former in
			["untouched", "gone", "a file", "no repository", "a broken repository", "another repository", "outside"]
		{
			let sandbox = Sandbox::new().allowing_local_clones();
			let outer = sandbox.with_cloned_submodule("inner");
			let inner = outer.join("inner");
			sandbox.pull_a_move(&outer);
			let kept = outer.join(".git/modules/inner");
			match former {
				"untouched" => {}
				"gone" => fs::remove_dir_all(&inner).expect("removed"),
				"a file" => {
					fs::remove_dir_all(&inner).expect("removed");
					fs::write(&inner, "a file by now\n").expect("written");
				}
				"no repository" => fs::remove_file(inner.join(".git")).expect("removed"),
				"a broken repository" => {
					fs::write(inner.join(".git"), "gitdir: ../nowhere\n").expect("written");
				}
				"another repository" => {
					fs::remove_dir_all(&inner).expect("removed");
					fs::create_dir(&inner).expect("a folder");
					sandbox.git(&inner, &["init", "--quiet", "--initial-branch=main"]);
					fs::write(inner.join("other"), "not of the submodule\n").expect("written");
				}
				_ => {
					let origin = sandbox.root().join("origin");
					sandbox.put_setting(&kept, "core.worktree", origin.as_os_str());
				}
			}
			assert_eq!(sandbox.update_moved(&outer), Ok(Done::Quietly), "{former}");
			assert_eq!(sandbox.state(&outer), SubmoduleState::AtRecordedCommit, "{former}");
			// the kept repository names its folder the way git writes it, which survives a move of all of it
			assert_eq!(sandbox.text(&kept, &["config", "core.worktree"]), "../../../moved", "{former}");
		}
	}

	#[test]
	fn keep_for_another_test_submodule_offers_no_undo_of_its_own_and_lets_go_after_two_weeks() {
		let sandbox = Sandbox::new().allowing_local_clones();
		let (outer, inner) = sandbox.with_submodule_ahead();
		assert_eq!(sandbox.update(&outer), Ok(Done::Updated(sandbox.entry(&outer))));
		let inside = sandbox.opened_with(&inner, &[]);
		assert_eq!(smol::block_on(inside.apply(Action::Undo(None))), Ok(Done::NothingToUndo));
		let kept = sandbox.pins_inside(&inner);
		assert_eq!(kept.len(), 1, "{kept:?}");
		// the same entry and what it keeps, as if they were made fifteen days ago
		let id = kept[0].rsplit('/').next().expect("a number");
		let old = id.parse::<u64>().expect("a number") - 15 * 24 * 60 * 60 * 1_000_000;
		let undo = outer.join(".git/modules/inner/gooey/undo");
		fs::rename(undo.join(format!("{id:0>20}.retired")), undo.join(format!("{old:020}.retired"))).expect("renamed");
		let aged = format!("refs/gooey/undo/{old}");
		sandbox.git_with(&inner, &["update-ref"], &[OsStr::new(&aged), OsStr::new(&kept[0])]);
		sandbox.git_with(&inner, &["update-ref", "-d"], &[OsStr::new(&kept[0])]);
		sandbox.git(&inner, &["checkout", "--quiet", "--detach", "origin/main"]);
		assert_eq!(sandbox.update(&outer), Ok(Done::Updated(sandbox.entry(&outer))));
		let kept = sandbox.pins_inside(&inner);
		assert_eq!(kept.len(), 1, "{kept:?}");
		assert_ne!(kept[0], aged);
		assert_eq!(fs::read_dir(&undo).expect("the journal").count(), 1);
	}

	#[test]
	fn put_submodule_settings_back_test_lock_of_the_settings_leaves_the_undo_for_later() {
		let sandbox = Sandbox::new().allowing_local_clones();
		let outer = sandbox.with_submodule_in("inner");
		sandbox.git(&outer, &["config", "submodule.inner.ignore", "dirty"]);
		let settings = sandbox.local_settings(&outer);
		assert_eq!(
			sandbox.apply(&outer, Action::InitializeSubmodule(PathBuf::from("inner"))),
			Ok(Done::Initialized(sandbox.entry(&outer)))
		);
		let lock = outer.join(".git/config.lock");
		fs::write(&lock, b"").expect("a lock");
		let refused = sandbox.apply(&outer, Action::Undo(None));
		assert!(matches!(refused, Err(GitError::Refused(_))), "{refused:?}");
		assert!(lock.exists(), "a lock is nobody's to remove");
		// once whoever left the lock took it away, the way back is still known
		fs::remove_file(&lock).expect("removed");
		assert_eq!(sandbox.apply(&outer, Action::Undo(None)), Ok(Done::Undone(String::from("Initialize submodule inner"))));
		assert_eq!(sandbox.local_settings(&outer), settings);
	}

	#[test]
	fn initialize_submodule_test_resolved_address_that_was_asked_about_leaves_my_settings_and_can_be_allowed() {
		let sandbox = Sandbox::new().allowing_local_clones();
		let outer = sandbox.with_submodule_in("inner");
		sandbox.git(&outer, &["config", "remote.origin.url", "work:team/app.git"]);
		// settings of mine that initializing turns around or leaves
		sandbox.git(&outer, &["config", "submodule.inner.active", "false"]);
		sandbox.git(&outer, &["config", "submodule.inner.ignore", "dirty"]);
		Sandbox::map_address(&outer, "../../:command");
		let settings = sandbox.local_settings(&outer);
		let initialize = Action::InitializeSubmodule(PathBuf::from("inner"));
		let asked = Allowed {
			folder: outer.clone(),
			programs: vec![NamedProgram {
				setting: String::from("submodule.inner.url"),
				program: String::from("work::command"),
			}],
		};
		assert_eq!(sandbox.apply(&outer, initialize.clone()), Err(GitError::NamesPrograms(asked.clone())));
		assert_eq!(sandbox.local_settings(&outer), settings);
		let allowed = sandbox.opened_with(&outer, &[asked]);
		assert_eq!(smol::block_on(allowed.apply(initialize)), Ok(Done::Initialized(sandbox.entry(&outer))));
		assert_eq!(sandbox.text(&outer, &["config", "--local", "submodule.inner.url"]), "work::command");
	}

	#[test]
	fn default_remote_test_git_that_can_not_be_asked_still_asks_origin_for_the_commit() {
		// a git from before the question existed
		let old = "case \"$1\" in submodule--helper) echo 'usage: git submodule--helper <command>' >&2; exit 129;; esac\nexec git \"$@\"";
		let sandbox = Sandbox::with_program(old).allowing_local_clones();
		let outer = sandbox.with_cloned_submodule("inner");
		let remote = sandbox.root().join("inner origin");
		sandbox.git(&remote, &["checkout", "--quiet", "--detach"]);
		sandbox.commit(&remote, "file", "proposed\n");
		let proposed = sandbox.text(&remote, &["rev-parse", "HEAD"]);
		sandbox.git(&remote, &["update-ref", "refs/pull/1/head", "HEAD"]);
		sandbox.git(&remote, &["checkout", "--quiet", "main"]);
		sandbox.record(&outer, b"inner", &proposed);
		assert_eq!(sandbox.update(&outer), Ok(Done::Updated(sandbox.entry(&outer))));
		assert_eq!(sandbox.text(&outer.join("inner"), &["rev-parse", "HEAD"]), proposed);
	}

	#[test]
	fn update_submodule_test_settings_that_have_a_fetch_move_my_branches_are_followed_as_git_does() {
		let sandbox = Sandbox::new().allowing_local_clones();
		let outer = sandbox.with_cloned_submodule("inner");
		let inner = outer.join("inner");
		let mapping = "+refs/heads/*:refs/heads/*";
		sandbox.put_setting(&inner, "remote.origin.fetch", OsStr::new(mapping));
		let remote = sandbox.root().join("inner origin");
		sandbox.commit(&remote, "file", "3\n");
		let new = sandbox.text(&remote, &["rev-parse", "HEAD"]);
		sandbox.record(&outer, b"inner", &new);
		let branch = sandbox.text(&inner, &["rev-parse", "refs/heads/main"]);
		assert_ne!(branch, new);
		assert_eq!(sandbox.update(&outer), Ok(Done::Updated(sandbox.entry(&outer))));
		assert_eq!(sandbox.text(&inner, &["rev-parse", "HEAD"]), new);
		assert_eq!(sandbox.text(&inner, &["rev-parse", "refs/heads/main"]), new);
	}

	#[test]
	fn update_submodule_test_folder_whose_repository_is_another_tree_of_the_one_around_does_not_wait() {
		let sandbox = Sandbox::new().allowing_local_clones();
		let outer = sandbox.with_submodule_in("inner");
		sandbox.git(&outer, &["branch", "topic"]);
		let linked = sandbox.linked_tree(&outer, "linked", "topic");
		// all working trees of a repository have one lock, whichever of them the file names
		fs::write(linked.join("inner/.git"), "gitdir: ../../outer/.git\n").expect("written");
		let repository = sandbox.opened_with(&linked, &[]);
		let running =
			std::thread::spawn(move || smol::block_on(repository.apply(Action::UpdateSubmodule(PathBuf::from("inner")))));
		for _ in 0..600 {
			if running.is_finished() {
				break;
			}
			std::thread::sleep(Duration::from_millis(50));
		}
		assert!(running.is_finished(), "the update waits for its own lock");
		assert_eq!(running.join().expect("no panic"), Err(GitError::WorkingTreeElsewhere));
	}

	#[test]
	fn update_submodule_test_bytes_that_git_does_not_see_as_a_change_are_never_written_over() {
		let sandbox = Sandbox::new().allowing_local_clones();
		let (outer, inner) = sandbox.with_submodule_ahead();
		let tip = sandbox.text(&inner, &["rev-parse", "HEAD"]);
		let directory = outer.join(".git/modules/inner");
		// what the file holds after the first line is stripped before git compares it
		let strip = OsStr::new("head -n 1");
		sandbox.put_setting(&inner, "filter.strip.clean", strip);
		fs::write(directory.join("info/attributes"), "file filter=strip\n").expect("written");
		let asked = sandbox.submodules(&outer).remove(0).state;
		let SubmoduleState::CanNotBeRead(GitError::NamesPrograms(allowed)) = asked else {
			panic!("the program needs permission: {asked:?}")
		};
		let repository = sandbox.opened_with(&outer, &[allowed]);
		let apply = |action: Action| smol::block_on(repository.apply(action));
		let update = || Action::UpdateSubmodule(PathBuf::from("inner"));
		// no copy of it is kept, and an undo that said it is done would have lost the second line
		fs::write(inner.join("file"), "2\nnowhere else\n").expect("written");
		let hidden = GitError::HiddenInTheWay(PathBuf::from("file"));
		assert_eq!(apply(update()), Err(hidden.clone()));
		assert_eq!(sandbox.text(&inner, &["rev-parse", "HEAD"]), tip);
		assert_eq!(sandbox.undoable(&outer), Ok(None));
		fs::write(inner.join("file"), "2\n").expect("written");
		assert_eq!(apply(update()), Ok(Done::Updated(sandbox.entry(&outer))));
		// and the same on the way back, which can be gone once the line is somewhere else
		fs::write(inner.join("file"), "1\nnowhere else\n").expect("written");
		assert_eq!(apply(Action::Undo(None)), Err(hidden));
		assert_eq!(fs::read(inner.join("file")).expect("still there"), b"1\nnowhere else\n");
		fs::write(inner.join("file"), "1\n").expect("written");
		assert_eq!(apply(Action::Undo(None)), Ok(Done::Undone(String::from("Update submodule inner"))));
		assert_eq!(sandbox.text(&inner, &["rev-parse", "HEAD"]), tip);
	}

	#[test]
	fn put_submodule_back_test_undo_that_could_not_stage_again_can_be_tried_again() {
		// a git that can't put the index back while the flag is there
		let failing = "case \"$*\" in \"read-tree -m -u\"*) [ -e \"$HOME/fails\" ] && exit 1;; esac\n\
			exec git \"$@\"";
		let sandbox = Sandbox::with_program(failing).allowing_local_clones();
		let (outer, inner) = sandbox.with_submodule_ahead();
		// the staged version is the recorded one, so it leaves the index with the update
		fs::write(inner.join("file"), "1\n").expect("written");
		sandbox.git(&inner, &["add", "--all"]);
		let start = sandbox.snapshot(&inner);
		assert_eq!(sandbox.update(&outer), Ok(Done::Updated(sandbox.entry(&outer))));
		let updated = sandbox.snapshot(&inner);
		let flag = sandbox.root().join("home/fails");
		fs::write(&flag, b"").expect("a flag");
		let refused = sandbox.apply(&outer, Action::Undo(None));
		assert!(matches!(refused, Err(GitError::Refused(_))), "{refused:?}");
		assert_eq!(sandbox.snapshot(&inner), updated);
		fs::remove_file(&flag).expect("removed");
		assert_eq!(sandbox.apply(&outer, Action::Undo(None)), Ok(Done::Undone(String::from("Update submodule inner"))));
		assert_eq!(sandbox.snapshot(&inner), start);
	}

	#[test]
	fn inside_test_repository_around_is_known_in_another_spelling_as_well() {
		let sandbox = Sandbox::new().allowing_local_clones();
		let outer = sandbox.with_submodule_in("inner");
		// on a disk that takes the two for one, git repeats the folder as the file spells it
		fs::write(outer.join("inner/.git"), "gitdir: ../.GIT\n").expect("written");
		let state = sandbox.state(&outer);
		if outer.join(".GIT").exists() {
			assert_eq!(state, SubmoduleState::CanNotBeRead(GitError::WorkingTreeElsewhere));
		} else {
			assert!(matches!(state, SubmoduleState::CanNotBeRead(GitError::Refused(_))), "{state:?}");
		}
	}

	#[test]
	fn keep_for_another_test_what_was_staged_before_the_first_commit_outlives_a_cleanup() {
		let sandbox = Sandbox::new().allowing_local_clones();
		let outer = sandbox.with_submodule_in("inner");
		let inner = outer.join("inner");
		sandbox.git(&inner, &["init", "--quiet", "--initial-branch=mine"]);
		sandbox.git(&inner, &["remote", "add", "origin", "../../inner origin"]);
		fs::write(inner.join("mine"), "staged\n").expect("written");
		sandbox.git(&inner, &["add", "--all"]);
		let start = sandbox.snapshot(&inner);
		assert_eq!(sandbox.update(&outer), Ok(Done::Updated(sandbox.entry(&outer))));
		sandbox.git(&inner, &["reflog", "expire", "--expire=now", "--all"]);
		sandbox.git(&inner, &["gc", "--quiet", "--prune=now"]);
		assert_eq!(sandbox.apply(&outer, Action::Undo(None)), Ok(Done::Undone(String::from("Update submodule inner"))));
		assert_eq!(sandbox.snapshot(&inner), start);
	}

	#[test]
	fn put_submodule_settings_back_test_name_with_an_accent_of_two_signs_can_be_taken_back() {
		let sandbox = Sandbox::new().allowing_local_clones();
		let outer = sandbox.with_submodule_in("cafe\u{301}");
		// git writes this into every new repository on a mac
		sandbox.git(&outer, &["config", "core.precomposeUnicode", "true"]);
		let start = sandbox.local_settings(&outer);
		let initialize = Action::InitializeSubmodule(PathBuf::from("cafe\u{301}"));
		let done = sandbox.apply(&outer, initialize);
		assert!(matches!(done, Ok(Done::Initialized(_))), "{done:?}");
		let set = sandbox.local_settings(&outer);
		assert!(set.contains("submodule.cafe\u{301}.url"), "{set}");
		assert_eq!(
			sandbox.apply(&outer, Action::Undo(None)),
			Ok(Done::Undone(String::from("Initialize submodule cafe\u{301}")))
		);
		assert_eq!(sandbox.local_settings(&outer), start);
	}

	#[test]
	fn put_submodule_settings_back_test_entry_of_an_older_version_goes_on_where_its_undo_stopped() {
		let sandbox = Sandbox::with_program(
			"case \" $* \" in *' config --local --add '*active*) [ -e ../armed ] && rm ../armed && exit 1;; esac\nexec git \"$@\"",
		);
		let outer = sandbox.committed("older", &[("file", b"1\n")]);
		let commit = sandbox.text(&outer, &["rev-parse", "HEAD"]);
		sandbox.record(&outer, b"inner", &commit);
		Sandbox::map(&outer, b"[submodule \"inner\"]\n\tpath = inner\n\turl = http://127.0.0.1:1/inner.git\n");
		let address = "http://somebody:HUNTER2@127.0.0.1:1/inner.git";
		sandbox.git(&outer, &["config", "submodule.inner.url", address]);
		sandbox.git(&outer, &["config", "submodule.inner.active", "false"]);
		let settings = sandbox.local_settings(&outer);
		let initialize = Action::InitializeSubmodule(PathBuf::from("inner"));
		let done = sandbox.apply(&outer, initialize);
		assert!(done.is_ok(), "{done:?}");
		// an older version wrote each setting down as a list, with its password
		let id = sandbox.entry(&outer);
		let file = outer.join(format!(".git/gooey/undo/{id:020}.json"));
		let mut entry = serde_json::from_slice::<serde_json::Value>(&fs::read(&file).expect("read")).expect("an entry");
		for (state, active) in [("before", "false"), ("after", "true")] {
			let listed = [("url", address), ("active", active)];
			let listed = listed.map(|(name, value)| serde_json::json!([name, value.as_bytes()]));
			let state = entry[state].as_object_mut().expect("a state");
			let (_, inner) = state.iter_mut().next().expect("a kind of state");
			inner["settings"] = serde_json::json!(listed);
		}
		entry.as_object_mut().expect("an entry").remove("own");
		fs::write(&file, serde_json::to_vec(&entry).expect("json")).expect("written");
		fs::write(sandbox.root().join("armed"), b"").expect("written");
		let first = sandbox.apply(&outer, Action::Undo(None));
		assert!(!sandbox.root().join("armed").exists(), "{first:?}");
		let second = sandbox.apply(&outer, Action::Undo(None));
		assert_eq!(second, Ok(Done::Undone(String::from("Initialize submodule inner"))), "{first:?}");
		assert_eq!(sandbox.local_settings(&outer), settings);
	}

	#[test]
	fn put_submodule_settings_back_test_undo_that_was_cut_off_before_it_took_a_setting_out_can_be_tried_again() {
		let sandbox = Sandbox::with_program(
			"case \"$*\" in *--remove-section*) [ -e ../armed ] && rm ../armed && : > ../dead && exec sleep 20;; esac\nexec git \"$@\"",
		)
		.allowing_local_clones();
		let outer = sandbox.with_submodule_in("inner");
		let start = sandbox.local_settings(&outer);
		let initialize = Action::InitializeSubmodule(PathBuf::from("inner"));
		let done = sandbox.apply(&outer, initialize);
		assert!(matches!(done, Ok(Done::Initialized(_))), "{done:?}");
		fs::write(sandbox.root().join("armed"), b"").expect("written");
		sandbox.cut_off(&outer, Action::Undo(None));
		assert_eq!(sandbox.apply(&outer, Action::Undo(None)), Ok(Done::Undone(String::from("Initialize submodule inner"))));
		assert_eq!(sandbox.local_settings(&outer), start);
	}
}
