use {
	super::{Field, Repository},
	notify::{Event, PathOp, Watcher},
	smol::{
		Timer,
		channel::{self, Receiver, Sender, TrySendError},
		future,
	},
	std::{
		collections::BTreeSet,
		ffi::OsStr,
		iter,
		os::unix::ffi::OsStrExt,
		path::{Path, PathBuf},
		time::{Duration, Instant},
	},
};

/// tells what was written in a repository and shows from what git, a build or the app writes for itself
struct Watching {
	repository: Repository,
	/// the top folder of the working tree as the disk spells it, which is how the disk names what was written
	top: PathBuf,
	/// the git folder of this working tree and the one that it shares with others, which are mostly the same
	git: [PathBuf; 2],
	/// the folder of jj in this workspace and the one that it shares with others, in a repository that jj shares
	jj: Option<[PathBuf; 2]>,
	/// the activity log, which can lie in a repository that begins in my home
	log: PathBuf,
	/// the folders that git ignores, as far as it was asked, so that a build costs one question and not one for
	/// each file
	/// forgotten with every change that shows, because that can be one of the rules
	ignored: BTreeSet<PathBuf>,
}

impl Watching {
	/// an editor and git write several files for one change, so it is one until nothing was written for this long
	const SETTLES: Duration = Duration::from_millis(300);
	/// what is written without a rest for longer than this, as by a build, shows meanwhile
	const SHOWS_AT_LAST: Duration = Duration::from_secs(2);
	/// of more files than this only their folders are asked about, where a build is found out as well
	const FILES_AT_ONCE: usize = 100;

	async fn new(repository: Repository, jj: Option<[PathBuf; 2]>) -> Option<Self> {
		let shared = repository.shared_directory().await.ok()?;
		let jj = match jj {
			Some([own, shared]) => Some([own.canonicalize().ok()?, shared.canonicalize().ok()?]),
			None => None,
		};
		Some(Self {
			top: repository.folder.canonicalize().ok()?,
			git: [repository.git_directory.canonicalize().ok()?, shared.canonicalize().ok()?],
			jj,
			log: repository.runner.log().folder().canonicalize().ok()?,
			repository,
			ignored: BTreeSet::new(),
		})
	}

	/// the rest of a path that is inside of a git folder, also inside the one of a repository further down
	fn inside_git(&self, path: &Path) -> Option<PathBuf> {
		let mut ours = self.git.iter();
		if let Some(inside) = ours.find_map(|git| path.strip_prefix(git).ok()) {
			return Some(inside.to_path_buf());
		}
		let mut parts = path.strip_prefix(&self.top).ok()?.iter();
		parts.find(|part| *part == ".git").map(|_| parts.collect())
	}

	/// the folders in a git folder whose files can change what shows, and first the one of its objects, whose
	/// files can't
	const FOLDERS: [&'static str; 8] =
		["objects", "refs", "logs", "info", "reftable", "rebase-merge", "rebase-apply", "sequencer"];
	/// the files beside them that can change what shows, as can each one whose name ends in `HEAD`, which tells
	/// of a commit
	const FILES: [&'static str; 6] = ["index", "config", "config.worktree", "packed-refs", "gitdir", "locked"];

	/// whether something in a git folder can change what shows, which is what git keeps there under a name that
	/// is known here and never a lock or what the app keeps there for an undo
	/// git and the programs that it runs also write there while they only read, as with an index in two parts or
	/// a filter with files of its own, so what is not known does not count
	fn shows(inside: &Path) -> bool {
		// a branch can have any of these names, and stands behind the word that comes first
		let mut kinds = inside.iter();
		let kind = kinds.find(|part| Self::FOLDERS.iter().any(|folder| part == folder));
		let is_known = match (kind, inside.file_name().and_then(OsStr::to_str)) {
			(Some(kind), _) => kind != "objects",
			(None, Some(name)) => Self::FILES.contains(&name) || name.ends_with("HEAD"),
			(None, None) => false,
		};
		// what jj keeps there holds its commits for git and says nothing that jj doesn't say itself
		let is_ours = ["gooey", "refs/gooey", "refs/jj"].map(|ours| inside.starts_with(ours));
		is_known && inside.extension() != Some(OsStr::new("lock")) && is_ours == [false; 3]
	}

	/// whether something in a folder of jj can change what shows, and nothing for what is in none
	/// that is the state of the repository and the one of the files here, because jj writes one of the two with
	/// everything that it does
	/// every save puts a lock and a file for the moment beside them, also one that finds nothing to save, so only what is
	/// known here counts, or each save would be heard and followed by another
	fn shows_of_jj(&self, path: &Path) -> Option<bool> {
		let [own, shared] = self.jj.as_ref()?;
		if let Ok(inside) = path.strip_prefix(shared) {
			let state = inside.strip_prefix("op_heads/heads").ok();
			return Some(state.is_some_and(|state| Field::hash(state.as_os_str().as_bytes()).is_some()));
		}
		let inside = path.strip_prefix(own).ok()?;
		Some(["working_copy/checkout", "working_copy/tree_state"].iter().any(|known| inside == Path::new(known)))
	}

	/// whether something among what was written can change what shows
	async fn matters(&mut self, written: BTreeSet<PathBuf>) -> bool {
		let mut names = Vec::new();
		for path in written {
			if path.starts_with(&self.log) {
				continue;
			}
			let shows = self.shows_of_jj(&path);
			match shows.or_else(|| self.inside_git(&path).map(|inside| Self::shows(&inside))) {
				Some(true) => {
					self.ignored.clear();
					return true;
				}
				Some(false) => {}
				// a file of rules counts whatever it says about itself
				None if path.ends_with(".gitignore") => {
					self.ignored.clear();
					return true;
				}
				None => names.push(path.strip_prefix(&self.top).unwrap_or(&path).to_path_buf()),
			}
		}
		let is_among = |name: &Path, folders: &BTreeSet<PathBuf>| {
			let mut above = name.ancestors();
			above.any(|above| folders.contains(above))
		};
		names.retain(|name| !is_among(name, &self.ignored));
		let above = names.iter().flat_map(|name| name.ancestors().skip(1));
		let above = above.filter(|folder| !folder.as_os_str().is_empty());
		let mut folders = above.map(Path::to_path_buf).collect::<BTreeSet<_>>();
		// the files of a repository of its own show nowhere, and git answers no question about them
		let own = folders.iter();
		let own = own.filter(|folder| self.top.join(folder).join(".git").exists());
		let own = own.cloned().collect::<BTreeSet<_>>();
		names.retain(|name| !is_among(name, &own));
		folders.retain(|folder| !is_among(folder, &own));
		let mut asked = Vec::from_iter(folders.iter().cloned());
		let are_few = names.len() <= Self::FILES_AT_ONCE;
		if are_few {
			asked.extend(names.iter().cloned());
		}
		// where git can't tell, one refresh too many does no harm
		let ignored = self.repository.ignored_by(&[], &asked).await;
		let ignored = ignored.unwrap_or_default();
		names.retain(|name| !is_among(name, &ignored));
		// a build writes a file or two beside its folders, which are few enough once the folders took theirs away
		if !are_few && names.len() <= Self::FILES_AT_ONCE {
			let beside = self.repository.ignored_by(&[], &names).await;
			let beside = beside.unwrap_or_default();
			names.retain(|name| !beside.contains(name));
		}
		if !names.is_empty() {
			self.ignored.clear();
			return true;
		}
		let ignored = ignored.into_iter();
		self.ignored.extend(ignored.filter(|path| folders.contains(path)));
		false
	}

	async fn listen(mut self, events: Receiver<notify::Result<Event>>, changed: Sender<()>) {
		while let Ok(first) = events.recv().await {
			let began = Instant::now();
			let mut heard = vec![first];
			// a checkout in a terminal writes for longer than an editor and is one change all the same, which a
			// look at the repository for each part of it would only write into the activity log
			while began.elapsed() < Self::SHOWS_AT_LAST {
				let settled = async {
					Timer::after(Self::SETTLES).await;
					None
				};
				match future::or(async { events.recv().await.ok() }, settled).await {
					Some(next) => heard.push(next),
					None => break,
				}
			}
			let mut written = BTreeSet::new();
			let mut has_lost_some = false;
			for event in heard {
				match event {
					Ok(event) if !event.need_rescan() => written.extend(event.paths),
					_ => has_lost_some = true,
				}
			}
			// nobody knows what was written then, and it can be one of the rules
			if has_lost_some {
				self.ignored.clear();
			}
			if (has_lost_some || self.matters(written).await) && matches!(changed.try_send(()), Err(TrySendError::Closed(())))
			{
				return;
			}
		}
	}
}

impl Repository {
	/// says each time when something was written that can change what shows, for as long as somebody listens
	/// one word at most waits to be heard, because one look at the repository answers for all of them
	/// gives up without a word where the folders can't be watched, as those of a disk that is away
	pub async fn watch(self, changed: Sender<()>) -> Option<()> {
		self.watch_with_jj(None, changed).await
	}

	/// the same in a repository that jj shares, with the two folders of jj
	pub(crate) async fn watch_with_jj(self, jj: Option<[PathBuf; 2]>, changed: Sender<()>) -> Option<()> {
		let watching = Watching::new(self, jj).await?;
		let (heard, events) = channel::unbounded();
		let mut watcher = notify::recommended_watcher(move |event| {
			heard.try_send(event).ok();
		})
		.ok()?;
		// all at once, because each one that is added later has the disk go through what it wrote down before, and
		// on a busy mac that takes minutes
		let folders = iter::once(&watching.top).chain(&watching.git).chain(watching.jj.iter().flatten());
		let folders = folders.map(PathOp::watch_recursive);
		watcher.update_paths(folders.collect()).ok()?;
		watching.listen(events, changed).await;
		Some(())
	}
}

#[cfg(test)]
mod tests {
	use {
		super::Watching,
		crate::{git::Repository, jj, sandbox::Sandbox},
		notify::{Event, EventKind, event::Flag},
		smol::{
			Task, Timer,
			channel::{self, Receiver},
			future,
		},
		std::{
			collections::{BTreeMap, BTreeSet},
			fs, iter,
			path::{Path, PathBuf},
			sync::Arc,
			thread,
			time::{Duration, Instant, SystemTime},
		},
	};

	/// somebody who listens to a repository on the disk
	struct Listener {
		changes: Receiver<()>,
		_watching: Task<Option<()>>,
	}

	impl Listener {
		fn new(sandbox: &Sandbox, folder: &Path) -> Self {
			// a linked tree has its git folder somewhere else, which only the real way to open it finds
			let opened = Repository::open(folder, Arc::clone(sandbox.runner()), &[]);
			let repository = smol::block_on(opened).expect("a repository");
			let (changed, changes) = channel::bounded(1);
			Self { changes, _watching: smol::spawn(repository.watch(changed)) }
		}

		/// the same for a repository that jj shares
		fn with_jj(sandbox: &Sandbox, folder: &Path) -> Self {
			let opened = jj::Repository::open(folder, Arc::clone(sandbox.runner()), &[]);
			let repository = smol::block_on(opened).expect("a repository");
			let (changed, changes) = channel::bounded(1);
			Self { changes, _watching: smol::spawn(repository.watch(changed)) }
		}

		fn hears_within(&self, wait: Duration) -> bool {
			smol::block_on(future::or(async { self.changes.recv().await.is_ok() }, async {
				Timer::after(wait).await;
				false
			}))
		}

		/// does something until it was heard, because macos tells late, or not at all, of what is written while many
		/// builds run
		fn hears(&self, mut change: impl FnMut(usize)) {
			while self.hears_within(Duration::from_secs(2)) {}
			let heard = (0..100).any(|time| {
				change(time);
				self.hears_within(Duration::from_secs(3))
			});
			assert!(heard, "never heard");
		}
	}

	impl Sandbox {
		fn watching(&self, folder: &Path) -> Watching {
			smol::block_on(Watching::new(self.open(folder), None)).expect("a repository")
		}

		/// what somebody hears of events that come at once, and how many commands it took
		fn heard(&self, folder: &Path, events: Vec<notify::Result<Event>>) -> (usize, usize) {
			let watching = self.watching(folder);
			let before = self.entries().len();
			let (disk, told) = channel::unbounded();
			let (changed, changes) = channel::bounded(1);
			for event in events {
				disk.try_send(event).expect("somebody listens");
			}
			drop(disk);
			smol::block_on(watching.listen(told, changed));
			let words = iter::from_fn(|| changes.try_recv().ok()).count();
			(words, self.entries().len() - before)
		}

		/// when each file and folder was last written, and a folder also where a lock came and went in it
		fn times(folder: &Path) -> BTreeMap<PathBuf, SystemTime> {
			let made = folder.symlink_metadata().and_then(|file| file.modified());
			let mut times = BTreeMap::from([(folder.to_path_buf(), made.expect("a time"))]);
			if folder.is_dir() {
				for file in fs::read_dir(folder).expect("a folder") {
					times.extend(Self::times(&file.expect("a file").path()));
				}
			}
			times
		}
	}

	impl Watching {
		fn is_told(&mut self, names: &[&str]) -> bool {
			let written = names.iter().map(|name| self.top.join(name));
			let written = written.collect::<BTreeSet<_>>();
			smol::block_on(self.matters(written))
		}
	}

	#[test]
	fn matters_test_only_what_can_change_what_shows_counts() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("counts", &[("file", b"1\n")]);
		fs::create_dir(folder.join("built")).expect("a folder");
		sandbox.commit(&folder, "built/kept", "1\n");
		fs::write(folder.join(".gitignore"), "built/\n*.log\n").expect("written");
		sandbox.git(&folder, &["init", "--quiet", "nested"]);
		for (name, counts) in [
			("file", true),
			("new", true),
			("no longer there", true),
			("a/b/c", true),
			(".gitignore", true),
			// a file that git tracks shows its changes wherever it is
			("built/kept", true),
			("built/made", false),
			("some.log", false),
			(".git/index", true),
			(".git/HEAD", true),
			(".git/config", true),
			(".git/info/exclude", true),
			(".git/MERGE_HEAD", true),
			(".git/packed-refs", true),
			(".git/refs/stash", true),
			(".git/refs/heads/main", true),
			// branches with the names of what doesn't count
			(".git/refs/heads/objects/one", true),
			(".git/refs/heads/gooey/one", true),
			(".git/index.lock", false),
			(".git/refs/heads/main.lock", false),
			(".git/objects/12/3456", false),
			(".git/objects/pack/tmp_pack", false),
			(".git/modules/sub/objects/12/3456", false),
			(".git/gooey/undo", false),
			(".git/refs/gooey/undo/1", false),
			("nested/file", false),
			("nested/.git/objects/12/3456", false),
		] {
			let mut watching = sandbox.watching(&folder);
			assert_eq!(watching.is_told(&[name]), counts, "{name}");
		}
		// one that counts is not drowned by others that don't
		let mut watching = sandbox.watching(&folder);
		assert!(!watching.is_told(&["built/made", "some.log", ".git/index.lock"]));
		assert!(watching.is_told(&["built/made", "some.log", ".git/index.lock", "file"]));
	}

	#[test]
	fn matters_test_build_costs_one_question_until_the_rules_change() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("build", &[(".gitignore", b"/target\n")]);
		fs::create_dir(folder.join("target")).expect("a folder");
		let mut watching = sandbox.watching(&folder);
		let names = (0..5000).map(|number| format!("target/{}/{number}", number % 50));
		let names = names.collect::<Vec<_>>();
		let names = names.iter().map(String::as_str).collect::<Vec<_>>();
		let before = sandbox.entries().len();
		for _ in 0..3 {
			assert!(!watching.is_told(&names));
		}
		assert_eq!(sandbox.entries().len(), before + 1);
		fs::write(folder.join(".gitignore"), "").expect("written");
		assert!(watching.is_told(&[".gitignore"]));
		assert!(watching.is_told(&names));
	}

	#[test]
	fn listen_test_many_events_are_one_word_and_lost_ones_count_as_a_change() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("events", &[(".gitignore", b"/target\n")]);
		let top = folder.canonicalize().expect("a folder");
		let event = |name: &str| Ok(Event::new(EventKind::Any).add_path(top.join(name)));
		let many = |folder: &str| {
			let names = (0..5000).map(|number| event(&format!("{folder}/{number}")));
			names.collect::<Vec<_>>()
		};
		assert_eq!(sandbox.heard(&folder, many("source")).0, 1);
		fs::create_dir(folder.join("target")).expect("a folder");
		assert_eq!(sandbox.heard(&folder, many("target")), (0, 1));
		let lost = Event::new(EventKind::Other).set_flag(Flag::Rescan);
		assert_eq!(sandbox.heard(&folder, vec![Ok(lost)]), (1, 0));
		let broken = notify::Error::generic("broken");
		assert_eq!(sandbox.heard(&folder, vec![Err(broken)]), (1, 0));
	}

	#[test]
	fn listen_test_folder_that_was_ignored_before_events_were_lost_is_asked_about_anew() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("lost", &[(".gitignore", b"/target\n")]);
		fs::create_dir(folder.join("target")).expect("a folder");
		let top = folder.canonicalize().expect("a folder");
		let written = |name: &str| Ok(Event::new(EventKind::Any).add_path(top.join(name)));
		let watching = sandbox.watching(&folder);
		let asked = sandbox.entries().len();
		let (disk, told) = channel::unbounded();
		let (changed, changes) = channel::unbounded();
		let listening = thread::spawn(move || smol::block_on(watching.listen(told, changed)));
		// a build, which is no change once git has answered the one question about it
		disk.try_send(written("target/1")).expect("somebody listens");
		let is_answered = || {
			let entries = sandbox.entries();
			entries.get(asked).is_some_and(|asked| asked.end.is_some())
		};
		let began = Instant::now();
		while !is_answered() {
			assert!(began.elapsed() < Duration::from_secs(20), "it never was");
			thread::sleep(Duration::from_millis(10));
		}
		// the rule goes, and the disk loses the word about that
		fs::write(folder.join(".gitignore"), "").expect("written");
		let lost = Event::new(EventKind::Other).set_flag(Flag::Rescan);
		disk.try_send(Ok(lost)).expect("somebody listens");
		smol::block_on(changes.recv()).expect("what was lost counts as a change");
		// from here on the build shows
		disk.try_send(written("target/2")).expect("somebody listens");
		drop(disk);
		listening.join().expect("listened to the end");
		assert_eq!(changes.try_recv(), Ok(()));
	}

	#[test]
	fn matters_test_rules_that_ignore_their_own_file_still_count_when_they_change() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("own rule", &[("file", b"1\n")]);
		fs::write(folder.join(".gitignore"), ".gitignore\n/target\n").expect("written");
		fs::create_dir(folder.join("target")).expect("a folder");
		let mut watching = sandbox.watching(&folder);
		assert!(!watching.is_told(&["target/made"]));
		fs::write(folder.join(".gitignore"), ".gitignore\n").expect("written");
		assert!(watching.is_told(&[".gitignore"]));
		assert!(watching.is_told(&["target/made"]));
	}

	#[test]
	fn listen_test_what_is_written_bit_by_bit_is_one_word_and_a_writer_that_never_rests_is_heard_meanwhile() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("bit by bit", &[("file", b"1\n")]);
		let top = folder.canonicalize().expect("a folder");
		// a checkout in a terminal or a tool that rewrites many files goes on for longer than one file settles
		let gap = Watching::SETTLES / 10;
		let words = |writes: u32| {
			let watching = sandbox.watching(&folder);
			let (disk, told) = channel::unbounded();
			let (changed, changes) = channel::unbounded();
			let file = top.join("file");
			let began = Instant::now();
			// on a thread of its own, because the tests beside this one keep the shared one busy
			let writer = thread::spawn(move || {
				let (mut pauses, mut last) = (0, Instant::now());
				for _ in 0..writes {
					let event = Event::new(EventKind::Any).add_path(file.clone());
					let now = Instant::now();
					disk.try_send(Ok(event)).expect("somebody listens");
					pauses += usize::from(last.elapsed() >= Watching::SETTLES);
					last = now;
					thread::sleep(gap);
				}
				pauses
			});
			smol::block_on(watching.listen(told, changed));
			// a busy computer pauses the writer for so long that it settles, and each time is rightly a word more
			let pauses = writer.join().expect("written");
			let waits = began.elapsed().as_millis() / Watching::SHOWS_AT_LAST.as_millis();
			let most = 1 + pauses + usize::try_from(waits).expect("a few");
			(iter::from_fn(|| changes.try_recv().ok()).count(), most)
		};
		// a second of writing, which was a word for each time that it settled
		let (heard, most) = words(30);
		assert!((1..=most).contains(&heard), "{heard} of {most}");
		// and one that goes on for twice as long as anybody waits is not kept back until its end, nor heard as
		// often as it would settle
		let long = 2 * Watching::SHOWS_AT_LAST.as_millis() / gap.as_millis();
		let (heard, most) = words(u32::try_from(long).expect("a few"));
		assert!((2..=most).contains(&heard), "{heard} of {most}");
	}

	#[test]
	fn watch_test_reading_writes_nothing_so_that_no_refresh_starts_the_next_one() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("reads", &[("file", b"1\n"), ("same", b"1\n")]);
		fs::write(folder.join("file"), "2\n").expect("written");
		// the index no longer fits this file, which has git write the index anew where it may
		fs::write(folder.join("same"), "1\n").expect("written");
		let before = Sandbox::times(&folder);
		let repository = sandbox.open(&folder);
		smol::block_on(async {
			repository.status().await.expect("a status");
			repository.references().await.expect("references");
			repository.committer().await.expect("a committer");
			repository.stashes().await.expect("stashes");
		});
		repository.undoable();
		assert_eq!(Sandbox::times(&folder), before);
	}

	#[test]
	fn watch_test_linked_tree_hears_its_files_its_index_and_the_branches_it_shares() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("shares", &[("file", b"1\n")]);
		sandbox.git(&folder, &["branch", "side"]);
		let linked = sandbox.linked_tree(&folder, "linked", "side");
		let listener = Listener::new(&sandbox, &linked);
		let write = |time: usize| fs::write(linked.join("file"), format!("{time}\n"));
		listener.hears(|time| write(time).expect("written"));
		listener.hears(|time| {
			let options = ["--quiet", "--delete"];
			let made = &["branch", options[time % 2], "another"][..];
			sandbox.git(&folder, made);
		});
		// the word is about the index, because nothing is written to the file meanwhile
		listener.hears(|time| {
			let options = [&["add", "file"][..], &["reset", "--quiet"]];
			sandbox.git(&linked, options[time % 2]);
		});
	}

	#[test]
	fn watch_test_folder_that_is_moved_away_and_back_is_still_heard_and_a_missing_one_ends_it() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("moved", &[("file", b"1\n")]);
		let away = sandbox.root().join("away");
		let listener = Listener::new(&sandbox, &folder);
		let write = |time: usize| fs::write(folder.join("file"), format!("{time}\n"));
		listener.hears(|time| write(time).expect("written"));
		fs::rename(&folder, &away).expect("moved");
		let (changed, _changes) = channel::bounded(1);
		assert_eq!(smol::block_on(sandbox.open(&folder).watch(changed)), None);
		fs::rename(&away, &folder).expect("moved back");
		listener.hears(|time| write(time).expect("written"));
	}

	#[test]
	fn watch_test_reading_a_split_index_starts_no_refresh_that_starts_the_next_one() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("split", &[("file", b"1\n")]);
		sandbox.git(&folder, &["update-index", "--split-index"]);
		fs::write(folder.join("file"), "2\n").expect("written");
		let before = Sandbox::times(&folder);
		smol::block_on(sandbox.open(&folder).status()).expect("a status");
		let after = Sandbox::times(&folder).into_iter();
		let written = after.filter(|(file, time)| before.get(file) != Some(time));
		let written = written.map(|(file, _)| file).collect::<Vec<_>>();
		let names = written.iter().filter_map(|file| file.strip_prefix(&folder).ok()?.to_str());
		let names = names.collect::<Vec<_>>();
		let mut watching = sandbox.watching(&folder);
		assert!(!watching.is_told(&names), "{names:?}");
	}

	#[test]
	fn matters_test_large_build_with_one_ignored_file_beside_its_folders_is_no_change() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("large build", &[(".gitignore", b"*.log\n")]);
		// a build folder that brings its own rule, as those of meson and of python do
		fs::create_dir_all(folder.join("build/parts")).expect("a folder");
		fs::write(folder.join("build/.gitignore"), "*\n").expect("written");
		let mut names = (0..5000).map(|number| format!("build/parts/{number}"));
		let mut names = Vec::from_iter(names.by_ref());
		names.push(String::from("build/progress"));
		names.push(String::from("build.log"));
		let names = names.iter().map(String::as_str).collect::<Vec<_>>();
		// nothing of it shows
		assert_eq!(sandbox.text(&folder, &["status", "--porcelain", "-uall"]), "");
		assert!(!sandbox.watching(&folder).is_told(&names[5000..]));
		assert!(!sandbox.watching(&folder).is_told(&names));
	}

	#[test]
	fn matters_test_of_jj_only_the_state_of_the_repository_and_of_the_files_counts() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("counts");
		for (name, counts) in [
			(".jj/repo/op_heads/heads/12ab", true),
			(".jj/working_copy/checkout", true),
			(".jj/working_copy/tree_state", true),
			(".jj/working_copy/working_copy.lock", false),
			(".jj/working_copy/.tmpAR5gd6", false),
			(".jj/repo/op_heads/heads/lock", false),
			(".jj/working_copy", false),
			(".jj/repo/op_heads/heads", false),
			(".jj/repo", false),
			(".jj", false),
			(".jj/repo/op_heads/lock", false),
			(".jj/repo/op_store/operations/12ab", false),
			(".jj/repo/index/segments/12ab", false),
			(".jj/repo/store/extra/heads/12ab", false),
			(".jj/.gitignore", false),
			(".git/refs/jj/keep/12ab", false),
			(".git/refs/heads/jj/keep", true),
			(".git/HEAD", true),
			("file", true),
		] {
			let own = folder.join(".jj");
			let jj = Some([own.clone(), own.join("repo")]);
			let mut watching = smol::block_on(Watching::new(sandbox.open(&folder), jj)).expect("a repository");
			assert_eq!(watching.is_told(&[name]), counts, "{name}");
		}
	}

	#[test]
	fn watch_test_jj_in_terminal_shows() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("terminal");
		let listener = Listener::with_jj(&sandbox, &folder);
		listener.hears(|_| {
			sandbox.jj(&folder, &["new"]);
		});
	}

	#[test]
	fn watch_test_edited_file_shows() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("edited");
		let listener = Listener::with_jj(&sandbox, &folder);
		listener.hears(|time| fs::write(folder.join("file"), time.to_string()).expect("written"));
	}

	#[test]
	fn watch_test_save_without_edits_is_followed_by_nothing() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("quiet");
		sandbox.jj_commit(&folder, "one");
		let opened = jj::Repository::open(&folder, Arc::clone(sandbox.runner()), &[]);
		let repository = smol::block_on(opened).expect("a repository");
		let reads = || smol::block_on(repository.reading(false)).saved.expect("saved").took_something;
		let listener = Listener::with_jj(&sandbox, &folder);
		listener.hears(|time| fs::write(folder.join("file"), time.to_string()).expect("written"));
		assert!(reads());
		// what the save wrote is heard once more, and the look after that finds nothing new
		while listener.hears_within(Duration::from_secs(2)) {}
		for _ in 0..2 {
			assert!(!reads());
			assert!(!listener.hears_within(Duration::from_secs(2)));
		}
	}

	#[test]
	fn watch_test_change_in_the_first_workspace_shows_in_the_second() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("first");
		sandbox.jj_commit(&folder, "one");
		sandbox.jj(&folder, &["workspace", "add", "../second"]);
		let listener = Listener::with_jj(&sandbox, &sandbox.root().join("second"));
		listener.hears(|_| {
			sandbox.jj(&folder, &["new"]);
		});
	}
}
