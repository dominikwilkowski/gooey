use {
	super::{Failure, Login, LoginFailure, Repository},
	crate::{
		command::{Effect, Invocation, Runner},
		jj,
		vcs::Tool,
	},
	jiff::Timestamp,
	smol::fs,
	std::{ffi::OsString, io::ErrorKind, path::Path, sync::Arc},
};

impl Repository {
	/// clones with git or jj into a folder that is not there yet, and ends the clone as soon as `stop` does
	/// it works in a folder beside it that nobody else knows of, which takes its place at the end, so cleaning up
	/// behind a clone never touches what someone put into the folder meanwhile
	/// a clone that comes to nothing takes its folders away again, for which `stop` has to be used, because whoever
	/// drops this instead is not there anymore to clean up
	/// it only answers that it was stopped when nothing of the clone is left
	pub async fn clone_to(
		address: impl Into<OsString>,
		folder: &Path,
		tool: Tool,
		runner: &Arc<Runner>,
		stop: impl Future<Output = ()>,
	) -> Result<(), Failure> {
		let address = address.into();
		let addresses = [address.to_string_lossy().into_owned()];
		// a name that says whose it is, because it stays behind when the app is killed halfway
		let workshop = format!("gooey-clone-{}", Timestamp::now().as_nanosecond());
		let workshop = folder.with_file_name(workshop);
		// it runs in the new folder and is told to clone right there, so no folder can look like an option
		let clone = match tool {
			Tool::Git => Invocation::git(Effect::Writes, &workshop, &["clone", "--quiet"]),
			Tool::Jj => {
				let clone = Invocation::jj(Effect::Writes, &workshop, &["git", "clone", "--colocate"]);
				jj::Repository::with_my_git(clone, runner).ending_whole()
			}
		};
		let clone = clone.operand(address)?.operand(".")?;
		if let Some(parent) = folder.parent() {
			let made = fs::create_dir_all(parent).await;
			made.map_err(Failure::unwritable)?;
		}
		let made = fs::create_dir(&workshop).await;
		made.map_err(Failure::unwritable)?;
		// making the folder fails when anything is there, and from then on the place is taken
		if let Err(error) = fs::create_dir(folder).await {
			fs::remove_dir(&workshop).await.ok();
			return Err(match error.kind() {
				ErrorKind::AlreadyExists => Failure::FolderTaken,
				kind => Failure::FileUnwritable(kind),
			});
		}
		let mut stopped = false;
		let stop = async {
			stop.await;
			stopped = true;
		};
		let ended = runner.run_until(clone, stop).await;
		let failure = match ended {
			Ok(outcome) if outcome.succeeded() => {
				// this only replaces an empty folder, so whatever was put there meanwhile stays
				let placed = fs::rename(&workshop, folder).await;
				return placed.map_err(|_| Failure::ClonedBeside(workshop));
			}
			// git was stopped or died, and how much it cleaned up depends on how far it had come
			// jj leaves what it has without a word where only the files could not be written
			Ok(outcome) if stopped || outcome.exit.is_none() || tool == Tool::Jj => {
				let removed = fs::remove_dir_all(&workshop).await;
				match removed {
					_ if !stopped => Failure::Refused(outcome),
					Ok(()) => Failure::Stopped,
					Err(error) => Failure::FileUnwritable(error.kind()),
				}
			}
			// git has emptied the folder, unless only the files could not be written and the history is all there,
			// which it keeps and says so
			failed => failed.map_or_else(Failure::Run, Failure::Refused),
		};
		fs::remove_dir(&workshop).await.ok();
		// what could not be removed goes where the clone was asked for, and with nothing left that place is freed
		if fs::rename(&workshop, folder).await.is_err() {
			fs::remove_dir(folder).await.ok();
		}
		let parent = folder.parent().unwrap_or(folder);
		let login = Login::of_a_clone(runner, parent);
		Err(LoginFailure::explain(failure, &addresses, login, parent, runner).await)
	}
}

#[cfg(test)]
mod tests {
	use {
		crate::{
			command::{Effect, InvocationError, LogError, RunError},
			git::{Failure, Repository},
			sandbox::{Random, Sandbox},
			vcs::Tool,
		},
		smol::{Timer, future},
		std::{
			ffi::{OsStr, OsString},
			fs::{self, Permissions},
			io::ErrorKind,
			os::unix::fs::{PermissionsExt, symlink},
			path::{Path, PathBuf},
			sync::Arc,
			thread,
			time::{Duration, Instant},
		},
	};

	impl Sandbox {
		fn clone(&self, address: impl Into<OsString>, folder: &Path) -> Result<(), Failure> {
			let clone = Repository::clone_to(address, folder, Tool::Git, self.runner(), future::pending());
			smol::block_on(clone)
		}

		fn clone_with_jj(
			&self,
			address: impl Into<OsString>,
			folder: &Path,
			stop: impl Future<Output = ()>,
		) -> Result<(), Failure> {
			smol::block_on(Repository::clone_to(address, folder, Tool::Jj, self.runner(), stop))
		}

		/// a clone that is stopped as soon as something writes the file `beat` into the sandbox
		fn clone_until_the_beat(&self, address: impl Into<OsString>, folder: &Path) -> Result<(), Failure> {
			let beat = self.root().join("beat");
			let stop = async {
				while !beat.exists() {
					Timer::after(Duration::from_millis(10)).await;
				}
			};
			smol::block_on(Repository::clone_to(address, folder, Tool::Git, self.runner(), stop))
		}

		/// a clone of a real repository that is stopped while its files are written, right after `meanwhile`
		fn clone_stopped_after(&self, folder: &Path, meanwhile: impl FnOnce()) -> Result<(), Failure> {
			let files: [(&str, &[u8]); 2] = [(".gitattributes", b"slow filter=slow\n"), ("slow", b"1\n")];
			let source = self.committed("source", &files);
			self.my_settings(&format!("[filter \"slow\"]\n\tsmudge = {}\n", self.slow_program().display()));
			let beat = self.root().join("beat");
			let stop = async {
				while !beat.exists() {
					Timer::after(Duration::from_millis(10)).await;
				}
				meanwhile();
			};
			smol::block_on(Repository::clone_to(source, folder, Tool::Git, self.runner(), stop))
		}

		/// a program that writes down what stands in the folder it runs in and then takes longer than any test
		fn slow_program(&self) -> PathBuf {
			let program = self.root().join("slow");
			let place = self.root().display();
			let script = format!("#!/bin/sh\nls -A > '{place}/seen'\nmv '{place}/seen' '{place}/beat'\nexec sleep 100\n");
			fs::write(&program, script).expect("written");
			Self::make_executable(&program);
			program
		}

		/// my own settings, as they stand in the home of the sandbox
		fn my_settings(&self, settings: &str) {
			fs::write(self.root().join("home/.gitconfig"), settings).expect("written");
		}

		/// how many times git was asked to clone
		fn clones(&self) -> usize {
			let entries = self.entries();
			let clones = entries.iter().filter(|entry| entry.command.starts_with("git clone"));
			clones.count()
		}
	}

	#[test]
	fn clone_to_test_the_new_repository_holds_the_same_and_follows_where_it_came_from() {
		let sandbox = Sandbox::new();
		let (source, _) = sandbox.with_remote("source");
		let remote = sandbox.root().join("source.git");
		// names that look like options, end in a space, or hold a line feed, and folders above that are not there yet
		for name in ["plain", "--upload-pack=x", "with space ", "line\nfeed", "caf\u{e9} \u{1f980}", "new/folders/above"] {
			let folder = sandbox.root().join("clones").join(name);
			assert_eq!(sandbox.clone(&remote, &folder), Ok(()), "{name:?}");
			let (cloned, start) = (sandbox.snapshot(&folder), sandbox.snapshot(&source));
			assert_eq!(cloned, start, "{name:?}");
			assert_eq!(OsStr::new(&sandbox.text(&folder, &["config", "remote.origin.url"])), remote, "{name:?}");
			let opened = Repository::open(&folder, Arc::clone(sandbox.runner()), &[]);
			let opened = smol::block_on(opened).expect("a repository");
			assert_eq!(opened.folder(), folder);
		}
	}

	#[test]
	fn clone_to_test_repositories_without_a_commit_without_a_branch_and_with_sha_256() {
		let sandbox = Sandbox::new();
		let empty = sandbox.repository("empty");
		let detached = sandbox.committed("detached", &[("file", b"1\n")]);
		sandbox.git(&detached, &["checkout", "--quiet", "--detach"]);
		sandbox.commit(&detached, "file", "on no branch\n");
		let long = sandbox.root().join("sha-256");
		fs::create_dir(&long).expect("a new folder");
		let init = ["init", "--quiet", "--initial-branch=main", "--object-format=sha256"];
		sandbox.git(&long, &init);
		sandbox.commit(&long, "file", "1\n");
		for source in [&empty, &detached, &long] {
			let folder = source.with_extension("clone");
			assert_eq!(sandbox.clone(source, &folder), Ok(()), "{source:?}");
			assert_eq!(sandbox.snapshot(&folder), sandbox.snapshot(source), "{source:?}");
		}
		let hash = sandbox.text(&long.with_extension("clone"), &["rev-parse", "HEAD"]);
		assert_eq!(hash.len(), 64);
	}

	#[test]
	fn clone_to_test_clone_with_jj_holds_the_same_and_has_both() {
		let sandbox = Sandbox::new();
		sandbox.with_remote("source");
		let remote = sandbox.root().join("source.git");
		for name in ["plain", "with space ", "new/folders/above"] {
			let folder = sandbox.root().join("clones").join(name);
			assert_eq!(sandbox.clone_with_jj(&remote, &folder, future::pending()), Ok(()), "{name:?}");
			assert_eq!(fs::read(folder.join("file")).expect("there"), b"1\n");
			assert_eq!(OsStr::new(&sandbox.text(&folder, &["config", "remote.origin.url"])), remote, "{name:?}");
			let references = sandbox.jj_references(&folder);
			let main = references.branches.iter().find(|bookmark| bookmark.name == "main").expect("a bookmark");
			assert!(main.follows.is_some(), "{name:?}");
			assert_eq!(Sandbox::names_in(folder.parent().expect("a folder")).len(), 1, "{name:?}: nothing beside it");
			fs::remove_dir_all(folder).expect("removed");
		}
	}

	#[test]
	fn clone_to_test_clone_with_jj_that_fails_or_is_stopped_leaves_nothing_and_the_next_one_works() {
		let sandbox = Sandbox::new();
		let places = sandbox.root().join("places");
		fs::create_dir(&places).expect("a new folder");
		let folder = places.join("clone");
		let secret = "https://me:hunter2@127.0.0.1:9/x.git";
		let failed = sandbox.clone_with_jj(secret, &folder, future::pending());
		let Err(Failure::Refused(outcome)) = &failed else { panic!("{failed:?}") };
		assert!(!outcome.errors.is_empty());
		assert!(!failed.expect_err("refused").to_string().contains("hunter2"));
		assert!(!sandbox.log_shows(b"hunter2"));
		assert_eq!(Sandbox::names_in(&places), Vec::<OsString>::new());

		// the git that jj starts hangs, and has a helper of its own
		let slow = sandbox.slow_program();
		sandbox.my_settings("[protocol \"ext\"]\n\tallow = always\n");
		let beat = sandbox.root().join("beat");
		let stop = async {
			while !beat.exists() {
				Timer::after(Duration::from_millis(10)).await;
			}
		};
		let began = Instant::now();
		let stopped = sandbox.clone_with_jj(format!("ext::{}", slow.display()), &folder, stop);
		assert_eq!(stopped, Err(Failure::Stopped));
		assert!(began.elapsed() < Duration::from_secs(20), "{:?}", began.elapsed());
		assert_eq!(Sandbox::names_in(&places), Vec::<OsString>::new());

		fs::create_dir(&folder).expect("a new folder");
		fs::write(folder.join("mine"), "mine\n").expect("written");
		let (source, _) = sandbox.with_remote("source");
		assert_eq!(sandbox.clone_with_jj(&source, &folder, future::pending()), Err(Failure::FolderTaken));
		assert_eq!(Sandbox::names_in(&folder), ["mine"]);
		assert_eq!(sandbox.clone_with_jj(&source, &places.join("other"), future::pending()), Ok(()));
	}

	#[test]
	fn clone_to_test_nothing_that_is_there_already_is_touched() {
		let sandbox = Sandbox::new();
		let source = sandbox.committed("source", &[("file", b"theirs\n")]);
		let places = sandbox.root().join("places");
		fs::create_dir_all(places.join("empty")).expect("a new folder");
		fs::create_dir(places.join("full")).expect("a new folder");
		fs::write(places.join("full/file"), "mine\n").expect("written");
		fs::write(places.join("file"), "mine\n").expect("written");
		symlink("nowhere", places.join("link to nothing")).expect("a link");
		symlink("empty", places.join("link to a folder")).expect("a link");
		let names = Sandbox::names_in(&places);
		assert_eq!(names.len(), 5);
		let before = sandbox.snapshot(&places).files;
		for name in &names {
			let taken = sandbox.clone(&source, &places.join(name));
			assert_eq!(taken, Err(Failure::FolderTaken), "{name:?}");
		}
		assert_eq!(sandbox.snapshot(&places).files, before);
		assert_eq!(Sandbox::names_in(&places), names);
		assert_eq!(Sandbox::names_in(&places.join("empty")), Vec::<OsString>::new());
		assert_eq!(sandbox.clones(), 0);
	}

	#[test]
	fn clone_to_test_address_that_looks_like_an_option_starts_nothing_and_makes_no_folder() {
		let sandbox = Sandbox::new();
		let ran = sandbox.root().join("ran");
		let program = format!("--upload-pack=touch '{}'", ran.display());
		for (address, error) in [
			(program.as_str(), InvocationError::OperandLooksLikeOption),
			("--bare", InvocationError::OperandLooksLikeOption),
			("-", InvocationError::OperandLooksLikeOption),
			("", InvocationError::EmptyOperand),
		] {
			let folder = sandbox.root().join("new/clone");
			assert_eq!(sandbox.clone(address, &folder), Err(Failure::Invocation(error)), "{address:?}");
			assert!(!sandbox.root().join("new").exists(), "{address:?}");
		}
		assert_eq!(sandbox.clones(), 0);
		// an address that names a program goes to git, which starts none unless my own settings say so
		let program = format!("ext::touch {}", ran.display());
		let refused = sandbox.clone(program, &sandbox.root().join("clone"));
		assert!(matches!(refused, Err(Failure::Refused(_))), "{refused:?}");
		assert!(!ran.exists(), "the address ran a program");
	}

	#[test]
	fn clone_to_test_failed_clone_leaves_no_folder_behind_and_says_why() {
		let sandbox = Sandbox::new();
		let places = sandbox.root().join("places");
		fs::create_dir(&places).expect("a new folder");
		fs::write(places.join("neighbor"), "mine\n").expect("written");
		let damaged = sandbox.committed("damaged", &[("file", b"1\n")]);
		let blob = sandbox.text(&damaged, &["rev-parse", "HEAD:file"]);
		let (folder, file) = blob.split_at(2);
		fs::remove_file(damaged.join(".git/objects").join(folder).join(file)).expect("removed");
		let missing = sandbox.root().join("missing.git");
		// the second one goes the way of the network, where the failure comes in the middle
		let halfway = format!("file://{}", damaged.display());
		for address in [missing.into_os_string(), OsString::from(halfway)] {
			let failed = sandbox.clone(&address, &places.join("clone"));
			let Err(Failure::Refused(outcome)) = failed else { panic!("{address:?}: {failed:?}") };
			assert_eq!(outcome.exit, Some(128), "{address:?}");
			assert!(String::from_utf8_lossy(&outcome.errors).contains("fatal: "), "{outcome:?}");
			assert_eq!(Sandbox::names_in(&places), ["neighbor"], "{address:?}");
		}
	}

	#[test]
	fn clone_to_test_command_that_never_started_leaves_no_folder_behind() {
		let sandbox = Sandbox::with_git(PathBuf::from("/nonexistent/git"));
		let folder = sandbox.root().join("clone");
		assert_eq!(sandbox.clone("address", &folder), Err(Failure::Run(RunError::Start(ErrorKind::NotFound))));
		assert!(!folder.exists());

		let sandbox = Sandbox::with_program("true");
		let (folder, log) = (sandbox.root().join("clone"), sandbox.root().join("log"));
		fs::set_permissions(&log, Permissions::from_mode(0o500)).expect("read-only");
		let unlogged = sandbox.clone("address", &folder);
		fs::set_permissions(&log, Permissions::from_mode(0o700)).expect("writable again");
		let denied = LogError::Write(ErrorKind::PermissionDenied);
		assert_eq!(unlogged, Err(Failure::Run(RunError::Log(denied))));
		assert!(!folder.exists());
	}

	#[test]
	fn clone_to_test_place_where_no_folder_can_be_made() {
		let sandbox = Sandbox::with_program("true");
		let closed = sandbox.root().join("closed");
		fs::create_dir(&closed).expect("a new folder");
		fs::set_permissions(&closed, Permissions::from_mode(0o500)).expect("read-only");
		let denied = Err(Failure::FileUnwritable(ErrorKind::PermissionDenied));
		for name in ["clone", "above/clone"] {
			assert_eq!(sandbox.clone("address", &closed.join(name)), denied);
		}
		fs::set_permissions(&closed, Permissions::from_mode(0o700)).expect("writable again");
		assert_eq!(sandbox.clones(), 0);
	}

	#[test]
	fn clone_to_test_stopped_while_the_history_arrives_leaves_nothing_behind() {
		let sandbox = Sandbox::new();
		sandbox.my_settings("[protocol \"ext\"]\n\tallow = always\n");
		let address = format!("ext::{}", sandbox.slow_program().display());
		let folder = sandbox.root().join("clone");
		assert_eq!(sandbox.clone_until_the_beat(address, &folder), Err(Failure::Stopped));
		let seen = fs::read_to_string(sandbox.root().join("beat")).expect("it ran");
		assert_eq!(seen, ".git\n", "the clone had not begun when it was stopped");
		assert!(!folder.exists());
	}

	#[test]
	fn clone_to_test_stopped_while_the_files_are_written_leaves_nothing_behind() {
		let sandbox = Sandbox::new();
		let files: [(&str, &[u8]); 3] = [(".gitattributes", b"slow filter=slow\n"), ("before", b"1\n"), ("slow", b"1\n")];
		let source = sandbox.committed("source", &files);
		sandbox.my_settings(&format!("[filter \"slow\"]\n\tsmudge = {}\n", sandbox.slow_program().display()));
		let folder = sandbox.root().join("clone");
		assert_eq!(sandbox.clone_until_the_beat(source, &folder), Err(Failure::Stopped));
		let seen = fs::read_to_string(sandbox.root().join("beat")).expect("it ran");
		// from here on git itself leaves everything where it is
		assert_eq!(seen, ".git\n.gitattributes\nbefore\n");
		assert!(!folder.exists());
	}

	#[test]
	fn clone_to_test_git_that_has_to_be_killed_writes_nothing_after_the_folder_is_gone() {
		let sandbox = Sandbox::with_program(&format!(
			"trap '' TERM\nhere=$PWD\n{}",
			Sandbox::repeats(":", "mkdir -p \"$here\"; echo x >> \"$here/part\"; touch \"$here/../beat\"; sleep 0.02")
		));
		let folder = sandbox.root().join("clone");
		assert_eq!(sandbox.clone_until_the_beat("address", &folder), Err(Failure::Stopped));
		thread::sleep(Duration::from_millis(300));
		assert!(!folder.exists());
	}

	#[test]
	fn clone_to_test_git_that_answers_a_stop_with_an_exit_code_was_stopped_all_the_same() {
		let sandbox = Sandbox::with_program(&format!(
			"trap 'exit 1' TERM\necho x > part\ntouch ../beat\n{}",
			Sandbox::waits_while(":")
		));
		let folder = sandbox.root().join("clone");
		assert_eq!(sandbox.clone_until_the_beat("address", &folder), Err(Failure::Stopped));
		assert!(!folder.exists());
	}

	#[test]
	fn clone_to_test_git_that_dies_on_its_own_was_not_stopped_and_its_words_are_kept() {
		let sandbox = Sandbox::with_program("echo x > part\necho 'fatal: out of memory' >&2\nkill -9 $$");
		let folder = sandbox.root().join("clone");
		let died = sandbox.clone("address", &folder);
		let Err(Failure::Refused(outcome)) = died else { panic!("{died:?}") };
		assert_eq!((outcome.exit, outcome.errors), (None, Vec::from(b"fatal: out of memory\n")));
		assert!(!folder.exists());
	}

	#[test]
	fn clone_to_test_half_a_clone_that_can_not_be_removed_is_not_called_stopped() {
		let locked = "mkdir locked\necho x > locked/part\nchmod 500 locked";
		let stopped = Sandbox::with_program(&format!("{locked}\ntouch ../beat\nexec sleep 100"));
		let died = Sandbox::with_program(&format!("{locked}\necho 'fatal: broken' >&2\nkill -9 $$"));
		let [half, broken] = [&stopped, &died].map(|sandbox| sandbox.root().join("clone"));
		let answers = (stopped.clone_until_the_beat("address", &half), died.clone("address", &broken));
		for folder in [half, broken] {
			assert_eq!(Sandbox::names_in(&folder), ["locked"]);
			fs::set_permissions(folder.join("locked"), Permissions::from_mode(0o700)).expect("writable again for cleanup");
		}
		assert_eq!(answers.0, Err(Failure::FileUnwritable(ErrorKind::PermissionDenied)));
		// what git said about its own end counts for more
		let Err(Failure::Refused(outcome)) = answers.1 else { panic!("{:?}", answers.1) };
		assert_eq!(outcome.errors, b"fatal: broken\n");
	}

	#[test]
	fn clone_to_test_stop_that_comes_after_the_end_takes_nothing_away() {
		let sandbox = Sandbox::with_program("echo done > file; touch ../beat");
		let folder = sandbox.root().join("clone");
		assert_eq!(sandbox.clone("address", &folder), Ok(()));
		assert_eq!(Sandbox::names_in(&folder), ["file"]);
		// and the next clone there finds it taken, however early it is stopped
		assert_eq!(sandbox.clone_until_the_beat("address", &folder), Err(Failure::FolderTaken));
		assert_eq!(Sandbox::names_in(&folder), ["file"]);
	}

	#[test]
	fn clone_to_test_history_that_arrived_stays_when_only_the_files_could_not_be_written() {
		let sandbox = Sandbox::new();
		let files: [(&str, &[u8]); 2] = [(".gitattributes", b"file filter=broken\n"), ("file", b"1\n")];
		let source = sandbox.committed("source", &files);
		sandbox.my_settings("[filter \"broken\"]\n\tsmudge = false\n\trequired = true\n");
		let folder = sandbox.root().join("clone");
		let failed = sandbox.clone(&source, &folder).expect_err("a file is missing");
		assert!(failed.to_string().contains("Clone succeeded, but checkout failed"), "{failed}");
		let commit = |folder| sandbox.text(folder, &["rev-parse", "main"]);
		assert_eq!(commit(&folder), commit(&source));
	}

	#[test]
	fn clone_to_test_nothing_in_a_new_clone_remembers_the_folder_that_git_worked_in() {
		let sandbox = Sandbox::new();
		let source = sandbox.committed("source", &[("file", b"1\n")]);
		// git writes the place of a repository into this cache, and warns where it is another one
		sandbox.my_settings("[core]\n\tuntrackedCache = true\n");
		let places = sandbox.root().join("places");
		let folder = places.join("clone");
		assert_eq!(sandbox.clone(&source, &folder), Ok(()));
		let status = smol::block_on(sandbox.open(&folder).status()).expect("no warning");
		assert_eq!(status.files, []);
		assert_eq!(Sandbox::names_in(&places), ["clone"]);
		let mut folders = vec![folder];
		while let Some(folder) = folders.pop() {
			for name in Sandbox::names_in(&folder) {
				let path = folder.join(name);
				if path.is_dir() {
					folders.push(path);
				} else {
					let content = fs::read(&path).expect("a readable file");
					let content = String::from_utf8_lossy(&content);
					assert!(!content.contains("gooey-clone-"), "{path:?}: {content}");
				}
			}
		}
	}

	#[test]
	fn clone_to_test_password_in_an_address_is_not_shown_in_the_log() {
		let sandbox = Sandbox::with_program("true");
		let address = "https://me:HIDDENSECRET@host.invalid/repository.git";
		assert_eq!(sandbox.clone(address, &sandbox.root().join("clone")), Ok(()));
		assert!(!sandbox.log_shows(b"HIDDENSECRET"));
		let entries = sandbox.entries();
		assert_eq!(
			(entries.len(), entries[0].shown().command, entries[0].effect),
			(1, "git clone --quiet --end-of-options 'https://me:[removed]@host.invalid/repository.git' .", Effect::Writes)
		);
	}

	#[test]
	fn clone_to_test_stopped_clone_never_removes_another_folder_that_took_its_place() {
		let sandbox = Sandbox::new();
		let folder = sandbox.root().join("clone");
		let stopped = sandbox.clone_stopped_after(&folder, || {
			fs::rename(&folder, sandbox.root().join("moved")).expect("moved");
			fs::create_dir(&folder).expect("a new folder");
			fs::write(folder.join("work"), "mine\n").expect("written");
		});
		assert_eq!(
			fs::read_to_string(folder.join("work")).ok().as_deref(),
			Some("mine\n"),
			"a folder that this clone did not make is gone: {stopped:?}"
		);
		assert_eq!(stopped, Err(Failure::Stopped));
		let beside = Sandbox::names_in(sandbox.root());
		assert!(beside.iter().all(|name| !name.to_string_lossy().starts_with("gooey-clone-")), "{beside:?}");
	}

	#[test]
	fn clone_to_test_stopped_clone_keeps_a_file_that_i_put_into_the_folder() {
		let sandbox = Sandbox::new();
		let folder = sandbox.root().join("clone");
		let stopped = sandbox.clone_stopped_after(&folder, || {
			fs::write(folder.join("my notes"), "mine\n").expect("written");
		});
		assert_eq!(
			fs::read_to_string(folder.join("my notes")).ok().as_deref(),
			Some("mine\n"),
			"a file that this clone did not make is gone: {stopped:?}"
		);
		assert_eq!(stopped, Err(Failure::Stopped));
		let beside = Sandbox::names_in(sandbox.root());
		assert!(beside.iter().all(|name| !name.to_string_lossy().starts_with("gooey-clone-")), "{beside:?}");
	}

	#[test]
	fn clone_to_test_helper_that_outlives_git_writes_nothing_after_the_folder_is_gone() {
		// git ends at once when it is asked to, and a helper without its pipes takes a moment longer
		let sandbox = Sandbox::with_program(
			"here=$PWD\n(trap '' TERM; touch ../beat; sleep 0.5; mkdir -p \"$here\"; echo x > \"$here/part\") > /dev/null 2>&1 < /dev/null &\nexec sleep 100",
		);
		let folder = sandbox.root().join("clone");
		let stopped = sandbox.clone_until_the_beat("address", &folder);
		thread::sleep(Duration::from_secs(1));
		assert_eq!(
			(stopped, folder.exists()),
			(Err(Failure::Stopped), false),
			"the helper was still writing when the clone was called stopped"
		);
	}

	#[test]
	fn clone_to_test_stop_is_answered_although_a_helper_with_its_own_session_holds_the_output() {
		// neither the request to end nor the kill two seconds later reaches such a helper
		let sandbox = Sandbox::with_program(
			"/usr/bin/perl -e 'use POSIX; exit if fork; POSIX::setsid(); sleep 12'\ntouch ../beat\nexec sleep 100",
		);
		let folder = sandbox.root().join("clone");
		let started = Instant::now();
		let stopped = sandbox.clone_until_the_beat("address", &folder);
		let waited = started.elapsed();
		assert_eq!(stopped, Err(Failure::Stopped));
		assert!(waited < Duration::from_secs(8), "stopping took {waited:?}, as long as the helper lived");
	}

	#[test]
	fn clone_to_test_helper_that_outlives_git_leaves_nothing_beside_the_folder_either() {
		let sandbox = Sandbox::with_program(
			"here=$PWD\n(trap '' TERM; touch ../../beat; sleep 0.5; mkdir -p \"$here\"; echo x > \"$here/part\") > /dev/null 2>&1 < /dev/null &\nexec sleep 100",
		);
		let places = sandbox.root().join("places");
		let stopped = sandbox.clone_until_the_beat("address", &places.join("clone"));
		thread::sleep(Duration::from_secs(1));
		assert_eq!((stopped, Sandbox::names_in(&places)), (Err(Failure::Stopped), Vec::new()));
	}

	#[test]
	fn clone_to_test_complete_clone_replaces_nothing_that_was_put_in_its_place_meanwhile() {
		for (put, work) in [
			("echo mine > ../clone/work", "clone/work"),
			("rmdir ../clone; echo mine > ../clone", "clone"),
			("rmdir ../clone; mkdir ../mine; echo mine > ../mine/work; ln -s mine ../clone", "clone/work"),
		] {
			let sandbox = Sandbox::with_program(&format!("echo done > file\n{put}"));
			let places = sandbox.root().join("places");
			let cloned = sandbox.clone("address", &places.join("clone"));
			let Err(Failure::ClonedBeside(beside)) = cloned else { panic!("{put}: {cloned:?}") };
			assert_eq!(beside.parent(), Some(places.as_path()), "{put}");
			let read = |file| fs::read_to_string(file).expect("a file");
			assert_eq!(read(beside.join("file")), "done\n", "{put}");
			assert_eq!(read(places.join(work)), "mine\n", "{put}");
		}
	}

	#[test]
	fn clone_to_test_no_room_for_the_history_leaves_no_folder_behind_and_says_why() {
		// a limit on the size of a file fails a write in the middle, as a full disk does
		let sandbox = Sandbox::with_program("trap '' XFSZ\nulimit -f 200\nexec git \"$@\"");
		let large = Random(0x6117).bytes(&(0..=255).collect::<Vec<_>>(), 1_000_000);
		let real = Sandbox::new();
		let source = real.committed("source", &[("large", &large)]);
		let folder = sandbox.root().join("clone");
		let failed = sandbox.clone(format!("file://{}", source.display()), &folder);
		let Err(Failure::Refused(outcome)) = failed else { panic!("{failed:?}") };
		let words = String::from_utf8_lossy(&outcome.errors);
		assert!(words.contains("File too large"), "{words}");
		assert!(!folder.exists(), "{words}");
	}
}
