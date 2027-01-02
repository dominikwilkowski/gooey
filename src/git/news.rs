use {
	super::{Done, Failure, References, RemoteBranch, Repository, Warnings},
	crate::{
		command::{Effect, Invocation},
		undo::Journal,
	},
	smol::{Timer, future},
	std::{
		collections::{BTreeMap, HashSet},
		ffi::OsString,
		fmt::{self, Display, Formatter},
		os::unix::ffi::{OsStrExt, OsStringExt},
		time::Duration,
	},
};

/// what a fetch in the background found on the remotes, as far as i want to hear of it
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct News {
	/// the commits that are new here on the remote branch that the checked-out one follows, each with its name
	commits: Vec<RemoteBranch>,
	/// the remote branches that were not here before
	branches: Vec<RemoteBranch>,
}

impl News {
	/// made up ones for the debug screen
	#[cfg(feature = "debug-screen")]
	pub fn pretend(commits: Vec<RemoteBranch>, branches: Vec<RemoteBranch>) -> Self {
		Self { commits, branches }
	}

	fn some(self) -> Option<Self> {
		(!self.commits.is_empty() || !self.branches.is_empty()).then_some(self)
	}

	/// what of it was not said before, which is remembered as said from then on
	/// a remote branch that is moved back and forth brings the same commits more than once
	pub fn unsaid(mut self, said: &mut Vec<RemoteBranch>) -> Option<Self> {
		let known = said.iter().collect::<HashSet<_>>();
		self.commits.retain(|commit| !known.contains(commit));
		self.branches.retain(|branch| !known.contains(branch));
		said.extend(self.commits.iter().chain(&self.branches).cloned());
		self.some()
	}

	/// what of it i want to be told
	pub fn wanted(mut self, commits: bool, branches: bool) -> Option<Self> {
		self.commits.retain(|_| commits);
		self.branches.retain(|_| branches);
		self.some()
	}
}

impl Display for News {
	fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
		if let [branch, ..] = &self.commits[..] {
			let count = self.commits.len();
			let commits = if count == 1 { "commit" } else { "commits" };
			write!(formatter, "{count} new {commits} on {}", branch.name.display())?;
			if !self.branches.is_empty() {
				formatter.write_str(" and ")?;
			}
		}
		match &self.branches[..] {
			[] => Ok(()),
			[branch] => write!(formatter, "1 new branch, {}", branch.name.display()),
			branches => write!(formatter, "{} new branches", branches.len()),
		}
	}
}

impl Repository {
	/// how often a fetch in the background looks whether a change waits for it, in this window or another one
	const LOOKS: Duration = Duration::from_millis(100);

	/// brings the remote branches up to date and says what is new, and leaves out the remotes from which a fetch
	/// would move my own branches
	pub(super) async fn fetch_in_background(&self) -> Result<Done, Failure> {
		let journal = Journal::new(&self.shared_directory().await?);
		let before = self.references().await?;
		// a pull in a terminal at the same moment reads that file, and must not find what a timer wrote there
		let options = [&Self::FETCH[..], &["--all", "--no-write-fetch-head"]].concat();
		let fetch = Invocation::git(Effect::Writes, &self.folder, &options)
			// git asks nothing by itself, and this has the programs that keep passwords open no window either
			.setting("credential.interactive", "false");
		let left_out = before.remotes.iter();
		let left_out = left_out.filter(|remote| before.moves_mine(remote));
		let fetch = left_out.fold(fetch, |fetch, remote| {
			let name = [b"remote.", remote.as_bytes(), b".skipFetchAll"].concat();
			fetch.setting(OsString::from_vec(name), "true")
		});
		let fetched = Self::giving_way(&journal, self.succeed(fetch)).await;
		if fetched != Err(Failure::Stopped) && !journal.asked_for_defaults() {
			self.keep_defaults(&journal, &before.remotes).await.ok();
		}
		// a remote that can't be reached must not hide what the others brought, and the next fetch, which finds
		// nothing new there, says that it failed
		match self.news_since(&before).await? {
			Some(news) => Ok(Done::Found(news)),
			None => fetched.map(|_| Done::Quietly),
		}
	}

	/// a step in the background, which ends as soon as a change waits for it
	async fn giving_way<Found>(
		journal: &Journal,
		step: impl Future<Output = Result<Found, Failure>>,
	) -> Result<Found, Failure> {
		let gives_way = async {
			while !journal.is_waited_for()? {
				Timer::after(Self::LOOKS).await;
			}
			Err(Failure::Stopped)
		};
		future::or(step, gives_way).await
	}

	/// asks the remotes now which branch is their default, and not at all while something else goes on
	pub async fn ask_for_defaults(&self, remotes: &[OsString]) -> Result<(), Failure> {
		let journal = Journal::new(&self.shared_directory().await?);
		let _alone = journal.try_lock()?.ok_or(Failure::NotStarted)?;
		self.check_programs().await?;
		self.keep_defaults(&journal, remotes).await
	}

	/// has git write down which branch each remote names as its default, where a clone has it as well
	/// one that can't say so now is asked again another day
	async fn keep_defaults(&self, journal: &Journal, remotes: &[OsString]) -> Result<(), Failure> {
		journal.remember_asking_for_defaults()?;
		let options = ["remote", "set-head", "--auto"];
		let ask = async {
			for remote in remotes {
				let ask = Invocation::git(Effect::Writes, &self.folder, &options)
					.setting("credential.interactive", "false")
					.operand(remote);
				if let Ok(ask) = ask {
					// nobody waits for a remote that never answers
					self.runner.answer_in_time(ask).await.ok();
				}
			}
			Ok(())
		};
		Self::giving_way(journal, ask).await
	}

	/// what a fetch in the background that was stopped had brought by then, as the next one finds nothing new there
	pub async fn brought_since(&self, before: &References) -> Result<Done, Failure> {
		let news = self.news_since(before).await?;
		news.map(Done::Found).ok_or(Failure::Stopped)
	}

	async fn news_since(&self, before: &References) -> Result<Option<News>, Failure> {
		let now = self.references().await?;
		let before = before.remote_branches.iter();
		let before = before.map(|branch| (&branch.name, &branch.commit));
		let before = before.collect::<BTreeMap<_, _>>();
		let branches = now.remote_branches.iter();
		let branches = branches.filter(|branch| !before.contains_key(&branch.name));
		let mut news = News { commits: Vec::new(), branches: branches.cloned().collect() };
		let mut followed = now.remote_branches.iter();
		let followed = followed.find(|branch| now.followed() == Some(&branch.name));
		if let (Some(head), Some(followed)) = (now.head(), followed)
			&& let Some(known) = before.get(&followed.name)
			&& **known != followed.commit
		{
			// what is mine already is not new, as after a push from another folder on this mac
			let commits = Invocation::git(Effect::Reads, &self.folder, &["rev-list"])
				.operand(&followed.commit)?
				.operand(format!("^{known}"))?
				.operand(format!("^{}", head.commit))?;
			let commits = Self::read(&self.runner, commits, Warnings::SpoilTheAnswer).await?;
			let commits = String::from_utf8_lossy(&commits);
			let commits = commits.lines().map(|commit| {
				let (name, commit) = (followed.name.clone(), String::from(commit));
				RemoteBranch { name, commit, immutable: None, is_tracked: false }
			});
			news.commits = commits.collect();
		}
		Ok(news.some())
	}
}

#[cfg(test)]
mod tests {
	use {
		super::News,
		crate::{
			command::{Effect, Invocation, Standing},
			git::{Action, Done, Failure, FetchFrom},
			sandbox::Sandbox,
			undo::Journal,
		},
		std::{
			ffi::OsString,
			fs::{self, File},
			io::{BufRead, BufReader, Write},
			net::{SocketAddr, TcpListener},
			path::Path,
			sync::mpsc,
			thread,
			time::{Duration, SystemTime},
		},
	};

	impl Sandbox {
		/// what a fetch in the background says, and nothing where it is quiet
		fn news(&self, folder: &Path) -> Option<String> {
			match self.apply(folder, Action::FetchInBackground) {
				Ok(Done::Found(news)) => Some(news.to_string()),
				Ok(Done::Quietly) => None,
				other => panic!("{other:?}"),
			}
		}

		/// makes another branch the default one of a remote
		fn starts_from(&self, name: &str, branch: &str) {
			let remote = self.root().join(format!("{name}.git"));
			let branch = format!("refs/heads/{branch}");
			let point = Invocation::git(Effect::Writes, &remote, &["symbolic-ref", "HEAD"]);
			let point = point.operand(branch).expect("a name");
			assert!(self.run(point).succeeded());
		}

		/// the default branches that the sidebar would show
		fn defaults(&self, folder: &Path) -> Vec<String> {
			let known = smol::block_on(self.open(folder).references()).expect("references");
			let names = known.defaults.iter();
			names.map(|name| name.to_string_lossy().into_owned()).collect()
		}
	}

	#[test]
	fn fetch_in_background_test_only_commits_and_branches_that_are_new_here_are_news() {
		let sandbox = Sandbox::new();
		let (folder, elsewhere) = sandbox.with_remote("news");
		assert_eq!(sandbox.news(&folder), None);
		sandbox.pushed_from(&elsewhere, "file", "2\n");
		assert_eq!(sandbox.news(&folder).as_deref(), Some("1 new commit on origin/main"));
		assert_eq!(sandbox.news(&folder), None, "said twice");
		sandbox.pushed_from(&elsewhere, "file", "3\n");
		sandbox.pushed_from(&elsewhere, "file", "4\n");
		sandbox.git(&elsewhere, &["push", "--quiet", "origin", "main:topic"]);
		assert_eq!(sandbox.news(&folder).as_deref(), Some("2 new commits on origin/main and 1 new branch, origin/topic"));
		// a branch that i am not on
		sandbox.git(&elsewhere, &["checkout", "--quiet", "topic"]);
		sandbox.commit(&elsewhere, "file", "5\n");
		sandbox.git(&elsewhere, &["push", "--quiet", "origin", "topic"]);
		assert_eq!(sandbox.news(&folder), None, "another branch");
		sandbox.git(&elsewhere, &["push", "--quiet", "origin", "main:one", "main:two"]);
		assert_eq!(sandbox.news(&folder).as_deref(), Some("2 new branches"));
		// my own commit, which this repository doesn't know to be pushed
		sandbox.git(&folder, &["merge", "--quiet", "origin/main"]);
		sandbox.commit(&folder, "mine", "mine\n");
		sandbox.git(&folder, &["push", "--quiet", "origin", "main"]);
		sandbox.git(&folder, &["update-ref", "refs/remotes/origin/main", "main~1"]);
		assert_eq!(sandbox.news(&folder), None, "my own commit");
	}

	#[test]
	fn fetch_in_background_test_what_i_fetched_last_is_still_what_a_pull_would_merge() {
		let sandbox = Sandbox::new();
		let (folder, elsewhere) = sandbox.with_remote("raced");
		sandbox.git(&elsewhere, &["push", "--quiet", "origin", "main:topic"]);
		sandbox.git(&folder, &["fetch", "--quiet", "origin", "topic"]);
		let fetched = || fs::read(folder.join(".git/FETCH_HEAD")).expect("what was fetched");
		let mine = fetched();
		// git goes about one remote in another way than about many
		sandbox.pushed_from(&elsewhere, "file", "2\n");
		assert!(sandbox.news(&folder).is_some());
		assert_eq!(fetched(), mine, "one remote");
		sandbox.git(&folder, &["remote", "add", "again", "../raced.git"]);
		sandbox.pushed_from(&elsewhere, "file", "3\n");
		assert!(sandbox.news(&folder).is_some());
		assert_eq!(fetched(), mine, "two remotes");
	}

	#[test]
	fn fetch_in_background_test_nothing_is_cleared_away_and_nothing_is_there_to_undo() {
		let sandbox = Sandbox::new();
		let (folder, elsewhere) = sandbox.with_remote("kept");
		sandbox.git(&elsewhere, &["push", "--quiet", "origin", "main:topic"]);
		sandbox.git(&folder, &["fetch", "--quiet"]);
		sandbox.git(&folder, &["config", "fetch.prune", "true"]);
		sandbox.git(&elsewhere, &["push", "--quiet", "origin", ":topic"]);
		sandbox.pushed_from(&elsewhere, "file", "2\n");
		assert!(sandbox.news(&folder).is_some());
		let gone = "refs/remotes/origin/topic";
		let branch = ["for-each-ref", "--format=%(refname)", gone];
		assert_eq!(sandbox.text(&folder, &branch), gone);
		assert_eq!(sandbox.undoable(&folder), Ok(None));
	}

	#[test]
	fn fetch_in_background_test_remote_that_would_write_into_my_branches_waits_for_my_click() {
		for mapping in [
			"+refs/heads/*:refs/heads/*",
			"+refs/*:refs/*",
			"+refs/heads/main:refs/heads/main",
			// git makes a branch of mine of this one
			"+refs/heads/main:main",
		] {
			let sandbox = Sandbox::new();
			let (folder, elsewhere) = sandbox.with_remote("mirrored");
			sandbox.commit(&folder, "mine", "never pushed\n");
			let mine = sandbox.text(&folder, &["rev-parse", "main"]);
			sandbox.git(&folder, &["checkout", "--quiet", "-b", "other"]);
			sandbox.git(&folder, &["branch", "--quiet", "--set-upstream-to=origin/main"]);
			// a name that can't be written into an option of git as it is
			sandbox.git(&folder, &["remote", "add", "a=b", "../mirrored.git"]);
			sandbox.git(&folder, &["config", "remote.a=b.fetch", mapping]);
			let theirs = sandbox.pushed_from(&elsewhere, "file", "2\n");
			// the other remote is fetched from all the same
			assert_eq!(sandbox.news(&folder).as_deref(), Some("1 new commit on origin/main"), "{mapping}");
			let main = || sandbox.text(&folder, &["rev-parse", "main"]);
			assert_eq!(main(), mine, "{mapping}");
			let fetch = Action::Fetch(FetchFrom { remote: Some(OsString::from("a=b")), prunes: false });
			sandbox.apply(&folder, fetch).expect("fetched");
			assert_eq!(main(), theirs, "{mapping}");
		}
	}

	#[test]
	fn fetch_in_background_test_remote_that_is_gone_hides_nothing_of_the_others_and_fails_the_next_time() {
		let sandbox = Sandbox::new();
		let (folder, elsewhere) = sandbox.with_remote("half");
		sandbox.git(&folder, &["remote", "add", "gone", "../nowhere"]);
		sandbox.pushed_from(&elsewhere, "file", "2\n");
		assert_eq!(sandbox.news(&folder).as_deref(), Some("1 new commit on origin/main"));
		let next = sandbox.apply(&folder, Action::FetchInBackground);
		assert!(matches!(next, Err(Failure::Refused(_))), "{next:?}");
	}

	impl Sandbox {
		/// the address of a server that only answers whoever logs in
		pub fn asks_for_a_login() -> SocketAddr {
			let server = TcpListener::bind("127.0.0.1:0").expect("a free local port");
			let address = server.local_addr().expect("the address of the port");
			// the thread ends with the test process
			thread::spawn(move || {
				for connection in server.incoming().flatten() {
					let mut connection = connection;
					let mut lines = BufReader::new(&connection).lines();
					while lines.next().is_some_and(|line| line.is_ok_and(|line| !line.is_empty())) {}
					let answer = b"HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Basic realm=\"x\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
					connection.write_all(answer).ok();
				}
			});
			address
		}
	}

	#[test]
	fn fetch_in_background_test_login_that_would_ask_fails_and_the_password_program_is_told_not_to_ask() {
		let sandbox = Sandbox::new();
		let address = Sandbox::asks_for_a_login();
		let folder = sandbox.committed("login", &[("file", b"1\n")]);
		sandbox.set(&folder, "remote.origin.url", format!("http://{address}/repository"));
		let told = sandbox.root().join("told");
		let helper = sandbox.root().join("helper");
		let script = format!("#!/bin/sh\ngit config credential.interactive > '{}'\n", told.display());
		fs::write(&helper, script).expect("written");
		Sandbox::make_executable(&helper);
		// mine, which needs no permission as one of the repository would
		let mine = format!("[credential]\n\thelper = {}\n", helper.display());
		let config = sandbox.root().join("home/.gitconfig");
		let before = fs::read_to_string(&config).unwrap_or_default();
		fs::write(&config, before + &mine).expect("written");
		let fetched = sandbox.apply(&folder, Action::FetchInBackground);
		assert!(matches!(fetched, Err(Failure::Refused(_))), "{fetched:?}");
		assert_eq!(fs::read_to_string(told).expect("it was asked"), "false\n");
	}

	#[test]
	fn fetch_in_background_test_default_branch_is_asked_for_once_a_day_also_after_a_restart() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("daily");
		sandbox.git(&folder, &["push", "--quiet", "origin", "main:next"]);
		sandbox.git(&folder, &["remote", "set-head", "origin", "main"]);
		sandbox.starts_from("daily", "next");
		assert_eq!(sandbox.news(&folder), None);
		assert_eq!(sandbox.defaults(&folder), ["origin/next"]);
		sandbox.starts_from("daily", "main");
		let asked = folder.join(".git/gooey/defaults");
		let since = |hours: u64| {
			let asked = File::options().write(true).open(&asked).expect("a file");
			let time = SystemTime::now() - Duration::from_secs(hours * 60 * 60);
			asked.set_modified(time).expect("set");
			// each of these opens the repository anew, as after a restart
			assert_eq!(sandbox.news(&folder), None);
			sandbox.defaults(&folder)
		};
		assert_eq!(since(23), ["origin/next"]);
		assert_eq!(since(25), ["origin/main"]);
		assert_eq!(sandbox.undoable(&folder), Ok(None));
	}

	#[test]
	fn fetch_in_background_test_remote_that_never_answers_holds_back_no_news_and_no_other_remote() {
		let sandbox = Sandbox::new();
		let (folder, elsewhere) = sandbox.with_remote("beside");
		sandbox.git(&folder, &["push", "--quiet", "origin", "main:next"]);
		sandbox.starts_from("beside", "next");
		sandbox.pushed_from(&elsewhere, "file", "2\n");
		let server = TcpListener::bind("127.0.0.1:0").expect("a free local port");
		let address = server.local_addr().expect("the address of the port");
		let url = format!("http://{address}/repository");
		// the first one in the list, which the fetch itself leaves out
		sandbox.set(&folder, "remote.a.url", url);
		sandbox.set(&folder, "remote.a.skipFetchAll", "true");
		let repository = sandbox.open(&folder);
		let (sender, ended) = mpsc::channel();
		thread::spawn(move || {
			let fetched = smol::block_on(repository.apply(Action::FetchInBackground));
			sender.send(fetched).ok();
		});
		// it is there and gets no answer
		let _held = server.accept().expect("git asks");
		let fetched = ended.recv_timeout(Duration::from_secs(60));
		let Ok(Ok(Done::Found(news))) = fetched else {
			panic!("{fetched:?}");
		};
		assert_eq!(news.to_string(), "1 new commit on origin/main");
		assert_eq!(sandbox.defaults(&folder), ["origin/next"]);
		// the question that was given up has its end in the log
		let asked = sandbox.entries().into_iter();
		let asked = asked.filter(|entry| entry.command.contains("set-head"));
		assert_eq!(asked.map(|entry| entry.standing()).collect::<Vec<_>>(), [Standing::Stopped, Standing::Exited(0)]);
	}

	#[test]
	fn ask_for_defaults_test_click_asks_at_once_and_a_remote_that_is_gone_hides_no_other() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("clicked");
		sandbox.git(&folder, &["push", "--quiet", "origin", "main:next"]);
		// the first one in the list, and a name that git would take for an option
		sandbox.git(&folder, &["remote", "add", "gone", "../nowhere.git"]);
		let remotes = ["-d", "gone", "origin"].map(OsString::from);
		let ask = || smol::block_on(sandbox.open(&folder).ask_for_defaults(&remotes));
		for default in ["next", "main"] {
			sandbox.starts_from("clicked", default);
			assert_eq!(ask(), Ok(()));
			assert_eq!(sandbox.defaults(&folder), [format!("origin/{default}")]);
		}
		// and nothing begins beside a change that runs
		sandbox.starts_from("clicked", "next");
		let running = Journal::new(&folder.join(".git")).lock().expect("locked");
		assert_eq!(ask(), Err(Failure::NotStarted));
		drop(running);
		assert_eq!(sandbox.defaults(&folder), ["origin/main"]);
	}

	#[test]
	fn ask_for_defaults_test_remote_that_never_answers_keeps_no_change_waiting() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("hangs", &[("file", b"1\n")]);
		let server = TcpListener::bind("127.0.0.1:0").expect("a free local port");
		let address = server.local_addr().expect("the address of the port");
		let url = format!("http://{address}/repository");
		sandbox.set(&folder, "remote.origin.url", url);
		let asking = sandbox.open(&folder);
		let asking = thread::spawn(move || smol::block_on(asking.ask_for_defaults(&[OsString::from("origin")])));
		// it is there and gets no answer
		let _held = server.accept().expect("git asks");
		fs::write(folder.join("file"), "2\n").expect("written");
		assert_eq!(sandbox.apply(&folder, Action::StageAll), Ok(Done::Quietly));
		let asked = asking.join().expect("no panic");
		assert_eq!(asked, Err(Failure::Stopped));
	}

	#[test]
	fn ask_for_defaults_test_changed_pointer_stands_in_the_way_of_no_undo() {
		let origin = || OsString::from("origin");
		for (action, title) in [
			(Action::RenameRemote { from: origin(), to: OsString::from("upstream") }, "Rename remote origin to upstream"),
			(Action::Fetch(FetchFrom { prunes: true, remote: Some(origin()) }), "Prune"),
		] {
			let sandbox = Sandbox::new();
			let (folder, elsewhere) = sandbox.with_remote("undone");
			let push = |what: &'static str| sandbox.git(&elsewhere, &["push", "--quiet", "origin", what]);
			push("main:next");
			push("main:old");
			sandbox.git(&folder, &["fetch", "--quiet"]);
			push(":old");
			sandbox.git(&folder, &["remote", "set-head", "origin", "main"]);
			sandbox.apply(&folder, action).expect("done");
			sandbox.starts_from("undone", "next");
			let remotes = ["origin", "upstream"].map(OsString::from);
			let asked = smol::block_on(sandbox.open(&folder).ask_for_defaults(&remotes));
			assert_eq!(asked, Ok(()));
			let default = sandbox.defaults(&folder);
			assert!(default[0].ends_with("/next"), "{default:?}");
			assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from(title))));
			assert_eq!(sandbox.defaults(&folder), ["origin/next"], "{title}");
		}
	}

	#[test]
	fn unsaid_test_commit_that_comes_back_together_with_a_new_one_is_not_counted_again() {
		let sandbox = Sandbox::new();
		let (folder, elsewhere) = sandbox.with_remote("back with more");
		let mut said = Vec::new();
		let mut news = || match sandbox.apply(&folder, Action::FetchInBackground) {
			Ok(Done::Found(news)) => News::unsaid(news, &mut said).map(|news| news.to_string()),
			Ok(Done::Quietly) => None,
			other => panic!("{other:?}"),
		};
		let one = Some("1 new commit on origin/main");
		sandbox.pushed_from(&elsewhere, "file", "2\n");
		assert_eq!(news().as_deref(), one);
		sandbox.git(&elsewhere, &["push", "--quiet", "origin", "+main~1:main"]);
		assert_eq!(news(), None);
		sandbox.pushed_from(&elsewhere, "file", "3\n");
		assert_eq!(news().as_deref(), one);
	}

	#[test]
	fn unsaid_test_commits_that_a_moved_branch_brings_again_are_said_once() {
		let sandbox = Sandbox::new();
		let (folder, elsewhere) = sandbox.with_remote("back and forth");
		let mut said = Vec::new();
		let mut news = || match sandbox.apply(&folder, Action::FetchInBackground) {
			Ok(Done::Found(news)) => News::unsaid(news, &mut said).map(|news| news.to_string()),
			other => panic!("{other:?}"),
		};
		sandbox.pushed_from(&elsewhere, "file", "2\n");
		assert_eq!(news().as_deref(), Some("1 new commit on origin/main"));
		// going back brings nothing
		sandbox.git(&elsewhere, &["push", "--quiet", "origin", "+main~1:main"]);
		let back = sandbox.apply(&folder, Action::FetchInBackground);
		assert_eq!(back, Ok(Done::Quietly));
		sandbox.git(&elsewhere, &["push", "--quiet", "origin", "main", "main:topic"]);
		assert_eq!(news().as_deref(), Some("1 new branch, origin/topic"));
	}
}
