use {
	crate::{
		command::Age,
		git::{Allowed, Identity},
		github::HostedOrder,
		repository::{Folder, Repositories},
	},
	gpui::{App, AppContext, Global, Task},
	serde::{Deserialize, Deserializer, Serialize},
	serde_json::value::RawValue,
	std::{
		collections::{BTreeMap, BTreeSet},
		fmt::{self, Display, Formatter},
		fs::{self, OpenOptions},
		io::{self, ErrorKind, Write},
		mem,
		os::unix::fs::OpenOptionsExt,
		path::{Path, PathBuf},
		sync::{Arc, Mutex, MutexGuard, PoisonError},
		time::Duration,
	},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SettingsError {
	Read(ErrorKind),
	Write(ErrorKind),
	/// the file is not what the app wrote, and it was kept beside the new one instead of being overwritten, under
	/// the first of its names that was free
	Broken(u32),
}

impl SettingsError {
	/// what a damaged file is kept under, where the first one has no number
	fn extension(number: u32) -> String {
		match number {
			1 => String::from("json.broken"),
			_ => format!("json.broken-{number}"),
		}
	}
}

impl Display for SettingsError {
	fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
		match self {
			Self::Read(kind) => write!(formatter, "Couldn't read Gooey's settings: {kind}"),
			Self::Write(kind) => write!(formatter, "Couldn't save Gooey's settings: {kind}"),
			Self::Broken(number) => write!(
				formatter,
				"Gooey's settings file was damaged, so Gooey started with fresh settings. The old file is kept as settings.{}",
				Self::extension(*number)
			),
		}
	}
}

impl std::error::Error for SettingsError {}

/// how the files of a working copy are listed
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum FileView {
	/// the changed files, each with its whole name
	#[default]
	List,
	/// the changed files in their folders
	Tree,
	/// every file of the repository in its folder, changed or not
	AllFiles,
}

impl FileView {
	/// the same files in their folders
	pub fn as_tree(self) -> Self {
		match self {
			Self::List => Self::Tree,
			Self::Tree | Self::AllFiles => self,
		}
	}

	/// with the files that have no change, or without them, which only a tree can show
	pub fn with_unchanged_toggled(self) -> Option<Self> {
		match self {
			Self::List => None,
			Self::Tree => Some(Self::AllFiles),
			Self::AllFiles => Some(Self::Tree),
		}
	}
}

/// how often the app fetches without being asked
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum FetchInterval {
	FiveMinutes,
	#[default]
	TenMinutes,
	ThirtyMinutes,
	SixtyMinutes,
	Never,
}

impl FetchInterval {
	pub const ALL: [Self; 5] =
		[Self::FiveMinutes, Self::TenMinutes, Self::ThirtyMinutes, Self::SixtyMinutes, Self::Never];

	pub fn duration(self) -> Option<Duration> {
		let minutes = match self {
			Self::FiveMinutes => 5,
			Self::TenMinutes => 10,
			Self::ThirtyMinutes => 30,
			Self::SixtyMinutes => 60,
			Self::Never => return None,
		};
		Some(Duration::from_secs(minutes * 60))
	}
}

impl Display for FetchInterval {
	fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
		formatter.write_str(match self {
			Self::FiveMinutes => "Every 5 Minutes",
			Self::TenMinutes => "Every 10 Minutes",
			Self::ThirtyMinutes => "Every 30 Minutes",
			Self::SixtyMinutes => "Every 60 Minutes",
			Self::Never => "Never",
		})
	}
}

/// how long what was done can be undone, which is never shorter than it was before there was a choice
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum UndoKept {
	#[default]
	TwoWeeks,
	Month,
	Quarter,
	Year,
}

impl UndoKept {
	pub const ALL: [Self; 4] = [Self::TwoWeeks, Self::Month, Self::Quarter, Self::Year];

	pub fn duration(self) -> Duration {
		let days = match self {
			Self::TwoWeeks => 14,
			Self::Month => 30,
			Self::Quarter => 90,
			Self::Year => 365,
		};
		Duration::from_secs(days * 24 * 60 * 60)
	}

	/// a length that this app does not know, as a newer one or a slip of the hand writes it, is the longest one,
	/// because a shorter one than i chose lets go of copies that may be the only ones
	/// giving up on the whole file would take every other setting with it
	fn read<'file, From: Deserializer<'file>>(file: From) -> Result<Self, From::Error> {
		// taken as it is written, because a number that is too large for any number can't even be read as one
		let written = Box::<RawValue>::deserialize(file)?;
		Ok(serde_json::from_str(written.get()).unwrap_or(Self::Year))
	}
}

impl Display for UndoKept {
	/// the length as it stands in a sentence, and with `#` as the choice in a menu
	fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
		let (in_a_sentence, in_a_menu) = match self {
			Self::TwoWeeks => ("14 days", "14 Days"),
			Self::Month => ("30 days", "30 Days"),
			Self::Quarter => ("90 days", "90 Days"),
			Self::Year => ("a year", "1 Year"),
		};
		formatter.write_str(match formatter.alternate() {
			true => in_a_menu,
			false => in_a_sentence,
		})
	}
}

/// what stays as i left it in the dialogs, whatever became of the dialog: the ticks, and what is open
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Ticks {
	/// changes that were put aside come back once what they were put aside for is done
	pub reapplies: bool,
	/// a new branch is checked out
	pub checks_out: bool,
	/// a pull makes my commits anew on top of the fetched ones
	pub rebases: bool,
	/// a fetch clears away the remote branches that are gone on the remote
	pub prunes: bool,
	/// files that git doesn't track are put aside with the changes
	pub untracked: bool,
	/// a stash goes once its changes are back in the files
	pub deletes: bool,
	/// what was staged when it was put aside is staged again
	pub restages: bool,
	/// the activity window leaves out the commands that only read
	pub hides_reads: bool,
	/// a merge makes a commit of its own also where the branch could just move on
	pub merge_commits: bool,
	/// the options of a push are open under their heading
	pub push_options: bool,
	/// a clone and a new repository are made with jj
	pub uses_jj: bool,
}

impl Default for Ticks {
	fn default() -> Self {
		Self {
			reapplies: false,
			checks_out: true,
			rebases: false,
			prunes: false,
			untracked: false,
			deletes: true,
			restages: false,
			hides_reads: true,
			merge_commits: true,
			push_options: false,
			uses_jj: false,
		}
	}
}

impl Global for Ticks {}

/// what has git run a hook that i can have it leave out
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Hooked {
	Commit,
	Push,
	Publish,
}

/// what the app remembers between launches
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Settings {
	/// the programs that i let git run, for each repository whose own config names some
	#[serde(default)]
	pub allowed: Vec<Allowed>,
	/// the folders of branches that i opened or closed, for each repository where i did
	/// each folder by the heading it stands under and its whole name, as in `Branches/feature/search`
	#[serde(default)]
	pub folders: BTreeMap<PathBuf, BTreeSet<String>>,
	/// how the files of the working copy are listed, for each repository where that is not the plain list
	#[serde(default)]
	pub views: BTreeMap<PathBuf, FileView>,
	/// what leaves the hooks out, for each repository where i ticked that
	#[serde(default)]
	pub skipped_hooks: BTreeMap<PathBuf, BTreeSet<Hooked>>,
	/// whether i ticked that i don't want to be asked again before lines of a diff are thrown away
	#[serde(default)]
	pub lines_unasked: bool,
	/// whether i ticked off that the app looks for a newer version of itself
	#[serde(default)]
	pub skips_updates: bool,
	/// the repositories that the app lists, and the folder that new ones go into
	#[serde(default)]
	pub repositories: Repositories,
	/// the names and emails that i commit under, each with the key that signs for it if it has one of its own
	/// which one a repository uses, and which one is the default, is not kept here: git's own settings say it
	#[serde(default)]
	pub identities: Vec<Identity>,
	#[serde(default)]
	pub ticks: Ticks,
	#[serde(default)]
	pub fetches: FetchInterval,
	/// what the notification center of macos is not told, where a file from before there was a choice has one
	/// switch for all of it
	#[serde(default, alias = "notifications_off", deserialize_with = "Silenced::read")]
	pub silenced: BTreeSet<Notification>,
	/// the git that i chose, and none where the app takes the first one on its search path
	#[serde(default)]
	pub git: Option<PathBuf>,
	/// the jj that i chose, and none where the app takes the first one that it finds
	#[serde(default)]
	pub jj: Option<PathBuf>,
	/// whether i ticked off that edited files go into the current change of jj without a click on refresh
	#[serde(default)]
	pub saves_when_asked: bool,
	/// the folder of the openssh that i chose, and none where the app takes the first one on its search path
	#[serde(default)]
	pub openssh: Option<PathBuf>,
	#[serde(default, deserialize_with = "UndoKept::read")]
	pub undo_kept: UndoKept,
	/// how old a day of the activity log gets before it is cleared, and none where the log is kept forever
	#[serde(default, deserialize_with = "Age::read")]
	pub log_kept: Option<Age>,
	/// the order that the repositories on github stand in, for every owner
	#[serde(default)]
	pub hosted_order: HostedOrder,
}

/// what i can be told in the notification center of macos
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Notification {
	NewCommits,
	NewBranches,
	Done,
	Failed,
}

impl Notification {
	pub const ALL: [Self; 4] = [Self::NewCommits, Self::NewBranches, Self::Done, Self::Failed];
}

impl Display for Notification {
	fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
		formatter.write_str(match self {
			Self::NewCommits => "When new commits were fetched",
			Self::NewBranches => "When new branches were fetched",
			Self::Done => "When a fetch, pull or push finished",
			Self::Failed => "When an operation failed",
		})
	}
}

/// how a file says what is not told
#[derive(Deserialize)]
#[serde(untagged)]
enum Silenced {
	All(bool),
	Each(BTreeSet<Notification>),
}

impl Silenced {
	fn read<'file, From: Deserializer<'file>>(file: From) -> Result<BTreeSet<Notification>, From::Error> {
		Ok(match Self::deserialize(file)? {
			Self::All(true) => BTreeSet::from(Notification::ALL),
			Self::All(false) => BTreeSet::new(),
			Self::Each(silenced) => silenced,
		})
	}
}

impl Settings {
	/// fresh settings for a file that is there and says nothing that can be used, so that nobody knows how long
	/// undo was kept: only the longest length lets go of nothing that the lost choice would have kept
	fn unread() -> Self {
		Self { undo_kept: UndoKept::Year, ..Self::default() }
	}

	/// the settings that hold right now, which are fresh ones until the app has shared any
	pub fn current(cx: &App) -> Self {
		let file = cx.try_global::<SettingsFile>();
		file.map(SettingsFile::newest).unwrap_or_default()
	}

	/// whether a folder in the sidebar of a repository was opened or closed against the way it starts out
	pub fn is_toggled(&self, repository: &Path, folder: &str) -> bool {
		let toggled = self.folders.get(repository);
		toggled.is_some_and(|toggled| toggled.contains(folder))
	}

	/// opens a folder that is closed and closes one that is open, and remembers it
	pub fn toggle(&mut self, repository: &Path, folder: &str) {
		let toggled = self.folders.entry(repository.to_path_buf()).or_default();
		if !toggled.remove(folder) {
			toggled.insert(String::from(folder));
		}
		// a repository where everything is as it starts out needs no entry
		self.folders.retain(|_, toggled| !toggled.is_empty());
	}

	pub fn view(&self, repository: &Path) -> FileView {
		self.views.get(repository).copied().unwrap_or_default()
	}

	pub fn set_view(&mut self, repository: &Path, view: FileView) {
		// a repository that is listed as every one starts out needs no entry
		if view == FileView::default() {
			self.views.remove(repository);
		} else {
			self.views.insert(repository.to_path_buf(), view);
		}
	}

	pub fn skip_hooks(&mut self, repository: &Path, hooked: Hooked, skips: bool) {
		let skipped = self.skipped_hooks.entry(repository.to_path_buf()).or_default();
		match skips {
			true => skipped.insert(hooked),
			false => skipped.remove(&hooked),
		};
		// a repository where every hook runs needs no entry
		self.skipped_hooks.retain(|_, skipped| !skipped.is_empty());
	}

	/// has every hook run again in a folder and in the folders inside it, because something new stands there now, and
	/// what i ticked was about the hooks of what stood there before
	pub fn forget_hooks(&mut self, folder: &Path) {
		self.skipped_hooks.retain(|repository, _| !repository.starts_with(folder));
	}

	/// hands on what is kept under the folder of a repository to the folder that it went to, and with it what
	/// is kept under the folders inside, where a submodule or a working tree is a repository of its own
	/// what was kept at the new place or inside it for a repository that stood there before is not for this
	/// one, least of all the programs it was allowed to run
	pub fn rekey(&mut self, from: &Path, to: &Path) {
		self.allowed.retain(|allowed| !allowed.folder.starts_with(to));
		for allowed in &mut self.allowed {
			if let Some(arrived) = Folder::carried(&allowed.folder, from, to) {
				allowed.folder = arrived;
			}
		}
		Self::carry(&mut self.folders, from, to);
		Self::carry(&mut self.views, from, to);
		Self::carry(&mut self.skipped_hooks, from, to);
	}

	/// the same for one thing that is kept by the folder of its repository
	fn carry<Kept>(all: &mut BTreeMap<PathBuf, Kept>, from: &Path, to: &Path) {
		let kept = mem::take(all).into_iter();
		let kept = kept.filter(|(folder, _)| !folder.starts_with(to));
		let carried = kept.map(|(folder, kept)| {
			let arrived = Folder::carried(&folder, from, to);
			(arrived.unwrap_or(folder), kept)
		});
		*all = carried.collect();
	}

	/// the settings in a file, or fresh ones when the app never saved any
	pub fn load(file: &Path) -> Result<Self, SettingsError> {
		let json = match fs::read(file) {
			Ok(json) => json,
			Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Self::default()),
			Err(error) => return Err(SettingsError::Read(error.kind())),
		};
		match serde_json::from_slice::<Self>(&json) {
			Ok(mut settings) => {
				settings.repositories.adopt_groups();
				Ok(settings)
			}
			Err(_) => {
				// the next save must not destroy what a person might still repair by hand, and neither must the
				// damage after this one
				let kept = |number| file.with_extension(SettingsError::extension(number));
				let mut number = 1;
				while kept(number).exists() {
					number += 1;
				}
				fs::rename(file, kept(number)).map_err(|error| SettingsError::Write(error.kind()))?;
				Err(SettingsError::Broken(number))
			}
		}
	}

	/// the whole file is replaced in one step, so a crash leaves the old settings or the new ones, never half
	pub fn save(&self, file: &Path) -> Result<(), SettingsError> {
		let failed = |error: io::Error| SettingsError::Write(error.kind());
		if let Some(folder) = file.parent() {
			fs::create_dir_all(folder).map_err(failed)?;
		}
		// a permission is asked for anew where remembering it would write a password down
		let kept = Self { allowed: Vec::from_iter(self.allowed.iter().map(Allowed::without_secrets)), ..self.clone() };
		let json = serde_json::to_vec_pretty(&kept).map_err(|error| failed(io::Error::from(error)))?;
		let unfinished = file.with_extension("json.unfinished");
		let mut written =
			OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&unfinished).map_err(failed)?;
		written.write_all(&json).map_err(failed)?;
		written.sync_all().map_err(failed)?;
		fs::rename(&unfinished, file).map_err(failed)
	}
}

/// the settings of the running app and the one way to their file, which every window shares
#[derive(Clone)]
pub struct SettingsFile {
	path: PathBuf,
	/// what was asked for last, which the disk can be behind of
	newest: Arc<Mutex<Settings>>,
	/// what the disk holds, locked for as long as it is written so that no older settings end up over newer ones
	saved: Arc<smol::lock::Mutex<Settings>>,
	/// the damage that the file had when the app started, until somebody has said so
	damaged: Arc<Mutex<Option<SettingsError>>>,
}

/// set again after every change, which is how all open windows hear of it
impl Global for SettingsFile {}

impl SettingsFile {
	/// the file at a path, or an error when it exists and could not be read, because a save would then destroy it
	pub fn open(path: PathBuf) -> Result<Self, SettingsError> {
		match Settings::load(&path) {
			// the damaged file was moved aside, so the next save is safe
			Err(damage @ SettingsError::Broken(_)) => {
				// the disk holds no file now, which is what fresh settings stand for
				let file = Self { damaged: Arc::new(Mutex::new(Some(damage))), ..Self::new(path, Settings::default()) };
				// nobody knows how long undo was kept, so it is the longest length, written at once because the
				// start after this one would find no file, which means the shortest
				// a disk that refuses it is asked again by the next save
				file.edit(|settings| *settings = Settings::unread());
				smol::block_on(file.save()).ok();
				Ok(file)
			}
			loaded => Ok(Self::new(path, loaded?)),
		}
	}

	/// the file at a path, with the settings that were just loaded from it
	fn new(path: PathBuf, loaded: Settings) -> Self {
		Self {
			path,
			newest: Arc::new(Mutex::new(loaded.clone())),
			saved: Arc::new(smol::lock::Mutex::new(loaded)),
			damaged: Arc::default(),
		}
	}

	/// settings of nobody, for a list that works while the real file can't be read
	/// no save of them ever succeeds, because nothing can stand below this name
	pub fn nowhere() -> Self {
		Self::new(PathBuf::from("/dev/null/settings.json"), Settings::unread())
	}

	/// what the first window has to say about the file, and no window after it
	pub fn take_damage(&self) -> Option<SettingsError> {
		let mut damaged = self.damaged.lock().unwrap_or_else(PoisonError::into_inner);
		damaged.take()
	}

	/// a panic elsewhere can't leave settings half changed, because they are only ever replaced as a whole
	fn locked(&self) -> MutexGuard<'_, Settings> {
		self.newest.lock().unwrap_or_else(PoisonError::into_inner)
	}

	/// where the settings are kept, for what the app keeps beside them
	pub fn path(&self) -> &Path {
		&self.path
	}

	pub fn newest(&self) -> Settings {
		self.locked().clone()
	}

	/// changes what the next save writes, without waiting for the disk, and on top of what a move or another
	/// window has written there since the settings were looked at
	pub fn edit<Answer>(&self, change: impl FnOnce(&mut Settings) -> Answer) -> Answer {
		let mut newest = self.locked();
		let mut changed = newest.clone();
		let answer = change(&mut changed);
		*newest = changed;
		answer
	}

	/// changes the settings in every open window at once, and writes them down away from the window, which a slow
	/// disk must not hold up
	pub fn edit_everywhere(&self, change: impl FnOnce(&mut Settings), cx: &mut App) -> Task<Result<(), SettingsError>> {
		self.edit(change);
		cx.set_global(self.clone());
		let file = self.clone();
		cx.background_spawn(async move { file.save().await })
	}

	/// whether i ticked that the hooks are left out of something in a repository
	pub fn skips_hooks(repository: &Path, hooked: Hooked, cx: &App) -> bool {
		cx.try_global::<Self>().is_some_and(|file| {
			let settings = file.locked();
			let skipped = settings.skipped_hooks.get(repository);
			skipped.is_some_and(|skipped| skipped.contains(&hooked))
		})
	}

	/// remembers how i left that box, in every window at once
	/// what the disk refuses holds until the app quits, and the next change that a window saves says so
	pub fn skip_hooks(repository: &Path, hooked: Hooked, skips: bool, cx: &mut App) {
		if let Some(file) = cx.try_global::<Self>().cloned() {
			let change = |settings: &mut Settings| settings.skip_hooks(repository, hooked, skips);
			file.edit_everywhere(change, cx).detach();
		}
	}

	/// the same for a folder where something new stands
	pub fn forget_hooks(folder: &Path, cx: &mut App) {
		if let Some(file) = cx.try_global::<Self>().cloned() {
			let change = |settings: &mut Settings| settings.forget_hooks(folder);
			file.edit_everywhere(change, cx).detach();
		}
	}

	/// brings the disk up to date, where of many saves that wait for a slow disk the first one does it for all
	pub async fn save(&self) -> Result<(), SettingsError> {
		let mut saved = self.saved.lock().await;
		let newest = self.newest();
		if *saved != newest {
			newest.save(&self.path)?;
			*saved = newest;
		}
		Ok(())
	}

	/// makes a change that something waits for until it is on disk, such as a move that takes the old folder of a
	/// repository away once the list names the new one
	/// a change that is refused or that can't be saved is no change, except one that is only refused on top of what a
	/// click brought while the disk was busy: the app has none of it, and the disk holds it until the save of that click
	pub async fn change<Refusal: From<SettingsError>>(
		&self,
		change: impl Fn(&mut Settings) -> Result<(), Refusal>,
	) -> Result<(), Refusal> {
		let mut saved = self.saved.lock().await;
		let mut changed = self.newest();
		change(&mut changed)?;
		changed.save(&self.path)?;
		*saved = changed;
		// a click can have brought newer settings while the disk was busy, which get the change as well
		let mut newest = self.locked();
		let mut changed = newest.clone();
		change(&mut changed)?;
		*newest = changed;
		Ok(())
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{FetchInterval, FileView, Hooked, Notification, Settings, SettingsError, SettingsFile, Ticks, UndoKept},
		crate::{
			git::{Allowed, Identity, NamedProgram, SigningKey},
			github::HostedOrder,
			repository::{Folder, Repositories, Unusable},
			sandbox::Sandbox,
		},
		gpui::TestAppContext,
		std::{
			cell::Cell,
			collections::{BTreeMap, BTreeSet},
			fs::{self, OpenOptions},
			os::unix::fs::PermissionsExt,
			path::{Path, PathBuf},
			process::Command,
			thread,
			time::Duration,
		},
	};

	impl Settings {
		fn sample() -> Self {
			let program =
				NamedProgram { setting: String::from("filter.crypt.clean"), program: String::from("git-crypt clean") };
			Self {
				allowed: vec![Allowed { folder: PathBuf::from("/a folder/with ünï cödé"), programs: vec![program] }],
				git: Some(PathBuf::from("/a folder/with ünï cödé/git")),
				..Self::default()
			}
		}
	}

	impl SettingsFile {
		/// what a click of mine leaves for the next save
		pub fn replace(&self, settings: Settings) {
			self.edit(|newest| *newest = settings);
		}
	}

	#[test]
	fn load_test_first_launch_and_a_restart() {
		let sandbox = Sandbox::new();
		let file = sandbox.root().join("support/Gooey/settings.json");
		assert_eq!(Settings::load(&file), Ok(Settings::default()), "no file yet is not an error");
		Settings::sample().save(&file).expect("saved, with its folder created");
		assert_eq!(Settings::load(&file), Ok(Settings::sample()));
		assert_eq!(fs::metadata(&file).expect("metadata").permissions().mode() & 0o777, 0o600);
	}

	#[test]
	fn load_test_damaged_file_is_kept_and_not_silently_replaced() {
		let sandbox = Sandbox::new();
		let file = sandbox.root().join("settings.json");
		let mut damages = [
			&b"{\"allowed\": [{\"folder\""[..],
			b"",
			b"\xFF\xFE",
			b"[1, 2]",
			// a default folder that starts nowhere, as only a hand can have written it
			b"{\"repositories\": {\"listed\": [], \"default_folder\": \"Repositories\"}}",
		];
		for (damage, name) in damages.iter().zip([
			"settings.json.broken",
			"settings.json.broken-2",
			"settings.json.broken-3",
			"settings.json.broken-4",
			"settings.json.broken-5",
		]) {
			fs::write(&file, damage).expect("write");
			let said = Settings::load(&file).expect_err("damaged").to_string();
			assert!(said.ends_with(&format!(" is kept as {name}")), "{said}");
			// and the file that i am sent to is the one that was damaged just now
			let kept = fs::read(sandbox.root().join(name));
			assert_eq!(kept.expect("the damaged file is kept"), *damage);
			assert_eq!(Settings::load(&file), Ok(Settings::default()), "after that the app starts fresh");
		}
		// the first damaged file may hold the only copy of the list, so no later one takes its place
		let files = fs::read_dir(sandbox.root()).expect("the folder");
		let files = files.map(|file| file.expect("a file"));
		let kept = files.filter(|file| {
			let name = file.file_name();
			name.to_string_lossy().starts_with("settings.json.broken")
		});
		let mut kept = Vec::from_iter(kept.map(|file| fs::read(file.path()).expect("readable")));
		kept.sort();
		damages.sort();
		assert_eq!(kept, damages);
	}

	#[test]
	fn load_test_file_from_an_older_version_without_newer_fields() {
		let sandbox = Sandbox::new();
		let file = sandbox.root().join("settings.json");
		fs::write(&file, b"{}").expect("write");
		assert_eq!(Settings::load(&file), Ok(Settings::default()));
	}

	#[test]
	fn read_test_length_that_is_missing_is_two_weeks_and_one_that_makes_no_sense_is_the_longest_and_the_rest_of_the_file_stays()
	 {
		let sandbox = Sandbox::new();
		let file = sandbox.root().join("settings.json");
		for (written, kept) in [
			// as every version before wrote the file
			("", UndoKept::TwoWeeks),
			(r#""undo_kept": "Year","#, UndoKept::Year),
			(r#""undo_kept": "TwoWeeks","#, UndoKept::TwoWeeks),
			// a length that is there and can't be understood may have been longer than any that is guessed for it
			(r#""undo_kept": "Forever","#, UndoKept::Year),
			(r#""undo_kept": "year","#, UndoKept::Year),
			(r#""undo_kept": "","#, UndoKept::Year),
			(r#""undo_kept": 0,"#, UndoKept::Year),
			(r#""undo_kept": -1,"#, UndoKept::Year),
			(r#""undo_kept": null,"#, UndoKept::Year),
			(r#""undo_kept": ["Year"],"#, UndoKept::Year),
			(r#""undo_kept": {"Year": 1},"#, UndoKept::Year),
		] {
			let json = format!("{{{written} \"lines_unasked\": true}}");
			fs::write(&file, json).expect("written");
			let loaded = Settings::load(&file);
			let loaded = loaded.map(|loaded| (loaded.undo_kept, loaded.lines_unasked));
			assert_eq!(loaded, Ok((kept, true)), "{written}");
		}
		assert!(!sandbox.root().join("settings.json.broken").exists());
		// and the one that i chose is there after a restart
		let chosen = Settings { undo_kept: UndoKept::Quarter, ..Settings::sample() };
		chosen.save(&file).expect("saved");
		assert_eq!(Settings::load(&file), Ok(chosen));
	}

	#[test]
	fn read_test_length_that_is_a_number_beyond_every_number_is_the_longest_and_the_rest_of_the_file_stays() {
		let sandbox = Sandbox::new();
		let file = sandbox.root().join("settings.json");
		for number in ["99999999999999999999999999", "-1e300", "1e999"] {
			let json = format!(r#"{{"undo_kept": {number}, "lines_unasked": true}}"#);
			fs::write(&file, json).expect("written");
			let loaded = Settings::load(&file);
			let loaded = loaded.map(|loaded| (loaded.undo_kept, loaded.lines_unasked));
			assert_eq!(loaded, Ok((UndoKept::Year, true)), "{number}");
		}
	}

	#[test]
	fn load_test_length_of_undo_openssh_and_order_of_github_come_back_together_and_each_alone() {
		let sandbox = Sandbox::new();
		let file = sandbox.root().join("settings.json");
		let chosen = Settings {
			undo_kept: UndoKept::Quarter,
			openssh: Some(PathBuf::from("/a folder/with ünï cödé")),
			hosted_order: HostedOrder::LastPushed,
			..Settings::sample()
		};
		chosen.save(&file).expect("saved");
		assert_eq!(Settings::load(&file), Ok(chosen));
		// a file of a version that knew only one of them keeps that one, and the rest of what it says
		for (written, kept, folder, order) in [
			(r#""undo_kept": "Month""#, UndoKept::Month, None, HostedOrder::Name),
			(r#""openssh": "/usr/bin""#, UndoKept::TwoWeeks, Some("/usr/bin"), HostedOrder::Name),
			(r#""hosted_order": "LastPushed""#, UndoKept::TwoWeeks, None, HostedOrder::LastPushed),
		] {
			fs::write(&file, format!("{{{written}, \"lines_unasked\": true}}")).expect("written");
			let loaded = Settings::load(&file).expect(written);
			let read = (loaded.undo_kept, loaded.openssh.as_deref(), loaded.hosted_order);
			assert_eq!(read, (kept, folder.map(Path::new), order), "{written}");
			assert!(loaded.lines_unasked, "{written}");
		}
	}

	#[test]
	fn duration_test_no_choice_lets_go_of_anything_sooner_than_the_two_weeks_from_before_there_was_one() {
		let days = UndoKept::ALL.map(|kept| kept.duration().as_secs() / (24 * 60 * 60));
		assert_eq!(days, [14, 30, 90, 365]);
		assert_eq!(UndoKept::default(), UndoKept::TwoWeeks);
	}

	#[test]
	fn fmt_test_length_reads_as_words_of_a_sentence_and_as_a_choice_of_a_menu() {
		let words = UndoKept::ALL.map(|kept| (kept.to_string(), format!("{kept:#}")));
		let words = words.each_ref().map(|(said, chosen)| (&**said, &**chosen));
		assert_eq!(words, [("14 days", "14 Days"), ("30 days", "30 Days"), ("90 days", "90 Days"), ("a year", "1 Year"),]);
	}

	#[test]
	fn load_test_file_from_before_repositories_were_listed_keeps_everything_it_had() {
		let sandbox = Sandbox::new();
		let file = sandbox.root().join("settings.json");
		// as the version before wrote it, which knew no list of repositories and no default folder
		let old = r#"{
  "allowed": [
    {
      "folder": "/a folder/with ünï cödé",
      "programs": [
        {
          "setting": "filter.crypt.clean",
          "program": "git-crypt clean"
        }
      ]
    }
  ],
  "folders": {
    "/one": [
      "Branches/feature"
    ]
  }
}"#;
		fs::write(&file, old).expect("written");
		let loaded = Settings::load(&file).expect("the old file loads");
		assert_eq!(loaded.allowed, Settings::sample().allowed);
		assert!(loaded.is_toggled(Path::new("/one"), "Branches/feature"));
		assert_eq!(loaded.repositories, Repositories::default());
		assert_eq!(loaded.repositories.default_folder, None);
		assert_eq!(loaded.fetches, FetchInterval::TenMinutes);
		assert_eq!(loaded.silenced, BTreeSet::new());
		assert_eq!(fs::read_to_string(&file).expect("still in its place"), old);
	}

	#[test]
	fn load_test_file_from_before_a_group_could_be_empty_keeps_every_group() {
		let sandbox = Sandbox::new();
		let file = sandbox.root().join("settings.json");
		let mut settings = Settings::default();
		let list = &mut settings.repositories;
		for (folder, group) in [("/one", Some("Work")), ("/two", None), ("/three", Some("Play")), ("/four", Some("Work"))] {
			list.add(Folder::of(folder));
			list.set_group(&Folder::of(folder), group).expect("listed");
		}
		let mut old = serde_json::to_value(&settings).expect("json");
		let list = old["repositories"].as_object_mut().expect("a list");
		assert!(list.remove("groups").is_some());
		fs::write(&file, old.to_string()).expect("written");
		let loaded = Settings::load(&file).expect("the old file loads");
		assert_eq!(loaded.repositories.groups(), ["Work", "Play"]);
		assert_eq!(loaded, settings);
		// an empty one is there after a restart too
		settings.repositories.add_group("Later").expect("a name");
		settings.save(&file).expect("saved");
		assert_eq!(Settings::load(&file), Ok(settings));
	}

	#[test]
	fn load_test_one_switch_for_all_notifications_becomes_one_for_each() {
		let sandbox = Sandbox::new();
		let file = sandbox.root().join("settings.json");
		let failed = r#"{"silenced": ["Failed"]}"#;
		for (old, expected) in [
			(r#"{"notifications_off": true}"#, &Notification::ALL[..]),
			(r#"{"notifications_off": false}"#, &[]),
			("{}", &[]),
			(failed, &[Notification::Failed]),
		] {
			fs::write(&file, old).expect("written");
			let loaded = Settings::load(&file).expect("the file loads");
			assert_eq!(loaded.silenced.iter().copied().collect::<Vec<_>>(), expected);
			// and it stays that way through the next save
			loaded.save(&file).expect("saved");
			assert_eq!(Settings::load(&file).as_ref(), Ok(&loaded), "{old}");
		}
	}

	#[test]
	fn load_test_list_from_before_the_last_opened_ones_were_kept_is_all_there() {
		let sandbox = Sandbox::new();
		let file = sandbox.root().join("settings.json");
		let folder = Folder::of("/code/project");
		let mut settings = Settings::sample();
		settings.repositories.open(folder.clone());
		settings.repositories.default_folder = Some(Folder::of("/code"));
		let mut old = serde_json::to_value(&settings).expect("json");
		let list = old["repositories"].as_object_mut().expect("a list");
		assert!(list.remove("opened").is_some());
		fs::write(&file, old.to_string()).expect("written");
		let loaded = Settings::load(&file).expect("the old file loads").repositories;
		assert_eq!(loaded.listed(), settings.repositories.listed());
		assert_eq!(loaded.default_folder, settings.repositories.default_folder);
		assert_eq!(loaded.recent_first().len(), loaded.listed().len());
	}

	#[test]
	fn save_test_list_and_default_folder_come_back_after_a_restart_also_where_a_folder_is_gone() {
		let sandbox = Sandbox::new();
		let file = sandbox.root().join("support/Gooey/settings.json");
		let home = sandbox.root().join("home");
		let default = home.join("Repositories");
		fs::create_dir(&default).expect("a new folder");
		let here = sandbox.repository("here");
		let gone = sandbox.repository("--gone\nwith \u{fc}n\u{ef} c\u{f6}d\u{e9} ");
		let unplugged = Path::new("/Volumes/not plugged in/repository");
		let mut settings = Settings::sample();
		let repositories = &mut settings.repositories;
		for path in [&here, &gone, unplugged] {
			repositories.add(Folder::written(path, &home).expect("a folder"));
		}
		let renamed = Folder::of(&gone);
		assert_eq!(repositories.rename(&renamed, "Renamed\n-x"), Ok(()));
		assert_eq!(repositories.set_group(&renamed, Some("Work / \u{fc}")), Ok(()));
		assert_eq!(repositories.reorder(&renamed, Some(&Folder::of(&here))), Ok(()));
		repositories.default_folder = Folder::written(Path::new("~/Repositories/"), &home);
		settings.save(&file).expect("saved");
		let saved = fs::read(&file).expect("readable");
		// between two launches a repository is deleted and the default folder goes with its disk
		fs::remove_dir_all(&gone).expect("removed");
		fs::remove_dir(&default).expect("removed");
		let loaded = Settings::load(&file).expect("loaded");
		assert_eq!(loaded, settings);
		let listed = loaded.repositories.listed().iter();
		assert_eq!(
			listed
				.map(|listed| (listed.name.as_str(), listed.group.as_deref(), listed.folder.is_missing()))
				.collect::<Vec<_>>(),
			[("Renamed\n-x", Some("Work / \u{fc}"), true), ("here", None, false), ("repository", None, true),]
		);
		// every spelling of the folder is the setting that was saved
		for spelling in [default.as_path(), Path::new("Repositories"), Path::new("~/Repositories")] {
			assert_eq!(loaded.repositories.default_folder, Folder::written(spelling, &home), "{spelling:?}");
		}
		let kept = loaded.repositories.default_folder.clone();
		let kept = kept.expect("the default folder is still set");
		assert_eq!(kept.usable(), Err(Unusable::Missing));
		assert!(default.symlink_metadata().is_err() && gone.symlink_metadata().is_err(), "a restart made a folder anew");
		// saved again in another spelling, the file is the same, and once the folder is back the setting works
		// without being set again
		let mut respelled = loaded;
		respelled.repositories.default_folder = Folder::written(Path::new("Repositories//"), &home);
		respelled.save(&file).expect("saved");
		assert_eq!(fs::read(&file).expect("readable"), saved);
		fs::create_dir(&default).expect("back");
		assert_eq!(kept.usable(), Ok(()));
	}

	#[test]
	fn save_test_failure_leaves_the_old_settings_in_place() {
		let sandbox = Sandbox::new();
		let folder = sandbox.root().join("support");
		let file = folder.join("settings.json");
		Settings::sample().save(&file).expect("saved");
		fs::set_permissions(&folder, fs::Permissions::from_mode(0o500)).expect("read-only folder");
		let result = Settings::default().save(&file);
		fs::set_permissions(&folder, fs::Permissions::from_mode(0o700)).expect("writable again for cleanup");
		assert!(matches!(result, Err(SettingsError::Write(_))), "{result:?}");
		assert_eq!(Settings::load(&file), Ok(Settings::sample()));
	}

	#[test]
	fn rekey_test_what_is_kept_for_a_repository_follows_it_and_nothing_of_another_one_becomes_its_own() {
		let (from, to, other) = (Path::new("/a folder/with ünï cödé"), Path::new("/Volumes/disk/-rf"), Path::new("/other"));
		let program =
			|name: &str| NamedProgram { setting: String::from("filter.crypt.clean"), program: String::from(name) };
		let mut settings = Settings::sample();
		// a repository that stood at the new place long ago, and one that has nothing to do with any of it
		for (folder, name) in [(to, "left behind"), (other, "of the other")] {
			settings.allowed.push(Allowed { folder: folder.to_path_buf(), programs: vec![program(name)] });
		}
		settings.toggle(from, "Branches/feature");
		settings.toggle(to, "Branches/left behind");
		settings.toggle(other, "Branches/of the other");
		settings.set_view(from, FileView::Tree);
		settings.set_view(to, FileView::AllFiles);
		settings.set_view(other, FileView::AllFiles);
		settings.skip_hooks(from, Hooked::Commit, true);
		settings.skip_hooks(from, Hooked::Publish, true);
		settings.skip_hooks(to, Hooked::Push, true);
		settings.skip_hooks(other, Hooked::Push, true);
		// unticked again it is as if it never was
		settings.skip_hooks(Path::new("/unticked"), Hooked::Push, true);
		settings.skip_hooks(Path::new("/unticked"), Hooked::Push, false);
		let untouched = settings.repositories.clone();
		settings.rekey(from, to);
		assert_eq!(
			settings.allowed,
			[
				Allowed { folder: to.to_path_buf(), programs: vec![program("git-crypt clean")] },
				Allowed { folder: other.to_path_buf(), programs: vec![program("of the other")] },
			]
		);
		assert!(settings.is_toggled(to, "Branches/feature"));
		assert!(!settings.is_toggled(to, "Branches/left behind"));
		assert!(!settings.is_toggled(from, "Branches/feature"));
		assert!(settings.is_toggled(other, "Branches/of the other"));
		assert_eq!(settings.folders.len(), 2);
		assert_eq!(settings.view(to), FileView::Tree);
		assert_eq!(settings.view(other), FileView::AllFiles);
		assert_eq!(settings.views.len(), 2);
		let skipped = BTreeMap::from([
			(to.to_path_buf(), BTreeSet::from([Hooked::Commit, Hooked::Publish])),
			(other.to_path_buf(), BTreeSet::from([Hooked::Push])),
		]);
		assert_eq!(settings.skipped_hooks, skipped);
		assert_eq!(settings.repositories, untouched);
		// a repository that nothing is kept for takes nothing along, and still clears the place it goes to
		settings.rekey(Path::new("/nothing kept"), other);
		assert_eq!(settings.allowed.len(), 1);
		assert_eq!(settings.folders.len(), 1);
		assert!(settings.is_toggled(to, "Branches/feature"));
	}

	#[test]
	fn rekey_test_what_is_kept_for_a_repository_inside_goes_along_and_nothing_waits_for_it_at_the_new_place() {
		let (from, to) = (Path::new("/code/outer"), Path::new("/Volumes/disk/-new"));
		let allowed = |folder: &str, program: &str| Allowed {
			folder: PathBuf::from(folder),
			programs: vec![NamedProgram { setting: String::from("core.sshcommand"), program: String::from(program) }],
		};
		let mut settings = Settings {
			allowed: vec![
				allowed("/code/outer", "of the repository"),
				allowed("/code/outer/inner", "of the submodule"),
				allowed("/code/outer/deep/-x\n", "of one deep inside"),
				// a name that only starts with the same letters is another repository
				allowed("/code/outer2", "of a neighbor"),
				// what repositories that stood at the new place long ago were allowed to run
				allowed("/Volumes/disk/-new", "left behind"),
				allowed("/Volumes/disk/-new/inner", "left behind inside"),
				allowed("/Volumes/disk/-new2", "of a neighbor there"),
			],
			..Settings::default()
		};
		for (folder, toggled) in [
			("/code/outer", "Branches/outer"),
			("/code/outer/inner", "Branches/inner"),
			("/code/outer2", "Branches/neighbor"),
			("/Volumes/disk/-new", "Branches/left behind"),
			("/Volumes/disk/-new/inner", "Branches/left behind inside"),
			("/Volumes/disk/-new/other", "Branches/left behind beside"),
		] {
			settings.toggle(Path::new(folder), toggled);
		}
		settings.set_view(&from.join("inner"), FileView::Tree);
		settings.set_view(&to.join("other"), FileView::AllFiles);
		settings.rekey(from, to);
		assert_eq!(
			settings.allowed,
			[
				allowed("/Volumes/disk/-new", "of the repository"),
				allowed("/Volumes/disk/-new/inner", "of the submodule"),
				allowed("/Volumes/disk/-new/deep/-x\n", "of one deep inside"),
				allowed("/code/outer2", "of a neighbor"),
				allowed("/Volumes/disk/-new2", "of a neighbor there"),
			]
		);
		// letter by letter, because two paths count as equal where only a slash at the end differs
		let folder = settings.allowed[0].folder.to_str();
		assert_eq!(folder, Some("/Volumes/disk/-new"));
		let toggled = settings.folders.iter().map(|(folder, toggled)| {
			let toggled = toggled.iter().map(String::as_str);
			(folder.to_str(), toggled.collect::<Vec<_>>())
		});
		assert_eq!(
			toggled.collect::<Vec<_>>(),
			[
				(Some("/Volumes/disk/-new"), vec!["Branches/outer"]),
				(Some("/Volumes/disk/-new/inner"), vec!["Branches/inner"]),
				(Some("/code/outer2"), vec!["Branches/neighbor"]),
			]
		);
		assert_eq!(settings.views, BTreeMap::from([(to.join("inner"), FileView::Tree)]));
	}

	#[test]
	fn toggle_test_folders_are_remembered_for_each_repository_apart_and_come_back_after_a_restart() {
		let sandbox = Sandbox::new();
		let file = sandbox.root().join("settings.json");
		let (one, other) = (PathBuf::from("/one"), PathBuf::from("/other"));
		let mut settings = Settings::sample();
		settings.toggle(&one, "Branches/feature");
		settings.toggle(&one, "Remotes/origin/feature");
		settings.toggle(&other, "Branches/feature");
		settings.toggle(&other, "Branches/feature");
		settings.save(&file).expect("saved");
		let loaded = Settings::load(&file).expect("loaded");
		assert_eq!(loaded, settings);
		assert!(loaded.is_toggled(&one, "Branches/feature"));
		assert!(loaded.is_toggled(&one, "Remotes/origin/feature"));
		assert!(!loaded.is_toggled(&one, "Branches/feature/search"));
		// toggled twice is as it started out, and leaves nothing behind
		assert!(!loaded.is_toggled(&other, "Branches/feature"));
		assert_eq!(loaded.folders.len(), 1);
		// settings from before folders were remembered still load
		fs::write(&file, b"{\"allowed\":[]}").expect("written");
		assert_eq!(Settings::load(&file), Ok(Settings::default()));
	}

	#[test]
	fn set_view_test_view_is_remembered_for_each_repository_apart_and_comes_back_after_a_restart() {
		let sandbox = Sandbox::new();
		let file = sandbox.root().join("settings.json");
		let (one, other) = (PathBuf::from("/one"), PathBuf::from("/a folder/with \u{fc}"));
		let mut settings = Settings::sample();
		assert_eq!(settings.view(&one), FileView::List);
		settings.set_view(&one, FileView::AllFiles);
		settings.set_view(&other, FileView::Tree);
		settings.save(&file).expect("saved");
		let mut loaded = Settings::load(&file).expect("loaded");
		assert_eq!(loaded, settings);
		assert_eq!((loaded.view(&one), loaded.view(&other)), (FileView::AllFiles, FileView::Tree));
		// a repository that nobody changed the view of is a plain list, and back at the list nothing is left
		assert_eq!(loaded.view(&PathBuf::from("/third")), FileView::List);
		loaded.set_view(&one, FileView::List);
		loaded.set_view(&other, FileView::List);
		assert_eq!(loaded, Settings::sample());
		// settings from before the view was remembered still load, and a view that this version doesn't know is
		// damage that is kept beside the file and not read as something else
		fs::write(&file, b"{\"folders\":{}}").expect("written");
		assert_eq!(Settings::load(&file), Ok(Settings::default()));
		fs::write(&file, b"{\"views\":{\"/one\":\"Sideways\"}}").expect("written");
		assert_eq!(Settings::load(&file), Err(SettingsError::Broken(1)));
	}

	#[test]
	fn load_test_question_about_lines_is_asked_until_the_box_was_ticked_and_not_after_a_restart() {
		let sandbox = Sandbox::new();
		let file = sandbox.root().join("settings.json");
		// settings from before the box was there still ask
		fs::write(&file, b"{\"views\":{}}").expect("written");
		let mut settings = Settings::load(&file).expect("loaded");
		assert!(!settings.lines_unasked);
		settings.lines_unasked = true;
		settings.save(&file).expect("saved");
		assert!(Settings::load(&file).expect("loaded").lines_unasked);
	}

	#[test]
	fn with_unchanged_toggled_test_only_a_tree_shows_the_files_without_a_change() {
		assert_eq!(FileView::List.with_unchanged_toggled(), None);
		assert_eq!(FileView::Tree.with_unchanged_toggled(), Some(FileView::AllFiles));
		assert_eq!(FileView::AllFiles.with_unchanged_toggled(), Some(FileView::Tree));
		// asked for a tree, the list becomes one, and a tree stays the one it is
		assert_eq!(
			[FileView::List, FileView::Tree, FileView::AllFiles].map(FileView::as_tree),
			[FileView::Tree, FileView::Tree, FileView::AllFiles]
		);
	}

	#[test]
	fn save_test_settings_that_come_while_the_disk_is_still_busy_with_older_ones_stay() {
		let sandbox = Sandbox::new();
		let path = sandbox.root().join("settings.json");
		// a pipe holds the first write up until somebody reads, as a slow disk would
		let unfinished = path.with_extension("json.unfinished");
		let made = Command::new("mkfifo").arg(&unfinished).status();
		assert!(made.expect("mkfifo runs").success());
		let file = SettingsFile::new(path.clone(), Settings::default());
		file.edit(|held| *held = Settings::sample());
		let mut newest = Settings::sample();
		newest.toggle(&PathBuf::from("/one"), "Branches/feature");
		thread::scope(|scope| {
			let older = scope.spawn(|| smol::block_on(file.save()));
			while file.saved.try_lock().is_some() {
				thread::yield_now();
			}
			// from the lock to the settings that it writes it is only an instant
			thread::sleep(Duration::from_millis(100));
			file.edit(|held| *held = newest.clone());
			let newer = scope.spawn(|| smol::block_on(file.save()));
			thread::sleep(Duration::from_millis(100));
			let both_ends = OpenOptions::new().read(true).write(true).open(unfinished);
			assert_eq!(older.join().expect("no panic"), Ok(()));
			assert_eq!(newer.join().expect("no panic"), Ok(()));
			drop(both_ends);
		});
		assert!(path.symlink_metadata().expect("saved").is_file());
		assert_eq!(Settings::load(&path), Ok(newest));
	}

	#[test]
	fn change_test_what_i_click_while_the_disk_is_busy_with_it_stays_and_gets_the_change_too() {
		let sandbox = Sandbox::new();
		let path = sandbox.root().join("settings.json");
		let file = SettingsFile::new(path.clone(), Settings::default());
		let asked = Cell::new(false);
		let changed = smol::block_on(file.change(|settings| {
			settings.toggle(Path::new("/changed"), "Branches");
			// a click right after the change was looked at the first time, before it is on disk
			if !asked.replace(true) {
				let mut clicked = file.newest();
				clicked.toggle(Path::new("/clicked"), "Branches");
				file.edit(|held| *held = clicked);
			}
			Ok::<(), SettingsError>(())
		}));
		assert_eq!(changed, Ok(()));
		let newest = file.newest();
		for folder in ["/changed", "/clicked"] {
			assert!(newest.is_toggled(Path::new(folder), "Branches"), "{folder}");
		}
		let on_disk = Settings::load(&path).expect("loaded");
		assert!(on_disk.is_toggled(Path::new("/changed"), "Branches"));
		// the save that every click asks for brings the disk up to date
		assert_eq!(smol::block_on(file.save()), Ok(()));
		assert_eq!(Settings::load(&path), Ok(newest));
	}

	#[test]
	fn change_test_one_that_is_refused_or_can_not_be_saved_is_neither_on_disk_nor_in_the_app() {
		let sandbox = Sandbox::new();
		let path = sandbox.root().join("settings.json");
		Settings::sample().save(&path).expect("saved");
		let file = SettingsFile::open(path.clone()).expect("opened");
		let refused = smol::block_on(file.change(|settings| {
			settings.allowed.clear();
			Err(SettingsError::Broken(1))
		}));
		assert_eq!(refused, Err(SettingsError::Broken(1)));
		// a folder stands where a save writes first
		fs::create_dir(path.with_extension("json.unfinished")).expect("a new folder");
		let unsaved = smol::block_on(file.change(|settings| {
			settings.allowed.clear();
			Ok(())
		}));
		assert!(matches!(unsaved, Err(SettingsError::Write(_))), "{unsaved:?}");
		assert_eq!(file.newest(), Settings::sample());
		assert_eq!(Settings::load(&path), Ok(Settings::sample()));
	}

	#[test]
	fn save_test_disk_is_left_alone_when_it_holds_the_newest_settings_already() {
		let sandbox = Sandbox::new();
		let path = sandbox.root().join("settings.json");
		let file = SettingsFile::new(path.clone(), Settings::sample());
		assert_eq!(smol::block_on(file.save()), Ok(()));
		assert!(!path.exists(), "written although nothing is new");
		file.edit(|held| *held = Settings::default());
		assert_eq!(smol::block_on(file.save()), Ok(()));
		assert!(path.exists());
		fs::remove_file(&path).expect("removed");
		assert_eq!(smol::block_on(file.save()), Ok(()));
		assert!(!path.exists(), "written twice");
	}

	#[test]
	fn save_test_permission_for_a_program_whose_address_holds_a_password_is_not_written_down() {
		let sandbox = Sandbox::new();
		let file = sandbox.root().join("settings.json");
		let mut settings = Settings::sample();
		let folder = settings.allowed[0].folder.clone();
		let kept = settings.allowed[0].programs[0].clone();
		for (setting, program) in [
			("remote.origin.url", "codecommit://somebody:HUNTER2@host.example/repository"),
			("url.codecommit://somebody:HUNTER3@host.example/.insteadof", "work:"),
		] {
			settings.allowed[0]
				.programs
				.push(NamedProgram { setting: String::from(setting), program: String::from(program) });
		}
		assert_eq!(settings.save(&file), Ok(()));
		let saved = fs::read_to_string(&file).expect("readable");
		assert!(!saved.contains("HUNTER"), "{saved}");
		// the other permission of the repository is remembered, and what is in memory still holds for this run
		let remembered = Allowed { folder, programs: vec![kept] };
		let loaded = Settings::load(&file).expect("loaded");
		assert_eq!(loaded.allowed, [remembered]);
		assert_eq!(settings.allowed[0].programs.len(), 3);
	}

	#[test]
	fn load_test_identities_of_any_text_come_back_after_a_restart_in_their_order_and_as_often_as_saved() {
		let sandbox = Sandbox::new();
		let file = sandbox.root().join("settings.json");
		let identity = |name: &str, email: &str, key: Option<&str>| Identity {
			name: String::from(name),
			email: String::from(email),
			signing_key: key.map(SigningKey::from),
		};
		let settings = Settings {
			identities: vec![
				identity("Work", "work@example.invalid", Some("/keys/with space/\u{fc}n\u{ef}.pub")),
				identity("--global", "-n", None),
				identity("line\nfeed \"quoted\" \\ \0", "<a@b>\r\n", Some("")),
				identity("", "", None),
				identity("Work", "work@example.invalid", None),
				identity("Work", "work@example.invalid", None),
			],
			..Settings::sample()
		};
		settings.save(&file).expect("saved");
		assert_eq!(Settings::load(&file), Ok(settings));
	}

	#[test]
	fn load_test_ticks_start_as_they_should_and_come_back_as_they_were_left() {
		let sandbox = Sandbox::new();
		let file = sandbox.root().join("settings.json");
		// settings from before the ticks were remembered, and from before one of them was
		for older in ["{}", "{\"ticks\":{}}"] {
			fs::write(&file, older).expect("written");
			let ticks = Settings::load(&file).expect("loaded").ticks;
			assert!(ticks.checks_out, "{older}");
			assert!(!ticks.reapplies, "{older}");
			assert!(!ticks.rebases, "{older}");
			assert!(!ticks.prunes, "{older}");
			assert!(!ticks.untracked, "{older}");
			assert!(ticks.deletes, "{older}");
			assert!(!ticks.restages, "{older}");
			assert!(ticks.hides_reads, "{older}");
			assert!(ticks.merge_commits, "{older}");
			assert!(!ticks.push_options, "{older}");
			assert!(!ticks.uses_jj, "{older}");
		}
		let left = Settings {
			ticks: Ticks {
				reapplies: true,
				checks_out: false,
				rebases: true,
				prunes: true,
				untracked: true,
				deletes: false,
				restages: true,
				hides_reads: false,
				merge_commits: false,
				push_options: true,
				uses_jj: true,
			},
			..Settings::default()
		};
		left.save(&file).expect("saved");
		assert_eq!(Settings::load(&file), Ok(left));
	}

	#[test]
	fn edit_test_change_of_one_window_keeps_what_another_one_wrote() {
		let sandbox = Sandbox::new();
		let file = SettingsFile::open(sandbox.root().join("settings.json")).expect("settings");
		let other = file.clone();
		let seen = file.newest();
		other.edit(|settings| settings.lines_unasked = true);
		let answer = file.edit(|settings| {
			settings.toggle(Path::new("/repository"), "Branches");
			settings.lines_unasked
		});
		assert!(answer, "the change starts from the newest settings");
		assert!(!seen.lines_unasked);
		smol::block_on(file.save()).expect("saved");
		let saved = Settings::load(file.path()).expect("readable");
		assert!(saved.lines_unasked);
		assert!(saved.is_toggled(Path::new("/repository"), "Branches"));
	}

	#[test]
	fn open_test_damaged_file_keeps_undo_for_the_longest_also_at_the_start_after_with_nothing_saved() {
		let sandbox = Sandbox::new();
		let path = sandbox.root().join("settings.json");
		// a year was chosen, and the file was cut off
		let damage = b"{\"undo_kept\": \"Year\", \"lines_unasked\": tr";
		fs::write(&path, damage).expect("written");
		let file = SettingsFile::open(path.clone()).expect("opened");
		assert_eq!(file.newest().undo_kept, UndoKept::Year);
		assert_eq!(file.take_damage(), Some(SettingsError::Broken(1)));
		// the app is killed before anything is saved
		drop(file);
		let kept = fs::read(sandbox.root().join("settings.json.broken"));
		assert_eq!(kept.expect("the damaged file is kept"), damage);
		let file = SettingsFile::open(path.clone()).expect("opened");
		assert_eq!(file.newest().undo_kept, UndoKept::Year);
		assert_eq!(file.take_damage(), None);
		// and the next damage is kept beside the first one, under the name that is said
		fs::write(&path, damage).expect("written");
		let file = SettingsFile::open(path).expect("opened");
		assert_eq!(file.take_damage(), Some(SettingsError::Broken(2)));
	}

	#[test]
	fn open_test_damaged_file_in_a_folder_that_takes_no_new_file_still_opens_and_is_saved_later() {
		let sandbox = Sandbox::new();
		let path = sandbox.root().join("settings.json");
		fs::write(&path, b"{").expect("written");
		// a folder stands where a save writes first
		let in_the_way = path.with_extension("json.unfinished");
		fs::create_dir(&in_the_way).expect("a new folder");
		let file = SettingsFile::open(path.clone()).expect("opened");
		assert_eq!(file.newest().undo_kept, UndoKept::Year);
		assert!(!path.exists());
		fs::remove_dir(in_the_way).expect("removed");
		assert_eq!(smol::block_on(file.save()), Ok(()));
		let saved = Settings::load(&path);
		assert_eq!(saved.map(|saved| saved.undo_kept), Ok(UndoKept::Year));
	}

	#[test]
	fn nowhere_test_settings_of_nobody_keep_undo_for_the_longest_in_every_window() {
		let app = TestAppContext::single();
		app.update(|cx| {
			cx.set_global(SettingsFile::nowhere());
			assert_eq!(Settings::current(cx).undo_kept, UndoKept::Year);
		});
	}

	#[test]
	fn nowhere_test_settings_of_nobody_are_never_written() {
		let file = SettingsFile::nowhere();
		file.edit(|settings| settings.lines_unasked = true);
		let saved = smol::block_on(file.save());
		assert!(matches!(saved, Err(SettingsError::Write(_))), "{saved:?}");
		assert!(file.newest().lines_unasked);
	}
}
