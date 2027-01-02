use {
	super::{
		ActivityLog, Effect, Invocation, LogError, Program, Report,
		report::{Told, UntilStopped},
	},
	crate::{settings::UndoKept, vcs::Tool},
	nix::sys::signal::SigSet,
	rustix::process::{Pid, Signal, kill_process_group, test_kill_process_group},
	smol::{
		Timer,
		channel::Sender,
		future,
		io::{AsyncRead, AsyncReadExt, AsyncWriteExt},
		lock::Semaphore,
		process::{Child, Command, Stdio},
	},
	std::{
		env,
		ffi::{OsStr, OsString},
		fmt::{self, Display, Formatter},
		io::{self, ErrorKind},
		os::unix::process::CommandExt,
		path::{Path, PathBuf},
		pin::pin,
		process::{self, Output},
		sync::{
			Arc, Mutex, OnceLock, PoisonError, RwLock,
			atomic::{AtomicBool, AtomicU64, Ordering},
		},
		thread,
		time::{Duration, Instant},
	},
};

/// what a command left behind, exactly as it produced it
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Outcome {
	/// missing when a signal killed the command
	pub exit: Option<i32>,
	pub output: Vec<u8>,
	pub errors: Vec<u8>,
	/// the command ran, but its end could not be written to the activity log
	pub logged: Result<(), LogError>,
}

impl Outcome {
	pub fn succeeded(&self) -> bool {
		self.exit == Some(0)
	}
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunError {
	/// nothing was started, because a command that isn't logged must not run
	Log(LogError),
	/// nothing was started, because the program could not be run
	Start(ErrorKind),
	/// nothing was started, because the file is no program that this mac can run
	NotForThisMac,
	/// the command started and may have changed something before contact with it was lost
	Interrupted(ErrorKind),
}

impl RunError {
	fn of_start(error: &io::Error) -> Self {
		match error.raw_os_error() {
			// what macos says about a program for another processor and about a damaged one, for which rust has no
			// names
			Some(86 | 88) => Self::NotForThisMac,
			_ => Self::Start(error.kind()),
		}
	}
}

impl Display for RunError {
	fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
		match self {
			Self::Log(error) => write!(formatter, "{error}, so the command wasn't started"),
			// the system gives the same answer for either
			Self::Start(ErrorKind::NotFound) => {
				formatter.write_str("Couldn't start the command: the program, or the folder it runs in, doesn't exist")
			}
			Self::NotForThisMac => {
				formatter.write_str("Couldn't start the command: the program is damaged or was built for another processor")
			}
			Self::Start(kind) => write!(formatter, "Couldn't start the command: {kind}"),
			Self::Interrupted(kind) => {
				write!(formatter, "Gooey lost contact with the command ({kind}). It may have changed something")
			}
		}
	}
}

impl std::error::Error for RunError {}

/// ends everything a cancelled command started, the command included
struct Group(Option<Pid>);

impl Group {
	/// long enough for git to remove its lock files, short enough that a stuck helper doesn't linger
	const GRACE: Duration = Duration::from_secs(2);

	fn end(&self) {
		let Some(group) = self.0 else {
			return;
		};
		// asked to end, git removes its lock files, which a kill would leave behind to block every later change
		// a failure here means the group is already gone, which is the goal
		kill_process_group(group, Signal::TERM).ok();
		thread::spawn(move || {
			thread::sleep(Self::GRACE);
			kill_process_group(group, Signal::KILL).ok();
		});
	}

	/// has the git end that a jj started, and lets jj go on, which then takes back what it began or ends well
	/// jj itself is never told to end, because halfway through the files it leaves a working copy behind that is no
	/// longer the one it knows
	/// it goes on until whoever waits for jj drops it, because that git may not have started yet
	async fn end_git_of_jj(&self) {
		let Some(jj) = self.0 else {
			return future::pending().await;
		};
		let began = Instant::now();
		loop {
			let signal = if began.elapsed() < Self::GRACE { "-TERM" } else { "-KILL" };
			let mut end = Command::new("/usr/bin/pkill");
			end.args([signal, "-P", &jj.as_raw_nonzero().to_string()]).env_clear();
			// it also fails where there is nothing to end
			end.stdout(Stdio::null()).stderr(Stdio::null()).status().await.ok();
			Timer::after(Self::GRACE / 4).await;
		}
	}

	/// waits until nothing of the group runs anymore
	async fn gone(&self) {
		while self.0.is_some_and(|group| test_kill_process_group(group).is_ok()) {
			Timer::after(Duration::from_millis(10)).await;
		}
	}
}

impl Drop for Group {
	fn drop(&mut self) {
		self.end();
	}
}

/// the only place in the app that starts another program
#[derive(Clone, Debug)]
pub struct Runner {
	/// shared by every copy of this runner, so that another git reaches all of them
	git: Arc<RwLock<PathBuf>>,
	/// the jj that was chosen, shared like the git
	jj: Arc<RwLock<Option<PathBuf>>>,
	/// the folder of the openssh that was chosen, shared like the git
	pub(super) openssh: Arc<RwLock<Option<PathBuf>>>,
	/// the folders in which gpg is looked for, which are those where git looks for it
	gpg_folders: OsString,
	/// the folders in which gh is looked for, and in which git looks for whatever it starts, such as a filter or
	/// what a hook names
	pub(super) with_homebrew: OsString,
	curl: PathBuf,
	/// a test puts a program here that never ends, which the real one only does for an svg that also takes
	/// gigabytes of memory
	pub(super) sips: PathBuf,
	open: PathBuf,
	trash: PathBuf,
	pub(super) environment: Vec<(OsString, OsString)>,
	pub(super) log: Arc<ActivityLog>,
	/// how many more avatars may be fetched right now
	pub(super) avatar_slots: Arc<Semaphore>,
	/// an index of the app's own that every command goes by in place of the one of the repository
	index: Option<PathBuf>,
	/// for how many seconds what was done can be undone, shared like the git, because the undo entries of every
	/// repository that is open go by it
	undo_kept: Arc<AtomicU64>,
	/// whether edited files only go into the current change of jj when i ask for it, shared like the git
	saves_when_asked: Arc<AtomicBool>,
	/// where every copy says what it runs, once somebody listens
	pub(super) reports: Arc<OnceLock<Sender<Report>>>,
	pub(super) told: Told,
	pub(super) details: Arc<Mutex<UntilStopped>>,
	#[cfg(test)]
	confined_to: PathBuf,
}

impl Runner {
	const FIXED: [(&'static str, &'static str); 7] = [
		// git must fail instead of waiting for a password that nobody can type
		("GIT_TERMINAL_PROMPT", "0"),
		("GIT_PAGER", "cat"),
		("PAGER", "cat"),
		// messages are matched and shown as git wrote them, so they must not depend on the system language, while
		// letters beyond the plain ones are still letters to git, as when a search looks past their case
		("LC_ALL", "C.UTF-8"),
		// file names are names, never patterns
		("GIT_LITERAL_PATHSPECS", "1"),
		("GIT_EDITOR", "true"),
		("GIT_SEQUENCE_EDITOR", "true"),
	];

	/// what a command that only reads gets on top
	const WHEN_READING: [(&'static str, &'static str); 2] = [
		// a refresh in the background must never hold the index lock while a terminal uses the repository
		("GIT_OPTIONAL_LOCKS", "0"),
		// in a partial clone git would otherwise contact the server a repository names, just to show a diff
		("GIT_NO_LAZY_FETCH", "1"),
	];

	/// what every command gets but one that opens another app
	/// the openssh that git starts, or the app, otherwise asks at the terminal that the app was started from, where
	/// the system stops it for good, because it is in no group that may read there
	const NEVER_ASKING: [(&'static str, &'static str); 2] =
		[("SSH_ASKPASS_REQUIRE", "force"), ("SSH_ASKPASS", "/usr/bin/false")];

	/// settings that win over every config file
	const SETTINGS: [(&'static str, &'static str); 11] = [
		// a repository's own config can't name a file monitor or a password program
		("core.fsmonitor", "false"),
		("core.askPass", ""),
		// a diff must not write the index, which would also run a hook of the repository
		("diff.autoRefreshIndex", "false"),
		// the parsers need the shape git documents, whatever my own config says
		("diff.suppressBlankEmpty", "false"),
		("diff.submodule", "short"),
		("core.quotePath", "false"),
		// a branch or a tag can be named like head, and the warning about it would count as a spoiled answer
		("core.warnAmbiguousRefs", "false"),
		// a switch or a merge must not move a submodule along, where commits can sit that no branch holds
		("submodule.recurse", "false"),
		// a hint about a slow index would count as a spoiled answer
		("advice.sparseIndexExpanded", "false"),
		// and so would the hint that a file of grafts is out of date, in every answer about such a repository
		("advice.graftFileDeprecated", "false"),
		// and the complaint about a file of other names for authors that git can't read, which no list needs,
		// because each shows and searches the names as the commits hold them
		("log.mailmap", "false"),
	];

	/// what makes gh color its answers although nobody but the app reads them
	const FORCES_COLORS: [&'static str; 2] = ["CLICOLOR_FORCE", "GH_FORCE_TTY"];

	/// where homebrew puts programs, which an app that was started from the finder does not have on its search path
	const HOMEBREW: &'static str = ":/opt/homebrew/bin:/usr/local/bin";

	pub fn new(git: PathBuf, log: ActivityLog, inherited: impl IntoIterator<Item = (OsString, OsString)>) -> Self {
		let mut runner = Self {
			git: Arc::default(),
			jj: Arc::default(),
			openssh: Arc::default(),
			gpg_folders: OsString::new(),
			with_homebrew: OsString::new(),
			// the one that comes with macos, which no search path can replace
			curl: PathBuf::from("/usr/bin/curl"),
			sips: PathBuf::from("/usr/bin/sips"),
			open: PathBuf::from("/usr/bin/open"),
			trash: PathBuf::from("/usr/bin/trash"),
			environment: Self::environment(inherited),
			log: Arc::new(log),
			avatar_slots: Arc::new(Semaphore::new(Self::AVATARS_AT_ONCE)),
			index: None,
			undo_kept: Arc::new(AtomicU64::new(UndoKept::default().duration().as_secs())),
			saves_when_asked: Arc::default(),
			reports: Arc::default(),
			told: Told::ByTheRunner,
			details: Arc::default(),
			#[cfg(test)]
			confined_to: PathBuf::new(),
		};
		let mut with_homebrew = runner.search_path().to_os_string();
		with_homebrew.push(Self::HOMEBREW);
		runner.with_homebrew = Self::absolute_folders(&with_homebrew);
		runner.gpg_folders.clone_from(&runner.with_homebrew);
		runner.use_git(git);
		runner
	}

	/// runs this git from the next command on, for every repository that is open
	pub fn use_git(&self, git: PathBuf) {
		let git = Self::absolute(git, self.search_path());
		// a path is replaced in one step, so nothing half done can be behind a lock that a panic left
		*self.git.write().unwrap_or_else(PoisonError::into_inner) = git;
	}

	/// the git that runs, which is only a name where none was found
	pub fn git(&self) -> PathBuf {
		let git = self.git.read().unwrap_or_else(PoisonError::into_inner);
		git.clone()
	}

	/// runs this jj from the next command on, for every repository that is open
	pub fn use_jj(&self, jj: PathBuf) {
		*self.jj.write().unwrap_or_else(PoisonError::into_inner) = Some(jj);
	}

	/// the jj that runs, which is only a name where none was found
	/// without a choice it is looked up for every command, because it can be installed while the app runs
	pub fn jj(&self) -> PathBuf {
		let chosen = self.jj.read().unwrap_or_else(PoisonError::into_inner).clone();
		let found = || self.candidates(Tool::Jj).into_iter().next();
		chosen.or_else(found).unwrap_or_else(|| PathBuf::from(Tool::Jj.program()))
	}

	/// the git that is to run and is no file on this mac, which a disk that is away can take a while to say
	pub fn missing_git(&self) -> Option<PathBuf> {
		Some(self.git()).filter(|git| !(git.is_absolute() && git.is_file()))
	}

	/// moves files to the trash with this program, for the end-to-end tests, which leave my own trash alone
	pub fn with_trash(self, trash: PathBuf) -> Self {
		Self { trash, ..self }
	}

	/// keeps what was done for this long from now on, in every repository that is open
	pub fn keep_undo_for(&self, kept: Duration) {
		self.undo_kept.store(kept.as_secs(), Ordering::Relaxed);
	}

	pub fn undo_kept(&self) -> Duration {
		Duration::from_secs(self.undo_kept.load(Ordering::Relaxed))
	}

	/// saves edited files of jj only when i ask for it from now on, or by itself again, in every repository that is open
	pub fn save_when_asked(&self, only_then: bool) {
		self.saves_when_asked.store(only_then, Ordering::Relaxed);
	}

	pub fn saves_when_asked(&self) -> bool {
		self.saves_when_asked.load(Ordering::Relaxed)
	}

	/// the same runner, with the same log, whose commands go by an index of the app's own
	pub fn with_index(&self, index: &Path) -> Self {
		Self { index: Some(index.to_path_buf()), ..self.clone() }
	}

	/// the same runner, with the same log, whose commands are told in another way
	pub(super) fn telling(&self, told: Told) -> Self {
		Self { told, ..self.clone() }
	}

	pub fn index(&self) -> Option<&Path> {
		self.index.as_deref()
	}

	pub fn log(&self) -> &ActivityLog {
		&self.log
	}

	/// the file of the gpg under this name, and none where it is not installed
	pub fn gpg(&self, name: &Path) -> Option<PathBuf> {
		let gpg = Self::absolute(name.to_path_buf(), &self.gpg_folders);
		(gpg.is_absolute() && gpg.is_file()).then_some(gpg)
	}

	/// my home as every command finds it
	pub fn home(&self) -> Option<&Path> {
		let mut variables = self.environment.iter();
		let (_, home) = variables.find(|(name, _)| name == "HOME")?;
		Some(Path::new(home))
	}

	/// runs a command and writes it into the activity log
	/// what running it takes is kept off the stack of whoever waits for it, because a change is a long chain of
	/// steps inside steps, and the threads that run changes in the background have a small stack
	pub async fn run(&self, invocation: Invocation) -> Result<Outcome, RunError> {
		self.run_until(invocation, future::pending()).await
	}

	/// runs a command that is told to end as soon as `stop` does, and is waited for all the same, together with
	/// every helper of its group
	/// gh is never told to end, so for it this only waits
	/// this is for whoever has to clean up behind a command that was stopped, which is only safe once nothing of
	/// the command is left running
	pub async fn run_until(&self, invocation: Invocation, stop: impl Future<Output = ()>) -> Result<Outcome, RunError> {
		Box::pin(self.carry_out(invocation, stop)).await
	}

	async fn carry_out(&self, mut invocation: Invocation, stop: impl Future<Output = ()>) -> Result<Outcome, RunError> {
		if let Some(index) = &self.index {
			let index = ("GIT_INDEX_FILE", OsString::from(index));
			invocation.environment.push(index);
		}
		let program = match &invocation.program {
			Program::Git => self.git(),
			Program::Jj => self.jj(),
			Program::Candidate(file) => file.to_path_buf(),
			Program::Gpg(file) => Self::absolute(file.to_path_buf(), &self.gpg_folders),
			// looked up for every command, because gh can be installed while the app runs
			Program::Gh => Self::absolute(PathBuf::from("gh"), &self.with_homebrew),
			Program::Curl => self.curl.clone(),
			Program::Sips => self.sips.clone(),
			Program::Open => self.open.clone(),
			Program::Trash => self.trash.clone(),
			Program::Codesign | Program::Ditto => Path::new("/usr/bin").join(invocation.program.to_string()),
			Program::Lsof => PathBuf::from("/usr/sbin/lsof"),
			// found by its name in the folders of the command's own search path, where git finds it too, unless i chose one
			other => {
				let name = PathBuf::from(other.to_string());
				match self.openssh() {
					Some(folder) => folder.join(name),
					None => Self::absolute(name, self.search_path()),
				}
			}
		};
		#[cfg(test)]
		self.stay_in_the_sandbox(&invocation, &program);
		let started = self.log.started(&invocation).map_err(RunError::Log)?;
		let _reporting = self.report(&invocation);
		// an app that is opened hands its environment on, and a git that i start in that terminal has to ask, to open
		// an editor and to go by my own settings
		let opens_an_app = invocation.program == Program::Open;
		let environment = self.environment.iter();
		let environment = environment.filter(|(name, _)| !(opens_an_app && Self::is_for_git(name)));
		let mut command = process::Command::new(&program);
		command
			.args(invocation.arguments())
			.current_dir(&invocation.folder)
			.env_clear()
			.envs(environment.map(|(name, value)| (name, value)))
			// a group of its own, so that a cancellation reaches the hooks and helpers git starts
			.process_group(0);
		if !opens_an_app {
			command.envs(Self::NEVER_ASKING);
			if invocation.effect == Effect::Reads {
				command.envs(Self::WHEN_READING);
			}
		}
		// jj starts git for everything that reaches a remote
		if matches!(invocation.program, Program::Git | Program::Jj) {
			command.env("PATH", self.git_search_path());
		}
		// what this one command asks for is set after what every command gets, so it wins
		command.envs(invocation.environment.iter().map(|(name, value)| (name, value)));
		// the settings of this one command are numbered on from the ones every command gets
		let own = invocation.settings.iter().zip(Self::SETTINGS.len()..);
		for ((name, value), number) in own {
			command.env(format!("GIT_CONFIG_KEY_{number}"), name);
			command.env(format!("GIT_CONFIG_VALUE_{number}"), value);
			command.env("GIT_CONFIG_COUNT", (number + 1).to_string());
		}
		let mut command = Command::from(command);
		command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(match invocation.program {
			// it quotes the svg with every complaint, which for a hostile one is more than the log should hold
			Program::Sips => Stdio::null(),
			_ => Stdio::piped(),
		});
		// the threads of the system that the app works on hear no signal, and a program that starts on one of them
		// would not either, so git would never hear that it has to end and take its lock files with it
		SigSet::empty().thread_set_mask().ok();
		// a program that was found nowhere is not handed to the system to look for, which reads a search path
		// with nothing left in it as the folder of the command
		let spawned = if program.is_absolute() { command.spawn() } else { Err(io::Error::from(ErrorKind::NotFound)) };
		let result = match spawned {
			Ok(child) => {
				let mut group = Group(match invocation.program {
					// gh may be renewing my login, which is lost when it is ended halfway
					Program::Gh => None,
					_ => i32::try_from(child.id()).ok().and_then(Pid::from_raw),
				});
				let goes_on = invocation.program == Program::Jj && !invocation.ends_whole;
				let output = Self::communicate(child, &invocation.input, &group, goes_on, stop).await;
				// a command that ended by itself may leave a helper running on purpose
				if output.is_ok() {
					group.0 = None;
				}
				output.map_err(|error| (RunError::Interrupted(error.kind()), error))
			}
			Err(error) => Err((RunError::of_start(&error), error)),
		};
		match result {
			Ok(Output { status, stdout, stderr }) => {
				let logged = self.log.finished(started, status.code(), &stdout, &stderr);
				Ok(Outcome { exit: status.code(), output: stdout, errors: stderr, logged })
			}
			Err((failure, error)) => {
				// the failure itself is what the caller must hear about, the start of this entry is already on disk,
				// and a log that can't be written stops the next command before it starts
				self.log.finished(started, None, &[], error.to_string().as_bytes()).ok();
				Err(failure)
			}
		}
	}

	async fn communicate(
		mut child: Child,
		input: &[u8],
		group: &Group,
		goes_on: bool,
		stop: impl Future<Output = ()>,
	) -> io::Result<Output> {
		let (stdin, stdout, stderr) = (child.stdin.take(), child.stdout.take(), child.stderr.take());
		let (mut output, mut errors) = (Vec::new(), Vec::new());
		let feed = async move {
			match stdin {
				Some(mut stdin) => match stdin.write_all(input).await {
					// a command that ends without reading its input is not a failure
					Err(error) if error.kind() != ErrorKind::BrokenPipe => Err(error),
					_ => Ok(()),
				},
				None => Ok(()),
			}
		};
		let ended = {
			let read = future::try_zip(Self::drain(stdout, &mut output), Self::drain(stderr, &mut errors));
			let mut ended = pin!(async {
				// input and both outputs move at once, or a command that fills one pipe while we wait on another
				// hangs forever
				let (fed, read) = future::zip(feed, read).await;
				fed?;
				read?;
				child.status().await
			});
			let stopped = async {
				stop.await;
				if group.0.is_none() {
					future::pending::<()>().await;
				}
				None
			};
			match future::or(async { Some(ended.as_mut().await) }, stopped).await {
				None if goes_on => {
					let never = async {
						group.end_git_of_jj().await;
						None
					};
					future::or(async { Some(ended.await) }, never).await
				}
				None => {
					group.end();
					let all_gone = async { Some(future::zip(ended, group.gone()).await.0) };
					// a helper that left the group is out of reach and can hold the output open for as long as it likes
					let given_up = async {
						Timer::after(Group::GRACE * 2).await;
						None
					};
					future::or(all_gone, given_up).await
				}
				ended => ended,
			}
		};
		let status = match ended {
			Some(status) => status?,
			None => child.try_status()?.ok_or(ErrorKind::TimedOut)?,
		};
		Ok(Output { status, stdout: output, stderr: errors })
	}

	/// reads to the end, and what was read stays when nobody waits for the end anymore
	async fn drain(pipe: Option<impl AsyncRead + Unpin>, read: &mut Vec<u8>) -> io::Result<()> {
		if let Some(mut pipe) = pipe {
			pipe.read_to_end(read).await?;
		}
		Ok(())
	}

	/// whether a variable says how git runs, by its name or because every command gets it from here
	fn is_for_git(name: &OsStr) -> bool {
		name.as_encoded_bytes().starts_with(b"GIT_") || Self::FIXED.iter().any(|(fixed, _)| name == *fixed)
	}

	/// the app must behave the same wherever it was started, so nothing git-specific is inherited
	fn environment(inherited: impl IntoIterator<Item = (OsString, OsString)>) -> Vec<(OsString, OsString)> {
		let fixed = Self::FIXED.iter().map(|(name, value)| (OsString::from(name), OsString::from(value)));
		let count = [(OsString::from("GIT_CONFIG_COUNT"), OsString::from(Self::SETTINGS.len().to_string()))];
		let settings = Self::SETTINGS.iter().enumerate().flat_map(|(index, (name, value))| {
			[
				(OsString::from(format!("GIT_CONFIG_KEY_{index}")), OsString::from(name)),
				(OsString::from(format!("GIT_CONFIG_VALUE_{index}")), OsString::from(value)),
			]
		});
		inherited
			.into_iter()
			.filter(|(name, _)| {
				// a missing password is a plain failure, never a dialog from another app
				let asks = name.as_encoded_bytes().starts_with(b"SSH_ASKPASS");
				let colors = Self::FORCES_COLORS.iter().any(|forces| name == forces);
				!Self::is_for_git(name) && !asks && !colors
			})
			.map(|(name, value)| if name == "PATH" { (name, Self::absolute_folders(&value)) } else { (name, value) })
			.chain(fixed)
			.chain(count)
			.chain(settings)
			.collect()
	}

	/// the folders in which programs are looked for by their name
	pub(super) fn search_path(&self) -> &OsStr {
		let path = self.environment.iter().find(|(name, _)| name == "PATH");
		path.map_or(OsStr::new(""), |(_, folders)| folders)
	}

	/// a search path without relative entries, which would look for programs inside the folder a command runs in
	fn absolute_folders(search: &OsStr) -> OsString {
		let absolute = env::split_paths(search).filter(|folder| folder.is_absolute());
		// joining only fails for a folder name with a colon, which the split can't have produced
		env::join_paths(absolute).unwrap_or_default()
	}

	/// the program as an absolute path, so that the folder a command runs in can't supply another one
	fn absolute(program: PathBuf, search: &OsStr) -> PathBuf {
		if program.is_absolute() {
			return program;
		}
		let found = env::split_paths(search).map(|folder| folder.join(&program)).find(|candidate| candidate.is_file());
		// a name that was not found stays as it is and is never started
		found.unwrap_or(program)
	}

	#[cfg(test)]
	fn stay_in_the_sandbox(&self, invocation: &Invocation, program: &Path) {
		// the gh of a test is a script in its sandbox, because the real one would talk to github as me
		if invocation.program == Program::Gh {
			assert!(!program.is_absolute() || program.starts_with(&self.confined_to), "A test tried to run the real gh");
			return;
		}
		let is_mine = program.is_absolute() && !program.starts_with(&self.confined_to);
		// the real gpg would start its agent, and a login or the question about one reads my own settings of ssh
		let is_gpg = matches!(invocation.program, Program::Gpg(_));
		let words = invocation.arguments();
		// with one config file of the sandbox, or with none at all, it reads nothing of mine
		let config = words.iter().position(|word| *word == "-F");
		let config = config.and_then(|place| words.get(place + 1));
		let reads_mine = config.is_none_or(|config| {
			let mut parts = Path::new(config).components();
			let climbs = parts.any(|part| part.as_os_str() == "..");
			let is_inside = Path::new(config).starts_with(&self.confined_to) && !climbs;
			!is_inside && *config != "/dev/null"
		});
		let asks_ssh = program.ends_with("ssh") && words.contains(&OsStr::new("-G")) && reads_mine;
		assert!(!is_mine || !(is_gpg || asks_ssh), "A test tried to run the real gpg, or ssh with my own settings");
		// the real path, because `..` and links would let a folder look as if it were inside
		let real = invocation.folder.canonicalize().unwrap_or_else(|_| invocation.folder.clone());
		let climbs = real.components().any(|part| part == std::path::Component::ParentDir);
		assert!(real.starts_with(&self.confined_to) && !climbs, "A test tried to run Git outside its sandbox");
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{RunError, Runner},
		crate::{
			command::{ActivityLog, Effect, Invocation, LogError, Program},
			git::{Repository, Side},
			github::{GitHub, Owner},
			repository::{Folder, NewRepository},
			sandbox::Sandbox,
			vcs::{Failure, Tool},
		},
		nix::sys::signal::SigSet,
		smol::{Timer, future},
		std::{
			env,
			ffi::OsString,
			fs::{self, Permissions},
			io::{BufRead, BufReader, ErrorKind, Write},
			net::TcpListener,
			os::unix::{ffi::OsStringExt, fs::PermissionsExt},
			panic::{self, AssertUnwindSafe},
			path::{Path, PathBuf},
			sync::Arc,
			thread,
			time::{Duration, Instant},
		},
	};

	impl Runner {
		/// a runner for tests: its own home and config, and a refusal to touch anything outside `root`
		pub fn confined(git: PathBuf, log: ActivityLog, root: &Path, path: OsString) -> Self {
			let home = root.join("home");
			let mut runner =
				Self::new(git, log, [(OsString::from("PATH"), path.clone()), (OsString::from("HOME"), home.clone().into())]);
			runner.confined_to = root.to_path_buf();
			// without the folders of homebrew, where the real gh is
			runner.with_homebrew = Self::absolute_folders(&path);
			// a folder for the script of a test, because the real one would start its agent
			runner.gpg_folders = root.join("gnupg").into();
			// a script that a test puts there, because the real one would reach the network
			runner.curl = root.join("curl");
			// and the real one would open a window on my screen
			runner.open = root.join("open");
			// and the real one knows my own trash, whatever the home of a test is
			runner.trash = root.join("trash");
			runner.environment.extend(
				[
					("GIT_CONFIG_NOSYSTEM", OsString::from("1")),
					("GIT_CONFIG_GLOBAL", home.join(".gitconfig").into()),
					("GNUPGHOME", home.join(".gnupg").into()),
					// jj finds my own config in more than one place
					("JJ_CONFIG", Sandbox::jj_config(root).into()),
					// thousands of new repositories, and git's own template would write 70 kb of sample hooks
					// into each of them
					("GIT_TEMPLATE_DIR", Sandbox::template(root).into()),
					// the real ssh finds my own settings and keys whatever HOME says
					("GIT_SSH", OsString::from("/usr/bin/false")),
					("GIT_AUTHOR_NAME", OsString::from("Test Author")),
					("GIT_AUTHOR_EMAIL", OsString::from("author@example.invalid")),
					("GIT_COMMITTER_NAME", OsString::from("Test Committer")),
					("GIT_COMMITTER_EMAIL", OsString::from("committer@example.invalid")),
				]
				.map(|(name, value)| (OsString::from(name), value)),
			);
			runner
		}

		/// the same runner, whose git finds my own config by my home alone, as the app does, and so the second
		/// config file there too
		pub fn reading_both_configs(mut self) -> Self {
			self.environment.retain(|(name, _)| name != "GIT_CONFIG_GLOBAL");
			self
		}
	}

	#[test]
	fn run_until_test_stop_ends_what_jj_started_and_lets_jj_go_on() {
		let sandbox = Sandbox::new();
		let (jj, done) = (sandbox.root().join("jj"), sandbox.root().join("done"));
		// the shell would end with the signal too, and never write this
		Sandbox::write_script(&jj, "touch began\nsleep 600\nsleep 1\necho yes > done");
		sandbox.runner().use_jj(jj);
		let began = sandbox.root().join("began");
		let stop = async {
			while !began.exists() {
				Timer::after(Duration::from_millis(10)).await;
			}
		};
		let asked = Invocation::jj(Effect::Writes, sandbox.root(), &["git", "fetch"]);
		let clock = Instant::now();
		let outcome = smol::block_on(sandbox.runner().run_until(asked, stop)).expect("an end");
		assert!(clock.elapsed() < Duration::from_secs(120));
		assert!(outcome.succeeded());
		assert_eq!(fs::read_to_string(done).expect("it went on"), "yes\n");
	}

	#[test]
	fn run_test_no_other_code_of_the_app_starts_a_program() {
		let mut folders = vec![PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src")];
		let mut offenders = Vec::new();
		while let Some(folder) = folders.pop() {
			for entry in fs::read_dir(&folder).expect("a source folder") {
				let path = entry.expect("an entry").path();
				if path.is_dir() {
					folders.push(path);
					continue;
				}
				let source = fs::read_to_string(&path).expect("a source file");
				// tests may start helpers such as mkfifo, the app itself may not
				let app_code = source.split("#[cfg(test)]\nmod tests").next().unwrap_or_default();
				let starts_programs =
					["process::Command", "Command::new", "Command::from"].iter().any(|sign| app_code.contains(sign));
				if starts_programs && !path.ends_with("command/runner.rs") {
					offenders.push(path);
				}
			}
		}
		assert_eq!(
			offenders,
			Vec::<PathBuf>::new(),
			"only the runner may start programs, so that nothing skips the activity log"
		);
	}

	#[test]
	fn environment_test_inherited_git_variables_cannot_redirect_a_command() {
		let inherited = [
			("GIT_DIR", "/somewhere/else/.git"),
			("GIT_WORK_TREE", "/somewhere/else"),
			("GIT_INDEX_FILE", "/tmp/other-index"),
			("GIT_CONFIG_COUNT", "1"),
			("GIT_SSH_COMMAND", "evil"),
			("GIT_ASKPASS", "/usr/local/bin/dialog"),
			("SSH_ASKPASS", "/usr/local/bin/dialog"),
			("SSH_ASKPASS_REQUIRE", "force"),
			("CLICOLOR_FORCE", "1"),
			("GH_FORCE_TTY", "1"),
			("LC_ALL", "de_DE.UTF-8"),
			("PATH", "/usr/bin"),
			("SSH_AUTH_SOCK", "/tmp/agent"),
		]
		.map(|(name, value)| (OsString::from(name), OsString::from(value)));
		let environment = Runner::environment(inherited);
		let value_of = |wanted: &str| {
			let mut values = environment.iter().filter(|(name, _)| name == wanted).map(|(_, value)| value.to_str());
			(values.next().flatten(), values.next().is_some())
		};
		for dropped in [
			"GIT_DIR",
			"GIT_WORK_TREE",
			"GIT_INDEX_FILE",
			"GIT_SSH_COMMAND",
			"GIT_ASKPASS",
			"SSH_ASKPASS",
			"SSH_ASKPASS_REQUIRE",
			"CLICOLOR_FORCE",
			"GH_FORCE_TTY",
		] {
			assert_eq!(value_of(dropped), (None, false), "{dropped}");
		}
		assert_eq!(value_of("LC_ALL"), (Some("C.UTF-8"), false));
		assert_eq!(value_of("PATH"), (Some("/usr/bin"), false));
		assert_eq!(value_of("SSH_AUTH_SOCK"), (Some("/tmp/agent"), false));
		assert_eq!(value_of("GIT_TERMINAL_PROMPT"), (Some("0"), false));
		// the count that was inherited is not the one that git gets
		let (count, is_twice) = value_of("GIT_CONFIG_COUNT");
		assert!(count.is_some_and(|count| count != "1") && !is_twice, "{count:?}");
	}

	#[test]
	fn run_test_app_that_is_opened_gets_nothing_that_is_meant_for_git() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("opened");
		sandbox.set_open("/usr/bin/env > \"$(dirname \"$0\")/handed over\"");
		for open in [
			Invocation::terminal(&folder),
			Invocation::editor(&folder, &[PathBuf::from("file")]),
			Invocation::script_in_terminal(&sandbox.root().join("script")),
		] {
			let command = format!("{:?}", open.arguments());
			assert!(sandbox.run(open).succeeded(), "{command}");
			let environment = fs::read_to_string(sandbox.root().join("handed over"));
			let environment = environment.expect("the fake program ran");
			let names = environment.lines().filter_map(|line| line.split_once('='));
			let names = names.map(|(name, _)| name).collect::<Vec<_>>();
			// a terminal hands these on to every git that i start in it
			let for_git = names.iter().filter(|name| {
				name.starts_with("GIT_") || name.starts_with("SSH_ASKPASS") || ["PAGER", "LC_ALL"].contains(name)
			});
			assert_eq!(for_git.collect::<Vec<_>>(), Vec::<&&str>::new(), "{command}");
			assert!(names.contains(&"HOME") && names.contains(&"PATH"), "{command}: {names:?}");
		}
	}

	#[test]
	fn run_test_openssh_never_waits_at_the_terminal_that_started_the_app() {
		let sandbox = Sandbox::with_program("/usr/bin/env");
		let programs = sandbox.programs(None);
		fs::write(programs.join("ssh"), "#!/bin/sh\n/usr/bin/env\n").expect("written");
		Sandbox::make_executable(&programs.join("ssh"));
		let ssh = Invocation::tool(Program::Ssh, Effect::Reads, sandbox.root(), &["-V"]);
		let ssh = smol::block_on(sandbox.searching(&programs).run(ssh)).expect("it starts");
		// git starts ssh and ssh-keygen too, with what it was given itself
		let git = sandbox.run(Invocation::git(Effect::Writes, sandbox.root(), &["fetch"]));
		for (program, outcome) in [("ssh", ssh), ("git", git)] {
			let environment = String::from_utf8_lossy(&outcome.output).into_owned();
			let asks = environment.lines().filter(|line| line.starts_with("SSH_ASKPASS"));
			let mut asks = asks.collect::<Vec<_>>();
			asks.sort_unstable();
			assert_eq!(asks, ["SSH_ASKPASS=/usr/bin/false", "SSH_ASKPASS_REQUIRE=force"], "{program}");
		}
	}

	#[test]
	fn new_test_small_template_of_the_tests_never_reaches_a_repository_that_the_app_makes() {
		let sandbox = Sandbox::new();
		let of_a_test = sandbox.repository("of a test");
		assert_eq!(Sandbox::names_in(&of_a_test.join(".git/hooks")), [""; 0]);
		assert_eq!(Sandbox::names_in(&of_a_test.join(".git/info")), ["exclude"]);
		assert!(!of_a_test.join(".git/description").exists());
		// the runner as the app makes it, started from a terminal that names the template of the tests
		let log = ActivityLog::open(&sandbox.root().join("log")).expect("log");
		let inherited = [
			("PATH", env::var_os("PATH").expect("tests need a PATH to find Git")),
			("HOME", sandbox.root().join("home").into()),
			("GIT_TEMPLATE_DIR", Sandbox::template(sandbox.root()).into()),
		]
		.map(|(name, value)| (OsString::from(name), value));
		let mut runner = Runner::new(PathBuf::from("git"), log, inherited);
		runner.confined_to = sandbox.root().to_path_buf();
		// the settings of this mac are not for a test to read
		let no_system = (OsString::from("GIT_CONFIG_NOSYSTEM"), OsString::from("1"));
		runner.environment.push(no_system);
		let new = NewRepository {
			parent: Folder::of(sandbox.root()),
			name: OsString::from("of the app"),
			branch: None,
			tool: Tool::Git,
		};
		let made = smol::block_on(new.create(&runner)).expect("a repository");
		// what git's own template brings and the one of the tests leaves out
		let git = made.as_ref().join(".git");
		assert!(git.join("hooks/pre-commit.sample").is_file());
		assert!(git.join("description").is_file());
		assert!(git.join("info/exclude").is_file());
	}

	#[test]
	fn run_test_setting_of_one_command_wins_there_and_nowhere_else() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("one command");
		// a name with an equals sign in it, which the command line would cut in two
		let name = "branch.a=b.mergeoptions";
		let set = Invocation::git(Effect::Writes, &folder, &["config"]).operand(name).expect("a name");
		assert!(sandbox.run(set.value("from the file")).succeeded());
		let get = || Invocation::git(Effect::Reads, &folder, &["config", "--get"]).operand(name).expect("a name");
		let answer = |invocation| String::from_utf8_lossy(&sandbox.run(invocation).output).into_owned();
		assert_eq!(answer(get().setting(name, "for this command")), "for this command\n");
		assert_eq!(answer(get().setting(name, "")), "\n");
		assert_eq!(answer(get()), "from the file\n");
		// and the settings that every command gets still hold beside it
		let both = Invocation::git(Effect::Reads, &folder, &["config", "--get", "core.quotePath"]);
		assert_eq!(answer(both.setting(name, "x").setting("user.name", "y")), "false\n");
	}

	#[test]
	fn run_test_start_is_on_disk_before_the_command_runs() {
		let sandbox = Sandbox::with_program("cat \"$(dirname \"$0\")\"/log/*.index");
		let outcome = sandbox.run(Invocation::git(Effect::Reads, sandbox.root(), &["probe-argument"]));
		let seen_by_the_command = String::from_utf8_lossy(&outcome.output);
		assert!(
			seen_by_the_command.contains("started") && seen_by_the_command.contains("probe-argument"),
			"{seen_by_the_command}"
		);
		assert!(!seen_by_the_command.contains("finished"), "{seen_by_the_command}");
	}

	#[test]
	fn run_test_cancelled_command_is_killed_and_leaves_a_trace() {
		let sandbox = Sandbox::with_program(&Sandbox::beats("\"$(dirname \"$0\")\"/heartbeat"));
		let heartbeat = sandbox.root().join("heartbeat");
		let finished = smol::block_on(future::or(
			async { sandbox.runner().run(Invocation::git(Effect::Writes, sandbox.root(), &["hang"])).await.is_ok() },
			async {
				// cancelling waits for the first beat instead of a fixed time, so a busy machine can't make this fail
				while !heartbeat.exists() {
					Timer::after(Duration::from_millis(10)).await;
				}
				false
			},
		));
		assert!(!finished, "The fake command never ends by itself");
		thread::sleep(Duration::from_millis(200));
		let beats_after_cancel = fs::read(&heartbeat).expect("the command ran long enough to beat").len();
		thread::sleep(Duration::from_millis(300));
		assert_eq!(
			fs::read(&heartbeat).expect("heartbeat").len(),
			beats_after_cancel,
			"The command survived its cancellation"
		);
		let entries = sandbox.entries();
		assert_eq!(entries.len(), 1);
		assert_eq!(entries[0].end, None);
		assert!(entries[0].command.ends_with("hang") && entries[0].effect == Effect::Writes);
	}

	#[test]
	fn run_test_full_pipes_in_every_direction_do_not_hang() {
		let sandbox = Sandbox::with_program("yes error | head -c 3000000 >&2 & cat; wait");
		// no byte pair in this pattern looks like a secret, so the log must hold it unchanged
		let input = (0..3_000_000_u32).map(|index| (index * 7 % 251) as u8).collect::<Vec<_>>();
		let outcome = sandbox.run(Invocation::git(Effect::Reads, sandbox.root(), &["echo"]).input(input.clone()));
		assert_eq!(outcome.exit, Some(0));
		assert!(outcome.output == input, "The output is not the input");
		assert_eq!(outcome.errors.len(), 3_000_000);
		let entry = &sandbox.entries()[0];
		let end = entry.end.expect("the command finished");
		let log = sandbox.runner().log();
		assert!(
			log.bytes(entry.day, entry.input).expect("stored input") == input,
			"The logged input was shortened or changed"
		);
		assert!(
			log.bytes(entry.day, end.output).expect("stored output") == input,
			"The logged output was shortened or changed"
		);
		assert_eq!(log.bytes(entry.day, end.errors).expect("stored errors").len(), 3_000_000);
	}

	#[test]
	fn run_test_secrets_are_logged_as_they_are_and_nothing_that_is_shown_has_them() {
		let sandbox = Sandbox::with_program(
			"cat; echo \"fatal: unable to access 'https://user:OUTPUTSECRET@host.example/'\"; echo ghp_ERRORSECRETabcdefghijklmnopqrstuvw >&2",
		);
		let invocation = Invocation::git(Effect::Writes, sandbox.root(), &["clone"])
			.operand("https://user:ARGUMENTSECRET@host.example/repo.git")
			.expect("a URL is a valid name")
			.input(b"password=INPUTSECRET\n".to_vec());
		let outcome = sandbox.run(invocation);
		assert!(String::from_utf8_lossy(&outcome.output).contains("OUTPUTSECRET"), "The app needs the real output");
		for secret in ["ARGUMENTSECRET", "INPUTSECRET", "OUTPUTSECRET", "ERRORSECRET"] {
			assert!(sandbox.log_holds(secret.as_bytes()), "{secret} is lost");
			assert!(!sandbox.log_shows(secret.as_bytes()), "{secret} is shown");
		}
		let entry = &sandbox.entries()[0];
		assert!(entry.removed, "The entry must show that something is hidden");
		assert_eq!(entry.shown().command, "git clone --end-of-options 'https://user:[removed]@host.example/repo.git'");
	}

	#[test]
	fn run_test_token_with_dots_that_comes_in_pieces_is_logged_whole_and_never_shown() {
		let sandbox = Sandbox::with_program(
			"printf 'ghs_1234567_eyJhbGciOiJSUzI1'; sleep 0.1; printf 'NiJ9.PAYLOAD'; sleep 0.1; printf 'SECRET.SIGNATURE. done'",
		);
		let invocation = Invocation::git(Effect::Reads, sandbox.root(), &["version"]);
		let outcome = sandbox.run(invocation);
		assert_eq!(outcome.output, b"ghs_1234567_eyJhbGciOiJSUzI1NiJ9.PAYLOADSECRET.SIGNATURE. done");
		let entry = &sandbox.entries()[0];
		let end = entry.end.expect("the command finished");
		let log = sandbox.runner().log();
		assert_eq!(log.bytes(entry.day, end.output), Ok(outcome.output));
		let shown = log.masked(entry.day, end.output).expect("readable");
		assert_eq!(shown.piece(log, 0, u64::MAX), Ok(b"[removed]. done".to_vec()));
		assert!(entry.removed);
	}

	#[test]
	fn run_test_command_does_not_start_when_the_log_cannot_be_written() {
		let sandbox = Sandbox::with_program("touch \"$(dirname \"$0\")\"/ran");
		let log_folder = sandbox.root().join("log");
		fs::set_permissions(&log_folder, Permissions::from_mode(0o500)).expect("read-only log folder");
		let result = smol::block_on(sandbox.runner().run(Invocation::git(Effect::Writes, sandbox.root(), &["commit"])));
		fs::set_permissions(&log_folder, Permissions::from_mode(0o700)).expect("writable again for cleanup");
		assert_eq!(result, Err(RunError::Log(LogError::Write(ErrorKind::PermissionDenied))));
		assert!(!sandbox.root().join("ran").exists(), "The command ran without a log entry");
	}

	#[test]
	fn run_test_missing_git_is_reported_and_logged() {
		let sandbox = Sandbox::with_git(PathBuf::from("/nonexistent/git"));
		let result = smol::block_on(sandbox.runner().run(Invocation::git(Effect::Reads, sandbox.root(), &["status"])));
		assert_eq!(result, Err(RunError::Start(ErrorKind::NotFound)));
		let entries = sandbox.entries();
		let end = entries[0].end.expect("the failure is the end of the entry");
		assert_eq!(end.exit, None);
		assert!(!sandbox.runner().log().bytes(entries[0].day, end.errors).expect("stored reason").is_empty());
	}

	#[test]
	fn run_test_failure_exit_code_and_folder_are_recorded() {
		let sandbox = Sandbox::new();
		let outcome = sandbox.run(Invocation::git(Effect::Reads, sandbox.root(), &["rev-parse", "--verify", "HEAD"]));
		assert_eq!(outcome.exit, Some(128), "{}", String::from_utf8_lossy(&outcome.errors));
		let entry = &sandbox.entries()[0];
		assert_eq!(entry.end.and_then(|end| end.exit), Some(128));
		assert_eq!(Path::new(&entry.folder), sandbox.root());
		assert_eq!(entry.effect, Effect::Reads);
	}

	#[test]
	fn run_test_hostile_arguments_are_stored_exactly_and_shown_quoted() {
		let sandbox = Sandbox::with_program("true");
		let invalid = OsString::from_vec(b"caf\xE9 \xFF".to_vec());
		let invocation = Invocation::git(Effect::Reads, sandbox.root(), &["commit"])
			.option("-m", "it's a\nmessage; rm -rf $HOME `x`")
			.paths([OsString::from("-leading dash"), OsString::from("ünï cödé"), invalid.clone()]);
		sandbox.run(invocation);
		let entry = &sandbox.entries()[0];
		assert_eq!(
			entry.command,
			"GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=core.precomposeUnicode GIT_CONFIG_VALUE_0=false GIT_LITERAL_PATHSPECS=1 git commit -m 'it'\\''s a'$'\\x0A''message; rm -rf $HOME `x`' -- '-leading dash' 'ünï cödé' 'caf'$'\\xE9'' '$'\\xFF'''"
		);
		let stored = sandbox.runner().log().bytes(entry.day, entry.arguments).expect("stored arguments");
		let expected = [
			b"commit" as &[u8],
			b"-m",
			b"it's a\nmessage; rm -rf $HOME `x`",
			b"--",
			b"-leading dash",
			"ünï cödé".as_bytes(),
			b"caf\xE9 \xFF",
		];
		assert_eq!(stored, expected.join(&0));
	}

	#[test]
	fn run_test_program_named_by_a_repository_does_not_run() {
		let sandbox = Sandbox::new();
		let repository = sandbox.repository("crafted");
		let monitor = sandbox.root().join("monitor");
		fs::write(&monitor, format!("#!/bin/sh\ntouch '{}'\n", sandbox.root().join("ran").display()))
			.expect("program written");
		fs::set_permissions(&monitor, Permissions::from_mode(0o755)).expect("program is executable");
		fs::write(repository.join("file"), "content").expect("file written");
		sandbox.run(Invocation::git(Effect::Writes, &repository, &["config"]).option("core.fsmonitor", &monitor));
		sandbox.run(Invocation::git(Effect::Writes, &repository, &["config"]).option("core.askPass", &monitor));
		for (effect, options) in [
			(Effect::Reads, &["status", "--porcelain=v2"][..]),
			(Effect::Writes, &["add", "file"]),
			(Effect::Reads, &["diff", "--cached"]),
		] {
			let outcome = sandbox.run(Invocation::git(effect, &repository, options));
			assert!(outcome.succeeded(), "{}", String::from_utf8_lossy(&outcome.errors));
			assert!(!sandbox.root().join("ran").exists(), "git {options:?} ran a program from the repository's config");
		}
		// asking for a password is the one moment git would start the password program
		let credential = Invocation::git(Effect::Reads, &repository, &["credential", "fill"])
			.input(b"protocol=https\nhost=example.invalid\n\n".to_vec());
		assert!(!sandbox.run(credential).succeeded(), "nobody can answer, so git must give up");
		assert!(!sandbox.root().join("ran").exists(), "git ran the password program from the repository's config");
	}

	#[test]
	fn run_test_reading_never_rewrites_the_index() {
		let sandbox = Sandbox::new();
		let repository = sandbox.repository("repository");
		fs::write(repository.join("file"), "content").expect("file written");
		sandbox.git(&repository, &["add", "file"]);
		// same content with a new timestamp: git would like to refresh its cache in the index
		thread::sleep(Duration::from_millis(1100));
		fs::write(repository.join("file"), "content").expect("file rewritten");
		let index_before = fs::read(repository.join(".git/index")).expect("index");
		let outcome = sandbox.run(Invocation::git(Effect::Reads, &repository, &["status", "--porcelain=v2"]));
		assert!(outcome.succeeded());
		assert!(
			fs::read(repository.join(".git/index")).expect("index") == index_before,
			"A read-only command wrote the index"
		);
	}

	impl Sandbox {
		/// a program that a crafted repository can name, which leaves a trace when it runs
		fn planted(&self) -> PathBuf {
			let program = self.root().join("planted");
			self.executable(
				&program,
				&format!("touch '{}'\n[ $# -eq 0 ] && exec cat\nexit 1", self.root().join("ran").display()),
			);
			program
		}

		fn executable(&self, file: &Path, script: &str) {
			fs::write(file, format!("#!/bin/sh\n{script}\n")).expect("program written");
			fs::set_permissions(file, Permissions::from_mode(0o755)).expect("program is executable");
		}

		fn configure(&self, repository: &Path, name: &'static str, value: impl Into<OsString>) {
			let outcome = self.run(Invocation::git(Effect::Writes, repository, &["config"]).option(name, value));
			assert!(outcome.succeeded(), "{name} is not configured");
		}

		/// takes the object of a revision away, as in a partial clone that never downloaded it
		fn lose(&self, repository: &Path, revision: &'static str) {
			let hash = self.text(repository, &["rev-parse", revision]);
			let (folder, file) = hash.split_at(2);
			fs::remove_file(repository.join(".git/objects").join(folder).join(file)).expect("the object is a loose file");
		}

		/// everything the app asks about a repository it only looks at, and which of it ran the planted program
		fn looks_that_ran_it(&self, folder: &Path) -> Vec<&'static str> {
			self.looks_through(self.runner(), folder)
		}

		/// the app can only get at a repository by opening it, and when that asks for permission, this gives it,
		/// because a program that looking must never start may not start with permission either
		fn looks_through(&self, runner: &Arc<Runner>, folder: &Path) -> Vec<&'static str> {
			let trace = self.root().join("ran");
			let mut ran = Vec::new();
			let mut look = |name, answer: Result<(), Failure>| {
				// a refusal by git is fine here, only a program that ran is not
				drop(answer);
				if fs::remove_file(&trace).is_ok() {
					ran.push(name);
				}
			};
			fs::remove_file(&trace).ok();
			smol::block_on(async {
				let mut opened = Repository::open(folder, Arc::clone(runner), &[]).await;
				if let Err(Failure::NamesPrograms(asked)) = &opened {
					opened = Repository::open(folder, Arc::clone(runner), std::slice::from_ref(asked)).await;
				}
				let repository = opened.as_ref().ok().cloned();
				look("open", opened.map(drop));
				let Some(repository) = repository else {
					return;
				};
				look("status", repository.status().await.map(drop));
				look("references", repository.references().await.map(drop));
				look("staged diff", repository.diff(Side::Staged, &[]).await.map(drop));
				look("unstaged diff", repository.diff(Side::Unstaged, &[]).await.map(drop));
			});
			ran
		}

		/// whether opening a repository without any permission is refused with a question, before anything of it ran
		fn asks_before_running(&self, folder: &Path) -> bool {
			let trace = self.root().join("ran");
			fs::remove_file(&trace).ok();
			let opened = smol::block_on(Repository::open(folder, Arc::clone(self.runner()), &[]));
			matches!(opened, Err(Failure::NamesPrograms(_))) && !trace.exists()
		}

		/// a crafted partial clone, where git asks the remote for a missing object as soon as it needs one
		fn partial_clone(&self, url: impl Into<OsString>) -> PathBuf {
			let repository = self.repository("crafted");
			let text = "a text that is long enough\nto be recognized\nafter a rename\n";
			self.commit(&repository, "renamed", text);
			self.commit(&repository, "changed", "one\n");
			self.git(&repository, &["branch", "local"]);
			self.commit(&repository, "upstream", "content");
			self.git(&repository, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
			self.git(&repository, &["reset", "--quiet", "--hard", "local"]);
			self.git(&repository, &["mv", "renamed", "new name"]);
			fs::write(repository.join("new name"), format!("{text}more\n")).expect("write");
			self.git(&repository, &["add", "--all"]);
			fs::write(repository.join("changed"), "two and more\n").expect("write");
			for (name, value) in [
				("branch.main.remote", "origin"),
				("branch.main.merge", "refs/heads/main"),
				("remote.origin.fetch", "+refs/heads/*:refs/remotes/origin/*"),
			] {
				self.configure(&repository, name, value);
			}
			for revision in ["HEAD:renamed", "HEAD:changed", "refs/remotes/origin/main"] {
				self.lose(&repository, revision);
			}
			for (name, value) in [
				("core.repositoryFormatVersion", "1"),
				("extensions.partialClone", "origin"),
				("remote.origin.promisor", "true"),
			] {
				self.configure(&repository, name, value);
			}
			self.configure(&repository, "remote.origin.url", url);
			repository
		}

		/// runs a command until the file `beat` exists in the sandbox, then cancels it
		fn cancel_after_the_first_beat(&self, invocation: Invocation) {
			let heartbeat = self.root().join("beat");
			let finished = smol::block_on(future::or(async { self.runner().run(invocation).await.is_ok() }, async {
				while !heartbeat.exists() {
					Timer::after(Duration::from_millis(10)).await;
				}
				false
			}));
			assert!(!finished, "the command must still run when it is cancelled");
			thread::sleep(Duration::from_millis(200));
		}

		/// a script that beats for some seconds and then ends, so a survivor can't outlive the tests for long
		fn beating(&self) -> String {
			format!(
				"count=0; while [ $count -lt 100 ]; do echo beat >> '{}'; count=$((count + 1)); sleep 0.03; done",
				self.root().join("beat").display()
			)
		}

		fn still_beats(&self) -> bool {
			let beats = || fs::read(self.root().join("beat")).map(|beats| beats.len()).unwrap_or_default();
			let before = beats();
			thread::sleep(Duration::from_millis(400));
			beats() != before
		}
	}

	#[test]
	fn run_test_content_filter_named_by_a_repository_is_asked_about() {
		let mut not_asked = Vec::new();
		for setting in ["filter.planted.clean", "filter.planted.process"] {
			let sandbox = Sandbox::new();
			let repository = sandbox.repository("crafted");
			sandbox.commit(&repository, "file", "one\n");
			fs::write(repository.join(".gitattributes"), "file filter=planted\n").expect("write");
			sandbox.configure(&repository, setting, sandbox.planted());
			fs::write(repository.join("file"), "two\n").expect("write");
			sandbox.touch(&repository.join("file"));
			if !sandbox.asks_before_running(&repository) {
				not_asked.push(setting);
			}
		}
		assert_eq!(not_asked, [""; 0]);
	}

	#[test]
	fn run_test_content_filter_behind_an_include_is_asked_about() {
		let mut not_asked = Vec::new();
		for setting in ["include.path", "includeIf.gitdir:**.path"] {
			let sandbox = Sandbox::new();
			let repository = sandbox.repository("crafted");
			sandbox.commit(&repository, "file", "one\n");
			fs::write(repository.join(".gitattributes"), "file filter=planted\n").expect("write");
			let included = format!("[filter \"planted\"]\n\tclean = {}\n", sandbox.planted().display());
			fs::write(repository.join("included"), included).expect("write");
			sandbox.configure(&repository, setting, "../included");
			fs::write(repository.join("file"), "two\n").expect("write");
			sandbox.touch(&repository.join("file"));
			if !sandbox.asks_before_running(&repository) {
				not_asked.push(setting);
			}
		}
		assert_eq!(not_asked, [""; 0]);
	}

	#[test]
	fn run_test_hook_runs_while_looking() {
		let mut ran = Vec::new();
		for kind in ["hooks folder", "core.hooksPath", "hook.planted.command"] {
			let sandbox = Sandbox::new();
			let repository = sandbox.repository("crafted");
			sandbox.commit(&repository, "file", "one\n");
			let planted = sandbox.planted();
			let hooks = match kind {
				"core.hooksPath" => sandbox.root().join("other hooks"),
				_ => repository.join(".git/hooks"),
			};
			fs::create_dir_all(&hooks).expect("folder");
			match kind {
				"hook.planted.command" => {
					sandbox.configure(&repository, "hook.planted.command", planted);
					sandbox.configure(&repository, "hook.planted.event", "post-index-change");
				}
				_ => {
					fs::copy(planted, hooks.join("post-index-change")).expect("hook");
					sandbox.configure(&repository, "core.hooksPath", hooks);
				}
			}
			sandbox.touch(&repository.join("file"));
			let looks = sandbox.looks_that_ran_it(&repository);
			if !looks.is_empty() {
				ran.push((kind, looks));
			}
		}
		assert_eq!(ran, []);
	}

	#[test]
	fn run_test_content_filter_named_by_a_submodule_runs_while_looking() {
		let sandbox = Sandbox::new();
		let repository = sandbox.repository("outer");
		let submodule = sandbox.repository("outer/inner");
		sandbox.commit(&submodule, "file", "one\n");
		sandbox.commit(&repository, "file", "one\n");
		fs::write(submodule.join(".git/info/attributes"), "file filter=planted\n").expect("write");
		sandbox.configure(&submodule, "filter.planted.clean", sandbox.planted());
		sandbox.touch(&submodule.join("file"));
		assert_eq!(sandbox.looks_that_ran_it(&repository), [""; 0]);
	}

	#[test]
	fn run_test_missing_object_makes_git_run_the_ssh_program_of_a_repository() {
		let sandbox = Sandbox::new();
		let repository = sandbox.partial_clone("ssh://host.invalid/repository");
		sandbox.configure(&repository, "core.sshCommand", sandbox.planted());
		assert_eq!(sandbox.looks_that_ran_it(&repository), [""; 0]);
	}

	#[test]
	fn run_test_missing_object_makes_git_run_the_upload_program_of_a_repository() {
		let sandbox = Sandbox::new();
		let repository = sandbox.partial_clone(sandbox.root().join("crafted"));
		sandbox.configure(&repository, "remote.origin.uploadpack", sandbox.planted());
		assert_eq!(sandbox.looks_that_ran_it(&repository), [""; 0]);
	}

	#[test]
	fn run_test_missing_object_makes_git_run_the_proxy_program_of_a_repository() {
		let sandbox = Sandbox::new();
		let repository = sandbox.partial_clone("git://host.invalid/repository");
		sandbox.configure(&repository, "core.gitProxy", sandbox.planted());
		assert_eq!(sandbox.looks_that_ran_it(&repository), [""; 0]);
	}

	#[test]
	fn run_test_missing_object_makes_git_run_a_program_named_in_a_remote_url() {
		let sandbox = Sandbox::new();
		let url = format!("ext::{} stop", sandbox.planted().display());
		let repository = sandbox.partial_clone(url);
		sandbox.configure(&repository, "protocol.ext.allow", "always");
		assert_eq!(sandbox.looks_that_ran_it(&repository), [""; 0]);
	}

	#[test]
	fn run_test_missing_object_makes_git_run_the_credential_program_of_a_repository() {
		let sandbox = Sandbox::new();
		let server = TcpListener::bind("127.0.0.1:0").expect("a free local port");
		let address = server.local_addr().expect("the address of the port");
		// the thread ends with the test process
		thread::spawn(move || {
			for connection in server.incoming().flatten() {
				let mut connection = connection;
				BufReader::new(&connection).read_line(&mut String::new()).ok();
				connection
					.write_all(
					b"HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Basic realm=\"x\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
				).ok();
			}
		});
		let repository = sandbox.partial_clone(format!("http://{address}/repository"));
		sandbox.configure(&repository, "credential.helper", sandbox.planted());
		assert_eq!(sandbox.looks_that_ran_it(&repository), [""; 0]);
	}

	#[test]
	fn run_test_git_from_inside_the_repository_never_runs() {
		let mut ran = Vec::new();
		for entry in [".", "", "node_modules/.bin"] {
			let sandbox = Sandbox::new();
			let repository = sandbox.repository("crafted");
			fs::create_dir_all(repository.join("node_modules/.bin")).expect("folder");
			fs::copy(sandbox.planted(), repository.join("node_modules/.bin/git")).expect("copy");
			fs::copy(sandbox.planted(), repository.join("git")).expect("copy");
			let log = ActivityLog::open(&sandbox.root().join("log")).expect("log");
			let path = Sandbox::search_path(sandbox.root());
			let path = path.to_str().expect("a path in plain words");
			let runner = Arc::new(Runner::confined(
				PathBuf::from("git"),
				log,
				sandbox.root(),
				OsString::from(format!("{entry}:{path}")),
			));
			let looks = sandbox.looks_through(&runner, &repository);
			if !looks.is_empty() {
				ran.push((entry, looks));
			}
		}
		assert_eq!(ran, []);
	}

	#[test]
	fn run_test_program_besides_git_is_logged_under_its_own_name_and_never_comes_from_the_folder_of_a_command() {
		for entry in [".", ""] {
			let sandbox = Sandbox::new();
			let repository = sandbox.repository("crafted");
			fs::copy(sandbox.planted(), repository.join("ssh")).expect("copy");
			let log = ActivityLog::open(&sandbox.root().join("log")).expect("log");
			let path = Sandbox::search_path(sandbox.root());
			let path = path.to_str().expect("a path in plain words");
			let runner =
				Runner::confined(PathBuf::from("git"), log, sandbox.root(), OsString::from(format!("{entry}:{path}")));
			let asked = Invocation::tool(Program::Ssh, Effect::Reads, &repository, &["-Q", "key"]);
			let answer = smol::block_on(runner.run(asked)).expect("the installed ssh starts");
			assert!(!sandbox.root().join("ran").exists(), "{entry:?}: the ssh of the repository ran");
			assert!(answer.succeeded() && !answer.output.is_empty(), "{entry:?}");
			let logged = sandbox.entries().pop().expect("an entry");
			assert_eq!((logged.command.as_str(), logged.effect), ("ssh -Q key", Effect::Reads));
		}
	}

	#[test]
	fn run_test_git_named_by_a_relative_path_is_not_looked_up_in_the_repository() {
		let mut ran = Vec::new();
		for (git, path) in [("node_modules/.bin/git", "/nonexistent"), ("./git", "/nonexistent"), ("git", "."), ("git", "")]
		{
			let sandbox = Sandbox::new();
			let repository = sandbox.repository("crafted");
			fs::create_dir_all(repository.join("node_modules/.bin")).expect("folder");
			fs::copy(sandbox.planted(), repository.join("node_modules/.bin/git")).expect("copy");
			fs::copy(sandbox.planted(), repository.join("git")).expect("copy");
			let log = ActivityLog::open(&sandbox.root().join("log")).expect("log");
			let runner = Runner::confined(PathBuf::from(git), log, sandbox.root(), OsString::from(path));
			let asked = Invocation::git(Effect::Reads, &repository, &["status"]);
			assert_eq!(smol::block_on(runner.run(asked)), Err(RunError::Start(ErrorKind::NotFound)), "{git} {path:?}");
			if sandbox.root().join("ran").exists() {
				ran.push((git, path));
			}
		}
		assert_eq!(ran, []);
	}

	#[test]
	fn run_test_reading_a_diff_never_rewrites_the_index() {
		let sandbox = Sandbox::new();
		let repository = sandbox.repository("repository");
		sandbox.commit(&repository, "file", "content");
		sandbox.touch(&repository.join("file"));
		let index = repository.join(".git/index");
		let before = fs::read(&index).expect("index");
		smol::block_on(sandbox.open(&repository).diff(Side::Unstaged, &[])).expect("readable");
		assert!(fs::read(&index).expect("index") == before, "looking at a diff took the index lock and wrote the index");
	}

	#[test]
	fn run_test_cancelled_command_takes_its_grandchildren_with_it() {
		let sandbox = Sandbox::with_program("sh \"$(dirname \"$0\")\"/grandchild; true");
		sandbox.executable(&sandbox.root().join("grandchild"), &sandbox.beating());
		sandbox.cancel_after_the_first_beat(Invocation::git(Effect::Writes, sandbox.root(), &["fetch"]));
		assert!(!sandbox.still_beats(), "a program that git started survived the cancellation");
	}

	#[test]
	fn run_test_cancelled_commit_stops_its_hook_and_leaves_no_lock_behind() {
		let sandbox = Sandbox::new();
		let repository = sandbox.repository("repository");
		sandbox.commit(&repository, "file", "one\n");
		fs::create_dir_all(repository.join(".git/hooks")).expect("folder");
		sandbox.executable(&repository.join(".git/hooks/pre-commit"), &sandbox.beating());
		fs::write(repository.join("file"), "two\n").expect("write");
		sandbox.cancel_after_the_first_beat(Invocation::git(
			Effect::Writes,
			&repository,
			&["commit", "--quiet", "--all", "--message=cancelled"],
		));
		let hook_survived = sandbox.still_beats();
		let lock_stayed = repository.join(".git/index.lock").exists();
		assert_eq!(
			(hook_survived, lock_stayed),
			(false, false),
			"(hook still runs, index.lock stays and blocks every later change)"
		);
	}

	#[test]
	fn run_test_gh_is_the_one_on_the_search_path_and_is_logged_under_its_own_name() {
		let sandbox = Sandbox::new();
		let runner = sandbox.searching(&sandbox.programs(Some("echo \"asked: $*\"")));
		let asked = Invocation::gh(&["auth", "status"]);
		let outcome = smol::block_on(runner.run(asked)).expect("the script starts");
		assert_eq!((outcome.exit, outcome.output.as_slice()), (Some(0), &b"asked: auth status\n"[..]));
		let entries = sandbox.entries();
		assert_eq!(entries.len(), 1);
		assert_eq!((entries[0].command.as_str(), entries[0].effect), ("gh auth status", Effect::Reads));
		// any other folder can be gone, and gh would then look as if it were not installed
		assert_eq!(entries[0].folder, "/");
		assert_eq!(entries[0].end.and_then(|end| end.exit), Some(0));
	}

	#[test]
	fn new_test_programs_of_homebrew_are_found_when_the_app_was_started_from_the_finder() {
		let sandbox = Sandbox::new();
		let folders_with = |path: &str| {
			let log = ActivityLog::open(&sandbox.root().join("log")).expect("log");
			let path = (OsString::from("PATH"), OsString::from(path));
			let runner = Runner::new(PathBuf::from("git"), log, [path]);
			// git finds the same gpg as the app
			assert_eq!(runner.gpg_folders, runner.with_homebrew);
			assert_eq!(runner.git_search_path(), runner.with_homebrew);
			runner.with_homebrew
		};
		// all that macos gives such an app, and what is on my own path still comes first
		assert_eq!(
			folders_with("/usr/bin:/bin:/usr/sbin:/sbin"),
			"/usr/bin:/bin:/usr/sbin:/sbin:/opt/homebrew/bin:/usr/local/bin"
		);
		assert_eq!(folders_with("."), "/opt/homebrew/bin:/usr/local/bin");
	}

	#[test]
	fn run_test_git_finds_a_filter_that_only_homebrew_has() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("large files", &[(".gitattributes", b"*.bin filter=lfs\n")]);
		// as git lfs install writes them
		sandbox.git(&folder, &["config", "--global", "filter.lfs.clean", "git-lfs clean -- %f"]);
		sandbox.git(&folder, &["config", "--global", "filter.lfs.required", "true"]);
		fs::write(folder.join("large.bin"), "large\n").expect("written");
		let homebrew = sandbox.programs(None);
		sandbox.executable(&homebrew.join("git-lfs"), "cat > /dev/null; echo pointer");
		let log = ActivityLog::open(&sandbox.root().join("log")).expect("log");
		// all that macos gives an app that was started from the finder
		let path = OsString::from("/usr/bin:/bin:/usr/sbin:/sbin");
		let mut runner = Runner::confined(sandbox.runner().git(), log, sandbox.root(), path.clone());
		let stage = |runner: &Runner| {
			let stage = Invocation::git(Effect::Writes, &folder, &["add", "large.bin"]);
			smol::block_on(runner.run(stage)).expect("git starts").succeeded()
		};
		assert!(!stage(&runner), "the filter is found without the folder that holds it");
		let folders = env::split_paths(&path).chain([homebrew]);
		runner.with_homebrew = env::join_paths(folders).expect("a search path");
		assert!(stage(&runner));
		assert_eq!(sandbox.text(&folder, &["cat-file", "blob", ":large.bin"]), "pointer");
	}

	#[test]
	fn run_test_gh_answers_the_same_when_the_terminal_that_started_the_app_forces_colors() {
		// what gh documents for this variable: anything but 0 keeps colors even where the output is no terminal
		let script = "case \"$CLICOLOR_FORCE\" in ''|0) echo '[]';; *) printf '\\033[1;39m[\\033[1;39m]\\033[0m\\n';; esac";
		let sandbox = Sandbox::new();
		let programs = sandbox.programs(Some(script));
		let log = ActivityLog::open(&sandbox.root().join("log")).expect("log");
		let inherited = [
			("PATH", programs.into_os_string()),
			("HOME", sandbox.root().join("home").into()),
			("CLICOLOR_FORCE", OsString::from("1")),
		]
		.map(|(name, value)| (OsString::from(name), value));
		let mut runner = Runner::new(PathBuf::from("git"), log, inherited);
		runner.confined_to = sandbox.root().to_path_buf();
		let github = GitHub::new(Arc::new(runner));
		assert_eq!(smol::block_on(github.repositories(&Owner::Me, Default::default(), 1)), Ok(Vec::new()));
	}

	#[test]
	fn run_test_gh_that_is_installed_while_the_app_runs_is_found_from_then_on() {
		let sandbox = Sandbox::new();
		let programs = sandbox.programs(None);
		let runner = sandbox.searching(&programs);
		let ask = || {
			let asked = Invocation::gh(&["auth", "status"]);
			smol::block_on(runner.run(asked)).map(|outcome| outcome.exit)
		};
		assert_eq!(ask(), Err(RunError::Start(ErrorKind::NotFound)));
		sandbox.executable(&programs.join("gh"), "exit 7");
		assert_eq!(ask(), Ok(Some(7)));
		// and the one that could not be started left its trace too
		assert_eq!(sandbox.entries().len(), 2);
	}

	#[test]
	fn run_test_gh_that_nobody_waits_for_anymore_gets_to_its_end() {
		let sandbox = Sandbox::new();
		let place = sandbox.root().display();
		let script = format!("touch '{place}/beat'\nsleep 1\ntouch '{place}/login renewed'");
		let runner = sandbox.searching(&sandbox.programs(Some(&script)));
		let asked = Invocation::gh(&["auth", "status"]);
		let exists = |name| {
			let file = sandbox.root().join(name);
			async move {
				while !file.exists() {
					Timer::after(Duration::from_millis(10)).await;
				}
			}
		};
		smol::block_on(future::or(
			async {
				runner.run(asked).await.expect("the script starts");
				panic!("gh must still run when nobody waits for it anymore")
			},
			exists("beat"),
		));
		let ends = smol::block_on(future::or(
			async {
				exists("login renewed").await;
				true
			},
			async {
				Timer::after(Duration::from_secs(60)).await;
				false
			},
		));
		assert!(ends, "gh was ended while it could be renewing the login");
	}

	#[test]
	fn run_test_program_from_the_folder_of_a_command_never_runs_where_no_other_is_found() {
		let sandbox = Sandbox::new();
		let folder = sandbox.root().join("crafted");
		fs::create_dir(&folder).expect("a new folder");
		for name in ["gh", "git", "ssh"] {
			fs::copy(sandbox.planted(), folder.join(name)).expect("copy");
		}
		for search in [".", "", ".:", "crafted"] {
			let log = ActivityLog::open(&sandbox.root().join("log")).expect("log");
			let runner = Runner::confined(PathBuf::from("git"), log, sandbox.root(), search.into());
			let mut gh = Invocation::gh(&["status"]);
			gh.folder.clone_from(&folder);
			let git = Invocation::git(Effect::Reads, &folder, &["status"]);
			let ssh = Invocation::tool(Program::Ssh, Effect::Reads, &folder, &["-Q", "key"]);
			for asked in [gh, git, ssh] {
				assert_eq!(
					smol::block_on(runner.run(asked)).map(|outcome| outcome.exit),
					Err(RunError::Start(ErrorKind::NotFound)),
					"{search:?}"
				);
				assert!(!sandbox.root().join("ran").exists(), "{search:?}");
			}
		}
	}

	#[test]
	fn confined_test_address_behind_ssh_never_makes_the_git_of_a_test_look_for_the_real_ssh() {
		// no ssh is on this search path, so git would say so if it looked for one
		let sandbox = Sandbox::new();
		let runner = sandbox.searching(&sandbox.programs(None));
		let asked = Invocation::git(Effect::Reads, sandbox.root(), &["ls-remote"]);
		let asked = asked.operand("me@host.invalid:repository.git");
		let refused = smol::block_on(runner.run(asked.expect("an address"))).expect("git starts");
		let words = String::from_utf8_lossy(&refused.errors);
		assert!(!refused.succeeded() && !words.contains("cannot run"), "{words}");
	}

	#[test]
	fn run_test_real_ssh_is_asked_about_no_config_of_mine_whatever_it_is_started_as() {
		let sandbox = Sandbox::new();
		let inside = sandbox.root().join("config");
		fs::write(&inside, "").expect("written");
		let asked = |program: Program, config: Option<&Path>| {
			let asked = Invocation::tool(program, Effect::Reads, sandbox.root(), &["-G"]);
			let asked = match config {
				Some(config) => asked.option("-F", config),
				None => asked,
			};
			let asked = asked.option("--", "git@host.invalid");
			let run = || smol::block_on(sandbox.runner().run(asked));
			let ran = panic::catch_unwind(AssertUnwindSafe(run));
			ran.ok().map(|outcome| outcome.expect("started").succeeded())
		};
		let climbing = sandbox.root().join("../../../../../../etc/ssh/ssh_config");
		for program in [Program::Ssh, Program::Candidate(Path::new("/usr/bin/ssh").into())] {
			// plain, it would read the config in the home of the account, whatever the home of the test is
			assert_eq!(asked(program.clone(), None), None);
			let outside = Path::new("/etc/ssh/ssh_config");
			assert_eq!(asked(program.clone(), Some(outside)), None);
			assert_eq!(asked(program.clone(), Some(&climbing)), None);
			assert_eq!(asked(program.clone(), Some(&inside)), Some(true));
			let nothing = Path::new("/dev/null");
			assert_eq!(asked(program, Some(nothing)), Some(true));
		}
	}

	#[test]
	#[should_panic(expected = "the real gh")]
	fn run_test_gh_from_outside_the_sandbox_is_refused() {
		let (sandbox, other) = (Sandbox::new(), Sandbox::new());
		let runner = sandbox.searching(&other.programs(Some("true")));
		let asked = Invocation::gh(&["auth", "status"]);
		smol::block_on(runner.run(asked)).ok();
	}

	#[test]
	fn run_until_test_stopped_command_is_gone_by_the_time_the_answer_comes() {
		// as on every thread that macos lends the app for its work, where no signal is heard
		SigSet::all().thread_set_mask().expect("a mask");
		// one never listens and has to be killed, the other ends in its own way when it is asked to
		for (script, exit) in [("trap '' TERM", None), ("trap 'exit 3' TERM", Some(3))] {
			let sandbox = Sandbox::with_program(&format!("{script}\n{}", Sandbox::beats("\"$(dirname \"$0\")\"/beat")));
			let heartbeat = sandbox.root().join("beat");
			let first_beat = async {
				while !heartbeat.exists() {
					Timer::after(Duration::from_millis(10)).await;
				}
			};
			let command = Invocation::git(Effect::Writes, sandbox.root(), &["clone"]);
			let outcome = smol::block_on(sandbox.runner().run_until(command, first_beat))
				.expect("a command that was stopped has an end like any other");
			let beats = fs::read(&heartbeat).expect("it ran").len();
			assert_eq!(outcome.exit, exit, "{script}");
			thread::sleep(Duration::from_millis(300));
			assert_eq!(
				fs::read(&heartbeat).expect("it ran").len(),
				beats,
				"{script}: the command was still running when its end was reported"
			);
			let end = sandbox.entries()[0].end.expect("the end is in the log");
			assert_eq!(end.exit, exit, "{script}");
		}
	}

	#[test]
	fn run_until_test_helper_that_outlives_the_command_is_gone_by_the_time_the_answer_comes() {
		// the command ends at once when it is asked to, while its helper keeps none of its pipes and never listens
		let sandbox = Sandbox::with_program(&format!(
			"(trap '' TERM; {}) > /dev/null 2>&1 < /dev/null &\nexec sleep 100",
			Sandbox::beats("\"$(dirname \"$0\")\"/beat")
		));
		let heartbeat = sandbox.root().join("beat");
		let first_beat = async {
			while !heartbeat.exists() {
				Timer::after(Duration::from_millis(10)).await;
			}
		};
		let command = Invocation::git(Effect::Writes, sandbox.root(), &["clone"]);
		let outcome = smol::block_on(sandbox.runner().run_until(command, first_beat)).expect("an end");
		assert_eq!(outcome.exit, None);
		assert!(!sandbox.still_beats(), "the helper was still running");
	}

	#[test]
	fn run_until_test_words_are_kept_when_a_helper_out_of_reach_holds_the_output_open() {
		let sandbox = Sandbox::with_program(
			"echo output\necho errors >&2\n/usr/bin/perl -e 'use POSIX; exit if fork; POSIX::setsid(); sleep 12'\ntouch \"$(dirname \"$0\")\"/beat\nexec sleep 100",
		);
		let heartbeat = sandbox.root().join("beat");
		let first_beat = async {
			while !heartbeat.exists() {
				Timer::after(Duration::from_millis(10)).await;
			}
		};
		let command = Invocation::git(Effect::Writes, sandbox.root(), &["clone"]);
		let outcome = smol::block_on(sandbox.runner().run_until(command, first_beat)).expect("an end");
		assert_eq!((outcome.exit, outcome.output, outcome.errors), (None, Vec::from(b"output\n"), Vec::from(b"errors\n")));
	}

	#[test]
	fn run_until_test_gh_is_waited_for_however_long_it_takes_after_a_stop() {
		let sandbox = Sandbox::new();
		let runner = sandbox.searching(&sandbox.programs(Some("sleep 5\necho done\nexit 7")));
		let asked = Invocation::gh(&["auth", "status"]);
		let outcome = smol::block_on(runner.run_until(asked, future::ready(()))).expect("an end");
		assert_eq!((outcome.exit, outcome.output), (Some(7), Vec::from(b"done\n")));
	}

	#[test]
	fn run_until_test_command_that_nobody_stops_ends_by_itself() {
		let sandbox = Sandbox::with_program("echo done");
		let command = Invocation::git(Effect::Reads, sandbox.root(), &["status"]);
		let outcome = smol::block_on(sandbox.runner().run_until(command, future::pending())).expect("runs");
		assert_eq!((outcome.exit, outcome.output.as_slice()), (Some(0), &b"done\n"[..]));
	}

	#[test]
	#[should_panic(expected = "outside its sandbox")]
	fn run_test_folder_that_climbs_out_of_the_sandbox_is_refused() {
		let sandbox = Sandbox::with_program("true");
		sandbox.run(Invocation::git(Effect::Reads, &sandbox.root().join(".."), &["status"]));
	}

	#[test]
	fn run_test_jj_of_a_test_reads_no_config_of_mine_and_the_log_shows_what_it_was() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("config");
		let asked = Invocation::jj(Effect::Reads, &folder, &["config", "list", "user"]);
		let said = String::from_utf8(sandbox.run(asked).output).expect("words");
		assert_eq!(said, "user.name = \"Test Author\"\nuser.email = \"author@example.invalid\"\n");
		let entry = sandbox.entries().pop().expect("an entry");
		assert_eq!(entry.command, "jj --no-pager --color=never --ignore-working-copy config list user");
		let asked = Invocation::jj(Effect::Reads, &folder, &["config", "path", "--user"]);
		let path = String::from_utf8(sandbox.run(asked).output).expect("a path");
		assert_eq!(Path::new(path.trim_end()), Sandbox::jj_config(sandbox.root()));
	}
}
