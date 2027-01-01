use {
	super::{Invocation, Program, Runner},
	smol::{
		channel::{self, Receiver, Sender},
		future,
	},
	std::{
		collections::HashMap,
		path::{Path, PathBuf},
		sync::{
			PoisonError,
			atomic::{AtomicU64, Ordering},
		},
	},
};

/// what a command is about, so that the ones that run for the same reason can be told as one
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Subject {
	/// whatever shows of a commit of the repository in this folder, whichever program it comes from
	Details(PathBuf),
	/// anything else in the repository in this folder
	Repository(PathBuf),
	/// my own settings and keys, which belong to no repository
	Settings,
	GitHub,
	Images,
}

/// a command that has begun and that nothing else shows
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reported {
	/// tells it from every other command
	pub number: u64,
	pub subject: Subject,
	/// what i would type for it, without anything behind that, such as `git log`
	pub name: String,
}

/// what the runner says about the commands that it runs
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Report {
	Began(Reported),
	/// it came to its end, or nobody waited for that anymore
	Ended(u64),
}

/// who says that the commands of a runner run
#[derive(Clone, Debug)]
pub(super) enum Told {
	/// the runner, for each command by what that is about
	ByTheRunner,
	/// the runner, for all of them as the details of a commit of the repository in this folder
	AsDetails(PathBuf),
	/// whoever has this runner, because they are a part of something that shows already
	Elsewhere,
}

/// for the folder of each repository what closes once i call off the details of its commits
pub(super) type UntilStopped = HashMap<PathBuf, (Sender<()>, Receiver<()>)>;

/// says that a command has ended as soon as it goes, which it also does with a command that is called off
pub(super) struct Reporting {
	number: u64,
	reports: Sender<Report>,
}

impl Drop for Reporting {
	fn drop(&mut self) {
		self.reports.try_send(Report::Ended(self.number)).ok();
	}
}

/// saying what runs
impl Runner {
	/// everything that this runner and its copies run from now on, for the one place that shows it
	/// there is only one, so whoever asks a second time hears nothing
	pub(crate) fn reports(&self) -> Receiver<Report> {
		let (to, reports) = channel::unbounded();
		self.reports.set(to).ok();
		reports
	}

	/// the same runner, for something that shows already for as long as it goes on
	pub(crate) fn told_elsewhere(&self) -> Self {
		self.telling(Told::Elsewhere)
	}

	/// the same runner, for what shows of a commit of the repository in this folder
	pub(crate) fn for_details(&self, folder: &Path) -> Self {
		self.telling(Told::AsDetails(folder.to_path_buf()))
	}

	/// does something for the details of a commit that ends as soon as i call them off, and has no answer then
	/// what still waits for its turn ends too, or the next ones would begin in the place of those that were stopped
	/// letting go of the work ends every program that it runs, but gh, which is not told to end
	pub(crate) fn until_stopped<Working: Future>(
		&self,
		working: Working,
	) -> impl Future<Output = Option<Working::Output>> + use<Working> {
		let stopped = match &self.told {
			Told::AsDetails(folder) => {
				let mut details = self.details.lock().unwrap_or_else(PoisonError::into_inner);
				let (_, stopped) = details.entry(folder.clone()).or_insert_with(|| channel::bounded(1));
				Some(stopped.clone())
			}
			Told::ByTheRunner | Told::Elsewhere => None,
		};
		async move {
			let Some(stopped) = stopped else {
				return Some(working.await);
			};
			let is_over = async {
				stopped.recv().await.ok();
				None
			};
			future::or(is_over, async { Some(working.await) }).await
		}
	}

	/// the result of a change, or nothing when i stopped it, which drops the change and with it git and everything
	/// git started
	/// a session that goes away is no stop: its window closed, and the change it began is finished
	/// only a fetch that nobody asked for ends with it, because the next session of the repository would wait for
	/// one that it can't see
	pub async fn unless_stopped<Value>(
		acting: impl Future<Output = Value>,
		stopped: &Receiver<()>,
		in_background: bool,
	) -> Option<Value> {
		let stopped = async {
			match stopped.recv().await {
				Ok(()) => None,
				Err(_) if in_background => None,
				Err(_) => future::pending().await,
			}
		};
		future::or(async { Some(acting.await) }, stopped).await
	}

	/// calls off whatever is on its way for the details of the commits in this folder, and nothing that begins later
	pub(crate) fn stop_details(&self, folder: &Path) {
		// nothing is ever sent, and what waits hears that nobody could anymore
		self.details.lock().unwrap_or_else(PoisonError::into_inner).remove(folder);
	}

	/// says that a command begins, unless something else does or nobody listens
	pub(super) fn report(&self, invocation: &Invocation) -> Option<Reporting> {
		static NEXT: AtomicU64 = AtomicU64::new(0);
		let reports = self.reports.get()?;
		let subject = match &self.told {
			Told::Elsewhere => return None,
			Told::AsDetails(folder) => Subject::Details(folder.clone()),
			Told::ByTheRunner => self.subject(invocation),
		};
		let number = NEXT.fetch_add(1, Ordering::Relaxed);
		reports.try_send(Report::Began(Reported { number, subject, name: invocation.name() })).ok()?;
		Some(Reporting { number, reports: reports.clone() })
	}

	fn subject(&self, invocation: &Invocation) -> Subject {
		let folder = invocation.folder.as_path();
		let logs = self.log.folder.as_path();
		match invocation.program {
			Program::Gh => Subject::GitHub,
			Program::Curl | Program::Sips => Subject::Images,
			// the folders of the app are where everything runs that needs no repository
			_ if folder == logs || Some(folder) == logs.parent() || folder == Path::new("/") => Subject::Settings,
			_ => Subject::Repository(folder.to_path_buf()),
		}
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{Report, Subject},
		crate::{
			command::{Effect, Invocation, Program, Runner},
			sandbox::Sandbox,
		},
		smol::{
			Timer,
			channel::{self, Receiver},
			future,
		},
		std::{fs, path::Path, sync::Arc, time::Duration},
	};

	impl Report {
		/// what was said since the last look, by what it is about and what ran, where an end has only its number
		fn heard(reports: &Receiver<Self>) -> Vec<Self> {
			std::iter::from_fn(|| reports.try_recv().ok()).collect()
		}
	}

	#[test]
	fn report_test_every_command_is_told_with_its_end_unless_it_shows_elsewhere() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("told", &[("file", b"1\n")]);
		let runner = sandbox.runner();
		let status = || Invocation::git(Effect::Reads, &folder, &["status"]);
		let run = |runner: &Runner| smol::block_on(runner.run(status())).expect("the command starts");
		// nobody listens yet
		run(runner);
		let reports = runner.reports();
		run(&runner.told_elsewhere());
		assert_eq!(Report::heard(&reports), []);
		// a copy is heard as well, also one that goes by an index of its own
		let copy = runner.with_index(&sandbox.root().join("index"));
		for (runner, subject) in [
			(&**runner, Subject::Repository(folder.clone())),
			(&copy, Subject::Repository(folder.clone())),
			(&runner.for_details(&folder), Subject::Details(folder.clone())),
		] {
			run(runner);
			let heard = Report::heard(&reports);
			let [Report::Began(began), Report::Ended(ended)] = &heard[..] else {
				panic!("not one command: {heard:?}");
			};
			assert_eq!((&began.subject, began.name.as_str(), began.number), (&subject, "git status", *ended));
		}
	}

	#[test]
	fn report_test_command_that_is_called_off_and_one_that_never_starts_come_to_their_end_too() {
		let sandbox = Sandbox::with_program(&Sandbox::waits_while(":"));
		let reports = sandbox.runner().reports();
		let endless = Invocation::git(Effect::Reads, sandbox.root(), &["status"]);
		let called_off = async {
			Timer::after(Duration::from_millis(100)).await;
		};
		smol::block_on(future::or(async { drop(sandbox.runner().run(endless).await) }, called_off));
		let heard = Report::heard(&reports);
		assert!(matches!(heard[..], [Report::Began(_), Report::Ended(_)]), "{heard:?}");
		sandbox.runner().use_git(sandbox.root().join("missing"));
		let missing = Invocation::git(Effect::Reads, sandbox.root(), &["status"]);
		smol::block_on(sandbox.runner().run(missing)).expect_err("nothing to start");
		let heard = Report::heard(&reports);
		assert!(matches!(heard[..], [Report::Began(_), Report::Ended(_)]), "{heard:?}");
	}

	#[test]
	fn subject_test_what_needs_no_repository_is_told_apart_from_what_reads_one() {
		let sandbox = Sandbox::new();
		let runner = sandbox.runner();
		let repository = sandbox.root().join("repository");
		let of = |program, folder: &Path| runner.subject(&Invocation::tool(program, Effect::Reads, folder, &[]));
		assert_eq!(of(Program::Git, &repository), Subject::Repository(repository.clone()));
		assert_eq!(of(Program::SshKeygen, &repository), Subject::Repository(repository.clone()));
		for folder in [sandbox.root(), &sandbox.root().join("log"), Path::new("/")] {
			assert_eq!(of(Program::Git, folder), Subject::Settings, "{folder:?}");
		}
		for program in [Program::Curl, Program::Sips] {
			assert_eq!(of(program, &repository), Subject::Images);
		}
		assert_eq!(of(Program::Gh, Path::new("/")), Subject::GitHub);
	}

	/// a line of what runs is only as complete as this list is short
	#[test]
	fn told_elsewhere_test_only_what_shows_already_keeps_the_runner_quiet() {
		let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
		let mut folders = vec![root.clone()];
		let mut quiet = Vec::new();
		while let Some(folder) = folders.pop() {
			for entry in fs::read_dir(&folder).expect("a source folder") {
				let path = entry.expect("an entry").path();
				if path.is_dir() {
					folders.push(path);
					continue;
				}
				let source = fs::read_to_string(&path).expect("a source file");
				let app_code = source.split("#[cfg(test)]\nmod tests").next().unwrap_or_default();
				let times = app_code.matches(".told_elsewhere()").count();
				if times > 0 {
					let name = path.strip_prefix(&root).expect("a file of the app").display().to_string();
					quiet.push((name, times));
				}
			}
		}
		quiet.sort();
		let shown = [
			// what goes on without a repository
			("activities.rs", 1),
			// hands it on to a whole repository, for the session below
			("git/mod.rs", 1),
			("jj/mod.rs", 1),
			// the lists of github, which say so themselves
			("ui/repositories/hosted.rs", 1),
			// the queue of changes, and the question about default branches
			("ui/session.rs", 2),
			// hands it on to the repository of either tool, for that queue
			("vcs/repository.rs", 2),
		];
		assert_eq!(quiet, shown.map(|(name, times)| (String::from(name), times)));
	}

	#[test]
	fn until_stopped_test_only_what_is_on_its_way_for_the_commits_of_that_folder_ends() {
		let sandbox = Sandbox::new();
		let runner = sandbox.runner();
		let (here, there) = (Path::new("/here"), Path::new("/there"));
		let hangs = |runner: &Runner| runner.until_stopped(future::pending::<()>());
		let ended = hangs(&runner.for_details(here));
		let others = [hangs(&runner.for_details(there)), hangs(runner), hangs(&runner.for_details(here).told_elsewhere())];
		// another copy of the runner is as good as the one that it began with
		runner.for_details(there).stop_details(here);
		let later = hangs(&runner.for_details(here));
		assert_eq!(smol::block_on(ended), None);
		for (number, goes_on) in others.into_iter().chain([later]).enumerate() {
			assert_eq!(smol::block_on(future::poll_once(goes_on)), None, "{number}");
		}
		let done = runner.for_details(here).until_stopped(future::ready(7));
		assert_eq!(smol::block_on(done), Some(7));
	}

	#[test]
	fn unless_stopped_test_only_my_own_stop_ends_a_change() {
		let slow = async {
			Timer::after(Duration::from_millis(200)).await;
			"done"
		};
		// the window closes while the change runs, which takes the other end of the channel away
		let (stop, stopped) = channel::bounded::<()>(1);
		drop(stop);
		assert_eq!(smol::block_on(Runner::unless_stopped(slow, &stopped, false)), Some("done"));
		// i press stop
		let (stop, stopped) = channel::bounded(1);
		stop.try_send(()).expect("room for one");
		let never = async {
			Timer::after(Duration::from_secs(60)).await;
			"done"
		};
		assert_eq!(smol::block_on(Runner::unless_stopped(never, &stopped, false)), None);
		// nobody does anything
		let (_stop, stopped) = channel::bounded::<()>(1);
		assert_eq!(smol::block_on(Runner::unless_stopped(async { "done" }, &stopped, false)), Some("done"));
	}

	#[test]
	fn reports_test_second_listener_hears_nothing() {
		let sandbox = Sandbox::new();
		let runner = Arc::clone(sandbox.runner());
		let (first, second) = (runner.reports(), runner.reports());
		sandbox.run(Invocation::git(Effect::Reads, sandbox.root(), &["version"]));
		assert_eq!(Report::heard(&first).len(), 2);
		assert_eq!(Report::heard(&second), []);
	}
}
