use {
	super::{Repository, Revsets},
	crate::{
		command::{Effect, Invocation, Others, Outcome, RunError, Runner},
		git,
		vcs::{Change, Failure, Field, FileState, FileStatus, Head, References, Status, Undoable, Unreadable},
	},
	smol::{
		channel::{self, Sender},
		fs, future,
	},
	std::{
		collections::{BTreeMap, BTreeSet, HashSet},
		ffi::{OsStr, OsString},
		fmt::{self, Display, Formatter},
		fs::File,
		io::ErrorKind,
		os::unix::{
			ffi::{OsStrExt, OsStringExt},
			fs::MetadataExt,
		},
		path::{Path, PathBuf},
		sync::{Arc, MutexGuard, PoisonError},
	},
};

/// everything that one refresh brings
#[derive(Debug)]
pub struct Reading {
	pub status: Result<Status, Failure>,
	pub references: Result<References, Failure>,
	/// the state that all of it was read in, which is another one after every change, also of a commit without a name
	pub operation: Result<String, Failure>,
	pub undoable: Undoable,
	/// nothing where the settings of jj can't be read, which takes nothing else away
	pub revsets: Option<Revsets>,
	pub saved: Result<Saved, HeldBack>,
}

/// what came of saving the files on the disk into the current change
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Saved {
	/// whether jj wrote down a new state, for a file that had changed or for something that git had done
	pub took_something: bool,
	/// what jj says about something that git had done in the meantime, in its own words
	pub imported: Vec<String>,
	pub left_out: Vec<LeftOut>,
}

/// a new file that jj leaves out
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LeftOut {
	pub path: PathBuf,
	/// how large a new file may be at most where this one is larger, and nothing where the settings of jj leave it to
	/// me which new files it tracks
	pub limit: Option<u64>,
}

/// what the last save found, by which the app knows without another one that nothing was written since
#[derive(Debug)]
pub struct LastSave {
	files: OnDisk,
	left_out: Vec<LeftOut>,
}

/// every file that git finds changed, with the moment of its last change and its size, and nothing where it is gone
/// an edit changes the moment, puts a file on this list or takes it off
type OnDisk = BTreeMap<PathBuf, Option<(i64, i64, u64)>>;

/// why nothing was saved
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HeldBack {
	/// i save when i ask for it
	Setting,
	/// git lfs keeps large files elsewhere, and jj would put them into the repository
	Lfs,
	/// somebody else is at work, such as a description that waits in an editor, and a change that two change at once
	/// falls apart into two
	OtherJj(Others),
	/// the app itself changes something here, or saves for another window
	Busy,
	/// git has begun something and not ended it, which jj would take for finished
	GitHalfway(git::Operation),
	/// another workspace changed what this one stands on, and the files on the disk are still the old ones
	Stale,
	Failed(Failure),
}

impl Display for HeldBack {
	fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
		formatter.write_str(match self {
			Self::Setting => "This may be out of date. Refresh to see your files as they are now.",
			Self::Lfs => "This repository uses Git LFS, and jj would save the big files themselves. Refresh to save anyway.",
			Self::OtherJj(_) => "Another jj is running in this folder. Gooey saves once it's done.",
			Self::Busy => "Gooey is changing something in this repository. It saves once that's done.",
			Self::GitHalfway(git::Operation::Patches) => {
				"Git is in the middle of applying patches. Finish or abort it in Terminal, then refresh."
			}
			// neither of them can be finished or aborted, because git knows of nothing but the files
			Self::GitHalfway(git::Operation::Stash(_) | git::Operation::Unknown) => {
				"Git has files in conflict. Resolve them in Terminal, then refresh."
			}
			Self::GitHalfway(operation) => {
				return write!(
					formatter,
					"Git is in the middle of a {operation}. Finish or abort it in Terminal, then refresh."
				);
			}
			Self::Stale => {
				"This change was rewritten somewhere else, so the working copy is stale. Update it, and unsaved edits stay \
				 in the history."
			}
			Self::Failed(_) => "Your files couldn't be saved, so this may be out of date.",
		})
	}
}

impl From<Failure> for HeldBack {
	fn from(failure: Failure) -> Self {
		Self::Failed(failure)
	}
}

impl Saved {
	/// what the list of what goes on says about it, which is nothing where there was nothing to save
	/// where jj took something over from git it says so itself, and doesn't say whether there were edits too
	pub fn told(&self) -> Option<String> {
		match &self.imported[..] {
			[] => self.took_something.then(|| String::from("Refreshed, saved your changes")),
			imported => Some(imported.join(" ")),
		}
	}

	/// a commit that git made or checked out, and its branches and tags
	const IMPORTED: [&'static str; 2] =
		["Reset the working copy parent to the new Git HEAD.", "Done importing changes from the underlying Git repo."];

	/// what jj says about it, of which nothing is an answer, so all of it is beside the output
	fn parse(said: &str) -> Option<Self> {
		let refused = said.split_once("Refused to snapshot some files:\n");
		Some(Self {
			took_something: said.lines().any(|line| line == "Snapshot complete."),
			imported: said.lines().filter(|line| Self::IMPORTED.contains(line)).map(String::from).collect(),
			left_out: refused.map_or(Some(Vec::new()), |(_, files)| LeftOut::parse_all(files))?,
		})
	}
}

impl LeftOut {
	/// the names of the sizes as the settings of jj take them, in thousands and in steps of 1024
	const UNITS: [(u64, &'static str); 6] =
		[(1 << 30, "GB"), (1_000_000_000, "GB"), (1 << 20, "MB"), (1_000_000, "MB"), (1 << 10, "KB"), (1_000, "KB")];

	/// why the file is no part of the change
	pub fn reason(&self) -> String {
		let Some(limit) = self.limit else {
			return String::from("Left out because of jj's setting snapshot.auto-track");
		};
		let mut units = Self::UNITS.iter();
		let limit = match units.find(|(unit, _)| limit >= *unit && limit.is_multiple_of(*unit)) {
			Some((unit, name)) => format!("{} {name}", limit / unit),
			None => format!("{limit} bytes"),
		};
		format!("Left out because it's larger than {limit}")
	}

	/// one line for each file, which is more than one where its name has a line feed, up to the hint about them
	fn parse_all(listed: &str) -> Option<Vec<Self>> {
		let (mut files, mut entry) = (Vec::new(), String::new());
		for line in listed.split_inclusive('\n') {
			if entry.is_empty() && !line.starts_with("  ") {
				break;
			}
			entry.push_str(line);
			if let Some(file) = Self::parse(&entry) {
				files.push(file);
				entry.clear();
			}
		}
		// a file that the app can't name must not go without a word
		entry.is_empty().then_some(files)
	}

	/// `  name: 1.9MiB (2000000 bytes); the maximum size allowed is 1.0MiB (1048576 bytes)`
	fn parse(entry: &str) -> Option<Self> {
		let bytes = |size: &str| size.strip_suffix(" bytes)")?.parse::<u64>().ok();
		let (file, limit) = entry.strip_prefix("  ")?.trim_end_matches('\n').rsplit_once(" (")?;
		let (file, _) = file.rsplit_once("; the maximum size allowed is ")?;
		let (file, size) = file.rsplit_once(" (")?;
		bytes(size)?;
		let (path, _) = file.rsplit_once(": ")?;
		Some(Self { path: PathBuf::from(path), limit: Some(bytes(limit)?) })
	}
}

impl Status {
	/// how many parts each file has in the list that jj prints
	const PARTS: usize = 5;

	/// the current change and its files, and behind them the names of those in conflict, of which not every one has to
	/// be changed
	fn template() -> String {
		let change = ["commit_id", "change_id", "change_id.shortest().prefix().len()"];
		let file = [
			"file.status_char()",
			"file.source().path()",
			"file.target().path()",
			"file.source().file_type()",
			"file.target().file_type()",
		];
		let (change, file) = (Repository::template(&change), Repository::template(&file));
		let files = format!("self.diff().files().map(|file| {file} ++ \"\\0\").join(\"\")");
		let conflicts = "self.conflicted_files().map(|file| \"!\\0\" ++ file.path() ++ \"\\0\\0\\0\\0\").join(\"\")";
		format!("{change} ++ \"\\0\" ++ {files} ++ {conflicts}")
	}

	fn parse_change(output: &[u8]) -> Option<Self> {
		let mut fields = output.split(|byte| *byte == 0);
		let (commit, change, unique) = (Field::hash(fields.next()?)?, fields.next()?, Field::number(fields.next()?)?);
		let change = str::from_utf8(change).ok().filter(|change| Repository::is_change(change))?;
		let mut listed = fields.collect::<Vec<_>>();
		// behind the last zero byte comes nothing
		listed.pop()?;
		let path = |name: &[u8]| PathBuf::from(OsString::from_vec(name.to_vec()));
		let (conflicts, changed) = listed.chunks(Self::PARTS).partition::<Vec<_>, _>(|file| file[0] == b"!");
		let mut conflicts = conflicts.iter().map(|file| path(file[1])).collect::<BTreeSet<_>>();
		let mut files = Vec::with_capacity(changed.len());
		for file in changed {
			let [status, source, target, before, after] = file else {
				return None;
			};
			let change = match *status {
				b"A" => Change::Added,
				b"D" => Change::Deleted,
				b"R" => Change::Renamed,
				b"C" => Change::Copied,
				// a file in conflict is of no type, and becomes one again once it is solved
				b"M" if before == after || [before, after].contains(&&&b"conflict"[..]) => Change::Modified,
				b"M" => Change::TypeChanged,
				_ => return None,
			};
			let path_now = path(target);
			files.push(FileStatus {
				original: matches!(change, Change::Renamed | Change::Copied).then(|| path(source)),
				state: FileState::InChange { change: Some(change), is_conflicted: conflicts.remove(&path_now) },
				submodule: [before, after].contains(&&&b"git-submodule"[..]),
				is_gone: change == Change::Deleted,
				path: path_now,
			});
		}
		files.extend(conflicts.into_iter().map(|path| FileStatus {
			path,
			original: None,
			state: FileState::InChange { change: None, is_conflicted: true },
			submodule: false,
			is_gone: false,
		}));
		files.sort_by(|one, other| one.path.cmp(&other.path));
		let head = Head::Change { commit, change: String::from(change), unique };
		Some(Self { head, upstream: None, stashes: 0, files })
	}
}

impl Repository {
	/// what the views show, read in one state of the repository, after the files on the disk were saved where that is
	/// safe
	/// asked for is a click on refresh or its shortcut, which saves where the app doesn't by itself
	pub async fn reading(&self, is_asked_for: bool) -> Reading {
		// the permission is checked first, as for git, which answers some questions here too
		if let Err(refusal) = self.git.check_programs().await {
			return Reading {
				status: Err(refusal.clone()),
				references: Err(refusal.clone()),
				operation: Err(refusal.clone()),
				undoable: Undoable::default(),
				revsets: None,
				saved: Err(HeldBack::Failed(refusal)),
			};
		}
		let (saved, revsets) = future::zip(self.save(is_asked_for), self.revsets()).await;
		let operation = self.latest_operation().await;
		let ((status, references), step) = match &operation {
			Ok(operation) => {
				let shown = future::zip(self.status(operation), self.references(operation));
				future::zip(shown, self.step(operation)).await
			}
			Err(failure) => ((Err(failure.clone()), Err(failure.clone())), Err(failure.clone())),
		};
		// a step that can't be read takes only the button away, and everything is in the operation log still
		let step = step.ok().flatten();
		let undoable = Undoable { title: step.as_ref().map(|step| step.title.clone()), step, ..Undoable::default() };
		Reading { status, references, operation, undoable, revsets: revsets.ok(), saved }
	}

	/// saves what a refresh finds on the disk, where that is safe and nothing else of the app is at work
	async fn save(&self, is_asked_for: bool) -> Result<Saved, HeldBack> {
		let waits_for_me = match is_asked_for {
			true => None,
			false if self.git.runner().saves_when_asked() => Some(HeldBack::Setting),
			false => self.has_lfs().await?.then_some(HeldBack::Lfs),
		};
		if let Some(reason) = waits_for_me {
			let files = self.on_disk(&self.git.status().await?).await;
			// what a save writes is heard like everything else, and must not bring the question up again
			return match &*self.last_save() {
				Some(last) if last.files == files => {
					Ok(Saved { took_something: false, imported: Vec::new(), left_out: last.left_out.clone() })
				}
				_ => Err(reason),
			};
		}
		let alone = self.git.try_alone().await?.ok_or(HeldBack::Busy)?;
		self.save_alone(&Arc::new(alone)).await
	}

	/// what jj says where another workspace changed what this one stands on, and where the operation that wrote its
	/// files was abandoned since
	const STALE: [&'static str; 2] =
		["The working copy is stale", "which seems to be a sibling of the working copy's operation"];

	/// saves the files on the disk for whoever holds the lock that keeps everything else of the app from writing,
	/// because two that write at once leave a change with two versions
	pub(super) async fn save_alone(&self, alone: &Arc<File>) -> Result<Saved, HeldBack> {
		let status = self.git.status().await?;
		// before the save, so that what is written meanwhile counts as not saved
		let files = self.on_disk(&status).await;
		let new = status.files.iter().filter(|file| file.state == FileState::Untracked);
		let new = new.map(|file| file.path.clone()).collect::<Vec<_>>();
		if let Some(operation) = self.git_halfway(status).await? {
			return Err(HeldBack::GitHalfway(operation));
		}
		// the last question, because another one can start at any time
		if let Some(others) = Others::running_jj(self.git.runner(), self.folder()).await? {
			return Err(HeldBack::OtherJj(others));
		}
		let asked = Invocation::jj(Effect::Writes, self.folder(), &Self::SAVE);
		let outcome = Self::run_to_the_end(self.git.runner(), asked, future::pending(), Arc::clone(alone)).await?;
		let said = String::from_utf8_lossy(&outcome.errors);
		if outcome.succeeded() {
			let mut saved = Saved::parse(&said).ok_or(Failure::Unreadable(Unreadable::Status))?;
			saved.left_out.extend(self.left_to_me(new, &saved.left_out).await?);
			*self.last_save() = Some(LastSave { files, left_out: saved.left_out.clone() });
			Ok(saved)
		} else if Self::STALE.iter().any(|words| said.contains(words)) {
			Err(HeldBack::Stale)
		} else {
			Err(HeldBack::Failed(Failure::Refused(outcome)))
		}
	}

	/// the files among the new ones that jj doesn't track by itself and says nothing about
	async fn left_to_me(&self, mut new: Vec<PathBuf>, known: &[LeftOut]) -> Result<Vec<LeftOut>, Failure> {
		if new.is_empty() {
			return Ok(Vec::new());
		}
		if self.configured(Self::AUTO_TRACK).await? == Self::ALL_FILES {
			return Ok(Vec::new());
		}
		let tracked = self.files_of_the_current().await?;
		let known = known.iter().map(|file| &file.path).chain(&tracked).collect::<HashSet<_>>();
		// git names a repository inside this one with a slash, and jj never goes in there
		new.retain(|file| !known.contains(file) && !file.as_os_str().as_bytes().ends_with(b"/"));
		Ok(new.into_iter().map(|path| LeftOut { path, limit: None }).collect())
	}

	/// waits until nothing else of the app is at work here
	pub async fn until_free(&self) -> Result<(), Failure> {
		self.git.alone().await.map(drop)
	}

	/// brings the files on the disk up to what the current change holds by now
	/// jj saves what was edited meanwhile into the change as it was, which stays in the history
	pub async fn update_stale(&self) -> Result<(), Failure> {
		let alone = self.git.alone().await?;
		let asked = Invocation::jj(Effect::Writes, self.folder(), &["workspace", "update-stale"]);
		let outcome = Self::run_to_the_end(self.git.runner(), asked, future::pending(), alone).await?;
		if outcome.succeeded() { Ok(()) } else { Err(Failure::Refused(outcome)) }
	}

	/// runs what writes, also when whoever asked is gone before it has ended, because a jj that is stopped while it
	/// writes leaves locks behind, and only `stop` tells it to end before that
	/// what is `held` is let go of after that, and not when whoever asked is gone
	pub(super) async fn run_to_the_end(
		runner: &Arc<Runner>,
		asked: Invocation,
		stop: impl Future<Output = ()> + Send + 'static,
		held: impl Send + 'static,
	) -> Result<Outcome, Failure> {
		let (ended, end) = channel::bounded(1);
		let runner = Arc::clone(runner);
		smol::spawn(async move {
			let outcome = runner.run_until(asked, stop).await;
			drop(held);
			ended.send(outcome).await
		})
		.detach();
		let outcome = end.recv().await.unwrap_or(Err(RunError::Interrupted(ErrorKind::UnexpectedEof)));
		outcome.map_err(Failure::Run)
	}

	fn last_save(&self) -> MutexGuard<'_, Option<LastSave>> {
		self.last_save.lock().unwrap_or_else(PoisonError::into_inner)
	}

	async fn on_disk(&self, status: &Status) -> OnDisk {
		let mut files = OnDisk::new();
		for file in &status.files {
			let known = fs::symlink_metadata(self.folder().join(&file.path)).await.ok();
			files.insert(file.path.clone(), known.map(|file| (file.ctime(), file.ctime_nsec(), file.len())));
		}
		files
	}

	/// whether the rules of the repository hand any file to git lfs, as they are on the disk
	async fn has_lfs(&self) -> Result<bool, Failure> {
		let rules = ["file", "list", "--revision=@", "--template=path ++ \"\\0\"", "root-glob:\"**/.gitattributes\""];
		let rules = self.ask(|folder| Invocation::jj(Effect::Reads, folder, &rules)).await?;
		let rules = rules.split(|byte| *byte == 0).filter(|name| !name.is_empty());
		// the one at the top can be new, and jj doesn't know it then
		let rules = rules.chain([&b".gitattributes"[..]]).map(|name| self.folder().join(OsStr::from_bytes(name)));
		let filters = Self::filters_in(rules.collect()).await?;
		Ok(filters.iter().any(|filter| filter == "lfs"))
	}

	/// what jj puts into the index where a conflict has more sides than git knows, so that nobody commits it with git
	const MORE_SIDES: &'static [u8] = b".jj-do-not-resolve-this-conflict";

	/// the files that are in conflict in the current change or in what it stands on, of which git has the last ones in
	/// its index, also once they are solved here
	const CONFLICTS: &'static str = concat!(
		"--template=conflicted_files.map(|file| file.path() ++ \"\\0\").join(\"\")",
		" ++ self.diff().files().map(|file| if(file.source().conflict(), file.source().path() ++ \"\\0\")).join(\"\")"
	);

	/// what git has begun here and not ended
	async fn git_halfway(&self, mut status: Status) -> Result<Option<git::Operation>, Failure> {
		// jj tells git of its own conflicts, which are no reason to wait, and git can't say whose they are
		if status.files.iter().any(|file| matches!(file.state, FileState::Conflicted(_))) {
			let known = ["log", "--no-graph", "--revisions=@", Self::CONFLICTS];
			let known = self.ask(|folder| Invocation::jj(Effect::Reads, folder, &known)).await?;
			let known = known.split(|byte| *byte == 0).chain([Self::MORE_SIDES]).collect::<BTreeSet<_>>();
			status.files.retain(|file| !known.contains(file.path.as_os_str().as_bytes()));
		}
		Ok(self.git.in_progress(&status).await?.map(|waits| waits.operation))
	}

	/// the current change as it was saved last, for a look from the outside, which saves nothing
	pub async fn last_status(&self) -> Result<Status, Failure> {
		self.git.check_programs().await?;
		self.status("@").await
	}

	/// the current change and its files in one state of the repository
	pub(super) async fn status(&self, operation: &str) -> Result<Status, Failure> {
		let options = ["log", "--no-graph", "--config=ui.log-word-wrap=false", "--revisions=@"];
		let change = |folder: &Path| {
			Invocation::jj(Effect::Reads, folder, &options)
				.option("--at-operation", operation)
				.option("--template", Status::template())
		};
		Status::parse_change(&self.ask(change).await?).ok_or(Failure::Unreadable(Unreadable::Status))
	}

	/// says each time when something was written that can change what shows, as it does for git
	pub async fn watch(self, changed: Sender<()>) -> Option<()> {
		let own = self.folder().join(".jj");
		let shared = own.join("repo");
		// in a workspace that was added it is a file with the way to the folder of the first one
		let shared = match fs::read(&shared).await {
			Ok(way) => own.join(OsStr::from_bytes(way.trim_ascii_end())),
			Err(_) => shared,
		};
		self.git.watch_with_jj(Some([own, shared]), changed).await
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{HeldBack, LeftOut, Reading, Saved},
		crate::{
			command::{Effect, Invocation, Others},
			git::{Half, Operation},
			jj::{Action, Repository},
			sandbox::Sandbox,
			vcs::{self, Change, Failure, FileState, Head, Status},
		},
		smol::{Timer, future},
		std::{
			fs,
			fs::Permissions,
			os::unix::fs::{PermissionsExt, symlink},
			path::{Path, PathBuf},
			process::{Child, Command, Stdio},
			thread,
			time::{Duration, Instant},
		},
	};

	impl Sandbox {
		fn jj_reading(&self, folder: &Path, is_asked_for: bool) -> Reading {
			smol::block_on(self.open_jj(folder).reading(is_asked_for))
		}

		/// how many states jj knows of the repository, which every save with a change in it adds one to
		pub fn jj_states(&self, folder: &Path) -> usize {
			let log = ["operation", "log", "--no-graph", "--template=\".\""];
			self.run(Invocation::jj(Effect::Reads, folder, &log)).output.len()
		}

		/// the file of an editor that says when it was opened, and writes its words once it may
		fn waiting_editor(&self) -> PathBuf {
			let (opened, may_end) = (self.root().join("opened"), self.root().join("may end"));
			let waits = Self::waits_for(&may_end);
			self.set_editor(&format!("touch '{}'; {waits}; echo words > \"$1\"", opened.display()))
		}

		fn waits_until_opened(&self) {
			let began = Instant::now();
			while !self.root().join("opened").exists() {
				assert!(began.elapsed() < Duration::from_secs(30), "the editor never opened");
				thread::sleep(Duration::from_millis(10));
			}
		}

		/// a jj that a shell started, as in a terminal, and that waits for its editor
		pub fn jj_in_terminal(&self, folder: &Path) -> Child {
			let mut shell = Command::new("/bin/sh");
			// a second command keeps the shell from becoming that jj itself
			shell.args(["-c", "\"$JJ\" describe; exit $?"]).current_dir(folder);
			shell.env("JJ", self.runner().jj()).env("JJ_CONFIG", Self::jj_config(self.root()));
			shell.env("HOME", self.root().join("home")).env("JJ_EDITOR", self.waiting_editor());
			let shell = shell.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn();
			let shell = shell.expect("a shell");
			self.waits_until_opened();
			shell
		}
	}

	impl Reading {
		fn files(&self) -> Vec<(&str, Option<&str>, FileState)> {
			let files = self.status.as_ref().expect("a status").files.iter();
			let name = |path: &'_ PathBuf| path.to_str().expect("a name").to_owned().leak() as &str;
			files.map(|file| (name(&file.path), file.original.as_ref().map(name), file.state)).collect()
		}
	}

	#[test]
	fn save_test_waits_while_another_jj_runs_in_this_folder() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("waits");
		sandbox.jj_commit(&folder, "one");
		let below = folder.join("be\\low");
		fs::create_dir(&below).expect("a folder");
		let mut terminal = sandbox.jj_in_terminal(&below);
		fs::write(folder.join("edit"), "1").expect("a file");
		let states = sandbox.jj_states(&folder);
		let reading = sandbox.jj_reading(&folder, false);
		// the repository shows all the same, only as it was
		assert!(reading.status.is_ok() && reading.references.is_ok());
		let Err(HeldBack::OtherJj(others)) = reading.saved else {
			panic!("saved while another jj ran: {:?}", reading.saved);
		};
		// nor does it help to come through a link
		let link = sandbox.root().join("link");
		symlink(&folder, &link).expect("a link");
		let through_it = smol::block_on(Others::running_jj(sandbox.runner(), &link));
		assert_eq!(through_it, Ok(Some(others.clone())));
		// a click changes nothing about it
		assert!(matches!(sandbox.jj_reading(&folder, true).saved, Err(HeldBack::OtherJj(_))));
		assert_eq!(sandbox.jj_states(&folder), states);
		// and another repository is no business of that one
		let elsewhere = sandbox.jj_repository("waits not");
		assert!(sandbox.jj_reading(&elsewhere, false).saved.is_ok());
		fs::write(sandbox.root().join("may end"), "").expect("a file");
		assert!(terminal.wait().expect("an end").success());
		smol::block_on(others.gone());
		let reading = sandbox.jj_reading(&folder, false);
		assert!(reading.saved.expect("saved").took_something);
		let log = ["log", "--no-graph", "--revisions=@", "--template=description ++ divergent ++ diff.files().len()"];
		let said = sandbox.run(Invocation::jj(Effect::Reads, &folder, &log)).output;
		assert_eq!(String::from_utf8_lossy(&said), "words\nfalse1");
	}

	#[test]
	fn save_test_nothing_while_the_app_changes_something_in_any_workspace() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("first");
		sandbox.jj_commit(&folder, "one");
		sandbox.jj(&folder, &["workspace", "add", "../second"]);
		let second = sandbox.root().join("second");
		let at_work = smol::block_on(sandbox.open_jj(&folder).git.alone()).expect("nothing else is at work");
		for folder in [&folder, &second] {
			fs::write(folder.join("edit"), "1").expect("a file");
			for is_asked_for in [false, true] {
				let reading = sandbox.jj_reading(folder, is_asked_for);
				assert_eq!(reading.saved, Err(HeldBack::Busy));
				// it shows all the same, only as it was
				assert!(reading.status.is_ok() && reading.references.is_ok() && reading.files().is_empty());
			}
		}
		drop(at_work);
		for folder in [&folder, &second] {
			assert!(sandbox.jj_reading(folder, false).saved.expect("saved").took_something);
		}
	}

	#[test]
	fn save_test_own_jj_is_no_other_one() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("own");
		let editor = format!("ui.editor='{}'", sandbox.waiting_editor().display());
		let describe = Invocation::jj(Effect::Writes, &folder, &["describe"]).option("--config", editor);
		thread::scope(|threads| {
			let own = threads.spawn(|| sandbox.run(describe));
			sandbox.waits_until_opened();
			let others = smol::block_on(Others::running_jj(sandbox.runner(), &folder));
			fs::write(sandbox.root().join("may end"), "").expect("a file");
			assert!(own.join().expect("an end").succeeded());
			assert_eq!(others, Ok(None));
		});
	}

	#[test]
	fn save_test_nothing_while_git_is_halfway() {
		let sandbox = Sandbox::new();
		for (number, (commands, expected)) in [
			(&[&["merge", "right"][..]][..], "merge"),
			(&[&["rebase", "right"]], "rebase"),
			(&[&["cherry-pick", "right"]], "cherry-pick"),
			(&[&["revert", "--no-edit", "base"]], "revert"),
			// these two leave no mark but the files in conflict
			(&[&["merge", "--squash", "right"]], "merge"),
			(&[&["stash"], &["checkout", "--quiet", "right"], &["stash", "pop"]], "stash"),
		]
		.into_iter()
		.enumerate()
		{
			let folder = sandbox.jj_repository(&format!("halfway {number}"));
			sandbox.jj_conflict(&folder);
			sandbox.jj(&folder, &["bookmark", "create", "base", "--revision=subject(base)"]);
			sandbox.jj(&folder, &["new", "left"]);
			if expected == "stash" {
				fs::write(folder.join("both"), "mine\n").expect("a file");
			}
			for command in commands {
				// each of them ends with the conflict that it is for
				sandbox.run(Invocation::git(Effect::Writes, &folder, command));
			}
			let states = sandbox.jj_states(&folder);
			for is_asked_for in [false, true] {
				let reading = sandbox.jj_reading(&folder, is_asked_for);
				assert!(reading.status.is_ok(), "{expected}");
				match reading.saved {
					Err(HeldBack::GitHalfway(operation)) => assert_eq!(operation.to_string(), expected),
					saved => panic!("{expected}: {saved:?}"),
				}
			}
			assert_eq!(sandbox.jj_states(&folder), states, "{expected}");
		}
	}

	#[test]
	fn save_test_conflict_of_jj_itself_is_nothing_that_git_waits_with() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("own conflict");
		sandbox.jj_conflict(&folder);
		fs::write(folder.join("edit"), "1").expect("a file");
		assert!(sandbox.jj_reading(&folder, false).saved.expect("saved").took_something);
		// one more on top, which is in the same conflict and has nothing in it
		sandbox.jj(&folder, &["new"]);
		let reading = sandbox.jj_reading(&folder, false);
		assert!(reading.saved.is_ok(), "{:?}", reading.saved);
		let inherited = FileState::InChange { change: None, is_conflicted: true };
		assert_eq!(reading.files(), [("both", None, inherited)]);
		// one with more sides than git knows is told to git with a name that no change has
		let three = sandbox.jj_repository("three sides");
		sandbox.jj_sides(&three, "file", Some(b"0\n"), &[Some(b"1\n"), Some(b"2\n"), Some(b"3\n")]);
		let reading = sandbox.jj_reading(&three, false);
		assert!(reading.saved.is_ok(), "{:?}", reading.saved);
		// every file counts where there are several
		let several = sandbox.jj_repository("several files");
		sandbox.jj_files_in_conflict(&several, &["a", "b c", "d"]);
		let reading = sandbox.jj_reading(&several, false);
		assert!(reading.saved.is_ok(), "{:?}", reading.saved);
		// a file that only git has in conflict still counts
		let blob = sandbox.text(&folder, &["rev-parse", "left:left"]);
		let sides = (1..=3).map(|side| format!("100644 {blob} {side}\tleft\n")).collect::<String>();
		let sides = format!("0 {} 0\tleft\n{sides}", "0".repeat(40));
		let write = Invocation::git(Effect::Writes, &folder, &["update-index", "--index-info"]);
		assert!(sandbox.run(write.input(sides.into_bytes())).succeeded());
		let saved = sandbox.jj_reading(&folder, false).saved;
		assert!(matches!(saved, Err(HeldBack::GitHalfway(_))), "{saved:?}");
	}

	#[test]
	fn save_test_stale_working_copy_is_said_and_history_still_reads() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("first");
		sandbox.jj_commit(&folder, "one");
		sandbox.jj(&folder, &["workspace", "add", "../second"]);
		let second = sandbox.root().join("second");
		fs::write(second.join("edit"), "1").expect("a file");
		assert!(sandbox.jj_reading(&second, false).saved.expect("saved").took_something);
		sandbox.jj(&folder, &["abandon", "second@"]);
		let reading = sandbox.jj_reading(&second, true);
		assert_eq!(reading.saved, Err(HeldBack::Stale));
		assert!(reading.status.is_ok() && reading.references.is_ok());
		let history = smol::block_on(sandbox.open_jj(&second).history(0, 10)).expect("a history");
		assert!(history.iter().any(|commit| commit.subject == "one"));
		// nothing was done about it, because that is for a click
		assert!(second.join("edit").exists());
	}

	#[test]
	fn update_stale_test_goes_on_and_keeps_every_edit_that_was_never_saved() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("first");
		sandbox.jj_commit(&folder, "one");
		sandbox.jj(&folder, &["workspace", "add", "../second"]);
		let second = sandbox.root().join("second");
		fs::write(second.join("edit"), "saved").expect("a file");
		assert!(sandbox.jj_reading(&second, false).saved.expect("saved").took_something);
		fs::write(second.join("edit"), "not saved").expect("a file");
		fs::write(second.join("new"), "not saved").expect("a file");
		sandbox.jj(&folder, &["abandon", "second@"]);
		assert_eq!(sandbox.jj_reading(&second, true).saved, Err(HeldBack::Stale));
		smol::block_on(sandbox.open_jj(&second).update_stale()).expect("updated");
		let reading = sandbox.jj_reading(&second, true);
		assert!(reading.saved.is_ok() && reading.files().is_empty());
		assert!(!second.join("edit").exists() && !second.join("new").exists());
		let holds_them = "--revision=files(\"edit\") & files(\"new\")";
		for name in ["edit", "new"] {
			let kept = sandbox.run(Invocation::jj(Effect::Reads, &second, &["file", "show", holds_them, name]));
			assert_eq!(String::from_utf8_lossy(&kept.output), "not saved");
		}
		// it does no harm where nothing is stale
		smol::block_on(sandbox.open_jj(&second).update_stale()).expect("nothing to do");
	}

	#[test]
	fn held_back_test_every_reason_says_what_to_do() {
		for (reason, words) in [
			(HeldBack::Setting, "This may be out of date. Refresh to see your files as they are now."),
			(
				HeldBack::GitHalfway(Operation::Merge(Vec::new())),
				"Git is in the middle of a merge. Finish or abort it in Terminal, then refresh.",
			),
			(
				HeldBack::GitHalfway(Operation::Patches),
				"Git is in the middle of applying patches. Finish or abort it in Terminal, then refresh.",
			),
			(
				HeldBack::GitHalfway(Operation::Stash(None)),
				"Git has files in conflict. Resolve them in Terminal, then refresh.",
			),
			(HeldBack::GitHalfway(Operation::Unknown), "Git has files in conflict. Resolve them in Terminal, then refresh."),
		] {
			assert_eq!(reason.to_string(), words);
		}
	}

	#[test]
	fn told_test_only_a_save_that_took_something_has_words_and_the_ones_of_jj_stay_as_they_are() {
		let saved = |took_something, imported: &[&str]| Saved {
			took_something,
			imported: imported.iter().copied().map(String::from).collect(),
			left_out: Vec::new(),
		};
		assert_eq!(saved(false, &[]).told(), None);
		assert_eq!(saved(true, &[]).told().as_deref(), Some("Refreshed, saved your changes"));
		assert_eq!(saved(true, &Saved::IMPORTED[1..]).told().as_deref(), Some(Saved::IMPORTED[1]));
		assert_eq!(saved(true, &Saved::IMPORTED).told(), Some(Saved::IMPORTED.join(" ")));
	}

	#[test]
	fn reason_test_limit_as_the_settings_of_jj_have_it() {
		for (limit, words) in [
			(1 << 20, "1 MB"),
			(10_000_000, "10 MB"),
			(1_572_864, "1536 KB"),
			(5 << 30, "5 GB"),
			(2_000, "2 KB"),
			(10, "10 bytes"),
		] {
			let file = LeftOut { path: PathBuf::from("a"), limit: Some(limit) };
			assert_eq!(file.reason(), format!("Left out because it's larger than {words}"));
		}
	}

	#[test]
	fn save_test_setting_off_saves_only_when_asked() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("setting");
		fs::write(folder.join("edit"), "1").expect("a file");
		sandbox.runner().save_when_asked(true);
		let reading = sandbox.jj_reading(&folder, false);
		assert_eq!((&reading.saved, reading.files()), (&Err(HeldBack::Setting), Vec::new()));
		let reading = sandbox.jj_reading(&folder, true);
		let added = FileState::InChange { change: Some(Change::Added), is_conflicted: false };
		assert_eq!(reading.files(), [("edit", None, added)]);
		// nothing was written since, so nothing can be out of date
		let nothing = Saved { took_something: false, imported: Vec::new(), left_out: Vec::new() };
		assert_eq!(sandbox.jj_reading(&folder, false).saved, Err(HeldBack::Setting), "another one knows of no save");
		let repository = sandbox.open_jj(&folder);
		let reads = |is_asked_for| smol::block_on(repository.reading(is_asked_for)).saved;
		assert!(reads(true).is_ok());
		assert_eq!(reads(false), Ok(nothing.clone()));
		let edits: [&dyn Fn(); 4] = [
			&|| fs::write(folder.join("edit"), "3").expect("a file"),
			&|| fs::write(folder.join("new"), "").expect("a file"),
			&|| fs::set_permissions(folder.join("new"), Permissions::from_mode(0o755)).expect("a mode"),
			&|| fs::remove_file(folder.join("edit")).expect("removed"),
		];
		for edit in edits {
			edit();
			assert_eq!(reads(false), Err(HeldBack::Setting));
			assert!(reads(true).expect("saved").took_something);
			assert_eq!(reads(false), Ok(nothing.clone()));
		}
		sandbox.runner().save_when_asked(false);
		fs::write(folder.join("edit"), "2").expect("a file");
		assert!(sandbox.jj_reading(&folder, false).saved.expect("saved").took_something);
	}

	#[test]
	fn save_test_repository_with_lfs_saves_only_when_asked() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("lfs");
		let rules = |folder: &Path, rules: &str| fs::write(folder.join(".gitattributes"), rules).expect("written");
		let is_held_back = || sandbox.jj_reading(&folder, false).saved == Err(HeldBack::Lfs);
		// one that jj has never seen
		rules(&folder, "*.bin filter=lfs diff=lfs merge=lfs -text\n");
		assert!(is_held_back());
		rules(&folder, "# *.bin filter=lfs\n*.txt text\n*.odd filter=lfsx\n");
		assert!(!is_held_back());
		let deep = folder.join("some/where");
		fs::create_dir_all(&deep).expect("folders");
		rules(&deep, "*.txt text\n*.psd\tfilter=lfs\n");
		// asked for, it is saved all the same
		let repository = sandbox.open_jj(&folder);
		let reads = |is_asked_for| smol::block_on(repository.reading(is_asked_for)).saved;
		assert!(reads(true).expect("saved").took_something);
		assert!(reads(false).is_ok());
		fs::write(folder.join("large.bin"), "1").expect("a file");
		assert_eq!(reads(false), Err(HeldBack::Lfs));
		fs::remove_file(deep.join(".gitattributes")).expect("removed");
		assert!(!is_held_back());
		// git reads no rules through a link
		symlink("/dev/zero", deep.join(".gitattributes")).expect("a link");
		sandbox.jj(&folder, &["status"]);
		assert!(!is_held_back());
	}

	#[test]
	fn save_test_files_left_out_are_named_with_their_size() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("large");
		sandbox.jj(&folder, &["config", "set", "--repo", "snapshot.max-new-file-size", "10"]);
		fs::create_dir(folder.join("sub")).expect("a folder");
		let names = ["big: one: 2B (2 bytes)", "line\n  feed", "plain", "sub/deep"];
		for name in names {
			fs::write(folder.join(name), "12345678901").expect("a file");
		}
		fs::write(folder.join("small"), "1").expect("a file");
		let left_out = names.map(|name| LeftOut { path: PathBuf::from(name), limit: Some(10) });
		for took_something in [true, false] {
			let mut saved = sandbox.jj_reading(&folder, false).saved.expect("saved");
			saved.left_out.sort_by(|one, other| one.path.cmp(&other.path));
			assert_eq!(saved, Saved { took_something, imported: Vec::new(), left_out: left_out.to_vec() });
		}
		// words that the app can't read are never taken for none
		assert_eq!(Saved::parse("Warning: Refused to snapshot some files:\n  plain is too large\nHint: no\n"), None);
	}

	#[test]
	fn save_test_what_git_did_in_terminal_is_said_as_jj_says_it() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("imported");
		sandbox.jj_commit(&folder, "one");
		let imported = || sandbox.jj_reading(&folder, false).saved.expect("saved").imported;
		assert_eq!(imported(), [""; 0]);
		sandbox.commit(&folder, "by git", "1\n");
		assert_eq!(imported(), [Saved::IMPORTED[0]]);
		assert_eq!(imported(), [""; 0]);
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "topic"]);
		sandbox.commit(&folder, "by git", "2\n");
		assert_eq!(imported(), Saved::IMPORTED);
		assert_eq!(imported(), [""; 0]);
		let head = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		assert_eq!(head, sandbox.jj_id(&folder, "@-"));
	}

	#[test]
	fn status_test_every_kind_of_change_is_told() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("status");
		for name in ["edited", "deleted", "moved", "linked"] {
			fs::write(folder.join(name), format!("{name}\nwith a second line\n")).expect("a file");
		}
		sandbox.jj(&folder, &["commit", "--message=base"]);
		fs::write(folder.join("edited"), "other").expect("a file");
		fs::write(folder.join("line\nfeed"), "new").expect("a file");
		fs::remove_file(folder.join("deleted")).expect("removed");
		fs::rename(folder.join("moved"), folder.join("there")).expect("moved");
		fs::remove_file(folder.join("linked")).expect("removed");
		symlink("edited", folder.join("linked")).expect("a link");
		let reading = sandbox.jj_reading(&folder, false);
		let state = |change| FileState::InChange { change: Some(change), is_conflicted: false };
		let expected = [
			("deleted", None, state(Change::Deleted)),
			("edited", None, state(Change::Modified)),
			("line\nfeed", None, state(Change::Added)),
			("linked", None, state(Change::TypeChanged)),
			("there", Some("moved"), state(Change::Renamed)),
		];
		assert_eq!(reading.files(), expected);
		let status = reading.status.expect("a status");
		let gone = status.files.iter().filter(|file| file.is_gone).map(|file| file.path.as_path());
		assert_eq!(gone.collect::<Vec<_>>(), [Path::new("deleted")]);
		let Head::Change { commit, change, unique } = &status.head else {
			panic!("no change: {:?}", status.head);
		};
		assert_eq!((commit, change), (&sandbox.jj_id(&folder, "@"), &sandbox.jj_change(&folder, "@")));
		assert!((1..8).contains(unique));
		assert_eq!(status.head.to_string(), change[..8]);
	}

	#[test]
	fn status_test_file_in_conflict_and_submodule_are_told_from_the_others() {
		let change = "k".repeat(32);
		let files = "M\0both\0both\0file\0conflict\0A\0sub\0sub\0\0git-submodule\0!\0both\0\0\0\0!\0alone\0\0\0\0";
		let status = Status::parse_change(format!("ab12\0{change}\x003\0{files}").as_bytes()).expect("a status");
		let files = status.files.iter().map(|file| (file.path.to_str(), file.state, file.submodule));
		let state = |change, is_conflicted| FileState::InChange { change, is_conflicted };
		let expected = [
			(Some("alone"), state(None, true), false),
			(Some("both"), state(Some(Change::Modified), true), false),
			(Some("sub"), state(Some(Change::Added), false), true),
		];
		assert_eq!(files.collect::<Vec<_>>(), expected);
		// a list that ends too early is no shorter list
		let cut = format!("ab12\0{change}\x003\0M\0both\0both\0");
		assert_eq!(Status::parse_change(cut.as_bytes()), None);
	}

	#[test]
	fn reading_test_all_of_it_is_from_one_state_that_every_change_moves_on() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("state");
		let state = || sandbox.jj_reading(&folder, false).operation.expect("a state");
		let first = state();
		assert_eq!(state(), first);
		sandbox.jj(&folder, &["new"]);
		let second = state();
		assert_ne!(second, first);
		// what was read in an older state stays what it was
		let repository = sandbox.open_jj(&folder);
		let status = smol::block_on(repository.status(&first)).expect("a status");
		let Head::Change { commit, .. } = status.head else {
			panic!("no change");
		};
		assert_eq!(commit, sandbox.jj_id(&folder, "@-"));
	}

	#[test]
	fn save_test_goes_on_to_its_end_when_nobody_waits_for_it_anymore() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("left");
		let repository = sandbox.open_jj(&folder);
		let [begun, ended] = ["begun", "ended"].map(|name| sandbox.root().join(name));
		let script = format!(
			"case \"$*\" in *'util snapshot'*) touch '{}'; sleep 0.5; touch '{}';; esac\nexec '{}' \"$@\"",
			begun.display(),
			ended.display(),
			sandbox.runner().jj().display()
		);
		sandbox.runner().use_jj(sandbox.program_at("slow/jj", &script));
		let until = async |file: &Path| {
			let began = Instant::now();
			while !file.exists() {
				assert!(began.elapsed() < Duration::from_secs(30), "{} never came", file.display());
				Timer::after(Duration::from_millis(5)).await;
			}
		};
		let is_read = async { repository.reading(false).await.saved.is_ok() };
		let was_left = smol::block_on(future::or(is_read, async {
			until(&begun).await;
			false
		}));
		assert!(!was_left && !ended.exists(), "it has ended before it was left");
		smol::block_on(until(&ended));
	}

	#[test]
	fn reading_test_program_that_is_not_allowed_anymore_is_asked_about_also_where_nothing_is_saved() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("named");
		sandbox.runner().save_when_asked(true);
		sandbox.git(&folder, &["config", "filter.odd.clean", "touch ran"]);
		let refused = smol::block_on(Repository::open(&folder, sandbox.runner().clone(), &[])).expect_err("a question");
		let Failure::NamesPrograms(asked) = refused.clone() else { panic!("{refused:?}") };
		let opened = smol::block_on(Repository::open(&folder, sandbox.runner().clone(), &[asked]));
		let repository = vcs::Repository::from(opened.expect("allowed"));
		assert_eq!(repository.allowed_here().len(), 1);
		let vcs::Repository::Jj(jj) = &repository else { panic!("git") };
		assert!(smol::block_on(jj.reading(false)).status.is_ok());
		repository.allow(Vec::new());
		let reading = smol::block_on(jj.reading(false));
		assert_eq!((reading.status, reading.references.err()), (Err(refused.clone()), Some(refused)));
	}

	#[test]
	fn git_halfway_test_conflict_of_the_parents_that_is_solved_here_holds_nothing_back() {
		for by_the_app in [false, true] {
			let sandbox = Sandbox::new();
			let folder = sandbox.jj_repository("merged");
			let file = folder.join("file");
			for (onto, name) in [("root()", "start"), ("subject(start)", "left"), ("subject(start)", "right")] {
				sandbox.jj(&folder, &["new", onto]);
				sandbox.jj(&folder, &["describe", "--message", name]);
				fs::write(&file, name).expect("a file");
			}
			sandbox.jj(&folder, &["new", "subject(left)", "subject(right)"]);
			let is_saved = || {
				let reading = sandbox.jj_reading(&folder, false);
				assert!(reading.saved.is_ok(), "{:?}", reading.saved);
			};
			is_saved();
			match by_the_app {
				true => {
					let solve = sandbox.jj_take(&folder, "@", "file", Half::Here);
					sandbox.jj_apply(&folder, solve).expect("solved");
				}
				false => fs::write(&file, "both").expect("solved"),
			}
			is_saved();
			fs::write(folder.join("more"), "1").expect("a file");
			is_saved();
			let step = sandbox.jj_step(&folder);
			sandbox.jj_apply(&folder, Action::Undo(step)).expect("undone");
			is_saved();
		}
	}

	#[test]
	fn save_test_new_files_that_the_settings_leave_to_me_are_named_until_they_are_tracked() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("mine");
		sandbox.jj_commit(&folder, "one");
		sandbox.jj(&folder, &["config", "set", "--repo", "snapshot.auto-track", "\"glob:'*.rs' | 'one.txt'\""]);
		sandbox.jj(&folder, &["config", "set", "--repo", "snapshot.max-new-file-size", "10"]);
		sandbox.jj(&folder.join(".jj"), &["git", "init", "--colocate", "../inner"]);
		for (name, content) in [("a.rs", "1"), ("notes", "1"), ("large.rs", "12345678901"), ("one.txt", "edited")] {
			fs::write(folder.join(name), content).expect("a file");
		}
		let left_out = |limits: &[(&str, Option<u64>)]| {
			let mut found = sandbox.jj_reading(&folder, false).saved.expect("saved").left_out;
			found.sort_by(|one, other| one.path.cmp(&other.path));
			let named = limits.iter().map(|(name, limit)| LeftOut { path: PathBuf::from(name), limit: *limit });
			assert_eq!(found, named.collect::<Vec<_>>());
			assert!(found.iter().all(|file| file.limit.is_some() || file.reason().ends_with("snapshot.auto-track")));
		};
		left_out(&[("large.rs", Some(10)), ("notes", None)]);
		sandbox.jj_apply(&folder, Action::Track(PathBuf::from("notes"))).expect("tracked");
		left_out(&[("large.rs", Some(10))]);
	}

	#[test]
	fn save_test_operation_that_was_abandoned_leaves_the_other_workspace_stale() {
		let sandbox = Sandbox::new();
		let (main, side) = sandbox.jj_workspace("side");
		sandbox.jj_commit(&main, "more");
		sandbox.jj(&main, &["operation", "abandon", "..@-"]);
		fs::write(side.join("edit"), "1").expect("a file");
		assert_eq!(sandbox.jj_reading(&side, false).saved, Err(HeldBack::Stale));
		smol::block_on(sandbox.open_jj(&side).update_stale()).expect("updated");
		assert!(sandbox.jj_reading(&side, false).saved.is_ok());
	}
}
