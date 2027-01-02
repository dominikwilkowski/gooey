use {
	super::{Operation, Repository, Target},
	crate::{
		command::{Effect, Invocation},
		vcs::{Commit, Done, Failure, Field, FileDiff, Unreadable},
	},
	std::{
		ffi::{OsStr, OsString},
		fs::File,
		os::unix::ffi::OsStrExt,
		path::Path,
		sync::Arc,
	},
};

/// one version of a change, as the evolution log has it
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Evolved {
	pub commit: String,
	/// the letters of its change, which are others for what was squashed or split
	pub change: String,
	/// when it came to be, in seconds since 1970
	pub when: i64,
	/// what was done then, in the words of jj
	pub what: String,
	pub subject: OsString,
	/// how many files it changed since the version before, with the names of the first ones
	pub count: usize,
	pub files: Vec<OsString>,
	pub is_immutable: bool,
}

impl Evolved {
	const TEMPLATE: [&'static str; 9] = [
		"self.commit().commit_id()",
		"self.commit().change_id()",
		"self.operation().time().end().format(\"%s\")",
		"if(self.operation().snapshot(), \"+\")",
		"self.operation().description().first_line()",
		"self.commit().description().first_line()",
		"self.inter_diff().files().len()",
		// no path has two slashes in a row
		"self.inter_diff().files().take(5).map(|file| file.path()).join(\"//\")",
		"if(self.commit().immutable(), \"+\")",
	];

	fn parse(fields: &[&[u8]]) -> Option<Self> {
		let [commit, change, when, is_save, what, subject, count, files, is_immutable] = fields else {
			return None;
		};
		let mut names = Vec::new();
		let mut rest = *files;
		while !rest.is_empty() {
			let (name, after) = Field::split_once(rest, b"//").unwrap_or((rest, b""));
			names.push(OsStr::from_bytes(name).to_owned());
			rest = after;
		}
		Some(Self {
			commit: Field::hash(commit)?,
			change: String::from_utf8(change.to_vec()).ok()?,
			when: Field::number(when)?.try_into().ok()?,
			what: Operation::in_words(!is_save.is_empty(), &String::from_utf8_lossy(what)),
			subject: OsStr::from_bytes(subject).to_owned(),
			count: Field::number(count)?,
			files: names,
			is_immutable: !is_immutable.is_empty(),
		})
	}
}

impl Repository {
	fn evolution_log(folder: &Path, target: &Target, limit: usize, template: String) -> Invocation {
		Invocation::jj(
			Effect::Reads,
			folder,
			// as for what shows of a commit
			&["evolog", "--no-graph", "--config=ui.log-word-wrap=false", "--config=diff.git.show-path-prefix=true"],
		)
		.option("--revisions", target.revset())
		.option("--limit", limit.to_string())
		.option("--template", template)
	}

	/// the versions that a change had so far, the newest first
	pub async fn evolution(&self, target: &Target) -> Result<Vec<Evolved>, Failure> {
		let template = format!("{} ++ \"\\0\"", Self::template(&Evolved::TEMPLATE));
		let listed = self.ask(|folder| Self::evolution_log(folder, target, Self::LISTED, template)).await?;
		let versions = Self::fields(&listed, Evolved::TEMPLATE.len()).map(|fields| Evolved::parse(&fields));
		versions.collect::<Option<_>>().ok_or(Failure::Unreadable(Unreadable::Log))
	}

	/// what one version changed since the one before, without what a rebase brought
	pub async fn evolved(&self, commit: &OsStr) -> Result<Vec<FileDiff>, Failure> {
		let commit = Field::hash(commit.as_bytes()).ok_or(Failure::NoSuchCommit)?;
		let template = Self::changed_template("self.inter_diff()");
		let shown = self.ask(|folder| Self::evolution_log(folder, &Target::Commit(commit), 1, template)).await?;
		Self::parse_changed(&shown)
	}

	/// gives a change the files that one of its versions had, and nothing of what was below that version
	/// jj can only take over whole files, so that the version is put on the parents of the change first
	pub(super) async fn restore_version(
		&self,
		target: &Target,
		version: &str,
		alone: &Arc<File>,
	) -> Result<Done, Failure> {
		self.check_that_it_is_one(target).await?;
		let (before, was) = (self.latest_operation().await?, self.ask_about(target, "commit_id").await?);
		let was = String::from_utf8_lossy(&was).into_owned();
		self.put_version_back(target, &was, version, alone).await?;
		if !self.is_nowhere(format!("commit_id({was}) & ::visible_heads()")).await? {
			return Ok(Done::NothingChanged);
		}
		let title = format!("Restore a version of {}", target.short());
		self.steps_since(before, None, title, String::new()).await
	}

	async fn put_version_back(
		&self,
		target: &Target,
		was: &str,
		version: &str,
		alone: &Arc<File>,
	) -> Result<(), Failure> {
		let version = Self::revset(Some(OsStr::new(version)))?;
		let jj = |command: &'static str| Invocation::jj(Effect::Writes, self.folder(), &[command]);
		let onto = format!("parents({})", target.revset());
		self.run_quietly(jj("duplicate").option("--onto", onto).operand(version)?, alone).await?;
		// jj also makes a new current change where that one came to be immutable
		let new = self.changes("all() ~ at_operation(@-, all()) ~ @", 2).await?;
		let [Commit { hash: copy, .. }] = &new[..] else {
			return Err(Failure::RewrittenSince);
		};
		let copy = format!("commit_id({copy})");
		let restore = jj("restore").option("--from", &copy).option("--into", Self::as_seen(was));
		let restored = self.run_as_seen(restore, &[was], alone).await;
		// the copy is of no use to anybody, also where nothing was taken from it
		let abandon = Invocation::jj(Effect::Writes, self.folder(), &["abandon", "--ignore-immutable"]);
		let abandoned = self.run_quietly(abandon.operand(copy)?, alone).await;
		restored.and(abandoned.map(drop))
	}
}

#[cfg(test)]
mod tests {
	use {
		crate::{
			command::{Effect, Invocation},
			jj::{Action, Repository, Target},
			sandbox::Sandbox,
			vcs::{Body, Done, Failure, LineKind},
		},
		std::{ffi::OsStr, fs, path::PathBuf, sync::Arc},
	};

	impl Sandbox {
		/// a change that was described, edited twice and rebased onto another line of work since
		pub fn jj_evolved(&self, name: &str) -> (PathBuf, Target) {
			let folder = self.jj_repository(name);
			self.jj_commit(&folder, "base");
			self.jj_commit(&folder, "beside");
			self.jj(&folder, &["new", "subject(base)", "--message=mine"]);
			for content in ["one\n", "two\n"] {
				fs::write(folder.join("mine \"1\""), content).expect("written");
				self.jj(&folder, &["status"]);
			}
			self.jj(&folder, &["rebase", "--revisions=@", "--onto=subject(beside)"]);
			let change = Target::Change(self.jj_change(&folder, "@"));
			(folder, change)
		}
	}

	#[test]
	fn evolution_test_every_version_with_what_it_changed() {
		let sandbox = Sandbox::new();
		let (folder, change) = sandbox.jj_evolved("versions");
		let repository = sandbox.open_jj(&folder);
		let versions = smol::block_on(repository.evolution(&change)).expect("versions");
		let whats = versions.iter().map(|version| version.what.split(' ').next().expect("a word")).collect::<Vec<_>>();
		assert_eq!(whats, ["Rebase", "File", "File", "New"]);
		assert!(versions.iter().all(|version| Target::Change(version.change.clone()) == change && version.when > 0));
		let files = versions.iter().map(|version| (version.count, &version.files[..])).collect::<Vec<_>>();
		let mine = ["mine \"1\""].map(Into::into);
		assert_eq!(files, [(0, &[][..]), (1, &mine[..]), (1, &mine[..]), (0, &[][..])]);
		let changes = smol::block_on(repository.evolved(OsStr::new(&versions[1].commit))).expect("changes");
		let Body::Text(hunks) = &changes[0].body else { panic!("{changes:?}") };
		let lines = hunks[0].lines.iter().map(|line| (line.kind, &line.content[..])).collect::<Vec<_>>();
		assert_eq!(lines, [(LineKind::Removed, &b"one"[..]), (LineKind::Added, b"two")]);
		assert_eq!(smol::block_on(repository.evolved(OsStr::new(&versions[0].commit))), Ok(Vec::new()));
	}

	#[test]
	fn restore_version_test_brings_back_only_the_files_of_the_change_and_one_step_takes_it_back() {
		let sandbox = Sandbox::new();
		let (folder, change) = sandbox.jj_evolved("back");
		let versions = smol::block_on(sandbox.open_jj(&folder).evolution(&change)).expect("versions");
		let restore = |version: usize| Action::RestoreVersion {
			target: change.clone(),
			version: versions[version].commit.clone(),
			when: String::from("noon"),
		};
		let now = sandbox.jj_id(&folder, "@");
		sandbox.jj(&folder, &["describe", "--message=other words"]);
		fs::write(folder.join("unsaved"), "1").expect("written");
		let done = sandbox.jj_apply(&folder, restore(2)).expect("restored");
		let Done::Made { back, .. } = done else { panic!("{done:?}") };
		assert_eq!(fs::read_to_string(folder.join("mine \"1\"")).expect("the file"), "one\n");
		// what came with the rebase stays, and so do the words
		assert!(folder.join("beside.txt").exists() && !folder.join("unsaved").exists());
		assert_eq!(sandbox.jj_id(&folder, "@ & subject(\"other words\")").len(), 40);
		assert_eq!(sandbox.jj_id(&folder, "children(subject(beside))"), sandbox.jj_id(&folder, "@"));
		assert_eq!(sandbox.jj_apply(&folder, restore(2)), Ok(Done::NothingChanged));
		sandbox.jj_apply(&folder, restore(1)).expect("restored");
		assert_ne!(sandbox.jj_id(&folder, "@"), now);
		assert!(matches!(sandbox.jj_apply(&folder, Action::Undo(back)), Err(Failure::NotTheLastAction)));
		let last = sandbox.jj_step(&folder);
		sandbox.jj_apply(&folder, Action::Undo(last)).expect("undone");
	}

	#[test]
	fn run_as_seen_test_jj_refuses_a_change_that_an_editor_saved_into_since() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("saved");
		fs::write(folder.join("file"), "1\n").expect("written");
		let (repository, seen) = (sandbox.open_jj(&folder), sandbox.jj_id(&folder, "@"));
		fs::write(folder.join("file"), "1\nmy work\n").expect("written");
		let restore = Invocation::jj(Effect::Writes, &folder, &["restore"]).option("--into", Repository::as_seen(&seen));
		let alone = Arc::new(smol::block_on(repository.git.alone()).expect("alone"));
		let refused = smol::block_on(repository.run_as_seen(restore, &[&seen], &alone));
		assert_eq!(refused, Err(Failure::RewrittenSince));
		assert_eq!(fs::read_to_string(folder.join("file")).expect("there"), "1\nmy work\n");
	}

	#[test]
	fn restore_version_test_refusal_leaves_no_copy_behind() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.jj_evolved("refused");
		let base = Target::Change(sandbox.jj_change(&folder, "subject(base)"));
		sandbox.jj(&folder, &["tag", "set", "v1", "--revision=subject(beside)"]);
		let version = sandbox.jj_id(&folder, "@");
		let restore = Action::RestoreVersion { target: base, version, when: String::from("noon") };
		let refused = sandbox.jj_apply(&folder, restore);
		assert!(matches!(refused, Err(Failure::Refused(_))), "{refused:?}");
		assert_eq!(sandbox.jj_id(&folder, "subject(mine)"), sandbox.jj_id(&folder, "@"));
	}

	#[test]
	fn restore_version_test_one_of_two_versions_of_a_change_says_what_it_did() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("torn");
		for content in ["1", "2"] {
			fs::write(folder.join("file"), content).expect("written");
			sandbox.jj(&folder, &["status"]);
		}
		sandbox.jj_divergent(&folder);
		let target = Target::Commit(sandbox.jj_id(&folder, "@"));
		let versions = smol::block_on(sandbox.open_jj(&folder).evolution(&target)).expect("versions");
		let has_one = |commit: &str| sandbox.jj_file(&folder, &format!("commit_id({commit})"), "file") == Some(vec![b'1']);
		let version = versions.iter().find(|version| has_one(&version.commit)).expect("the first").commit.clone();
		let restore = Action::RestoreVersion { target, version, when: String::from("noon") };
		let done = sandbox.jj_apply(&folder, restore).expect("restored");
		assert_eq!(fs::read(folder.join("file")).expect("a file"), b"1");
		sandbox.jj_apply(&folder, Action::Undo(done.back())).expect("undone");
		assert_eq!(fs::read(folder.join("file")).expect("a file"), b"2");
	}

	#[test]
	fn restore_version_test_refusal_leaves_no_copy_where_everything_is_immutable() {
		let sandbox = Sandbox::new();
		let (folder, change) = sandbox.jj_evolved("fixed");
		let versions = smol::block_on(sandbox.open_jj(&folder).evolution(&change)).expect("versions");
		sandbox.jj(&folder, &["new", "--message=above"]);
		sandbox.jj(&folder, &["config", "set", "--repo", "revset-aliases.'immutable_heads()'", "all()"]);
		let count = || smol::block_on(sandbox.open_jj(&folder).changes("subject(mine)", 9)).expect("changes").len();
		let before = count();
		let version = versions[2].commit.clone();
		let refused = sandbox.jj_apply(&folder, Action::RestoreVersion { target: change, version, when: "noon".into() });
		assert!(refused.as_ref().is_err_and(|failure| failure.to_string().contains("immutable")), "{refused:?}");
		assert_eq!((count(), before), (1, 1));
	}

	#[test]
	fn step_test_action_of_several_commands_goes_back_as_one_also_after_a_redo() {
		let sandbox = Sandbox::new();
		let (folder, change) = sandbox.jj_evolved("steps");
		let jj = sandbox.open_jj(&folder);
		let versions = smol::block_on(jj.evolution(&change)).expect("versions");
		let (_stop, stopped) = smol::channel::bounded(1);
		let apply = |action| smol::block_on(jj.apply(action, &stopped)).expect("done");
		let button = || smol::block_on(jj.reading(false)).undoable.step.expect("a step");
		let held = || (fs::read_to_string(folder.join("mine \"1\"")).expect("a file"), sandbox.jj_id(&folder, "@"));
		let (before, first) = (held(), button().title);
		let version = versions[2].commit.clone();
		let card = apply(Action::RestoreVersion { target: change, version, when: String::from("noon") }).back();
		let step = button();
		assert_eq!(step, card);
		let Done::SteppedBack(redo) = apply(Action::Undo(step)) else { panic!("not undone") };
		assert_eq!((held(), button().title), (before.clone(), first));
		apply(Action::Redo(redo));
		assert_ne!(held(), before);
		let step = button();
		assert_eq!(step.title, card.title);
		apply(Action::Undo(step));
		assert_eq!(held(), before);
	}
}
