use {
	super::{Repository, Step},
	crate::{
		activities::Stops,
		command::{Effect, Invocation},
		vcs::{Commit, Consequences, Described, Done, Failure, Reach},
	},
	std::{fs::File, sync::Arc},
};

/// one change of a repository that the app makes with jj
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
	/// begins a new change on top of another one
	New(Target),
	/// makes another change the current one
	Edit(Target),
	/// goes back to the state before a step
	Undo(Step),
	/// goes forward again to the state before an undo
	Redo(Step),
}

/// what an action is about, by the name that leads to it also after a save wrote it anew
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Target {
	/// the change that the files on the disk belong to
	Current,
	/// a change by all of its letters
	Change(String),
	/// one version of a change that has several, which the letters would name all of
	Commit(String),
}

impl Target {
	fn revset(&self) -> String {
		match self {
			Self::Current => String::from("@"),
			Self::Change(letters) => format!("change_id({letters})"),
			Self::Commit(hash) => format!("commit_id({hash})"),
		}
	}

	/// the start of its name, which is all that a line has room for
	fn short(&self) -> &str {
		match self {
			Self::Current => "@",
			Self::Change(name) | Self::Commit(name) => Commit::short(name),
		}
	}
}

impl Action {
	/// a change in words, as far as it can be told before jj is asked
	pub fn described(&self) -> Described {
		let (words, what) = match self {
			Self::New(_) => (["Creating a new change", "Created a new change", "New failed:"], ""),
			Self::Edit(target) => (["Editing", "Edited", "Edit failed:"], target.short()),
			Self::Undo(step) => (["Undoing:", "Undone:", "Undo failed:"], &step.title[..]),
			Self::Redo(step) => (["Redoing:", "Redone:", "Redo failed:"], &step.title[..]),
		};
		Described { reach: Reach::Local, words, what: String::from(what) }
	}

	/// what it can bring with it
	pub fn consequences(&self) -> Consequences {
		// each of them can make another change the current one, and none can be stopped
		Consequences { moves_head: true, stops: Stops::Never, ..Consequences::default() }
	}
}

impl Repository {
	/// the one way in for everything that changes a repository: one change at a time, and none before the programs
	/// that the repository names were allowed
	/// it saves first, as every command of jj does, and what keeps a click on refresh from saving keeps it from
	/// changing anything
	pub async fn apply(&self, action: Action) -> Result<Done, Failure> {
		self.git.check_programs().await?;
		let alone = Arc::new(self.git.alone().await?);
		self.save_alone(&alone).await?;
		match action {
			Action::New(target) => self.run_on("new", &target, &alone).await,
			Action::Edit(target) => self.run_on("edit", &target, &alone).await,
			// the edits since then are saved by now, and are what the button names next
			Action::Undo(step) => self.restore(step, &alone).await.map(Done::SteppedBack),
			Action::Redo(step) => self.restore(step, &alone).await.map(Done::SteppedForward),
		}
	}

	/// a command that is about one change and says all that there is to say by what shows afterwards
	async fn run_on(&self, command: &'static str, target: &Target, alone: &Arc<File>) -> Result<Done, Failure> {
		self.check_that_it_is_one(target).await?;
		let asked = Invocation::jj(Effect::Writes, self.folder(), &[command]).operand(target.revset())?;
		let outcome = Self::run_to_the_end(self.git.runner(), asked, Arc::clone(alone)).await?;
		if outcome.succeeded() { Ok(Done::Quietly) } else { Err(Failure::Refused(outcome)) }
	}

	/// brings the state back that a step leads to, unless something was done since, and gives the step that leads here
	/// again
	async fn restore(&self, step: Step, alone: &Arc<File>) -> Result<Step, Failure> {
		if self.latest_operation().await? != step.seen {
			return Err(Failure::NotTheLastAction);
		}
		let asked = Invocation::jj(Effect::Writes, self.folder(), &["operation", "restore"]).operand(step.to)?;
		let outcome = Self::run_to_the_end(self.git.runner(), asked, Arc::clone(alone)).await?;
		if !outcome.succeeded() {
			return Err(Failure::Refused(outcome));
		}
		// jj saves once more as it begins, and the way back leads to that, or to where i am if nothing changed
		Ok(match self.operations("@", 1).await?.pop() {
			Some(newest) if newest.id != step.seen => {
				Step { title: step.title, seen: newest.id, to: newest.parents.into_iter().next().unwrap_or(step.seen) }
			}
			_ => Step { to: step.seen.clone(), ..step },
		})
	}

	/// refuses what is no longer the one thing that i clicked
	/// jj would bring back a version that was replaced, and make a merge on top of both versions of a change that has
	/// come to have two
	async fn check_that_it_is_one(&self, target: &Target) -> Result<(), Failure> {
		if *target == Target::Current {
			return Ok(());
		}
		let options = ["log", "--no-graph", "--template=if(self.hidden(), \"-\", \"+\")"];
		let found = |folder: &_| Invocation::jj(Effect::Reads, folder, &options).option("--revisions", target.revset());
		if self.ask(found).await? == b"+" { Ok(()) } else { Err(Failure::RewrittenSince) }
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{Action, Target},
		crate::{
			jj::{HeldBack, Step},
			sandbox::Sandbox,
			vcs::{Done, Failure},
		},
		std::{fs, path::Path, thread, time::Duration},
	};

	impl Sandbox {
		/// carries out an action of jj as another window would, which knows nothing of this one
		fn jj_apply(&self, folder: &Path, action: Action) -> Result<Done, Failure> {
			smol::block_on(self.open_jj(folder).apply(action))
		}

		/// how many versions the change with these letters has
		fn jj_versions(&self, folder: &Path, letters: &str) -> usize {
			let commits = smol::block_on(self.open_jj(folder).history(0, 1000)).expect("a history");
			commits.iter().filter(|commit| commit.change() == Some(letters)).count()
		}
	}

	#[test]
	fn apply_test_save_at_the_same_time_makes_nothing_divergent() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("both");
		for round in 0..30 {
			fs::write(folder.join("edit"), round.to_string()).expect("a file");
			thread::scope(|threads| {
				let saves = threads.spawn(|| smol::block_on(sandbox.open_jj(&folder).reading(false)).saved);
				assert_eq!(sandbox.jj_apply(&folder, Action::New(Target::Current)), Ok(Done::Quietly));
				let saved = saves.join().expect("an end");
				assert!(matches!(saved, Ok(_) | Err(HeldBack::Busy)), "{saved:?}");
			});
		}
		let commits = smol::block_on(sandbox.open_jj(&folder).history(0, 1000)).expect("a history");
		let divergent = commits.iter().filter(|commit| commit.revision.as_ref().is_some_and(|known| known.is_divergent()));
		assert_eq!(divergent.count(), 0);
		// each round has its change, beside the one that is current and the first one of all
		assert_eq!(commits.len(), 32);
	}

	#[test]
	fn apply_test_waits_until_nothing_else_of_the_app_is_at_work() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("turn");
		let at_work = smol::block_on(sandbox.open_jj(&folder).git.alone()).expect("nothing else is at work");
		let states = sandbox.jj_states(&folder);
		thread::scope(|threads| {
			let new = threads.spawn(|| sandbox.jj_apply(&folder, Action::New(Target::Current)));
			thread::sleep(Duration::from_secs(1));
			assert!(!new.is_finished());
			assert_eq!(sandbox.jj_states(&folder), states);
			drop(at_work);
			assert_eq!(new.join().expect("an end"), Ok(Done::Quietly));
		});
		assert_eq!(sandbox.jj_states(&folder), states + 1);
	}

	#[test]
	fn apply_test_new_change_lands_on_the_one_it_was_asked_for() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("new");
		for name in ["one", "two"] {
			sandbox.jj_commit(&folder, name);
		}
		fs::write(folder.join("edit"), "1").expect("a file");
		let (one, current) = (sandbox.jj_change(&folder, "subject(one)"), sandbox.jj_change(&folder, "@"));
		assert_eq!(sandbox.jj_apply(&folder, Action::New(Target::Change(one.clone()))), Ok(Done::Quietly));
		assert_eq!(sandbox.jj_change(&folder, "@-"), one);
		assert!(!folder.join("edit").exists() && !folder.join("two.txt").exists());
		// what was on the disk is in the change that it was made in
		assert_eq!(sandbox.jj_apply(&folder, Action::New(Target::Change(current.clone()))), Ok(Done::Quietly));
		assert_eq!(sandbox.jj_change(&folder, "@-"), current);
		assert_eq!(fs::read_to_string(folder.join("edit")).expect("a file"), "1");
		let current = sandbox.jj_change(&folder, "@");
		assert_eq!(sandbox.jj_apply(&folder, Action::New(Target::Current)), Ok(Done::Quietly));
		assert_eq!(sandbox.jj_change(&folder, "@-"), current);
	}

	#[test]
	fn apply_test_edit_of_a_change_that_a_save_wrote_anew_still_finds_it() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("anew");
		for name in ["one", "two"] {
			sandbox.jj_commit(&folder, name);
		}
		sandbox.jj(&folder, &["edit", "subject(one)"]);
		let id = || sandbox.jj_id(&folder, "subject(two)");
		let (two, before) = (sandbox.jj_change(&folder, "subject(two)"), id());
		// the save takes this into the current change, and writes everything on top of it anew
		fs::write(folder.join("edit"), "1").expect("a file");
		assert_eq!(sandbox.jj_apply(&folder, Action::Edit(Target::Change(two.clone()))), Ok(Done::Quietly));
		assert_ne!(id(), before);
		assert_eq!(sandbox.jj_change(&folder, "@"), two);
		assert!(folder.join("edit").exists() && folder.join("two.txt").exists());
	}

	#[test]
	fn apply_test_divergent_change_with_an_unsaved_edit_is_refused_instead_of_brought_back() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("divergent");
		sandbox.jj_divergent(&folder);
		let (letters, version) = (sandbox.jj_change(&folder, "@"), sandbox.jj_id(&folder, "@"));
		assert_eq!(sandbox.jj_versions(&folder, &letters), 2);
		fs::write(folder.join("edit"), "1").expect("a file");
		// the save wrote this version anew, and the letters stand for both of them
		for target in [Target::Commit(version), Target::Change(letters.clone())] {
			for action in [Action::New(target.clone()), Action::Edit(target.clone())] {
				let words = format!("{action:?}");
				assert_eq!(sandbox.jj_apply(&folder, action), Err(Failure::RewrittenSince), "{words}");
			}
		}
		assert_eq!(sandbox.jj_versions(&folder, &letters), 2);
		assert_eq!(fs::read_to_string(folder.join("edit")).expect("a file"), "1");
		// the version as it is now is one that can be named
		let version = sandbox.jj_id(&folder, "@");
		assert_eq!(sandbox.jj_apply(&folder, Action::New(Target::Commit(version.clone()))), Ok(Done::Quietly));
		assert_eq!(sandbox.jj_id(&folder, "@-"), version);
	}

	#[test]
	fn apply_test_immutable_change_is_refused_in_the_words_of_jj() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.jj_clone();
		let (trunk, current) = (sandbox.jj_change(&folder, "trunk()"), sandbox.jj_id(&folder, "@"));
		let refused = sandbox.jj_apply(&folder, Action::Edit(Target::Change(trunk.clone()))).expect_err("it is locked");
		assert!(refused.is_from_tool(), "{refused:?}");
		assert!(refused.to_string().contains("is immutable"), "{refused}");
		assert_eq!(sandbox.jj_id(&folder, "@"), current);
		// one on top of it is what jj offers instead
		assert_eq!(sandbox.jj_apply(&folder, Action::New(Target::Change(trunk.clone()))), Ok(Done::Quietly));
		assert_eq!(sandbox.jj_change(&folder, "@-"), trunk);
	}

	#[test]
	fn apply_test_nothing_runs_while_another_jj_waits_in_an_editor() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("waits");
		sandbox.jj_commit(&folder, "one");
		let one = sandbox.jj_change(&folder, "@-");
		let mut terminal = sandbox.jj_in_terminal(&folder);
		let states = sandbox.jj_states(&folder);
		for action in [Action::New(Target::Current), Action::Edit(Target::Change(one.clone()))] {
			let refused = sandbox.jj_apply(&folder, action);
			let Err(Failure::HeldBack(reason)) = refused else { panic!("it ran: {refused:?}") };
			assert!(matches!(*reason, HeldBack::OtherJj(_)), "{reason:?}");
		}
		assert_eq!(sandbox.jj_states(&folder), states);
		fs::write(sandbox.root().join("may end"), "").expect("a file");
		assert!(terminal.wait().expect("an end").success());
		assert_eq!(sandbox.jj_apply(&folder, Action::Edit(Target::Change(one))), Ok(Done::Quietly));
	}

	#[test]
	fn apply_test_stale_working_copy_stops_it_like_a_save() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("first");
		sandbox.jj(&folder, &["workspace", "add", "../second"]);
		let second = sandbox.root().join("second");
		fs::write(second.join("edit"), "1").expect("a file");
		sandbox.jj(&second, &["status"]);
		sandbox.jj(&folder, &["abandon", "second@"]);
		let refused = sandbox.jj_apply(&second, Action::New(Target::Current)).expect_err("it is stale");
		assert_eq!(refused, Failure::from(HeldBack::Stale));
		assert_eq!(refused.to_string(), HeldBack::Stale.to_string());
	}

	impl Sandbox {
		/// what the undo button names, after the save that every refresh makes
		fn jj_step(&self, folder: &Path) -> Step {
			smol::block_on(self.open_jj(folder).reading(false)).undoable.step.expect("something to take back")
		}
	}

	#[test]
	fn apply_test_edit_since_the_look_undoes_nothing_and_is_saved() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("looked");
		sandbox.jj_commit(&folder, "one");
		let (looked, current) = (sandbox.jj_step(&folder), sandbox.jj_change(&folder, "@"));
		fs::write(folder.join("edit"), "1").expect("a file");
		let states = sandbox.jj_states(&folder);
		assert_eq!(sandbox.jj_apply(&folder, Action::Undo(looked.clone())), Err(Failure::NotTheLastAction));
		assert_eq!((sandbox.jj_states(&folder), sandbox.jj_change(&folder, "@")), (states + 1, current));
		assert_eq!(fs::read_to_string(folder.join("edit")).expect("a file"), "1");
		// what goes now is the edit, and the commit only with the next one
		let step = sandbox.jj_step(&folder);
		assert_eq!(step.title, "File edits");
		assert!(matches!(sandbox.jj_apply(&folder, Action::Undo(step)), Ok(Done::SteppedBack(_))));
		assert!(!folder.join("edit").exists() && folder.join("one.txt").exists());
		assert_eq!(sandbox.jj_step(&folder).title, looked.title);
	}

	#[test]
	fn apply_test_undo_of_250_saves_is_one_operation() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("saves");
		sandbox.jj_commit(&folder, "one");
		for round in 0..250 {
			fs::write(folder.join("edit"), round.to_string()).expect("a file");
			sandbox.jj(&folder, &["util", "snapshot"]);
		}
		let (step, states) = (sandbox.jj_step(&folder), sandbox.jj_states(&folder));
		assert_eq!(step.title, "File edits");
		assert!(matches!(sandbox.jj_apply(&folder, Action::Undo(step)), Ok(Done::SteppedBack(_))));
		assert!(!folder.join("edit").exists() && folder.join("one.txt").exists());
		assert_eq!(sandbox.jj_states(&folder), states + 1);
	}

	#[test]
	fn apply_test_card_of_an_undo_brings_the_files_back() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("card");
		sandbox.jj_commit(&folder, "one");
		fs::write(folder.join("edit"), "1").expect("a file");
		let step = sandbox.jj_step(&folder);
		let Ok(Done::SteppedBack(back)) = sandbox.jj_apply(&folder, Action::Undo(step)) else { panic!("not undone") };
		assert!(!folder.join("edit").exists());
		let Ok(Done::SteppedForward(again)) = sandbox.jj_apply(&folder, Action::Redo(back.clone())) else {
			panic!("not redone")
		};
		assert_eq!(fs::read_to_string(folder.join("edit")).expect("a file"), "1");
		// the button names the edit again, and the card takes the same one back
		assert_eq!(sandbox.jj_step(&folder).title, "File edits");
		assert!(matches!(sandbox.jj_apply(&folder, Action::Undo(again)), Ok(Done::SteppedBack(_))));
		assert!(!folder.join("edit").exists());
		// a card that was overtaken does nothing
		assert_eq!(sandbox.jj_apply(&folder, Action::Redo(back)), Err(Failure::NotTheLastAction));
	}

	#[test]
	fn apply_test_undo_gets_past_a_remote_that_stays_in_the_config_of_git() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("remote");
		sandbox.jj_commit(&folder, "one");
		sandbox.jj(&folder, &["git", "remote", "add", "origin", "../nowhere"]);
		let mut said = Vec::new();
		while let Some(step) = smol::block_on(sandbox.open_jj(&folder).reading(false)).undoable.step {
			assert!(said.len() < 10, "it goes round in circles: {said:?}");
			said.push(sandbox.jj_apply(&folder, Action::Undo(step)).expect("undone").to_string());
		}
		let remote = "Undone in jj: Add git remote origin. The remotes in Git's config are still the same";
		assert_eq!(said[..2], [remote, "Undone: Import git refs"]);
		assert!(said[2].starts_with("Undone: Commit "), "{said:?}");
		assert_eq!(said[3..], ["Undone: File edits"]);
		assert!(!folder.join("one.txt").exists());
	}

	#[test]
	fn apply_test_file_written_while_an_undo_runs_comes_back_with_its_card() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("late");
		sandbox.jj_commit(&folder, "one");
		fs::write(folder.join("edit"), "1").expect("a file");
		let step = sandbox.jj_step(&folder);
		let (jj, late) = (sandbox.runner().jj(), folder.join("late"));
		let script =
			format!("case \"$*\" in *restore*) echo 1 > '{}' ;; esac\nexec '{}' \"$@\"", late.display(), jj.display());
		sandbox.runner().use_jj(sandbox.program_at("program/jj", &script));
		let done = sandbox.jj_apply(&folder, Action::Undo(step));
		sandbox.runner().use_jj(jj);
		let Ok(Done::SteppedBack(back)) = done else { panic!("not undone: {done:?}") };
		assert!(!late.exists() && !folder.join("edit").exists());
		assert!(matches!(sandbox.jj_apply(&folder, Action::Redo(back)), Ok(Done::SteppedForward(_))));
		assert!(late.exists() && folder.join("edit").exists());
	}

	#[test]
	fn apply_test_undo_of_a_push_says_that_the_remote_keeps_it() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.jj_clone();
		fs::write(folder.join("edit"), "1").expect("a file");
		sandbox.jj(&folder, &["commit", "--message=pushed"]);
		sandbox.jj(&folder, &["bookmark", "set", "main", "--revision=@-"]);
		sandbox.jj(&folder, &["git", "push", "--bookmark=main"]);
		let pushed = sandbox.jj_id(&folder, "main@origin");
		let done = sandbox.jj_apply(&folder, Action::Undo(sandbox.jj_step(&folder))).expect("undone");
		assert_eq!(done.to_string(), "Undone in jj: Push bookmark main to git remote origin. The remote still has it");
		assert_ne!(sandbox.jj_id(&folder, "main@origin"), pushed);
		// the bookmark was moved before that, which is a step of its own
		assert_eq!(sandbox.jj_id(&folder, "main"), pushed);
	}
}
