use {
	super::{
		Done, Field, GitError, IndexEntry, IndexPath, Repository, StagedPath, Unreadable, Upto, Warnings,
		discarding::Glance,
	},
	crate::{
		command::{Effect, Invocation},
		undo::{Entry, FileCopy, JournalError, Kind, ListedStash, Own, State, WorkingCopy},
	},
	serde::{Deserialize, Serialize},
	std::{
		collections::{BTreeMap, BTreeSet},
		ffi::{OsStr, OsString},
		fs::{self, Metadata},
		io::ErrorKind,
		iter,
		os::unix::{
			ffi::{OsStrExt, OsStringExt},
			fs::MetadataExt,
		},
		path::{Path, PathBuf},
		slice,
		sync::{Arc, OnceLock},
		time::SystemTime,
	},
};

/// one file of a stash
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StashedFile {
	pub path: PathBuf,
	/// the name that a renamed file had before, which goes when the new one comes
	pub renamed_from: Option<PathBuf>,
	/// whether git didn't track it when it was put aside
	pub untracked: bool,
}

/// changes that were put aside, as the list of stashes shows them, the newest first
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stash {
	/// the commit that holds the changes, which stays the same while the place in the list moves
	pub commit: String,
	/// what git wrote down for it, such as `On main: half an idea`
	pub message: OsString,
	/// when it was put aside, in seconds since 1970
	pub when: Option<i64>,
}

impl Stash {
	/// one line per stash with a zero byte between its parts, and the date last, so that no text of mine stands
	/// right before a line feed
	const LIST: [&'static str; 5] = [
		"stash",
		"list",
		"--format=%H%x00%gs%x00%ct",
		// my own settings can add signature checks to the output or change its encoding
		"--no-show-signature",
		"--encoding=UTF-8",
	];

	pub fn parse(output: &[u8]) -> Option<Vec<Self>> {
		let lines = output.split(|byte| *byte == b'\n').filter(|line| !line.is_empty());
		let stashes = lines.map(|line| {
			let fields = line.split(|byte| *byte == 0).collect::<Vec<_>>();
			let [commit, message, when] = fields[..] else {
				return None;
			};
			Some(Self {
				commit: Field::hash(commit)?,
				message: OsString::from_vec(message.to_vec()),
				when: Field::seconds(when),
			})
		});
		stashes.collect()
	}
}

impl Repository {
	/// what was put aside in this repository, the newest first
	pub async fn stashes(&self) -> Result<Vec<Stash>, GitError> {
		let list = Invocation::git(Effect::Reads, &self.folder, &Stash::LIST);
		let output = Self::read(&self.runner, list, Warnings::SpoilTheAnswer).await?;
		Stash::parse(&output).ok_or(GitError::Unreadable(Unreadable::Stashes))
	}

	/// the stashes in the form the undo journal compares
	pub(super) async fn stash_list(&self) -> Result<Vec<ListedStash>, GitError> {
		let stashes = self.stashes().await?;
		let listed = stashes.into_iter().map(|stash| ListedStash { commit: stash.commit, words: stash.message.into_vec() });
		Ok(listed.collect())
	}

	/// puts every change aside as a stash, or the changes of some files, and leaves those as the commit has them
	/// a stash holds a file the way git keeps it, so the bytes of every file that git clears away are kept for the
	/// undo before it runs
	pub(super) async fn save_stash(&self, message: &str, untracked: bool, paths: &[PathBuf]) -> Result<Done, GitError> {
		let picked = self.picked(paths).await?;
		if !paths.is_empty() && picked.tracked.is_empty() && picked.untracked.is_empty() {
			return Ok(Done::NothingStashed);
		}
		let untracked = untracked || !picked.untracked.is_empty();
		if self.commit_id().await?.is_none() {
			if !untracked && self.tracked().await?.is_empty() {
				return Ok(Done::NothingStashed);
			}
			// there is no commit to go back to, which git has its own words for
			let refused = Invocation::git(Effect::Writes, &self.folder, &["stash", "create"]);
			self.succeed(refused).await?;
		}
		let tracked = match paths {
			[] => &[PathBuf::from(".")][..],
			_ => &picked.tracked,
		};
		// every file goes back to what the commit has, as in a discard of everything, and what stands in the way of
		// one goes without a word, also where no stash holds it, so it is copied as well
		let (mut cleared, mut in_the_way) = self.cleared_by(tracked, Upto::Commit).await?;
		// git keeps a file that a folder took the place of in its stash as if it were still there, so no stash
		// could bring that folder back
		let in_its_place = |path: &&PathBuf| {
			let mut above = path.ancestors().skip(1);
			above.any(|above| cleared.contains(above))
		};
		if let Some(path) = in_the_way.iter().find(in_its_place) {
			return Err(GitError::UntrackedInTheWay(path.clone()));
		}
		self.can_all_be_copied(&in_the_way)?;
		// a file that is only changed in the index is written anew as well
		let mut unstaged = Vec::new();
		for some in tracked.chunks(Self::PATHS_AT_ONCE) {
			unstaged.extend(self.differing_from(&[], some).await?);
		}
		let gone = unstaged.iter();
		let gone = gone.filter(|file| file.ends_as_nothing() && !cleared.contains(&file.path));
		let gone = gone.map(|file| file.path.as_os_str().as_bytes().to_vec());
		let gone = gone.collect();
		cleared.extend(unstaged.into_iter().map(|file| file.path));
		if !paths.is_empty() {
			in_the_way.retain(|path| !picked.untracked.contains(path));
			cleared.extend(picked.untracked.iter().cloned());
		} else if untracked {
			let others = ["ls-files", "--others", "--exclude-standard", "-z"];
			let others = Invocation::git(Effect::Reads, &self.folder, &others);
			let others = Self::read(&self.runner, others, Warnings::SpoilTheAnswer).await?;
			let others = Self::paths_in(&others);
			in_the_way.retain(|path| !others.contains(path));
			cleared.extend(others);
		}
		cleared.extend(in_the_way.iter().cloned());
		// what the disk says about each file, before its bytes are named and copied, which takes its time
		// git puts nothing aside from a repository of its own, such as a submodule, and the disk says that its
		// folder changed whenever something is made in it
		let is_inside = |path: &&PathBuf| self.folder.join(path).join(".git").exists();
		let watched = Vec::from_iter(cleared.iter().filter(|path| !is_inside(path)));
		let glanced = self.glances(watched.iter().copied());
		let before = State::Stashes {
			list: self.stash_list().await?,
			copies: self.copies(cleared.clone()).await?,
			gone,
			// a merge that waits goes on waiting while only some files are cleared
			waiting: match paths {
				[] => self.waits_for_a_commit().await?,
				_ => Vec::new(),
			},
			in_the_way: Self::as_names(&in_the_way),
		};
		let title = String::from("Save stash");
		let save = async {
			// a file that was written since holds bytes that are in no copy, which the stash would take along, and
			// an undo would give the file the older ones
			if self.written_since(watched.iter().copied(), &glanced).is_some() {
				return Err(GitError::ChangedSince);
			}
			match paths {
				[] => self.stash_all(message, untracked).await,
				_ => self.stash_some(message, &picked).await,
			}
		};
		let entry = self.change(Kind::Stashed, title, before, save).await?;
		Ok(entry.map_or(Done::NothingStashed, Done::Stashed))
	}

	/// puts every change aside with git's own command
	async fn stash_all(&self, message: &str, untracked: bool) -> Result<(), GitError> {
		// git names every file to itself with a sign that means the top folder, which it must not take by the
		// letter
		let options = [
			&["--no-literal-pathspecs", "stash", "push", "--quiet"][..],
			if untracked { &["--include-untracked"] } else { &[] },
		]
		.concat();
		let mut save = Invocation::git(Effect::Writes, &self.folder, &options);
		if !message.trim().is_empty() {
			save = save.option("--message", message);
		}
		self.written_by_git(save).await
	}

	/// sorts the names of some files by what git has to be told about each when they are put aside
	async fn picked(&self, paths: &[PathBuf]) -> Result<Picked, GitError> {
		let mut picked = Picked::default();
		if paths.is_empty() {
			return Ok(picked);
		}
		let listed = self.index_paths(&IndexPath::LIST).await?;
		// every path of the index with whether it is a submodule there, which a folder on disk doesn't tell
		let listed = listed.iter().map(|listed| {
			let mut entries = listed.entries.iter();
			let is_submodule = entries.any(|entry| entry.mode == IndexEntry::SUBMODULE);
			(Self::path(&listed.path), is_submodule)
		});
		let listed = listed.collect::<BTreeMap<_, _>>();
		// without a commit, or with a conflict, git refuses the stash itself
		let mut staged = BTreeMap::new();
		if self.commit_id().await?.is_some()
			&& let Some(index) = self.index_tree().await?
		{
			for file in self.differing_from(&["HEAD", &index], &[]).await? {
				let is_submodule = file.is_submodule();
				staged.insert(file.path, is_submodule);
			}
		}
		for path in paths {
			let on_disk = self.folder.join(path).symlink_metadata();
			// a folder that git shows as one file is a repository of its own, which no stash holds, and a name that
			// the index let go of leads to the file that was renamed in its letters alone on this disk
			let is_file = on_disk.is_ok_and(|file| !file.is_dir()) && (listed.contains_key(path) || self.is_listed(path));
			// a submodule is a repository of its own, which git leaves as it is in a stash of everything too, and
			// one that is staged as gone is known by the commit alone
			if !is_file && listed.get(path).or(staged.get(path)) == Some(&true) {
				continue;
			}
			let is_staged = staged.remove(path).is_some();
			let is_listed = listed.contains_key(path);
			if is_listed || is_staged {
				picked.tracked.push(path.clone());
			}
			if is_staged && !is_listed {
				picked.gone.push(path.clone());
			}
			if !is_listed && is_file {
				picked.untracked.push(path.clone());
			}
			if is_listed || is_file {
				picked.named.push(path.clone());
			}
		}
		// a name that is staged as gone comes back as a file, for which git clears the folder that took its place
		// with every file in it, and no stash holds the ones that were not picked
		let chosen = paths.iter().map(PathBuf::as_path);
		let chosen = chosen.collect::<BTreeSet<_>>();
		let gone = picked.gone.iter().map(PathBuf::as_path);
		let gone = gone.collect::<BTreeSet<_>>();
		let is_cleared = |path: &&PathBuf| {
			let mut above = path.ancestors().skip(1);
			!chosen.contains(path.as_path()) && above.any(|above| gone.contains(above))
		};
		if let Some(path) = listed.keys().find(is_cleared) {
			return Err(GitError::UntrackedInTheWay(path.clone()));
		}
		// and a file or a link that took the place of the folder of a picked name goes for that folder
		let above = picked.tracked.iter().flat_map(|path| path.ancestors().skip(1));
		let above = above.collect::<BTreeSet<_>>();
		let took_the_place = |path: &&Path| {
			let on_disk = self.folder.join(path).symlink_metadata();
			!chosen.contains(path) && on_disk.is_ok_and(|file| !file.is_dir())
		};
		if let Some(path) = above.into_iter().find(took_the_place) {
			return Err(GitError::UntrackedInTheWay(path.to_path_buf()));
		}
		// no index holds a file and a folder of one name, so taking back what is staged as gone below a picked file
		// would push that file out of it, and git puts the folder aside with the name anyway
		// the same goes for a name that is staged as gone and whose place the folder of a picked file took
		let files = picked.named.iter().map(PathBuf::as_path);
		let files = files.collect::<BTreeSet<_>>();
		let folders = files.iter().flat_map(|path| path.ancestors().skip(1));
		let folders = folders.collect::<BTreeSet<_>>();
		let goes_along = |path: &PathBuf| {
			let mut above = path.ancestors().skip(1);
			let is_gone = !listed.contains_key(path);
			is_gone && folders.contains(path.as_path()) || above.any(|above| files.contains(above))
		};
		let (along, others) = staged.into_keys().partition::<Vec<_>, _>(goes_along);
		picked.others = others;
		// what is staged below a file that git doesn't track has to go from my own index as well
		let over = along.iter().flat_map(|path| path.ancestors().skip(1));
		let over = over.collect::<BTreeSet<_>>();
		let untracked = picked.untracked.iter();
		let untracked = untracked.filter(|path| over.contains(path.as_path()));
		picked.tracked.extend(untracked.cloned());
		Ok(picked)
	}

	/// puts the changes of some files aside with git's own command
	/// that one takes along what is staged of every other file as well, and stops at a name that is staged as gone, as
	/// the old one of a rename, so it goes by an index of the app's own in which nothing else is staged
	async fn stash_some(&self, message: &str, picked: &Picked) -> Result<(), GitError> {
		let own = self.with_own_index()?;
		let own = &own.repository;
		if !picked.others.is_empty() {
			let options = [&["reset", "--quiet"][..], &Self::NAMES_ON_THE_INPUT].concat();
			let reset = Invocation::git(Effect::Writes, &self.folder, &options);
			own.succeed(reset.input(Self::names(&picked.others))).await?;
		}
		let options = [
			&["stash", "push", "--quiet"][..],
			match (&picked.named[..], &picked.untracked[..]) {
				// without a name git would take every file, and what is staged as gone is all there is
				([], _) => &["--staged"],
				(_, []) => &Self::NAMES_ON_THE_INPUT,
				_ => &["--include-untracked", Self::NAMES_ON_THE_INPUT[0], Self::NAMES_ON_THE_INPUT[1]],
			},
		]
		.concat();
		let mut save = Invocation::git(Effect::Writes, &self.folder, &options);
		if !message.trim().is_empty() {
			save = save.option("--message", message);
		}
		own.written_by_git(save.input(Self::names(&picked.named))).await?;
		if picked.tracked.is_empty() {
			return Ok(());
		}
		// my own index still has the files as they were, and the ones that were staged as gone are not back yet
		for (how, names) in
			[(&["reset", "--quiet"][..], &picked.tracked), (&["restore", "--quiet", "--worktree"], &picked.gone)]
		{
			if !names.is_empty() {
				let options = [how, &Self::NAMES_ON_THE_INPUT].concat();
				let back = Invocation::git(Effect::Writes, &self.folder, &options);
				self.written_by_git(back.input(Self::names(names))).await?;
			}
		}
		Ok(())
	}

	/// runs a command that writes files, one of which can be a file that the settings of the repository read in,
	/// and git compares content from there on
	async fn written_by_git(&self, command: Invocation) -> Result<(), GitError> {
		let written = self.succeed(command).await;
		self.check_programs().await?;
		written.map(drop)
	}

	/// what git keeps of a merge, a pick or a revert that waits for its commit
	/// clearing the files ends it, and so does staging again what a stash had staged
	async fn waits_for_a_commit(&self) -> Result<Vec<(String, Vec<u8>)>, GitError> {
		let mut waiting = Vec::new();
		for pick in State::PICKS {
			if self.waits(pick).await?
				&& let Some(commit) = self.commit_of(pick.as_bytes()).await?
			{
				waiting.push((String::from(pick), commit.into_bytes()));
			}
		}
		for name in State::WAITING {
			match fs::read(self.git_directory.join(name)) {
				Ok(content) => waiting.push((String::from(name), content)),
				Err(error) if error.kind() == ErrorKind::NotFound => {}
				Err(error) => return Err(GitError::FileUnreadable(error.kind())),
			}
		}
		Ok(waiting)
	}

	/// has a merge, a pick or a revert wait for its commit again
	/// each of its files is there whole or not at all, so one that stopped halfway shows as a part of what waited
	async fn wait_again(&self, waiting: &[(String, Vec<u8>)]) -> Result<(), GitError> {
		for (name, content) in waiting {
			if State::PICKS.contains(&name.as_str()) {
				// git keeps these two where it keeps its references, which is not always a file
				let wait = ["update-ref", "--no-deref"];
				let wait = Invocation::git(Effect::Writes, &self.folder, &wait).operand(name)?;
				self.succeed(wait.operand(OsStr::from_bytes(content))?).await?;
				continue;
			}
			let seen = Glance::at(&self.git_directory.join(name));
			let (folder, name) = (&self.git_directory, Path::new(name));
			Self::replace(folder, name, content.clone(), Some(0o644), seen).await?;
		}
		Ok(())
	}

	/// makes the index go from one tree to another without a look at the files, where it may be at either for each
	/// name that differs, and what is staged under any other name stays
	pub(super) async fn step_index(&self, from: &str, to: &str) -> Result<(), GitError> {
		let step = Invocation::git(Effect::Writes, &self.folder, &["read-tree", "-i", "-m"]);
		self.succeed(step.operand(from)?.operand(to)?).await.map(drop)
	}

	/// gives the files that came back from a stash the bytes that they had on disk when they were put aside,
	/// where git keeps other bytes of them
	async fn give_bytes_back(&self, id: u64, stash: &str, copies: &[FileCopy]) -> Result<(), GitError> {
		// every copy is of a file that the stash wrote, and each goes with its place in the list
		let wanted = copies.iter().enumerate().collect::<Vec<_>>();
		// a file that git didn't track is in a commit of its own behind the stash
		for tree in [String::from(stash), format!("{stash}^3")] {
			self.restore_copies(id, &tree, &wanted).await?;
		}
		Ok(())
	}

	/// has git write the files of a stash that were on disk when they were put aside and are not there now that
	/// the stash is back
	/// git leaves out a file that a sparse checkout doesn't show, also one that i had on disk and worked on all
	/// the same, and what such a file held would be in the stash alone, which then leaves the list
	async fn write_left_out(&self, stash: &str, copies: &[FileCopy]) -> Result<(), GitError> {
		let gone = copies.iter().map(|copy| Self::path(&copy.path));
		let gone = gone.filter(|path| self.folder.join(path).symlink_metadata().is_err());
		let gone = gone.collect::<Vec<_>>();
		if gone.is_empty() {
			return Ok(());
		}
		self.write_from(stash, &gone).await
	}

	/// has git write files as a tree has them, also ones that a sparse checkout doesn't show
	async fn write_from(&self, tree: &str, files: &[PathBuf]) -> Result<(), GitError> {
		let options =
			[&["restore", "--quiet", "--worktree", "--ignore-skip-worktree-bits"][..], &Self::NAMES_ON_THE_INPUT].concat();
		let write = Invocation::git(Effect::Writes, &self.folder, &options).option("--source", tree);
		self.succeed(write.input(Self::names(files))).await.map(drop)
	}

	/// brings the changes of a stash back into the files, and what was staged into the index where that is asked
	/// for, and deletes the stash afterwards where that is asked for and everything fit
	pub(super) async fn apply_stash(&self, stash: &str, staged: bool, delete: bool) -> Result<Done, GitError> {
		let listed = self.in_the_list(stash).await?;
		let title = String::from("Apply stash");
		self.bring_in(listed, staged, delete, title).await
	}

	/// brings the changes of one file of a stash back into the files, and leaves the stash in the list
	/// git only applies a whole stash, so it gets one that holds nothing but this file
	pub(super) async fn apply_stashed_file(&self, stash: &str, file: &StashedFile) -> Result<Done, GitError> {
		let listed = self.in_the_list(stash).await?;
		let title = format!("Apply stashed changes in {}", file.path.display());
		let alone = ListedStash { commit: self.one_of_stash(stash, file).await?, ..listed };
		self.bring_in(alone, false, false, title).await
	}

	async fn in_the_list(&self, stash: &str) -> Result<ListedStash, GitError> {
		let mut listed = self.stash_list().await?.into_iter();
		let listed = listed.find(|listed| listed.commit == stash);
		listed.ok_or(GitError::NoSuchStash)
	}

	/// makes a stash of one file of another stash, which is on no list and goes with the undo entry that keeps it
	async fn one_of_stash(&self, stash: &str, file: &StashedFile) -> Result<String, GitError> {
		let saved_on = self.resolved(OsStr::new(&format!("{stash}^1"))).await?;
		let own = self.with_own_index()?;
		let own = &own.repository;
		let read = |options| Invocation::git(Effect::Writes, &self.folder, options);
		let (start, from) = match file.untracked {
			// git keeps these in a commit of their own, which holds nothing else
			true => (read(&["read-tree", "--empty"]), format!("{stash}^3")),
			false => (read(&["read-tree"]).operand(&saved_on)?, String::from(stash)),
		};
		own.succeed(start).await?;
		let options =
			[&["restore", "--quiet", "--staged", "--ignore-skip-worktree-bits"][..], &Self::NAMES_ON_THE_INPUT].concat();
		let take = Invocation::git(Effect::Writes, &self.folder, &options).option("--source", from);
		let names = file.renamed_from.iter().chain([&file.path]).cloned();
		own.succeed(take.input(Self::names(&names.collect::<Vec<_>>()))).await?;
		let changed = own.index_tree().await?;
		let changed = changed.ok_or(GitError::Unreadable(Unreadable::Index))?;
		// a stash stands on the commit that it was made on and on one with what was staged, which is nothing here
		let unchanged = self.tree_of(&saved_on).await?;
		let staged = self.keeper(&unchanged, &[&saved_on]).await?;
		match file.untracked {
			true => {
				let beside = self.keeper(&changed, &[]).await?;
				self.keeper(&unchanged, &[&saved_on, &staged, &beside]).await
			}
			false => self.keeper(&changed, &[&saved_on, &staged]).await,
		}
	}

	/// what the index and the files held is saved first, as for a discard
	async fn bring_in(&self, listed: ListedStash, staged: bool, delete: bool, title: String) -> Result<Done, GitError> {
		let stash = &listed.commit.clone();
		let [tracked, beside] = self.written_by_stash(stash).await?;
		let mut tracked = self.moved_along(stash, tracked).await?;
		tracked.extend(self.tracked_in_the_way(tracked.union(&beside)).await?);
		let written = Vec::from_iter(tracked.iter().cloned());
		self.looks_at(&written).await?;
		let in_the_way = self.untracked_under(&written).await?;
		self.can_all_be_copied(&in_the_way)?;
		// a file that stands where the stash has one that git didn't track is mine, and git leaves it alone
		let is_mine = |path: &&PathBuf| {
			let on_disk = self.folder.join(path).symlink_metadata();
			on_disk.is_ok_and(|file| file.is_file())
		};
		let mine = beside.iter().filter(is_mine).cloned().collect();
		// git writes none of the files that it didn't track where something stands in their place
		let (left, free) = beside.iter().cloned().partition::<Vec<_>, _>(|path| self.is_taken(path));
		// the bytes of every file that the stash writes are named and kept, also of one that is no changed file
		// to git, where a filter of the repository or its rules for line ends hide what i wrote
		// and so are those of the files that git doesn't track there, of which it writes over an ignored one
		let written = tracked.into_iter().chain(beside);
		let written = Vec::from_iter(written.chain(in_the_way.iter().cloned()));
		// an undo writes these files alone, because one that i save meanwhile and the stash doesn't have is mine
		// what is staged can have names that the files of the stash have not, as after a rename in the letters alone
		let mut named = written.clone();
		if staged {
			let (saved_on, index) = (format!("{stash}^1"), format!("{stash}^2"));
			let index = self.differing_in(saved_on, index, &["--ignore-submodules=all"]);
			named.extend(Self::paths_in(&index.await?));
		}
		let own = Some(Own::Files(Self::as_names(&named)));
		let glanced = self.glances(&named);
		let counting = self.counting(stash, &mine).await?;
		let files = State::WorkingCopy(counting.repository.saved(written).await?);
		let in_the_way = Self::as_names(&in_the_way);
		let before = self.applied(listed, files, in_the_way).await?;
		// git refuses at a conflict that is there already, and has brought back nothing then
		let in_conflict = matches!(before, State::Applied { index: None, .. });
		let mut conflicted = false;
		let ended = OnceLock::new();
		let apply = async {
			let verb = if delete { "pop" } else { "apply" };
			let options = [&["stash", verb, "--quiet"][..], if staged { &["--index"] } else { &[] }].concat();
			// unless it is told to be quiet, git ends with a status, and for that it runs programs which a file of
			// the stash can have named just now
			let apply = Invocation::git(Effect::Writes, &self.folder, &options);
			// git only deletes a stash that is named by its place, which is looked up at the last moment
			let apply = if delete {
				apply.operand(format!("stash@{{{}}}", self.listed_stash(stash).await?))?
			} else {
				apply.operand(stash)?
			};
			// what was saved since is in no copy, and an undo would write the older content over it
			if self.written_since(&named, &glanced).is_some() {
				return Err(GitError::ChangedSince);
			}
			let applied = self.succeed(apply).await.map(drop);
			// the look at the index takes its time, and an editor can save a file meanwhile
			ended.get_or_init(SystemTime::now);
			// git says no where a change did not fit, and has merged the files that it tracks all the same, while it
			// may have left out ones that it doesn't track
			conflicted = !in_conflict && matches!(applied, Err(GitError::Refused(_))) && self.index_tree().await?.is_none();
			if conflicted { Ok(()) } else { applied }
		};
		// kept off the stack like every change
		let applied = self.change_until(Kind::Applied, title, before, own, &ended, apply);
		let entry = Box::pin(applied).await?;
		Ok(match entry {
			Some(entry) if conflicted => {
				// git writes every one that it can, and one that it could not write is not there either
				let skipped = free.into_iter().filter(|path| !self.is_taken(path));
				Done::AppliedWithConflicts { entry, files: Vec::new(), left, skipped: skipped.collect() }
			}
			Some(entry) => Done::Applied(entry),
			None => Done::Quietly,
		})
	}

	/// everything that applying a stash changes, with the files as an index of the app's own counts them
	async fn applied(&self, stash: ListedStash, files: State, in_the_way: Vec<Vec<u8>>) -> Result<State, GitError> {
		Ok(State::Applied {
			files: Box::new(files),
			index: self.index_tree().await?,
			entries: self.name_of_entries().await?,
			is_listed: self.stash_list().await?.contains(&stash),
			stash,
			waiting: self.waits_for_a_commit().await?,
			in_the_way,
		})
	}

	/// a name for everything that the index lists, a conflict included
	async fn name_of_entries(&self) -> Result<String, GitError> {
		let entries = Invocation::git(Effect::Reads, &self.folder, &IndexPath::LIST);
		let entries = Self::read(&self.runner, entries, Warnings::SpoilTheAnswer).await?;
		let name = Invocation::git(Effect::Reads, &self.folder, &["hash-object", "--stdin"]);
		let name = Self::read(&self.runner, name.input(entries), Warnings::SpoilTheAnswer).await?;
		Ok(String::from_utf8_lossy(name.trim_ascii_end()).into_owned())
	}

	/// some paths as an undo entry holds them
	pub(super) fn as_names(paths: &[PathBuf]) -> Vec<Vec<u8>> {
		let names = paths.iter();
		names.map(|path| path.as_os_str().as_bytes().to_vec()).collect()
	}

	/// the files among some that still hold what their copies hold
	pub(super) async fn as_copied(&self, names: &[Vec<u8>], copies: &[FileCopy]) -> Result<Vec<Vec<u8>>, GitError> {
		if names.is_empty() {
			return Ok(Vec::new());
		}
		let now = self.copies(names.iter().map(|name| Self::path(name)).collect());
		let now = now.await?;
		let is = |copy: &FileCopy| (copy.path.clone(), (copy.bytes.clone(), copy.mode));
		let now = now.iter().map(is).collect::<BTreeMap<_, _>>();
		let copies = copies.iter().map(is).collect::<BTreeMap<_, _>>();
		let same = |name: &&Vec<u8>| now.get(*name).is_some_and(|now| copies.get(*name) == Some(now));
		Ok(names.iter().filter(same).cloned().collect())
	}

	/// the files that a save cleared away, that a stash was written over, that had changes before a discard or that
	/// were in conflict before they were resolved, and that don't hold on disk what their copies hold
	/// a save is asked about also where the list of stashes is as it was, because git gives a file back the way it
	/// keeps it
	pub(super) async fn not_as_copied(&self, before: &State) -> Result<BTreeSet<PathBuf>, GitError> {
		let copies = match before {
			State::Stashes { .. } | State::Applied { .. } | State::WorkingCopy(_) | State::Index { .. } => before.copies(),
			_ => return Ok(BTreeSet::new()),
		};
		let names = copies.iter().map(|copy| copy.path.clone());
		let names = names.collect::<Vec<_>>();
		let held = self.as_copied(&names, copies).await?;
		let held = held.into_iter().collect::<BTreeSet<_>>();
		let other = names.iter().filter(|name| !held.contains(*name));
		Ok(other.map(|name| Self::path(name)).collect())
	}

	/// the files that git wrote over or cleared away without a word and that are still to be written again, once
	/// it is sure that they can be
	async fn to_write_again(&self, entry: &Entry, after: &State, now: &State) -> Result<BTreeSet<PathBuf>, GitError> {
		let taken = entry.before.written_over_in(after);
		let mut missing = entry.before.written_over_in(now);
		missing.retain(|path| taken.contains(path));
		let copies = entry.before.copies().iter().enumerate();
		let copies = copies.filter(|(_, copy)| missing.contains(&Self::path(&copy.path)));
		if !self.holds_copies(entry.id, &copies.collect::<Vec<_>>()).await? {
			return Err(GitError::UndoStale(entry.title.clone()));
		}
		let names = Self::names(&missing);
		match self.untracked_at(names).await?.into_iter().next() {
			Some(path) => Err(GitError::UntrackedInTheWay(path)),
			None => Ok(missing),
		}
	}

	/// writes files again from their copies, once nothing of git stands in their place anymore, and what
	/// somebody put there since stays
	async fn write_again(&self, entry: &Entry, missing: &BTreeSet<PathBuf>) -> Result<(), GitError> {
		for (number, copy) in entry.before.copies().iter().enumerate() {
			let path = Self::path(&copy.path);
			if missing.contains(&path) {
				let content = Self::content_of(&self.journal().copy(entry.id, number)).await?;
				let nothing = Glance::NOTHING;
				Self::replace(&self.folder, &path, content, copy.mode, nothing).await?;
			}
		}
		Ok(())
	}

	/// what a recorded state of an applied stash describes, as it is now
	pub(super) async fn applied_like(
		&self,
		stash: &ListedStash,
		files: &State,
		in_the_way: &[Vec<u8>],
	) -> Result<State, GitError> {
		let State::WorkingCopy(recorded) = files else {
			return Err(GitError::Journal(JournalError::Damaged));
		};
		let in_the_way = self.as_copied(in_the_way, &recorded.copies).await?;
		// a file that git tracks by now is the one that the stash brought, also where it holds what mine held
		let untracked = self.untracked_at(in_the_way.join(&0)).await?;
		let in_the_way = in_the_way.into_iter();
		let in_the_way = in_the_way.filter(|name| untracked.contains(&Self::path(name)));
		let counting = self.counting(&stash.commit, &Self::copied(files)).await?;
		let mut files = counting.repository.working_copy_like(recorded).await?;
		// git has no look at a file of mine that it doesn't track, and one that is as it was is said to be, or a
		// refusal that moved nothing would pass for a change
		let seen = files.copies.iter().map(|copy| &copy.path);
		let seen = seen.collect::<BTreeSet<_>>();
		let names = recorded.copies.iter().map(|copy| &copy.path);
		let names = names.filter(|name| !seen.contains(name)).cloned();
		let names = names.collect::<Vec<_>>();
		let names = self.as_copied(&names, &recorded.copies).await?;
		let as_it_was = recorded.copies.iter();
		let as_it_was = as_it_was.filter(|copy| names.contains(&copy.path));
		files.copies.extend(as_it_was.cloned());
		files.copies.sort_by_key(|copy| Self::path(&copy.path));
		let files = State::WorkingCopy(files);
		self.applied(stash.clone(), files, in_the_way.collect()).await
	}

	/// the files that an entry holds copies of, which for an applied stash are the ones that stood on disk
	pub(super) fn copied(before: &State) -> BTreeSet<PathBuf> {
		let copies = before.copies().iter();
		copies.map(|copy| Self::path(&copy.path)).collect()
	}

	/// this repository with an index of the app's own, a copy of the one that it goes by
	pub(super) fn with_own_index(&self) -> Result<OwnIndex, GitError> {
		let mine = || self.git_directory.join("index");
		let index = self.runner.index().map_or_else(mine, Path::to_path_buf);
		let index = self.journal().copied_index(&index)?;
		Ok(OwnIndex { repository: Self { runner: Arc::new(self.runner.with_index(&index)), ..self.clone() }, index })
	}

	/// this repository with an index of the app's own, a copy of mine that also counts the files that git didn't
	/// track and a stash took along, and that has every file in conflict as it is on disk
	/// my index can hold neither, and what it can't hold is in no tree that an undo could go by
	/// a file of mine that stood where the stash has one of those is left out: git doesn't write over it, and to
	/// count it, git would keep what it holds among its objects, which an ignored file is ignored to prevent
	async fn counting(&self, stash: &str, mine: &BTreeSet<PathBuf>) -> Result<OwnIndex, GitError> {
		let counting = self.with_own_index()?;
		let conflicts = ["diff", "--name-only", "--diff-filter=U", "-z"];
		let conflicts = Invocation::git(Effect::Reads, &self.folder, &conflicts);
		let conflicts = Self::read(&self.runner, conflicts, Warnings::AreBesideThePoint).await?;
		let beside = self.taken_along(stash).await?.into_iter();
		let beside = beside.filter(|path| !mine.contains(path));
		let counted = Self::paths_in(&conflicts).into_iter().chain(beside);
		// git stops at a name where a folder stands by now, or that leads through a link, and an undo that can't
		// even be judged would block every older one, so nothing counts as there under such a name
		let is_there = |path: &PathBuf| {
			let on_disk = self.folder.join(path).symlink_metadata();
			let mut above = path.ancestors().skip(1);
			on_disk.is_ok_and(|file| file.is_file() || file.is_symlink())
				&& !above.any(|above| self.folder.join(above).is_symlink())
		};
		let (there, gone) = counted.partition::<Vec<_>, _>(is_there);
		for (how, names) in [(&["--force-remove"][..], gone), (&["--add", "--replace"], there)] {
			if names.is_empty() {
				continue;
			}
			let options = [&["update-index"], how, &["-z", "--stdin"]].concat();
			let count = Invocation::git(Effect::Writes, &self.folder, &options);
			let count = count.input(Self::names(&names));
			counting.repository.succeed(count).await?;
		}
		Ok(counting)
	}

	/// takes back an action that applied a stash
	pub(super) async fn take_stash_out(&self, entry: &Entry, after: &State, now: &State) -> Result<Done, GitError> {
		let stale = || GitError::UndoStale(entry.title.clone());
		let (
			State::Applied { files, index: Some(index), stash, is_listed, waiting, .. },
			State::Applied { files: files_left, entries: entries_left, is_listed: is_left, waiting: waiting_left, .. },
			State::Applied { files: files_now, index: index_now, entries, is_listed: is_there, waiting: waiting_now, .. },
		) = (&entry.before, after, now)
		else {
			return Err(GitError::Journal(JournalError::Damaged));
		};
		// the index comes back as a whole and after the files, so it is as git left it, or back already where only
		// the rest was still to be done
		let is_as_left = entries == entries_left || index_now.as_ref() == Some(index);
		// an undo that stopped between two of the files that wait has left a part of them, while none of them is
		// what a merge leaves that i ended since
		let waits_in_part = !waiting_now.is_empty() && waiting_now.iter().all(|part| waiting.contains(part));
		// a revert that had nothing to do leaves its words behind, and words alone are nothing that waits
		let is_mark = |part: &&(String, Vec<u8>)| part.0 != "MERGE_MSG";
		let waits_as_left = waits_in_part
			|| [waiting_left, waiting].iter().any(|before| {
				let marks = before.iter().filter(is_mark);
				waiting_now.iter().filter(is_mark).eq(marks)
			});
		if !is_as_left || !waits_as_left || !self.holds([index, &stash.commit].into_iter()).await? {
			return Err(stale());
		}
		let mut counted = Entry { before: State::clone(files), ..entry.clone() };
		// where a folder took the name of a file, git writes the file under a name that it makes up
		if let Some(Own::Files(named)) = &mut counted.own {
			let conflicts = self.index_paths(&StagedPath::CONFLICTS).await?;
			named.extend(conflicts.into_iter().map(|conflict| conflict.path));
		}
		let mine = Self::copied(files);
		let counting = self.counting(&stash.commit, &mine).await?;
		let missing = counting.repository.to_write_again(entry, after, now);
		let missing = missing.await?;
		counting.repository.put_working_copy_back(&counted, files_left, files_now).await?;
		// the changes are out of the files from here on, so the stash is listed before any step that can still stop
		// a stash that the action left in the list and that is gone since was deleted by somebody else, and goes back
		// only where it holds the changes that the same change of mine put aside
		if *is_listed && !is_there && (!is_left || entry.part_of.is_some()) {
			self.store_stash(stash).await?;
		}
		// what git wrote over is in a copy alone until the index is back, so a refusal of that step says where
		// written before it, the file would stand beside an index that still has the one of the stash, which the
		// next undo takes for an edit of mine
		let kept = |refusal| match missing.is_empty() {
			true => refusal,
			false => self.copies_kept(entry, &missing, refusal),
		};
		// bringing the files back takes its time, and what was staged meanwhile is somebody's work, which git keeps
		// where it is told what the index held before
		match index_now {
			Some(found) => self.step_index(found, index).await.map_err(kept)?,
			// a conflict fits in no tree that git could be told
			None if self.name_of_entries().await? != *entries => return Err(stale()),
			None => {
				let options = ["read-tree", "--reset", "-i"];
				let back = Invocation::git(Effect::Writes, &self.folder, &options);
				self.succeed(back.operand(index)?).await.map_err(kept)?;
			}
		}
		self.write_again(entry, &missing).await?;
		self.take_back_left_out(&stash.commit, files, files_left).await?;
		// words that i changed since are mine
		let is_there = |part: &(String, Vec<u8>)| waiting_now.iter().any(|now| now.0 == part.0);
		if !waiting.iter().all(is_there) {
			self.wait_again(waiting).await?;
		}
		self.journal().retire(entry.id)?;
		Ok(Done::Undone(entry.title.clone()))
	}

	/// gives the files that a sparse checkout leaves out, and that git wrote for the changes of a stash, what the commit
	/// has for them
	/// every file that the stash changes and that was on disk has a copy, so one without a copy was not there, also
	/// where the saved files have it, and holds nothing of mine
	async fn take_back_left_out(&self, stash: &str, before: &State, left: &State) -> Result<(), GitError> {
		let (State::WorkingCopy(saved), State::WorkingCopy(left)) = (before, left) else {
			return Err(GitError::Journal(JournalError::Damaged));
		};
		let [changed, _] = self.written_by_stash(stash).await?;
		let on_disk = Self::copied(before);
		let trees = [left.files.as_str(), saved.files.as_str()];
		let left_out = self.differing_from(&trees, &[]).await?.into_iter();
		let left_out = left_out.filter(|file| {
			let was_there = on_disk.contains(&file.path);
			file.ends_as_a_plain_file() && changed.contains(&file.path) && !was_there
		});
		let left_out = left_out.map(|file| file.path).collect::<Vec<_>>();
		match left_out.is_empty() {
			true => Ok(()),
			false => self.write_from(&saved.files, &left_out).await,
		}
	}

	/// the files that a stash changed: the files that git tracks, and the files that it didn't track and that the
	/// stash took along
	pub(super) async fn written_by_stash(&self, stash: &str) -> Result<[BTreeSet<PathBuf>; 2], GitError> {
		// what a submodule holds is in a repository of its own, where a stash changes nothing
		let only = ["--ignore-submodules=all"];
		let tracked = self.differing_in(format!("{stash}^1"), stash, &only).await?;
		Ok([Self::paths_in(&tracked), self.taken_along(stash).await?])
	}

	/// the files that git didn't track and that a stash took along
	async fn taken_along(&self, stash: &str) -> Result<BTreeSet<PathBuf>, GitError> {
		// a stash has a third commit behind it only where it took such files along
		let beside = format!("{stash}^3");
		if self.commit_of(beside.as_bytes()).await?.is_none() {
			return Ok(BTreeSet::new());
		}
		let names = ["ls-tree", "-r", "-z", "--name-only"];
		let names = Invocation::git(Effect::Reads, &self.folder, &names).operand(beside)?;
		let names = Self::read(&self.runner, names, Warnings::SpoilTheAnswer).await?;
		Ok(Self::paths_in(&names))
	}

	/// whether something stands at a path, or a file where the path needs a folder, which is as much in the way
	pub(super) fn is_taken(&self, path: &Path) -> bool {
		let on_disk = |part: &Path| self.folder.join(part).symlink_metadata().ok();
		let mut above = path.ancestors().skip(1);
		on_disk(path).is_some() || above.any(|above| on_disk(above).is_some_and(|above| !above.is_dir()))
	}

	/// the files that a stash changed, and every other name that git could bring those changes to
	/// it follows a file that was renamed since the stash was made, or in it, and moves a new file along with the
	/// folder that it is in
	async fn moved_along(&self, stash: &str, tracked: BTreeSet<PathBuf>) -> Result<BTreeSet<PathBuf>, GitError> {
		let Some(index) = self.index_tree().await? else {
			return Ok(tracked);
		};
		let saved_on = format!("{stash}^1");
		let arrived = self.differing_in(saved_on.as_str(), index.as_str(), &["--diff-filter=A"]);
		let arrived = Self::paths_in(&arrived.await?);
		let mut followed = tracked.clone();
		for (renamed_in, changed) in [(index.as_str(), &tracked), (stash, &arrived)] {
			let options = [
				"diff-tree",
				"-r",
				"-z",
				"--name-status",
				"--find-renames",
				// without a limit, because the one for a merge is higher than the one for a diff
				"-l0",
				"--diff-filter=R",
			];
			let renames =
				Invocation::git(Effect::Reads, &self.folder, &options).operand(saved_on.as_str())?.operand(renamed_in)?;
			let renames = Self::read(&self.runner, renames, Warnings::SpoilTheAnswer).await?;
			// a letter with a number, the old name and the new one, each ended by a zero byte
			let mut parts = renames.split(|byte| *byte == 0).map(Self::path);
			let mut folders = BTreeSet::new();
			while let (Some(_), Some(old), Some(new)) = (parts.next(), parts.next(), parts.next()) {
				// the top folder is there on both sides, and moved nowhere when a file left it
				let above = old.ancestors().zip(new.ancestors()).skip(1);
				let above = above.filter(|(old, _)| !old.as_os_str().is_empty());
				folders.extend(above.map(|(old, new)| (old.to_path_buf(), new.to_path_buf())));
				if changed.contains(&old) {
					followed.insert(new);
				}
			}
			for (old, new) in folders {
				let inside = changed.iter();
				let inside = inside.filter_map(|name| Some((name, name.strip_prefix(&old).ok()?)));
				followed.extend(inside.flat_map(|(name, rest)| [name.clone(), new.join(rest)]));
			}
		}
		Ok(followed)
	}

	/// the files that git tracks and takes away for some paths, because they stand where one of those needs a folder,
	/// or in a folder where one of those is a file
	/// only the disk knows them all, as it can have one name for `notes` and for the folder of `Notes/file`
	async fn tracked_in_the_way(&self, written: impl Iterator<Item = &PathBuf>) -> Result<Vec<PathBuf>, GitError> {
		let is_folder = |path: &Path| {
			let on_disk = self.folder.join(path).symlink_metadata();
			on_disk.ok().map(|on_disk| on_disk.is_dir())
		};
		let taken = written.flat_map(|path| {
			let mut parts = path.ancestors();
			let itself = parts.next().filter(|path| is_folder(path) == Some(true));
			let above = parts.filter(|above| is_folder(above) == Some(false));
			itself.into_iter().chain(above)
		});
		let taken = taken.filter_map(|path| self.place(path));
		let taken = taken.collect::<BTreeSet<_>>();
		if taken.is_empty() {
			return Ok(Vec::new());
		}
		let mut tracked = self.tracked().await?;
		tracked.retain(|path| {
			let mut parts = path.ancestors().filter_map(|part| self.place(part));
			is_folder(path) == Some(false) && parts.any(|part| taken.contains(&part))
		});
		Ok(tracked)
	}

	/// the files that git doesn't track, ignored or not, where some paths are written, and that no tree holds
	pub(super) async fn untracked_under(&self, written: &[PathBuf]) -> Result<Vec<PathBuf>, GitError> {
		let untracked = self.untracked_at(Self::names(written)).await?;
		let on_disk = |path: &Path| self.folder.join(path).symlink_metadata().ok();
		// a file with a second name of its own (a hard link) is known by each of its names
		let place = |file: &Metadata, path: &Path| {
			let name = (file.nlink() > 1).then(|| path.to_path_buf());
			(file.dev(), file.ino(), name)
		};
		let in_the_way = untracked.iter().filter_map(|path| Some((place(&on_disk(path)?, path), path)));
		let mut in_the_way = in_the_way.collect::<BTreeMap<_, _>>();
		// where this disk has one name for `README` and `readme`, a file that git tracks under the one name
		// stands under the other one too, and only the disk can say that the two are one file, which a file with
		// a second name of its own is not
		if !in_the_way.is_empty() {
			for tracked in self.tracked().await? {
				// git writes over such a file without a look at it, so it must hold exactly what git writes for
				// it from the index, while git itself stops at a link
				if let Some(file) = on_disk(&tracked)
					&& in_the_way.contains_key(&place(&file, &tracked))
					&& file.is_file()
					&& self.is_as_git_writes("", &tracked).await?
				{
					in_the_way.remove(&place(&file, &tracked));
				}
			}
		}
		Ok(in_the_way.into_values().cloned().collect())
	}

	/// deletes a stash, whose commit is kept for as long as the undo entry lives
	pub(super) async fn delete_stash(&self, stash: &str) -> Result<Done, GitError> {
		let before = State::Stashes {
			list: self.stash_list().await?,
			copies: Vec::new(),
			gone: Vec::new(),
			waiting: Vec::new(),
			in_the_way: Vec::new(),
		};
		let title = String::from("Delete stash");
		let delete = self.drop_stash(stash);
		let entry = self.change(Kind::Deleted, title, before, delete).await?;
		Ok(entry.map_or(Done::Quietly, Done::Deleted))
	}

	/// takes a stash off the list
	/// git deletes a stash by its place in the list, which is looked up at the last moment, after everything
	/// that is needed to bring the stash back is written down
	async fn drop_stash(&self, stash: &str) -> Result<(), GitError> {
		let place = self.listed_stash(stash).await?;
		let delete = Invocation::git(Effect::Writes, &self.folder, &["stash", "drop", "--quiet"]);
		self.succeed(delete.operand(format!("stash@{{{place}}}"))?).await.map(drop)
	}

	/// the place of a stash in the list, so that a word which is no stash never reaches git as one
	/// git itself says the place, because it shows no entry of the list that holds anything but a commit, such as
	/// a tag that a terminal stored, and such an entry has a place all the same
	async fn listed_stash(&self, stash: &str) -> Result<usize, GitError> {
		let places = ["stash", "list", "--format=%H %gd", "--no-show-signature"];
		let places = Invocation::git(Effect::Reads, &self.folder, &places);
		let places = Self::read(&self.runner, places, Warnings::SpoilTheAnswer).await?;
		let mut places =
			places.split(|byte| *byte == b'\n').filter_map(|line| line.strip_prefix(stash.as_bytes())?.strip_prefix(b" "));
		let place = places.next().ok_or(GitError::NoSuchStash)?;
		let number = place.strip_prefix(b"stash@{");
		let number = number.and_then(|number| number.strip_suffix(b"}"));
		number.and_then(Field::number).ok_or(GitError::Unreadable(Unreadable::Stashes))
	}

	/// puts a stash on top of the list, which is the one place where git puts one, with the words that the list
	/// had for it, which are not always those of its commit
	async fn store_stash(&self, stash: &ListedStash) -> Result<(), GitError> {
		let store = Invocation::git(Effect::Writes, &self.folder, &["stash", "store", "--quiet"])
			.option("--message", OsStr::from_bytes(&stash.words));
		// this command counts the word that ends the options as its commit, so the hash goes in as it is
		self.succeed(store.hash(&stash.commit)?).await.map(drop)
	}

	/// takes back an action that saved or deleted a stash
	pub(super) async fn put_stashes_back(&self, entry: &Entry, after: &State, now: &State) -> Result<Done, GitError> {
		let stale = || GitError::UndoStale(entry.title.clone());
		let (State::Stashes { list: before, .. }, State::Stashes { list: left, .. }, State::Stashes { list: listed, .. }) =
			(&entry.before, after, now)
		else {
			return Err(GitError::Journal(JournalError::Damaged));
		};
		// an undo before this one put its stash on top of the list, which is the one place where git puts a
		// stash, so the list must hold what the action left, in whatever order
		let in_order = |list: &[ListedStash]| {
			let mut list = list.to_vec();
			list.sort();
			list
		};
		// the app can have died after the stash was back, and before its entry went
		if entry.kind == Kind::Deleted && in_order(listed) == in_order(before) {
			self.journal().retire(entry.id)?;
			return Ok(Done::Undone(entry.title.clone()));
		}
		if in_order(listed) != in_order(left) {
			return Err(stale());
		}
		match (entry.kind, &left[..]) {
			// the changes come back from the stash that the action made, staged as they were
			(Kind::Stashed, [made, rest @ ..]) if rest == before => {
				let missing = self.to_write_again(entry, after, now).await?;
				self.bring_back(entry, &made.commit, left, &missing).await?;
			}
			(Kind::Deleted, _) => {
				// the one stash whose leaving makes the list of before the list that was left
				let differing = before.iter().zip(left);
				let place = differing.take_while(|(before, left)| before == left).count();
				let deleted = before.get(place).filter(|_| before[place + 1..] == left[place..]);
				let Some(stash) = deleted else {
					return Err(stale());
				};
				if !self.holds(std::iter::once(&stash.commit)).await? {
					return Err(stale());
				}
				self.store_stash(stash).await?;
			}
			// a stash that somebody else stored while the save ran leaves a list in which nobody can tell which
			// stash the save made
			_ => return Err(stale()),
		}
		self.journal().retire(entry.id)?;
		Ok(Done::Undone(entry.title.clone()))
	}

	/// whether everything that a save put aside is in the files and the index again, given the list that it left
	/// the list alone doesn't say so, because the stash can have been dropped in a terminal
	pub(super) async fn is_brought_back(&self, before: &State, left: &[ListedStash]) -> Result<bool, GitError> {
		let (State::Stashes { gone, waiting, .. }, Some(made)) = (before, left.first()) else {
			return Ok(false);
		};
		if !self.holds(iter::once(&made.commit)).await?
			|| !self.not_as_copied(before).await?.is_empty()
			|| !waiting.is_empty() && self.waits_for_a_commit().await? != *waiting
		{
			return Ok(false);
		}
		let made = made.commit.as_str();
		let (saved_on, staged) = (format!("{made}^1"), format!("{made}^2"));
		let [tracked, beside] = self.written_by_stash(made).await?;
		// a link that git didn't track has no copy that could say whether it is back
		let untracked = format!("{made}^3");
		for link in beside.difference(&Self::copied(before)) {
			if !self.folder.join(link).is_symlink() || !self.is_as_git_writes(&untracked, link).await? {
				return Ok(false);
			}
		}
		let only_staged = self.differing_in(saved_on, staged.as_str(), &[]).await?;
		let WorkingCopy { index, files, .. } = self.working_copy().await?;
		let differs = async |now: String, saved: &str| {
			let differing = self.differing_in(now, saved, &[]).await?;
			Ok::<_, GitError>(Self::paths_in(&differing))
		};
		// the stash has the files that were staged as new and gone from disk, which come back as gone
		let gone = gone.iter().map(|path| Self::path(path));
		let gone = gone.collect::<BTreeSet<_>>();
		let written = tracked.difference(&gone).cloned().collect();
		let files = differs(files, made).await?.is_disjoint(&written);
		let index = differs(index, &staged).await?;
		Ok(files && index.is_disjoint(&tracked) && index.is_disjoint(&Self::paths_in(&only_staged)))
	}

	/// brings back what a save put aside as a stash, and takes the stash off the list
	/// where git stopped halfway, some files were cleared away and others still hold what the save found
	async fn bring_back(
		&self,
		entry: &Entry,
		made: &str,
		left: &[ListedStash],
		missing: &BTreeSet<PathBuf>,
	) -> Result<(), GitError> {
		let stale = || GitError::UndoStale(entry.title.clone());
		let State::Stashes { copies, gone, waiting, .. } = &entry.before else {
			return Err(GitError::Journal(JournalError::Damaged));
		};
		let (saved_on, staged) = (format!("{made}^1"), format!("{made}^2"));
		// the stash holds a file only as git keeps it, so it stays in the list where a copy of the exact bytes is
		// gone or holds anything else
		let kept = copies.iter().enumerate().collect::<Vec<_>>();
		if !self.holds_copies(entry.id, &kept).await? {
			return Err(stale());
		}
		// a merge that waited then waits again, on the commit that it was started on, and one that was started
		// since stays
		let waits = self.waits_for_a_commit().await?;
		let waits_again = if waiting.is_empty() { &waits } else { waiting };
		// a part of what waited is what an undo left that stopped between two of its files
		if waits.iter().any(|part| !waits_again.contains(part)) {
			return Err(GitError::OperationInProgress);
		}
		if !waiting.is_empty() && self.commit_of(saved_on.as_bytes()).await? != self.commit_id().await? {
			return Err(stale());
		}
		let [mut tracked, mut beside] = self.written_by_stash(made).await?;
		for path in gone {
			tracked.remove(&Self::path(path));
		}
		// git on a mac lists a file whose name it tracks with an accent of two signs once more with one, as a file that
		// it doesn't track, so the stash has it twice, and it comes back under the name that is tracked
		let count = beside.len();
		if count > 0 {
			let commit = self.commit_of(saved_on.as_bytes()).await?.ok_or_else(stale)?;
			let committed = self.files_of(Some(&commit)).await?;
			let entries = committed.iter().filter_map(|path| self.entry(path));
			let entries = entries.collect::<BTreeSet<_>>();
			beside.retain(|path| committed.contains(path) || !self.is_spelling_of(path, &entries));
		}
		let is_twice = beside.len() < count;
		let written = tracked.union(&beside).cloned().collect::<BTreeSet<_>>();
		// what the disk says about each file, before any of them is judged by what it holds
		let glanced = self.glances(&written);
		let [standing, as_committed] = self.left_by_the_save(entry, made, copies, &beside).await?;
		self.looks_at(&Vec::from_iter(written.iter().cloned())).await?;
		let is_known = |path: &&PathBuf| standing.contains(*path) || as_committed.contains(*path);
		let others = written.iter().filter(|path| !is_known(path)).cloned();
		let in_the_way = self.untracked_under(&others.collect::<Vec<_>>()).await?;
		if let Some(path) = in_the_way.into_iter().next() {
			return Err(GitError::UntrackedInTheWay(path));
		}
		// and they come back into files that are as the save left them, where git would mix them into what was
		// committed or staged since
		let WorkingCopy { index, files, .. } = self.working_copy().await?;
		// what was staged and is not in the file itself is in the stash's commit of the index alone
		let only_staged = self.differing_in(saved_on.as_str(), staged.as_str(), &[]);
		let only_staged = Self::paths_in(&only_staged.await?);
		let names = tracked.iter().chain(&beside).chain(&only_staged);
		let names = names.map(|path| path.as_os_str().as_bytes());
		let names = names.collect::<BTreeSet<_>>();
		// a file that git didn't track is in no index, so a staged name that is a folder of it stands in no way
		let in_an_index = tracked.iter().chain(&only_staged);
		let in_an_index = in_an_index.map(|path| path.as_os_str().as_bytes());
		let in_an_index = in_an_index.collect::<BTreeSet<_>>();
		let mut nothing_is_back = true;
		for (now, saved, blocked) in [(index, staged.as_str(), &in_an_index), (files, made, &names)] {
			let since = self.differing_in(now.as_str(), saved_on.as_str(), &[]).await?;
			let unlike = self.differing_in(now.as_str(), saved, &[]).await?;
			let unlike = unlike.split(|byte| *byte == 0).collect::<BTreeSet<_>>();
			// a name that is gone by now stands in the way of nothing beside it
			let gone = self.differing_in(now, saved_on.as_str(), &["--diff-filter=A"]).await?;
			let gone = gone.split(|byte| *byte == 0).collect::<BTreeSet<_>>();
			let since = since.split(|byte| *byte == 0);
			let since = since.filter(|name| !name.is_empty());
			let since = since.filter(|name| names.contains(name) || !gone.contains(name));
			let (since, back) = since.partition::<Vec<_>, _>(|name| unlike.contains(name));
			nothing_is_back &= !back.iter().any(|name| names.contains(name));
			if since.into_iter().any(|name| names.contains(name) || Self::is_in_the_way(name, blocked)) {
				return Err(stale());
			}
		}
		// the stash leaves the list, and the app keeps it in its place
		self.pin_commits(entry.id, left).await?;
		// git's own command finds every file cleared away or refuses, also where an undo that stopped halfway has
		// brought some back, it refuses as well where a file that the index had let go of stands there as committed
		// or is in the stash twice, and it writes a file that was gone from disk, so there the files are brought back one by one
		let is_whole = nothing_is_back
			&& standing.is_empty()
			&& gone.is_empty()
			&& tracked.is_disjoint(&beside)
			&& beside.is_disjoint(&as_committed)
			&& !is_twice;
		let applied = if is_whole {
			let options = ["stash", "apply", "--quiet", "--index"];
			// the stash is named by its commit and never by its place in the list, which a stash from another
			// working tree can take at any moment, and no file goes to a folder that another one was moved to
			let apply = Invocation::git(Effect::Writes, &self.folder, &options)
				.setting("merge.directoryRenames", "false")
				// before 2.98 git stages again through a patch, in which my own config can have it take out spaces
				.setting("apply.whitespace", "nowarn")
				.operand(made)?;
			let applied = self.written_by_git(apply).await;
			if let Err(program @ GitError::NamesPrograms(_)) = applied {
				return Err(program);
			}
			match applied {
				// such a patch also leaves out a submodule that git is told to pass over, and the stash goes only
				// once the index has all that was staged
				Ok(()) => self.step_index(&saved_on, &staged).await,
				refused => refused,
			}
		} else {
			// the index goes to the commit first, as it is where git got that far, so git knows every name
			self.step_index(&staged, &saved_on).await?;
			let on_disk = |path: &&PathBuf| self.folder.join(path).symlink_metadata().is_ok();
			let seen = self.saved(Vec::from_iter(written.iter().cloned())).await?;
			// git's own command refuses to write over a file that was written since it was judged, and so does this
			// way, which goes on from that last look
			if let Some(path) = self.written_since(&written, &glanced) {
				return Err(GitError::WrittenMeanwhile(path.clone()));
			}
			let tracked = tracked.difference(&standing).cloned().collect();
			self.restore_files(made, &[made], &kept, &written, &tracked, &seen).await?;
			let left = beside.iter().filter(|path| !on_disk(path)).cloned();
			let untracked = format!("{made}^3");
			self.restore_files(&untracked, &[&untracked], &kept, &written, &left.collect(), &seen).await?;
			self.step_index(&saved_on, &staged).await
		};
		// where git refused, it wrote no file, and the app writes none that git left out either
		let applied = match applied {
			Ok(()) => match self.write_again(entry, missing).await {
				Ok(()) => self.write_left_out(made, copies).await,
				unwritten => unwritten,
			},
			refused => refused,
		};
		// the stash holds a file only as git keeps it, so the bytes go back before anything is judged: git may have
		// stopped after it wrote some of the files, or may not get the stash off the list
		self.give_bytes_back(entry.id, made, copies).await?;
		if self.waits_for_a_commit().await? != *waits_again {
			self.wait_again(waits_again).await?;
		}
		applied?;
		// the stash is the one place left that holds a file which did not come back
		let saved = copies.iter().map(|copy| Self::path(&copy.path));
		let back = self.copies(saved.collect()).await?;
		let bytes = |copy: &FileCopy| (copy.path.clone(), copy.bytes.clone());
		if !back.iter().map(bytes).eq(copies.iter().map(bytes)) {
			return Err(stale());
		}
		self.drop_stash(made).await
	}

	/// the files that hold what a save found, or what an undo that stopped halfway had git write from the stash,
	/// and the ones that hold what the commit has, among the files that the save had to clear away
	/// the save had git write the files that the commit holds, so one that holds neither was written since, also
	/// where git makes the same of all of them
	async fn left_by_the_save(
		&self,
		entry: &Entry,
		made: &str,
		copies: &[FileCopy],
		beside: &BTreeSet<PathBuf>,
	) -> Result<[BTreeSet<PathBuf>; 2], GitError> {
		let (saved_on, untracked) = (format!("{made}^1"), format!("{made}^3"));
		let only = ["--diff-filter=a", "--ignore-submodules=all"];
		let cleared = self.differing_in(saved_on.as_str(), made, &only).await?;
		let cleared = Self::paths_in(&cleared);
		let bytes = copies.iter();
		let bytes = bytes.map(|copy| (Self::path(&copy.path), &copy.bytes));
		let bytes = bytes.collect::<BTreeMap<_, _>>();
		let (mut standing, mut as_committed) = (BTreeSet::new(), BTreeSet::new());
		let paths = cleared.iter().chain(bytes.keys()).chain(beside);
		for path in paths.collect::<BTreeSet<_>>() {
			let on_disk = self.folder.join(path).symlink_metadata();
			let Some(on_disk) = on_disk.ok().filter(|file| !file.is_dir()) else {
				continue;
			};
			if self.is_as_git_writes(&saved_on, path).await? {
				as_committed.insert(path.clone());
				continue;
			}
			let now = if on_disk.is_file() { self.bytes_of(slice::from_ref(path)).await?.pop() } else { None };
			let mut is_back = now.is_some() && now.as_ref() == bytes.get(path).copied();
			for tree in [made, &untracked] {
				is_back = is_back
					|| match &now {
						Some(now) => self.is_from_git(tree, path, now).await?,
						None => self.is_as_git_writes(tree, path).await?,
					};
			}
			// a file that the commit has as `README` stands under the name `readme` as well on this disk
			if is_back && self.is_listed(path) {
				standing.insert(path.clone());
			} else if now.is_some() && cleared.contains(path) {
				return Err(GitError::UndoStale(entry.title.clone()));
			}
		}
		Ok([standing, as_committed])
	}
}

/// the files that are put aside while all others stay as they are
#[derive(Default)]
struct Picked {
	/// what git tracks, also a file that is staged as gone
	tracked: Vec<PathBuf>,
	/// the ones among them that are staged as gone
	gone: Vec<PathBuf>,
	untracked: Vec<PathBuf>,
	/// all of them but those that neither the index nor the disk has, at which git's command stops
	named: Vec<PathBuf>,
	/// the other files of which something is staged
	others: Vec<PathBuf>,
}

/// a repository whose commands go by an index of the app's own, which goes when nothing asks it anymore
pub(super) struct OwnIndex {
	pub(super) repository: Repository,
	index: PathBuf,
}

impl Drop for OwnIndex {
	fn drop(&mut self) {
		// one that stays behind is in nobody's way, because the next one gets a new name
		fs::remove_file(&self.index).ok();
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{Stash, StashedFile},
		crate::{
			command::{Effect, Invocation},
			git::{Action, Allowed, Done, GitError, Hooks, Lands, NewPattern, PatternFile, Repository, SignOff},
			sandbox::{Random, Sandbox, Snapshot},
			undo::State,
		},
		std::{
			ffi::OsString,
			fs::{self, Permissions},
			os::unix::fs::{PermissionsExt, symlink},
			path::{Path, PathBuf},
			sync::Arc,
			thread,
			time::Duration,
		},
	};

	impl Sandbox {
		/// a repository with one commit, a staged change, a change on top of it, a change in another file and a
		/// file that git doesn't know
		fn with_work(&self, name: &str) -> PathBuf {
			let folder = self.committed(name, &[("file", b"1\n"), ("other", b"1\n")]);
			fs::write(folder.join("file"), b"staged\n").expect("written");
			self.git(&folder, &["add", "file"]);
			fs::write(folder.join("file"), b"staged\nand more\n").expect("written");
			fs::write(folder.join("other"), b"changed\n").expect("written");
			fs::write(folder.join("new"), b"not known to git\n").expect("written");
			folder
		}

		pub(crate) fn save(message: &str, untracked: bool) -> Action {
			Action::SaveStash { message: String::from(message), untracked, paths: Vec::new() }
		}

		/// a stash applied without what was staged in it, and kept
		pub(crate) fn applying(stash: String) -> Action {
			Action::ApplyStash { stash, staged: false, delete: false }
		}

		fn newest_stash(&self, folder: &Path) -> String {
			self.stashes(folder).remove(0).commit
		}
	}

	#[test]
	fn save_stash_test_changes_leave_the_files_and_undo_brings_them_back_staged_as_they_were() {
		for untracked in [false, true] {
			let sandbox = Sandbox::new();
			let folder = sandbox.with_work("save");
			let start = sandbox.snapshot(&folder);
			let saved = sandbox.apply(&folder, Sandbox::save("half an idea", untracked));
			assert!(matches!(saved, Ok(Done::Stashed(_))), "{untracked}: {saved:?}");
			assert_eq!(sandbox.text(&folder, &["status", "--porcelain", "--untracked-files=no"]), "");
			assert_eq!(folder.join("new").exists(), !untracked);
			let stashes = sandbox.stashes(&folder);
			assert_eq!(stashes.len(), 1);
			assert_eq!(stashes[0].message, "On main: half an idea");
			let stash = stashes[0].commit.clone();
			assert_eq!(
				sandbox.apply(&folder, Action::Undo(None)),
				Ok(Done::Undone(String::from("Save stash"))),
				"{untracked}"
			);
			assert_eq!(sandbox.snapshot(&folder), start, "{untracked}");
			assert_eq!(sandbox.stashes(&folder), []);
			// the stash left the list, and the app goes on keeping it, so that the undo destroyed nothing
			sandbox.git(&folder, &["reflog", "expire", "--expire=now", "--all"]);
			sandbox.git(&folder, &["gc", "--quiet", "--prune=now"]);
			let kept = Invocation::git(Effect::Reads, &folder, &["cat-file", "-t"]);
			let kept = sandbox.run(kept.operand(stash).expect("a hash"));
			assert_eq!(kept.output, b"commit\n", "{untracked}");
		}
	}

	#[test]
	fn save_stash_test_nothing_to_save_a_hidden_file_and_a_stash_made_since() {
		let sandbox = Sandbox::new();
		// nothing changed, so nothing is saved and nothing can be undone
		let clean = sandbox.committed("clean", &[("file", b"1\n")]);
		assert_eq!(sandbox.apply(&clean, Sandbox::save("", false)), Ok(Done::NothingStashed));
		assert_eq!(sandbox.undoable(&clean), Ok(None));
		// git would put a file back that it was told not to look at, and no stash would hold it
		let hidden = sandbox.with_work("hidden");
		sandbox.git(&hidden, &["update-index", "--assume-unchanged", "other"]);
		let start = sandbox.snapshot(&hidden);
		assert_eq!(sandbox.apply(&hidden, Sandbox::save("", false)), Err(GitError::CanNotBeSaved(PathBuf::from("other"))));
		assert_eq!(sandbox.snapshot(&hidden), start);
		assert_eq!(sandbox.stashes(&hidden), []);
		// a stash that was made in a terminal since is not the one to take back
		let since = sandbox.with_work("since");
		assert!(matches!(sandbox.apply(&since, Sandbox::save("mine", false)), Ok(Done::Stashed(_))));
		fs::write(since.join("other"), b"later\n").expect("written");
		sandbox.git(&since, &["stash", "push", "--quiet", "--message=in a terminal"]);
		let start = sandbox.snapshot(&since);
		assert_eq!(sandbox.apply(&since, Action::Undo(None)), Err(GitError::UndoStale(String::from("Save stash"))));
		assert_eq!(sandbox.snapshot(&since), start);
		assert_eq!(sandbox.stashes(&since).len(), 2);
	}

	#[test]
	fn apply_stash_test_changes_come_back_the_stash_stays_and_undo_takes_them_out_again() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_work("apply");
		sandbox.git(&folder, &["stash", "push", "--quiet", "--message=first"]);
		// work of mine that the stash doesn't touch is there before and after
		fs::write(folder.join("new"), b"changed since\n").expect("written");
		sandbox.commit(&folder, "beside", "1\n");
		fs::write(folder.join("beside"), b"not committed\n").expect("written");
		let start = sandbox.snapshot(&folder);
		let stash = sandbox.newest_stash(&folder);
		let applied = sandbox.apply(&folder, Sandbox::applying(stash.clone()));
		assert!(matches!(applied, Ok(Done::Applied(_))), "{applied:?}");
		assert_eq!(fs::read(folder.join("file")).expect("readable"), b"staged\nand more\n");
		assert_eq!(fs::read(folder.join("other")).expect("readable"), b"changed\n");
		assert_eq!(fs::read(folder.join("beside")).expect("readable"), b"not committed\n");
		assert_eq!(sandbox.newest_stash(&folder), stash);
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Apply stash"))));
		assert_eq!(sandbox.snapshot(&folder), start);
		assert_eq!(sandbox.newest_stash(&folder), stash);
	}

	impl Sandbox {
		/// a repository in which one stash holds every kind of change, each in a file of its own
		fn with_every_kind_of_change_stashed(&self, name: &str) -> (PathBuf, String) {
			let folder = self.committed(
				name,
				&[
					("changed", b"1\n"),
					("-n [a]*", b"1\n"),
					("-n ab", b"1\n"),
					("deleted", b"1\n"),
					("old name", b"a file\nthat is long\nenough to be known again\n"),
					("script", b"1\n"),
					("linked", b"1\n"),
				],
			);
			for file in ["changed", "-n [a]*", "-n ab", "added", "sub/new", "deep new"] {
				let file = folder.join(file);
				fs::create_dir_all(file.parent().expect("a folder")).expect("folders");
				fs::write(file, b"stashed\n").expect("written");
			}
			fs::remove_file(folder.join("deleted")).expect("removed");
			fs::remove_file(folder.join("linked")).expect("removed");
			symlink("changed", folder.join("linked")).expect("a link");
			fs::set_permissions(folder.join("script"), Permissions::from_mode(0o755)).expect("a new mode");
			self.git(&folder, &["mv", "old name", "new name"]);
			self.git(&folder, &["add", "added"]);
			self.apply(&folder, Self::save("every kind", true)).expect("saved");
			// the undo of that is not what is looked at here
			fs::remove_dir_all(folder.join(".git/gooey")).expect("forgotten");
			let stash = self.newest_stash(&folder);
			(folder, stash)
		}
	}

	fn alone(stash: &str, path: &str, untracked: bool) -> Action {
		Action::ApplyStashedFile {
			stash: String::from(stash),
			file: StashedFile {
				path: PathBuf::from(path),
				renamed_from: (path == "new name").then(|| PathBuf::from("old name")),
				untracked,
			},
		}
	}

	#[test]
	fn apply_stashed_file_test_that_file_alone_comes_back_the_stash_stays_and_undo_gives_the_start_back() {
		let sandbox = Sandbox::new();
		let (folder, stash) = sandbox.with_every_kind_of_change_stashed("one file");
		// work of mine beside it, staged and not, is there before and after
		fs::write(folder.join("mine"), b"mine\n").expect("written");
		sandbox.commit(&folder, "beside", "1\n");
		fs::write(folder.join("beside"), b"staged\n").expect("written");
		sandbox.git(&folder, &["add", "beside"]);
		fs::write(folder.join("beside"), b"staged\nand more\n").expect("written");
		let start = sandbox.everything(&folder);
		let stashed = "stashed\n mode 100644";
		let moved = "a file\nthat is long\nenough to be known again\n mode 100644";
		let kinds = [
			("changed", false, &[("changed", Some(stashed))][..]),
			// git would take this name for a pattern that the file beside it fits
			("-n [a]*", false, &[("-n [a]*", Some(stashed))]),
			("deleted", false, &[("deleted", None)]),
			("new name", false, &[("old name", None), ("new name", Some(moved))]),
			("script", false, &[("script", Some("1\n mode 100755"))]),
			("linked", false, &[("linked", Some("changed"))]),
			("added", false, &[("added", Some(stashed))]),
			("sub/new", true, &[("sub/new", Some(stashed))]),
		];
		for (name, untracked, changes) in kinds {
			let applied = sandbox.apply(&folder, alone(&stash, name, untracked));
			assert!(matches!(applied, Ok(Done::Applied(_))), "{name}: {applied:?}");
			let mut expected = sandbox.everything(&folder);
			assert_eq!(expected.2, start.2, "{name}: the list of stashes");
			for (file, content) in changes {
				let there = expected.0.files.get(Path::new(file));
				let there = there.map(|there| String::from_utf8_lossy(there).into_owned());
				assert_eq!(there.as_deref(), *content, "{name}: {file}");
				match start.0.files.get(Path::new(file)) {
					Some(before) => {
						let file = PathBuf::from(file);
						expected.0.files.insert(file, before.clone());
					}
					None => {
						expected.0.files.remove(Path::new(file));
					}
				}
			}
			// and no other file is anything but what it was
			assert_eq!(expected.0.files, start.0.files, "{name}");
			let undone = sandbox.apply(&folder, Action::Undo(None));
			let title = format!("Apply stashed changes in {name}");
			assert_eq!(undone, Ok(Done::Undone(title)));
			assert_eq!(sandbox.everything(&folder), start, "{name}");
		}
	}

	#[test]
	fn apply_stashed_file_test_file_with_a_change_of_mine_is_refused_and_nothing_moves() {
		let sandbox = Sandbox::new();
		let (folder, stash) = sandbox.with_every_kind_of_change_stashed("mine in the way");
		fs::write(folder.join("changed"), b"mine\n").expect("written");
		fs::create_dir_all(folder.join("sub")).expect("a folder");
		fs::write(folder.join("sub/new"), b"mine\n").expect("written");
		let start = sandbox.everything(&folder);
		for (name, untracked) in [("changed", false), ("sub/new", true)] {
			let applied = sandbox.apply(&folder, alone(&stash, name, untracked));
			assert!(matches!(applied, Err(GitError::Refused(_))), "{name}: {applied:?}");
			assert_eq!(sandbox.everything(&folder), start, "{name}");
			assert_eq!(sandbox.undoable(&folder), Ok(None), "{name}");
		}
		// what stands in the way of one file is no reason to refuse another
		let applied = sandbox.apply(&folder, alone(&stash, "script", false));
		assert!(matches!(applied, Ok(Done::Applied(_))), "{applied:?}");
	}

	#[test]
	fn apply_stashed_file_test_refusal_over_a_file_that_git_does_not_track_leaves_no_undo_behind() {
		let sandbox = Sandbox::new();
		let (folder, stash) = sandbox.with_every_kind_of_change_stashed("untracked in the way");
		// something i did before is what an undo is about, also after git said no
		sandbox
			.apply(&folder, Action::Ignore(NewPattern::File(PathBuf::from("beside")), PatternFile::Exclude))
			.expect("ignored");
		let undoable = sandbox.undoable(&folder);
		assert_eq!(undoable, Ok(Some(String::from("Ignore beside"))));
		// a file that the stash has as a new one, and the new name of one that it renamed
		for name in ["added", "new name"] {
			fs::write(folder.join(name), b"mine\n").expect("written");
			let start = sandbox.everything(&folder);
			let applied = sandbox.apply(&folder, alone(&stash, name, false));
			assert!(matches!(applied, Err(GitError::Refused(_))), "{name}: {applied:?}");
			assert_eq!(sandbox.everything(&folder), start, "{name}");
			assert_eq!(sandbox.undoable(&folder), undoable, "{name}");
		}
	}

	#[test]
	fn undo_test_applied_rename_that_only_changed_the_case_leaves_the_file_on_disk() {
		let content = b"a file\nthat is long\nenough to be known again\n";
		let one =
			StashedFile { path: PathBuf::from("readme"), renamed_from: Some(PathBuf::from("README")), untracked: false };
		for is_whole in [false, true] {
			let sandbox = Sandbox::new();
			let folder = sandbox.committed("case", &[("README", content)]);
			sandbox.git(&folder, &["mv", "README", "readme"]);
			sandbox.git(&folder, &["stash", "push", "--quiet"]);
			let stash = sandbox.newest_stash(&folder);
			let start = sandbox.everything(&folder);
			let apply = match is_whole {
				true => Action::ApplyStash { stash, staged: false, delete: false },
				false => Action::ApplyStashedFile { stash, file: one.clone() },
			};
			let applied = sandbox.apply(&folder, apply);
			assert!(matches!(applied, Ok(Done::Applied(_))), "{applied:?}");
			let undone = sandbox.apply(&folder, Action::Undo(None));
			assert!(matches!(undone, Ok(Done::Undone(_))), "{undone:?}");
			// macos takes both names for one file, so whoever removes the new one removes the old one
			assert_eq!(fs::read(folder.join("README")).ok().as_deref(), Some(&content[..]), "whole stash: {is_whole}");
			assert_eq!(sandbox.everything(&folder), start);
		}
	}

	#[test]
	fn undo_test_applied_stash_with_names_in_other_letters_gives_the_old_letters_back() {
		let content = b"a file\nthat is long\nenough to be known again\n";
		// the stash can bring another content under the new name, and the folder can be what was renamed
		for (from, to, edited) in
			[("README", "readme", false), ("README", "readme", true), ("Folder/file", "folder/file", false)]
		{
			for staged in [false, true] {
				let case = format!("{from} to {to}, edited {edited}, staged {staged}");
				let sandbox = Sandbox::new();
				let folder = sandbox.repository("letters");
				let file = folder.join(from);
				fs::create_dir_all(file.parent().expect("a folder")).expect("folders");
				fs::write(file, content).expect("written");
				sandbox.git(&folder, &["add", "--all"]);
				sandbox.git(&folder, &["commit", "--quiet", "--message=start"]);
				sandbox.git(&folder, &["rm", "--quiet", "--cached", from]);
				let top = |name: &str| folder.join(Path::new(name).iter().next().expect("a name"));
				fs::rename(top(from), top(to)).expect("renamed");
				if edited {
					let more = [&content[..], b"and more\n"].concat();
					fs::write(folder.join(to), more).expect("written");
				}
				sandbox.git(&folder, &["add", to]);
				sandbox.git(&folder, &["stash", "push", "--quiet"]);
				let stash = sandbox.newest_stash(&folder);
				let start = sandbox.everything(&folder);
				let apply = Action::ApplyStash { stash, staged, delete: false };
				let applied = sandbox.apply(&folder, apply);
				assert!(matches!(applied, Ok(Done::Applied(_))), "{case}: {applied:?}");
				let undone = sandbox.apply(&folder, Action::Undo(None));
				assert!(matches!(undone, Ok(Done::Undone(_))), "{case}: {undone:?}");
				assert_eq!(sandbox.everything(&folder), start, "{case}");
			}
		}
	}

	#[test]
	fn undo_test_applied_mode_goes_back_where_git_does_not_look_at_modes() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("modes", &[("script", b"1\n")]);
		let script = folder.join("script");
		fs::set_permissions(&script, Permissions::from_mode(0o755)).expect("a new mode");
		sandbox.git(&folder, &["stash", "push", "--quiet"]);
		sandbox.git(&folder, &["config", "core.fileMode", "false"]);
		let start = sandbox.everything(&folder);
		let applied = sandbox.apply(&folder, Sandbox::applying(sandbox.newest_stash(&folder)));
		assert!(matches!(applied, Ok(Done::Applied(_))), "{applied:?}");
		assert_ne!(sandbox.everything(&folder), start, "the test needs the new mode on disk");
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert!(matches!(undone, Ok(Done::Undone(_))), "{undone:?}");
		assert_eq!(sandbox.everything(&folder), start);
	}

	#[test]
	fn apply_stash_test_refusal_over_files_of_mine_leaves_no_undo_behind() {
		// a stash that has a new file where mine stands, a new name there, and a file where i have a folder
		for case in ["added", "new name", "thing"] {
			let sandbox = Sandbox::new();
			let folder = sandbox.committed("refused", &[("old name", b"long enough\nto be known\nagain\n")]);
			fs::create_dir(folder.join("thing")).expect("a folder");
			sandbox.commit(&folder, "thing/inside", "1\n");
			match case {
				"added" => fs::write(folder.join("added"), b"1\n").expect("written"),
				"new name" => {
					fs::rename(folder.join("old name"), folder.join(case)).expect("renamed");
				}
				_ => {
					fs::remove_dir_all(folder.join("thing")).expect("removed");
					fs::write(folder.join("thing"), b"a file\n").expect("written");
				}
			}
			sandbox.git(&folder, &["add", "--all"]);
			sandbox.git(&folder, &["stash", "push", "--quiet"]);
			let mine = match case {
				"thing" => "thing/mine",
				name => name,
			};
			fs::write(folder.join(mine), b"mine\n").expect("written");
			let start = sandbox.everything(&folder);
			let applied = sandbox.apply(&folder, Sandbox::applying(sandbox.newest_stash(&folder)));
			assert!(matches!(applied, Err(GitError::Refused(_))), "{case}: {applied:?}");
			assert_eq!(sandbox.everything(&folder), start, "{case}");
			assert_eq!(sandbox.undoable(&folder), Ok(None), "{case}");
		}
	}

	#[test]
	fn apply_stashed_file_test_commit_since_that_does_not_fit_is_a_conflict_that_undo_takes_back() {
		let sandbox = Sandbox::new();
		let (folder, stash) = sandbox.with_every_kind_of_change_stashed("conflict");
		sandbox.commit(&folder, "changed", "since\n");
		fs::write(folder.join("script"), b"mine\n").expect("written");
		let start = sandbox.everything(&folder);
		let applied = sandbox.apply(&folder, alone(&stash, "changed", false));
		assert!(matches!(applied, Ok(Done::AppliedWithConflicts { .. })), "{applied:?}");
		assert_eq!(sandbox.text(&folder, &["status", "--short"]), "UU changed\n M script");
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert!(matches!(undone, Ok(Done::Undone(_))), "{undone:?}");
		assert_eq!(sandbox.everything(&folder), start);
	}

	#[test]
	fn apply_stashed_file_test_undo_works_after_git_cleaned_up_and_does_not_speak_of_the_stash() {
		let sandbox = Sandbox::new();
		let (folder, stash) = sandbox.with_every_kind_of_change_stashed("cleaned up");
		let start = sandbox.everything(&folder);
		let applied = sandbox.apply(&folder, alone(&stash, "sub/new", true));
		assert!(matches!(applied, Ok(Done::Applied(_))), "{applied:?}");
		sandbox.git(&folder, &["gc", "--quiet", "--prune=now"]);
		let past = sandbox.open(&folder).past().expect("readable");
		assert!(!format!("{:?}", past[0].back).contains("stash"), "{:?}", past[0].back);
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert!(matches!(undone, Ok(Done::Undone(_))), "{undone:?}");
		assert_eq!(sandbox.everything(&folder), start);
	}

	#[test]
	fn apply_stashed_file_test_words_that_are_no_stash_and_names_it_does_not_have_change_nothing() {
		let sandbox = Sandbox::new();
		let (folder, stash) = sandbox.with_every_kind_of_change_stashed("no such file");
		let start = sandbox.everything(&folder);
		for word in ["HEAD", "stash@{0}", "--index", ""] {
			let applied = sandbox.apply(&folder, alone(word, "changed", false));
			assert_eq!(applied, Err(GitError::NoSuchStash), "{word}");
		}
		for (name, untracked) in [("nothing", false), ("changed", true)] {
			let applied = sandbox.apply(&folder, alone(&stash, name, untracked));
			assert!(applied.is_err(), "{name}: {applied:?}");
		}
		assert_eq!(sandbox.everything(&folder), start);
		assert_eq!(sandbox.undoable(&folder), Ok(None));
	}

	#[test]
	fn take_stash_out_test_edit_since_of_a_file_that_a_sparse_checkout_leaves_out_stays() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("sparse", &[("shown", b"1\n"), ("left out", b"1\n")]);
		for file in ["shown", "left out"] {
			fs::write(folder.join(file), "stashed\n").expect("written");
		}
		sandbox.git(&folder, &["stash", "push", "--quiet"]);
		sandbox.git(&folder, &["sparse-checkout", "set", "--no-cone", "/shown"]);
		let stash = sandbox.text(&folder, &["rev-parse", "stash@{0}"]);
		let applied = sandbox.apply(&folder, Sandbox::applying(String::from(stash.trim())));
		assert!(applied.is_ok(), "{applied:?}");
		fs::write(folder.join("left out"), "typed since\n").expect("written");
		let undone = sandbox.apply(&folder, Action::Undo(None));
		let held = fs::read_to_string(folder.join("left out")).ok();
		assert_eq!(held.as_deref(), Some("typed since\n"), "{undone:?}");
	}

	#[test]
	fn apply_stashed_file_test_long_hashes_and_files_that_a_sparse_checkout_leaves_out() {
		let sandbox = Sandbox::new();
		let folder = sandbox.root().join("sparse");
		let init = ["init", "--quiet", "--initial-branch=main", "--object-format=sha256", "sparse"];
		sandbox.git(sandbox.root(), &init);
		fs::create_dir(folder.join("in")).expect("a folder");
		for file in ["in/shown", "left out"] {
			fs::write(folder.join(file), b"1\n").expect("written");
		}
		sandbox.git(&folder, &["add", "--all"]);
		sandbox.git(&folder, &["commit", "--quiet", "--message=first"]);
		for file in ["in/shown", "left out"] {
			fs::write(folder.join(file), b"stashed\n").expect("written");
		}
		sandbox.git(&folder, &["stash", "push", "--quiet"]);
		sandbox.git(&folder, &["sparse-checkout", "set", "--no-cone", "/in/"]);
		let stash = sandbox.newest_stash(&folder);
		assert_eq!(stash.len(), 64);
		let start = sandbox.everything(&folder);
		for (name, shown) in [("in/shown", "stashed\n"), ("left out", "1\n")] {
			let applied = sandbox.apply(&folder, alone(&stash, name, false));
			assert!(matches!(applied, Ok(Done::Applied(_))), "{name}: {applied:?}");
			let content = fs::read_to_string(folder.join("in/shown")).expect("readable");
			assert_eq!(content, shown, "{name}");
			let undone = sandbox.apply(&folder, Action::Undo(None));
			assert!(matches!(undone, Ok(Done::Undone(_))), "{name}: {undone:?}");
			// git leaves a file that it wrote outside of the sparse checkout there, and then as the commit has it
			let mut back = sandbox.everything(&folder);
			let left_out = back.0.files.remove(Path::new("left out"));
			assert_eq!(left_out.is_some(), name == "left out");
			assert_eq!(sandbox.text(&folder, &["status", "--short"]), "", "{name}");
			assert_eq!(back, start, "{name}");
		}
	}

	#[test]
	fn apply_stash_test_hidden_file_is_not_overwritten_and_words_are_no_stash() {
		let sandbox = Sandbox::new();
		// the stash changes a file that git was told not to look at since
		let hidden = sandbox.committed("hidden", &[("file", b"1\n")]);
		fs::write(hidden.join("file"), b"put aside\n").expect("written");
		sandbox.git(&hidden, &["stash", "push", "--quiet"]);
		sandbox.git(&hidden, &["update-index", "--assume-unchanged", "file"]);
		fs::write(hidden.join("file"), b"nowhere else\n").expect("written");
		let stash = sandbox.newest_stash(&hidden);
		assert_eq!(sandbox.apply(&hidden, Sandbox::applying(stash)), Err(GitError::CanNotBeSaved(PathBuf::from("file"))));
		assert_eq!(fs::read(hidden.join("file")).expect("readable"), b"nowhere else\n");
		// a commit that is no stash, and words that git would read as one
		let head = sandbox.text(&hidden, &["rev-parse", "HEAD"]);
		for word in [head.as_str(), "stash@{0}", "HEAD", "--index", ""] {
			for action in [Sandbox::applying(String::from(word)), Action::DeleteStash(String::from(word))] {
				assert_eq!(sandbox.apply(&hidden, action), Err(GitError::NoSuchStash), "{word:?}");
			}
		}
		assert_eq!(sandbox.stashes(&hidden).len(), 1);
	}

	impl Sandbox {
		/// a repository with a stash that holds `local.env` as a file staged as new, and with a file of mine of that
		/// name that git ignores by now and that only i may read
		fn with_an_ignored_file_in_the_way(&self, name: &str) -> (PathBuf, String) {
			let folder = self.committed(name, &[("file", b"1\n")]);
			fs::write(folder.join("local.env"), b"from the stash\n").expect("written");
			self.git(&folder, &["add", "local.env"]);
			self.git(&folder, &["stash", "push", "--quiet"]);
			Self::ignoring(&folder, "local.env\n");
			fs::write(folder.join("local.env"), b"nowhere else\n").expect("written");
			fs::set_permissions(folder.join("local.env"), Permissions::from_mode(0o600)).expect("private");
			let stash = self.newest_stash(&folder);
			(folder, stash)
		}
	}

	#[test]
	fn apply_stash_test_ignored_file_that_git_writes_over_is_named_and_comes_back() {
		for (staged, delete) in [(false, false), (true, true)] {
			let sandbox = Sandbox::new();
			let (folder, stash) = sandbox.with_an_ignored_file_in_the_way("written over");
			let start = sandbox.everything(&folder);
			let apply = Action::ApplyStash { stash, staged, delete };
			let applied = sandbox.apply(&folder, apply);
			let Ok(Done::WroteOver { entry, files }) = applied else {
				panic!("{applied:?}");
			};
			assert_eq!(files, [PathBuf::from("local.env")]);
			assert!(entry.is_some(), "no button for the undo");
			assert_eq!(fs::read(folder.join("local.env")).expect("readable"), b"from the stash\n");
			// what git ignores is kept beside the entry alone and never among the objects of git
			let secret = Invocation::git(Effect::Reads, &folder, &["hash-object", "--stdin"]);
			let secret = sandbox.run(secret.input(b"nowhere else\n".to_vec())).output;
			let secret = String::from_utf8_lossy(secret.trim_ascii_end()).into_owned();
			let stored = Invocation::git(Effect::Reads, &folder, &["cat-file", "-e"]);
			let stored = stored.operand(secret).expect("a hash");
			assert!(!sandbox.run(stored).succeeded(), "git has the content");
			let undone = sandbox.apply(&folder, Action::Undo(entry));
			assert_eq!(undone, Ok(Done::Undone(String::from("Apply stash"))));
			let back = sandbox.everything(&folder);
			assert_eq!(back.0, start.0, "{staged} {delete}");
			assert_eq!(
				back.2.iter().map(|stash| &stash.commit).collect::<Vec<_>>(),
				start.2.iter().map(|stash| &stash.commit).collect::<Vec<_>>()
			);
		}
	}

	#[test]
	fn take_stash_out_test_file_that_came_where_one_was_written_over_stops_the_undo_before_it_starts() {
		let sandbox = Sandbox::new();
		// the stash brings a file where a folder stands that holds nothing but what git ignores
		let folder = sandbox.committed("folder in the way", &[("file", b"1\n")]);
		fs::write(folder.join("cache"), b"from the stash\n").expect("written");
		sandbox.git(&folder, &["add", "cache"]);
		sandbox.git(&folder, &["stash", "push", "--quiet"]);
		Sandbox::ignoring(&folder, "cache\n");
		fs::create_dir(folder.join("cache")).expect("a folder");
		fs::write(folder.join("cache/deep"), b"nowhere else\n").expect("written");
		let start = sandbox.snapshot(&folder);
		let stash = sandbox.newest_stash(&folder);
		let applied = sandbox.apply(&folder, Sandbox::applying(stash));
		assert!(matches!(applied, Ok(Done::WroteOver { .. })), "{applied:?}");
		// somebody else has the folder again, with another file in the place of the one that went
		fs::rename(folder.join("cache"), folder.join("kept")).expect("moved");
		fs::create_dir(folder.join("cache")).expect("a folder");
		fs::write(folder.join("cache/deep"), b"since\n").expect("written");
		let since = sandbox.snapshot(&folder);
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(undone, Err(GitError::UntrackedInTheWay(PathBuf::from("cache/deep"))));
		assert_eq!(sandbox.snapshot(&folder), since);
		fs::remove_dir_all(folder.join("cache")).expect("removed");
		fs::rename(folder.join("kept"), folder.join("cache")).expect("moved");
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(undone, Ok(Done::Undone(String::from("Apply stash"))));
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn apply_stash_test_repository_of_its_own_in_the_way_stays() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("repository in the way", &[("file", b"1\n")]);
		fs::write(folder.join("inner"), b"from the stash\n").expect("written");
		sandbox.git(&folder, &["add", "inner"]);
		sandbox.git(&folder, &["stash", "push", "--quiet"]);
		Sandbox::ignoring(&folder, "inner\n");
		sandbox.committed("repository in the way/inner", &[("mine", b"1\n")]);
		let stash = sandbox.newest_stash(&folder);
		let applied = sandbox.apply(&folder, Sandbox::applying(stash));
		assert!(matches!(applied, Err(GitError::UntrackedInTheWay(_))), "{applied:?}");
		assert_eq!(sandbox.text(&folder.join("inner"), &["status", "--porcelain"]), "");
	}

	#[test]
	fn apply_stash_test_program_that_a_file_from_the_stash_names_does_not_run_before_i_allowed_it() {
		let sandbox = Sandbox::new();
		let ran = sandbox.root().join("ran");
		let harmless = "[core]\n\tautocrlf = false\n";
		let folder = sandbox.committed(
			"stashed settings",
			&[(".gitattributes", b"other filter=new\n"), ("shared", harmless.as_bytes()), ("other", b"1\n")],
		);
		// the stash holds a file of settings that names a program, and the settings read that file in
		let naming = format!("{harmless}[filter \"new\"]\n\tclean = touch '{}'; cat\n", ran.display());
		fs::write(folder.join("shared"), naming).expect("written");
		sandbox.git(&folder, &["stash", "push", "--quiet"]);
		sandbox.git(&folder, &["config", "include.path", "../shared"]);
		fs::write(folder.join("other"), b"2\n").expect("written");
		let stash = sandbox.newest_stash(&folder);
		let applied = sandbox.apply(&folder, Sandbox::applying(stash));
		assert!(matches!(applied, Err(GitError::NamesPrograms(_))), "{applied:?}");
		assert!(!ran.exists(), "the program ran");
	}

	#[test]
	fn delete_stash_test_stash_goes_and_comes_back_with_its_words_after_git_has_cleaned_up() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("delete", &[("file", b"1\n")]);
		for words in ["oldest", "caf\u{e9} in the middle", "newest"] {
			fs::write(folder.join("file"), words).expect("written");
			let push = Invocation::git(Effect::Writes, &folder, &["stash", "push", "--quiet"]);
			assert!(sandbox.run(push.option("--message", words)).succeeded());
		}
		let before = sandbox.stashes(&folder);
		let middle = before[1].commit.clone();
		let deleted = sandbox.apply(&folder, Action::DeleteStash(middle.clone()));
		assert!(matches!(deleted, Ok(Done::Deleted(_))), "{deleted:?}");
		assert_eq!(sandbox.stashes(&folder), [before[0].clone(), before[2].clone()]);
		sandbox.git(&folder, &["reflog", "expire", "--expire=now", "refs/heads/main", "HEAD"]);
		sandbox.git(&folder, &["gc", "--quiet", "--prune=now"]);
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Delete stash"))));
		// it is back on top, which is the one place where git puts a stash
		let back = sandbox.stashes(&folder);
		let words = back.iter().map(|stash| stash.message.to_string_lossy().into_owned());
		assert_eq!(words.collect::<Vec<_>>(), ["On main: caf\u{e9} in the middle", "On main: newest", "On main: oldest"]);
		assert_eq!(back[0].commit, middle);
		// and what it holds can be applied
		let applied = sandbox.apply(&folder, Sandbox::applying(middle));
		assert!(matches!(applied, Ok(Done::Applied(_))), "{applied:?}");
		assert_eq!(fs::read(folder.join("file")).expect("readable"), "caf\u{e9} in the middle".as_bytes());
	}

	#[test]
	fn delete_stash_test_undo_after_the_list_changed_again_brings_nothing_back_twice() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("changed again", &[("file", b"1\n")]);
		for words in ["one", "two"] {
			fs::write(folder.join("file"), words).expect("written");
			sandbox.git(&folder, &["stash", "push", "--quiet"]);
		}
		let newest = sandbox.newest_stash(&folder);
		assert!(matches!(sandbox.apply(&folder, Action::DeleteStash(newest)), Ok(Done::Deleted(_))));
		sandbox.git(&folder, &["stash", "drop", "--quiet"]);
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Err(GitError::UndoStale(String::from("Delete stash"))));
		assert_eq!(sandbox.stashes(&folder), []);
	}

	impl Sandbox {
		fn stashes(&self, folder: &Path) -> Vec<Stash> {
			smol::block_on(self.open(folder).stashes()).expect("a list")
		}
	}

	#[test]
	fn stashes_test_newest_first_with_the_words_git_wrote_down_and_none_where_there_are_none() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("stashes", &[("file", b"1\n")]);
		assert_eq!(sandbox.stashes(&folder), []);
		let messages = ["half an idea", "%H %gs caf\u{e9} \"quoted\"", "token=abc and a\ttab"];
		for message in messages {
			fs::write(folder.join("file"), message).expect("written");
			let push = Invocation::git(Effect::Writes, &folder, &["stash", "push", "--quiet"]);
			assert!(sandbox.run(push.option("--message", message)).succeeded());
		}
		// and one without words of mine, for which git writes its own
		fs::write(folder.join("file"), b"no words\n").expect("written");
		sandbox.git(&folder, &["stash", "push", "--quiet"]);
		let listed = sandbox.stashes(&folder);
		let words = listed.iter().map(|stash| stash.message.to_string_lossy().into_owned()).collect::<Vec<_>>();
		assert_eq!(words.len(), 4, "{words:?}");
		assert!(words[0].starts_with("WIP on main: "), "{words:?}");
		// git itself writes a tab down as a space
		assert_eq!(
			words[1..],
			["On main: token=abc and a tab", "On main: %H %gs caf\u{e9} \"quoted\"", "On main: half an idea"]
		);
		assert_eq!(listed[0].commit, sandbox.text(&folder, &["rev-parse", "refs/stash"]));
		assert_eq!(listed[3].commit, sandbox.text(&folder, &["rev-parse", "stash@{3}"]));
		assert!(listed.iter().all(|stash| stash.when.is_some()));
		// my own settings for logs change nothing about the list
		sandbox.git(&folder, &["config", "log.showSignature", "true"]);
		sandbox.git(&folder, &["config", "i18n.logOutputEncoding", "ISO-8859-1"]);
		assert_eq!(sandbox.stashes(&folder), listed);
	}

	#[test]
	fn stashes_test_repository_without_a_commit_has_none() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("no commit");
		assert_eq!(sandbox.stashes(&folder), []);
	}

	#[test]
	fn parse_test_malformed_and_random_output_never_panics() {
		let mut random = Random(0x57a5);
		let alphabet = b"0123456789abcdef \x00\x00\n\n\xff%";
		for _ in 0..3000 {
			let length = random.next() as usize % 200;
			let _ = Stash::parse(&random.bytes(alphabet, length));
		}
		for output in [&b"abc\n"[..], b"xyz\0message\x001\n", b"abc\0message\n", b"abc\0a\0b\0c\n"] {
			assert_eq!(Stash::parse(output), None, "{:?}", String::from_utf8_lossy(output));
		}
		assert_eq!(Stash::parse(b""), Some(Vec::new()));
	}

	#[test]
	fn save_stash_test_file_where_a_folder_was_is_named_where_no_stash_holds_it_and_comes_back() {
		for (untracked, ignored) in [(false, false), (false, true), (true, false), (true, true)] {
			let sandbox = Sandbox::new();
			let folder = sandbox.committed("in the way", &[("file", b"1\n")]);
			fs::create_dir(folder.join("dir")).expect("a folder");
			sandbox.commit(&folder, "dir/in", "1\n");
			fs::remove_dir_all(folder.join("dir")).expect("removed");
			fs::write(folder.join("dir"), b"nowhere else\n").expect("written");
			fs::set_permissions(folder.join("dir"), Permissions::from_mode(0o600)).expect("private");
			if ignored {
				Sandbox::ignoring(&folder, "/dir\n");
			}
			let start = sandbox.snapshot(&folder);
			let saved = sandbox.apply(&folder, Sandbox::save("", untracked));
			let case = format!("untracked {untracked}, ignored {ignored}: {saved:?}");
			// a stash with the files that git doesn't track holds one that is not ignored
			if untracked && !ignored {
				assert!(matches!(saved, Ok(Done::Stashed(_))), "{case}");
			} else {
				assert!(
					matches!(&saved, Ok(Done::WroteOver { entry: Some(_), files }) if files == &[PathBuf::from("dir")]),
					"{case}"
				);
			}
			let status = sandbox.text(&folder, &["status", "--porcelain"]);
			assert_eq!(status, "", "{case}");
			let undone = sandbox.apply(&folder, Action::Undo(None));
			let expected = Ok(Done::Undone(String::from("Save stash")));
			assert_eq!(undone, expected, "{case}");
			assert_eq!(sandbox.snapshot(&folder), start, "{case}");
			assert_eq!(sandbox.stashes(&folder), [], "{case}");
		}
	}

	#[test]
	fn save_stash_test_folder_in_the_place_of_a_file_which_no_stash_could_bring_back_stops_the_save() {
		for (untracked, ignored) in [(false, false), (false, true), (true, false), (true, true)] {
			let sandbox = Sandbox::new();
			let folder = sandbox.committed("in the way", &[("file", b"1\n"), ("other", b"1\n")]);
			fs::write(folder.join("other"), b"mine\n").expect("written");
			fs::remove_file(folder.join("file")).expect("removed");
			fs::create_dir(folder.join("file")).expect("a folder");
			fs::write(folder.join("file/x"), b"nowhere else\n").expect("written");
			if ignored {
				Sandbox::ignoring(&folder, "x\n");
			}
			let start = sandbox.snapshot(&folder);
			assert_eq!(
				sandbox.apply(&folder, Sandbox::save("", untracked)),
				Err(GitError::UntrackedInTheWay(PathBuf::from("file/x"))),
				"untracked {untracked}, ignored {ignored}"
			);
			assert_eq!(sandbox.snapshot(&folder), start);
			assert_eq!(sandbox.stashes(&folder), []);
		}
	}

	#[test]
	fn put_stashes_back_test_save_is_not_undone_into_a_file_that_was_committed_or_staged_since() {
		for since in ["committed", "staged"] {
			let sandbox = Sandbox::new();
			let folder = sandbox.committed("since", &[("file", b"1\n"), ("other", b"1\n")]);
			fs::write(folder.join("file"), b"mine\n").expect("written");
			assert!(matches!(sandbox.apply(&folder, Sandbox::save("", false)), Ok(Done::Stashed(_))));
			fs::write(folder.join("file"), b"since\n").expect("written");
			sandbox.git(&folder, &["add", "file"]);
			if since == "committed" {
				sandbox.git(&folder, &["commit", "--quiet", "--message=since"]);
			}
			let start = sandbox.snapshot(&folder);
			assert_eq!(
				sandbox.apply(&folder, Action::Undo(None)),
				Err(GitError::UndoStale(String::from("Save stash"))),
				"{since}"
			);
			assert_eq!(sandbox.snapshot(&folder), start, "{since}");
			assert_eq!(sandbox.stashes(&folder).len(), 1, "{since}");
		}
	}

	#[test]
	fn put_stashes_back_test_change_beside_what_the_stash_holds_does_not_stand_in_the_way() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("beside", &[("file", b"1\n"), ("other", b"1\n")]);
		fs::write(folder.join("file"), b"mine\n").expect("written");
		assert!(matches!(sandbox.apply(&folder, Sandbox::save("", false)), Ok(Done::Stashed(_))));
		fs::write(folder.join("other"), b"since\n").expect("written");
		sandbox.git(&folder, &["add", "other"]);
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Save stash"))));
		assert_eq!(fs::read(folder.join("file")).expect("readable"), b"mine\n");
		assert_eq!(sandbox.staged(&folder, "other"), b"since\n");
	}

	#[test]
	fn put_stashes_back_test_file_that_appeared_where_the_stash_writes_is_not_overwritten() {
		// a file that was staged as new and is ignored now, and a file that git didn't track
		for (name, untracked) in [("added", false), ("new", true)] {
			let sandbox = Sandbox::new();
			let folder = sandbox.with_work("appeared");
			fs::write(folder.join("added"), b"staged as new\n").expect("written");
			sandbox.git(&folder, &["add", "added"]);
			assert!(matches!(sandbox.apply(&folder, Sandbox::save("", untracked)), Ok(Done::Stashed(_))));
			assert!(!folder.join(name).exists(), "{name}");
			Sandbox::ignoring(&folder, "added\n");
			fs::write(folder.join(name), b"nowhere else\n").expect("written");
			let start = sandbox.snapshot(&folder);
			assert_eq!(
				sandbox.apply(&folder, Action::Undo(None)),
				Err(GitError::UntrackedInTheWay(PathBuf::from(name))),
				"{name}"
			);
			assert_eq!(sandbox.snapshot(&folder), start, "{name}");
			assert_eq!(sandbox.stashes(&folder).len(), 1, "{name}");
		}
	}

	#[test]
	fn delete_stash_test_stash_that_is_listed_twice_goes_once_and_comes_back() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("twice", &[("file", b"1\n")]);
		fs::write(folder.join("file"), b"put aside\n").expect("written");
		sandbox.git(&folder, &["stash", "push", "--quiet"]);
		let twice = sandbox.newest_stash(&folder);
		fs::write(folder.join("file"), b"another one\n").expect("written");
		sandbox.git(&folder, &["stash", "push", "--quiet"]);
		let once = sandbox.newest_stash(&folder);
		// git takes the same stash a second time when it is asked to
		let again = Invocation::git(Effect::Writes, &folder, &["stash", "store", "--quiet"])
			.option("--message", "again")
			.hash(&twice);
		assert!(sandbox.run(again.expect("a hash")).succeeded());
		let commits = || {
			let stashes = sandbox.stashes(&folder);
			Vec::from_iter(stashes.into_iter().map(|stash| stash.commit))
		};
		assert_eq!(commits(), [twice.clone(), once.clone(), twice.clone()]);
		assert!(matches!(sandbox.apply(&folder, Action::DeleteStash(twice.clone())), Ok(Done::Deleted(_))));
		assert_eq!(commits(), [once.clone(), twice.clone()]);
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Delete stash"))));
		assert_eq!(commits(), [twice.clone(), once, twice]);
	}

	impl Sandbox {
		/// a repository with one file whose changes git doesn't always see: its line ends are git's business, or
		/// a filter of my own keeps the output of a run out of the repository
		/// the file has a change that git sees, and what is given back is content that git takes for the
		/// committed one
		fn with_a_file_that_git_reads_differently(&self, how: &str) -> (PathBuf, &'static [u8]) {
			fs::write(self.root().join("home/.gitconfig"), "[filter \"without-output\"]\n\tclean = sed s/output.*/output/\n")
				.expect("the config is written");
			let (attributes, unseen): (&[u8], &[u8]) = match how {
				"line ends" => (b"file text=auto\n", b"code\r\noutput\r\n"),
				_ => (b"file filter=without-output\n", b"code\noutput of a later run\n"),
			};
			let files = [(".gitattributes", attributes), ("file", b"code\noutput\n")];
			let folder = self.committed(how, &files);
			fs::write(folder.join("file"), b"CODE\noutput\n").expect("written");
			(folder, unseen)
		}
	}

	#[test]
	fn put_stashes_back_test_save_is_not_undone_over_an_edit_that_git_does_not_see() {
		for how in ["line ends", "a filter"] {
			let sandbox = Sandbox::new();
			let (folder, unseen) = sandbox.with_a_file_that_git_reads_differently(how);
			assert!(matches!(sandbox.apply(&folder, Sandbox::save("", false)), Ok(Done::Stashed(_))));
			fs::write(folder.join("file"), unseen).expect("written");
			assert_eq!(sandbox.text(&folder, &["status", "--porcelain"]), "", "{how}");
			assert_eq!(
				sandbox.apply(&folder, Action::Undo(None)),
				Err(GitError::UndoStale(String::from("Save stash"))),
				"{how}"
			);
			assert_eq!(fs::read(folder.join("file")).expect("readable"), unseen, "{how}");
			assert_eq!(sandbox.stashes(&folder).len(), 1, "{how}");
		}
	}

	#[test]
	fn apply_stash_test_file_that_was_only_written_anew_is_no_change_to_save() {
		// an older git takes such a file for a changed one, as the git that apple ships does
		for git in ["git", "/usr/bin/git"] {
			let sandbox = Sandbox::with_git(PathBuf::from(git));
			let folder = sandbox.committed("anew", &[("file", b"1\n"), ("other", b"1\n")]);
			fs::write(folder.join("file"), b"put aside\n").expect("written");
			sandbox.git(&folder, &["stash", "push", "--quiet"]);
			sandbox.touch(&folder.join("other"));
			let stash = sandbox.newest_stash(&folder);
			let applied = sandbox.apply(&folder, Sandbox::applying(stash));
			assert!(matches!(applied, Ok(Done::Applied(_))), "{git}: {applied:?}");
		}
	}

	#[test]
	fn apply_stash_test_undo_brings_back_an_edit_that_git_did_not_see() {
		for how in ["line ends", "a filter"] {
			let sandbox = Sandbox::new();
			let (folder, unseen) = sandbox.with_a_file_that_git_reads_differently(how);
			sandbox.git(&folder, &["stash", "push", "--quiet"]);
			fs::write(folder.join("file"), unseen).expect("written");
			assert_eq!(sandbox.text(&folder, &["status", "--porcelain"]), "", "{how}");
			let stash = sandbox.newest_stash(&folder);
			let applied = sandbox.apply(&folder, Sandbox::applying(stash));
			assert!(matches!(applied, Ok(Done::Applied(_))), "{how}: {applied:?}");
			assert_eq!(fs::read(folder.join("file")).expect("readable"), b"CODE\noutput\n", "{how}");
			assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Apply stash"))), "{how}");
			assert_eq!(fs::read(folder.join("file")).expect("readable"), unseen, "{how}");
		}
	}

	#[test]
	fn save_stash_test_file_that_the_index_let_go_of_keeps_what_only_the_disk_held() {
		for (untracked, ignored) in [(false, false), (false, true), (true, false), (true, true)] {
			let sandbox = Sandbox::new();
			let folder = sandbox.committed("let go", &[("local.env", b"1\n"), ("other", b"1\n")]);
			sandbox.git(&folder, &["rm", "--quiet", "--cached", "local.env"]);
			if ignored {
				Sandbox::ignoring(&folder, "local.env\n");
			}
			fs::write(folder.join("local.env"), b"nowhere else\n").expect("written");
			let saved = sandbox.apply(&folder, Sandbox::save("", untracked));
			let on_disk = fs::read(folder.join("local.env")).ok();
			let in_a_stash = sandbox.stashes(&folder).iter().any(|stash| {
				["", "^3"].iter().any(|part| {
					let show = Invocation::git(Effect::Reads, &folder, &["cat-file", "blob"]);
					let name = format!("{}{part}:local.env", stash.commit);
					sandbox.run(show.operand(name).expect("a name")).output == b"nowhere else\n"
				})
			});
			assert!(
				in_a_stash || on_disk.as_deref() == Some(b"nowhere else\n"),
				"untracked {untracked}, ignored {ignored}: {saved:?}, the file now holds {:?}",
				on_disk.map(|content| String::from_utf8_lossy(&content).into_owned())
			);
		}
	}

	#[test]
	fn save_stash_test_merge_or_pick_that_waits_for_its_commit_is_still_one_after_the_undo() {
		let cases: [(&str, &[&'static str], &[&'static str]); 3] = [
			("a merge", &["merge", "--quiet", "--no-ff", "--no-commit", "other"], &["rev-parse", "MERGE_HEAD"]),
			("a pick", &["cherry-pick", "other"], &["rev-parse", "CHERRY_PICK_HEAD"]),
			("a revert", &["revert", "--no-commit", "other"], &["rev-parse", "REVERT_HEAD"]),
		];
		let mut ended = Vec::new();
		for (case, start, mark) in cases {
			let sandbox = Sandbox::new();
			let folder = sandbox.with_other_branch("waiting");
			if case == "a pick" {
				// it stops in a conflict, which is solved and staged
				sandbox.commit(&folder, "file", "mine\n");
				let picked = sandbox.run(Invocation::git(Effect::Writes, &folder, start));
				assert!(!picked.succeeded(), "{case}");
				fs::write(folder.join("file"), b"solved\n").expect("written");
				sandbox.git(&folder, &["add", "file"]);
			} else {
				if case == "a revert" {
					sandbox.git(&folder, &["merge", "--quiet", "other"]);
				}
				sandbox.git(&folder, start);
			}
			let waiting = sandbox.text(&folder, mark);
			let before = sandbox.snapshot(&folder);
			let saved = sandbox.apply(&folder, Sandbox::save("", false));
			let undone = sandbox.apply(&folder, Action::Undo(None));
			assert_eq!(sandbox.snapshot(&folder), before, "{case}");
			let marked = sandbox.run(Invocation::git(Effect::Reads, &folder, mark));
			if String::from_utf8_lossy(&marked.output).trim_end() != waiting {
				ended.push(format!("{case}: saved {saved:?}, undone {undone:?}"));
			}
		}
		assert_eq!(ended, Vec::<String>::new());
	}

	#[test]
	fn put_stashes_back_test_file_that_was_only_changed_in_the_index_and_was_staged_or_committed_since() {
		let mut overwritten = Vec::new();
		for since in ["staged", "committed"] {
			let sandbox = Sandbox::new();
			let lines = b"1\n2\n3\n4\n5\n6\n7\n8\n9\n";
			let folder = sandbox.committed("only staged", &[("file", lines), ("other", b"1\n")]);
			// the change is staged, and the file itself is as the commit has it
			fs::write(folder.join("file"), b"one\n2\n3\n4\n5\n6\n7\n8\n9\n").expect("written");
			sandbox.git(&folder, &["add", "file"]);
			fs::write(folder.join("file"), lines).expect("written");
			let saved = sandbox.apply(&folder, Sandbox::save("", false));
			assert!(matches!(saved, Ok(Done::Stashed(_))), "{saved:?}");
			fs::write(folder.join("file"), b"1\n2\n3\n4\n5\n6\n7\n8\nnine\n").expect("written");
			sandbox.git(&folder, &["add", "file"]);
			if since == "committed" {
				sandbox.git(&folder, &["commit", "--quiet", "--message=since"]);
			}
			let start = sandbox.snapshot(&folder);
			let undone = sandbox.apply(&folder, Action::Undo(None));
			if sandbox.snapshot(&folder) != start {
				let staged = sandbox.staged(&folder, "file");
				let staged = String::from_utf8_lossy(&staged).into_owned();
				overwritten.push(format!("{since}: {undone:?}, staged is now {staged:?}"));
			}
		}
		assert_eq!(overwritten, Vec::<String>::new());
	}

	#[test]
	fn put_stashes_back_test_my_settings_for_patches_do_not_change_what_was_staged() {
		let mut changed = Vec::new();
		// before 2.98 git brings back what was staged as a patch, which these settings have a say in
		for git in ["git", "/usr/bin/git"] {
			for whitespace in ["fix", "error"] {
				let sandbox = Sandbox::with_git(PathBuf::from(git));
				fs::write(sandbox.root().join("home/.gitconfig"), format!("[apply]\n\twhitespace = {whitespace}\n"))
					.expect("written");
				let folder = sandbox.committed("whitespace", &[("file", b"1\n")]);
				fs::write(folder.join("file"), b"1\ntwo spaces at the end  \n").expect("written");
				sandbox.git(&folder, &["add", "file"]);
				let start = sandbox.snapshot(&folder);
				let saved = sandbox.apply(&folder, Sandbox::save("", false));
				assert!(matches!(saved, Ok(Done::Stashed(_))), "{saved:?}");
				let undone = sandbox.apply(&folder, Action::Undo(None));
				if undone != Ok(Done::Undone(String::from("Save stash"))) || sandbox.snapshot(&folder) != start {
					changed.push(format!("{git}, {whitespace}: {undone:?}"));
				}
			}
		}
		assert_eq!(changed, Vec::<String>::new());
	}

	#[test]
	fn put_stashes_back_test_staged_submodule_does_not_stand_in_the_way_of_its_own_undo() {
		let mut stuck = Vec::new();
		for case in ["added", "moved on"] {
			let sandbox = Sandbox::new();
			sandbox.committed("inner", &[("file", b"1\n")]);
			let folder = sandbox.committed("outer", &[("file", b"1\n")]);
			sandbox.git(&folder, &["config", "--global", "protocol.file.allow", "always"]);
			sandbox.git(&folder, &["submodule", "--quiet", "add", "../inner", "inner"]);
			if case == "moved on" {
				sandbox.git(&folder, &["commit", "--quiet", "--message=a submodule"]);
				sandbox.commit(&folder.join("inner"), "file", "2\n");
				sandbox.git(&folder, &["add", "inner"]);
			}
			fs::write(folder.join("file"), b"mine\n").expect("written");
			let start = sandbox.snapshot(&folder);
			let saved = sandbox.apply(&folder, Sandbox::save("", false));
			let undone = sandbox.apply(&folder, Action::Undo(None));
			if sandbox.snapshot(&folder) != start {
				stuck.push(format!("{case}: saved {saved:?}, undone {undone:?}"));
			}
		}
		assert_eq!(stuck, Vec::<String>::new());
	}

	#[test]
	fn save_stash_test_file_renamed_in_its_letters_alone_is_there_afterwards_and_comes_back() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("letters", &[("README", b"1\n"), ("other", b"1\n")]);
		sandbox.git(&folder, &["mv", "README", "readme"]);
		let start = sandbox.snapshot(&folder);
		let saved = sandbox.apply(&folder, Sandbox::save("", false));
		assert!(matches!(saved, Ok(Done::Stashed(_))), "{saved:?}");
		assert_eq!(sandbox.text(&folder, &["status", "--porcelain"]), "");
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Save stash"))));
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn save_stash_test_folder_that_can_not_be_cleared_leaves_a_way_back() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_work("locked");
		fs::create_dir(folder.join("locked")).expect("a folder");
		fs::write(folder.join("locked/in"), b"nowhere else\n").expect("written");
		let locked = |mode| {
			fs::set_permissions(folder.join("locked"), Permissions::from_mode(mode)).expect("a mode that can be set");
		};
		let start = sandbox.snapshot(&folder);
		locked(0o555);
		let saved = sandbox.apply(&folder, Sandbox::save("", true));
		locked(0o755);
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(sandbox.snapshot(&folder), start, "saved {saved:?}, undone {undone:?}");
	}

	#[test]
	fn save_stash_test_every_kind_of_change_comes_back_through_undo() {
		for (untracked, sha256) in [(false, false), (true, false), (true, true)] {
			let sandbox = Sandbox::new();
			let folder = sandbox.root().join("kinds");
			fs::create_dir(&folder).expect("a folder");
			let format = if sha256 { "--object-format=sha256" } else { "--object-format=sha1" };
			sandbox.git(&folder, &["init", "--quiet", "--initial-branch=main", format]);
			let names = [
				"-n",
				"a b",
				"line\nfeed",
				"gone",
				"staged gone",
				"from",
				"script",
				"link",
				"becomes link",
				"binary",
				"no end",
				"empty",
				"folder",
				":(glob)*",
				"caf\u{e9}",
				"only staged",
				"tab\tname",
			];
			for name in names {
				fs::write(folder.join(name), format!("{name}\n1\n2\n3\n")).expect("written");
			}
			fs::remove_file(folder.join("link")).expect("removed");
			symlink("a b", folder.join("link")).expect("a link");
			sandbox.git(&folder, &["add", "--all"]);
			sandbox.git(&folder, &["commit", "--quiet", "--message=start"]);
			let write = |name: &str, content: &[u8]| {
				fs::write(folder.join(name), content).expect("written");
			};
			write("only staged", b"staged alone\n");
			write("binary", b"\0\xff\x01staged");
			write("empty", b"");
			fs::remove_file(folder.join("folder")).expect("removed");
			fs::create_dir(folder.join("folder")).expect("a folder");
			write("folder/in", b"1\n");
			fs::rename(folder.join("from"), folder.join("to")).expect("renamed");
			fs::remove_file(folder.join("staged gone")).expect("removed");
			sandbox.git(&folder, &["add", "--all"]);
			write("only staged", b"only staged\n1\n2\n3\n");
			for name in ["-n", "a b", "line\nfeed", ":(glob)*", "caf\u{e9}", "tab\tname"] {
				write(name, b"changed\r\nand no end");
			}
			write("binary", b"\0\xff\x02 not staged");
			write("no end", b"no end");
			fs::remove_file(folder.join("gone")).expect("removed");
			Sandbox::make_executable(&folder.join("script"));
			fs::remove_file(folder.join("link")).expect("removed");
			symlink("nowhere", folder.join("link")).expect("a link");
			fs::remove_file(folder.join("becomes link")).expect("removed");
			symlink("a b", folder.join("becomes link")).expect("a link");
			// and what git doesn't know, also under names that git reads as something else
			fs::create_dir(folder.join("new folder")).expect("a folder");
			for name in ["-new", "new folder/ a\n", ":new", "caf\u{e9} new", "ignored"] {
				write(name, b"new\0\r\n");
			}
			write("big", &vec![b'x'; 5_000_000]);
			Sandbox::make_executable(&folder.join(":new"));
			symlink("ignored", folder.join("new link")).expect("a link");
			Sandbox::ignoring(&folder, "ignored\n");
			let start = sandbox.snapshot(&folder);
			let saved = sandbox.apply(&folder, Sandbox::save("--index\nsecond line", untracked));
			assert!(matches!(saved, Ok(Done::Stashed(_))), "{saved:?}");
			assert_eq!(sandbox.text(&folder, &["status", "--porcelain", "--untracked-files=no"]), "");
			assert_eq!(folder.join("big").exists(), !untracked);
			assert!(folder.join("ignored").exists());
			assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Save stash"))));
			assert_eq!(sandbox.snapshot(&folder), start, "{untracked} {sha256}");
		}
	}

	#[test]
	fn save_stash_test_repository_of_its_own_inside_is_not_touched() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_work("around");
		for name in ["nested", "nested empty"] {
			let nested = folder.join(name);
			fs::create_dir(&nested).expect("a folder");
			sandbox.git(&nested, &["init", "--quiet"]);
			if name == "nested" {
				sandbox.commit(&nested, "in", "1\n");
			}
			fs::write(nested.join("work"), b"nowhere else\n").expect("written");
		}
		let start = sandbox.snapshot(&folder);
		let saved = sandbox.apply(&folder, Sandbox::save("", true));
		for name in ["nested", "nested empty"] {
			assert_eq!(
				fs::read(folder.join(name).join("work")).ok().as_deref(),
				Some(&b"nowhere else\n"[..]),
				"{name}: {saved:?}"
			);
		}
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(sandbox.snapshot(&folder), start, "saved {saved:?}, undone {undone:?}");
	}

	#[test]
	fn save_stash_test_conflict_empty_repository_and_locked_index_change_nothing() {
		let sandbox = Sandbox::new();
		let conflict = sandbox.with_other_branch("conflict");
		sandbox.commit(&conflict, "file", "mine\n");
		let merge = Invocation::git(Effect::Writes, &conflict, &["merge", "--quiet", "other"]);
		assert!(!sandbox.run(merge).succeeded());
		let empty = sandbox.repository("empty");
		fs::write(empty.join("staged"), b"1\n").expect("written");
		sandbox.git(&empty, &["add", "staged"]);
		let announced = sandbox.with_work("announced");
		sandbox.git(&announced, &["add", "--intent-to-add", "new"]);
		let locked = sandbox.with_work("locked");
		fs::write(locked.join(".git/index.lock"), b"").expect("written");
		for folder in [conflict, empty, announced, locked] {
			for untracked in [false, true] {
				let start = sandbox.snapshot(&folder);
				let saved = sandbox.apply(&folder, Sandbox::save("", untracked));
				assert!(saved.is_err(), "{folder:?}: {saved:?}");
				assert_eq!(sandbox.snapshot(&folder), start, "{folder:?}");
				assert_eq!(sandbox.stashes(&folder), [], "{folder:?}");
				assert_eq!(sandbox.undoable(&folder), Ok(None), "{folder:?}");
			}
		}
	}

	#[test]
	fn save_stash_test_changed_attributes_and_ignore_rules_that_are_stashed_with_the_files() {
		for untracked in [false, true] {
			let sandbox = Sandbox::new();
			let folder =
				sandbox.committed("attributes", &[(".gitattributes", b"file text eol=crlf\n"), ("file", b"1\r\n2\r\n")]);
			fs::write(folder.join(".gitattributes"), b"file text eol=lf\n").expect("written");
			fs::write(folder.join("file"), b"1\n2\n3\n").expect("written");
			fs::write(folder.join(".gitignore"), b"ignored\n").expect("written");
			fs::write(folder.join("ignored"), b"nowhere else\n").expect("written");
			let start = sandbox.snapshot(&folder);
			let saved = sandbox.apply(&folder, Sandbox::save("", untracked));
			assert!(matches!(saved, Ok(Done::Stashed(_))), "{saved:?}");
			let undone = sandbox.apply(&folder, Action::Undo(None));
			assert_eq!(sandbox.snapshot(&folder), start, "{untracked}: {undone:?}");
		}
	}

	#[test]
	fn save_stash_test_linked_worktree_and_detached_head_get_their_own_changes_back() {
		let sandbox = Sandbox::new();
		let main = sandbox.with_work("main");
		sandbox.git(&main, &["worktree", "add", "--quiet", "--detach", "../linked"]);
		let linked = sandbox.root().join("linked");
		fs::write(linked.join("file"), b"linked\n").expect("written");
		// a linked worktree has its git folder elsewhere, which only opening it finds out
		let opened = Repository::open(&linked, Arc::clone(sandbox.runner()), &[]);
		let repository = smol::block_on(opened).expect("a repository");
		let (start, beside) = (sandbox.snapshot(&linked), sandbox.snapshot(&main));
		let saved = smol::block_on(repository.apply(Sandbox::save("", true)));
		assert!(matches!(saved, Ok(Done::Stashed(_))), "{saved:?}");
		assert_eq!(sandbox.apply(&main, Action::Undo(None)), Ok(Done::NothingToUndo));
		assert_eq!(smol::block_on(repository.apply(Action::Undo(None))), Ok(Done::Undone(String::from("Save stash"))));
		assert_eq!(sandbox.snapshot(&linked), start);
		assert_eq!(sandbox.snapshot(&main), beside);
	}

	#[test]
	fn put_stashes_back_test_link_or_mode_or_folder_that_changed_since_is_left_alone() {
		for since in ["a link", "a mode", "a folder", "gone", "a link above"] {
			let sandbox = Sandbox::new();
			let folder = sandbox.repository("since");
			fs::create_dir(folder.join("in")).expect("a folder");
			sandbox.commit(&folder, "in/file", "1\n");
			let file = folder.join("in/file");
			fs::write(&file, b"mine\n").expect("written");
			assert!(matches!(sandbox.apply(&folder, Sandbox::save("", false)), Ok(Done::Stashed(_))));
			if since == "a mode" {
				Sandbox::make_executable(&file);
			} else {
				fs::remove_file(&file).expect("removed");
			}
			match since {
				"a link" => symlink("nowhere", &file).expect("a link"),
				"a folder" => {
					fs::create_dir(&file).expect("a folder");
					fs::write(file.join("deep"), b"nowhere else\n").expect("written");
				}
				"a link above" => {
					let outside = sandbox.root().join("outside");
					fs::create_dir(&outside).expect("a folder");
					fs::write(outside.join("file"), b"1\n").expect("written");
					fs::remove_dir(folder.join("in")).expect("removed");
					symlink(&outside, folder.join("in")).expect("a link");
				}
				_ => {}
			}
			let start = sandbox.snapshot(&folder);
			let undone = sandbox.apply(&folder, Action::Undo(None));
			assert!(undone.is_err(), "{since}: {undone:?}");
			assert_eq!(sandbox.snapshot(&folder), start, "{since}");
			assert_eq!(sandbox.stashes(&folder).len(), 1, "{since}");
			if since == "a link above" {
				let outside = fs::read(sandbox.root().join("outside/file"));
				assert_eq!(outside.expect("readable"), b"1\n");
			}
		}
	}

	#[test]
	fn put_stashes_back_test_stash_dropped_outside_the_app_is_not_replaced_by_an_older_one() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("dropped", &[("file", b"1\n")]);
		fs::write(folder.join("file"), b"older\n").expect("written");
		sandbox.git(&folder, &["stash", "push", "--quiet"]);
		fs::write(folder.join("file"), b"mine\n").expect("written");
		assert!(matches!(sandbox.apply(&folder, Sandbox::save("", false)), Ok(Done::Stashed(_))));
		sandbox.git(&folder, &["stash", "drop", "--quiet"]);
		let start = sandbox.snapshot(&folder);
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Err(GitError::UndoStale(String::from("Save stash"))));
		assert_eq!(sandbox.snapshot(&folder), start);
		assert_eq!(sandbox.stashes(&folder).len(), 1);
	}

	impl Sandbox {
		/// a repository where the file that a stash changed was renamed in a later commit, which git follows when it
		/// applies the stash
		fn with_a_stash_of_a_file_renamed_since(&self, name: &str) -> PathBuf {
			let lines = b"1\n2\n3\n4\n5\n6\n7\noutput\n";
			let folder = self.committed(name, &[("file", lines)]);
			fs::write(folder.join("file"), b"put aside\n2\n3\n4\n5\n6\n7\noutput\n").expect("written");
			self.git(&folder, &["stash", "push", "--quiet"]);
			self.git(&folder, &["mv", "file", "moved"]);
			self.git(&folder, &["commit", "--quiet", "--message=renamed"]);
			folder
		}
	}

	#[test]
	fn apply_stash_test_hidden_file_that_was_renamed_since_the_stash_is_not_overwritten() {
		for mark in ["--assume-unchanged", "--skip-worktree"] {
			let sandbox = Sandbox::new();
			let folder = sandbox.with_a_stash_of_a_file_renamed_since("renamed and hidden");
			sandbox.git(&folder, &["update-index", mark, "moved"]);
			fs::write(folder.join("moved"), b"nowhere else\n").expect("written");
			let stash = sandbox.newest_stash(&folder);
			let applied = sandbox.apply(&folder, Sandbox::applying(stash));
			assert_eq!(
				String::from_utf8_lossy(&fs::read(folder.join("moved")).expect("readable")),
				"nowhere else\n",
				"{mark}: {applied:?}"
			);
		}
	}

	#[test]
	fn apply_stash_test_undo_brings_back_an_unseen_edit_of_a_file_that_was_renamed_since() {
		let sandbox = Sandbox::new();
		fs::write(
			sandbox.root().join("home/.gitconfig"),
			"[filter \"without-output\"]\n\tclean = sed s/output.*/output/\n",
		)
		.expect("the config is written");
		let folder = sandbox.with_a_stash_of_a_file_renamed_since("renamed and filtered");
		sandbox.commit(&folder, ".gitattributes", "moved filter=without-output\n");
		let unseen = "1\n2\n3\n4\n5\n6\n7\noutput of a later run\n";
		fs::write(folder.join("moved"), unseen).expect("written");
		assert_eq!(sandbox.text(&folder, &["status", "--porcelain"]), "");
		let stash = sandbox.newest_stash(&folder);
		let applied = sandbox.apply(&folder, Sandbox::applying(stash));
		assert!(matches!(applied, Ok(Done::Applied(_))), "{applied:?}");
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Apply stash"))));
		assert_eq!(String::from_utf8_lossy(&fs::read(folder.join("moved")).expect("readable")), unseen);
	}

	#[test]
	fn apply_stash_test_ignored_file_in_a_folder_that_was_renamed_since_comes_back() {
		for setting in ["conflict", "true"] {
			let sandbox = Sandbox::new();
			fs::write(sandbox.root().join("home/.gitconfig"), format!("[merge]\n\tdirectoryRenames = {setting}\n"))
				.expect("the config is written");
			let folder = sandbox.repository("renamed folder");
			fs::create_dir(folder.join("before")).expect("a folder");
			sandbox.commit(&folder, "before/one", "1\n2\n3\n");
			sandbox.commit(&folder, "before/two", "4\n5\n6\n");
			fs::write(folder.join("before/local.env"), b"from the stash\n").expect("written");
			sandbox.git(&folder, &["add", "before/local.env"]);
			sandbox.git(&folder, &["stash", "push", "--quiet"]);
			sandbox.git(&folder, &["mv", "before", "after"]);
			sandbox.git(&folder, &["commit", "--quiet", "--message=renamed"]);
			Sandbox::ignoring(&folder, "local.env\n");
			fs::write(folder.join("after/local.env"), b"nowhere else\n").expect("written");
			let stash = sandbox.newest_stash(&folder);
			let start = sandbox.snapshot(&folder);
			let applied = sandbox.apply(&folder, Sandbox::applying(stash));
			assert!(applied.is_ok(), "{setting}: {applied:?}");
			// whether git followed the folder or left the new file where it was is git's business, and what it wrote
			// over is said
			let env = fs::read(folder.join("after/local.env")).expect("readable");
			let is_told = matches!(applied, Ok(Done::WroteOver { .. } | Done::AppliedWithConflicts { .. }));
			assert_eq!(env != b"nowhere else\n", is_told, "{setting}: {applied:?}");
			let undone = sandbox.apply(&folder, Action::Undo(None));
			assert_eq!(sandbox.snapshot(&folder), start, "{setting}: {undone:?}");
		}
	}

	#[test]
	fn apply_stash_test_undo_takes_a_file_out_again_that_was_staged_as_new() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("staged as new", &[("file", b"1\n")]);
		fs::write(folder.join("added"), b"staged as new\n").expect("written");
		sandbox.git(&folder, &["add", "added"]);
		sandbox.git(&folder, &["stash", "push", "--quiet"]);
		let start = sandbox.snapshot(&folder);
		let stash = sandbox.newest_stash(&folder);
		let applied = sandbox.apply(&folder, Sandbox::applying(stash.clone()));
		assert!(matches!(applied, Ok(Done::Applied(_))), "{applied:?}");
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Apply stash"))));
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn delete_stash_test_two_deleted_stashes_come_back_one_undo_after_the_other() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("two deleted", &[("file", b"1\n")]);
		for words in ["one", "two", "three"] {
			fs::write(folder.join("file"), words).expect("written");
			sandbox.git(&folder, &["stash", "push", "--quiet"]);
		}
		let before = sandbox.stashes(&folder);
		for deleted in [&before[2], &before[1]] {
			assert!(matches!(sandbox.apply(&folder, Action::DeleteStash(deleted.commit.clone())), Ok(Done::Deleted(_))));
		}
		let undone = [(); 2].map(|()| sandbox.apply(&folder, Action::Undo(None)));
		let done = || Ok(Done::Undone(String::from("Delete stash")));
		assert_eq!(undone, [done(), done()]);
		assert_eq!(sandbox.stashes(&folder).len(), 3);
	}

	#[test]
	fn delete_stash_test_undo_brings_back_the_words_of_the_list_and_not_those_of_the_commit() {
		let sandbox = Sandbox::new();
		// words of two lines, which git writes into the list as one
		let lines = sandbox.committed("two lines", &[("file", b"1\n")]);
		fs::write(lines.join("file"), b"put aside\n").expect("written");
		assert!(matches!(
			sandbox.apply(&lines, Sandbox::save("half an idea\nand the rest of it", false)),
			Ok(Done::Stashed(_))
		));
		// and a stash that another tool made, with words that stand in the list alone
		let stored = sandbox.committed("stored", &[("file", b"1\n")]);
		fs::write(stored.join("file"), b"put aside\n").expect("written");
		let made = sandbox.text(&stored, &["stash", "create"]);
		let store = Invocation::git(Effect::Writes, &stored, &["stash", "store", "--quiet"])
			.option("--message", "before the upgrade")
			.hash(&made);
		assert!(sandbox.run(store.expect("a hash")).succeeded());
		let words = |folder: &Path| {
			let stashes = sandbox.stashes(folder);
			Vec::from_iter(stashes.into_iter().map(|stash| stash.message))
		};
		let folders = [lines, stored];
		let before = folders.each_ref().map(|folder| words(folder));
		for folder in &folders {
			let stash = sandbox.newest_stash(folder);
			assert!(matches!(sandbox.apply(folder, Action::DeleteStash(stash)), Ok(Done::Deleted(_))));
			assert_eq!(sandbox.apply(folder, Action::Undo(None)), Ok(Done::Undone(String::from("Delete stash"))));
		}
		assert_eq!(folders.each_ref().map(|folder| words(folder)), before);
	}

	#[test]
	fn apply_stash_test_stash_that_moves_a_submodule_can_be_applied() {
		let sandbox = Sandbox::new();
		sandbox.committed("inner", &[("inside", b"1\n")]);
		let folder = sandbox.committed("outer", &[("file", b"1\n")]);
		sandbox.git(&folder, &["-c", "protocol.file.allow=always", "submodule", "--quiet", "add", "../inner", "sub"]);
		sandbox.git(&folder, &["commit", "--quiet", "--message=submodule"]);
		sandbox.commit(&folder.join("sub"), "inside", "2\n");
		fs::write(folder.join("file"), b"put aside\n").expect("written");
		sandbox.git(&folder, &["stash", "push", "--quiet"]);
		let stash = sandbox.newest_stash(&folder);
		let applied = sandbox.apply(&folder, Sandbox::applying(stash));
		assert!(matches!(applied, Ok(Done::Applied(_))), "{applied:?}");
		assert_eq!(fs::read(folder.join("file")).expect("readable"), b"put aside\n");
	}

	#[test]
	fn delete_stash_test_entry_that_is_no_stash_is_refused_and_changes_nothing() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("no stash", &[("file", b"1\n")]);
		sandbox.commit(&folder, "file", "2\n");
		sandbox.git(&folder, &["update-ref", "--create-reflog", "-m", "by another tool", "refs/stash", "HEAD"]);
		let before = sandbox.stashes(&folder);
		let start = sandbox.snapshot(&folder);
		let applied = sandbox.apply(&folder, Sandbox::applying(before[0].commit.clone()));
		assert!(applied.is_err(), "{applied:?}");
		assert_eq!(sandbox.snapshot(&folder), start);
		let deleted = sandbox.apply(&folder, Action::DeleteStash(before[0].commit.clone()));
		assert!(matches!(deleted, Err(GitError::Refused(_))), "{deleted:?}");
		assert_eq!(sandbox.stashes(&folder), before);
		assert_eq!(sandbox.undoable(&folder), Ok(None));
	}

	#[test]
	fn delete_stash_test_only_stash_of_a_sha256_repository_with_a_branch_and_a_tag_named_stash() {
		let sandbox = Sandbox::new();
		let folder = sandbox.root().join("sha256");
		fs::create_dir(&folder).expect("a new folder");
		sandbox.git(&folder, &["init", "--quiet", "--object-format=sha256", "--initial-branch=main"]);
		sandbox.commit(&folder, "file", "1\n");
		sandbox.git(&folder, &["branch", "stash"]);
		sandbox.git(&folder, &["tag", "stash"]);
		sandbox.git(&folder, &["checkout", "--quiet", "--detach"]);
		fs::write(folder.join("file"), b"put aside\n").expect("written");
		sandbox.git(&folder, &["stash", "push", "--quiet", "--message=mine"]);
		let before = sandbox.stashes(&folder);
		assert_eq!(before[0].commit.len(), 64);
		let start = sandbox.snapshot(&folder);
		let applied = sandbox.apply(&folder, Sandbox::applying(before[0].commit.clone()));
		assert!(matches!(applied, Ok(Done::Applied(_))), "{applied:?}");
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Apply stash"))));
		assert_eq!(sandbox.snapshot(&folder), start);
		let deleted = sandbox.apply(&folder, Action::DeleteStash(before[0].commit.clone()));
		assert!(matches!(deleted, Ok(Done::Deleted(_))), "{deleted:?}");
		assert_eq!(sandbox.stashes(&folder), []);
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Delete stash"))));
		assert_eq!(sandbox.stashes(&folder), before);
	}

	#[test]
	fn apply_stash_test_every_kind_of_change_beside_staged_work_comes_and_goes() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("every kind");
		let odd = "-a \"name\"\nof caf\u{e9}";
		fs::create_dir(folder.join("dir")).expect("a folder");
		fs::write(folder.join(odd), b"no line feed").expect("written");
		fs::write(folder.join("binary"), b"\0\xff\r\n").expect("written");
		fs::write(folder.join("dir/in"), b"1\n").expect("written");
		fs::write(folder.join("becomes a folder"), b"1\n").expect("written");
		fs::write(folder.join("script"), b"1\n").expect("written");
		fs::write(folder.join("gone"), b"1\n").expect("written");
		std::os::unix::fs::symlink("gone", folder.join("link")).expect("a link");
		sandbox.commit(&folder, "mine", "1\n");
		fs::write(folder.join(odd), b"").expect("written");
		fs::write(folder.join("binary"), b"\0\xfe\n").expect("written");
		fs::remove_dir_all(folder.join("dir")).expect("removed");
		fs::remove_file(folder.join("becomes a folder")).expect("removed");
		fs::remove_file(folder.join("gone")).expect("removed");
		fs::remove_file(folder.join("link")).expect("removed");
		std::os::unix::fs::symlink("elsewhere", folder.join("link")).expect("a link");
		Sandbox::make_executable(&folder.join("script"));
		let changed = sandbox.snapshot(&folder).files;
		sandbox.git(&folder, &["stash", "push", "--quiet"]);
		// staged work of mine, with more on top of it, that the stash doesn't touch
		fs::write(folder.join("mine"), b"staged\n").expect("written");
		sandbox.git(&folder, &["add", "mine"]);
		fs::write(folder.join("mine"), b"staged\nand more\n").expect("written");
		let start = sandbox.snapshot(&folder);
		let stash = sandbox.newest_stash(&folder);
		let applied = sandbox.apply(&folder, Sandbox::applying(stash));
		assert!(matches!(applied, Ok(Done::Applied(_))), "{applied:?}");
		let mut now = sandbox.snapshot(&folder);
		assert_eq!(now.index, start.index);
		now.files.remove(Path::new("mine"));
		let mut wanted = changed;
		wanted.remove(Path::new("mine"));
		assert_eq!(now.files, wanted);
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Apply stash"))));
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn apply_stash_test_change_of_mine_in_the_same_file_stays_as_it_is() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_work("same file");
		sandbox.git(&folder, &["stash", "push", "--quiet"]);
		fs::write(folder.join("file"), b"mine now\n").expect("written");
		let start = sandbox.snapshot(&folder);
		let stash = sandbox.newest_stash(&folder);
		let applied = sandbox.apply(&folder, Sandbox::applying(stash));
		assert!(matches!(applied, Err(GitError::Refused(_))), "{applied:?}");
		assert_eq!(sandbox.snapshot(&folder), start);
		assert_eq!(sandbox.undoable(&folder), Ok(None));
	}

	#[test]
	fn put_stashes_back_test_ignored_file_in_a_folder_that_was_renamed_since_is_not_overwritten() {
		for setting in ["conflict", "true"] {
			let sandbox = Sandbox::new();
			fs::write(sandbox.root().join("home/.gitconfig"), format!("[merge]\n\tdirectoryRenames = {setting}\n"))
				.expect("the config is written");
			let folder = sandbox.repository("renamed folder");
			fs::create_dir(folder.join("before")).expect("a folder");
			sandbox.commit(&folder, "before/one", "1\n2\n3\n");
			sandbox.commit(&folder, "before/two", "4\n5\n6\n");
			fs::write(folder.join("before/local.env"), b"from the stash\n").expect("written");
			sandbox.git(&folder, &["add", "before/local.env"]);
			assert!(matches!(sandbox.apply(&folder, Sandbox::save("", false)), Ok(Done::Stashed(_))));
			sandbox.git(&folder, &["mv", "before", "after"]);
			sandbox.git(&folder, &["commit", "--quiet", "--message=renamed"]);
			Sandbox::ignoring(&folder, "local.env\n");
			fs::write(folder.join("after/local.env"), b"nowhere else\n").expect("written");
			let undone = sandbox.apply(&folder, Action::Undo(None));
			assert_eq!(
				String::from_utf8_lossy(&fs::read(folder.join("after/local.env")).expect("readable")),
				"nowhere else\n",
				"{setting}: {undone:?}"
			);
		}
	}

	#[test]
	fn delete_stash_test_stash_that_moved_down_the_list_since_it_was_shown_is_the_one_that_goes() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("moved down", &[("file", b"1\n")]);
		fs::write(folder.join("file"), b"shown\n").expect("written");
		sandbox.git(&folder, &["stash", "push", "--quiet"]);
		let shown = sandbox.newest_stash(&folder);
		fs::write(folder.join("file"), b"in a terminal\n").expect("written");
		sandbox.git(&folder, &["stash", "push", "--quiet"]);
		let since = sandbox.newest_stash(&folder);
		// from a worktree of its own, which has the same list
		sandbox.git(&folder, &["worktree", "add", "--quiet", "--detach", "../beside"]);
		let beside = sandbox.root().join("beside");
		let opened = Repository::open(&beside, Arc::clone(sandbox.runner()), &[]);
		let beside = smol::block_on(opened).expect("a worktree");
		let before = sandbox.stashes(&folder);
		assert!(matches!(smol::block_on(beside.apply(Action::DeleteStash(shown.clone()))), Ok(Done::Deleted(_))));
		assert_eq!(sandbox.stashes(&folder), [before[0].clone()]);
		assert_eq!(smol::block_on(beside.apply(Action::Undo(None))), Ok(Done::Undone(String::from("Delete stash"))));
		let commits = sandbox.stashes(&folder).into_iter().map(|stash| stash.commit);
		assert_eq!(commits.collect::<Vec<_>>(), [shown, since]);
	}

	#[test]
	fn save_stash_test_undo_brings_back_the_bytes_that_git_does_not_keep() {
		let cases: [(&str, &[u8], &[u8]); 2] = [
			("line ends", b"*.txt text=auto\n", b"CODE\r\noutput\r\n"),
			("a filter", b"*.txt filter=without-output\n", b"CODE\noutput of a later run\n"),
		];
		let mut lost = Vec::new();
		for (how, attributes, on_disk) in cases {
			for name in ["tracked.txt", "new.txt"] {
				let sandbox = Sandbox::new();
				sandbox.with_my_config("[filter \"without-output\"]\n\tclean = sed s/output.*/output/\n");
				let files = [(".gitattributes", attributes), ("tracked.txt", b"code\noutput\n")];
				let folder = sandbox.committed(how, &files);
				fs::write(folder.join(name), on_disk).expect("written");
				let start = sandbox.snapshot(&folder);
				let saved = sandbox.apply(&folder, Sandbox::save("", true));
				let undone = sandbox.apply(&folder, Action::Undo(None));
				if sandbox.snapshot(&folder) != start {
					let left = fs::read(folder.join(name)).unwrap_or_default();
					let left = String::from_utf8_lossy(&left).into_owned();
					lost.push(format!("{how}, {name}: saved {saved:?}, undone {undone:?}, now {left:?}"));
				}
			}
		}
		assert_eq!(lost, Vec::<String>::new());
	}

	#[test]
	fn put_stashes_back_test_stash_made_in_another_worktree_during_the_undo_is_not_the_one_popped() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("main", &[("file", b"1\n")]);
		sandbox.git(&folder, &["worktree", "add", "--quiet", "--detach", "../linked"]);
		let linked = sandbox.root().join("linked");
		fs::write(folder.join("file"), b"mine\n").expect("written");
		let saved = sandbox.apply(&folder, Sandbox::save("mine", false));
		assert!(matches!(saved, Ok(Done::Stashed(_))), "{saved:?}");
		fs::write(linked.join("file"), b"of the other worktree\n").expect("written");
		// git calls this hook when the undo keeps the stash that it is about to pop, after it looked at the list,
		// and that is when a terminal in the other worktree puts something aside
		let elsewhere = sandbox.root().join("elsewhere");
		Sandbox::with_hook(
			&folder,
			"reference-transaction",
			&format!(
				"[ \"$1\" = committed ] && grep -q refs/gooey/undo && [ ! -e '{mark}' ] || exit 0\ntouch '{mark}'\nunset $(git rev-parse --local-env-vars)\ngit -C '{linked}' stash push --quiet --message=elsewhere",
				mark = elsewhere.display(),
				linked = linked.display()
			),
		);
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert!(elsewhere.exists(), "nothing happened meanwhile: {undone:?}");
		let stashes = sandbox.stashes(&folder);
		let words = stashes.iter().map(|stash| stash.message.to_string_lossy());
		assert!(
			words.clone().any(|words| words.ends_with(": elsewhere")),
			"{undone:?}, the list is {:?}, the file holds {:?}",
			words.collect::<Vec<_>>(),
			fs::read_to_string(folder.join("file"))
		);
		assert_ne!(fs::read(folder.join("file")).expect("readable"), b"of the other worktree\n", "{undone:?}");
	}

	#[test]
	fn delete_stash_test_stash_that_the_app_saves_in_another_worktree_meanwhile_is_not_deleted() {
		// a git that takes its time right before it deletes a stash, until the other worktree has saved one or
		// has waited its turn for two seconds
		let sandbox = Sandbox::with_program(
			"here=$(dirname \"$0\")\ncase \" $* \" in *' stash drop '*)\n\ttouch \"$here/deleting\"\n\tfor turn in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20; do\n\t\t[ -e \"$here/saved\" ] && break\n\t\tsleep 0.1\n\tdone;;\nesac\nexec git \"$@\"",
		);
		let folder = sandbox.committed("main", &[("file", b"1\n")]);
		sandbox.git(&folder, &["worktree", "add", "--quiet", "--detach", "../linked"]);
		let linked = sandbox.root().join("linked");
		fs::write(folder.join("file"), b"to be deleted\n").expect("written");
		sandbox.git(&folder, &["stash", "push", "--quiet", "--message=old"]);
		let old = sandbox.newest_stash(&folder);
		fs::write(linked.join("file"), b"nowhere else\n").expect("written");
		let opened = Repository::open(&linked, Arc::clone(sandbox.runner()), &[]);
		let beside = smol::block_on(opened).expect("a worktree");
		let (deleted, saved) = thread::scope(|scope| {
			let saving = scope.spawn(|| {
				let deleting = sandbox.root().join("deleting");
				for _ in 0..1000 {
					if deleting.exists() {
						break;
					}
					thread::sleep(Duration::from_millis(10));
				}
				let saved = smol::block_on(beside.apply(Sandbox::save("work", false)));
				fs::write(sandbox.root().join("saved"), b"").expect("written");
				saved
			});
			let deleted = sandbox.apply(&folder, Action::DeleteStash(old));
			(deleted, saving.join().expect("no panic"))
		});
		assert!(matches!(saved, Ok(Done::Stashed(_))), "{saved:?}");
		let stashes = sandbox.stashes(&folder);
		let words = stashes.iter().map(|stash| stash.message.to_string_lossy());
		assert_eq!(words.collect::<Vec<_>>(), ["On (no branch): work"], "{deleted:?}");
	}

	impl Sandbox {
		/// a file that git doesn't track, in a folder which nothing can be removed from
		fn with_a_folder_that_can_not_be_cleared(folder: &Path) {
			fs::create_dir(folder.join("locked")).expect("a folder");
			fs::write(folder.join("locked/in"), b"nowhere else\n").expect("written");
			fs::set_permissions(folder.join("locked"), Permissions::from_mode(0o555)).expect("a mode that can be set");
		}

		fn unlock(folder: &Path) {
			fs::set_permissions(folder.join("locked"), Permissions::from_mode(0o755)).expect("a mode that can be set");
		}
	}

	#[test]
	fn put_stashes_back_test_stash_that_a_terminal_stored_while_the_save_ran_blocks_no_older_undo() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("meanwhile", &[("file", b"1\n")]);
		fs::write(folder.join("file"), b"staged\n").expect("written");
		assert_eq!(sandbox.apply(&folder, Action::Stage(vec![PathBuf::from("file")])), Ok(Done::Quietly));
		// git calls this hook when the save stores its stash, and that is when a terminal stores one of its own
		let mark = sandbox.root().join("stored");
		Sandbox::with_hook(
			&folder,
			"reference-transaction",
			&format!(
				"[ \"$1\" = committed ] && grep -q refs/stash && [ ! -e '{mark}' ] || exit 0\ntouch '{mark}'\nunset $(git rev-parse --local-env-vars)\ngit update-ref --create-reflog -m elsewhere refs/stash HEAD",
				mark = mark.display()
			),
		);
		let saved = sandbox.apply(&folder, Sandbox::save("mine", false));
		assert!(matches!(saved, Ok(Done::Stashed(_))), "{saved:?}");
		assert!(mark.exists(), "nothing happened meanwhile");
		let listed = sandbox.stashes(&folder);
		assert_eq!(listed.len(), 2, "{listed:?}");
		// nobody can tell which of the two the save made, so it is not taken back, and what was done before it
		// still is
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Err(GitError::UndoStale(String::from("Save stash"))));
		assert_eq!(sandbox.stashes(&folder), listed);
		assert_eq!(sandbox.undoable(&folder), Ok(Some(String::from("Stage file"))));
	}

	#[test]
	fn save_stash_test_stash_is_the_one_that_git_itself_would_have_made() {
		for message in ["", "half an idea"] {
			let sandbox = Sandbox::new();
			sandbox.with_my_config("[filter \"without-output\"]\n\tclean = sed s/output.*/output/\n");
			let made = ["by the app", "by git"].map(|name| {
				let attributes = b"*.txt text=auto\n*.log filter=without-output\n";
				let files: [(&str, &[u8]); 3] = [(".gitattributes", attributes), ("file", b"1\n"), ("other", b"1\n")];
				let folder = sandbox.committed(name, &files);
				fs::write(folder.join("file"), b"staged\n").expect("written");
				sandbox.git(&folder, &["add", "file"]);
				fs::write(folder.join("file"), b"staged\nand more\n").expect("written");
				fs::remove_file(folder.join("other")).expect("removed");
				// what git doesn't track: line ends that it converts, output that a filter strips, a file that
				// can be run, a link, and names in folders that it could take for something else
				fs::create_dir_all(folder.join("deep/-er/ and\ndeeper")).expect("folders");
				fs::write(folder.join("windows.txt"), b"1\r\n2\r\n").expect("written");
				fs::write(folder.join("run.log"), b"output of a run\n").expect("written");
				fs::write(folder.join("deep/script"), b"#!/bin/sh\n").expect("written");
				Sandbox::make_executable(&folder.join("deep/script"));
				fs::write(folder.join("deep/-er/ and\ndeeper/:(top)"), b"\0\xff").expect("written");
				fs::write(folder.join("deep/-er/empty"), b"").expect("written");
				// git takes a file for one that can be run by what its owner may do, and by nobody else
				fs::set_permissions(folder.join("deep/-er/empty"), Permissions::from_mode(0o654))
					.expect("a mode that can be set");
				symlink("../nowhere", folder.join("deep/link")).expect("a link");
				if name == "by git" {
					// git names every file to itself with a sign that means the top folder, which it must not
					// take by the letter
					let push = ["--no-literal-pathspecs", "stash", "push", "--quiet", "--include-untracked"];
					let push = Invocation::git(Effect::Writes, &folder, &push);
					let push = match message {
						"" => push,
						_ => push.option("--message", message),
					};
					assert!(sandbox.run(push).succeeded());
				} else {
					let saved = sandbox.apply(&folder, Sandbox::save(message, true));
					assert!(matches!(saved, Ok(Done::Stashed(_))), "{saved:?}");
				}
				// the commits differ by their time and by the commit they are made on, so what they hold and
				// what they say is compared, with the short name of that commit taken out
				let on = sandbox.text(&folder, &["rev-parse", "--short", "HEAD"]);
				let said = |options: &[&'static str]| sandbox.text(&folder, options).replace(&on, "");
				let left = sandbox.snapshot(&folder);
				(
					(left.index, left.files),
					said(&["stash", "list", "--format=%gs"]),
					sandbox.text(&folder, &["rev-list", "--parents", "-1", "stash@{0}"]).split(' ').count(),
					said(&["log", "-1", "--format=%B", "stash@{0}"]),
					said(&["log", "-1", "--format=%B", "stash@{0}^2"]),
					said(&["log", "-1", "--format=%B", "stash@{0}^3"]),
					sandbox.text(&folder, &["rev-parse", "stash@{0}^{tree}"]),
					sandbox.text(&folder, &["rev-parse", "stash@{0}^2^{tree}"]),
					sandbox.text(&folder, &["rev-parse", "stash@{0}^3^{tree}"]),
					sandbox.text(&folder, &["rev-list", "--count", "stash@{0}^3"]),
				)
			});
			let [by_the_app, by_git] = made;
			assert_eq!(by_the_app, by_git, "{message:?}");
		}
	}

	#[test]
	fn apply_stash_test_ignored_file_under_a_name_in_other_letters_is_not_taken_for_a_tracked_one() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("letters", &[("README", b"1\n")]);
		fs::write(folder.join("local.env"), b"from the stash\n").expect("written");
		sandbox.git(&folder, &["add", "local.env"]);
		sandbox.git(&folder, &["mv", "README", "readme"]);
		sandbox.git(&folder, &["stash", "push", "--quiet"]);
		// on a disk that has one name for both, this file stands where the stash writes, and no tree holds it
		Sandbox::ignoring(&folder, "[Ll]ocal.env\n");
		fs::write(folder.join("Local.env"), b"nowhere else\n").expect("written");
		let start = sandbox.snapshot(&folder);
		let stash = sandbox.newest_stash(&folder);
		let applied = sandbox.apply(&folder, Sandbox::applying(stash));
		assert_eq!(fs::read(folder.join("Local.env")).expect("readable"), b"nowhere else\n", "{applied:?}");
		assert_eq!(sandbox.snapshot(&folder), start, "{applied:?}");
	}

	#[test]
	fn save_stash_test_file_that_the_index_let_go_of_comes_back_as_it_was_through_undo() {
		for untracked in [false, true] {
			let sandbox = Sandbox::new();
			let folder = sandbox.committed("let go", &[("local.env", b"1\n"), ("other", b"1\n")]);
			sandbox.git(&folder, &["rm", "--quiet", "--cached", "local.env"]);
			fs::write(folder.join("local.env"), b"nowhere else\n").expect("written");
			let start = sandbox.snapshot(&folder);
			let saved = sandbox.apply(&folder, Sandbox::save("", untracked));
			assert!(matches!(saved, Ok(Done::Stashed(_))), "{untracked}: {saved:?}");
			assert_eq!(
				sandbox.apply(&folder, Action::Undo(None)),
				Ok(Done::Undone(String::from("Save stash"))),
				"{untracked}"
			);
			assert_eq!(sandbox.snapshot(&folder), start, "{untracked}");
			assert_eq!(sandbox.stashes(&folder), [], "{untracked}");
		}
	}

	#[test]
	fn save_stash_test_repository_of_its_own_inside_does_not_stop_the_save() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_work("around");
		for name in ["nested", "nested empty"] {
			let nested = folder.join(name);
			fs::create_dir(&nested).expect("a folder");
			sandbox.git(&nested, &["init", "--quiet"]);
			if name == "nested" {
				sandbox.commit(&nested, "in", "1\n");
			}
		}
		let start = sandbox.snapshot(&folder);
		let saved = sandbox.apply(&folder, Sandbox::save("", true));
		assert!(matches!(saved, Ok(Done::Stashed(_))), "{saved:?}");
		assert!(!folder.join("new").exists());
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Save stash"))));
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn put_stashes_back_test_program_that_a_file_which_comes_back_names_does_not_run_before_i_allowed_it() {
		let sandbox = Sandbox::new();
		let ran = sandbox.root().join("ran");
		let harmless = "[core]\n\tautocrlf = false\n";
		let folder = sandbox.committed(
			"settings that come back",
			&[(".gitattributes", b"other filter=new\n"), ("shared", harmless.as_bytes()), ("other", b"1\n")],
		);
		let naming = format!("{harmless}[filter \"new\"]\n\tclean = touch '{}'; cat\n", ran.display());
		fs::write(folder.join("shared"), naming).expect("written");
		sandbox.git(&folder, &["config", "include.path", "../shared"]);
		// the save is made while the program is allowed, and the undo comes when it no longer is
		let open = |allowed: &[Allowed]| smol::block_on(Repository::open(&folder, Arc::clone(sandbox.runner()), allowed));
		let Err(GitError::NamesPrograms(allowed)) = open(&[]) else {
			panic!("the settings name no program");
		};
		fs::write(folder.join("other"), b"2\n").expect("written");
		let allowing = open(&[allowed]).expect("a repository");
		let saved = smol::block_on(allowing.apply(Sandbox::save("", false)));
		assert!(matches!(saved, Ok(Done::Stashed(_))), "{saved:?}");
		fs::remove_file(&ran).ok();
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert!(matches!(undone, Err(GitError::NamesPrograms(_))), "{undone:?}");
		assert!(!ran.exists(), "the program ran");
	}

	#[test]
	fn apply_stash_test_file_of_the_repository_under_a_name_in_other_letters_keeps_what_only_the_disk_holds() {
		// an edit that a filter of mine hides from git, and one that git sees
		let cases = [("hidden", "code\noutput of a later run\n"), ("seen", "changed\n")];
		for (case, edited) in cases {
			let sandbox = Sandbox::new();
			sandbox.with_my_config("[filter \"without-output\"]\n\tclean = sed s/output.*/output/\n");
			let folder = sandbox.committed("letters", &[("file", b"1\n")]);
			fs::write(folder.join("readme"), b"from the stash\n").expect("written");
			sandbox.git(&folder, &["add", "readme"]);
			sandbox.git(&folder, &["stash", "push", "--quiet"]);
			// a file of this name in other letters was committed since, and on a disk that has one name for both
			// the stash writes over it
			fs::write(folder.join(".gitattributes"), b"README filter=without-output\n").expect("written");
			sandbox.commit(&folder, "README", "code\noutput\n");
			fs::write(folder.join("README"), edited).expect("written");
			let start = sandbox.snapshot(&folder);
			let stash = sandbox.newest_stash(&folder);
			assert_eq!(
				sandbox.apply(&folder, Sandbox::applying(stash)),
				Err(GitError::UntrackedInTheWay(PathBuf::from("readme"))),
				"{case}"
			);
			assert_eq!(sandbox.snapshot(&folder), start, "{case}");
		}
	}

	#[test]
	fn apply_stash_test_link_of_the_repository_under_a_name_in_other_letters_is_said_to_be_in_the_way() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("link in other letters", &[("file", b"1\n")]);
		fs::write(folder.join("readme"), b"from the stash\n").expect("written");
		sandbox.git(&folder, &["add", "readme"]);
		sandbox.git(&folder, &["stash", "push", "--quiet"]);
		// git stops at a link that stands where it writes, also at one that is as the commit has it
		symlink("file", folder.join("README")).expect("a link");
		sandbox.git(&folder, &["add", "README"]);
		sandbox.git(&folder, &["commit", "--quiet", "--message=a link"]);
		let start = sandbox.snapshot(&folder);
		let stash = sandbox.newest_stash(&folder);
		assert_eq!(
			sandbox.apply(&folder, Sandbox::applying(stash)),
			Err(GitError::UntrackedInTheWay(PathBuf::from("readme")))
		);
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn save_stash_test_program_that_a_cleared_file_names_does_not_run_when_a_lost_file_is_written_again() {
		let sandbox = Sandbox::new();
		let ran = sandbox.root().join("ran");
		let harmless = "[core]\n\tautocrlf = false\n";
		let naming = format!("{harmless}[filter \"new\"]\n\tsmudge = touch '{}'; cat\n", ran.display());
		let folder = sandbox.committed(
			"lost and written again",
			&[(".gitattributes", b"README filter=new\n"), ("shared", naming.as_bytes()), ("README", b"1\n")],
		);
		// the settings read a file in that names no program as it is on disk, and one as the commit has it
		fs::write(folder.join("shared"), harmless).expect("written");
		sandbox.git(&folder, &["config", "include.path", "../shared"]);
		// on a disk that has one name for both, the file goes when its new name is cleared away, and git is asked
		// to write it again
		sandbox.git(&folder, &["mv", "README", "readme"]);
		let saved = sandbox.apply(&folder, Sandbox::save("", false));
		assert!(matches!(saved, Err(GitError::NamesPrograms(_))), "{saved:?}");
		assert!(!ran.exists(), "the program ran");
		// what the save cleared away is in the stash
		assert_eq!(sandbox.stashes(&folder).len(), 1);
	}

	#[test]
	fn put_stashes_back_test_saves_are_still_undone_after_a_deleted_stash_came_back_on_top() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("back on top", &[("file", b"1\n"), ("other", b"1\n")]);
		for name in ["file", "other"] {
			fs::write(folder.join(name), b"mine\n").expect("written");
			assert!(matches!(sandbox.apply(&folder, Sandbox::save(name, false)), Ok(Done::Stashed(_))));
		}
		let oldest = sandbox.stashes(&folder).remove(1).commit;
		assert!(matches!(sandbox.apply(&folder, Action::DeleteStash(oldest)), Ok(Done::Deleted(_))));
		// the first undo puts the deleted stash on top of the one that the second undo takes back
		let undone = [(); 3].map(|()| sandbox.apply(&folder, Action::Undo(None)));
		let done = |title: &str| Ok(Done::Undone(String::from(title)));
		assert_eq!(undone, [done("Delete stash"), done("Save stash"), done("Save stash")]);
		assert_eq!(sandbox.stashes(&folder), []);
		for name in ["file", "other"] {
			assert_eq!(fs::read(folder.join(name)).expect("readable"), b"mine\n");
		}
	}

	#[test]
	fn save_stash_test_stash_is_made_where_git_knows_no_name_for_me_and_carries_my_name_where_it_does() {
		let cases = [
			("[user]\n\tuseConfigOnly = true\n", "git stash <git@stash>"),
			(
				"[user]\n\tname = Somebody\n\temail = somebody@example.invalid\n\tuseConfigOnly = true\n",
				"Somebody <somebody@example.invalid>",
			),
		];
		for (config, made_by) in cases {
			// a git that is told nothing about who i am once the repository is set up, as on a new mac
			let sandbox = Sandbox::with_program(
				"[ -e \"$(dirname \"$0\")/nobody\" ] && unset GIT_AUTHOR_NAME GIT_AUTHOR_EMAIL GIT_COMMITTER_NAME GIT_COMMITTER_EMAIL\nexec git \"$@\"",
			);
			let [folder, by_git] = ["by the app", "by git"].map(|name| sandbox.with_work(name));
			sandbox.with_my_config(config);
			fs::write(sandbox.root().join("nobody"), b"").expect("written");
			let start = sandbox.snapshot(&folder);
			let saved = sandbox.apply(&folder, Sandbox::save("", true));
			assert!(matches!(saved, Ok(Done::Stashed(_))), "{made_by}: {saved:?}");
			// git's own save names the same maker
			sandbox.git(&by_git, &["stash", "push", "--quiet", "--include-untracked"]);
			for commit in ["stash@{0}", "stash@{0}^2", "stash@{0}^3"] {
				let by = ["log", "-1", "--format=%an <%ae>, %cn <%ce>", commit];
				for made in [&folder, &by_git] {
					assert_eq!(sandbox.text(made, &by), format!("{made_by}, {made_by}"), "{commit} in {made:?}");
				}
			}
			assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Save stash"))), "{made_by}");
			assert_eq!(sandbox.snapshot(&folder), start, "{made_by}");
		}
	}

	#[test]
	fn put_stashes_back_test_file_whose_rule_was_put_aside_with_it_comes_back_byte_for_byte() {
		// a rule that is in no commit yet, which git writes after the file that it is for, so the file comes back
		// as git keeps it
		let cases: [(&str, &[u8], &[u8]); 3] = [
			("a filter", b"notes.txt filter=swap\n", b"plain words\n"),
			("line ends", b"*.txt text eol=crlf\n", b"1\r\n2\r\n"),
			("a keyword", b"*.txt ident\n", b"$Id: of mine $\n"),
		];
		for (case, rule, on_disk) in cases {
			let sandbox = Sandbox::new();
			sandbox.with_my_config("[filter \"swap\"]\n\tclean = tr a-y b-z\n\tsmudge = tr b-z a-y\n");
			let folder = sandbox.committed(case, &[("notes.txt", b"code\n")]);
			fs::write(folder.join(".gitattributes"), rule).expect("written");
			fs::write(folder.join("notes.txt"), on_disk).expect("written");
			let start = sandbox.snapshot(&folder);
			let saved = sandbox.apply(&folder, Sandbox::save("", true));
			assert!(matches!(saved, Ok(Done::Stashed(_))), "{case}: {saved:?}");
			let undone = sandbox.apply(&folder, Action::Undo(None));
			assert_eq!(fs::read(folder.join("notes.txt")).expect("readable"), on_disk, "{case}: {undone:?}");
			assert_eq!(undone, Ok(Done::Undone(String::from("Save stash"))), "{case}");
			assert_eq!(sandbox.snapshot(&folder), start, "{case}");
		}
	}

	#[test]
	fn put_stashes_back_test_bytes_come_back_where_git_stops_after_it_wrote_or_keeps_the_stash_listed() {
		// a git that brings the stash back and then fails to delete it, and one that says no after it wrote the
		// files
		let cases = [("not deleted", "*' stash drop '*) exit 1"), ("stopped", "*' stash apply '*) git \"$@\"; exit 1")];
		for (case, failing) in cases {
			let sandbox = Sandbox::with_program(&format!("case \" $* \" in {failing};; esac\nexec git \"$@\""));
			let (folder, _) = sandbox.with_a_file_that_git_reads_differently("a filter");
			// a change that git sees, with output that a filter of mine keeps out of the stash
			let on_disk = b"CODE\noutput of a run\n";
			fs::write(folder.join("file"), on_disk).expect("written");
			let saved = sandbox.apply(&folder, Sandbox::save("", false));
			assert!(matches!(saved, Ok(Done::Stashed(_))), "{case}: {saved:?}");
			let undone = sandbox.apply(&folder, Action::Undo(None));
			assert!(matches!(undone, Err(GitError::Refused(_))), "{case}: {undone:?}");
			// the stash holds the file as git keeps it, so the bytes that only the app kept are not left behind
			assert_eq!(fs::read(folder.join("file")).expect("readable"), on_disk, "{case}: {undone:?}");
			assert_eq!(sandbox.stashes(&folder).len(), 1, "{case}");
		}
	}

	#[test]
	fn put_stashes_back_test_copy_that_does_not_hold_the_bytes_the_entry_names_is_not_written() {
		// as a copy looks whose bytes never reached the disk before the power went, and one that is gone
		for case in ["emptied", "gone"] {
			let sandbox = Sandbox::new();
			let files: [(&str, &[u8]); 2] = [(".gitattributes", b"file text=auto\n"), ("file", b"1\n")];
			let folder = sandbox.committed(case, &files);
			// git keeps these line ends as plain ones, so the file as it was on disk is in the copy alone
			let on_disk = b"mine\r\nand more\r\n";
			fs::write(folder.join("file"), on_disk).expect("written");
			let Ok(Done::Stashed(number)) = sandbox.apply(&folder, Sandbox::save("", false)) else {
				panic!("{case}: the change is put aside")
			};
			let copy = folder.join(format!(".git/gooey/undo/{number:020}.copies/0"));
			assert_eq!(fs::read(&copy).expect("a copy"), on_disk, "{case}");
			match case {
				"emptied" => fs::write(&copy, b"").expect("written"),
				_ => fs::remove_file(&copy).expect("removed"),
			}
			let start = sandbox.snapshot(&folder);
			let undone = sandbox.apply(&folder, Action::Undo(None));
			assert_eq!(sandbox.snapshot(&folder), start, "{case}: {undone:?}");
			assert_eq!(undone, Err(GitError::UndoStale(String::from("Save stash"))), "{case}");
			// the stash is the one place left that holds the work
			assert_eq!(sandbox.stashes(&folder).len(), 1, "{case}");
		}
	}

	#[test]
	fn put_stashes_back_test_rules_under_a_name_in_other_letters_cost_no_bytes_and_no_stash() {
		// this disk gives git a file committed as `.GitAttributes` when it opens `.gitattributes`, and the
		// rules change together with the file that follows them, in both directions
		let mut lost = Vec::new();
		let cases: [(&str, &[u8], &str, &[u8]); 4] = [
			("\n", b"one\n", "+page text eol=crlf\n", b"ONE\r\n"),
			("\n", b"one\n", "+page working-tree-encoding=UTF-16LE\n", b"A\0\n\0"),
			("+page text eol=crlf\n", b"one\r\n", "\n", b"ONE\n"),
			("+page working-tree-encoding=UTF-16LE\n", b"a\0\n\0", "\n", b"A\n"),
		];
		for (committed, as_committed, rules, on_disk) in cases {
			let sandbox = Sandbox::new();
			let files = [(".GitAttributes", committed.as_bytes()), ("+page", as_committed)];
			let folder = sandbox.committed("rules in other letters", &files);
			fs::write(folder.join(".GitAttributes"), rules).expect("written");
			fs::write(folder.join("+page"), on_disk).expect("written");
			let start = sandbox.snapshot(&folder);
			let saved = sandbox.apply(&folder, Sandbox::save("", false));
			assert!(matches!(saved, Ok(Done::Stashed(_))), "{saved:?}");
			let undone = sandbox.apply(&folder, Action::Undo(None));
			// an undo that says so brought every byte back, and one that could not left the stash in the list
			let kept = match undone {
				Ok(_) => sandbox.snapshot(&folder) == start,
				Err(_) => sandbox.stashes(&folder).len() == 1,
			};
			if !kept {
				let back = fs::read(folder.join("+page")).expect("readable");
				lost.push((committed, rules, back.escape_ascii().to_string(), undone));
			}
		}
		assert_eq!(lost, [], "committed rules, rules, what came back, the undo");
	}

	#[test]
	fn put_stashes_back_test_merge_that_was_started_since_still_waits_for_its_commit() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("merge since", &[("file", b"1\n")]);
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "topic"]);
		sandbox.commit(&folder, "theirs", "1\n");
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		fs::write(folder.join("file"), b"staged\n").expect("written");
		sandbox.git(&folder, &["add", "file"]);
		assert!(matches!(sandbox.apply(&folder, Sandbox::save("", false)), Ok(Done::Stashed(_))));
		sandbox.git(&folder, &["merge", "--quiet", "--no-ff", "--no-commit", "topic"]);
		let merged = sandbox.text(&folder, &["rev-parse", "topic"]);
		let undone = sandbox.apply(&folder, Action::Undo(None));
		let waiting = Invocation::git(Effect::Reads, &folder, &["rev-parse", "--verify", "--quiet", "MERGE_HEAD"]);
		let waiting = sandbox.run(waiting).output;
		assert_eq!(String::from_utf8_lossy(&waiting).trim_end(), merged, "{undone:?}");
	}

	#[test]
	fn put_stashes_back_test_submodule_that_the_save_left_alone_makes_no_undo_stale() {
		let sandbox = Sandbox::new();
		sandbox.committed("inner", &[("file", b"1\n")]);
		let folder = sandbox.committed("outer", &[("file", b"1\n"), ("beside", b"1\n")]);
		sandbox.git(&folder, &["config", "--global", "protocol.file.allow", "always"]);
		sandbox.git(&folder, &["submodule", "--quiet", "add", "../inner", "inner"]);
		sandbox.git(&folder, &["commit", "--quiet", "--message=a submodule"]);
		sandbox.commit(&folder.join("inner"), "file", "2\n");
		sandbox.git(&folder, &["add", "inner"]);
		fs::write(folder.join("file"), b"mine\n").expect("written");
		let mut start = sandbox.snapshot(&folder);
		assert!(matches!(sandbox.apply(&folder, Sandbox::save("", false)), Ok(Done::Stashed(_))));
		// an edit of a file that the stash doesn't hold
		fs::write(folder.join("beside"), b"later\n").expect("written");
		let edited = sandbox.snapshot(&folder).files.remove(Path::new("beside"));
		start.files.insert(PathBuf::from("beside"), edited.expect("a file"));
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Save stash"))));
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn put_stashes_back_test_edit_on_top_of_a_staged_one_outside_a_sparse_checkout_is_back_on_disk() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("sparse");
		for name in ["in", "out"] {
			fs::create_dir(folder.join(name)).expect("a folder");
			fs::write(folder.join(name).join("file"), b"1\n").expect("written");
		}
		sandbox.commit(&folder, "top", "1\n");
		sandbox.git(&folder, &["sparse-checkout", "set", "in"]);
		// a file outside of what is checked out, which is on disk because i work on it all the same
		fs::create_dir_all(folder.join("out")).expect("a folder");
		fs::write(folder.join("out/file"), b"staged\n").expect("written");
		sandbox.git(&folder, &["add", "--sparse", "out/file"]);
		fs::write(folder.join("out/file"), b"staged\nand more\n").expect("written");
		let start = sandbox.snapshot(&folder);
		let saved = sandbox.apply(&folder, Sandbox::save("", false));
		assert!(matches!(saved, Ok(Done::Stashed(_))), "{saved:?}");
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(sandbox.snapshot(&folder), start, "{undone:?}, stashes left: {:?}", sandbox.stashes(&folder));
	}

	#[test]
	fn apply_stash_test_ignored_file_that_shares_its_bytes_with_a_file_of_the_repository_is_not_taken_for_it() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("shared bytes", &[("file", b"1\n")]);
		fs::write(folder.join("local.env"), b"from the stash\n").expect("written");
		sandbox.git(&folder, &["add", "local.env"]);
		sandbox.git(&folder, &["stash", "push", "--quiet"]);
		Sandbox::ignoring(&folder, "local.env\n");
		// a hard link is a file of its own to git, and to me, although the disk has one file for both names
		fs::hard_link(folder.join("file"), folder.join("local.env")).expect("a second name");
		let start = sandbox.snapshot(&folder);
		let stash = sandbox.newest_stash(&folder);
		let applied = sandbox.apply(&folder, Sandbox::applying(stash));
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(sandbox.snapshot(&folder), start, "applied {applied:?}, undone {undone:?}");
		assert!(
			matches!(&applied, Ok(Done::WroteOver { files, .. }) if files == &[PathBuf::from("local.env")]),
			"{applied:?}"
		);
	}

	#[test]
	fn put_stashes_back_test_edit_that_lands_right_before_the_stash_comes_back_leaves_no_half_stash() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_work("edited meanwhile");
		fs::write(folder.join("added"), b"staged as new\n").expect("written");
		sandbox.git(&folder, &["add", "added"]);
		let saved = sandbox.apply(&folder, Sandbox::save("", false));
		assert!(matches!(saved, Ok(Done::Stashed(_))), "{saved:?}");
		let mut left = sandbox.snapshot(&folder);
		// git calls this hook when the undo keeps the stash that it is about to bring back, after it looked at
		// the files, and that is when an editor saves one of them
		Sandbox::with_hook(
			&folder,
			"reference-transaction",
			"if [ \"$1\" = committed ] && grep -q refs/gooey/undo; then echo late > other; fi",
		);
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert!(matches!(undone, Err(GitError::Refused(_))), "{undone:?}");
		// git wrote none of the files, so the app writes none of them either
		left.files.insert(PathBuf::from("other"), b"late\n mode 100644".to_vec());
		assert_eq!(sandbox.snapshot(&folder), left, "{undone:?}");
		assert_eq!(sandbox.stashes(&folder).len(), 1, "{undone:?}");
	}
	impl Sandbox {
		/// everything that an undo of a stash action must bring back: commits, branches, the index, the files, the
		/// list of stashes, and what git keeps of a merge, a pick or a revert that waits
		fn everything(&self, folder: &Path) -> (Snapshot, String, Vec<Stash>, Vec<Option<Vec<u8>>>) {
			let names = ["for-each-ref", "refs/heads", "refs/tags"];
			let waits = [&State::PICKS[..], &State::WAITING].concat();
			let waits = waits.into_iter().map(|name| fs::read(folder.join(".git").join(name)).ok());
			(self.snapshot(folder), self.text(folder, &names), self.stashes(folder), waits.collect())
		}

		/// a repository where a stash fits in part: one file was changed since, others come back clean, and one
		/// of them git didn't track
		fn with_a_stash_that_does_not_fit(&self, name: &str) -> (PathBuf, String) {
			let files: [(&str, &[u8]); 4] = [("file", b"1\n"), ("other", b"1\n"), ("gone", b"1\n2\n3\n"), ("mine", b"1\n")];
			let folder = self.committed(name, &files);
			fs::write(folder.join("file"), b"put aside\n").expect("written");
			fs::write(folder.join("other"), b"put aside\n").expect("written");
			fs::write(folder.join("gone"), b"1\n2\nput aside\n").expect("written");
			fs::write(folder.join("added"), b"staged as new\n").expect("written");
			self.git(&folder, &["add", "added", "other"]);
			fs::create_dir(folder.join("deep")).expect("a folder");
			fs::write(folder.join("deep/new"), b"not known to git\r\n").expect("written");
			let saved = self.apply(&folder, Self::save("half an idea", true));
			assert!(matches!(saved, Ok(Done::Stashed(_))), "{saved:?}");
			fs::remove_file(folder.join("gone")).expect("removed");
			self.commit(&folder, "file", "committed since\n");
			// staged work of mine, with more on top of it, that the stash doesn't touch
			fs::write(folder.join("mine"), b"staged\n").expect("written");
			self.git(&folder, &["add", "mine"]);
			fs::write(folder.join("mine"), b"staged\nand more\n").expect("written");
			let stash = self.newest_stash(&folder);
			(folder, stash)
		}
	}

	#[test]
	fn apply_stash_test_conflict_stays_as_git_leaves_it_and_undo_brings_back_everything() {
		for (staged, delete) in [(false, false), (false, true)] {
			let sandbox = Sandbox::new();
			let (folder, stash) = sandbox.with_a_stash_that_does_not_fit("conflict");
			let start = sandbox.everything(&folder);
			let action = Action::ApplyStash { stash: stash.clone(), staged, delete };
			let applied = sandbox.apply(&folder, action);
			assert!(matches!(applied, Ok(Done::AppliedWithConflicts { .. })), "{delete}: {applied:?}");
			let conflicts = sandbox.text(&folder, &["diff", "--name-only", "--diff-filter=U"]);
			assert_eq!(conflicts, "file\ngone", "{delete}");
			let marked = fs::read_to_string(folder.join("file")).expect("readable");
			assert!(marked.contains("<<<<<<<") && marked.contains("put aside"));
			assert!(folder.join("deep/new").exists());
			// git keeps a stash that did not fit, also where it was to be deleted
			assert_eq!(sandbox.newest_stash(&folder), stash);
			assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Apply stash"))), "{delete}");
			assert_eq!(sandbox.everything(&folder), start, "{delete}");
			assert!(!folder.join("deep").exists(), "an empty folder is left");
		}
	}

	#[test]
	fn apply_stash_test_conflict_names_the_file_that_git_did_not_restore() {
		let sandbox = Sandbox::new();
		let (folder, stash) = sandbox.with_a_stash_that_does_not_fit("left in the stash");
		// something else stands where the stash has a file that git didn't track
		fs::create_dir_all(folder.join("deep")).expect("a folder");
		fs::write(folder.join("deep/new"), b"mine\n").expect("written");
		let start = sandbox.everything(&folder);
		let applied = sandbox.apply(&folder, Sandbox::applying(stash.clone()));
		let Ok(Done::AppliedWithConflicts { left, .. }) = &applied else { panic!("a conflict: {applied:?}") };
		assert_eq!(left, &[PathBuf::from("deep/new")]);
		let words = applied.map(|done| done.to_string()).unwrap_or_default();
		for said in [
			"some changes conflict",
			"the stash stays in the list. Git didn't restore \u{201c}deep/new\u{201d} because something's already there",
		] {
			assert!(words.contains(said), "{words}");
		}
		let conflicts = sandbox.text(&folder, &["diff", "--name-only", "--diff-filter=U"]);
		assert_eq!(conflicts, "file\ngone");
		assert_eq!(fs::read(folder.join("deep/new")).expect("readable"), b"mine\n");
		assert_eq!(sandbox.newest_stash(&folder), stash);
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Apply stash"))));
		assert_eq!(sandbox.everything(&folder), start);
	}

	#[test]
	fn apply_stash_test_conflict_does_not_say_that_only_the_stash_has_a_file_that_is_there_to_the_byte() {
		let sandbox = Sandbox::new();
		let (folder, stash) = sandbox.with_a_stash_that_does_not_fit("there already");
		// as after the stash was applied once before
		fs::create_dir_all(folder.join("deep")).expect("a folder");
		fs::write(folder.join("deep/new"), b"not known to git\r\n").expect("written");
		let applied = sandbox.apply(&folder, Sandbox::applying(stash));
		let said = match &applied {
			Ok(done @ Done::AppliedWithConflicts { .. }) => done.to_string(),
			other => panic!("a conflict: {other:?}"),
		};
		// all of it, because any more words about this file would be untrue
		assert_eq!(
			said,
			"Applied, but some changes conflict. The files in conflict have both versions, and the stash stays in the list. Git didn't restore \u{201c}deep/new\u{201d} because something's already there"
		);
	}

	#[test]
	fn apply_stash_test_conflict_does_not_say_that_something_is_there_where_nothing_is() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("gave up", &[("file", b"1\n")]);
		fs::create_dir(folder.join("kept")).expect("a folder");
		for name in ["file", "a", "kept/free"] {
			fs::write(folder.join(name), b"put aside\n").expect("written");
		}
		let saved = sandbox.apply(&folder, Sandbox::save("both", true));
		assert!(matches!(saved, Ok(Done::Stashed(_))), "{saved:?}");
		let stash = sandbox.newest_stash(&folder);
		sandbox.commit(&folder, "file", "since\n");
		// git leaves this one alone, and it writes every other one that it can, so the second is one that it can't
		// write, into a folder that nothing may be made in
		fs::write(folder.join("a"), b"mine\n").expect("written");
		fs::create_dir_all(folder.join("kept")).expect("a folder");
		fs::set_permissions(folder.join("kept"), Permissions::from_mode(0o555)).expect("set");
		let applied = sandbox.apply(&folder, Sandbox::applying(stash));
		let said = match &applied {
			Ok(done @ Done::AppliedWithConflicts { .. }) => done.to_string(),
			other => panic!("a conflict: {other:?}"),
		};
		assert!(!folder.join("kept/free").exists());
		assert!(said.contains("\u{201c}kept/free\u{201d}"), "{said}");
		let claimed = "\u{201c}kept/free\u{201d} because something's already there";
		assert!(!said.contains(claimed), "{said}");
		assert!(
			said.ends_with(
				"Git didn't restore \u{201c}a\u{201d} because something's already there. Git also skipped \u{201c}kept/free\u{201d}"
			),
			"{said}"
		);
	}

	#[test]
	fn apply_stash_test_conflict_does_not_hide_that_an_ignored_file_was_written_over() {
		for delete in [false, true] {
			let sandbox = Sandbox::new();
			let folder = sandbox.committed("both", &[("file", b"1\n")]);
			fs::write(folder.join("file"), b"put aside\n").expect("written");
			fs::write(folder.join("local.env"), b"from the stash\n").expect("written");
			sandbox.git(&folder, &["add", "local.env"]);
			sandbox.git(&folder, &["stash", "push", "--quiet"]);
			sandbox.commit(&folder, "file", "committed since\n");
			Sandbox::ignoring(&folder, "local.env\n");
			fs::write(folder.join("local.env"), b"nowhere else\n").expect("written");
			let start = sandbox.everything(&folder);
			let action = Action::ApplyStash { stash: sandbox.newest_stash(&folder), staged: false, delete };
			let applied = sandbox.apply(&folder, action).expect("applied");
			assert_eq!(fs::read(folder.join("local.env")).expect("readable"), b"from the stash\n");
			let words = applied.to_string();
			for said in ["some changes conflict", "Git overwrote \u{201c}local.env\u{201d}"] {
				assert!(words.contains(said), "{delete}: {words}");
			}
			assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Apply stash"))));
			assert_eq!(sandbox.everything(&folder), start, "{delete}");
		}
	}

	#[test]
	fn apply_stash_test_conflict_that_waits_already_is_refused_by_git_and_changes_nothing() {
		let sandbox = Sandbox::new();
		let (folder, stash) = sandbox.with_a_stash_that_does_not_fit("already");
		let applied = sandbox.apply(&folder, Sandbox::applying(stash.clone()));
		assert!(matches!(applied, Ok(Done::AppliedWithConflicts { .. })));
		let start = sandbox.everything(&folder);
		let again = sandbox.apply(&folder, Sandbox::applying(stash));
		assert!(matches!(again, Err(GitError::Refused(_))), "{again:?}");
		assert_eq!(sandbox.everything(&folder), start);
	}

	#[test]
	fn take_stash_out_test_conflict_that_i_worked_on_is_not_written_over_and_blocks_no_older_undo() {
		for since in ["edited", "solved", "marked as solved", "brought file edited", "other staged", "became a folder"] {
			let sandbox = Sandbox::new();
			let folder = sandbox.committed("worked on", &[("file", b"1\n"), ("other", b"1\n")]);
			fs::write(folder.join("file"), b"put aside\n").expect("written");
			fs::write(folder.join("new"), b"not known to git\n").expect("written");
			assert!(matches!(sandbox.apply(&folder, Sandbox::save("", true)), Ok(Done::Stashed(_))));
			let stash = sandbox.newest_stash(&folder);
			fs::write(folder.join("file"), b"committed since\n").expect("written");
			assert_eq!(sandbox.apply(&folder, Action::Stage(vec![PathBuf::from("file")])), Ok(Done::Quietly));
			assert!(matches!(
				sandbox.apply(&folder, Action::Commit(String::from("since"), SignOff::No, Hooks::Run)),
				Ok(Done::Committed(_))
			));
			let applied = sandbox.apply(&folder, Sandbox::applying(stash));
			assert!(matches!(applied, Ok(Done::AppliedWithConflicts { .. })), "{applied:?}");
			match since {
				"edited" => fs::write(folder.join("file"), b"both\n").expect("written"),
				"solved" => {
					fs::write(folder.join("file"), b"both\n").expect("written");
					sandbox.git(&folder, &["add", "file"]);
				}
				"marked as solved" => drop(sandbox.git(&folder, &["add", "file"])),
				"became a folder" => {
					fs::remove_file(folder.join("file")).expect("removed");
					fs::create_dir(folder.join("file")).expect("a folder");
					fs::write(folder.join("file/in"), b"mine by now\n").expect("written");
				}
				"brought file edited" => {
					fs::write(folder.join("new"), b"mine by now\n").expect("written");
				}
				_ => {
					fs::write(folder.join("other"), b"staged since\n").expect("written");
					sandbox.git(&folder, &["add", "other"]);
				}
			}
			let left = sandbox.everything(&folder);
			assert_eq!(
				sandbox.apply(&folder, Action::Undo(None)),
				Err(GitError::UndoStale(String::from("Apply stash"))),
				"{since}"
			);
			assert_eq!(sandbox.everything(&folder), left, "{since}");
			// and once i have ended the conflict, the commit before it can be taken back like before
			sandbox.git(&folder, &["reset", "--quiet"]);
			let undone = sandbox.apply(&folder, Action::Undo(None));
			assert!(matches!(undone, Ok(Done::Undone(_))), "{since}: {undone:?}");
		}
	}

	#[test]
	fn apply_stash_test_stash_is_deleted_where_it_fits_and_undo_lists_it_again() {
		for (staged, delete) in [(false, false), (false, true), (true, false), (true, true)] {
			let sandbox = Sandbox::new();
			let folder = sandbox.with_work("fits");
			fs::write(folder.join("added"), b"staged as new\n").expect("written");
			sandbox.git(&folder, &["add", "added"]);
			let work = sandbox.snapshot(&folder);
			let saved = sandbox.apply(&folder, Sandbox::save("half an idea", true));
			assert!(matches!(saved, Ok(Done::Stashed(_))), "{saved:?}");
			let start = sandbox.everything(&folder);
			let action = Action::ApplyStash { stash: sandbox.newest_stash(&folder), staged, delete };
			let applied = sandbox.apply(&folder, action);
			assert!(matches!(applied, Ok(Done::Applied(_))), "{applied:?}");
			let now = sandbox.snapshot(&folder);
			assert_eq!(now.files, work.files, "{staged} {delete}");
			assert_eq!(now.index == work.index, staged, "{staged} {delete}");
			assert_eq!(sandbox.stashes(&folder).is_empty(), delete);
			// a stash that left the list is held by nothing but the app
			let expire = ["reflog", "expire", "--expire=now", "refs/heads/main", "HEAD"];
			sandbox.git(&folder, &expire);
			sandbox.git(&folder, &["gc", "--quiet", "--prune=now"]);
			let undone = sandbox.apply(&folder, Action::Undo(None));
			assert_eq!(undone, Ok(Done::Undone(String::from("Apply stash"))));
			let back = sandbox.everything(&folder);
			assert_eq!((&back.0, &back.1, &back.3), (&start.0, &start.1, &start.3));
			assert_eq!(back.2.len(), 1);
			assert_eq!(back.2[0].commit, start.2[0].commit);
			assert_eq!(back.2[0].message, start.2[0].message);
		}
	}

	#[test]
	fn take_stash_out_test_half_a_stash_that_git_brought_back_before_it_stopped_goes_again() {
		// a file that stands where the stash has one that git didn't track, not tracked either or committed since,
		// a file where such a one needs a folder, and a folder in the place of such a one
		for (case, name) in [
			("not tracked", "deep/new"),
			("committed since", "deep/new"),
			("needs a folder", "deep"),
			("a folder of mine", "deep/new/in"),
		] {
			let sandbox = Sandbox::new();
			let folder = sandbox.committed("half", &[("file", b"1\n")]);
			fs::write(folder.join("file"), b"put aside\n").expect("written");
			fs::create_dir(folder.join("deep")).expect("a folder");
			fs::write(folder.join("deep/new"), b"not known to git\n").expect("written");
			fs::write(folder.join("deep/beside"), b"not known to git\n").expect("written");
			let saved = sandbox.apply(&folder, Sandbox::save("", true));
			assert!(matches!(saved, Ok(Done::Stashed(_))), "{saved:?}");
			if let Some(above) = folder.join(name).parent() {
				fs::create_dir_all(above).expect("a folder");
			}
			fs::write(folder.join(name), b"mine now\n").expect("written");
			if case != "not tracked" && case != "a folder of mine" {
				sandbox.git(&folder, &["add", "--all"]);
				sandbox.git(&folder, &["commit", "--quiet", "--message=since"]);
			}
			let start = sandbox.everything(&folder);
			let action = Action::ApplyStash { stash: sandbox.newest_stash(&folder), staged: false, delete: true };
			let applied = sandbox.apply(&folder, action);
			assert!(matches!(applied, Err(GitError::Refused(_))), "{case}: {applied:?}");
			assert_eq!(fs::read(folder.join("file")).expect("readable"), b"put aside\n");
			assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Apply stash"))), "{case}");
			assert_eq!(sandbox.everything(&folder), start, "{case}");
		}
	}

	#[test]
	fn take_stash_out_test_file_that_the_stash_brought_and_that_i_edited_since_stays() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_work("edited since");
		let saved = sandbox.apply(&folder, Sandbox::save("", true));
		assert!(matches!(saved, Ok(Done::Stashed(_))), "{saved:?}");
		let applied = sandbox.apply(&folder, Sandbox::applying(sandbox.newest_stash(&folder)));
		assert!(matches!(applied, Ok(Done::Applied(_))), "{applied:?}");
		fs::write(folder.join("new"), b"nowhere else\n").expect("written");
		let left = sandbox.everything(&folder);
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Err(GitError::UndoStale(String::from("Apply stash"))));
		assert_eq!(sandbox.everything(&folder), left);
	}

	#[test]
	fn counting_test_brought_file_that_became_a_folder_or_is_behind_a_link_blocks_no_older_undo() {
		for since in ["a folder", "behind a link"] {
			let sandbox = Sandbox::new();
			let folder = sandbox.committed("became", &[("file", b"1\n")]);
			fs::write(folder.join("file"), b"put aside\n").expect("written");
			fs::create_dir(folder.join("deep")).expect("a folder");
			fs::write(folder.join("deep/new"), b"not known to git\n").expect("written");
			let work = sandbox.everything(&folder);
			let saved = sandbox.apply(&folder, Sandbox::save("", true));
			assert!(matches!(saved, Ok(Done::Stashed(_))), "{saved:?}");
			let start = sandbox.everything(&folder);
			let applied = sandbox.apply(&folder, Sandbox::applying(sandbox.newest_stash(&folder)));
			assert!(matches!(applied, Ok(Done::Applied(_))), "{applied:?}");
			let mine = if since == "a folder" {
				fs::remove_file(folder.join("deep/new")).expect("removed");
				fs::create_dir(folder.join("deep/new")).expect("a folder");
				fs::write(folder.join("deep/new/in"), b"mine\n").expect("written");
				"deep/new/in"
			} else {
				fs::rename(folder.join("deep"), folder.join("moved")).expect("moved");
				symlink("moved", folder.join("deep")).expect("a link");
				"moved/new"
			};
			let held = fs::read(folder.join(mine)).expect("readable");
			assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Apply stash"))), "{since}");
			// what i made there is mine and stays, while everything that the stash brought is out again
			assert_eq!(fs::read(folder.join(mine)).expect("readable"), held);
			assert_eq!(folder.join("deep").is_symlink(), since != "a folder");
			if since != "a folder" {
				fs::remove_file(folder.join("deep")).expect("removed");
				fs::remove_dir_all(folder.join("moved")).expect("removed");
			} else {
				fs::remove_dir_all(folder.join("deep")).expect("removed");
			}
			assert_eq!(sandbox.everything(&folder), start, "{since}");
			assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Save stash"))), "{since}");
			assert_eq!(sandbox.everything(&folder), work, "{since}");
		}
	}

	#[test]
	fn counting_test_submodule_in_conflict_is_back_after_the_undo() {
		let sandbox = Sandbox::new();
		sandbox.with_my_config("[protocol \"file\"]\n\tallow = always\n");
		sandbox.committed("inner", &[("inside", b"1\n")]);
		let folder = sandbox.committed("outer", &[("file", b"1\n")]);
		let add = ["submodule", "--quiet", "add", "../inner", "sub"];
		sandbox.git(&folder, &add);
		sandbox.git(&folder, &["commit", "--quiet", "--message=submodule"]);
		let inner = folder.join("sub");
		sandbox.git(&inner, &["checkout", "--quiet", "-b", "aside"]);
		sandbox.commit(&inner, "inside", "put aside\n");
		sandbox.git(&folder, &["add", "sub"]);
		fs::write(folder.join("file"), b"put aside\n").expect("written");
		sandbox.git(&folder, &["stash", "push", "--quiet"]);
		sandbox.git(&inner, &["checkout", "--quiet", "-b", "since", "HEAD~1"]);
		sandbox.commit(&inner, "inside", "since\n");
		sandbox.git(&folder, &["commit", "--quiet", "--all", "--message=since"]);
		let start = sandbox.everything(&folder);
		let applied = sandbox.apply(&folder, Sandbox::applying(sandbox.newest_stash(&folder)));
		assert!(matches!(applied, Ok(Done::AppliedWithConflicts { .. })), "{applied:?}");
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Apply stash"))));
		assert_eq!(sandbox.everything(&folder), start);
	}

	#[test]
	fn take_stash_out_test_stash_that_a_terminal_deleted_after_the_apply_is_not_listed_again() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_work("deleted since");
		let saved = sandbox.apply(&folder, Sandbox::save("", true));
		assert!(matches!(saved, Ok(Done::Stashed(_))), "{saved:?}");
		let start = sandbox.snapshot(&folder);
		let applied = sandbox.apply(&folder, Sandbox::applying(sandbox.newest_stash(&folder)));
		assert!(matches!(applied, Ok(Done::Applied(_))), "{applied:?}");
		sandbox.git(&folder, &["stash", "drop", "--quiet"]);
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Apply stash"))));
		assert_eq!(sandbox.snapshot(&folder), start);
		assert_eq!(sandbox.stashes(&folder), []);
	}

	#[test]
	fn bring_back_test_save_that_git_stopped_halfway_is_undone_byte_for_byte() {
		let mut lost = Vec::new();
		for case in ["not removed", "not written", "left behind", "a submodule", "index locked"] {
			let sandbox = Sandbox::new();
			sandbox.committed("inner", &[("file", b"1\n")]);
			let folder = sandbox.committed("halfway", &[(".gitattributes", b"*.txt text=auto\n"), ("file.txt", b"1\n")]);
			if case == "a submodule" {
				sandbox.with_my_config("[protocol \"file\"]\n\tallow = always\n");
				sandbox.git(&folder, &["submodule", "--quiet", "add", "../inner", "inner"]);
			}
			fs::create_dir(folder.join("locked")).expect("a folder");
			sandbox.commit(&folder, "locked/in", "1\n");
			sandbox.commit(&folder, "staged gone", "1\n");
			sandbox.commit(&folder, "a", "1\n");
			// changes that git may clear away before it stops, staged in part, with line ends that it doesn't keep
			fs::write(folder.join("a"), b"staged\n").expect("written");
			sandbox.git(&folder, &["add", "a"]);
			sandbox.git(&folder, &["rm", "--quiet", "staged gone"]);
			fs::write(folder.join("a"), b"staged\nand more\n").expect("written");
			fs::write(folder.join("file.txt"), b"1\r\n2\r\n").expect("written");
			fs::write(folder.join("new.txt"), b"new\r\n").expect("written");
			match case {
				"not written" => fs::write(folder.join("locked/in"), b"changed\n").expect("written"),
				"left behind" => {
					fs::write(folder.join("locked/new"), b"staged as new\n").expect("written");
					sandbox.git(&folder, &["add", "locked/new"]);
				}
				"index locked" => Sandbox::with_hook(
					&folder,
					"reference-transaction",
					"if [ \"$1\" = committed ] && grep -q refs/stash; then : > .git/index.lock; fi",
				),
				_ => fs::write(folder.join("locked/other"), b"nowhere else\n").expect("written"),
			}
			let start = sandbox.everything(&folder);
			let locked = |mode| {
				fs::set_permissions(folder.join("locked"), Permissions::from_mode(mode)).expect("a mode that can be set");
			};
			if case != "index locked" {
				locked(0o555);
			}
			let saved = sandbox.apply(&folder, Sandbox::save("", true));
			locked(0o755);
			fs::remove_file(folder.join(".git/hooks/reference-transaction")).ok();
			fs::remove_file(folder.join(".git/index.lock")).ok();
			let undone = sandbox.apply(&folder, Action::Undo(None));
			if sandbox.everything(&folder) != start || !matches!(undone, Ok(Done::Undone(_))) {
				lost.push(format!("{case}: saved {saved:?}, undone {undone:?}"));
			}
		}
		assert_eq!(lost, Vec::<String>::new());
	}

	#[test]
	fn bring_back_test_edit_since_a_save_that_git_stopped_halfway_is_not_written_over() {
		for edited in ["file", "locked/in", "new"] {
			let sandbox = Sandbox::new();
			let folder = sandbox.with_work("halfway");
			Sandbox::with_a_folder_that_can_not_be_cleared(&folder);
			let saved = sandbox.apply(&folder, Sandbox::save("", true));
			assert!(matches!(saved, Err(GitError::Refused(_))), "{saved:?}");
			Sandbox::unlock(&folder);
			fs::write(folder.join(edited), b"since\n").expect("written");
			let left = sandbox.everything(&folder);
			let undone = sandbox.apply(&folder, Action::Undo(None));
			assert!(undone.is_err(), "{edited}: {undone:?}");
			assert_eq!(sandbox.everything(&folder), left, "{edited}: {undone:?}");
		}
	}

	#[test]
	fn wait_again_test_everything_that_git_keeps_of_what_waits_is_back_after_the_undo() {
		for case in ["a merge", "the last of two picks", "a revert"] {
			let sandbox = Sandbox::new();
			let folder = sandbox.with_other_branch("waiting");
			sandbox.git(&folder, &["checkout", "--quiet", "other"]);
			sandbox.commit(&folder, "beside", "1\n");
			sandbox.git(&folder, &["checkout", "--quiet", "main"]);
			match case {
				"a merge" => {
					let merge = ["merge", "--quiet", "--no-ff", "--no-commit", "other"];
					sandbox.git(&folder, &merge);
				}
				"a revert" => drop(sandbox.git(&folder, &["revert", "--no-commit", "HEAD"])),
				_ => {
					// the second one stops in a conflict, which is solved and staged
					sandbox.commit(&folder, "beside", "mine\n");
					let pick = ["cherry-pick", "other~1", "other"];
					let pick = Invocation::git(Effect::Writes, &folder, &pick);
					assert!(!sandbox.run(pick).succeeded());
					fs::write(folder.join("beside"), b"solved\n").expect("written");
					sandbox.git(&folder, &["add", "beside"]);
				}
			}
			fs::write(folder.join("new"), b"not known to git\n").expect("written");
			let start = sandbox.everything(&folder);
			assert!(start.3.iter().any(Option::is_some), "{case}: nothing waits");
			let saved = sandbox.apply(&folder, Sandbox::save("", true));
			assert!(matches!(saved, Ok(Done::Stashed(_))), "{case}: {saved:?}");
			assert_ne!(sandbox.everything(&folder).3, start.3, "{case}");
			assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Save stash"))), "{case}");
			assert_eq!(sandbox.everything(&folder), start, "{case}");
		}
	}

	#[test]
	fn wait_again_test_merge_does_not_wait_on_another_commit_or_in_the_place_of_another_one() {
		for since in ["a commit", "another merge"] {
			let sandbox = Sandbox::new();
			let folder = sandbox.with_other_branch("since");
			let merge = ["merge", "--quiet", "--no-ff", "--no-commit", "other"];
			sandbox.git(&folder, &["branch", "third"]);
			sandbox.git(&folder, &merge);
			let saved = sandbox.apply(&folder, Sandbox::save("", false));
			assert!(matches!(saved, Ok(Done::Stashed(_))), "{saved:?}");
			if since == "a commit" {
				sandbox.commit(&folder, "beside", "1\n");
			} else {
				sandbox.git(&folder, &["checkout", "--quiet", "third"]);
				sandbox.commit(&folder, "beside", "1\n");
				sandbox.git(&folder, &["checkout", "--quiet", "main"]);
				sandbox.git(&folder, &["merge", "--quiet", "--no-ff", "--no-commit", "third"]);
			}
			let left = sandbox.everything(&folder);
			let undone = sandbox.apply(&folder, Action::Undo(None));
			assert!(undone.is_err(), "{since}: {undone:?}");
			assert_eq!(sandbox.everything(&folder), left, "{since}");
		}
	}

	#[test]
	fn apply_stash_test_merge_that_waits_waits_on_after_the_undo() {
		for staged in [false, true] {
			let sandbox = Sandbox::new();
			let folder = sandbox.with_other_branch("waiting");
			sandbox.commit(&folder, "beside", "1\n");
			fs::write(folder.join("beside"), b"put aside\n").expect("written");
			sandbox.git(&folder, &["add", "beside"]);
			sandbox.git(&folder, &["stash", "push", "--quiet"]);
			sandbox.git(&folder, &["merge", "--quiet", "--no-ff", "--no-commit", "other"]);
			let start = sandbox.everything(&folder);
			let action = Action::ApplyStash { stash: sandbox.newest_stash(&folder), staged, delete: false };
			let applied = sandbox.apply(&folder, action);
			assert!(matches!(applied, Ok(Done::Applied(_))), "{staged}: {applied:?}");
			let undone = sandbox.apply(&folder, Action::Undo(None));
			assert_eq!(undone, Ok(Done::Undone(String::from("Apply stash"))));
			assert_eq!(sandbox.everything(&folder), start, "{staged}");
		}
	}

	#[test]
	fn moved_along_test_unseen_edit_of_a_file_that_moves_with_a_folder_of_the_stash_comes_back() {
		// the stash renamed the folder, and a file came into the old one since, which git moves to the new one
		let sandbox = Sandbox::new();
		sandbox.with_my_config(
			"[merge]\n\tdirectoryRenames = true\n[filter \"without-output\"]\n\tclean = sed s/output.*/output/\n",
		);
		let folder = sandbox.repository("moved along");
		fs::create_dir(folder.join("before")).expect("a folder");
		sandbox.commit(&folder, "before/one", "1\n2\n3\n");
		sandbox.commit(&folder, "before/two", "4\n5\n6\n");
		sandbox.commit(&folder, ".gitattributes", "notes filter=without-output\n");
		sandbox.git(&folder, &["mv", "before", "after"]);
		sandbox.git(&folder, &["stash", "push", "--quiet"]);
		sandbox.commit(&folder, "before/notes", "code\noutput\n");
		let unseen = b"code\noutput of a later run\n";
		fs::write(folder.join("before/notes"), unseen).expect("written");
		assert_eq!(sandbox.text(&folder, &["status", "--porcelain"]), "");
		let start = sandbox.everything(&folder);
		let applied = sandbox.apply(&folder, Sandbox::applying(sandbox.newest_stash(&folder)));
		assert!(folder.join("after/notes").exists(), "git moved nothing: {applied:?}");
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Apply stash"))));
		assert_eq!(sandbox.everything(&folder), start, "{applied:?}");
	}

	#[test]
	fn moved_along_test_unseen_edit_of_a_file_that_only_a_merge_follows_comes_back() {
		let sandbox = Sandbox::new();
		// a merge looks at more renames than a diff does, also where no setting says so
		sandbox.with_my_config(
			"[diff]\n\trenameLimit = 1\n[merge]\n\trenameLimit = 1000\n[filter \"without-output\"]\n\tclean = sed s/output.*/output/\n",
		);
		let files: [(&str, &[u8]); 2] =
			[("file", b"1\n2\n3\n4\n5\n6\n7\noutput\n"), ("other", b"a\nb\nc\nd\ne\nf\ng\nh\n")];
		let folder = sandbox.committed("many renames", &files);
		fs::write(folder.join("file"), b"put aside\n2\n3\n4\n5\n6\n7\noutput\n").expect("written");
		sandbox.git(&folder, &["stash", "push", "--quiet"]);
		// both were renamed and changed since, so only a look at what they hold finds them again
		sandbox.git(&folder, &["mv", "file", "moved"]);
		sandbox.git(&folder, &["mv", "other", "moved too"]);
		fs::write(folder.join("moved too"), b"a\nb\nc\nd\ne\nf\ng\nsince\n").expect("written");
		sandbox.commit(&folder, "moved", "1\n2\n3\n4\n5\nsince\n7\noutput\n");
		sandbox.commit(&folder, ".gitattributes", "moved filter=without-output\n");
		let unseen = b"1\n2\n3\n4\n5\nsince\n7\noutput of a later run\n";
		fs::write(folder.join("moved"), unseen).expect("written");
		assert_eq!(sandbox.text(&folder, &["status", "--porcelain"]), "");
		let start = sandbox.everything(&folder);
		let applied = sandbox.apply(&folder, Sandbox::applying(sandbox.newest_stash(&folder)));
		assert!(matches!(applied, Ok(Done::Applied(_))), "{applied:?}");
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Apply stash"))));
		assert_eq!(sandbox.everything(&folder), start);
	}

	#[test]
	fn take_stash_out_test_random_changes_come_and_go_byte_for_byte() {
		let mut random = Random(0x5a5e);
		let names = ["a", "b", "dir", "dir/in", "dir/deep/in", "-x", "caf\u{e9} \n", "c.txt"];
		let (mut taken_back, mut fitted, mut conflicted) = (0, 0, 0);
		for round in 0..16 {
			let sandbox = Sandbox::new();
			let folder = sandbox.committed("random", &[(".gitattributes", b"*.txt text=auto\n")]);
			let mut change = |count: usize| {
				for _ in 0..count {
					let file = folder.join(names[random.next() as usize % names.len()]);
					match fs::symlink_metadata(&file) {
						Ok(found) if found.is_dir() => fs::remove_dir_all(&file).expect("removed"),
						Ok(_) => fs::remove_file(&file).expect("removed"),
						Err(_) => {}
					}
					let above = file.parent().expect("a folder");
					match random.next() % 6 {
						0 => {}
						_ if above.symlink_metadata().is_ok_and(|above| !above.is_dir())
							|| folder.join("dir").is_symlink()
							|| folder.join("dir").is_file() => {}
						1 => {
							fs::create_dir_all(above).expect("a folder");
							symlink("a", &file).expect("a link");
						}
						_ => {
							fs::create_dir_all(above).expect("a folder");
							let content = random.bytes(b"1\n2\n\r\n", 12);
							fs::write(&file, content).expect("written");
						}
					}
					if random.next() % 3 == 0 {
						sandbox.git(&folder, &["add", "--all"]);
					}
				}
			};
			change(6);
			sandbox.commit(&folder, "start", "1\n");
			change(4);
			let untracked = round % 2 == 0;
			let work = sandbox.everything(&folder);
			let saved = sandbox.apply(&folder, Sandbox::save("", untracked));
			// a save that was refused or found nothing leaves everything as it was, or an undo that brings it back
			if !matches!(saved, Ok(Done::Stashed(_) | Done::WroteOver { .. })) {
				if sandbox.undoable(&folder).expect("a journal").as_deref() == Some("Save stash") {
					sandbox.apply(&folder, Action::Undo(None)).expect("undone");
				}
				assert_eq!(sandbox.everything(&folder), work, "round {round}: {saved:?}");
				continue;
			}
			if round % 4 < 2 {
				let undone = sandbox.apply(&folder, Action::Undo(None));
				assert_eq!(sandbox.everything(&folder), work, "round {round}: {saved:?}, {undone:?}");
				taken_back += 1;
				continue;
			}
			change(2);
			sandbox.commit(&folder, "since", "1\n");
			let start = sandbox.everything(&folder);
			let action =
				Action::ApplyStash { stash: sandbox.newest_stash(&folder), staged: round % 3 == 0, delete: round % 5 == 0 };
			let applied = sandbox.apply(&folder, action);
			match applied {
				Ok(Done::Applied(_)) => fitted += 1,
				Ok(Done::AppliedWithConflicts { .. }) => conflicted += 1,
				_ => {}
			}
			// git may have refused before it wrote anything, and then the save is what the undo takes back
			let left = sandbox.undoable(&folder).expect("a journal");
			if left.as_deref() != Some("Apply stash") {
				assert_eq!(sandbox.everything(&folder), start, "round {round}: {applied:?}");
				continue;
			}
			let undone = sandbox.apply(&folder, Action::Undo(None));
			let mut back = sandbox.everything(&folder);
			// a stash that is listed again was put there at another time
			back.2[0].when = start.2[0].when;
			assert_eq!(back, start, "round {round}: {applied:?}, {undone:?}");
		}
		assert!(
			taken_back > 0 && fitted > 0 && conflicted > 0,
			"{taken_back} taken back, {fitted} fitted, {conflicted} did not"
		);
	}

	#[test]
	fn counting_test_index_of_the_app_goes_and_its_path_shows_no_token_in_the_activity_log() {
		let sandbox = Sandbox::new();
		// a folder that was cloned from an address with a token in it can carry the token in its name, and a
		// working tree that was added to it has its git folder there, under a name of its own without one
		let token = "ghp_16C7e42F292c6912E7710c838347Ae178B4a";
		let main = sandbox.committed(token, &[("file", b"1\n")]);
		sandbox.git(&main, &["worktree", "add", "--quiet", "--detach", "../linked"]);
		let linked = sandbox.root().join("linked");
		let opened = Repository::open(&linked, Arc::clone(sandbox.runner()), &[]);
		let repository = smol::block_on(opened).expect("a repository");
		fs::write(linked.join("new"), b"not known to git\n").expect("written");
		sandbox.git(&linked, &["--no-literal-pathspecs", "stash", "push", "--quiet", "--include-untracked"]);
		let stash = sandbox.newest_stash(&linked);
		let applied = smol::block_on(repository.apply(Sandbox::applying(stash)));
		assert!(matches!(applied, Ok(Done::Applied(_))), "{applied:?}");
		// the index of the app counts the file, and mine never came to hold it
		assert_eq!(sandbox.text(&linked, &["ls-files"]), "file");
		let left = fs::read_dir(main.join(".git/worktrees/linked/gooey")).expect("readable");
		let left = left.map(|file| file.expect("a file").file_name());
		let left = left.filter(|name| name.to_string_lossy().starts_with("index"));
		assert_eq!(left.count(), 0);
		assert!(!sandbox.log_shows(token.as_bytes()));
		let entries = sandbox.entries().into_iter();
		let mut entries = entries.filter(|entry| entry.shown().command.contains("GIT_INDEX_FILE="));
		let first = entries.next().expect("a command with an index of the app");
		assert!(first.removed && entries.all(|entry| entry.removed));
	}

	#[test]
	fn drop_stash_test_entry_of_the_list_that_git_does_not_show_has_no_other_stash_deleted() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("hidden entry", &[("file", b"1\n")]);
		let stash = |content| {
			fs::write(folder.join("file"), content).expect("written");
			sandbox.git(&folder, &["stash", "push", "--quiet"]);
			sandbox.newest_stash(&folder)
		};
		let oldest = stash("oldest\n");
		let middle = stash("middle\n");
		// a stash that a terminal stored by the name of a tag with words of its own takes a place in the list, and
		// git leaves it out where it shows the list
		let options = ["tag", "--annotate", "--message=words", "named", "stash@{0}"];
		sandbox.git(&folder, &options);
		sandbox.git(&folder, &["stash", "store", "--message=tagged", "named"]);
		let newest = stash("newest\n");
		let commits = || {
			let stashes = sandbox.stashes(&folder).into_iter();
			Vec::from_iter(stashes.map(|stash| stash.commit))
		};
		assert_eq!(commits(), [newest.clone(), middle.clone(), oldest.clone()]);
		let deleted = sandbox.apply(&folder, Action::DeleteStash(oldest));
		assert_eq!(commits(), [newest, middle], "{deleted:?}");
	}

	#[test]
	fn listed_stash_test_my_setting_for_dates_does_not_change_how_git_names_the_place_of_a_stash() {
		let sandbox = Sandbox::new();
		// with a way to write dates, git can name the place of a stash by the date it was put aside
		sandbox.with_my_config("[log]\n\tdate = iso\n");
		let folder = sandbox.committed("dates", &[("file", b"1\n")]);
		fs::write(folder.join("file"), b"older\n").expect("written");
		sandbox.git(&folder, &["stash", "push", "--quiet"]);
		let older = sandbox.newest_stash(&folder);
		fs::write(folder.join("file"), b"newer\n").expect("written");
		sandbox.git(&folder, &["stash", "push", "--quiet"]);
		let newer = sandbox.newest_stash(&folder);
		let deleted = sandbox.apply(&folder, Action::DeleteStash(older));
		assert!(matches!(deleted, Ok(Done::Deleted(_))), "{deleted:?}");
		let left = sandbox.stashes(&folder).into_iter();
		assert_eq!(Vec::from_iter(left.map(|stash| stash.commit)), [newer]);
	}

	#[test]
	fn take_stash_out_test_undo_that_met_a_locked_index_can_be_asked_again() {
		let mut lost = Vec::new();
		for (action, staged) in [("save", true), ("apply", false), ("apply", true)] {
			let sandbox = Sandbox::new();
			let folder = sandbox.with_work("locked");
			let mut start = sandbox.everything(&folder);
			let mut done = sandbox.apply(&folder, Sandbox::save("", true));
			assert!(matches!(done, Ok(Done::Stashed(_))), "{done:?}");
			if action == "apply" {
				start = sandbox.everything(&folder);
				let apply = Action::ApplyStash { stash: sandbox.newest_stash(&folder), staged, delete: true };
				done = sandbox.apply(&folder, apply);
				assert!(matches!(done, Ok(Done::Applied(_))), "{done:?}");
			}
			// another git is at work, and is done before i ask again
			let lock = folder.join(".git/index.lock");
			fs::write(&lock, b"").expect("written");
			let refused = sandbox.apply(&folder, Action::Undo(None));
			fs::remove_file(&lock).expect("removed");
			let undone = sandbox.apply(&folder, Action::Undo(None));
			let mut back = sandbox.everything(&folder);
			for (stash, before) in back.2.iter_mut().zip(&start.2) {
				stash.when = before.when;
			}
			if back != start || !matches!(undone, Ok(Done::Undone(_))) {
				lost.push(format!(
					"{action}, staged {staged}: {refused:?}, then {undone:?}, {} of {} stashes",
					back.2.len(),
					start.2.len()
				));
			}
		}
		assert_eq!(lost, Vec::<String>::new());
	}

	#[test]
	fn take_stash_out_test_file_keeps_its_line_ends_where_the_stash_brought_other_rules_for_them() {
		let mut lost = Vec::new();
		for staged in [false, true] {
			let sandbox = Sandbox::new();
			let folder = sandbox.committed("rules", &[("page.txt", b"1\n")]);
			fs::write(folder.join("page.txt"), b"1\n2\n").expect("written");
			// git doesn't track the rules yet, so the stash takes them along beside the change
			fs::write(folder.join(".gitattributes"), b"*.txt text eol=crlf\n").expect("written");
			let saved = sandbox.apply(&folder, Sandbox::save("", true));
			assert!(matches!(saved, Ok(Done::Stashed(_))), "{saved:?}");
			let start = sandbox.everything(&folder);
			let action = Action::ApplyStash { stash: sandbox.newest_stash(&folder), staged, delete: false };
			let applied = sandbox.apply(&folder, action);
			assert!(matches!(applied, Ok(Done::Applied(_))), "{applied:?}");
			let undone = sandbox.apply(&folder, Action::Undo(None));
			if sandbox.everything(&folder) != start {
				let page = fs::read(folder.join("page.txt")).expect("readable");
				let page = String::from_utf8_lossy(&page).into_owned();
				lost.push(format!("staged {staged}: {undone:?} leaves {page:?}"));
			}
		}
		assert_eq!(lost, Vec::<String>::new());
	}

	#[test]
	fn bring_back_test_undo_that_asked_about_a_program_brings_the_bytes_back_once_i_allowed_it() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed(
			"asked",
			&[(".gitattributes", b"*.txt text=auto\n"), ("shared", b"[core]\n\tautocrlf = false\n"), ("page.txt", b"1\n")],
		);
		sandbox.git(&folder, &["config", "include.path", "../shared"]);
		let naming = "[core]\n\tautocrlf = false\n[filter \"new\"]\n\tclean = cat\n";
		fs::write(folder.join("shared"), naming).expect("written");
		// line ends that git doesn't keep
		fs::write(folder.join("page.txt"), b"1\r\n2\r\n").expect("written");
		let start = sandbox.everything(&folder);
		let open = |allowed: &[Allowed]| {
			let runner = Arc::clone(sandbox.runner());
			smol::block_on(Repository::open(&folder, runner, allowed))
		};
		let Err(GitError::NamesPrograms(allowed)) = open(&[]) else {
			panic!("the settings name no program");
		};
		let allowing = open(&[allowed]).expect("a repository");
		let saved = smol::block_on(allowing.apply(Sandbox::save("", false)));
		assert!(matches!(saved, Ok(Done::Stashed(_))), "{saved:?}");
		let asked = sandbox.apply(&folder, Action::Undo(None));
		let Err(GitError::NamesPrograms(allowed)) = asked else {
			panic!("the undo doesn't ask: {asked:?}");
		};
		let allowing = open(&[allowed]).expect("a repository");
		let undone = smol::block_on(allowing.apply(Action::Undo(None)));
		assert_eq!(
			undone,
			Ok(Done::Undone(String::from("Save stash"))),
			"page.txt holds {:?}",
			fs::read(folder.join("page.txt"))
		);
		assert_eq!(sandbox.everything(&folder), start);
	}

	#[test]
	fn put_stashes_back_test_app_killed_right_after_git_wrote_files_and_undo_asked_again() {
		// a git that never answers anymore once it brought files back, which is when the app is killed
		let answers_no_more = "dead=\"${0%/*}/dead\"\nif [ -e \"$dead\" ]; then exec sleep 20; fi\n[ -e \"${0%/*}/armed\" ] || exec git \"$@\"\ngit \"$@\"\nexit=$?\ncase \" $* \" in *' stash apply '*|*' restore '*) : > \"$dead\"; exec sleep 20;; esac\nexit $exit";
		let mut lost = Vec::new();
		for action in ["save", "apply"] {
			let sandbox = Sandbox::with_program(answers_no_more);
			let folder = sandbox.committed("killed", &[(".gitattributes", b"*.txt text=auto\n"), ("page.txt", b"1\n")]);
			fs::write(folder.join("page.txt"), b"1\r\n2\r\n").expect("written");
			fs::write(folder.join("new"), b"not known to git\n").expect("written");
			let mut start = sandbox.everything(&folder);
			let mut done = sandbox.apply(&folder, Sandbox::save("", true));
			assert!(matches!(done, Ok(Done::Stashed(_))), "{done:?}");
			if action == "apply" {
				start = sandbox.everything(&folder);
				let apply = Action::ApplyStash { stash: sandbox.newest_stash(&folder), staged: false, delete: true };
				done = sandbox.apply(&folder, apply);
				assert!(matches!(done, Ok(Done::Applied(_))), "{done:?}");
			}
			let armed = sandbox.root().join("armed");
			fs::write(&armed, b"").expect("written");
			sandbox.cut_off(&folder, Action::Undo(None));
			fs::remove_file(&armed).expect("removed");
			let undone = sandbox.apply(&folder, Action::Undo(None));
			let mut back = sandbox.everything(&folder);
			for (stash, before) in back.2.iter_mut().zip(&start.2) {
				stash.when = before.when;
			}
			if back != start {
				lost.push(format!(
					"{action}: {undone:?}, page.txt holds {:?}, {} of {} stashes",
					fs::read_to_string(folder.join("page.txt")),
					back.2.len(),
					start.2.len()
				));
			}
		}
		assert_eq!(lost, Vec::<String>::new());
	}

	#[test]
	fn undo_test_stash_action_whose_undo_was_killed_after_any_command_that_writes_is_undone_when_asked_again() {
		// a git that never answers anymore after so many commands that write, which is when the app is killed
		let dies = "here=\"${0%/*}\"\nif [ -e \"$here/dead\" ]; then exec sleep 20; fi\n[ -e \"$here/left\" ] || exec git \"$@\"\ngit \"$@\"\nexit=$?\ncase \" $* \" in *' stash apply '*|*' stash drop '*|*' stash store '*|*' restore '*|*' read-tree '*)\nread -r left < \"$here/left\"\nif [ \"$left\" -le 1 ]; then : > \"$here/dead\"; exec sleep 20; fi\necho $((left - 1)) > \"$here/left\";; esac\nexit $exit";
		let mut lost = Vec::new();
		for (action, gone) in [("save", false), ("save", true), ("apply", false), ("conflict", false)] {
			let mut survived = false;
			for count in 1..12 {
				let sandbox = Sandbox::with_program(dies);
				let folder = sandbox.with_work("killed");
				symlink("file", folder.join("link")).expect("a link");
				fs::create_dir(folder.join("room")).expect("a folder");
				for name in ["script", "page.txt", "away", "room/in"] {
					fs::write(folder.join(name), b"1\n").expect("written");
				}
				let more = ["link", "script", "page.txt", "away", "room/in"];
				sandbox.git(&folder, &[&["add", "--"][..], &more].concat());
				let commit = ["commit", "--quiet", "--message=more", "--only", "--"];
				sandbox.git(&folder, &[&commit[..], &more].concat());
				// a link, a mode, a file that goes, line ends that git does not keep and rules for them
				fs::remove_file(folder.join("link")).expect("removed");
				symlink("other", folder.join("link")).expect("a link");
				fs::set_permissions(folder.join("script"), Permissions::from_mode(0o755)).expect("executable");
				fs::remove_file(folder.join("away")).expect("removed");
				fs::write(folder.join(".gitattributes"), b"*.txt text=auto\n").expect("written");
				fs::write(folder.join("page.txt"), b"1\r\n2\r\n").expect("written");
				fs::write(folder.join("new.txt"), b"1\r\n2\r\n").expect("written");
				symlink("file", folder.join("new link")).expect("a link");
				if gone {
					fs::write(folder.join("announced"), b"1\n").expect("written");
					sandbox.git(&folder, &["add", "announced"]);
					fs::remove_file(folder.join("announced")).expect("removed");
				}
				// files that git ignores and writes over: one where a folder was, for the save, and one under the name
				// of a file that the stash brings
				fs::write(folder.join("brought"), b"staged as new\n").expect("written");
				sandbox.git(&folder, &["add", "brought"]);
				Sandbox::ignoring(&folder, "/brought\n/room\n");
				if action == "save" {
					fs::remove_dir_all(folder.join("room")).expect("removed");
					fs::write(folder.join("room"), b"nowhere else\n").expect("written");
				}
				let mut start = sandbox.everything(&folder);
				let mut done = sandbox.apply(&folder, Sandbox::save("", true));
				assert_eq!(matches!(done, Ok(Done::WroteOver { .. })), action == "save", "{done:?}");
				assert!(done.is_ok(), "{done:?}");
				if action != "save" {
					if action == "conflict" {
						sandbox.commit(&folder, "page.txt", "since\n");
					}
					fs::write(folder.join("brought"), b"nowhere else\n").expect("written");
					start = sandbox.everything(&folder);
					let apply =
						Action::ApplyStash { stash: sandbox.newest_stash(&folder), staged: action == "apply", delete: true };
					done = sandbox.apply(&folder, apply);
					assert!(matches!(done, Ok(Done::WroteOver { .. } | Done::AppliedWithConflicts { .. })), "{done:?}");
				}
				let left = sandbox.root().join("left");
				fs::write(&left, format!("{count}\n")).expect("written");
				let killed = sandbox.is_cut_off(&folder, Action::Undo(None));
				fs::remove_file(&left).expect("removed");
				if !killed {
					assert_eq!(sandbox.everything(&folder).0, start.0, "{action} {gone}");
					survived = true;
					break;
				}
				let undone = sandbox.apply(&folder, Action::Undo(None));
				let mut back = sandbox.everything(&folder);
				for (stash, before) in back.2.iter_mut().zip(&start.2) {
					stash.when = before.when;
				}
				if back != start {
					lost.push(format!("{action}, {gone}, after {count}: {undone:?}"));
				}
			}
			assert!(survived, "{action}, {gone}: the undo never came to its end");
		}
		assert_eq!(lost, Vec::<String>::new());
	}

	#[test]
	fn undo_test_interrupted_save_whose_stash_was_popped_in_a_terminal_keeps_the_exact_copies() {
		// a git that never answers anymore once the changes are put aside, which is when the app is killed
		let dies = "[ -e \"${0%/*}/armed\" ] || exec git \"$@\"\ngit \"$@\"\ncase \" $* \" in *' stash push '*) : > \"${0%/*}/dead\"; exec sleep 20;; esac";
		let sandbox = Sandbox::with_program(dies);
		let folder = sandbox.committed("popped", &[(".gitattributes", b"*.txt text=auto\n"), ("page.txt", b"1\n")]);
		// git keeps the line ends of this file in another form, and gives them back in that one
		fs::write(folder.join("page.txt"), b"1\r\n2\r\n").expect("written");
		let armed = sandbox.root().join("armed");
		fs::write(&armed, b"").expect("written");
		sandbox.cut_off(&folder, Sandbox::save("", false));
		fs::remove_file(&armed).expect("removed");
		sandbox.git(&folder, &["stash", "pop", "--quiet"]);
		assert_eq!(fs::read(folder.join("page.txt")).ok(), Some(b"1\n2\n".to_vec()));
		let undo = folder.join(".git/gooey/undo");
		let id = sandbox.open(&folder).undoable().entries[0];
		// the same entry as if the app had been killed twenty days ago, which is longer than an undo is kept
		let old = id - 20 * 24 * 60 * 60 * 1_000_000;
		let [from, to] = [id, old].map(|id| undo.join(format!("{id:020}.json")));
		let json = fs::read_to_string(&from).expect("readable");
		assert!(json.contains(&id.to_string()), "{json}");
		fs::write(to, json.replace(&id.to_string(), &old.to_string())).expect("written");
		fs::remove_file(from).expect("removed");
		let [from, copies] = [id, old].map(|id| undo.join(format!("{id:020}.copies")));
		fs::rename(from, &copies).expect("renamed");
		let day = Duration::from_secs(24 * 60 * 60);
		sandbox.runner().keep_undo_for(day * 14);
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(
			undone,
			Err(GitError::CopiesKept {
				refusal: Box::new(GitError::UndoInterrupted(String::from("Save stash"))),
				files: vec![PathBuf::from("page.txt")],
				copies: vec![PathBuf::from("0")],
				folder: copies.clone(),
			})
		);
		assert_eq!(fs::read(copies.join("0")).ok(), Some(b"1\r\n2\r\n".to_vec()));
		// the next action takes the copy away, so nothing may promise that it stays
		let said = undone.expect_err("not undone").to_string();
		assert!(!said.contains("for as long as") && said.contains("now"), "{said}");
		fs::write(folder.join("other"), b"1\n").expect("written");
		let staged = sandbox.apply(&folder, Action::Stage(vec![PathBuf::from("other")]));
		assert!(staged.is_ok(), "{staged:?}");
		assert!(!copies.exists());
	}

	#[test]
	fn take_stash_out_test_file_that_is_staged_while_the_undo_runs_stays_staged() {
		// somebody stages a file and goes on writing it while git brings the files of the undo back
		let sandbox = Sandbox::with_program(
			"case \" $* \" in *' restore '*) [ -e ../armed ] && rm ../armed && printf 'staged meanwhile\\n' > other && env -u GIT_INDEX_FILE git add other && printf 'and more\\n' > other;; esac\nexec git \"$@\"",
		);
		let folder = sandbox.committed("staged meanwhile", &[("file", b"1\n"), ("other", b"1\n")]);
		fs::write(folder.join("file"), b"changed\n").expect("written");
		let saved = sandbox.apply(&folder, Sandbox::save("", false));
		assert!(matches!(saved, Ok(Done::Stashed(_))), "{saved:?}");
		let applied = sandbox.apply(&folder, Sandbox::applying(sandbox.newest_stash(&folder)));
		assert!(matches!(applied, Ok(Done::Applied(_))), "{applied:?}");
		fs::write(sandbox.root().join("armed"), b"").expect("written");
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert!(!sandbox.root().join("armed").exists());
		assert_eq!(undone, Ok(Done::Undone(String::from("Apply stash"))));
		assert_eq!(sandbox.staged(&folder, "other"), b"staged meanwhile\n");
		assert_eq!(fs::read(folder.join("other")).ok(), Some(b"and more\n".to_vec()));
		assert_eq!(fs::read(folder.join("file")).ok(), Some(b"1\n".to_vec()));
	}

	#[test]
	fn take_stash_out_test_conflict_that_is_solved_while_the_undo_runs_stays_solved() {
		let sandbox = Sandbox::with_program(
			"case \" $* \" in *' restore '*) [ -e ../armed ] && rm ../armed && printf 'solved\\n' | env -u GIT_INDEX_FILE git update-index --cacheinfo \"100644,$(printf 'solved\\n' | git hash-object -w --stdin),file\";; esac\nexec git \"$@\"",
		);
		let folder = sandbox.committed("solved meanwhile", &[("file", b"1\n")]);
		fs::write(folder.join("file"), b"put aside\n").expect("written");
		let saved = sandbox.apply(&folder, Sandbox::save("", false));
		assert!(matches!(saved, Ok(Done::Stashed(_))), "{saved:?}");
		sandbox.commit(&folder, "file", "since\n");
		let applied = sandbox.apply(&folder, Sandbox::applying(sandbox.newest_stash(&folder)));
		assert!(matches!(applied, Ok(Done::AppliedWithConflicts { .. })), "{applied:?}");
		fs::write(sandbox.root().join("armed"), b"").expect("written");
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert!(!sandbox.root().join("armed").exists());
		assert_eq!(undone, Err(GitError::UndoStale(String::from("Apply stash"))));
		assert_eq!(sandbox.staged(&folder, "file"), b"solved\n");
	}

	#[test]
	fn take_stash_out_test_stash_is_listed_again_where_the_undo_stops_at_what_was_staged_meanwhile() {
		// the second time an ignored file of mine stands where the stash brings one, which git writes over
		for in_the_way in [false, true] {
			// somebody stages another version of a file that the stash had staged while git brings the files of
			// the undo back
			let sandbox = Sandbox::with_program(
				"case \" $* \" in *' restore '*) [ -e ../armed ] && rm ../armed && env -u GIT_INDEX_FILE git update-index --cacheinfo \"100644,$(printf 'staged meanwhile\\n' | git hash-object -w --stdin),file\";; esac\nexec git \"$@\"",
			);
			let folder = sandbox.committed("staged over", &[("file", b"1\n")]);
			fs::write(folder.join("file"), b"staged\n").expect("written");
			sandbox.git(&folder, &["add", "file"]);
			if in_the_way {
				fs::write(folder.join("local.env"), b"from the stash\n").expect("written");
				sandbox.git(&folder, &["add", "local.env"]);
			}
			let saved = sandbox.apply(&folder, Sandbox::save("", false));
			assert!(matches!(saved, Ok(Done::Stashed(_))), "{saved:?}");
			if in_the_way {
				Sandbox::ignoring(&folder, "local.env\n");
				fs::write(folder.join("local.env"), b"nowhere else\n").expect("written");
			}
			let stash = sandbox.newest_stash(&folder);
			let apply = Action::ApplyStash { stash: stash.clone(), staged: true, delete: true };
			let applied = sandbox.apply(&folder, apply);
			if in_the_way {
				assert!(matches!(applied, Ok(Done::WroteOver { .. })), "{applied:?}");
			} else {
				assert!(matches!(applied, Ok(Done::Applied(_))), "{applied:?}");
			}
			assert_eq!(sandbox.stashes(&folder), []);
			let copies =
				folder.join(".git/gooey/undo").join(format!("{:020}.copies", sandbox.open(&folder).undoable().entries[0]));
			fs::write(sandbox.root().join("armed"), b"").expect("written");
			let undone = sandbox.apply(&folder, Action::Undo(None));
			assert!(!sandbox.root().join("armed").exists());
			// what git wrote over is in a copy alone by then, and git names another file alone, so the answer says
			// which file that is and where its copy is
			let kept = match &undone {
				Err(GitError::CopiesKept { refusal, files, copies: names, folder }) if in_the_way => {
					assert_eq!(*files, [PathBuf::from("local.env")]);
					assert_eq!(*folder, copies);
					let copy = fs::read(folder.join(&names[0])).ok();
					assert_eq!(copy, Some(b"nowhere else\n".to_vec()));
					// the folder has a copy of every file that the stash wrote, each under a number
					let held = fs::read_dir(&copies).expect("a folder").flatten();
					let held = held.filter(|copy| fs::read(copy.path()).ok() == Some(b"nowhere else\n".to_vec()));
					assert_eq!(held.count(), 1);
					&**refusal
				}
				Err(refusal) if !in_the_way => refusal,
				_ => panic!("{undone:?}"),
			};
			assert!(matches!(kept, GitError::Refused(_)), "{undone:?}");
			assert_eq!(sandbox.staged(&folder, "file"), b"staged meanwhile\n");
			// the changes are out of the files by then, and the stash is the one place that holds them
			assert_eq!(fs::read(folder.join("file")).ok(), Some(b"1\n".to_vec()));
			let listed = sandbox.stashes(&folder);
			let listed = listed.iter().map(|stash| &stash.commit);
			assert_eq!(listed.collect::<Vec<_>>(), [&stash], "{undone:?}");
			// neither the files nor what is staged are as the action left them by now, so it can never be undone, and
			// the last word about it names the copy once more
			let again = sandbox.apply(&folder, Action::Undo(None));
			let stale = GitError::UndoStale(String::from("Apply stash"));
			let expected = match in_the_way {
				true => GitError::CopiesKept {
					refusal: Box::new(stale),
					files: vec![PathBuf::from("local.env")],
					copies: vec![PathBuf::from("1")],
					folder: copies.clone(),
				},
				false => stale,
			};
			assert_eq!(again, Err(expected));
			if in_the_way {
				let held = fs::read_dir(&copies).expect("a folder").flatten();
				let mut held = held.filter_map(|copy| fs::read(copy.path()).ok());
				assert!(held.any(|copy| copy == b"nowhere else\n"));
			}
			assert_ne!(sandbox.undoable(&folder), Ok(Some(String::from("Apply stash"))));
		}
	}

	#[test]
	fn take_stash_out_test_file_that_git_wrote_over_comes_back_where_the_undo_met_a_locked_index_and_is_asked_again() {
		let mut lost = Vec::new();
		for staged in [false, true] {
			// another git takes the index while git brings the files of the undo back, and is done before i ask again
			let sandbox = Sandbox::with_program(
				"case \" $* \" in *' restore '*) [ -e ../armed ] && rm ../armed && : > .git/index.lock;; esac\nexec git \"$@\"",
			);
			let (folder, stash) = sandbox.with_an_ignored_file_in_the_way("locked over");
			let start = sandbox.everything(&folder);
			let apply = Action::ApplyStash { stash, staged, delete: true };
			let applied = sandbox.apply(&folder, apply);
			let Ok(Done::WroteOver { entry: Some(entry), .. }) = applied else {
				panic!("{staged}: {applied:?}");
			};
			let copies = folder.join(".git/gooey/undo").join(format!("{entry:020}.copies"));
			let armed = sandbox.root().join("armed");
			fs::write(&armed, b"").expect("written");
			let refused = sandbox.apply(&folder, Action::Undo(None));
			assert!(!armed.exists(), "{staged}: {refused:?}");
			// the file is in a copy alone by then, and the refusal says where
			let is_named = matches!(
				&refused,
				Err(GitError::CopiesKept { refusal, files, folder, .. })
					if matches!(**refusal, GitError::Refused(_))
						&& *files == [PathBuf::from("local.env")]
						&& *folder == copies
			);
			let copy = fs::read(copies.join("0")).ok();
			fs::remove_file(folder.join(".git/index.lock")).expect("removed");
			let undone = sandbox.apply(&folder, Action::Undo(None));
			let mine = fs::read(folder.join("local.env")).ok();
			let mut back = sandbox.everything(&folder);
			for (stash, before) in back.2.iter_mut().zip(&start.2) {
				stash.when = before.when;
			}
			if !is_named
				|| copy != Some(b"nowhere else\n".to_vec())
				|| undone != Ok(Done::Undone(String::from("Apply stash")))
				|| mine != Some(b"nowhere else\n".to_vec())
				|| back != start
			{
				lost.push(format!(
					"staged {staged}: {refused:?}, then {undone:?}, local.env {mine:?}, status {:?}, {} of {} stashes",
					sandbox.text(&folder, &["status", "--porcelain"]),
					back.2.len(),
					start.2.len()
				));
			}
		}
		assert_eq!(lost, Vec::<String>::new());
	}

	#[test]
	fn put_stashes_back_test_edit_that_lands_right_before_the_files_come_back_one_by_one_is_not_written_over() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_work("edited before one by one");
		// a file that was staged as new and is gone from disk, which git's own way back would write
		fs::write(folder.join("added"), b"staged as new\n").expect("written");
		sandbox.git(&folder, &["add", "added"]);
		fs::remove_file(folder.join("added")).expect("removed");
		let saved = sandbox.apply(&folder, Sandbox::save("", false));
		assert!(matches!(saved, Ok(Done::Stashed(_))), "{saved:?}");
		// git calls this hook when the undo keeps the stash that it is about to bring back, after it looked at
		// the files, and that is when an editor saves one of them
		Sandbox::with_hook(
			&folder,
			"reference-transaction",
			"if [ \"$1\" = committed ] && grep -q refs/gooey/undo; then echo late > other; fi",
		);
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(fs::read(folder.join("other")).ok(), Some(b"late\n".to_vec()), "{undone:?}");
		assert_eq!(undone, Err(GitError::WrittenMeanwhile(PathBuf::from("other"))));
		assert_eq!(sandbox.stashes(&folder).len(), 1);
		assert_eq!(sandbox.undoable(&folder), Ok(Some(String::from("Save stash"))));
	}

	#[test]
	fn take_stash_out_test_ignored_file_that_held_what_the_stash_brought_is_still_there() {
		for staged in [false, true] {
			let sandbox = Sandbox::new();
			let (folder, stash) = sandbox.with_an_ignored_file_in_the_way("same bytes");
			// the file of mine holds the very bytes that the stash has for it, and may do what git lets a file do
			fs::write(folder.join("local.env"), b"from the stash\n").expect("written");
			fs::set_permissions(folder.join("local.env"), Permissions::from_mode(0o644)).expect("set");
			let start = sandbox.everything(&folder);
			let apply = Action::ApplyStash { stash, staged, delete: false };
			let applied = sandbox.apply(&folder, apply);
			assert!(applied.is_ok(), "{staged}: {applied:?}");
			let undone = sandbox.apply(&folder, Action::Undo(None));
			assert_eq!(undone, Ok(Done::Undone(String::from("Apply stash"))), "{staged}: {applied:?}");
			assert_eq!(sandbox.everything(&folder), start, "{staged}: {applied:?}");
		}
	}

	#[test]
	fn wait_again_test_undo_that_stopped_between_two_files_of_a_waiting_merge_can_be_asked_again() {
		// git leaves a merge waiting when it brings a stash back, so for the apply a git stands in its place that
		// ends the merge there, which is the one way for the undo of an apply to have such files to write
		let ends_the_merge = "case \" $* \" in *' stash pop '*) git \"$@\"; status=$?; rm -f .git/MERGE_HEAD .git/MERGE_MODE .git/MERGE_MSG; exit $status;; esac\nexec git \"$@\"";
		for action in ["save", "apply"] {
			let sandbox = match action {
				"save" => Sandbox::new(),
				_ => Sandbox::with_program(ends_the_merge),
			};
			let folder = sandbox.with_other_branch("stopped while waiting");
			if action == "apply" {
				sandbox.commit(&folder, "beside", "1\n");
				fs::write(folder.join("beside"), b"put aside\n").expect("written");
				sandbox.git(&folder, &["add", "beside"]);
				sandbox.git(&folder, &["stash", "push", "--quiet"]);
			}
			sandbox.git(&folder, &["merge", "--quiet", "--no-ff", "--no-commit", "other"]);
			let start = sandbox.everything(&folder);
			let done = match action {
				"save" => sandbox.apply(&folder, Sandbox::save("", false)),
				_ => {
					let apply = Action::ApplyStash { stash: sandbox.newest_stash(&folder), staged: true, delete: true };
					sandbox.apply(&folder, apply)
				}
			};
			assert!(matches!(done, Ok(Done::Stashed(_) | Done::Applied(_))), "{action}: {done:?}");
			// the merge waits no more, and one of the files that it needs can't be written: a link stands there
			// that leads nowhere, which reads as no file at all
			let message = folder.join(".git/MERGE_MSG");
			symlink("nowhere/at all", &message).expect("the merge is over, and a link is made");
			let stopped = sandbox.apply(&folder, Action::Undo(None));
			assert!(matches!(stopped, Err(GitError::FileUnwritable(_))), "{action}: {stopped:?}");
			assert!(folder.join(".git/MERGE_HEAD").exists(), "{action}");
			// the changes are in the files, or out of them, by then, and the stash is listed either way
			assert_eq!(sandbox.stashes(&folder).len(), 1, "{action}: {stopped:?}");
			fs::remove_file(&message).expect("removed");
			let undone = sandbox.apply(&folder, Action::Undo(None));
			let mut back = sandbox.everything(&folder);
			for (stash, before) in back.2.iter_mut().zip(&start.2) {
				stash.when = before.when;
			}
			assert!(matches!(undone, Ok(Done::Undone(_))), "{action}: {stopped:?}, then {undone:?}");
			assert_eq!(back, start, "{action}: {stopped:?}");
		}
	}

	#[test]
	fn save_stash_test_edit_that_lands_while_the_copies_are_made_is_not_undone_to_the_older_one() {
		// an editor saves a file while the app checks the copies that it has just made for the undo, which is
		// after the copy of that very file was made
		let sandbox = Sandbox::with_program(
			"case \"$*\" in 'hash-object --no-filters'*.copies/*) [ -e ../done ] || printf 'late\\n' > other; : > ../done;; esac\nexec git \"$@\"",
		);
		let folder = sandbox.with_work("edited while copied");
		let saved = sandbox.apply(&folder, Sandbox::save("", false));
		assert!(sandbox.root().join("done").exists(), "{saved:?}");
		let undone = saved.is_ok().then(|| sandbox.apply(&folder, Action::Undo(None)));
		assert_eq!(fs::read(folder.join("other")).ok(), Some(b"late\n".to_vec()), "{saved:?}, then {undone:?}");
		// nothing was put aside, so there is nothing to take back
		assert_eq!(saved, Err(GitError::ChangedSince));
		assert_eq!(sandbox.stashes(&folder), []);
		assert_eq!(sandbox.undoable(&folder), Ok(None));
	}

	#[test]
	fn save_stash_test_edit_of_a_picked_file_that_lands_while_the_copies_are_made_is_not_undone_to_the_older_one() {
		// an editor saves one of the picked files while the app checks the copies that it has just made of them
		let sandbox = Sandbox::with_program(
			"case \"$*\" in 'hash-object --no-filters'*.copies/*) [ -e ../done ] || printf 'late\\n' > other; : > ../done;; esac\nexec git \"$@\"",
		);
		let folder = sandbox.with_work("picked and edited while copied");
		let saved = sandbox.apply(&folder, Sandbox::putting_aside(&["other", "new"]));
		assert!(sandbox.root().join("done").exists(), "{saved:?}");
		let undone = saved.is_ok().then(|| sandbox.apply(&folder, Action::Undo(None)));
		assert_eq!(fs::read(folder.join("other")).ok(), Some(b"late\n".to_vec()), "{saved:?}, then {undone:?}");
		// nothing was put aside, so there is nothing to take back
		assert_eq!(saved, Err(GitError::ChangedSince));
		assert_eq!(sandbox.stashes(&folder), []);
		assert_eq!(sandbox.undoable(&folder), Ok(None));
		assert_eq!(fs::read(folder.join("new")).ok(), Some(b"not known to git\n".to_vec()));
	}

	#[test]
	fn save_stash_test_file_made_in_a_repository_inside_while_the_copies_are_made_stops_no_save() {
		// a build writes into a submodule and into a repository of its own while the app checks the copies that it
		// has just made, and git puts nothing aside from inside either of them
		let sandbox = Sandbox::with_program(
			"case \"$*\" in 'hash-object --no-filters'*.copies/*) [ -e ../done ] || for inside in inner nested; do printf 'built\\n' > $inside/built; done; : > ../done;; esac\nexec git \"$@\"",
		);
		sandbox.committed("inner", &[("file", b"1\n")]);
		let folder = sandbox.committed("outer", &[("file", b"1\n")]);
		sandbox.git(&folder, &["config", "--global", "protocol.file.allow", "always"]);
		sandbox.git(&folder, &["submodule", "--quiet", "add", "../inner", "inner"]);
		sandbox.git(&folder, &["commit", "--quiet", "--message=a submodule"]);
		fs::create_dir(folder.join("nested")).expect("a folder");
		sandbox.git(&folder.join("nested"), &["init", "--quiet"]);
		for edited in ["file", "inner/file", "nested/work"] {
			fs::write(folder.join(edited), b"mine\n").expect("written");
		}
		let saved = sandbox.apply(&folder, Sandbox::save("", true));
		assert!(sandbox.root().join("done").exists(), "{saved:?}");
		assert!(matches!(saved, Ok(Done::Stashed(_))), "{saved:?}");
		assert_eq!(fs::read(folder.join("file")).ok(), Some(b"1\n".to_vec()));
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(undone, Ok(Done::Undone(String::from("Save stash"))));
		for (name, held) in [
			("file", &b"mine\n"[..]),
			("inner/file", b"mine\n"),
			("nested/work", b"mine\n"),
			("inner/built", b"built\n"),
			("nested/built", b"built\n"),
		] {
			assert_eq!(fs::read(folder.join(name)).ok().as_deref(), Some(held), "{name}");
		}
	}

	#[test]
	fn take_stash_out_test_every_name_of_a_file_with_two_names_in_a_folder_that_made_room_comes_back() {
		let sandbox = Sandbox::new();
		// the stash brings a file where a folder stands that holds one file of mine under two names
		let folder = sandbox.committed("two names", &[("file", b"1\n")]);
		fs::write(folder.join("cache"), b"from the stash\n").expect("written");
		sandbox.git(&folder, &["add", "cache"]);
		sandbox.git(&folder, &["stash", "push", "--quiet"]);
		Sandbox::ignoring(&folder, "cache\n");
		fs::create_dir(folder.join("cache")).expect("a folder");
		fs::write(folder.join("cache/deep"), b"nowhere else\n").expect("written");
		fs::hard_link(folder.join("cache/deep"), folder.join("cache/second")).expect("a second name");
		let start = sandbox.snapshot(&folder);
		let stash = sandbox.newest_stash(&folder);
		let applied = sandbox.apply(&folder, Sandbox::applying(stash));
		let Ok(Done::WroteOver { files, .. }) = &applied else {
			panic!("{applied:?}");
		};
		assert_eq!(*files, [PathBuf::from("cache/deep"), PathBuf::from("cache/second")]);
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(undone, Ok(Done::Undone(String::from("Apply stash"))));
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn counting_test_ignored_file_where_the_stash_has_an_untracked_one_never_reaches_the_objects_of_git() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("never an object", &[("file", b"1\n")]);
		fs::write(folder.join("file"), b"put aside\n").expect("written");
		fs::write(folder.join("local.env"), b"from the stash\n").expect("written");
		let saved = sandbox.apply(&folder, Sandbox::save("", true));
		assert!(matches!(saved, Ok(Done::Stashed(_))), "{saved:?}");
		// the name is ignored since, and holds something of mine that is nowhere else
		Sandbox::ignoring(&folder, "local.env\n");
		fs::write(folder.join("local.env"), b"nowhere else\n").expect("written");
		let start = sandbox.everything(&folder);
		let applied = sandbox.apply(&folder, Sandbox::applying(sandbox.newest_stash(&folder)));
		assert!(matches!(applied, Err(GitError::Refused(_))), "{applied:?}");
		let secret = Invocation::git(Effect::Reads, &folder, &["hash-object", "--stdin"]);
		let secret = sandbox.run(secret.input(b"nowhere else\n".to_vec())).output;
		let secret = String::from_utf8_lossy(secret.trim_ascii_end()).into_owned();
		let stored = || {
			let stored = Invocation::git(Effect::Reads, &folder, &["cat-file", "-e"]);
			sandbox.run(stored.operand(secret.as_str()).expect("a hash"))
		};
		assert!(!stored().succeeded(), "git has the content");
		// the undo takes out what git brought before it stopped, and leaves the file of mine as it is
		assert_eq!(fs::read(folder.join("file")).ok(), Some(b"put aside\n".to_vec()));
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(undone, Ok(Done::Undone(String::from("Apply stash"))));
		assert_eq!(sandbox.everything(&folder), start);
		assert!(!stored().succeeded(), "git has the content after the undo");
	}

	#[test]
	fn moved_along_test_file_that_left_the_top_folder_since_moves_no_other_name_along() {
		let sandbox = Sandbox::new();
		let files: [(&str, &[u8]); 2] = [("notes", b"1\n"), ("other", b"one\ntwo\nthree\n")];
		let folder = sandbox.committed("left the top", &files);
		fs::write(folder.join("notes"), b"put aside\n").expect("written");
		sandbox.git(&folder, &["stash", "push", "--quiet"]);
		// a file moves from the top folder into another one, which moves no folder
		fs::create_dir(folder.join("dir")).expect("a folder");
		sandbox.git(&folder, &["mv", "other", "dir/other"]);
		sandbox.git(&folder, &["commit", "--quiet", "--message=moved"]);
		// and in there stands something under the name of a stashed file that no copy could hold
		symlink("elsewhere", folder.join("dir/notes")).expect("a link");
		let applied = sandbox.apply(&folder, Sandbox::applying(sandbox.newest_stash(&folder)));
		assert!(matches!(applied, Ok(Done::Applied(_))), "{applied:?}");
		assert_eq!(fs::read_link(folder.join("dir/notes")).ok(), Some(PathBuf::from("elsewhere")));
		assert_eq!(fs::read(folder.join("notes")).ok(), Some(b"put aside\n".to_vec()));
	}

	impl Sandbox {
		/// a stash of some files alone
		fn putting_aside(paths: &[&str]) -> Action {
			Action::SaveStash {
				message: String::from("picked"),
				untracked: false,
				paths: paths.iter().map(PathBuf::from).collect(),
			}
		}

		/// a repository with every kind of change that a file can have, two files of each kind that takes one name
		fn with_changes_of_every_kind(&self, name: &str) -> PathBuf {
			let folder = self.committed(
				name,
				&[
					("staged", b"1\n"),
					("both", b"1\n2\n3\n"),
					("edited", b"1\n"),
					("gone", b"1\n"),
					("staged gone", b"1\n"),
					("let go", b"1\n"),
					("old", b"one\ntwo\nthree\n"),
					("mode", b"1\n"),
					("link", b"1\n"),
					("other", b"1\n2\n3\n"),
					("other old", b"three\ntwo\none\n"),
					("other gone", b"1\n"),
				],
			);
			let write = |file: &str, content: &str| fs::write(folder.join(file), content).expect("written");
			for file in ["both", "other"] {
				write(file, "staged\n2\n3\n");
			}
			write("staged", "2\n");
			write("new", "new\n");
			write("other new", "new\n");
			self.git(&folder, &["add", "both", "other", "staged", "new", "other new"]);
			for file in ["both", "other"] {
				write(file, "staged\n2\nand more\n");
			}
			write("new", "new\nand more\n");
			write("edited", "no line feed");
			fs::remove_file(folder.join("gone")).expect("removed");
			self.git(&folder, &["rm", "--quiet", "staged gone", "other gone"]);
			self.git(&folder, &["rm", "--quiet", "--cached", "let go"]);
			write("let go", "held by the disk alone\n");
			self.git(&folder, &["mv", "old", "renamed"]);
			self.git(&folder, &["mv", "other old", "other renamed"]);
			let runs = Permissions::from_mode(0o755);
			fs::set_permissions(folder.join("mode"), runs).expect("a mode");
			fs::remove_file(folder.join("link")).expect("removed");
			symlink("staged", folder.join("link")).expect("a link");
			write("unknown", "x\n");
			write("other unknown", "x\n");
			fs::create_dir(folder.join("sub")).expect("a folder");
			write("sub/-strange *\nname", "x\n");
			folder
		}

		/// the lines of git's own status, sorted, which say of every file what is staged and what is not
		fn changes(&self, folder: &Path) -> Vec<String> {
			let status = ["status", "--porcelain", "--no-renames", "-uall"];
			let status = self.text(folder, &status);
			let mut lines = status.lines().map(String::from).collect::<Vec<_>>();
			lines.sort();
			lines
		}

		/// the files that a stash holds
		fn stashed(&self, folder: &Path) -> Vec<String> {
			let show = ["stash", "show", "--name-status", "--no-renames", "-u"];
			let shown = self.text(folder, &show);
			shown.lines().map(String::from).collect()
		}
	}

	#[test]
	fn save_stash_test_picked_files_go_every_other_one_stays_and_undo_brings_back_the_index_too() {
		// each with what git's status says about it, which is what must be gone, and what the stash holds
		let kinds = [
			(vec!["staged"], vec!["M  staged"], vec!["M\tstaged"]),
			(vec!["both"], vec!["MM both"], vec!["M\tboth"]),
			(vec!["edited"], vec![" M edited"], vec!["M\tedited"]),
			(vec!["gone"], vec![" D gone"], vec!["D\tgone"]),
			(vec!["staged gone"], vec!["D  \"staged gone\""], vec!["D\tstaged gone"]),
			(vec!["new"], vec!["AM new"], vec!["A\tnew"]),
			(vec!["old", "renamed"], vec!["A  renamed", "D  old"], vec!["A\trenamed", "D\told"]),
			(vec!["mode"], vec![" M mode"], vec!["M\tmode"]),
			(vec!["link"], vec![" T link"], vec!["T\tlink"]),
			(vec!["unknown"], vec!["?? unknown"], vec!["A\tunknown"]),
			(
				vec!["both", "unknown", "old", "renamed", "gone"],
				vec![" D gone", "?? unknown", "A  renamed", "D  old", "MM both"],
				vec!["A\trenamed", "A\tunknown", "D\tgone", "D\told", "M\tboth"],
			),
		];
		let sandbox = Sandbox::new();
		for (number, (paths, gone, held)) in kinds.into_iter().enumerate() {
			let folder = sandbox.with_changes_of_every_kind(&format!("kind {number}"));
			let start = sandbox.snapshot(&folder);
			let mut expected = sandbox.changes(&folder);
			expected.retain(|line| !gone.contains(&line.as_str()));
			assert_eq!(sandbox.changes(&folder).len(), expected.len() + gone.len(), "{paths:?}");
			let saved = sandbox.apply(&folder, Sandbox::putting_aside(&paths));
			assert!(matches!(saved, Ok(Done::Stashed(_))), "{paths:?}: {saved:?}");
			assert_eq!(sandbox.changes(&folder), expected, "{paths:?}");
			let mut stashed = sandbox.stashed(&folder);
			stashed.sort();
			assert_eq!(stashed, held, "{paths:?}");
			assert_eq!(sandbox.stashes(&folder)[0].message, "On main: picked");
			// what stays was not written anew either: the staged part, the part on top of it and the bytes
			let part = |options: &[&'static str]| sandbox.text(&folder, options);
			assert_eq!(part(&["show", ":other"]), "staged\n2\n3");
			assert_eq!(fs::read(folder.join("other")).ok(), Some(b"staged\n2\nand more\n".to_vec()));
			let undone = sandbox.apply(&folder, Action::Undo(None));
			assert!(matches!(undone, Ok(Done::Undone(_))), "{paths:?}: {undone:?}");
			assert_eq!(sandbox.snapshot(&folder), start, "{paths:?}");
			assert_eq!(sandbox.stashes(&folder), []);
		}
	}

	#[test]
	fn save_stash_test_app_killed_after_any_command_that_clears_picked_files_loses_nothing() {
		// a git that never answers anymore after so many commands that write, which is when the app is killed
		let dies = "here=\"${0%/*}\"\nif [ -e \"$here/dead\" ]; then exec sleep 20; fi\n[ -e \"$here/left\" ] || exec git \"$@\"\ngit \"$@\"\nexit=$?\ncase \" $* \" in *' stash push '*|*' reset '*|*' restore '*)\nread -r left < \"$here/left\"\nif [ \"$left\" -le 1 ]; then : > \"$here/dead\"; exec sleep 20; fi\necho $((left - 1)) > \"$here/left\";; esac\nexit $exit";
		let picked = ["both", "gone", "staged gone", "let go", "new", "old", "renamed", "unknown"];
		// the other files are taken out of the index of the app, and then come the stash, my index and what is gone
		for count in 1..=5 {
			let sandbox = Sandbox::with_program(dies);
			let folder = sandbox.with_changes_of_every_kind("killed");
			let start = sandbox.snapshot(&folder);
			let left = sandbox.root().join("left");
			fs::write(&left, format!("{count}\n")).expect("written");
			let killed = sandbox.is_cut_off(&folder, Sandbox::putting_aside(&picked));
			assert_eq!(killed, count < 5, "{count}");
			fs::remove_file(&left).expect("removed");
			let undone = sandbox.apply(&folder, Action::Undo(None));
			let now = sandbox.snapshot(&folder);
			let stashes = sandbox.stashes(&folder).len();
			match undone {
				// nothing had happened to me yet, or everything had
				Ok(_) => assert_eq!((&now, stashes), (&start, 0), "{count}"),
				// how far it came is not written down, so the stash that has the files is mine to apply, and the
				// refusal names the exact copies where there are some
				Err(GitError::UndoInterrupted(_)) => assert_eq!(stashes, 1, "{count}"),
				Err(GitError::CopiesKept { refusal, .. }) if matches!(*refusal, GitError::UndoInterrupted(_)) => {
					assert_eq!(stashes, 1, "{count}")
				}
				refused => panic!("{count}: {refused:?}"),
			}
			for (path, held) in &start.files {
				let name = path.to_str().expect("a plain name");
				if now.files.get(path) == Some(held) {
					continue;
				}
				assert!(picked.contains(&name), "{count}: {name}");
				let stashed = ["stash@{0}", "stash@{0}^3"].iter().any(|part| {
					let show = Invocation::git(Effect::Reads, &folder, &["show"]);
					let show = show.operand(format!("{part}:{name}")).expect("no option");
					let content = sandbox.run(show).output;
					!content.is_empty() && held.starts_with(&content)
				});
				assert!(stashed, "{count}: {name}");
			}
		}
	}

	#[test]
	fn save_stash_test_picked_file_that_the_index_let_go_of_comes_back_as_it_was() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_changes_of_every_kind("let go");
		let start = sandbox.snapshot(&folder);
		let saved = sandbox.apply(&folder, Sandbox::putting_aside(&["let go"]));
		assert!(matches!(saved, Ok(Done::Stashed(_))), "{saved:?}");
		assert_eq!(fs::read(folder.join("let go")).ok(), Some(b"1\n".to_vec()), "the file is as the commit has it");
		let changes = sandbox.changes(&folder);
		assert!(!changes.iter().any(|line| line.contains("let go")), "{changes:?}");
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert!(matches!(undone, Ok(Done::Undone(_))), "{undone:?}");
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn save_stash_test_picked_name_that_git_could_read_as_something_else_takes_only_that_file() {
		let sandbox = Sandbox::new();
		let names = ["*", "-dash", ":(top)file", "caf\u{e9} \u{1f41f}", "two\nlines", " space "];
		for (number, name) in names.into_iter().enumerate() {
			for is_known in [true, false] {
				let folder = sandbox.committed(&format!("name {number} {is_known}"), &[("file", b"1\n")]);
				if is_known {
					sandbox.commit(&folder, name, "1\n");
				}
				fs::write(folder.join("file"), "2\n").expect("written");
				fs::write(folder.join(name), "2\n").expect("written");
				let start = sandbox.snapshot(&folder);
				let saved = sandbox.apply(&folder, Sandbox::putting_aside(&[name]));
				assert!(matches!(saved, Ok(Done::Stashed(_))), "{name:?}: {saved:?}");
				assert_eq!(sandbox.changes(&folder), [" M file"], "{name:?}");
				let undone = sandbox.apply(&folder, Action::Undo(None));
				assert!(matches!(undone, Ok(Done::Undone(_))), "{name:?}: {undone:?}");
				assert_eq!(sandbox.snapshot(&folder), start, "{name:?}");
			}
		}
	}

	#[test]
	fn save_stash_test_picked_file_whose_line_ends_git_converts_comes_back_byte_for_byte() {
		let sandbox = Sandbox::new();
		let folder = sandbox
			.committed("line ends", &[(".gitattributes", b"* text=auto eol=crlf\n"), ("file", b"1\n2\n"), ("other", b"1\n")]);
		// one line end is not the one that git would write
		fs::write(folder.join("file"), "1\r\nmine\n").expect("written");
		fs::write(folder.join("other"), "mine\r\n").expect("written");
		let start = sandbox.snapshot(&folder);
		let saved = sandbox.apply(&folder, Sandbox::putting_aside(&["file"]));
		assert!(matches!(saved, Ok(Done::Stashed(_))), "{saved:?}");
		assert_eq!(sandbox.changes(&folder), [" M other"]);
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert!(matches!(undone, Ok(Done::Undone(_))), "{undone:?}");
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn save_stash_test_picked_files_in_a_merge_leave_it_waiting_and_a_conflict_is_refused_by_git() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("merge", &[("file", b"1\n"), ("mine", b"1\n")]);
		sandbox.git(&folder, &["switch", "--quiet", "--create", "side"]);
		sandbox.commit(&folder, "theirs", "1\n");
		sandbox.commit(&folder, "file", "side\n");
		sandbox.git(&folder, &["switch", "--quiet", "main"]);
		sandbox.commit(&folder, "file", "main\n");
		let merge = Invocation::git(Effect::Writes, &folder, &["merge", "--quiet", "side"]);
		assert!(!sandbox.run(merge).succeeded());
		fs::write(folder.join("mine"), "2\n").expect("written");
		let start = sandbox.snapshot(&folder);
		let refused = sandbox.apply(&folder, Sandbox::putting_aside(&["mine"]));
		assert!(matches!(refused, Err(GitError::Refused(_))), "{refused:?}");
		assert_eq!(sandbox.snapshot(&folder), start);
		assert_eq!(sandbox.stashes(&folder), []);
		fs::write(folder.join("file"), "solved\n").expect("written");
		sandbox.git(&folder, &["add", "file"]);
		let start = sandbox.snapshot(&folder);
		let saved = sandbox.apply(&folder, Sandbox::putting_aside(&["mine"]));
		assert!(matches!(saved, Ok(Done::Stashed(_))), "{saved:?}");
		assert_eq!(sandbox.changes(&folder), ["A  theirs", "M  file"]);
		assert!(folder.join(".git/MERGE_HEAD").exists());
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert!(matches!(undone, Ok(Done::Undone(_))), "{undone:?}");
		assert_eq!(sandbox.snapshot(&folder), start);
		assert!(folder.join(".git/MERGE_HEAD").exists());
	}

	#[test]
	fn put_stashes_back_test_picked_files_come_back_beside_what_was_staged_and_edited_since() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_changes_of_every_kind("since");
		let saved = sandbox.apply(&folder, Sandbox::putting_aside(&["both", "unknown"]));
		assert!(matches!(saved, Ok(Done::Stashed(_))), "{saved:?}");
		fs::write(folder.join("other"), "since\n").expect("written");
		sandbox.git(&folder, &["add", "other", "other unknown"]);
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert!(matches!(undone, Ok(Done::Undone(_))), "{undone:?}");
		assert_eq!(sandbox.text(&folder, &["show", ":both"]), "staged\n2\n3");
		assert_eq!(fs::read(folder.join("both")).ok(), Some(b"staged\n2\nand more\n".to_vec()));
		assert_eq!(sandbox.text(&folder, &["show", ":other"]), "since");
		assert!(folder.join("unknown").exists());
		// an edit of a picked file itself is not written over
		let saved = sandbox.apply(&folder, Sandbox::putting_aside(&["both"]));
		assert!(matches!(saved, Ok(Done::Stashed(_))), "{saved:?}");
		fs::write(folder.join("both"), "mine since\n").expect("written");
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert!(matches!(undone, Err(GitError::UndoStale(_))), "{undone:?}");
		assert_eq!(fs::read(folder.join("both")).ok(), Some(b"mine since\n".to_vec()));
		assert_eq!(sandbox.stashes(&folder).len(), 1);
	}

	#[test]
	fn save_stash_test_picked_repository_of_its_own_and_a_file_that_is_gone_since_change_nothing() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_work("own");
		sandbox.git(&folder, &["init", "--quiet", "nested"]);
		sandbox.commit(&folder.join("nested"), "file", "1\n");
		let start = sandbox.snapshot(&folder);
		for paths in [["nested/"], ["nowhere"]] {
			let saved = sandbox.apply(&folder, Sandbox::putting_aside(&paths));
			assert_eq!(saved, Ok(Done::NothingStashed), "{paths:?}");
			assert_eq!(sandbox.snapshot(&folder), start);
			assert_eq!(sandbox.stashes(&folder), []);
		}
	}

	#[test]
	fn save_stash_test_picked_submodule_on_another_commit_stays_while_the_file_beside_it_goes() {
		for staged in [false, true] {
			let sandbox = Sandbox::new();
			sandbox.committed("inner", &[("file", b"1\n")]);
			let folder = sandbox.committed("outer", &[("file", b"1\n")]);
			sandbox.git(&folder, &["config", "--global", "protocol.file.allow", "always"]);
			sandbox.git(&folder, &["submodule", "--quiet", "add", "../inner", "inner"]);
			sandbox.git(&folder, &["commit", "--quiet", "--message=a submodule"]);
			sandbox.commit(&folder.join("inner"), "file", "2\n");
			fs::write(folder.join("file"), b"mine\n").expect("written");
			if staged {
				sandbox.git(&folder, &["add", "inner", "file"]);
			}
			let moved = if staged { "M  inner" } else { " M inner" };
			let start = sandbox.snapshot(&folder);
			// alone it is nothing that a stash holds, as in a stash of everything
			let alone = sandbox.apply(&folder, Sandbox::putting_aside(&["inner"]));
			assert_eq!(alone, Ok(Done::NothingStashed), "{moved}");
			assert_eq!(sandbox.snapshot(&folder), start, "{moved}");
			assert_eq!(sandbox.stashes(&folder), [], "{moved}");
			// beside a file it stops nothing, and keeps its commit and what is staged of it
			let saved = sandbox.apply(&folder, Sandbox::putting_aside(&["file", "inner"]));
			assert!(matches!(saved, Ok(Done::Stashed(_))), "{moved}: {saved:?}");
			assert_eq!(sandbox.changes(&folder), [moved]);
			assert_eq!(sandbox.stashed(&folder), ["M\tfile"], "{moved}");
			assert_eq!(fs::read(folder.join("inner/file")).ok(), Some(b"2\n".to_vec()), "{moved}");
			let undone = sandbox.apply(&folder, Action::Undo(None));
			assert!(matches!(undone, Ok(Done::Undone(_))), "{moved}: {undone:?}");
			assert_eq!(sandbox.snapshot(&folder), start, "{moved}");
			assert_eq!(sandbox.stashes(&folder), [], "{moved}");
		}
	}

	#[test]
	fn save_stash_test_picked_link_to_a_repository_goes_as_the_link_that_it_is() {
		let sandbox = Sandbox::new();
		// one that took the place of a file, and one that git doesn't know
		for (name, status, held) in [("link", " T link", "T\tlink"), ("fresh", "?? fresh", "A\tfresh")] {
			let inner = sandbox.committed(&format!("inner {name}"), &[("file", b"1\n")]);
			let files: [(&str, &[u8]); 2] = [("link", b"1\n"), ("file", b"1\n")];
			let folder = sandbox.committed(&format!("outer {name}"), &files);
			if name == "link" {
				fs::remove_file(folder.join(name)).expect("removed");
			}
			symlink(&inner, folder.join(name)).expect("a link");
			fs::write(folder.join("file"), b"mine\n").expect("written");
			let start = sandbox.snapshot(&folder);
			assert_eq!(sandbox.changes(&folder), [" M file", status]);
			let mut both = ["M\tfile", held];
			both.sort();
			for (paths, stays, held) in [(&[name][..], &[" M file"][..], &[held][..]), (&[name, "file"], &[], &both)] {
				let saved = sandbox.apply(&folder, Sandbox::putting_aside(paths));
				assert!(matches!(saved, Ok(Done::Stashed(_))), "{paths:?}: {saved:?}");
				assert_eq!(sandbox.changes(&folder), stays, "{paths:?}");
				let mut stashed = sandbox.stashed(&folder);
				stashed.sort();
				assert_eq!(stashed, held, "{paths:?}");
				assert!(!folder.join(name).is_symlink(), "{paths:?}");
				// the repository behind the link is no part of it
				assert_eq!(fs::read(inner.join("file")).ok(), Some(b"1\n".to_vec()));
				let undone = sandbox.apply(&folder, Action::Undo(None));
				assert!(matches!(undone, Ok(Done::Undone(_))), "{paths:?}: {undone:?}");
				assert_eq!(sandbox.snapshot(&folder), start, "{paths:?}");
				assert_eq!(sandbox.stashes(&folder), [], "{paths:?}");
			}
		}
	}

	#[test]
	fn save_stash_test_picked_submodule_that_no_folder_tells_stays_while_the_file_beside_it_goes() {
		// what was done to the submodule, and what git's status says of it then
		let cases: [(&str, &[&str]); 4] = [
			("its folder is gone", &[" D inner"]),
			("another commit is staged and its files are gone", &["M  inner"]),
			("staged as gone", &["?? inner/", "D  inner"]),
			("removed", &["D  inner", "M  .gitmodules"]),
		];
		for (case, stays) in cases {
			let sandbox = Sandbox::new();
			sandbox.committed("inner", &[("file", b"1\n")]);
			let folder = sandbox.committed("outer", &[("file", b"1\n")]);
			sandbox.git(&folder, &["config", "--global", "protocol.file.allow", "always"]);
			sandbox.git(&folder, &["submodule", "--quiet", "add", "../inner", "inner"]);
			sandbox.git(&folder, &["commit", "--quiet", "--message=a submodule"]);
			match case {
				"its folder is gone" => fs::remove_dir_all(folder.join("inner")).expect("removed"),
				"staged as gone" => {
					sandbox.git(&folder, &["rm", "--quiet", "--cached", "inner"]);
				}
				"removed" => {
					sandbox.git(&folder, &["rm", "--quiet", "inner"]);
				}
				_ => {
					sandbox.commit(&folder.join("inner"), "file", "2\n");
					sandbox.git(&folder, &["add", "inner"]);
					let deinit = ["submodule", "--quiet", "deinit", "--force", "inner"];
					sandbox.git(&folder, &deinit);
				}
			}
			fs::write(folder.join("file"), b"mine\n").expect("written");
			let start = sandbox.snapshot(&folder);
			let mut changes = [&[" M file"][..], stays].concat();
			changes.sort();
			assert_eq!(sandbox.changes(&folder), changes, "{case}");
			assert_eq!(folder.join("inner/.git").exists(), case == "staged as gone", "{case}");
			// alone it is nothing that a stash holds, as in a stash of everything
			let alone = sandbox.apply(&folder, Sandbox::putting_aside(&["inner"]));
			assert_eq!(alone, Ok(Done::NothingStashed), "{case}");
			assert_eq!(sandbox.snapshot(&folder), start, "{case}");
			assert_eq!(sandbox.stashes(&folder), [], "{case}");
			// beside a file it stops nothing, and keeps what is staged of it
			let saved = sandbox.apply(&folder, Sandbox::putting_aside(&["inner", "file"]));
			assert!(matches!(saved, Ok(Done::Stashed(_))), "{case}: {saved:?}");
			assert_eq!(sandbox.changes(&folder), stays, "{case}");
			assert_eq!(sandbox.stashed(&folder), ["M\tfile"], "{case}");
			let undone = sandbox.apply(&folder, Action::Undo(None));
			assert!(matches!(undone, Ok(Done::Undone(_))), "{case}: {undone:?}");
			assert_eq!(sandbox.snapshot(&folder), start, "{case}");
			assert_eq!(sandbox.stashes(&folder), [], "{case}");
		}
	}

	#[test]
	fn save_stash_test_picked_file_with_nothing_to_take_back_is_refused_late_and_loses_nothing() {
		let sandbox = Sandbox::new();
		// staged and then edited back to what the commit has, and staged as new and then deleted
		for (name, status) in [("file", "MM file"), ("new", "AD new")] {
			let folder = sandbox.committed(&format!("nothing back {name}"), &[("file", b"1\n"), ("other", b"1\n")]);
			fs::write(folder.join(name), b"staged\n").expect("written");
			sandbox.git(&folder, &["add", "--all"]);
			match name {
				"file" => fs::write(folder.join(name), b"1\n").expect("written"),
				_ => fs::remove_file(folder.join(name)).expect("removed"),
			}
			fs::write(folder.join("other"), b"mine\n").expect("written");
			let start = sandbox.snapshot(&folder);
			assert_eq!(sandbox.changes(&folder), [" M other", status]);
			// git has made its stash by the time it finds no change to take out of the files, and says no then
			let refused = sandbox.apply(&folder, Sandbox::putting_aside(&[name]));
			assert!(matches!(refused, Err(GitError::Refused(_))), "{name}: {refused:?}");
			assert_eq!(sandbox.stashes(&folder).len(), 1, "{name}");
			assert_eq!(sandbox.snapshot(&folder), start, "{name}");
			let undone = sandbox.apply(&folder, Action::Undo(None));
			assert!(matches!(undone, Ok(Done::Undone(_))), "{name}: {undone:?}");
			assert_eq!(sandbox.snapshot(&folder), start, "{name}");
			assert_eq!(sandbox.stashes(&folder), [], "{name}");
		}
	}

	#[test]
	fn save_stash_test_picked_files_in_a_linked_worktree_and_with_long_hashes() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("linked", &[("file", b"1\n"), ("other", b"1\n")]);
		sandbox.git(&folder, &["worktree", "add", "--quiet", "../beside"]);
		let long = sandbox.root().join("long");
		fs::create_dir(&long).expect("a folder");
		sandbox.git(&long, &["init", "--quiet", "--object-format=sha256"]);
		for file in ["file", "other"] {
			sandbox.commit(&long, file, "1\n");
		}
		for folder in [folder.with_file_name("beside"), long] {
			for file in ["file", "other"] {
				fs::write(folder.join(file), "2\n").expect("written");
			}
			sandbox.git(&folder, &["add", "--all"]);
			let start = sandbox.snapshot(&folder);
			let opened = Repository::open(&folder, Arc::clone(sandbox.runner()), &[]);
			let repository = smol::block_on(opened).expect("a repository");
			let apply = |action| smol::block_on(repository.clone().apply(action));
			let saved = apply(Sandbox::putting_aside(&["file"]));
			assert!(matches!(saved, Ok(Done::Stashed(_))), "{saved:?}");
			assert_eq!(sandbox.changes(&folder), ["M  other"]);
			let undone = apply(Action::Undo(None));
			assert!(matches!(undone, Ok(Done::Undone(_))), "{undone:?}");
			assert_eq!(sandbox.snapshot(&folder), start);
		}
	}

	#[test]
	fn save_stash_test_picked_file_named_as_a_folder_that_is_gone_takes_the_folder_along_as_git_does() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("a folder before");
		fs::create_dir(folder.join("name")).expect("a folder");
		sandbox.commit(&folder, "name/inside", "1\n");
		sandbox.commit(&folder, "other", "1\n");
		fs::remove_dir_all(folder.join("name")).expect("removed");
		fs::write(folder.join("name"), "mine\n").expect("written");
		fs::write(folder.join("other"), "mine\n").expect("written");
		let start = sandbox.snapshot(&folder);
		assert_eq!(sandbox.changes(&folder), [" D name/inside", " M other", "?? name"]);
		let saved = sandbox.apply(&folder, Sandbox::putting_aside(&["name"]));
		assert!(matches!(saved, Ok(Done::Stashed(_))), "{saved:?}");
		// no commit holds a file and a folder of one name, so git puts aside that the folder went with the file
		// that took its place, as `git stash push --include-untracked -- name` does, and the folder is back
		assert_eq!(sandbox.changes(&folder), [" M other"]);
		let mut stashed = sandbox.stashed(&folder);
		stashed.sort();
		assert_eq!(stashed, ["A\tname", "D\tname/inside"]);
		assert_eq!(fs::read(folder.join("name/inside")).ok(), Some(b"1\n".to_vec()));
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert!(matches!(undone, Ok(Done::Undone(_))), "{undone:?}");
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn save_stash_test_picked_file_staged_with_the_folder_it_replaced_takes_the_folder_along_and_comes_back() {
		let sandbox = Sandbox::new();
		// the file of the folder is deleted, or moved to another name, and the file in its place is staged, or
		// edited once more since
		for (moved, edited) in [(None, false), (Some("moved"), false), (None, true)] {
			let folder = sandbox.repository(&format!("staged over {moved:?} {edited}"));
			fs::create_dir(folder.join("name")).expect("a folder");
			sandbox.commit(&folder, "name/inside", "1\n");
			sandbox.commit(&folder, "other", "1\n");
			if let Some(moved) = moved {
				fs::rename(folder.join("name/inside"), folder.join(moved)).expect("moved");
			}
			fs::remove_dir_all(folder.join("name")).expect("removed");
			fs::write(folder.join("name"), "mine\n").expect("written");
			fs::write(folder.join("other"), "mine\n").expect("written");
			sandbox.git(&folder, &["add", "--all"]);
			if edited {
				fs::write(folder.join("name"), "mine\nand more\n").expect("written");
			}
			let start = sandbox.snapshot(&folder);
			let saved = sandbox.apply(&folder, Sandbox::putting_aside(&["name"]));
			assert!(matches!(saved, Ok(Done::Stashed(_))), "{moved:?}: {saved:?}");
			let mut stashed = sandbox.stashed(&folder);
			stashed.sort();
			assert_eq!(stashed, ["A\tname", "D\tname/inside"], "{moved:?} {edited}");
			assert_eq!(sandbox.stashes(&folder).len(), 1, "{moved:?} {edited}");
			assert_eq!(fs::read(folder.join("name/inside")).ok(), Some(b"1\n".to_vec()));
			// the new name of a moved file was not picked, and stays staged
			let stays = moved.map(|moved| format!("A  {moved}"));
			let left = stays.into_iter().chain([String::from("M  other")]);
			assert_eq!(sandbox.changes(&folder), left.collect::<Vec<_>>());
			let undone = sandbox.apply(&folder, Action::Undo(None));
			assert!(matches!(undone, Ok(Done::Undone(_))), "{moved:?}: {undone:?}");
			assert_eq!(sandbox.snapshot(&folder), start, "{moved:?} {edited}");
			assert_eq!(sandbox.stashes(&folder), [], "{moved:?} {edited}");
		}
	}

	#[test]
	fn save_stash_test_picked_untracked_file_over_a_folder_whose_removal_is_staged_goes_and_comes_back() {
		let sandbox = Sandbox::new();
		// what is staged below the name is that its file went, and in the second round one more that is new
		for adds in [false, true] {
			let folder = sandbox.repository(&format!("staged below {adds}"));
			fs::create_dir(folder.join("name")).expect("a folder");
			sandbox.commit(&folder, "name/inside", "1\n");
			sandbox.commit(&folder, "other", "1\n");
			sandbox.git(&folder, &["rm", "--quiet", "-r", "name"]);
			if adds {
				fs::create_dir(folder.join("name")).expect("a folder");
				fs::write(folder.join("name/new"), "nowhere else\n").expect("written");
				sandbox.git(&folder, &["add", "name/new"]);
				fs::remove_dir_all(folder.join("name")).expect("removed");
			}
			fs::write(folder.join("name"), "mine\n").expect("written");
			fs::write(folder.join("other"), "mine\n").expect("written");
			let start = sandbox.snapshot(&folder);
			let saved = sandbox.apply(&folder, Sandbox::putting_aside(&["name"]));
			assert!(matches!(saved, Ok(Done::Stashed(_))), "{adds}: {saved:?}");
			assert_eq!(sandbox.changes(&folder), [" M other"], "{adds}");
			assert_eq!(fs::read(folder.join("name/inside")).ok(), Some(b"1\n".to_vec()), "{adds}");
			let undone = sandbox.apply(&folder, Action::Undo(None));
			assert!(matches!(undone, Ok(Done::Undone(_))), "{adds}: {undone:?}");
			assert_eq!(sandbox.snapshot(&folder), start, "{adds}");
			assert_eq!(sandbox.stashes(&folder), [], "{adds}");
		}
	}

	#[test]
	fn save_stash_test_picked_file_that_moved_into_a_folder_of_its_name_goes_and_comes_back() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("into a folder", &[("name", b"1\n"), ("other", b"1\n")]);
		fs::remove_file(folder.join("name")).expect("removed");
		fs::create_dir(folder.join("name")).expect("a folder");
		fs::write(folder.join("name/index"), "1\n").expect("written");
		fs::write(folder.join("other"), "mine\n").expect("written");
		sandbox.git(&folder, &["add", "--all"]);
		let start = sandbox.snapshot(&folder);
		assert_eq!(sandbox.changes(&folder), ["A  name/index", "D  name", "M  other"]);
		// both names of the one row, and no other file is in the folder
		let saved = sandbox.apply(&folder, Sandbox::putting_aside(&["name", "name/index"]));
		assert!(matches!(saved, Ok(Done::Stashed(_))), "{saved:?}");
		assert_eq!(sandbox.changes(&folder), ["M  other"]);
		assert_eq!(fs::read(folder.join("name")).ok(), Some(b"1\n".to_vec()));
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert!(matches!(undone, Ok(Done::Undone(_))), "{undone:?}");
		assert_eq!(sandbox.snapshot(&folder), start);
		assert_eq!(sandbox.stashes(&folder), []);
	}

	#[test]
	fn save_stash_test_picked_file_renamed_in_its_letters_alone_goes_and_comes_back() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("letters picked", &[("README", b"1\n"), ("other", b"1\n")]);
		sandbox.git(&folder, &["mv", "README", "readme"]);
		fs::write(folder.join("other"), "2\n").expect("written");
		let start = sandbox.snapshot(&folder);
		let saved = sandbox.apply(&folder, Sandbox::putting_aside(&["README", "readme"]));
		assert!(matches!(saved, Ok(Done::Stashed(_))), "{saved:?}");
		assert_eq!(sandbox.changes(&folder), [" M other"]);
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert!(matches!(undone, Ok(Done::Undone(_))), "{undone:?}");
		assert_eq!(sandbox.snapshot(&folder), start);
		assert_eq!(sandbox.stashes(&folder), []);
	}

	#[test]
	fn save_stash_test_staged_file_beside_a_picked_one_in_a_folder_that_took_the_name_of_a_file_is_not_lost() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("a file before", &[("name", b"1\n")]);
		fs::remove_file(folder.join("name")).expect("removed");
		fs::create_dir(folder.join("name")).expect("a folder");
		for file in ["name/one", "name/two"] {
			fs::write(folder.join(file), "mine\n").expect("written");
		}
		sandbox.git(&folder, &["add", "--all"]);
		let start = sandbox.snapshot(&folder);
		let picked = Sandbox::putting_aside(&["name", "name/one"]);
		// git can't have both the file of the commit and what stays of the folder, so a no is an answer as well
		match sandbox.apply(&folder, picked) {
			Ok(_) => assert_eq!(fs::read(folder.join("name/two")).ok(), Some(b"mine\n".to_vec()), "the file was not picked"),
			Err(_) => assert_eq!(sandbox.snapshot(&folder), start),
		}
	}

	#[test]
	fn picked_test_staged_file_that_was_not_picked_below_a_name_that_comes_back_as_a_file_is_named() {
		let sandbox = Sandbox::new();
		// with the folder on disk, where the file would go, and without it, where what is staged of it would
		for on_disk in [true, false] {
			let folder = sandbox.committed(&format!("below {on_disk}"), &[("name", b"1\n")]);
			fs::remove_file(folder.join("name")).expect("removed");
			fs::create_dir(folder.join("name")).expect("a folder");
			fs::write(folder.join("name/two"), "mine\n").expect("written");
			sandbox.git(&folder, &["add", "--all"]);
			if !on_disk {
				fs::remove_dir_all(folder.join("name")).expect("removed");
			}
			let start = sandbox.snapshot(&folder);
			let refused = sandbox.apply(&folder, Sandbox::putting_aside(&["name"]));
			assert_eq!(refused, Err(GitError::UntrackedInTheWay(PathBuf::from("name/two"))), "{on_disk}");
			assert_eq!(sandbox.snapshot(&folder), start, "{on_disk}");
			assert_eq!(sandbox.stashes(&folder), [], "{on_disk}");
			assert_eq!(sandbox.text(&folder, &["show", ":name/two"]), "mine");
		}
	}

	#[test]
	fn put_stashes_back_test_folder_that_took_the_name_of_a_file_is_back_with_every_file() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("a file before", &[("name", b"1\n")]);
		fs::remove_file(folder.join("name")).expect("removed");
		fs::create_dir(folder.join("name")).expect("a folder");
		for file in ["name/one", "name/two"] {
			fs::write(folder.join(file), "mine\n").expect("written");
		}
		sandbox.git(&folder, &["add", "--all"]);
		let start = sandbox.snapshot(&folder);
		let picked = Sandbox::putting_aside(&["name", "name/one"]);
		if sandbox.apply(&folder, picked).is_ok() {
			let undone = sandbox.apply(&folder, Action::Undo(None));
			assert!(matches!(undone, Ok(Done::Undone(_))), "{undone:?}");
		}
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn put_stashes_back_test_staged_submodule_that_git_is_told_to_pass_over_is_staged_again() {
		let mut changed = Vec::new();
		// before 2.98 git brings back what was staged as a patch, which leaves such a submodule out
		for git in ["git", "/usr/bin/git"] {
			let sandbox = Sandbox::with_git(PathBuf::from(git));
			let folder = sandbox.holding_a_submodule("passed over");
			let inner = folder.join("inner");
			sandbox.commit(&inner, "file", "newer\n");
			sandbox.git(&folder, &["add", "--all"]);
			fs::write(folder.join("beside"), b"staged\n").expect("written");
			sandbox.git(&folder, &["add", "--all"]);
			sandbox.git(&folder, &["config", "submodule.inner.ignore", "all"]);
			let staged = || sandbox.text(&folder, &["ls-files", "--stage"]);
			let start = staged();
			let saved = sandbox.apply(&folder, Sandbox::save("", false));
			assert!(matches!(saved, Ok(Done::Stashed(_))), "{saved:?}");
			let undone = sandbox.apply(&folder, Action::Undo(None));
			if staged() != start {
				changed.push(format!("{git}: {undone:?}\n{start}\n{}", staged()));
			}
		}
		assert_eq!(changed, Vec::<String>::new());
	}

	#[test]
	fn put_stashes_back_test_file_whose_name_has_an_accent_of_two_signs_comes_back() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_accent_in_a_name("accent in a stash", b"");
		fs::write(folder.join("cafe\u{301}.txt"), b"mine\n").expect("written");
		let start = sandbox.snapshot(&folder);
		let saved = sandbox.apply(&folder, Sandbox::save("", false));
		assert!(matches!(saved, Ok(Done::Stashed(_))), "{saved:?}");
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Save stash"))));
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn undo_test_save_of_a_new_link_whose_stash_was_dropped_in_a_terminal_never_counts_as_undone() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("link", &[("file", b"1\n")]);
		symlink("nowhere", folder.join("link")).expect("a link");
		let save = Action::SaveStash { message: String::from("aside"), untracked: true, paths: Vec::new() };
		sandbox.apply(&folder, save).expect("a stash");
		assert!(folder.join("link").symlink_metadata().is_err());
		sandbox.git(&folder, &["stash", "drop", "--quiet"]);
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Err(GitError::UndoStale(String::from("Save stash"))));
	}

	#[test]
	fn undo_test_save_of_a_new_link_counts_as_undone_only_with_the_link_that_was_saved() {
		for (leads_to, expected) in [
			("nowhere", Ok(Done::Undone(String::from("Save stash")))),
			("elsewhere", Err(GitError::UndoStale(String::from("Save stash")))),
		] {
			let sandbox = Sandbox::new();
			let folder = sandbox.committed("link", &[("file", b"1\n")]);
			symlink("nowhere", folder.join("link")).expect("a link");
			let save = Action::SaveStash { message: String::from("aside"), untracked: true, paths: Vec::new() };
			sandbox.apply(&folder, save).expect("a stash");
			sandbox.git(&folder, &["stash", "drop", "--quiet"]);
			symlink(leads_to, folder.join("link")).expect("a link");
			let undone = sandbox.apply(&folder, Action::Undo(None));
			assert_eq!(undone, expected, "{leads_to}");
		}
	}

	#[test]
	fn undo_test_save_of_a_file_that_the_index_let_go_of_and_nobody_edited_works_at_the_first_try() {
		for paths in [&[][..], &["let go", "file"]] {
			let sandbox = Sandbox::new();
			let folder = sandbox.committed("kept", &[("let go", b"1\n"), ("file", b"1\n")]);
			sandbox.git(&folder, &["rm", "--quiet", "--cached", "let go"]);
			fs::write(folder.join("file"), b"2\n").expect("written");
			let start = sandbox.snapshot(&folder);
			let save = Action::SaveStash {
				message: String::from("put aside"),
				untracked: true,
				paths: paths.iter().map(PathBuf::from).collect(),
			};
			let saved = sandbox.apply(&folder, save);
			assert!(matches!(saved, Ok(Done::Stashed(_))), "{paths:?}: {saved:?}");
			let undone = sandbox.apply(&folder, Action::Undo(None));
			assert_eq!(undone, Ok(Done::Undone(String::from("Save stash"))), "{paths:?}");
			assert_eq!(sandbox.snapshot(&folder), start);
		}
	}

	#[test]
	fn undo_test_save_beside_a_tracked_name_with_an_accent_of_two_signs_works_at_the_first_try() {
		for edits in [&["page.txt"][..], &["page.txt", "cafe\u{301}.txt"]] {
			let sandbox = Sandbox::new();
			let folder = sandbox.with_accent_in_a_name("accent", b"");
			for name in edits {
				fs::write(folder.join(name), b"mine\n").expect("written");
			}
			let start = sandbox.snapshot(&folder);
			// git on a mac lists the file once more under the name with one sign, as one that it doesn't track
			let save = Action::SaveStash { message: String::from("put aside"), untracked: true, paths: Vec::new() };
			let saved = sandbox.apply(&folder, save);
			assert!(matches!(saved, Ok(Done::Stashed(_))), "{edits:?}: {saved:?}");
			let undone = sandbox.apply(&folder, Action::Undo(None));
			assert_eq!(undone, Ok(Done::Undone(String::from("Save stash"))), "{edits:?}");
			assert_eq!(sandbox.snapshot(&folder), start, "{edits:?}");
		}
	}

	#[test]
	fn undo_test_save_of_a_link_below_a_folder_that_became_a_link_to_another_one_loses_nothing() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("folder that became a link");
		for (name, target) in [("y", "committed"), ("x", "mine")] {
			fs::create_dir_all(folder.join(name).join("e")).expect("a folder");
			symlink(target, folder.join(name).join("e/l")).expect("a link");
			if name == "y" {
				sandbox.git(&folder, &["add", "--all"]);
				sandbox.git(&folder, &["commit", "--quiet", "--message=y"]);
			}
		}
		let save = Action::SaveStash { message: String::from("put aside"), untracked: true, paths: Vec::new() };
		let saved = sandbox.apply(&folder, save);
		assert!(matches!(saved, Ok(Done::Stashed(_))), "{saved:?}");
		fs::remove_dir_all(folder.join("x")).ok();
		symlink("y", folder.join("x")).expect("a link");
		let left = sandbox.snapshot(&folder);
		// `x/e/l` leads to the link that is committed now, which is no other spelling of it
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(undone, Err(GitError::UntrackedInTheWay(PathBuf::from("x"))));
		// the stash is the only place that says where my own link led
		assert_eq!(sandbox.snapshot(&folder), left);
	}

	#[test]
	fn undo_test_half_an_apply_of_a_file_that_the_index_let_go_of_is_taken_back() {
		let sandbox = Sandbox::new();
		let rules: (&str, &[u8]) = (".gitattributes", b"\n");
		let folder = sandbox.committed("kept", &[("let go", b"1\n"), rules]);
		sandbox.git(&folder, &["rm", "--quiet", "--cached", "let go"]);
		// rules among the files have the undo write in two rounds
		fs::write(folder.join(".gitattributes"), b"*.txt text\n").expect("written");
		fs::write(folder.join("let go"), b"mine\n").expect("written");
		let save = Action::SaveStash { message: String::from("put aside"), untracked: true, paths: Vec::new() };
		sandbox.apply(&folder, save).expect("saved");
		let start = sandbox.snapshot(&folder);
		let apply =
			Action::ApplyStash { stash: sandbox.text(&folder, &["rev-parse", "refs/stash"]), staged: true, delete: false };
		// git stages the removal and then stops at the file itself, which has the committed content again
		let applied = sandbox.apply(&folder, apply);
		assert!(matches!(applied, Err(GitError::Refused(_))), "{applied:?}");
		assert_ne!(sandbox.snapshot(&folder), start);
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(undone, Ok(Done::Undone(String::from("Apply stash"))));
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn picked_test_file_that_was_not_picked_in_the_place_of_the_folder_of_a_picked_one_is_named() {
		for is_staged in [true, false] {
			let sandbox = Sandbox::new();
			let folder = sandbox.committed("above", &[("file", b"1\n")]);
			fs::create_dir_all(folder.join("name/deep")).expect("folders");
			sandbox.commit(&folder, "name/deep/one", "1\n");
			fs::remove_dir_all(folder.join("name")).expect("removed");
			fs::write(folder.join("name"), "nowhere else\n").expect("written");
			if is_staged {
				sandbox.git(&folder, &["add", "--all"]);
			}
			let start = sandbox.snapshot(&folder);
			let refused = sandbox.apply(&folder, Sandbox::putting_aside(&["name/deep/one"]));
			assert_eq!(refused, Err(GitError::UntrackedInTheWay(PathBuf::from("name"))), "{is_staged}");
			assert_eq!(sandbox.snapshot(&folder), start, "{is_staged}");
			assert_eq!(sandbox.stashes(&folder), [], "{is_staged}");
		}
	}

	#[test]
	fn bring_back_test_file_of_a_folder_that_took_the_name_of_a_deleted_file_is_back() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("a file before", &[("name", b"1\n")]);
		fs::remove_file(folder.join("name")).expect("removed");
		fs::create_dir(folder.join("name")).expect("a folder");
		fs::write(folder.join("name/one"), "mine\n").expect("written");
		let start = sandbox.snapshot(&folder);
		let saved = sandbox.apply(&folder, Sandbox::putting_aside(&["name/one"]));
		assert!(matches!(saved, Ok(Done::Stashed(_))), "{saved:?}");
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert!(matches!(undone, Ok(Done::Undone(_))), "{undone:?}");
		assert_eq!(sandbox.snapshot(&folder), start);
		assert_eq!(sandbox.stashes(&folder), []);
	}

	#[test]
	fn only_copied_test_save_whose_stash_is_still_listed_names_the_copy_of_bytes_that_the_stash_lacks() {
		for (attributes, is_named) in [("*.txt text=auto\n", true), ("\n", false)] {
			let sandbox = Sandbox::new();
			let files: [(&str, &[u8]); 2] = [("page.txt", b"1\n"), (".gitattributes", attributes.as_bytes())];
			let folder = sandbox.committed("line ends", &files);
			fs::write(folder.join("page.txt"), "1\r\nmine\r\n").expect("written");
			assert!(sandbox.apply(&folder, Sandbox::save("", true)).is_ok());
			sandbox.commit(&folder, "page.txt", "since\n");
			let refused = sandbox.apply(&folder, Action::Undo(None));
			let Err(GitError::CopiesKept { files, copies, folder: kept, .. }) = &refused else {
				assert!(!is_named, "{refused:?}");
				continue;
			};
			assert!(is_named, "{refused:?}");
			assert_eq!(files, &[PathBuf::from("page.txt")]);
			let copy = fs::read(kept.join(&copies[0])).expect("a copy");
			assert_eq!(copy, b"1\r\nmine\r\n");
		}
	}

	#[test]
	fn bring_in_test_edit_right_after_a_conflict_was_written_is_not_written_over_by_an_undo() {
		let sandbox = Sandbox::with_program(
			"case \"$*\" in *'stash apply'*) git \"$@\"; code=$?; touch ../wrote; exit $code;; esac\nif [ -e ../wrote ]; then rm ../wrote; sleep 0.02; echo typed since > page; fi\nexec git \"$@\"",
		);
		let folder = sandbox.committed("right after", &[("page", b"1\n")]);
		fs::write(folder.join("page"), "mine\n").expect("written");
		assert!(sandbox.apply(&folder, Sandbox::save("", false)).is_ok());
		let stash = sandbox.newest_stash(&folder);
		sandbox.commit(&folder, "page", "other\n");
		let applied = sandbox.apply(&folder, Sandbox::applying(stash));
		assert!(matches!(applied, Ok(Done::AppliedWithConflicts { .. })), "{applied:?}");
		let typed = || fs::read_to_string(folder.join("page")).expect("readable");
		assert_eq!(typed(), "typed since\n", "nothing was typed meanwhile");
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(typed(), "typed since\n", "{undone:?}");
	}

	#[test]
	fn bring_in_test_file_saved_around_the_moment_git_starts_is_not_written_over_by_an_undo() {
		// saved once the copies are made, or while git runs, where a file that is not in the stash is mine all the same
		for (name, is_changed, is_staged, moment) in [
			("stashed", false, false, "*'gooey/undo/'*'.copies/'*"),
			// only what was staged of it is in the stash
			("indexed", false, false, "*'gooey/undo/'*'.copies/'*"),
			("other", true, false, "*'gooey/undo/'*'.copies/'*"),
			("other", true, false, "*'stash apply'*"),
			("other", true, true, "*'stash apply'*"),
		] {
			let label = format!("{name} {is_changed} {is_staged} {moment}");
			let sandbox = Sandbox::with_program(&format!(
				"case \"$*\" in {moment}) if [ -e ../armed ]; then rm ../armed; echo typed > {name}; fi;; esac\nexec git \"$@\""
			));
			let files: [(&str, &[u8]); 3] = [("indexed", b"1\n"), ("other", b"1\n"), ("stashed", b"1\n")];
			let folder = sandbox.committed("saved", &files);
			fs::write(folder.join("indexed"), "staged\n").expect("written");
			sandbox.git(&folder, &["add", "indexed"]);
			fs::write(folder.join("indexed"), "1\n").expect("written");
			fs::write(folder.join("stashed"), "put aside\n").expect("written");
			assert!(sandbox.apply(&folder, Sandbox::save("", false)).is_ok());
			let stash = sandbox.newest_stash(&folder);
			if is_changed {
				fs::write(folder.join(name), "mine\n").expect("written");
			}
			if is_staged {
				sandbox.git(&folder, &["add", name]);
			}
			fs::write(sandbox.root().join("armed"), "").expect("armed");
			let applied = sandbox.apply(&folder, Action::ApplyStash { stash, staged: name == "indexed", delete: false });
			assert_eq!(Sandbox::read(&folder, name), "typed\n", "{label}");
			let expected = (!is_changed).then_some(&GitError::ChangedSince);
			assert_eq!(applied.as_ref().err(), expected, "{label}");
			let undone = sandbox.apply(&folder, Action::Undo(None));
			assert_eq!(Sandbox::read(&folder, name), "typed\n", "{label}: {applied:?} {undone:?}");
		}
	}

	#[test]
	fn bring_back_test_partly_staged_deletion_beside_a_file_in_its_folder_is_no_change_since() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("partly", &[("name", b"1\n2\n3\n"), ("page", b"1\n")]);
		fs::write(folder.join("name"), "1\n3\n").expect("written");
		sandbox.git(&folder, &["add", "name"]);
		fs::remove_file(folder.join("name")).expect("removed");
		fs::create_dir(folder.join("name")).expect("a folder");
		fs::write(folder.join("name/below"), "mine\n").expect("written");
		fs::write(folder.join("page"), "mine\n").expect("written");
		for picked in [&["name/below"][..], &["name/below", "page"]] {
			let start = sandbox.snapshot(&folder);
			let saved = sandbox.apply(
				&folder,
				Action::SaveStash {
					message: String::new(),
					untracked: true,
					paths: picked.iter().map(PathBuf::from).collect(),
				},
			);
			assert!(matches!(saved, Ok(Done::Stashed(_))), "{saved:?}");
			let undone = sandbox.apply(&folder, Action::Undo(None));
			assert_eq!(undone, Ok(Done::Undone(String::from("Save stash"))), "{picked:?}");
			assert_eq!(sandbox.snapshot(&folder), start, "{picked:?}");
		}
	}

	#[test]
	fn take_stash_out_test_words_of_a_revert_that_had_nothing_to_do_are_no_change_since() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("words", &[("other", b"1\n"), ("page", b"1\n")]);
		sandbox.commit(&folder, "other", "2\n");
		sandbox.commit(&folder, "other", "1\n");
		fs::write(folder.join("page"), "mine\n").expect("written");
		assert!(sandbox.apply(&folder, Sandbox::save("", false)).is_ok());
		let start = sandbox.snapshot(&folder);
		let applied = Action::ApplyStash { stash: sandbox.newest_stash(&folder), staged: false, delete: true };
		let applied = sandbox.apply(&folder, applied);
		assert!(matches!(applied, Ok(Done::Applied(_))), "{applied:?}");
		let nothing = Action::Revert(OsString::from("HEAD~1"), Lands::Committed);
		let nothing = sandbox.apply(&folder, nothing);
		assert!(folder.join(".git/MERGE_MSG").exists(), "{nothing:?}");
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(undone, Ok(Done::Undone(String::from("Apply stash"))));
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn take_stash_out_test_file_that_git_wrote_beside_a_folder_of_its_name_goes_again() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("beside", &[("thing", b"1\n")]);
		fs::write(folder.join("thing"), "mine\n").expect("written");
		assert!(sandbox.apply(&folder, Sandbox::save("", false)).is_ok());
		let stash = sandbox.newest_stash(&folder);
		fs::remove_file(folder.join("thing")).expect("removed");
		fs::create_dir(folder.join("thing")).expect("a folder");
		sandbox.commit(&folder, "thing/x", "theirs\n");
		let start = sandbox.snapshot(&folder);
		let applied = sandbox.apply(&folder, Sandbox::applying(stash));
		assert!(matches!(applied, Ok(Done::AppliedWithConflicts { .. })), "{applied:?}");
		assert_ne!(sandbox.snapshot(&folder).files, start.files);
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(undone, Ok(Done::Undone(String::from("Apply stash"))));
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn take_stash_out_test_words_of_a_waiting_merge_that_i_changed_since_stay() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("words", &[("file", b"1\n")]);
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "topic"]);
		sandbox.commit(&folder, "other", "theirs\n");
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		let words = folder.join(".git/MERGE_MSG");
		fs::write(folder.join("file"), "put aside\n").expect("written");
		assert!(sandbox.apply(&folder, Sandbox::save("", false)).is_ok());
		let stash = sandbox.newest_stash(&folder);
		sandbox.git(&folder, &["merge", "--no-commit", "--no-ff", "topic"]);
		assert!(folder.join(".git/MERGE_HEAD").exists());
		let applied = sandbox.apply(&folder, Sandbox::applying(stash));
		assert!(matches!(applied, Ok(Done::Applied(_))), "{applied:?}");
		fs::write(&words, "words of mine\n").expect("written");
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(undone, Ok(Done::Undone(String::from("Apply stash"))));
		let left = fs::read_to_string(&words).expect("readable");
		assert_eq!(left, "words of mine\n");
	}

	#[test]
	fn tracked_in_the_way_test_file_of_mine_where_the_stash_needs_a_folder_or_a_file_is_back() {
		// on this disk `notes` and the folder of `Notes/in` are one name
		for (stashed, mine) in [("Notes/in", "notes"), ("notes", "Notes/in"), ("Notes/in", "Notes")] {
			for (is_committed, is_hidden) in [(false, false), (true, false), (true, true)] {
				let label = format!("{stashed} {mine} {is_committed} {is_hidden}");
				let sandbox = Sandbox::new();
				let folder = sandbox.committed("in the way", &[("page", b"1\n")]);
				let write = |name: &str, content: &str| {
					let file = folder.join(name);
					fs::create_dir_all(file.parent().expect("a folder")).expect("folders");
					fs::write(file, content).expect("written");
				};
				write(stashed, "1\n");
				sandbox.git(&folder, &["add", "--all"]);
				sandbox.git(&folder, &["commit", "--quiet", "--message=there"]);
				write(stashed, "put aside\n");
				assert!(sandbox.apply(&folder, Sandbox::save("", false)).is_ok());
				let stash = sandbox.newest_stash(&folder);
				sandbox.git(&folder, &["rm", "--quiet", stashed]);
				sandbox.git(&folder, &["commit", "--quiet", "--message=gone"]);
				write(mine, "mine\n");
				sandbox.git(&folder, &["add", "--all"]);
				if is_committed {
					sandbox.git(&folder, &["commit", "--quiet", "--message=mine"]);
				}
				if is_hidden {
					// a filter that hides an edit from git, as one that takes the output out of a notebook
					let clean = ["config", "filter.hides.clean", "sed 's/^mine.*/mine/'"];
					sandbox.git(&folder, &clean);
					fs::write(folder.join(".git/info/attributes"), "* filter=hides\n").expect("written");
					write(mine, "mine, and nowhere else\n");
				}
				let start = sandbox.snapshot(&folder);
				let applied = sandbox.apply(&folder, Sandbox::applying(stash));
				let undone = sandbox.apply(&folder, Action::Undo(None));
				assert_eq!(sandbox.snapshot(&folder), start, "{label}: {applied:?} {undone:?}");
			}
		}
	}

	#[test]
	fn picked_test_what_was_staged_of_a_file_whose_folder_took_a_name_that_is_not_picked_is_kept() {
		for picked in [&["name/inside", "fresh"][..], &["name/inside"]] {
			let sandbox = Sandbox::new();
			let folder = sandbox.committed("took", &[("name", b"1\n"), ("page", b"1\n")]);
			fs::remove_file(folder.join("name")).expect("removed");
			fs::create_dir(folder.join("name")).expect("a folder");
			let inside = folder.join("name/inside");
			fs::write(&inside, "staged, and nowhere else\n").expect("written");
			sandbox.git(&folder, &["add", "--all"]);
			fs::write(&inside, "typed\n").expect("written");
			fs::write(folder.join("fresh"), "new\n").expect("written");
			let start = sandbox.snapshot(&folder);
			let saved = sandbox.apply(
				&folder,
				Action::SaveStash {
					message: String::new(),
					untracked: true,
					paths: picked.iter().map(PathBuf::from).collect(),
				},
			);
			assert!(matches!(saved, Ok(Done::Stashed(_))), "{picked:?}: {saved:?}");
			let staged = sandbox.text(&folder, &["show", "stash@{0}^2:name/inside"]);
			assert_eq!(staged, "staged, and nowhere else", "{picked:?}");
			let undone = sandbox.apply(&folder, Action::Undo(None));
			assert_eq!(sandbox.snapshot(&folder), start, "{picked:?}: {undone:?}");
		}
	}
}
