use {
	super::{
		Applied, Body, Done, Field, FileDiff, GitError, Hunk, IndexEntry, IndexPath, LineId, Repository, Side, StagedPath,
		Take, Warnings,
	},
	crate::{
		command::{Effect, Invocation},
		undo::{Kind, State},
	},
	std::{
		collections::BTreeSet,
		ffi::OsStr,
		os::unix::ffi::OsStrExt,
		path::{Path, PathBuf},
	},
};

/// whether git ends the message of a commit with the line that signs it off in my name
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SignOff {
	No,
	Yes,
}

impl SignOff {
	/// what `git commit` is given for it
	fn options(self) -> &'static [&'static str] {
		match self {
			Self::No => &[],
			Self::Yes => &["--signoff"],
		}
	}
}

/// whether git runs the hooks that can turn a commit or a push down
/// they are only left out where i ticked that, which is remembered for each repository, and never by the app itself
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hooks {
	Run,
	Skipped,
}

impl Hooks {
	/// what `git commit` and `git push` are given for it
	pub(super) fn options(self) -> &'static [&'static str] {
		match self {
			Self::Run => &[],
			Self::Skipped => &["--no-verify"],
		}
	}
}

/// whose history an amend of the last commit rewrites, which decides how loud the app asks first
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Rewrite {
	/// no remote branch holds the commit, or no branch is checked out that an amend would move away from it
	Local,
	/// these remote branches hold the commit already
	Shared(Vec<String>),
	/// as above, and it is the history of a main branch: main or the branch that a remote starts from
	Main(Vec<String>),
}

/// the commit that an amend replaces
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LastCommit {
	pub hash: String,
	/// the whole message, where bytes that are no text show as the sign for them
	pub message: String,
	pub rewrite: Rewrite,
}

impl Repository {
	/// puts whole files into the index as they are in the working tree, deletions included
	pub(super) async fn stage(&self, paths: &[impl AsRef<Path>]) -> Result<(), GitError> {
		self.change_files("Stage", &Self::STAGE, paths, async { Ok(()) }).await
	}

	/// stages the whole of a file that git doesn't track, exactly as it was shown, or nothing at all
	pub(super) async fn stage_untracked(&self, path: &Path, shown: &FileDiff) -> Result<(), GitError> {
		let unchanged = self.still_untracked(path, shown);
		self.change_files("Stage", &Self::STAGE, &[path], unchanged).await
	}

	/// without the word for a sparse checkout git leaves a changed file out that is outside of it, and says nothing
	pub(super) const STAGE: [&'static str; 4] = ["add", "--sparse", "--pathspec-from-file=-", "--pathspec-file-nul"];

	/// puts the index entries of whole files back to what the last commit holds
	pub(super) async fn unstage(&self, paths: &[impl AsRef<Path>]) -> Result<(), GitError> {
		let options = ["reset", "--quiet", "--pathspec-from-file=-", "--pathspec-file-nul"];
		self.change_files("Unstage", &options, paths, async { Ok(()) }).await
	}

	/// runs a command that takes whole files into or out of the index, unless what was shown of them is out of date
	async fn change_files(
		&self,
		verb: &str,
		options: &[&'static str],
		paths: &[impl AsRef<Path>],
		unchanged: impl Future<Output = Result<(), GitError>>,
	) -> Result<(), GitError> {
		// git takes no paths at all for every path there is, which nobody asked for
		if paths.is_empty() {
			return Ok(());
		}
		let title = match paths {
			[path] => format!("{verb} {}", path.as_ref().display()),
			paths => format!("{verb} {} files", paths.len()),
		};
		let paths = paths.iter().map(|path| path.as_ref().as_os_str().as_bytes());
		// the paths go in through the back door, because the command line has no room for those of a large folder
		let command = Invocation::git(Effect::Writes, &self.folder, options);
		let command = command.input(paths.collect::<Vec<_>>().join(&0));
		let before = self.staged().await?;
		let change = async {
			// git reads the file when it runs, so a file that was shown is looked at once more right before
			unchanged.await?;
			self.succeed(command).await
		};
		self.change(Kind::Staged, title, before, change).await.map(drop)
	}

	/// stages only the picked lines of an unstaged diff, exactly as the diff showed them, or nothing at all
	pub(super) async fn stage_lines(&self, diff: &FileDiff, picked: &BTreeSet<LineId>) -> Result<Done, GitError> {
		let (path, hunks) = Self::lines_of(diff)?;
		self.still_shows(Side::Unstaged, diff).await?;
		let blobs = diff.blobs.as_ref().ok_or(GitError::OnlyAsAWhole)?;
		if Self::picks_everything(hunks, picked) {
			let title = format!("Stage {}", path.display());
			return match blobs.new {
				// the file as it is when git reads it, which must still be what the diff shows
				Some(_) => self
					.change_files("Stage", &Self::STAGE, &[path], self.still_shows(Side::Unstaged, diff))
					.await
					.map(|()| Done::Quietly),
				// exactly this entry leaves the index, where git would also add what a folder of the same name holds
				None => self.write_entry(title, path, None).await.map(|()| Done::Quietly),
			};
		}
		// lines of a file that git doesn't know yet, of a link or of a submodule have no index content to go into
		let (Some(old), Some(mode)) = (&blobs.old, diff.mode(Side::Unstaged)) else {
			return Err(GitError::OnlyAsAWhole);
		};
		if mode == IndexEntry::LINK || mode == IndexEntry::SUBMODULE {
			return Err(GitError::OnlyAsAWhole);
		}
		let applied = Applied::new(hunks, &self.blob(old).await?, picked, Take::Picked)?;
		let blob = self.store(&applied.content).await?;
		let title = format!("Stage lines in {}", path.display());
		self.write_entry(title, path, Some(IndexEntry { mode, blob, stage: 0 })).await?;
		Ok(if applied.widened { Done::Widened } else { Done::Quietly })
	}

	/// takes only the picked lines of a staged diff out of the index again
	pub(super) async fn unstage_lines(&self, diff: &FileDiff, picked: &BTreeSet<LineId>) -> Result<(), GitError> {
		let (path, hunks) = Self::lines_of(diff)?;
		self.still_shows(Side::Staged, diff).await?;
		// a file that left the index can't come back on its own, with some of its lines or with all of them, where
		// something else is staged in its place: under its name, below it or where one of its folders was
		if diff.new_path.is_none() {
			let index = self.staged().await?;
			let taken = index.staged().iter();
			let taken = taken.filter(|other| !other.entries.is_empty());
			let taken = taken.map(|other| &other.path[..]).collect::<BTreeSet<_>>();
			if Self::is_in_the_way(path.as_os_str().as_bytes(), &taken) {
				return Err(GitError::OnlyAsAWhole);
			}
		}
		let blobs = diff.blobs.as_ref().ok_or(GitError::OnlyAsAWhole)?;
		if Self::picks_everything(hunks, picked) {
			return self.unstage(&diff.staged_names()).await;
		}
		let mode = diff.mode(Side::Staged).ok_or(GitError::OnlyAsAWhole)?;
		if mode == IndexEntry::LINK || mode == IndexEntry::SUBMODULE {
			return Err(GitError::OnlyAsAWhole);
		}
		let content = match &blobs.old {
			Some(old) => self.blob(old).await?,
			None => Vec::new(),
		};
		let applied = Applied::new(hunks, &content, picked, Take::Rest)?;
		let blob = self.store(&applied.content).await?;
		let title = format!("Unstage lines in {}", path.display());
		self.write_entry(title, path, Some(IndexEntry { mode, blob, stage: 0 })).await
	}

	/// the message as git gets it, which leaves every line as it was typed
	/// told to do so, git only refuses a message without a single byte, so one of white space alone becomes that
	fn typed(message: &str) -> Vec<u8> {
		match message.trim_end() {
			"" => Vec::new(),
			text => format!("{text}\n").into_bytes(),
		}
	}

	/// records a commit of what is staged, with the message as it was typed
	pub(super) async fn commit(&self, message: &str, sign_off: SignOff, hooks: Hooks) -> Result<Done, GitError> {
		// no line of the message is a comment, whatever my own settings say about lines that start with a hash
		let options = ["commit", "--cleanup=verbatim", "--file=-"];
		let options = [&options[..], sign_off.options(), hooks.options()].concat();
		let commit = Invocation::git(Effect::Writes, &self.folder, &options);
		// the message arrives as the text it is, whatever a setting says about the encoding of commits
		let commit = commit.setting("i18n.commitEncoding", "UTF-8");
		let commit = self.succeed(commit.input(Self::typed(message)));
		// a commit that ends a merge or a pick can't be taken back by moving the branch, which would forget the
		// other side, so it gets no undo entry of its own
		if self.concludes_something().await? {
			return commit.await.map(|_| Done::Concluded);
		}
		let subject = message.lines().next().unwrap_or_default();
		let title = format!("Commit \u{201c}{subject}\u{201d}");
		let entry = self.change(Kind::Committed, title, self.head().await?, commit).await?;
		Ok(entry.map_or(Done::Concluded, Done::Committed))
	}

	/// replaces the last commit by one with this message and with what is staged on top of what it held
	/// the commit that is replaced is kept for as long as the undo entry lives
	/// `asked` is the last commit as it was when the amend was asked for, and nothing else is replaced
	pub(super) async fn amend(
		&self,
		message: &str,
		sign_off: SignOff,
		hooks: Hooks,
		asked: &LastCommit,
	) -> Result<Done, GitError> {
		// a merge or a pick that waits for its end has no last commit of its own to replace yet
		if self.concludes_something().await? {
			return Err(GitError::OperationInProgress);
		}
		// an amend waits for its turn behind a push or a pull, and a question about it stays open for as long as
		// i like, so by now another commit can be the last one, or a remote can hold the one that was mine alone
		if self.last_commit().await?.as_ref() != Some(asked) {
			return Err(GitError::AmendsAnother);
		}
		let is_edited = message != asked.message;
		// a message that was not edited stays with git, which has its bytes where the app only has them as text
		let (source, typed) = match is_edited {
			true => ("--file=-", Self::typed(message)),
			false => ("--no-edit", Vec::new()),
		};
		let options = ["commit", "--amend", "--cleanup=verbatim", source];
		let options = [&options[..], sign_off.options(), hooks.options()].concat();
		let amend = Invocation::git(Effect::Writes, &self.folder, &options);
		// the message arrives as the text it is, whatever a setting says about the encoding of commits
		let amend = amend.setting("i18n.commitEncoding", "UTF-8");
		let amend = self.succeed(amend.input(typed));
		let subject = message.lines().next().unwrap_or_default();
		let title = format!("Amend \u{201c}{subject}\u{201d}");
		let entry = self.change(Kind::Amended, title, self.head().await?, amend).await?;
		Ok(entry.map_or(Done::Quietly, Done::Amended))
	}

	/// the commit that is checked out, as an amend would replace it: its message, and who else has it already
	/// nothing before the first commit
	pub async fn last_commit(&self) -> Result<Option<LastCommit>, GitError> {
		let State::Head { branch, commit: Some(hash), .. } = self.head().await? else {
			return Ok(None);
		};
		let message = self.details(OsStr::new(&hash)).await?.message;
		Ok(Some(LastCommit {
			rewrite: self.rewrite_of(branch.as_deref(), &hash).await?,
			hash,
			message: String::from_utf8_lossy(&message).into_owned(),
		}))
	}

	/// whose history an amend of a commit rewrites, with the branch that is checked out, named in full
	async fn rewrite_of(&self, branch: Option<&[u8]>, hash: &str) -> Result<Rewrite, GitError> {
		// every remote branch that holds the commit, and behind a zero byte what it points at where it is only
		// the name for the branch that its remote starts from
		let options = ["for-each-ref", "--format=%(refname)%00%(symref)"];
		let holding =
			Invocation::git(Effect::Reads, &self.folder, &options).option("--contains", hash).operand("refs/remotes")?;
		let holding = Self::read(&self.runner, holding, Warnings::SpoilTheAnswer).await?;
		let holding = holding.split(|byte| *byte == b'\n').filter_map(|line| Field::split_once(line, b"\0"));
		let (pointers, theirs) = holding.partition::<Vec<_>, _>(|(_, target)| !target.is_empty());
		let theirs = theirs.iter();
		let theirs = theirs.filter_map(|(name, _)| name.strip_prefix(b"refs/remotes/"));
		let theirs = theirs.collect::<Vec<_>>();
		// with no branch checked out an amend moves nothing that anybody else has a name for
		let Some(branch) = branch.filter(|_| !theirs.is_empty()) else {
			return Ok(Rewrite::Local);
		};
		let remotes = self.remote_names().await?;
		let mappings = self.mappings().await?;
		let on_remotes = theirs.iter().flat_map(|theirs| {
			let remotes = remotes.iter();
			remotes.filter_map(|remote| theirs.strip_prefix(remote.as_bytes())?.strip_prefix(b"/"))
		});
		// the settings of a remote can keep its branches here under another name than its own
		let placed = theirs.iter().flat_map(|theirs| {
			let here = [b"refs/remotes/", *theirs].concat();
			let mappings = mappings.iter();
			mappings.filter_map(move |known| known.place(&here))
		});
		let placed = placed.collect::<Vec<_>>();
		let placed = placed.iter();
		let placed = placed.map(|place| Self::short(place.branch.as_bytes()));
		let branches = on_remotes.chain(placed).chain([Self::short(branch)]);
		let branches = branches.collect::<Vec<_>>();
		let names = theirs.iter();
		let names = names.map(|name| String::from_utf8_lossy(name).into_owned());
		let names = names.collect();
		Ok(match !pointers.is_empty() || self.has_a_main_branch(&branches).await? {
			true => Rewrite::Main(names),
			false => Rewrite::Shared(names),
		})
	}

	/// gives one path exactly this index entry, or none
	async fn write_entry(&self, title: String, path: &Path, entry: Option<IndexEntry>) -> Result<(), GitError> {
		let path = path.as_os_str().as_bytes();
		let before = self.staged().await?;
		// git makes room for an entry by dropping what is staged below its name or in place of one of its folders,
		// and no part of a file is worth losing another file from the index without a word
		let others = before.staged().iter().filter(|other| !other.entries.is_empty() && other.path != path);
		let others = others.map(|other| &other.path[..]).collect::<BTreeSet<_>>();
		if entry.is_some() && Self::is_in_the_way(path, &others) {
			return Err(GitError::OnlyAsAWhole);
		}
		let wanted = [IndexPath { path: path.to_vec(), entries: Vec::from_iter(entry) }];
		self.change(Kind::Staged, title, before, self.write_index(&wanted)).await.map(drop)
	}

	/// makes sure that a diff is still what git says about the file, so that nothing is built on a diff that
	/// the index, the commit or the working file has moved away from
	pub(super) async fn still_shows(&self, side: Side, diff: &FileDiff) -> Result<(), GitError> {
		// asked under every name the diff has, so that git finds a rename or a copy again
		let names = [&diff.old_path, &diff.new_path].into_iter().flatten();
		let names = names.map(PathBuf::as_path).collect::<BTreeSet<_>>();
		let now = self.diff(side, &Vec::from_iter(names)).await?;
		if now.contains(diff) { Ok(()) } else { Err(GitError::ChangedSince) }
	}

	/// makes sure that git still doesn't track a file and that the file still holds what was shown of it
	async fn still_untracked(&self, path: &Path, shown: &FileDiff) -> Result<(), GitError> {
		let tracked = Invocation::git(Effect::Reads, &self.folder, &["ls-files", "-z"]);
		let tracked = Self::read(&self.runner, tracked.paths([path]), Warnings::SpoilTheAnswer).await?;
		// a path also stands for everything in a folder of that name
		let mut tracked = tracked.split(|byte| *byte == 0);
		let is_tracked = tracked.any(|name| name == path.as_os_str().as_bytes());
		if !is_tracked && self.untracked_diff(path).await? == *shown { Ok(()) } else { Err(GitError::ChangedSince) }
	}

	pub(super) async fn blob(&self, hash: &str) -> Result<Vec<u8>, GitError> {
		let show = Invocation::git(Effect::Reads, &self.folder, &["cat-file", "blob"]).operand(hash)?;
		Self::read(&self.runner, show, Warnings::SpoilTheAnswer).await
	}

	/// writes content into the object store exactly as it is, without the filters a working file would go through
	pub(super) async fn store(&self, content: &[u8]) -> Result<String, GitError> {
		let options = ["hash-object", "-w", "--no-filters", "--stdin"];
		let write = Invocation::git(Effect::Writes, &self.folder, &options).input(content.to_vec());
		let hash = self.succeed(write).await?.output;
		Ok(String::from_utf8_lossy(hash.trim_ascii_end()).into_owned())
	}

	/// whether a pick or a revert waits, by the name of the mark that git makes for it
	pub(super) async fn waits(&self, pick: &str) -> Result<bool, GitError> {
		// git keeps these two where it keeps its references, which is not always a file
		// asked for by its full name, each is itself and not a branch or a tag that somebody gave its name
		let options = ["rev-parse", "--verify", "--quiet", "--symbolic-full-name"];
		let asked = Invocation::git(Effect::Reads, &self.folder, &options);
		let named = self.optional(asked.operand(pick)?).await?;
		Ok(named.as_deref() == Some(pick.as_bytes()))
	}

	/// whether the next commit ends a merge, a pick, a revert or a step of a rebase
	pub(super) async fn concludes_something(&self) -> Result<bool, GitError> {
		for pick in State::PICKS {
			if self.waits(pick).await? {
				return Ok(true);
			}
		}
		for state in ["MERGE_HEAD", "rebase-merge", "rebase-apply"] {
			if self.has(state)? {
				return Ok(true);
			}
		}
		// a pick that is not committed leaves no other mark of itself than the conflict it stopped in
		Ok(!self.index_paths(&StagedPath::CONFLICTS).await?.is_empty())
	}

	pub(super) fn lines_of(diff: &FileDiff) -> Result<(&Path, &[Hunk]), GitError> {
		let path = diff.new_path.as_ref().or(diff.old_path.as_ref());
		match (path, &diff.body) {
			(Some(path), Body::Text(hunks)) => Ok((path, hunks)),
			_ => Err(GitError::OnlyAsAWhole),
		}
	}

	pub(super) fn picks_everything(hunks: &[Hunk], picked: &BTreeSet<LineId>) -> bool {
		LineId::changes(hunks).all(|(line, _)| picked.contains(&line))
	}
}

impl FileDiff {
	/// the names under which a staged change is in the index: both names of a renamed file, while the source of a
	/// copy is a file of its own and a deleted file only has its old name
	fn staged_names(&self) -> Vec<&Path> {
		let renamed = self.header_lines().any(|line| line.starts_with(b"rename from "));
		let old = self.old_path.as_ref().filter(|_| renamed || self.new_path.is_none());
		old.into_iter().chain(&self.new_path).map(PathBuf::as_path).collect()
	}

	/// the mode that the file's index entry has, as the header of its diff tells it: for an unstaged diff the old
	/// side, for a staged diff the new side, and for a staged deletion the mode the file had before
	pub(super) fn mode(&self, side: Side) -> Option<String> {
		let labels: &[&[u8]] = match side {
			Side::Unstaged => &[b"old mode ", b"deleted file mode "],
			Side::Staged => &[b"new mode ", b"new file mode ", b"deleted file mode "],
		};
		let labeled = self.header_lines().find_map(|line| labels.iter().find_map(|label| line.strip_prefix(*label)));
		// a mode that did not change stands at the end of the line with the two hashes
		let unchanged =
			self.header_lines().find_map(|line| line.strip_prefix(b"index ")?.rsplit(|byte| *byte == b' ').next());
		Field::mode(labeled.or(unchanged)?)
	}

	fn header_lines(&self) -> impl Iterator<Item = &[u8]> {
		self.header.split(|byte| *byte == b'\n')
	}
}

#[cfg(test)]
mod tests {
	use {
		crate::{
			command::{Effect, Invocation},
			git::{
				Action, Change, Done, FileDiff, FileState, GitError, Hooks, LastCommit, MergeCommit, PullFrom, Repository,
				Rewrite, Side, SignOff,
			},
			sandbox::{Random, Sandbox},
			undo::{Journal, Kind, State},
			vcs::LineKind,
		},
		std::{
			collections::BTreeSet,
			ffi::OsString,
			fs,
			os::unix::fs::{PermissionsExt, symlink},
			path::{Path, PathBuf},
			sync::Arc,
		},
	};

	#[test]
	fn stage_test_every_kind_of_change_is_staged_and_undo_puts_the_index_back() {
		let sandbox = Sandbox::new();
		let names = ["modified", "deleted", "mode", "with space", "-dash", "\u{fc}n\u{ef}\ncode", "--", "empty"];
		let files = names.map(|name| (name, &b"before\n"[..]));
		let folder = sandbox.committed("kinds", &files);
		symlink("modified", folder.join("link")).expect("a link");
		sandbox.commit(&folder, "binary", "text for now\n");
		for name in ["modified", "with space", "-dash", "\u{fc}n\u{ef}\ncode", "--", "untracked"] {
			fs::write(folder.join(name), b"after\r\nwithout a line feed").expect("the file is written");
		}
		fs::write(folder.join("empty"), b"").expect("the file is written");
		fs::write(folder.join("binary"), b"\0\x01\xFF").expect("the file is written");
		fs::remove_file(folder.join("deleted")).expect("removed");
		fs::remove_file(folder.join("link")).expect("removed");
		symlink("elsewhere", folder.join("link")).expect("a link");
		Sandbox::make_executable(&folder.join("mode"));
		let repository = sandbox.open(&folder);
		let changed = names.into_iter().chain(["link", "binary", "untracked"]);
		for name in changed {
			let start = sandbox.snapshot(&folder);
			smol::block_on(repository.stage(&[Path::new(name)])).expect("staged");
			let state = Sandbox::state_in(&repository, name);
			assert!(matches!(state, FileState::Changed { staged: Some(_), unstaged: None }), "{name:?}: {state:?}");
			let staged = sandbox.snapshot(&folder);
			assert_eq!(staged.files, start.files, "staging {name:?} touched a working file");
			assert_ne!(staged.index, start.index);
			assert_eq!(sandbox.undoable(&folder), Ok(Some(format!("Stage {name}"))));
			assert_eq!(smol::block_on(repository.undone()), Ok(Some(format!("Stage {name}"))));
			assert_eq!(sandbox.snapshot(&folder), start, "undo of staging {name:?}");
			assert_eq!(sandbox.undoable(&folder), Ok(None));
		}
	}

	#[test]
	fn stage_test_plain_stage_writes_the_same_entry_as_before() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("entry", &[("file", b"1\n")]);
		let head = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		fs::write(folder.join("file"), b"2\n").expect("written");
		smol::block_on(sandbox.open(&folder).stage(&[Path::new("file")])).expect("staged");
		let journal = Journal::new(&folder.join(".git"));
		let id = journal.ids().expect("readable")[0];
		let entry = folder.join(format!(".git/gooey/undo/{id:020}.json"));
		let entry = fs::read_to_string(entry).expect("readable");
		// letter by letter what the version before the picker wrote, so that one can still undo it
		let before = format!("\"before\":{{\"index\":{{\"staged\":[],\"commit\":\"{head}\"}}}}");
		assert!(entry.contains(&before), "{entry}");
		let after = format!("\"commit\":\"{head}\"}}}}");
		assert_eq!(entry.matches(&after).count(), 2, "{entry}");
	}

	#[test]
	fn stage_test_several_files_at_once_are_one_step_to_undo() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("several", &[("a", b"1\n"), ("b", b"1\n"), ("c", b"1\n")]);
		for name in ["a", "b", "c"] {
			fs::write(folder.join(name), b"2\n").expect("the file is written");
		}
		let repository = sandbox.open(&folder);
		let start = sandbox.snapshot(&folder);
		smol::block_on(repository.stage(&[Path::new("a"), Path::new("c")])).expect("staged");
		assert_eq!(sandbox.staged(&folder, "a"), b"2\n");
		assert_eq!(sandbox.staged(&folder, "b"), b"1\n", "a file that was not asked for");
		assert_eq!(sandbox.staged(&folder, "c"), b"2\n");
		assert_eq!(smol::block_on(repository.undone()), Ok(Some(String::from("Stage 2 files"))));
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn unstage_test_every_kind_of_staged_change_leaves_the_index_and_undo_stages_it_again() {
		let sandbox = Sandbox::new();
		let files: [(&str, &[u8]); 3] =
			[("kept", b"1\n"), ("gone", b"1\n"), ("old name", b"long enough to be found again\n")];
		let folder = sandbox.committed("unstage", &files);
		fs::write(folder.join("kept"), b"2\n").expect("the file is written");
		fs::remove_file(folder.join("gone")).expect("removed");
		fs::rename(folder.join("old name"), folder.join("new name")).expect("renamed");
		fs::write(folder.join("brand new"), b"new\n").expect("the file is written");
		sandbox.git(&folder, &["add", "--all"]);
		let repository = sandbox.open(&folder);
		let unstaged: [(&[&str], &str, FileState); 4] = [
			(&["kept"], "kept", FileState::Changed { staged: None, unstaged: Some(Change::Modified) }),
			(&["gone"], "gone", FileState::Changed { staged: None, unstaged: Some(Change::Deleted) }),
			(&["brand new"], "brand new", FileState::Untracked),
			(&["old name", "new name"], "new name", FileState::Untracked),
		];
		for (paths, listed, expected) in unstaged {
			let start = sandbox.snapshot(&folder);
			let paths = paths.iter().map(Path::new).collect::<Vec<_>>();
			smol::block_on(repository.unstage(&paths)).expect("unstaged");
			assert_eq!(Sandbox::state_in(&repository, listed), expected);
			assert_eq!(sandbox.snapshot(&folder).files, start.files, "unstaging touched a working file");
			assert!(smol::block_on(repository.undone()).expect("undone").is_some());
			assert_eq!(sandbox.snapshot(&folder), start, "undo of unstaging {listed:?}");
		}
	}

	#[test]
	fn unstage_test_repository_without_a_commit() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("unborn");
		fs::write(folder.join("first"), b"content\n").expect("the file is written");
		let repository = sandbox.open(&folder);
		smol::block_on(repository.stage(&[Path::new("first")])).expect("staged");
		let staged = sandbox.snapshot(&folder);
		smol::block_on(repository.unstage(&[Path::new("first")])).expect("unstaged");
		assert_eq!(Sandbox::state_in(&repository, "first"), FileState::Untracked);
		assert_eq!(smol::block_on(repository.undone()), Ok(Some(String::from("Unstage first"))));
		assert_eq!(sandbox.snapshot(&folder), staged);
		assert_eq!(smol::block_on(repository.undone()), Ok(Some(String::from("Stage first"))));
		assert_eq!(Sandbox::state_in(&repository, "first"), FileState::Untracked);
	}

	#[test]
	fn stage_lines_test_only_the_picked_lines_reach_the_index_byte_for_byte() {
		let sandbox = Sandbox::new();
		let old = b"one\r\ntwo\r\ncaf\xE9\r\nfour\r\nlast";
		let new = b"one\r\n2\r\ncaf\xE9\r\nextra\r\nfour\r\nlast";
		let folder = sandbox.committed("bytes", &[("file", old)]);
		fs::write(folder.join("file"), new).expect("the file is written");
		let repository = sandbox.open(&folder);
		let start = sandbox.snapshot(&folder);
		let diff = Sandbox::shown(&repository, Side::Unstaged, "file");
		let picked = diff.lines(&[(LineKind::Added, b"extra\r")]);
		assert_eq!(smol::block_on(repository.stage_lines(&diff, &picked)), Ok(Done::Quietly));
		assert_eq!(sandbox.staged(&folder, "file"), b"one\r\ntwo\r\ncaf\xE9\r\nextra\r\nfour\r\nlast");
		assert_eq!(sandbox.snapshot(&folder).files, start.files, "the working file was touched");
		// what is left to stage is exactly the other change
		let rest = Sandbox::shown(&repository, Side::Unstaged, "file");
		let changes = rest.changes();
		assert_eq!(changes, rest.lines(&[(LineKind::Removed, b"two\r"), (LineKind::Added, b"2\r")]));
		assert_eq!(smol::block_on(repository.stage_lines(&rest, &changes)), Ok(Done::Quietly));
		assert_eq!(sandbox.staged(&folder, "file"), new);
		assert_eq!(smol::block_on(repository.undone()), Ok(Some(String::from("Stage file"))));
		assert_eq!(smol::block_on(repository.undone()), Ok(Some(String::from("Stage lines in file"))));
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn stage_lines_test_line_after_a_last_line_without_line_feed_takes_the_line_feed_along() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("unterminated", &[("file", b"a\nb")]);
		fs::write(folder.join("file"), b"a\nb\nc\nd\n").expect("the file is written");
		let repository = sandbox.open(&folder);
		let diff = Sandbox::shown(&repository, Side::Unstaged, "file");
		let picked = diff.lines(&[(LineKind::Added, b"c")]);
		assert_eq!(smol::block_on(repository.stage_lines(&diff, &picked)), Ok(Done::Widened));
		assert_eq!(sandbox.staged(&folder, "file"), b"a\nb\nc\n", "d was not picked and must stay unstaged");
		assert_eq!(fs::read(folder.join("file")).expect("readable"), b"a\nb\nc\nd\n");
	}

	#[test]
	fn stage_lines_test_random_selections_never_lose_or_invent_a_line() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("random", &[("file", b"start\n")]);
		let repository = sandbox.open(&folder);
		let mut random = Random(20261225);
		let content = |random: &mut Random| {
			let lines = (0..random.next() % 9).map(|_| match random.next() % 7 {
				0 => String::from("\n"),
				1 => String::from("same\n"),
				2 => String::from("\tindented\r\n"),
				number => format!("line {number}\n"),
			});
			let mut content = lines.collect::<String>();
			if random.next() % 3 == 0 {
				content.push_str("no line feed");
			}
			content
		};
		for round in 0..30 {
			let (old, new) = (content(&mut random), content(&mut random));
			fs::write(folder.join("file"), &old).expect("the file is written");
			sandbox.git(&folder, &["add", "--all"]);
			sandbox.git(&folder, &["commit", "--quiet", "--allow-empty", "--message=round"]);
			fs::write(folder.join("file"), &new).expect("the file is written");
			let start = sandbox.snapshot(&folder);
			let Some(diff) = smol::block_on(repository.diff(Side::Unstaged, &[Path::new("file")])).expect("a diff").pop()
			else {
				continue;
			};
			let picked = diff.changes().into_iter().filter(|_| random.next() % 2 == 0).collect::<BTreeSet<_>>();
			let case = format!("round {round}: {old:?} to {new:?}, picked {picked:?}");
			smol::block_on(repository.stage_lines(&diff, &picked)).unwrap_or_else(|error| panic!("{case}: {error:?}"));
			assert_eq!(sandbox.snapshot(&folder).files, start.files, "{case}: the working file was touched");
			// nothing is lost when what is left can still be staged, and then the index holds the working file
			if let Some(rest) = smol::block_on(repository.diff(Side::Unstaged, &[Path::new("file")])).expect("a diff").pop() {
				let everything = rest.changes();
				smol::block_on(repository.stage_lines(&rest, &everything)).unwrap_or_else(|error| panic!("{case}: {error:?}"));
			}
			assert_eq!(String::from_utf8_lossy(&sandbox.staged(&folder, "file")), new, "{case}");
			while smol::block_on(repository.undone()).unwrap_or_else(|error| panic!("{case}: {error:?}")).is_some() {}
			assert_eq!(sandbox.snapshot(&folder), start, "{case}: undo");
		}
	}

	#[test]
	fn stage_lines_test_file_or_index_that_changed_after_the_diff_was_made_stages_nothing() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("moving", &[("file", b"one\ntwo\nthree\n")]);
		let repository = sandbox.open(&folder);
		let shown = b"one\n2\nthree\nfour\n";
		let outside_changes: [(&str, &dyn Fn()); 4] = [
			("the working file changed", &|| fs::write(folder.join("file"), b"one\n2\nthree\n4\n").expect("written")),
			("the working file is gone", &|| fs::remove_file(folder.join("file")).expect("removed")),
			("the file became a link", &|| {
				fs::remove_file(folder.join("file")).expect("removed");
				symlink("elsewhere", folder.join("file")).expect("a link");
			}),
			("the index changed", &|| drop(sandbox.git(&folder, &["add", "--all"]))),
		];
		for (case, change) in outside_changes {
			sandbox.git(&folder, &["reset", "--quiet"]);
			fs::remove_file(folder.join("file")).ok();
			fs::write(folder.join("file"), shown).expect("the file is written");
			let diff = Sandbox::shown(&repository, Side::Unstaged, "file");
			change();
			let start = sandbox.snapshot(&folder);
			let some = diff.lines(&[(LineKind::Added, b"2")]);
			let all = diff.changes();
			for picked in [some, all] {
				assert_eq!(smol::block_on(repository.stage_lines(&diff, &picked)), Err(GitError::ChangedSince), "{case}");
				assert_eq!(sandbox.snapshot(&folder), start, "{case}");
			}
			assert_eq!(sandbox.undoable(&folder), Ok(None), "{case}");
		}
	}

	#[test]
	fn stage_lines_test_mode_change_stays_unstaged_when_only_lines_are_picked() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("mode", &[("tool", b"one\ntwo\n")]);
		fs::write(folder.join("tool"), b"1\n2\n").expect("the file is written");
		Sandbox::make_executable(&folder.join("tool"));
		let repository = sandbox.open(&folder);
		let diff = Sandbox::shown(&repository, Side::Unstaged, "tool");
		let picked = diff.lines(&[(LineKind::Removed, b"one"), (LineKind::Added, b"1")]);
		smol::block_on(repository.stage_lines(&diff, &picked)).expect("staged");
		// the line that was not picked stays where it is, and the new line comes where the diff shows it
		assert_eq!(sandbox.staged(&folder, "tool"), b"two\n1\n");
		assert!(sandbox.snapshot(&folder).index.starts_with("100644 "), "the mode was staged with the lines");
	}

	#[test]
	fn stage_lines_test_changes_without_separate_lines_are_refused_and_nothing_is_staged() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("whole", &[("binary", b"\0one"), ("target", b"x\n")]);
		symlink("target", folder.join("link")).expect("a link");
		sandbox.commit(&folder, "untracked later", "x\n");
		fs::write(folder.join("binary"), b"\0two").expect("the file is written");
		fs::remove_file(folder.join("link")).expect("removed");
		symlink("elsewhere", folder.join("link")).expect("a link");
		let repository = sandbox.open(&folder);
		let start = sandbox.snapshot(&folder);
		let binary = Sandbox::shown(&repository, Side::Unstaged, "binary");
		assert_eq!(smol::block_on(repository.stage_lines(&binary, &BTreeSet::new())), Err(GitError::OnlyAsAWhole));
		let link = Sandbox::shown(&repository, Side::Unstaged, "link");
		let half = link.lines(&[(LineKind::Added, b"elsewhere")]);
		assert_eq!(smol::block_on(repository.stage_lines(&link, &half)), Err(GitError::OnlyAsAWhole));
		assert_eq!(
			smol::block_on(repository.stage_lines(&FileDiff::too_large(), &BTreeSet::new())),
			Err(GitError::OnlyAsAWhole)
		);
		assert_eq!(sandbox.snapshot(&folder), start);
		// both lines of a link are the whole link, and that can be staged
		let whole = link.changes();
		assert_eq!(smol::block_on(repository.stage_lines(&link, &whole)), Ok(Done::Quietly));
		assert_eq!(sandbox.staged(&folder, "link"), b"elsewhere");
	}

	#[test]
	fn unstage_lines_test_picked_lines_leave_the_index_and_the_rest_stays_staged() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("back", &[("file", b"one\ntwo\nthree\nfour\n"), ("tool", b"x\ny\n")]);
		Sandbox::make_executable(&folder.join("tool"));
		sandbox.git(&folder, &["add", "--all"]);
		sandbox.git(&folder, &["commit", "--quiet", "--message=executable"]);
		fs::write(folder.join("file"), b"one\n2\nthree\nfour\nfive\n").expect("the file is written");
		fs::write(folder.join("new"), b"a\nb\n").expect("the file is written");
		fs::remove_file(folder.join("tool")).expect("removed");
		sandbox.git(&folder, &["add", "--all"]);
		// the working file moves on, which must make no difference to what leaves the index
		fs::write(folder.join("file"), b"one\n2\nthree\nfour\nfive\nsix\n").expect("the file is written");
		let repository = sandbox.open(&folder);
		let start = sandbox.snapshot(&folder);
		let cases: [(&str, LineKind, &[u8], &[u8]); 3] = [
			("file", LineKind::Added, b"five", b"one\n2\nthree\nfour\n"),
			("new", LineKind::Added, b"b", b"a\n"),
			// taking back the removal of one line brings the file back with that line only
			("tool", LineKind::Removed, b"y", b"y\n"),
		];
		for (name, kind, line, expected) in cases {
			let diff = Sandbox::shown(&repository, Side::Staged, name);
			let picked = diff.lines(&[(kind, line)]);
			assert_eq!(smol::block_on(repository.unstage_lines(&diff, &picked)), Ok(()), "{name}");
			assert_eq!(sandbox.staged(&folder, name), expected, "{name}");
			assert_eq!(sandbox.snapshot(&folder).files, start.files, "a working file was touched");
		}
		let modes = sandbox.snapshot(&folder).index;
		assert!(modes.split('\0').any(|entry| entry.starts_with("100755 ") && entry.ends_with("\ttool")), "{modes:?}");
		for name in ["tool", "new", "file"] {
			assert_eq!(smol::block_on(repository.undone()), Ok(Some(format!("Unstage lines in {name}"))));
		}
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn unstage_lines_test_everything_picked_unstages_the_file_under_both_of_its_names() {
		let sandbox = Sandbox::new();
		let content = b"a file that is long enough\nfor git to find it again\nunder its new name\n";
		let folder = sandbox.committed("renamed", &[("old name", content)]);
		fs::rename(folder.join("old name"), folder.join("new name")).expect("renamed");
		fs::write(folder.join("new name"), [&content[..], b"and one more line\n"].concat()).expect("written");
		sandbox.git(&folder, &["add", "--all"]);
		let repository = sandbox.open(&folder);
		let paths = [Path::new("old name"), Path::new("new name")];
		let mut diffs = smol::block_on(repository.diff(Side::Staged, &paths)).expect("a diff");
		assert_eq!(diffs.len(), 1, "git shows a rename as one file: {diffs:?}");
		let diff = diffs.remove(0);
		let everything = diff.changes();
		assert_eq!(smol::block_on(repository.unstage_lines(&diff, &everything)), Ok(()));
		assert_eq!(Sandbox::state_in(&repository, "new name"), FileState::Untracked);
		let deleted = FileState::Changed { staged: None, unstaged: Some(Change::Deleted) };
		assert_eq!(Sandbox::state_in(&repository, "old name"), deleted);
	}

	#[test]
	fn unstage_lines_test_every_line_of_a_staged_deletion_brings_the_file_back() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("deleted", &[("file", b"one\ntwo\n")]);
		fs::remove_file(folder.join("file")).expect("removed");
		sandbox.git(&folder, &["add", "--all"]);
		let repository = sandbox.open(&folder);
		let diff = Sandbox::shown(&repository, Side::Staged, "file");
		assert_eq!(smol::block_on(repository.unstage_lines(&diff, &diff.changes())), Ok(()));
		let deleted = FileState::Changed { staged: None, unstaged: Some(Change::Deleted) };
		assert_eq!(Sandbox::state_in(&repository, "file"), deleted, "the hunk button did nothing");
	}

	#[test]
	fn stage_lines_test_deletion_whose_name_a_folder_took_stages_nothing_from_inside_the_folder() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("unseen", &[("name", b"one\ntwo\n")]);
		fs::remove_file(folder.join("name")).expect("removed");
		fs::create_dir(folder.join("name")).expect("a folder");
		fs::write(folder.join("name/private"), b"never shown\n").expect("the file is written");
		let repository = sandbox.open(&folder);
		let diff = Sandbox::shown(&repository, Side::Unstaged, "name");
		assert_eq!(diff.new_path, None, "the diff shows the deletion and nothing else");
		assert_eq!(smol::block_on(repository.stage_lines(&diff, &diff.changes())), Ok(Done::Quietly));
		let deleted = FileState::Changed { staged: Some(Change::Deleted), unstaged: None };
		assert_eq!(Sandbox::state_in(&repository, "name"), deleted);
		assert_eq!(Sandbox::state_in(&repository, "name/private"), FileState::Untracked);
		assert_eq!(smol::block_on(repository.undone()), Ok(Some(String::from("Stage name"))));
		assert_eq!(sandbox.snapshot(&folder).index.matches('\0').count(), 1);
	}

	#[test]
	fn unstage_lines_test_copy_goes_back_without_its_source() {
		let sandbox = Sandbox::new();
		let content = b"long enough\nfor git to see\nthat it is the same file\n";
		let folder = sandbox.committed("copied", &[("source", content)]);
		// my own settings can make git look for copies, and then the diff of the copy names its source
		sandbox.git(&folder, &["config", "diff.renames", "copies"]);
		fs::write(folder.join("copy"), [&content[..], b"and one more line\n"].concat()).expect("written");
		fs::write(folder.join("source"), [&content[..], b"changed on its own\n"].concat()).expect("written");
		sandbox.git(&folder, &["add", "--all"]);
		let repository = sandbox.open(&folder);
		let staged = smol::block_on(repository.diff(Side::Staged, &[])).expect("a diff");
		let copy = staged.iter().find(|file| file.new_path.as_deref() == Some(Path::new("copy"))).expect("the copy");
		assert_eq!(smol::block_on(repository.unstage_lines(copy, &copy.changes())), Ok(()));
		assert_eq!(Sandbox::state_in(&repository, "copy"), FileState::Untracked);
		let staged = FileState::Changed { staged: Some(Change::Modified), unstaged: None };
		assert_eq!(Sandbox::state_in(&repository, "source"), staged, "the source lost its own staged change");
	}

	#[test]
	fn unstage_lines_test_index_that_changed_after_the_diff_was_made_is_left_alone() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("staged", &[("file", b"one\ntwo\n")]);
		fs::write(folder.join("file"), b"1\n2\n").expect("the file is written");
		sandbox.git(&folder, &["add", "--all"]);
		let repository = sandbox.open(&folder);
		let diff = Sandbox::shown(&repository, Side::Staged, "file");
		fs::write(folder.join("file"), b"1\n2\n3\n").expect("the file is written");
		sandbox.git(&folder, &["add", "--all"]);
		let start = sandbox.snapshot(&folder);
		for picked in [diff.lines(&[(LineKind::Added, b"2")]), diff.changes()] {
			assert_eq!(smol::block_on(repository.unstage_lines(&diff, &picked)), Err(GitError::ChangedSince));
		}
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn commit_test_undo_moves_the_branch_back_and_keeps_everything_staged() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("commit", &[("file", b"one\n")]);
		fs::write(folder.join("file"), b"two\n").expect("the file is written");
		sandbox.git(&folder, &["add", "--all"]);
		fs::write(folder.join("file"), b"three, not staged\n").expect("the file is written");
		let repository = sandbox.open(&folder);
		let start = sandbox.snapshot(&folder);
		// my own settings may say that a line with a hash is a comment, which no line typed here is
		sandbox.git(&folder, &["config", "commit.cleanup", "strip"]);
		let message = "Subject with \u{201c}quotes\u{201d}\n\n# not a comment\nBody\n";
		assert!(matches!(smol::block_on(repository.commit(message, SignOff::No, Hooks::Run)), Ok(Done::Committed(_))));
		assert_eq!(sandbox.text(&folder, &["log", "-1", "--format=%B"]), message.trim_end());
		assert_eq!(sandbox.text(&folder, &["show", "HEAD:file"]), "two");
		assert_eq!(sandbox.text(&folder, &["rev-list", "--count", "HEAD"]), "2");
		let title = String::from("Commit \u{201c}Subject with \u{201c}quotes\u{201d}\u{201d}");
		assert_eq!(smol::block_on(repository.undone()), Ok(Some(title)));
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn commit_test_every_line_stays_as_typed_and_an_amend_that_changes_no_word_changes_no_byte() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("lines", &[("file", b"one\n")]);
		let written = || {
			let commit = sandbox.git(&folder, &["cat-file", "commit", "HEAD"]).output;
			let commit = String::from_utf8(commit).expect("text");
			let (_, message) = commit.split_once("\n\n").expect("a message");
			String::from(message)
		};
		let message = "Subject\n\n```\none  \n\n\n\ttwo\n# three\n```\n";
		fs::write(folder.join("file"), b"two\n").expect("the file is written");
		sandbox.git(&folder, &["add", "--all"]);
		let done = smol::block_on(sandbox.open(&folder).commit(message, SignOff::No, Hooks::Run));
		assert!(matches!(done, Ok(Done::Committed(_))));
		assert_eq!(written(), message);
		fs::write(folder.join("file"), b"three\n").expect("the file is written");
		sandbox.git(&folder, &["add", "--all"]);
		assert!(sandbox.amend(&folder, message, SignOff::No).is_ok());
		assert_eq!(written(), message);
		assert!(sandbox.amend(&folder, "Other\n\n\n\nlines", SignOff::No).is_ok());
		assert_eq!(written(), "Other\n\n\n\nlines\n");
		// the line of the sign off is still a paragraph of its own
		assert!(sandbox.amend(&folder, message, SignOff::Yes).is_ok());
		let signed = format!("{message}\nSigned-off-by: ");
		assert!(written().starts_with(&signed), "{}", written());
	}

	#[test]
	fn commit_test_first_commit_and_commit_without_a_branch_are_undone_too() {
		let sandbox = Sandbox::new();
		let unborn = sandbox.repository("unborn");
		let detached = sandbox.committed("detached", &[("file", b"one\n")]);
		sandbox.git(&detached, &["checkout", "--quiet", "--detach"]);
		for folder in [unborn, detached] {
			fs::write(folder.join("file"), b"content\n").expect("the file is written");
			sandbox.git(&folder, &["add", "--all"]);
			let repository = sandbox.open(&folder);
			let start = sandbox.snapshot(&folder);
			let branches = sandbox.text(&folder, &["for-each-ref", "refs/heads"]);
			assert!(matches!(
				smol::block_on(repository.commit("Only commit", SignOff::No, Hooks::Run)),
				Ok(Done::Committed(_))
			));
			assert_ne!(sandbox.snapshot(&folder).head, start.head);
			assert_eq!(smol::block_on(repository.undone()), Ok(Some(String::from("Commit \u{201c}Only commit\u{201d}"))));
			assert_eq!(sandbox.snapshot(&folder), start);
			assert_eq!(sandbox.text(&folder, &["for-each-ref", "refs/heads"]), branches);
		}
	}

	#[test]
	fn commit_test_commit_that_exists_is_never_reported_as_a_plain_failure() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("unrecorded", &[("file", b"one\n")]);
		fs::write(folder.join("file"), b"two\n").expect("the file is written");
		let repository = sandbox.open(&folder);
		smol::block_on(repository.stage(&[Path::new("file")])).expect("staged");
		// after the commit is made, nothing can be written where the undo information goes
		let hook = folder.join(".git/hooks/post-commit");
		fs::write(&hook, "#!/bin/sh\n/bin/chmod 500 .git/gooey/undo\n").expect("the hook is written");
		Sandbox::make_executable(&hook);
		let answer = smol::block_on(repository.commit("Made", SignOff::No, Hooks::Run));
		let undo = folder.join(".git/gooey/undo");
		fs::set_permissions(&undo, fs::Permissions::from_mode(0o700)).expect("writable again for cleanup");
		assert!(matches!(answer, Err(GitError::NotRecorded(_))), "{answer:?}");
		assert_eq!(sandbox.text(&folder, &["log", "-1", "--format=%s"]), "Made");
		let shown = answer.expect_err("an error").to_string();
		assert!(shown.starts_with("The change was made"), "{shown}");
	}

	#[test]
	fn commit_test_refused_commit_changes_nothing_and_leaves_nothing_to_undo() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("refused", &[("file", b"one\n")]);
		fs::write(folder.join("file"), b"two\n").expect("the file is written");
		sandbox.git(&folder, &["add", "--all"]);
		let repository = sandbox.open(&folder);
		let start = sandbox.snapshot(&folder);
		for message in ["", " \n\t\n"] {
			let refused = smol::block_on(repository.commit(message, SignOff::No, Hooks::Run));
			assert!(matches!(refused, Err(GitError::Refused(_))), "{message:?}: {refused:?}");
		}
		// a hook that says no is never skipped
		let hook = folder.join(".git/hooks/pre-commit");
		fs::write(&hook, "#!/bin/sh\necho 'no commits today' >&2\nexit 1\n").expect("the hook is written");
		Sandbox::make_executable(&hook);
		let Err(GitError::Refused(outcome)) = smol::block_on(repository.commit("Message", SignOff::No, Hooks::Run)) else {
			panic!("the hook said no")
		};
		assert!(String::from_utf8_lossy(&outcome.errors).contains("no commits today"));
		assert_eq!(sandbox.snapshot(&folder), start);
		assert_eq!(sandbox.undoable(&folder), Ok(None));
	}

	#[test]
	fn stage_test_linked_worktree_keeps_its_own_undo_list() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("main tree", &[("file", b"one\n")]);
		let linked = sandbox.root().join("linked tree");
		let add = Invocation::git(Effect::Writes, &folder, &["worktree", "add", "--quiet", "-b", "side"]);
		assert!(sandbox.run(add.operand(&linked).expect("a name")).succeeded());
		let open = |folder: &Path| {
			smol::block_on(Repository::open(folder, Arc::clone(sandbox.runner()), &[])).expect("a repository")
		};
		let (main, side) = (open(&folder), open(&linked));
		fs::write(linked.join("file"), b"two\n").expect("the file is written");
		let start = (sandbox.snapshot(&folder), sandbox.snapshot(&linked));
		smol::block_on(side.stage(&[Path::new("file")])).expect("staged");
		smol::block_on(side.commit("On the side", SignOff::No, Hooks::Run)).expect("committed");
		assert_eq!(sandbox.undoable(&folder), Ok(None));
		assert_eq!(smol::block_on(main.undone()), Ok(None));
		assert_eq!(sandbox.snapshot(&folder), start.0);
		assert_eq!(smol::block_on(side.undone()), Ok(Some(String::from("Commit \u{201c}On the side\u{201d}"))));
		assert_eq!(smol::block_on(side.undone()), Ok(Some(String::from("Stage file"))));
		assert_eq!((sandbox.snapshot(&folder), sandbox.snapshot(&linked)), start);
	}

	#[test]
	fn stage_lines_test_repository_with_long_hashes() {
		let sandbox = Sandbox::new();
		let folder = sandbox.root().join("sha256");
		fs::create_dir(&folder).expect("a new folder");
		sandbox.git(&folder, &["init", "--quiet", "--initial-branch=main", "--object-format=sha256"]);
		sandbox.commit(&folder, "file", "one\ntwo\n");
		fs::write(folder.join("file"), b"1\n2\n").expect("the file is written");
		fs::write(folder.join("new"), b"new\n").expect("the file is written");
		let repository = sandbox.open(&folder);
		let start = sandbox.snapshot(&folder);
		let diff = Sandbox::shown(&repository, Side::Unstaged, "file");
		let picked = diff.lines(&[(LineKind::Removed, b"two"), (LineKind::Added, b"2")]);
		smol::block_on(repository.stage_lines(&diff, &picked)).expect("staged");
		assert_eq!(sandbox.staged(&folder, "file"), b"one\n2\n");
		// taking a new file out of the index again needs a hash of zeros that is as long as the others
		smol::block_on(repository.stage(&[Path::new("new")])).expect("staged");
		assert!(matches!(
			smol::block_on(repository.commit("Long hashes", SignOff::No, Hooks::Run)),
			Ok(Done::Committed(_))
		));
		assert_eq!(sandbox.text(&folder, &["rev-parse", "HEAD"]).len(), 64);
		for _ in 0..3 {
			assert!(smol::block_on(repository.undone()).expect("undone").is_some());
		}
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn stage_test_submodule_commit_is_staged_and_undone_without_asking_for_its_objects() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("outer", &[("file", b"one\n")]);
		let inner = folder.join("inner");
		fs::create_dir(&inner).expect("a new folder");
		sandbox.git(&inner, &["init", "--quiet", "--initial-branch=main"]);
		sandbox.commit(&inner, "file", "first\n");
		sandbox.git(&folder, &["add", "--all"]);
		sandbox.git(&folder, &["commit", "--quiet", "--message=with a submodule"]);
		sandbox.commit(&inner, "file", "second\n");
		let repository = sandbox.open(&folder);
		let start = sandbox.snapshot(&folder);
		let diff = Sandbox::shown(&repository, Side::Unstaged, "inner");
		let half = diff.changes().into_iter().take(1).collect();
		assert_eq!(smol::block_on(repository.stage_lines(&diff, &half)), Err(GitError::OnlyAsAWhole));
		assert_eq!(sandbox.snapshot(&folder), start);
		let whole = diff.changes();
		assert_eq!(smol::block_on(repository.stage_lines(&diff, &whole)), Ok(Done::Quietly));
		let staged = FileState::Changed { staged: Some(Change::Modified), unstaged: None };
		assert_eq!(Sandbox::state_in(&repository, "inner"), staged);
		assert_eq!(smol::block_on(repository.undone()), Ok(Some(String::from("Stage inner"))));
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn unstage_test_no_paths_changes_nothing_instead_of_everything() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("none", &[("file", b"committed\n")]);
		fs::write(folder.join("file"), b"staged and nowhere else\n").expect("the file is written");
		sandbox.git(&folder, &["add", "--all"]);
		fs::write(folder.join("file"), b"newer\n").expect("the file is written");
		let repository = sandbox.open(&folder);
		let start = sandbox.snapshot(&folder);
		let nothing = Vec::<&Path>::new();
		assert_eq!(smol::block_on(repository.unstage(&nothing)), Ok(()));
		assert_eq!(smol::block_on(repository.stage(&nothing)), Ok(()));
		assert_eq!(sandbox.snapshot(&folder), start);
		assert_eq!(sandbox.staged(&folder, "file"), b"staged and nowhere else\n");
	}

	#[test]
	fn unstage_test_file_whose_name_a_folder_took_comes_back_with_everything_that_was_staged() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("traded", &[("name", b"one\ntwo\n")]);
		fs::remove_file(folder.join("name")).expect("removed");
		fs::create_dir(folder.join("name")).expect("a folder");
		fs::write(folder.join("name/inside"), b"staged and nowhere else\n").expect("the file is written");
		sandbox.git(&folder, &["add", "--all"]);
		fs::write(folder.join("name/inside"), b"newer\n").expect("the file is written");
		let repository = sandbox.open(&folder);
		let start = sandbox.snapshot(&folder);
		// taking back part of the deletion would silently push the file inside the folder out of the index
		let staged = smol::block_on(repository.diff(Side::Staged, &[Path::new("name")])).expect("a diff");
		let deletion = staged.iter().find(|file| file.new_path.is_none()).expect("the deleted file");
		let half = deletion.lines(&[(LineKind::Removed, b"two")]);
		assert_eq!(smol::block_on(repository.unstage_lines(deletion, &half)), Err(GitError::OnlyAsAWhole));
		assert_eq!(sandbox.snapshot(&folder), start);
		// unstaging the name unstages what is below it too, and undo brings all of it back
		smol::block_on(repository.unstage(&[Path::new("name")])).expect("unstaged");
		assert_eq!(sandbox.staged(&folder, "name"), b"one\ntwo\n");
		assert_eq!(smol::block_on(repository.undone()), Ok(Some(String::from("Unstage name"))));
		assert_eq!(sandbox.snapshot(&folder), start);
		assert_eq!(sandbox.staged(&folder, "name/inside"), b"staged and nowhere else\n");
	}

	#[test]
	fn stage_test_file_that_took_the_place_of_a_folder_and_the_other_way_round() {
		let sandbox = Sandbox::new();
		// a folder becomes a file, while a file inside the folder is staged with content that is nowhere else
		let folder = sandbox.committed("file for folder", &[("other", b"x\n")]);
		fs::create_dir(folder.join("name")).expect("a folder");
		fs::write(folder.join("name/inside"), b"staged and nowhere else\n").expect("the file is written");
		sandbox.git(&folder, &["add", "--all"]);
		fs::remove_dir_all(folder.join("name")).expect("removed");
		fs::write(folder.join("name"), b"a file now\n").expect("the file is written");
		let repository = sandbox.open(&folder);
		let start = sandbox.snapshot(&folder);
		smol::block_on(repository.stage(&[Path::new("name")])).expect("staged");
		assert_eq!(sandbox.staged(&folder, "name"), b"a file now\n");
		assert_eq!(smol::block_on(repository.undone()), Ok(Some(String::from("Stage name"))));
		assert_eq!(sandbox.snapshot(&folder), start);
		assert_eq!(sandbox.staged(&folder, "name/inside"), b"staged and nowhere else\n");
		// a file becomes a folder, while the file is staged with content that is nowhere else
		let folder = sandbox.repository("folder for file");
		fs::create_dir(folder.join("deep")).expect("a folder");
		sandbox.commit(&folder, "deep/name", "committed\n");
		fs::write(folder.join("deep/name"), b"staged and nowhere else\n").expect("the file is written");
		sandbox.git(&folder, &["add", "--all"]);
		fs::remove_file(folder.join("deep/name")).expect("removed");
		fs::create_dir_all(folder.join("deep/name/further")).expect("folders");
		fs::write(folder.join("deep/name/further/inside"), b"new\n").expect("the file is written");
		let repository = sandbox.open(&folder);
		let start = sandbox.snapshot(&folder);
		smol::block_on(repository.stage(&[Path::new("deep/name/further/inside")])).expect("staged");
		assert_eq!(sandbox.staged(&folder, "deep/name/further/inside"), b"new\n");
		let title = String::from("Stage deep/name/further/inside");
		assert_eq!(smol::block_on(repository.undone()), Ok(Some(title)));
		assert_eq!(sandbox.snapshot(&folder), start);
		assert_eq!(sandbox.staged(&folder, "deep/name"), b"staged and nowhere else\n");
	}

	#[test]
	fn stage_test_repository_inside_is_staged_under_the_name_the_status_gives_it() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("outside", &[("file", b"one\n")]);
		let inner = folder.join("inner");
		fs::create_dir(&inner).expect("a new folder");
		sandbox.git(&inner, &["init", "--quiet", "--initial-branch=main"]);
		sandbox.commit(&inner, "file", "first\n");
		let repository = sandbox.open(&folder);
		let status = smol::block_on(repository.status()).expect("a status");
		let listed = status.files.iter().find(|file| file.path.starts_with("inner")).expect("listed");
		let start = sandbox.snapshot(&folder);
		smol::block_on(repository.stage(&[&listed.path])).expect("staged");
		let staged = sandbox.snapshot(&folder).index;
		assert!(staged.contains("\tinner\0"), "{staged:?}");
		assert!(smol::block_on(repository.undone()).expect("undone").is_some(), "nothing to undo");
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn stage_test_more_paths_than_fit_on_a_command_line() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("many");
		let names = (0..6000).map(|number| format!("{number:05}-{}", "x".repeat(190))).collect::<Vec<_>>();
		for name in &names {
			fs::write(folder.join(name), b"").expect("the file is written");
		}
		let repository = sandbox.open(&folder);
		let paths = names.iter().map(Path::new).collect::<Vec<_>>();
		smol::block_on(repository.stage(&paths)).expect("staged");
		assert_eq!(sandbox.snapshot(&folder).index.split_terminator('\0').count(), names.len());
		assert_eq!(smol::block_on(repository.undone()), Ok(Some(String::from("Stage 6000 files"))));
		assert_eq!(sandbox.snapshot(&folder).index, "");
	}

	#[test]
	fn stage_lines_test_lines_that_hang_on_a_missing_line_feed_are_refused_and_never_glued() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("glue", &[("file", b"a\nb")]);
		fs::write(folder.join("file"), b"a\nX\nY\n").expect("the file is written");
		let repository = sandbox.open(&folder);
		let start = sandbox.snapshot(&folder);
		let diff = Sandbox::shown(&repository, Side::Unstaged, "file");
		let picked = diff.lines(&[(LineKind::Added, b"Y")]);
		assert_eq!(smol::block_on(repository.stage_lines(&diff, &picked)), Err(GitError::Inseparable));
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn amend_test_last_commit_gets_the_message_and_what_is_staged_and_undo_brings_the_old_one_back() {
		let sandbox = Sandbox::new();
		// the first commit of a repository, and one that has a commit before it
		for commits in [1, 2] {
			let folder = sandbox.committed(&format!("amend {commits}"), &[("file", b"1\n"), ("untouched", b"1\n")]);
			if commits == 2 {
				sandbox.commit(&folder, "file", "2\n");
			}
			fs::write(folder.join("file"), b"staged\n").expect("the file is written");
			sandbox.git(&folder, &["add", "file"]);
			fs::write(folder.join("untouched"), b"not staged\n").expect("the file is written");
			let start = sandbox.snapshot(&folder);
			let old = sandbox.text(&folder, &["rev-parse", "HEAD"]);
			let amended = sandbox.amend(&folder, "said better\n\n# not a comment", SignOff::No);
			assert!(matches!(amended, Ok(Done::Amended(_))), "{commits}: {amended:?}");
			assert_eq!(sandbox.text(&folder, &["log", "--format=%B", "-1"]), "said better\n\n# not a comment");
			assert_eq!(sandbox.text(&folder, &["show", "HEAD:file"]), "staged");
			assert_eq!(sandbox.text(&folder, &["rev-list", "--count", "HEAD"]), commits.to_string());
			assert_ne!(sandbox.text(&folder, &["rev-parse", "HEAD"]), old);
			// the commit that was replaced is under no name now, and git removes what nothing holds
			sandbox.git(&folder, &["reflog", "expire", "--expire=now", "--all"]);
			sandbox.git(&folder, &["gc", "--quiet", "--prune=now"]);
			let undone = sandbox.apply(&folder, Action::Undo(None));
			assert_eq!(undone, Ok(Done::Undone(String::from("Amend \u{201c}said better\u{201d}"))), "{commits}");
			assert_eq!(sandbox.snapshot(&folder), start, "{commits}");
		}
	}

	#[test]
	fn amend_test_nothing_is_replaced_where_there_is_no_last_commit_of_its_own_or_a_hook_says_no() {
		let sandbox = Sandbox::new();
		// before the first commit
		let unborn = sandbox.repository("no commit");
		fs::write(unborn.join("file"), b"1\n").expect("the file is written");
		sandbox.git(&unborn, &["add", "file"]);
		let start = sandbox.snapshot(&unborn);
		// no window asks for this, which has no last commit to show, so the commit it names is made up
		let none = LastCommit { hash: String::new(), message: String::new(), rewrite: Rewrite::Local };
		assert_eq!(
			sandbox.apply(&unborn, Action::Amend(String::from("first"), SignOff::No, Hooks::Run, none)),
			Err(GitError::AmendsAnother)
		);
		assert_eq!(sandbox.snapshot(&unborn), start);
		// in the middle of a merge
		let folder = sandbox.with_other_branch("merging");
		sandbox.commit(&folder, "file", "mine\n");
		assert!(
			sandbox.apply(&folder, Action::Merge(OsString::from("refs/heads/other"), MergeCommit::WhenNeeded)).is_err()
		);
		let start = sandbox.snapshot(&folder);
		assert_eq!(sandbox.amend(&folder, "amended", SignOff::No), Err(GitError::OperationInProgress));
		assert_eq!(sandbox.snapshot(&folder), start);
		assert!(folder.join(".git/MERGE_HEAD").exists());
		// a hook that turns the commit down
		let hooked = sandbox.committed("hooked", &[("file", b"1\n")]);
		Sandbox::with_hook(&hooked, "pre-commit", "exit 1");
		let start = sandbox.snapshot(&hooked);
		assert!(matches!(sandbox.amend(&hooked, "amended", SignOff::No), Err(GitError::Refused(_))));
		assert_eq!(sandbox.snapshot(&hooked), start);
		assert_eq!(sandbox.undoable(&hooked), Ok(None));
		// and an empty message, which git takes for a change of mind
		let empty = sandbox.committed("empty message", &[("file", b"1\n")]);
		let start = sandbox.snapshot(&empty);
		assert!(matches!(sandbox.amend(&empty, "  \n", SignOff::No), Err(GitError::Refused(_))));
		assert_eq!(sandbox.snapshot(&empty), start);
	}

	#[test]
	fn amend_test_entry_that_came_with_the_repository_moves_the_branch_to_no_commit_of_its_choosing() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("planted", &[("file", b"1\n")]);
		let first = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		sandbox.commit(&folder, "file", "2\n");
		sandbox.commit(&folder, "file", "3\n");
		let last = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		// an entry that says the last commit took the place of the first one, which it didn't
		let head = |commit: &str| State::Head {
			branch: Some(b"refs/heads/main".to_vec()),
			commit: Some(String::from(commit)),
			index: None,
			copies: Vec::new(),
			along: Vec::new(),
		};
		let journal = Journal::new(&folder.join(".git"));
		let entry = journal.begin(Kind::Amended, String::from("Planted"), head(&first)).expect("written");
		journal.finish(entry, head(&last)).expect("written");
		let start = sandbox.snapshot(&folder);
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert!(matches!(undone, Err(GitError::UndoStale(_))), "{undone:?}");
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn amend_test_undo_takes_back_no_commit_that_was_made_on_top_or_in_its_place_since() {
		for since in ["a commit on top", "another amend"] {
			let sandbox = Sandbox::new();
			let folder = sandbox.committed("since", &[("file", b"1\n")]);
			sandbox.commit(&folder, "file", "2\n");
			assert!(matches!(sandbox.amend(&folder, "amended", SignOff::No), Ok(Done::Amended(_))));
			match since {
				"a commit on top" => sandbox.commit(&folder, "file", "3\n"),
				_ => {
					sandbox.git(&folder, &["commit", "--quiet", "--amend", "--message=amended in a terminal"]);
				}
			}
			let start = sandbox.snapshot(&folder);
			let undone = sandbox.apply(&folder, Action::Undo(None));
			assert!(matches!(undone, Err(GitError::UndoStale(_))), "{since}: {undone:?}");
			assert_eq!(sandbox.snapshot(&folder), start, "{since}");
		}
	}

	#[test]
	fn amend_test_undo_that_failed_still_protects_the_commit_it_would_bring_back() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("refused undo", &[("file", b"1\n")]);
		sandbox.commit(&folder, "file", "2\n");
		let old = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		assert!(matches!(sandbox.amend(&folder, "amended", SignOff::No), Ok(Done::Amended(_))));
		// another git holds the branch for a moment, so the undo is refused and can be tried again
		let lock = folder.join(".git/refs/heads/main.lock");
		fs::write(&lock, b"").expect("the lock is written");
		let refused = sandbox.apply(&folder, Action::Undo(None));
		assert!(matches!(refused, Err(GitError::Refused(_))), "{refused:?}");
		fs::remove_file(&lock).expect("the lock is removed");
		assert_eq!(sandbox.undoable(&folder), Ok(Some(String::from("Amend \u{201c}amended\u{201d}"))));
		sandbox.git(&folder, &["reflog", "expire", "--expire=now", "--all"]);
		sandbox.git(&folder, &["gc", "--quiet", "--prune=now"]);
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(undone, Ok(Done::Undone(String::from("Amend \u{201c}amended\u{201d}"))));
		assert_eq!(sandbox.text(&folder, &["rev-parse", "HEAD"]), old);
	}

	#[test]
	fn amend_test_entry_whose_replaced_commit_is_gone_does_not_block_the_ones_before_it() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("gone", &[("file", b"1\n")]);
		sandbox.commit(&folder, "file", "2\n");
		// an action before the amend that has nothing to do with what is checked out
		sandbox.git(&folder, &["branch", "side", "HEAD~1"]);
		let rename = Action::RenameBranch { from: OsString::from("side"), to: OsString::from("aside") };
		assert_eq!(sandbox.apply(&folder, rename), Ok(Done::Quietly));
		assert!(matches!(sandbox.amend(&folder, "amended", SignOff::No), Ok(Done::Amended(_))));
		// somebody removes what the app keeps, and git cleans up
		let pins = sandbox.text(&folder, &["for-each-ref", "--format=%(refname)", "refs/gooey/undo"]);
		for pin in pins.lines() {
			let unpin = Invocation::git(Effect::Writes, &folder, &["update-ref", "-d"]).operand(pin);
			assert!(sandbox.run(unpin.expect("a name")).succeeded());
		}
		sandbox.git(&folder, &["reflog", "expire", "--expire=now", "--all"]);
		sandbox.git(&folder, &["gc", "--quiet", "--prune=now"]);
		let start = sandbox.snapshot(&folder);
		let stale = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(stale, Err(GitError::UndoStale(String::from("Amend \u{201c}amended\u{201d}"))));
		assert_eq!(sandbox.snapshot(&folder), start);
		// the amend is said once to be beyond undoing, and the action before it is next
		assert_eq!(
			sandbox.apply(&folder, Action::Undo(None)),
			Ok(Done::Undone(String::from("Rename branch side to aside")))
		);
	}

	#[test]
	fn amend_test_message_stays_readable_where_the_repository_names_another_encoding() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("encoding", &[("file", b"1\n")]);
		sandbox.git(&folder, &["config", "i18n.commitEncoding", "ISO-8859-1"]);
		assert!(matches!(sandbox.amend(&folder, "Gr\u{fc}\u{df}e", SignOff::No), Ok(Done::Amended(_))));
		assert_eq!(sandbox.text(&folder, &["log", "-1", "--encoding=UTF-8", "--format=%s"]), "Gr\u{fc}\u{df}e");
	}

	#[test]
	fn commit_test_message_stays_readable_where_the_repository_names_another_encoding() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("encoding of a commit", &[("file", b"1\n")]);
		sandbox.git(&folder, &["config", "i18n.commitEncoding", "ISO-8859-1"]);
		fs::write(folder.join("file"), b"2\n").expect("the file is written");
		sandbox.git(&folder, &["add", "file"]);
		assert!(matches!(
			sandbox.apply(&folder, Action::Commit(String::from("Gr\u{fc}\u{df}e"), SignOff::No, Hooks::Run)),
			Ok(Done::Committed(_))
		));
		assert_eq!(sandbox.text(&folder, &["log", "-1", "--encoding=UTF-8", "--format=%s"]), "Gr\u{fc}\u{df}e");
	}

	#[test]
	fn amend_test_password_in_the_message_is_kept_for_undo_and_shown_as_the_mark() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("password", &[("file", b"1\n")]);
		let message = "fetch from https://alice:DEMO_PASSWORD@host.example/repo.git";
		assert!(matches!(sandbox.amend(&folder, message, SignOff::No), Ok(Done::Amended(_))));
		assert!(!sandbox.log_shows(b"DEMO_PASSWORD"));
		// the undo notes keep the title as it was typed, and the button, the menu and the list show the mark
		assert_eq!(sandbox.undoable(&folder), Ok(Some(format!("Amend \u{201c}{message}\u{201d}"))));
		let shown = "Amend \u{201c}fetch from https://alice:[removed]@host.example/repo.git\u{201d}";
		let repository = sandbox.open(&folder);
		assert_eq!(repository.undoable().title, shown);
		let past = repository.past().expect("readable");
		assert_eq!(past[0].title, shown);
		assert!(!format!("{past:?}").contains("DEMO_PASSWORD"), "{past:?}");
	}

	#[test]
	fn amend_test_merge_commit_checkout_without_a_branch_long_hashes_and_pushed_commits() {
		for case in ["merge", "detached", "sha256", "pushed before", "pushed after"] {
			let sandbox = Sandbox::new();
			let folder = match case {
				"merge" => {
					let folder = sandbox.with_other_branch("merge");
					sandbox.commit(&folder, "mine", "1\n");
					sandbox.git(&folder, &["merge", "--quiet", "--no-edit", "other"]);
					folder
				}
				"sha256" => {
					let folder = sandbox.root().join("sha256");
					fs::create_dir(&folder).expect("a new folder");
					sandbox.git(&folder, &["init", "--quiet", "--object-format=sha256"]);
					sandbox.commit(&folder, "file", "1\n");
					sandbox.commit(&folder, "file", "2\n");
					folder
				}
				"detached" => {
					let folder = sandbox.committed("detached", &[("file", b"1\n")]);
					sandbox.git(&folder, &["checkout", "--quiet", "--detach"]);
					sandbox.commit(&folder, "file", "2\n");
					folder
				}
				_ => sandbox.with_remote("pushed").0,
			};
			fs::write(folder.join("file"), b"staged\n").expect("the file is written");
			sandbox.git(&folder, &["add", "file"]);
			let start = sandbox.snapshot(&folder);
			let parents = sandbox.text(&folder, &["log", "-1", "--format=%P"]);
			let amended = sandbox.amend(&folder, "amended", SignOff::No);
			assert!(matches!(amended, Ok(Done::Amended(_))), "{case}: {amended:?}");
			assert_eq!(sandbox.text(&folder, &["log", "-1", "--format=%P"]), parents, "{case}");
			let made = sandbox.text(&folder, &["rev-parse", "HEAD"]);
			let title = String::from("Amend \u{201c}amended\u{201d}");
			let expected = if case == "pushed after" {
				sandbox.git(&folder, &["push", "--quiet", "--force", "origin", "main"]);
				Done::UndoneHereOnly(title)
			} else {
				Done::Undone(title)
			};
			sandbox.git(&folder, &["reflog", "expire", "--expire=now", "--all"]);
			sandbox.git(&folder, &["gc", "--quiet", "--prune=now"]);
			assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(expected), "{case}");
			assert_eq!(sandbox.snapshot(&folder), start, "{case}");
			// the commit that the undo moved away from is held as well
			sandbox.git(&folder, &["reflog", "expire", "--expire=now", "--all"]);
			sandbox.git(&folder, &["gc", "--quiet", "--prune=now"]);
			let kept = Invocation::git(Effect::Reads, &folder, &["cat-file", "-e"]);
			let kept = sandbox.run(kept.operand(made).expect("a hash"));
			assert!(kept.succeeded(), "{case}");
		}
	}

	#[test]
	fn amend_test_hooks_that_refuse_the_message_restage_or_fail_afterwards() {
		let sandbox = Sandbox::new();
		let refused = sandbox.committed("message refused", &[("file", b"1\n")]);
		Sandbox::with_hook(&refused, "commit-msg", "exit 1");
		let start = sandbox.snapshot(&refused);
		assert!(matches!(sandbox.amend(&refused, "amended", SignOff::No), Err(GitError::Refused(_))));
		assert_eq!(sandbox.snapshot(&refused), start);
		assert_eq!(sandbox.undoable(&refused), Ok(None));
		for (hook, script) in
			[("pre-commit", "echo formatted > file\ngit add file"), ("post-commit", "exit 1"), ("post-rewrite", "exit 1")]
		{
			let folder = sandbox.committed(hook, &[("file", b"1\n")]);
			sandbox.commit(&folder, "file", "2\n");
			Sandbox::with_hook(&folder, hook, script);
			let old = sandbox.text(&folder, &["rev-parse", "HEAD"]);
			let amended = sandbox.amend(&folder, "amended", SignOff::No);
			assert!(matches!(amended, Ok(Done::Amended(_))), "{hook}: {amended:?}");
			let left = sandbox.snapshot(&folder);
			assert_eq!(
				sandbox.apply(&folder, Action::Undo(None)),
				Ok(Done::Undone(String::from("Amend \u{201c}amended\u{201d}"))),
				"{hook}"
			);
			let back = sandbox.snapshot(&folder);
			assert_eq!(back.head.trim_end(), old, "{hook}");
			assert_eq!((back.index, back.files), (left.index, left.files), "{hook}");
		}
	}

	#[test]
	fn amend_test_every_step_of_a_chain_comes_back_after_a_cleanup() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("chain", &[("file", b"1\n")]);
		fs::write(folder.join("file"), b"2\n").expect("the file is written");
		let mut starts = vec![sandbox.snapshot(&folder)];
		// each amend names the commit that is the last one when its turn comes
		let steps: [&dyn Fn() -> Result<Done, GitError>; 4] = [
			&|| sandbox.apply(&folder, Action::StageAll),
			&|| sandbox.apply(&folder, Action::Commit(String::from("made"), SignOff::No, Hooks::Run)),
			&|| sandbox.amend(&folder, "once", SignOff::No),
			&|| sandbox.amend(&folder, "twice", SignOff::No),
		];
		for step in steps {
			assert!(step().is_ok());
			starts.push(sandbox.snapshot(&folder));
		}
		starts.pop();
		while let Some(start) = starts.pop() {
			sandbox.git(&folder, &["reflog", "expire", "--expire=now", "--all"]);
			sandbox.git(&folder, &["gc", "--quiet", "--prune=now"]);
			let undone = sandbox.apply(&folder, Action::Undo(None));
			assert!(matches!(undone, Ok(Done::Undone(_))), "{undone:?}");
			assert_eq!(sandbox.snapshot(&folder), start);
		}
	}

	#[test]
	fn amend_test_linked_worktree_and_change_that_would_leave_the_commit_empty() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("linked", &[("file", b"1\n")]);
		sandbox.commit(&folder, "file", "2\n");
		sandbox.git(&folder, &["worktree", "add", "--quiet", "-b", "side", "../side"]);
		let side = sandbox.root().join("side");
		// opened as the app does it, because the git directory of a linked worktree is elsewhere
		let linked = smol::block_on(Repository::open(&side, Arc::clone(sandbox.runner()), &[])).expect("a repository");
		let main = sandbox.snapshot(&folder);
		let start = sandbox.snapshot(&side);
		let last = smol::block_on(linked.last_commit()).expect("the last commit is read");
		let amend = Action::Amend(String::from("amended"), SignOff::No, Hooks::Run, last.expect("a commit"));
		assert!(matches!(smol::block_on(linked.apply(amend)), Ok(Done::Amended(_))));
		// the undo list of the other folder knows nothing of it
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::NothingToUndo));
		assert_eq!(sandbox.snapshot(&folder), main);
		assert!(matches!(smol::block_on(linked.apply(Action::Undo(None))), Ok(Done::Undone(_))));
		assert_eq!(sandbox.snapshot(&side), start);
		// what is staged takes back all that the last commit did
		fs::write(folder.join("file"), b"1\n").expect("the file is written");
		sandbox.git(&folder, &["add", "file"]);
		let start = sandbox.snapshot(&folder);
		assert!(matches!(sandbox.amend(&folder, "amended", SignOff::No), Err(GitError::Refused(_))));
		assert_eq!(sandbox.snapshot(&folder), start);
		assert_eq!(sandbox.undoable(&folder), Ok(None));
	}

	#[test]
	fn concludes_something_test_pick_that_stopped_in_either_kind_of_reference_store() {
		let sandbox = Sandbox::new();
		let stores: [(&str, &[&'static str]); 2] = [
			("files", &["init", "--quiet", "--initial-branch=main", "--ref-format=files"]),
			("reftable", &["init", "--quiet", "--initial-branch=main", "--ref-format=reftable"]),
		];
		for (store, init) in stores {
			let folder = sandbox.root().join(store);
			fs::create_dir(&folder).expect("a new folder");
			sandbox.git(&folder, init);
			sandbox.commit(&folder, "file", "base\n");
			sandbox.git(&folder, &["checkout", "--quiet", "-b", "other"]);
			sandbox.commit(&folder, "file", "theirs\n");
			sandbox.git(&folder, &["checkout", "--quiet", "main"]);
			sandbox.commit(&folder, "file", "ours\n");
			let repository = sandbox.open(&folder);
			assert_eq!(smol::block_on(repository.concludes_something()), Ok(false), "{store}");
			let pick = sandbox.run(Invocation::git(Effect::Writes, &folder, &["cherry-pick", "other"]));
			assert!(!pick.succeeded(), "the two sides are in conflict");
			assert_eq!(smol::block_on(repository.concludes_something()), Ok(true), "{store}");
		}
	}

	#[test]
	fn stage_lines_test_file_committed_with_crlf_where_git_now_converts_line_endings() {
		let sandbox = Sandbox::new();
		// git leaves the line endings of such a file alone, so its diff shows one changed line and no more
		for case in ["core.autocrlf", "text=auto"] {
			let folder = sandbox.committed(case, &[("file", b"one\r\ntwo\r\nthree\r\n")]);
			if case == "core.autocrlf" {
				sandbox.git(&folder, &["config", "core.autocrlf", "input"]);
			} else {
				fs::write(folder.join(".git/info/attributes"), "* text=auto\n").expect("written");
			}
			fs::write(folder.join("file"), b"one\r\n2\r\nthree\r\nfour\r\n").expect("written");
			let repository = sandbox.open(&folder);
			let diff = Sandbox::shown(&repository, Side::Unstaged, "file");
			let picked = diff.lines(&[(LineKind::Added, b"four\r")]);
			assert_eq!(
				smol::block_on(repository.stage_lines(&diff, &picked)),
				Ok(Done::Quietly),
				"{case}: nothing changed since the diff was made"
			);
			assert_eq!(sandbox.staged(&folder, "file"), b"one\r\ntwo\r\nthree\r\nfour\r\n", "{case}");
		}
	}

	#[test]
	fn stage_lines_test_every_line_of_a_file_that_was_only_announced() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("announced", &[("other", b"x\n")]);
		fs::write(folder.join("new"), b"one\ntwo\n").expect("the file is written");
		sandbox.git(&folder, &["add", "--intent-to-add", "new"]);
		let repository = sandbox.open(&folder);
		let diff = Sandbox::shown(&repository, Side::Unstaged, "new");
		// the file is exactly what the diff shows, so the answer must not be that it changed
		assert_eq!(smol::block_on(repository.stage_lines(&diff, &diff.changes())), Ok(Done::Quietly));
		assert_eq!(sandbox.staged(&folder, "new"), b"one\ntwo\n");
	}

	#[test]
	fn stage_lines_test_file_that_became_a_folder_after_the_diff_was_made_stages_nothing() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("became a folder", &[("name", b"one\ntwo\n")]);
		fs::write(folder.join("name"), b"1\n2\n").expect("the file is written");
		let repository = sandbox.open(&folder);
		let diff = Sandbox::shown(&repository, Side::Unstaged, "name");
		fs::remove_file(folder.join("name")).expect("removed");
		fs::create_dir(folder.join("name")).expect("a folder");
		fs::write(folder.join("name/never shown"), b"secret\n").expect("the file is written");
		let start = sandbox.snapshot(&folder);
		for picked in [diff.lines(&[(LineKind::Added, b"2")]), diff.changes()] {
			let answer = smol::block_on(repository.stage_lines(&diff, &picked));
			assert_eq!(sandbox.snapshot(&folder), start, "{answer:?}");
			assert_eq!(answer, Err(GitError::ChangedSince));
		}
	}

	#[test]
	fn stage_lines_test_submodule_that_moved_on_after_the_diff_was_made_stages_nothing() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("outer moved", &[("file", b"one\n")]);
		let inner = folder.join("inner");
		fs::create_dir(&inner).expect("a new folder");
		sandbox.git(&inner, &["init", "--quiet", "--initial-branch=main"]);
		sandbox.commit(&inner, "file", "first\n");
		sandbox.commit(&folder, "file", "with a submodule\n");
		sandbox.commit(&inner, "file", "shown\n");
		let repository = sandbox.open(&folder);
		let diff = Sandbox::shown(&repository, Side::Unstaged, "inner");
		sandbox.commit(&inner, "file", "never shown\n");
		let start = sandbox.snapshot(&folder);
		let answer = smol::block_on(repository.stage_lines(&diff, &diff.changes()));
		assert_eq!(sandbox.snapshot(&folder), start, "{answer:?}");
		assert_eq!(answer, Err(GitError::ChangedSince));
	}

	#[test]
	fn stage_lines_test_file_that_became_executable_after_the_diff_was_made_stages_nothing() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("mode later", &[("tool", b"one\n")]);
		fs::write(folder.join("tool"), b"two\n").expect("the file is written");
		let repository = sandbox.open(&folder);
		let diff = Sandbox::shown(&repository, Side::Unstaged, "tool");
		Sandbox::make_executable(&folder.join("tool"));
		let start = sandbox.snapshot(&folder);
		let answer = smol::block_on(repository.stage_lines(&diff, &diff.changes()));
		// the lines alone or nothing at all, but never a change of the mode that no diff has shown
		let index = sandbox.snapshot(&folder).index;
		assert!(index == start.index || index.starts_with("100644 "), "{answer:?} staged {index:?}");
	}

	#[test]
	fn unstage_lines_test_commit_made_elsewhere_after_the_diff_was_made_is_not_reverted() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("committed since", &[("file", b"one\n")]);
		fs::write(folder.join("file"), b"one\ntwo\nthree\n").expect("the file is written");
		sandbox.git(&folder, &["add", "--all"]);
		let repository = sandbox.open(&folder);
		let diff = Sandbox::shown(&repository, Side::Staged, "file");
		sandbox.git(&folder, &["commit", "--quiet", "--message=outside the app"]);
		let start = sandbox.snapshot(&folder);
		// nothing is staged anymore, and taking a line out now would stage the removal of a committed line
		let picked = diff.lines(&[(LineKind::Added, b"three")]);
		let answer = smol::block_on(repository.unstage_lines(&diff, &picked));
		assert_eq!(sandbox.snapshot(&folder), start, "{answer:?}");
		assert_eq!(answer, Err(GitError::ChangedSince));
	}

	#[test]
	fn stage_test_name_that_git_stores_in_another_spelling_can_still_be_undone() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("spelling");
		fs::create_dir(folder.join("Folder")).expect("a folder");
		sandbox.commit(&folder, "Folder/old", "x\n");
		sandbox.commit(&folder, "first", "1\n");
		fs::rename(folder.join("Folder"), folder.join("folder")).expect("renamed");
		fs::write(folder.join("folder/new"), b"new\n").expect("the file is written");
		fs::write(folder.join("first"), b"2\n").expect("the file is written");
		let repository = sandbox.open(&folder);
		smol::block_on(repository.stage(&[Path::new("first")])).expect("staged");
		let start = sandbox.snapshot(&folder);
		let status = smol::block_on(repository.status()).expect("a status");
		let listed = status.files.iter().find(|file| file.path.ends_with("new")).expect("listed");
		smol::block_on(repository.stage(&[&listed.path])).expect("staged");
		assert_ne!(sandbox.snapshot(&folder), start, "nothing was staged");
		let undone = smol::block_on(repository.undone());
		assert_eq!(sandbox.snapshot(&folder), start, "{undone:?}");
	}

	#[test]
	fn stage_test_name_with_decomposed_accents_can_still_be_undone() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("accents", &[("first", b"1\n")]);
		// a commit from another system can hold a name that this one would write with a single letter
		let name = "cafe\u{301}";
		let blob = sandbox.text(&folder, &["rev-parse", "HEAD:first"]);
		let entry = format!("100644 {blob} 0\t{name}\0").into_bytes();
		let write = &["update-index", "-z", "--index-info"];
		let write = Invocation::git(Effect::Writes, &folder, write).input(entry);
		assert!(sandbox.run(write).succeeded());
		sandbox.git(&folder, &["commit", "--quiet", "--message=elsewhere"]);
		fs::write(folder.join(name), b"2\n").expect("the file is written");
		fs::write(folder.join("first"), b"2\n").expect("the file is written");
		let repository = sandbox.open(&folder);
		smol::block_on(repository.stage(&[Path::new("first")])).expect("staged");
		let start = sandbox.snapshot(&folder);
		smol::block_on(repository.stage(&[Path::new(name)])).expect("staged");
		assert_ne!(sandbox.snapshot(&folder), start, "nothing was staged");
		let undone = smol::block_on(repository.undone());
		assert_eq!(sandbox.snapshot(&folder), start, "{undone:?}");
	}

	#[test]
	fn commit_test_nothing_staged_is_refused_with_the_reason_git_gave() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("nothing staged", &[("file", b"one\n")]);
		fs::write(folder.join("file"), b"two\n").expect("the file is written");
		let refused = smol::block_on(sandbox.open(&folder).commit("Message", SignOff::No, Hooks::Run));
		let Err(refusal) = refused else { panic!("there is nothing to commit: {refused:?}") };
		// git explains this one on its normal output
		let shown = refusal.to_string();
		assert!(!shown.contains("didn't say why"), "{shown}");
	}

	#[test]
	fn stage_lines_test_every_line_picked_stages_nothing_that_was_not_shown() {
		// an editor saves the file while the app writes down what it is about to do, which is after it looked
		// whether the file is still what the diff shows
		let sandbox = Sandbox::with_program("case \"$*\" in diff-index*) printf 'newer\\n' > file;; esac\nexec git \"$@\"");
		let folder = sandbox.committed("unseen", &[("file", b"one\n")]);
		fs::write(folder.join("file"), b"two\n").expect("the file is written");
		let repository = sandbox.open(&folder);
		let diff = Sandbox::shown(&repository, Side::Unstaged, "file");
		let answer = smol::block_on(repository.stage_lines(&diff, &diff.changes()));
		assert_eq!(answer, Err(GitError::ChangedSince));
		assert_eq!(sandbox.staged(&folder, "file"), b"one\n");
		assert_eq!(sandbox.undoable(&folder), Ok(None));
	}

	#[test]
	fn stage_untracked_test_what_something_else_staged_since_the_file_was_shown_is_kept() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("staged elsewhere", &[("file", b"1\n")]);
		fs::write(folder.join("new"), b"seen\n").expect("written");
		let repository = sandbox.open(&folder);
		let shown = smol::block_on(repository.untracked_diff(Path::new("new"))).expect("readable");
		// the file itself is again what was shown, and only the index knows of the other content
		fs::write(folder.join("new"), b"staged and nowhere else\n").expect("written");
		sandbox.git(&folder, &["add", "--all"]);
		fs::write(folder.join("new"), b"seen\n").expect("written");
		let start = sandbox.snapshot(&folder);
		assert_eq!(
			sandbox.apply(&folder, Action::StageUntracked(PathBuf::from("new"), shown)),
			Err(GitError::ChangedSince)
		);
		assert_eq!(sandbox.snapshot(&folder), start);
		assert_eq!(sandbox.staged(&folder, "new"), b"staged and nowhere else\n");
		assert_eq!(sandbox.undoable(&folder), Ok(None));
	}

	#[test]
	fn stage_untracked_test_link_to_exactly_the_text_that_was_shown_is_not_staged_for_the_file() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("linked", &[("file", b"1\n")]);
		let new = folder.join("new");
		// without a line feed at its end, as a version file or a key often is
		fs::write(&new, b"seen").expect("written");
		let repository = sandbox.open(&folder);
		let shown = smol::block_on(repository.untracked_diff(Path::new("new"))).expect("readable");
		fs::remove_file(&new).expect("removed");
		symlink("seen", &new).expect("a link");
		let start = sandbox.snapshot(&folder);
		let result = sandbox.apply(&folder, Action::StageUntracked(PathBuf::from("new"), shown));
		assert_eq!(sandbox.snapshot(&folder), start, "{result:?}");
		assert_eq!(result, Err(GitError::ChangedSince));
	}

	#[test]
	fn stage_untracked_test_file_that_became_a_program_since_it_was_shown_is_not_staged() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("mode", &[("file", b"1\n")]);
		let new = folder.join("new");
		fs::write(&new, b"seen\n").expect("written");
		let repository = sandbox.open(&folder);
		let shown = smol::block_on(repository.untracked_diff(Path::new("new"))).expect("readable");
		Sandbox::make_executable(&new);
		let start = sandbox.snapshot(&folder);
		let result = sandbox.apply(&folder, Action::StageUntracked(PathBuf::from("new"), shown));
		assert_eq!(sandbox.snapshot(&folder), start, "{result:?}");
		assert_eq!(result, Err(GitError::ChangedSince));
	}

	#[test]
	fn stage_untracked_test_unchanged_file_is_staged_whatever_its_name_and_undo_takes_it_out() {
		let sandbox = Sandbox::new();
		let tracked = [("file", &b"1\n"[..]), ("was a folder", b"1\n")];
		let folder = sandbox.committed("names", &tracked);
		// a file where git still tracks what was in a folder of that name
		fs::remove_file(folder.join("was a folder")).expect("removed");
		fs::create_dir(folder.join("was a folder")).expect("a folder");
		sandbox.commit(&folder, "was a folder/inside", "1\n");
		fs::remove_dir_all(folder.join("was a folder")).expect("removed");
		fs::create_dir(folder.join("a folder")).expect("a folder");
		let names = [
			"was a folder",
			"a folder/inside",
			"with space",
			"-dash",
			"line\nbreak",
			"*",
			":(top)file",
			"cafe\u{301}",
			"caf\u{e9}s",
		];
		for name in names {
			fs::write(folder.join(name), b"seen\r\nwithout a line feed").expect("written");
		}
		let repository = sandbox.open(&folder);
		let files = smol::block_on(repository.status()).expect("a status").files;
		let untracked = files.into_iter().filter(|file| file.state == FileState::Untracked);
		let untracked = untracked.map(|file| file.path).collect::<Vec<_>>();
		assert_eq!(untracked.len(), names.len(), "{untracked:?}");
		for path in untracked {
			let start = sandbox.snapshot(&folder);
			let shown = smol::block_on(repository.untracked_diff(&path)).expect("readable");
			assert_eq!(sandbox.apply(&folder, Action::StageUntracked(path.clone(), shown)), Ok(Done::Quietly), "{path:?}");
			let name = path.to_str().expect("text");
			assert_eq!(sandbox.staged(&folder, name), b"seen\r\nwithout a line feed", "{path:?}");
			let title = format!("Stage {name}");
			assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(title)));
			assert_eq!(sandbox.snapshot(&folder), start, "{path:?}");
		}
	}

	#[test]
	fn concludes_something_test_branch_named_like_the_mark_of_a_pick_is_no_pick() {
		for name in ["CHERRY_PICK_HEAD", "REVERT_HEAD"] {
			let sandbox = Sandbox::new();
			let folder = sandbox.committed("named", &[("file", b"one\n")]);
			let branch = Invocation::git(Effect::Writes, &folder, &["branch"]);
			assert!(sandbox.run(branch.operand(name).expect("a name")).succeeded());
			let repository = sandbox.open(&folder);
			assert_eq!(smol::block_on(repository.concludes_something()), Ok(false), "{name}");
			// and a commit is one that can be taken back
			fs::write(folder.join("file"), b"two\n").expect("the file is written");
			smol::block_on(repository.stage(&[Path::new("file")])).expect("staged");
			let committed = smol::block_on(repository.commit("ordinary", SignOff::No, Hooks::Run));
			assert!(matches!(committed, Ok(Done::Committed(_))), "{name}: {committed:?}");
		}
	}

	#[test]
	fn stage_lines_test_line_feed_of_the_last_line_comes_along_and_no_same_line_from_further_up() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("same line", &[("file", b"a\nb")]);
		fs::write(folder.join("file"), b"b\na\nb\nY\n").expect("the file is written");
		let diff = Sandbox::shown(&sandbox.open(&folder), Side::Unstaged, "file");
		let picked = diff.lines(&[(LineKind::Added, b"Y")]);
		assert_eq!(sandbox.apply(&folder, Action::StageLines(diff, picked)), Ok(Done::Widened));
		assert_eq!(String::from_utf8_lossy(&sandbox.staged(&folder, "file")), "a\nb\nY\n");
	}

	#[test]
	fn unstage_lines_test_part_of_a_deletion_does_not_throw_the_staged_link_of_the_same_name_out() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("link for file", &[("file", b"one\ntwo\n")]);
		fs::remove_file(folder.join("file")).expect("removed");
		symlink("staged and nowhere else", folder.join("file")).expect("a link");
		sandbox.git(&folder, &["add", "--all"]);
		fs::remove_file(folder.join("file")).expect("removed");
		symlink("newer", folder.join("file")).expect("a link");
		let staged = smol::block_on(sandbox.open(&folder).diff(Side::Staged, &[Path::new("file")])).expect("a diff");
		assert_eq!(staged.len(), 2, "the deleted file and the new link");
		let deletion = staged.into_iter().find(|file| file.new_path.is_none()).expect("the deleted file");
		let start = sandbox.snapshot(&folder);
		let half = deletion.lines(&[(LineKind::Removed, b"two")]);
		let answer = sandbox.apply(&folder, Action::UnstageLines(deletion, half));
		assert_eq!(sandbox.snapshot(&folder), start, "{answer:?}");
		assert_eq!(answer, Err(GitError::OnlyAsAWhole));
	}

	#[test]
	fn stage_lines_test_line_after_a_last_line_without_the_line_end_of_windows_takes_it_along() {
		// every line of the file ends as on windows, so the change that ends the old last line adds both bytes
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("last line of windows", &[("file", b"a\r\nb")]);
		fs::write(folder.join("file"), b"a\r\nb\r\nY\r\n").expect("written");
		let diff = Sandbox::shown(&sandbox.open(&folder), Side::Unstaged, "file");
		let picked = diff.lines(&[(LineKind::Added, b"Y\r")]);
		let staged = sandbox.apply(&folder, Action::StageLines(diff, picked));
		assert_eq!(String::from_utf8_lossy(&sandbox.staged(&folder, "file")), "a\r\nb\r\nY\r\n", "{staged:?}");
		assert_eq!(staged, Ok(Done::Widened));
	}

	#[test]
	fn unstage_lines_test_every_line_of_a_deletion_does_not_throw_the_staged_link_of_the_same_name_out() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("link for a whole file", &[("file", b"one\ntwo\n")]);
		fs::remove_file(folder.join("file")).expect("removed");
		symlink("staged and nowhere else", folder.join("file")).expect("a link");
		sandbox.git(&folder, &["add", "--all"]);
		let staged = smol::block_on(sandbox.open(&folder).diff(Side::Staged, &[Path::new("file")])).expect("a diff");
		let deletion = staged.into_iter().find(|file| file.new_path.is_none()).expect("the deleted file");
		let start = sandbox.snapshot(&folder);
		let every = deletion.changes();
		let answer = sandbox.apply(&folder, Action::UnstageLines(deletion, every));
		assert_eq!(sandbox.snapshot(&folder), start, "{answer:?}");
		assert_eq!(answer, Err(GitError::OnlyAsAWhole));
	}

	#[test]
	fn unstage_lines_test_lines_of_a_file_that_was_staged_in_place_of_a_link() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("file for link");
		symlink("target", folder.join("file")).expect("a link");
		sandbox.git(&folder, &["add", "--all"]);
		sandbox.git(&folder, &["commit", "--quiet", "--message=start"]);
		fs::remove_file(folder.join("file")).expect("removed");
		fs::write(folder.join("file"), b"one\ntwo\n").expect("written");
		sandbox.git(&folder, &["add", "--all"]);
		let staged = smol::block_on(sandbox.open(&folder).diff(Side::Staged, &[Path::new("file")])).expect("a diff");
		let added = staged.into_iter().find(|file| file.old_path.is_none()).expect("the new file");
		let start = sandbox.snapshot(&folder);
		let one = added.lines(&[(LineKind::Added, b"one")]);
		assert_eq!(sandbox.apply(&folder, Action::UnstageLines(added, one)), Ok(Done::Quietly));
		assert_eq!(sandbox.staged(&folder, "file"), b"two\n");
		assert!(matches!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(_))));
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn unstage_lines_test_every_line_of_a_deleted_link_does_not_throw_the_staged_file_of_the_same_name_out() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("file for a whole link");
		symlink("target", folder.join("file")).expect("a link");
		sandbox.git(&folder, &["add", "--all"]);
		sandbox.git(&folder, &["commit", "--quiet", "--message=start"]);
		fs::remove_file(folder.join("file")).expect("removed");
		fs::write(folder.join("file"), b"staged and nowhere else\n").expect("written");
		sandbox.git(&folder, &["add", "--all"]);
		fs::write(folder.join("file"), b"newer\n").expect("written");
		let staged = smol::block_on(sandbox.open(&folder).diff(Side::Staged, &[Path::new("file")])).expect("a diff");
		let deletion = staged.into_iter().find(|file| file.new_path.is_none()).expect("the deleted link");
		let start = sandbox.snapshot(&folder);
		let every = deletion.changes();
		let answer = sandbox.apply(&folder, Action::UnstageLines(deletion, every));
		assert_eq!(sandbox.snapshot(&folder), start, "{answer:?}");
		assert_eq!(answer, Err(GitError::OnlyAsAWhole));
	}

	#[test]
	fn unstage_lines_test_whole_deletion_keeps_what_is_staged_in_a_folder_of_its_name() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("folder for a whole file", &[("file", b"one\ntwo\n")]);
		fs::remove_file(folder.join("file")).expect("removed");
		fs::create_dir(folder.join("file")).expect("a folder");
		fs::write(folder.join("file/inside"), b"staged and nowhere else\n").expect("written");
		sandbox.git(&folder, &["add", "--all"]);
		fs::write(folder.join("file/inside"), b"newer\n").expect("written");
		let deletion = Sandbox::shown(&sandbox.open(&folder), Side::Staged, "file");
		assert_eq!(deletion.new_path, None, "the deleted file");
		let start = sandbox.snapshot(&folder);
		let every = deletion.changes();
		let answer = sandbox.apply(&folder, Action::UnstageLines(deletion, every));
		assert_eq!(sandbox.snapshot(&folder), start, "{answer:?}");
		assert_eq!(answer, Err(GitError::OnlyAsAWhole));
	}

	#[test]
	fn unstage_lines_test_whole_deletion_keeps_the_file_staged_in_place_of_its_folder() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("file for a whole folder");
		fs::create_dir(folder.join("dir")).expect("a folder");
		fs::write(folder.join("dir/inside"), b"one\ntwo\n").expect("written");
		sandbox.git(&folder, &["add", "--all"]);
		sandbox.git(&folder, &["commit", "--quiet", "--message=start"]);
		fs::remove_dir_all(folder.join("dir")).expect("removed");
		fs::write(folder.join("dir"), b"staged and nowhere else\n").expect("written");
		sandbox.git(&folder, &["add", "--all"]);
		fs::write(folder.join("dir"), b"newer\n").expect("written");
		let deletion = Sandbox::shown(&sandbox.open(&folder), Side::Staged, "dir/inside");
		assert_eq!(deletion.new_path, None, "the deleted file");
		let start = sandbox.snapshot(&folder);
		let every = deletion.changes();
		let answer = sandbox.apply(&folder, Action::UnstageLines(deletion, every));
		assert_eq!(sandbox.snapshot(&folder), start, "{answer:?}");
		assert_eq!(answer, Err(GitError::OnlyAsAWhole));
	}

	impl Sandbox {
		/// the line that git signs a commit off with in the name the sandbox commits under
		fn signed_off_by(&self, folder: &Path) -> String {
			let committer = self.text(folder, &["log", "--format=%cn <%ce>", "-1"]);
			format!("Signed-off-by: {committer}")
		}

		fn last_message(&self, folder: &Path) -> String {
			self.text(folder, &["log", "--format=%B", "-1"])
		}

		fn last_commit(&self, folder: &Path) -> Option<LastCommit> {
			smol::block_on(self.open(folder).last_commit()).expect("the last commit is read")
		}

		/// an amend of the commit that is the last one now, named as the commit area names it after its look
		fn amend(&self, folder: &Path, message: &str, sign_off: SignOff) -> Result<Done, GitError> {
			let last = self.last_commit(folder).expect("a commit to amend");
			self.apply(folder, Action::Amend(String::from(message), sign_off, Hooks::Run, last))
		}
	}

	#[test]
	fn commit_test_sign_off_adds_the_line_once_and_only_when_it_is_asked_for() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("signed off", &[("file", b"1\n")]);
		let line = sandbox.signed_off_by(&folder);
		let stage = |content: &str| {
			fs::write(folder.join("file"), content).expect("the file is written");
			sandbox.git(&folder, &["add", "file"]);
		};
		stage("2\n");
		let start = sandbox.snapshot(&folder);
		let committed = sandbox
			.apply(&folder, Action::Commit(String::from("Subject\n\nBody\n# not a comment\n"), SignOff::Yes, Hooks::Run));
		assert!(matches!(committed, Ok(Done::Committed(_))), "{committed:?}");
		assert_eq!(sandbox.last_message(&folder), format!("Subject\n\nBody\n\n{line}\n# not a comment"));
		// a commit that is signed off is taken back like any other
		assert!(matches!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(_))));
		assert_eq!(sandbox.snapshot(&folder), start);
		// without the tick nothing is added, also not after a commit that had it
		let plain = Action::Commit(String::from("Only a subject"), SignOff::No, Hooks::Run);
		assert!(matches!(sandbox.apply(&folder, plain), Ok(Done::Committed(_))));
		assert_eq!(sandbox.last_message(&folder), "Only a subject");
		// a message that ends with the line already does not get it twice
		stage("3\n");
		let twice = Action::Commit(format!("Subject\n\n{line}\n"), SignOff::Yes, Hooks::Run);
		assert!(matches!(sandbox.apply(&folder, twice), Ok(Done::Committed(_))));
		assert_eq!(sandbox.last_message(&folder), format!("Subject\n\n{line}"));
	}

	#[test]
	fn commit_test_hooks_are_left_out_only_for_the_commit_or_amend_that_asks_for_it() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("unhooked", &[("file", b"1\n")]);
		Sandbox::with_hook(&folder, "pre-commit", "echo not this one >&2; exit 1");
		Sandbox::with_hook(&folder, "commit-msg", "exit 1");
		fs::write(folder.join("file"), "2\n").expect("the file is written");
		sandbox.git(&folder, &["add", "file"]);
		let start = sandbox.snapshot(&folder);
		let commit = |hooks: Hooks| Action::Commit(String::from("Past the hooks"), SignOff::No, hooks);
		// with `--no-verify` in it, as the activity log has every word of a command
		let unverified = || {
			let commands = sandbox.entries().into_iter().map(|entry| entry.command);
			// the commits of the app, and not the ones that set the repository up
			let commands = commands.filter(|command| command.contains("--cleanup=verbatim"));
			let unverified = commands.map(|command| command.contains("--no-verify"));
			unverified.collect::<Vec<_>>()
		};
		let refused = sandbox.apply(&folder, commit(Hooks::Run));
		assert!(matches!(refused, Err(GitError::Refused(_))), "{refused:?}");
		assert_eq!(sandbox.snapshot(&folder), start);
		let committed = sandbox.apply(&folder, commit(Hooks::Skipped));
		assert!(matches!(committed, Ok(Done::Committed(_))), "{committed:?}");
		assert_eq!(sandbox.last_message(&folder), "Past the hooks");
		assert_eq!(unverified(), [false, true]);
		// it is taken back like any other commit
		assert_eq!(
			sandbox.apply(&folder, Action::Undo(None)),
			Ok(Done::Undone(String::from("Commit \u{201c}Past the hooks\u{201d}")))
		);
		assert_eq!(sandbox.snapshot(&folder), start);
		// an amend is turned down by the same hooks, and the one that leaves them out by none
		let old = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		let amend = |hooks: Hooks| {
			let last = sandbox.last_commit(&folder).expect("a commit to amend");
			Action::Amend(String::from("Amended past them"), SignOff::No, hooks, last)
		};
		let refused = sandbox.apply(&folder, amend(Hooks::Run));
		assert!(matches!(refused, Err(GitError::Refused(_))), "{refused:?}");
		assert_eq!(sandbox.text(&folder, &["rev-parse", "HEAD"]), old);
		let amended = sandbox.apply(&folder, amend(Hooks::Skipped));
		assert!(matches!(amended, Ok(Done::Amended(_))), "{amended:?}");
		assert_eq!(sandbox.last_message(&folder), "Amended past them");
		assert_eq!(unverified(), [false, true, false, true]);
		// and the next one meets them again
		fs::write(folder.join("file"), "3\n").expect("the file is written");
		sandbox.git(&folder, &["add", "file"]);
		let refused = sandbox.apply(&folder, commit(Hooks::Run));
		assert!(matches!(refused, Err(GitError::Refused(_))), "{refused:?}");
		assert_eq!(sandbox.last_message(&folder), "Amended past them");
	}

	#[test]
	fn amend_test_sign_off_is_added_to_the_message_of_the_commit_that_takes_its_place() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("amend signed off", &[("file", b"1\n")]);
		let line = sandbox.signed_off_by(&folder);
		let old = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		let amended = sandbox.amend(&folder, "said better", SignOff::Yes);
		assert!(matches!(amended, Ok(Done::Amended(_))), "{amended:?}");
		assert_eq!(sandbox.last_message(&folder), format!("said better\n\n{line}"));
		// amended once more with a message that has the line already, it stays one line
		assert!(matches!(sandbox.amend(&folder, &format!("said best\n\n{line}\n"), SignOff::Yes), Ok(Done::Amended(_))));
		assert_eq!(sandbox.last_message(&folder), format!("said best\n\n{line}"));
		assert_eq!(sandbox.text(&folder, &["rev-list", "--count", "HEAD"]), "1");
		// and both amends are taken back one by one
		for _ in 0..2 {
			assert!(matches!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(_))));
		}
		assert_eq!(sandbox.text(&folder, &["rev-parse", "HEAD"]), old);
		assert_eq!(sandbox.last_message(&folder), "start");
	}

	#[test]
	fn amend_test_commit_that_a_push_sent_since_it_was_asked_about_is_not_replaced_unasked() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("pushed since");
		sandbox.commit(&folder, "file", "mine\n");
		// the commit is mine alone when the button is pressed, and the amend waits for its turn behind a push
		let asked = sandbox.last_commit(&folder).expect("a commit");
		assert_eq!(asked.rewrite, Rewrite::Local);
		assert_eq!(sandbox.push(&folder), Ok(Done::Pushed));
		let amend = |asked: LastCommit| {
			let amend = Action::Amend(String::from("reworded"), SignOff::No, Hooks::Run, asked);
			sandbox.apply(&folder, amend)
		};
		let start = sandbox.snapshot(&folder);
		assert_eq!(amend(asked.clone()), Err(GitError::AmendsAnother));
		assert_eq!(sandbox.snapshot(&folder), start);
		assert_eq!(sandbox.text(&folder, &["rev-parse", "HEAD", "origin/main"]), format!("{0}\n{0}", asked.hash));
		// asked about anew it is a commit of a main branch, and named as that it is replaced
		let pushed = sandbox.last_commit(&folder).expect("a commit");
		assert_eq!(pushed.rewrite, Rewrite::Main(vec![String::from("origin/main")]));
		assert!(matches!(amend(pushed), Ok(Done::Amended(_))));
		assert_eq!(sandbox.last_message(&folder), "reworded");
	}

	#[test]
	fn amend_test_merge_that_a_pull_made_since_it_was_asked_about_is_not_replaced() {
		let sandbox = Sandbox::new();
		let (folder, elsewhere) = sandbox.with_remote("pulled since");
		sandbox.git(&folder, &["config", "pull.rebase", "false"]);
		sandbox.pushed_from(&elsewhere, "file", "theirs\n");
		sandbox.commit(&folder, "untouched", "mine\n");
		// my own commit is the last one when the button is pressed, and the amend waits behind a pull
		let asked = sandbox.last_commit(&folder).expect("a commit");
		let pulled = sandbox.apply(&folder, Action::Pull(PullFrom::default()));
		assert!(matches!(pulled, Ok(Done::Pulled(_))), "{pulled:?}");
		let parents = sandbox.text(&folder, &["log", "-1", "--format=%P"]);
		assert_eq!(parents.split(' ').count(), 2, "a merge of both");
		let start = sandbox.snapshot(&folder);
		let amend = Action::Amend(String::from("mine, reworded"), SignOff::No, Hooks::Run, asked);
		assert_eq!(sandbox.apply(&folder, amend), Err(GitError::AmendsAnother));
		assert_eq!(sandbox.snapshot(&folder), start);
		assert_eq!(sandbox.text(&folder, &["log", "-1", "--format=%P"]), parents);
		// the pull is still the newest thing to take back
		assert_eq!(sandbox.undoable(&folder), Ok(Some(String::from("Pull"))));
	}

	#[test]
	fn amend_test_commit_made_elsewhere_while_the_question_stood_open_is_not_replaced() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("asked");
		// the question about a commit of main is on screen, and a terminal makes a commit meanwhile
		let asked = sandbox.last_commit(&folder).expect("a commit");
		sandbox.commit(&folder, "file", "from a terminal\n");
		fs::write(folder.join("file"), b"staged\n").expect("the file is written");
		sandbox.git(&folder, &["add", "file"]);
		let start = sandbox.snapshot(&folder);
		let amend = Action::Amend(String::from("reworded"), SignOff::No, Hooks::Run, asked);
		assert_eq!(sandbox.apply(&folder, amend), Err(GitError::AmendsAnother));
		assert_eq!(sandbox.snapshot(&folder), start);
		assert_eq!(sandbox.undoable(&folder), Ok(None));
	}

	#[test]
	fn last_commit_test_message_comes_whole_and_there_is_none_before_the_first_commit() {
		let sandbox = Sandbox::new();
		let unborn = sandbox.repository("no commit");
		assert_eq!(sandbox.last_commit(&unborn), None);
		// both lengths of a hash, and a message with lines that look like something else
		for format in ["sha1", "sha256"] {
			let folder = sandbox.root().join(format);
			fs::create_dir(&folder).expect("a new folder");
			let init = Invocation::git(Effect::Writes, &folder, &["init", "--quiet", "--initial-branch=main"]);
			assert!(sandbox.run(init.option("--object-format", format)).succeeded());
			fs::write(folder.join("file"), b"1\n").expect("the file is written");
			sandbox.git(&folder, &["add", "file"]);
			let message = "first line\nstill the first paragraph\n\n# no comment\n\tindented \u{fc}\n";
			let commit = Invocation::git(Effect::Writes, &folder, &["commit", "--quiet", "--cleanup=verbatim"]);
			assert!(sandbox.run(commit.option("--message", message)).succeeded());
			let last = sandbox.last_commit(&folder).expect("a commit");
			assert_eq!(last.hash, sandbox.text(&folder, &["rev-parse", "HEAD"]));
			assert_eq!(last.message, message, "{format}");
			assert_eq!(last.rewrite, Rewrite::Local, "{format}");
		}
	}

	#[test]
	fn last_commit_test_commit_that_a_remote_branch_holds_is_never_called_local() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("pushed");
		// as a clone knows it
		sandbox.git(&folder, &["remote", "set-head", "origin", "main"]);
		let on_main = || Rewrite::Main(vec![String::from("origin/main")]);
		let rewrite = || sandbox.last_commit(&folder).expect("a commit").rewrite;
		// what was pushed to main is the history that everybody builds on
		assert_eq!(rewrite(), on_main());
		// a commit that was not pushed yet is mine alone, also on main
		sandbox.commit(&folder, "file", "mine\n");
		assert_eq!(rewrite(), Rewrite::Local);
		// a new branch that starts at what main has holds no commit of its own yet
		sandbox.git(&folder, &["reset", "--quiet", "--hard", "origin/main"]);
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "topic"]);
		assert_eq!(rewrite(), on_main());
		// a commit that only a branch for one piece of work was pushed with
		sandbox.commit(&folder, "file", "topic\n");
		assert_eq!(rewrite(), Rewrite::Local);
		sandbox.git(&folder, &["push", "--quiet", "origin", "topic"]);
		assert_eq!(rewrite(), Rewrite::Shared(vec![String::from("origin/topic")]));
		// under a name that is no main branch beside a default one of another name
		sandbox.git(&folder, &["checkout", "--quiet", "-B", "master"]);
		assert_eq!(rewrite(), Rewrite::Shared(vec![String::from("origin/topic")]));
		// the same commit under the name of a main branch here
		sandbox.git(&folder, &["checkout", "--quiet", "-B", "main"]);
		assert_eq!(rewrite(), Rewrite::Main(vec![String::from("origin/topic")]));
		// with no branch checked out an amend leaves every branch where it is
		sandbox.git(&folder, &["checkout", "--quiet", "--detach"]);
		assert_eq!(rewrite(), Rewrite::Local);
	}

	#[test]
	fn last_commit_test_branch_that_a_remote_starts_from_is_a_main_branch_under_any_name() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("trunk");
		sandbox.git(&folder, &["remote", "set-head", "origin", "main"]);
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "trunk"]);
		sandbox.commit(&folder, "file", "trunk\n");
		sandbox.git(&folder, &["push", "--quiet", "origin", "trunk"]);
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "work"]);
		let rewrite = || sandbox.last_commit(&folder).expect("a commit").rewrite;
		assert_eq!(rewrite(), Rewrite::Shared(vec![String::from("origin/trunk")]));
		// the remote names the branch that a clone of it starts from
		sandbox.git(&folder, &["remote", "set-head", "origin", "trunk"]);
		assert_eq!(rewrite(), Rewrite::Main(vec![String::from("origin/trunk")]));
		// and where it names none, nobody can say that it is another one
		sandbox.git(&folder, &["remote", "set-head", "origin", "--delete"]);
		assert_eq!(rewrite(), Rewrite::Main(vec![String::from("origin/trunk")]));
	}

	#[test]
	fn last_commit_test_remote_head_that_points_at_a_branch_that_is_gone_stops_no_amend() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("renamed default");
		// the remote renamed its default branch, and a fetch that prunes left the pointer behind
		sandbox.git(&folder, &["symbolic-ref", "refs/remotes/origin/HEAD", "refs/remotes/origin/gone"]);
		let last = smol::block_on(sandbox.open(&folder).last_commit());
		let last = last.expect("the last commit is read").expect("a commit");
		assert_eq!(last.rewrite, Rewrite::Main(vec![String::from("origin/main")]));
	}

	#[test]
	fn amend_test_message_that_is_no_text_is_left_to_git_unless_edited_and_undo_brings_its_bytes_back() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("no text", &[("file", b"1\n")]);
		// git itself writes no such commit, but a repository from elsewhere can hold one
		let mut commit = sandbox.git(&folder, &["cat-file", "commit", "HEAD"]).output;
		commit.truncate(commit.len() - b"start\n".len());
		commit.extend_from_slice(b"caf\xe9\n");
		let options = ["hash-object", "-t", "commit", "-w", "--stdin"];
		let write = Invocation::git(Effect::Writes, &folder, &options).input(commit);
		let hash = sandbox.run(write).output;
		let hash = String::from_utf8_lossy(hash.trim_ascii()).into_owned();
		let update = Invocation::git(Effect::Writes, &folder, &["update-ref", "HEAD"]);
		assert!(sandbox.run(update.operand(hash).expect("a hash")).succeeded());
		let raw = |folder: &Path| {
			let commit = sandbox.git(folder, &["cat-file", "commit", "HEAD"]).output;
			let end = commit.windows(2).position(|two| two == b"\n\n");
			commit[end.expect("an empty line") + 2..].to_vec()
		};
		assert_eq!(raw(&folder), b"caf\xe9\n");
		fs::write(folder.join("file"), b"2\n").expect("written");
		sandbox.git(&folder, &["add", "file"]);
		let start = sandbox.snapshot(&folder);
		let last = sandbox.last_commit(&folder).expect("a commit");
		let edited = format!("{}, said better", last.message.trim_end());
		for (message, stored) in [
			// git reads the byte as the letter it is in the encoding of old tools, as in an amend in a terminal
			(last.message.as_str(), "caf\u{e9}\n"),
			// an edited message is what i saw when i pressed commit, with the sign for the byte still in it
			(edited.as_str(), "caf\u{fffd}, said better\n"),
		] {
			let amended = sandbox.amend(&folder, message, SignOff::No);
			assert!(matches!(amended, Ok(Done::Amended(_))), "{amended:?}");
			assert_eq!(raw(&folder), stored.as_bytes());
			assert_eq!(sandbox.text(&folder, &["show", "HEAD:file"]), "2");
			assert!(matches!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(_))));
			assert_eq!(raw(&folder), b"caf\xe9\n");
			assert_eq!(sandbox.snapshot(&folder), start);
		}
	}

	#[test]
	fn last_commit_test_main_of_a_remote_whose_branches_are_kept_under_another_name_is_a_main_branch() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("placed");
		// the remote is called origin, and its branches are kept in a folder that is not
		sandbox.git(&folder, &["config", "remote.origin.fetch", "+refs/heads/*:refs/remotes/company/*"]);
		sandbox.git(&folder, &["fetch", "--quiet"]);
		sandbox.git(&folder, &["update-ref", "-d", "refs/remotes/origin/main"]);
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "topic"]);
		assert_eq!(
			sandbox.last_commit(&folder).expect("a commit").rewrite,
			Rewrite::Main(vec![String::from("company/main")])
		);
	}

	#[test]
	fn last_commit_test_default_branch_that_is_kept_under_another_name_than_its_remote_is_a_main_branch() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_branches_under_another_name("placed default");
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "work"]);
		let names = || vec![String::from("company/trunk")];
		for (default, expected) in
			[("refs/remotes/company/main", Rewrite::Shared(names())), ("refs/remotes/company/trunk", Rewrite::Main(names()))]
		{
			sandbox.git(&folder, &["symbolic-ref", "refs/remotes/company/HEAD", default]);
			let last = sandbox.last_commit(&folder).expect("a commit");
			assert_eq!(last.rewrite, expected, "{default}");
		}
	}
}
