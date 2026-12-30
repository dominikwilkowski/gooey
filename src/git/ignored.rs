use {
	super::{GitError, Repository, Warnings},
	crate::{
		command::{Effect, Invocation},
		undo::State,
	},
	std::{
		collections::{BTreeMap, BTreeSet},
		ffi::{OsStr, OsString},
		fs::{self, Metadata},
		iter,
		os::unix::{
			ffi::OsStrExt,
			fs::{DirEntryExt, MetadataExt},
		},
		path::{Path, PathBuf},
		pin::Pin,
	},
};

impl Repository {
	/// the first file that git ignores and that a move to this tree or commit would replace
	pub(super) async fn ignored_in_the_way(&self, tree: &OsStr) -> Result<Option<PathBuf>, GitError> {
		Ok(self.all_ignored_in_the_way(tree).await?.pop_first())
	}

	/// every file that git ignores and that a move to this tree or commit would replace
	/// git's merge is told to stop there and overwrites such a file all the same when both sides have commits, and
	/// the command that moves files back from a half step can't be told at all
	pub(super) async fn all_ignored_in_the_way(&self, tree: &OsStr) -> Result<BTreeSet<PathBuf>, GitError> {
		// what the tree has at each name that the index lacks, has as another kind of thing or has in conflict
		// my own settings for diffs can leave submodules out, and one of them can arrive where a file stands
		let options = ["diff", "--cached", "--raw", "-z", "--no-renames", "--diff-filter=TDU", "--ignore-submodules=none"];
		let listed = Invocation::git(Effect::Reads, &self.folder, &options).operand(tree)?;
		let listed = Self::read(&self.runner, listed, Warnings::SpoilTheAnswer).await?;
		// each is a line that starts with what the tree has and ends with a letter for the kind of change, and a name
		let listed = listed.split(|byte| *byte == 0).collect::<Vec<_>>();
		let (listed, _) = listed.as_chunks::<2>();
		// git clears a folder away for a file or a link, while a submodule moves into the folder that is there, and
		// a name in conflict that the tree lacks gets nothing written
		let is_file = |kinds: &[u8]| !kinds.starts_with(b":160000") && !kinds.starts_with(b":000000");
		// only a path that the index lacks, has as something else than a file or has in conflict can hold a file
		// that no commit has
		let arriving = listed.iter().filter(|[kinds, _]| is_file(kinds) || kinds.ends_with(b"D"));
		let arriving = arriving.flat_map(|[_, name]| [name, &b"\0"[..]].concat());
		let untracked = self.untracked_at(arriving.collect()).await?;
		self.ignored_among(&untracked).await
	}

	/// the files among some that git ignores
	pub(super) async fn ignored_among(&self, files: &[PathBuf]) -> Result<BTreeSet<PathBuf>, GitError> {
		// a star in a name would be matched against every file in the index, which is left out of it here
		self.ignored_by(&["--no-index"], files).await
	}

	/// the files among some that git ignores, and without a word more none that it tracks and no folder that holds one
	/// of those
	pub(super) async fn ignored_by(
		&self,
		how: &[&'static str],
		files: &[PathBuf],
	) -> Result<BTreeSet<PathBuf>, GitError> {
		if files.is_empty() {
			return Ok(BTreeSet::new());
		}
		// git is asked about the names, because it knows whether this disk tells an upper-case letter from a
		// lower-case one
		// this command refuses to run where names are taken by the letter, as the app has git take them everywhere
		// else, so every name gets a start that no sign with a meaning can follow
		let names = files.iter().flat_map(|path| [b"./", path.as_os_str().as_bytes(), b"\0"].concat());
		let options = [&["--no-literal-pathspecs", "check-ignore"], how, &["-z", "--stdin"]].concat();
		let asked = Invocation::git(Effect::Reads, &self.folder, &options).input(names.collect());
		let ignored = self.optional(asked).await?.unwrap_or_default();
		let ignored = ignored.split(|byte| *byte == 0).filter(|path| !path.is_empty());
		let ignored = ignored.map(|path| path.strip_prefix(b"./").unwrap_or(path));
		Ok(ignored.map(Self::path).collect())
	}

	/// what git would write over or clear away without a word on the way from a commit or tree to some others, each
	/// with the refusal for where it must stay
	/// that is a file that git ignores, a file whose bytes a filter or the rules for line ends hide from git, and all
	/// that git doesn't know in a folder that makes room for a file
	pub(super) async fn overlooked(&self, from: &str, to: &[&str]) -> Result<BTreeMap<PathBuf, GitError>, GitError> {
		let (mut arriving, mut held) = (BTreeSet::new(), BTreeMap::new());
		for tree in to {
			for file in self.differing_from(&[from, tree], &[]).await? {
				let on_disk = self.folder.join(&file.path).symlink_metadata().ok();
				if let Some(blob) = file.file_before()
					&& on_disk.as_ref().is_some_and(Metadata::is_file)
				{
					held.insert(file.path.clone(), blob.clone());
				}
				if file.needs_the_place_of(on_disk.as_ref()) {
					arriving.insert(file.path);
				}
			}
		}
		let held = Vec::from_iter(held);
		let hidden = self.hidden_among(Some(from), &held).await?.into_iter();
		let mut overlooked = hidden.map(|path| (path.clone(), GitError::HiddenInTheWay(path))).collect::<BTreeMap<_, _>>();
		let names = Self::names(&arriving);
		let untracked = self.untracked_at(names).await?;
		if untracked.is_empty() {
			return Ok(overlooked);
		}
		let ignored = self.ignored_among(&untracked).await?;
		let tracked = BTreeSet::from_iter(self.tracked().await?);
		for path in untracked {
			let mut folders = path.ancestors().skip(1);
			let is_inside = folders.any(|above| arriving.contains(above));
			// this disk can have the file under another spelling of the name, which git may well know
			let name = self.spelled_on_disk(&path).unwrap_or(path.clone());
			let mut above = name.ancestors().skip(1);
			if is_inside && let Some(submodule) = above.find(|above| tracked.contains(*above)) {
				// what the folder of a submodule holds stays, with a repository in it or without, and the folder stands
				// for all of it, because it is no file that could be copied
				let refusal = overlooked.entry(submodule.to_path_buf());
				refusal.or_insert(GitError::UntrackedInTheWay(path));
			} else if tracked.contains(&name) {
				if !self.is_as_git_writes(from, &name).await? {
					overlooked.insert(name.clone(), GitError::HiddenInTheWay(name));
				}
			} else if ignored.contains(&path) {
				overlooked.insert(name.clone(), GitError::IgnoredInTheWay(name));
			} else if is_inside {
				overlooked.insert(name.clone(), GitError::UntrackedInTheWay(name));
			}
			// git refuses by itself to write over any other file that it doesn't know
		}
		Ok(overlooked)
	}

	/// refuses to move the files from a commit or tree to another one where git would write over something without
	/// a word, for the ways back, which keep no copies
	/// it is the deepest step of the longest of them, the way back of a reset, and each step around it would take its
	/// whole size from a small stack again
	pub(super) fn overlooks_nothing<'step>(
		&'step self,
		from: &'step str,
		to: &'step str,
	) -> Pin<Box<dyn Future<Output = Result<(), GitError>> + Send + 'step>> {
		Box::pin(async move {
			match self.overlooked(from, &[to]).await?.pop_first() {
				Some((_, refusal)) => Err(refusal),
				None => Ok(()),
			}
		})
	}

	/// what is checked out, with the files that git writes over without a word on the way to some commits or trees,
	/// for an undo entry to keep their bytes
	/// a repository of its own goes with its whole history, and a link has no bytes that could be kept, so nothing
	/// is moved over those, nor over the folder of a submodule
	pub(super) async fn leaving_for(&self, from: &str, to: &[&str]) -> Result<State, GitError> {
		let overlooked = self.overlooked(from, to).await?;
		for (path, refusal) in &overlooked {
			if !self.can_be_copied(path) {
				return Err(refusal.clone());
			}
		}
		self.checked_out_beside(overlooked.into_keys().collect()).await
	}

	/// whether an undo entry can keep what stands at a path, which is a file and no part of another repository
	fn can_be_copied(&self, path: &Path) -> bool {
		let on_disk = self.folder.join(path).symlink_metadata();
		// a repository without files of its own has its parts in the open, and none without its folder for
		// references, which is often empty and would not come back
		let is_bare =
			path.file_name() == Some(OsStr::new("HEAD")) && self.folder.join(path).with_file_name("refs").is_dir();
		on_disk.is_ok_and(|on_disk| on_disk.is_file()) && !is_bare && !Self::is_git_directory(path)
	}

	/// refuses where a stash action would clear something away that no copy can hold, or that this disk has under
	/// another spelling of its name, where git and the disk don't mean the same file
	pub(super) fn can_all_be_copied(&self, in_the_way: &[PathBuf]) -> Result<(), GitError> {
		let mut in_the_way = in_the_way.iter();
		let lost = |path: &&PathBuf| !self.can_be_copied(path) || self.spelled_on_disk(path).is_some();
		match in_the_way.find(lost) {
			Some(path) => Err(GitError::UntrackedInTheWay(path.clone())),
			None => Ok(()),
		}
	}

	/// whether a path ends in the name under which a folder has its repository, which this disk also finds in capitals
	pub(super) fn is_git_directory(path: &Path) -> bool {
		path.file_name().is_some_and(|name| name.eq_ignore_ascii_case(".git"))
	}

	/// the name that this disk has for a file, where it is another spelling of the one given
	pub(super) fn spelled_on_disk(&self, path: &Path) -> Option<PathBuf> {
		let file = self.folder.join(path);
		let on_disk = file.symlink_metadata().ok()?;
		// what a repository keeps in a file of its own name is known to nobody else
		if !on_disk.is_file() || Self::is_git_directory(path) {
			return None;
		}
		let file = if on_disk.nlink() > 1 {
			// for a file with a second name the disk may give that one, so the folder is asked, and where both
			// names are in there nobody can tell which one is meant
			let listed = file.parent()?.canonicalize().ok()?.read_dir().ok()?;
			let leading = listed.flatten().filter(|listed| listed.ino() == on_disk.ino());
			let [only] = &leading.collect::<Vec<_>>()[..] else {
				return None;
			};
			only.path()
		} else {
			file.canonicalize().ok()?
		};
		let top = self.folder.canonicalize().ok()?;
		let spelled = file.strip_prefix(top).ok()?;
		(spelled != path).then(|| spelled.to_path_buf())
	}

	/// the files among some, given with the hash that a commit or tree, or without one the index, has for each, that
	/// hold bytes which git takes for no change and would write over
	pub(super) async fn hidden_among(
		&self,
		tree: Option<&str>,
		files: &[(PathBuf, String)],
	) -> Result<Vec<PathBuf>, GitError> {
		let (paths, blobs) = files.iter().cloned().unzip::<_, _, Vec<_>, Vec<_>>();
		// a file that holds the very bytes of its blob hides nothing, which is all there is to ask about most
		let bytes = self.bytes_of(&paths).await?;
		let other = paths.into_iter().zip(blobs).zip(bytes);
		let other = other.filter(|((_, blob), bytes)| blob != bytes);
		let (other, blobs) = other.map(|(file, _)| file).unzip::<_, _, Vec<_>, Vec<_>>();
		if other.is_empty() {
			return Ok(Vec::new());
		}
		// a file of which git would keep something else, and in which it sees a change, is one that it refuses to
		// write over by itself
		// it reads no file whose size and time are as it remembers them, so it can see no change in one of which it
		// would keep something else today, because a rule for the file is gone since
		let kept = self.hashes_of(&["hash-object"], &other).await?;
		// a rule that is gone from the disk alone still counts for a switch and for the first of these commands, and
		// not for a `git diff` of the files, while only the second one sees what is staged
		let modified = ["ls-files", "--modified", "-z"];
		let modified = Invocation::git(Effect::Reads, &self.folder, &modified);
		let staged = ["diff", "--cached", "--name-only", "-z", "--no-renames"];
		let staged = Invocation::git(Effect::Reads, &self.folder, &staged);
		let staged = tree.map(|tree| staged.operand(tree)).transpose()?;
		let mut changed = BTreeSet::new();
		for asked in [Some(modified), staged].into_iter().flatten() {
			let listed = Self::read(&self.runner, asked, Warnings::AreBesideThePoint).await?;
			changed.extend(Self::paths_in(&listed));
		}
		// git goes by the staged rules while it switches
		let rules = match tree {
			Some(_) => self.index_tree().await?,
			None => None,
		};
		let mut hidden = Vec::new();
		for ((path, blob), kept) in other.into_iter().zip(blobs).zip(kept) {
			if kept != blob && changed.contains(&path) {
				continue;
			}
			// `:0` stands for the index, of which it names the entry that is in no conflict, where a colon alone
			// would have git read a name such as `1:file` as one side of the conflict in `file`
			let tree = tree.unwrap_or(":0");
			let rules = rules.as_slice();
			if !self.is_written_by_git(tree, &path, &blob, rules).await? {
				hidden.push(path);
			}
		}
		Ok(hidden)
	}

	/// whether a file holds exactly what git writes for it from a commit, a tree or the index, by the rules on disk
	/// or by those of some trees
	/// where git is told to write the name of the blob into a file (`$Id: … $`), the file keeps the name it got
	/// when git last wrote it, over every commit since, and that older name is git's own word and nobody's work
	pub(super) async fn is_written_by_git(
		&self,
		tree: &str,
		path: &Path,
		blob: &str,
		rules: &[String],
	) -> Result<bool, GitError> {
		let mut kept = OsString::from(format!("{tree}:"));
		kept.push(path);
		let by_disk = Invocation::git(Effect::Reads, &self.folder, &["cat-file", "--filters"]);
		let by_disk = by_disk.as_spelled().operand(kept)?;
		let by_trees = rules.iter();
		let by_trees = by_trees.map(|tree| by_disk.clone().setting("attr.tree", tree));
		let held = smol::fs::read(self.folder.join(path)).await;
		let held = held.map_err(GitError::unreadable)?;
		// only the name of another blob counts, which is as long as the name of this one and made of the same signs
		// and which git writes into that blob when it writes it as this file, because git wrote no other name
		// there, while to git itself any words in that place are the same file
		let (start, end) = ("$Id: ", " $");
		let named = format!("{start}{blob}{end}");
		for by_git in iter::once(by_disk.clone()).chain(by_trees) {
			let by_git = self.runner.run(by_git).await.map_err(GitError::Run)?;
			let mut held = held.clone();
			let written = by_git.output.windows(named.len()).enumerate();
			for (at, _) in written.filter(|(_, name)| *name == named.as_bytes()) {
				let place = at + start.len()..at + start.len() + blob.len();
				if let Some(older) = held.get(place.clone())
					&& older != blob.as_bytes()
					&& older.iter().all(u8::is_ascii_hexdigit)
					&& self.names_itself(path, older).await?
				{
					held[place].copy_from_slice(blob.as_bytes());
				}
			}
			if by_git.succeeded() && held == by_git.output {
				return Ok(true);
			}
		}
		Ok(false)
	}

	/// whether some signs are the full name of a blob that git writes them into when it writes that blob as a
	/// file: the one name that git can have written into a file that it wrote from that blob
	/// the name of a blob that is not there, or that has no place for a name, is words of mine
	/// which blob the file was once written from is in no history: a version that was only staged, a stash or a
	/// copy of another file all leave their name
	async fn names_itself(&self, path: &Path, name: &[u8]) -> Result<bool, GitError> {
		let by_git = Invocation::git(Effect::Reads, &self.folder, &["cat-file", "--filters"]);
		let by_git = by_git.as_spelled().option("--path", path).operand(OsStr::from_bytes(name))?;
		let by_git = self.runner.run(by_git).await.map_err(GitError::Run)?;
		let named = [b"$Id: ", name, b" $"].concat();
		let mut written = by_git.output.windows(named.len());
		Ok(by_git.succeeded() && written.any(|signs| signs == named))
	}

	/// what stands on disk where some paths are about to be written, given with a zero byte after each, and is
	/// not in the index: a file at the path, everything in a folder that stands in its place, and a file where
	/// the path needs a folder
	pub(super) async fn untracked_at(&self, arriving: Vec<u8>) -> Result<Vec<PathBuf>, GitError> {
		let folder = self.folder.clone();
		let occupied = smol::unblock(move || {
			let arriving = arriving.split(|byte| *byte == 0).filter(|path| !path.is_empty());
			let mut occupied = BTreeMap::new();
			for path in arriving.map(|path| Path::new(OsStr::from_bytes(path))) {
				// a file where the path needs a folder is as much in the way as a file at the path itself
				// the last one found is the one nearest to the top, as nothing below a link is in this repository
				let standing = path.ancestors().filter(|part| {
					let metadata = folder.join(part).symlink_metadata();
					metadata.is_ok_and(|metadata| *part == path || !metadata.is_dir())
				});
				if let Some(part) = standing.last() {
					let mut below = BTreeSet::new();
					Self::collect_below(&folder, part.to_path_buf(), &mut below);
					// each with the name it was found below, which is the name that git has for that place
					occupied.extend(below.into_iter().map(|found| (found, part.to_path_buf())));
				}
			}
			occupied
		})
		.await;
		if occupied.is_empty() {
			return Ok(Vec::new());
		}
		// a file in the index is in the way of nothing
		let tracked = Invocation::git(Effect::Reads, &self.folder, &["ls-files", "-z"]);
		let tracked = Self::read(&self.runner, tracked, Warnings::SpoilTheAnswer).await?;
		let tracked = tracked.split(|byte| *byte == 0).collect::<BTreeSet<_>>();
		// nor is a file that the index has below the same name in another spelling than the disk, such as an
		// accent that the disk writes as two signs and git as one, which the disk says by leading both to one file
		let (mut known, mut untracked) = (BTreeMap::new(), Vec::new());
		for (found, part) in occupied {
			if tracked.contains(found.as_os_str().as_bytes()) {
				continue;
			}
			let places = known.entry(part).or_insert_with_key(|part| {
				let below = [part.as_os_str().as_bytes(), b"/"].concat();
				let beside = tracked.range(&below[..]..);
				let beside = beside.take_while(|name| name.starts_with(&below));
				let places = beside.filter_map(|name| self.entry(Path::new(OsStr::from_bytes(name))));
				places.collect::<BTreeSet<_>>()
			});
			if !self.is_spelling_of(&found, places) {
				untracked.push(found);
			}
		}
		Ok(untracked)
	}

	/// the file that a name leads to on this disk and every folder above it, which are the same for two spellings
	/// that the disk takes for one name, and not for a file that is reached through a link to a folder
	pub(super) fn entry(&self, path: &Path) -> Option<Vec<(u64, u64)>> {
		path.ancestors().map(|part| self.place(part)).collect()
	}

	/// whether a name is only another spelling of one that git knows, given where those lead
	/// a file with a second name (a hard link) is at one place under both, and the name that git doesn't know is
	/// nobody's spelling and would go without a trace, so the folder is asked whether it lists the file twice,
	/// while a second name in another folder, such as a backup made of hard links, says nothing about this one
	pub(super) fn is_spelling_of(&self, path: &Path, known: &BTreeSet<Vec<(u64, u64)>>) -> bool {
		let Some(entry) = self.entry(path).filter(|entry| known.contains(entry)) else {
			return false;
		};
		let file = self.folder.join(path);
		let listed = file.parent().and_then(|folder| folder.read_dir().ok());
		let leading = listed.into_iter().flatten().flatten().filter(|listed| {
			let on_disk = listed.metadata().ok();
			on_disk.map(|on_disk| (on_disk.dev(), on_disk.ino())) == Some(entry[0])
		});
		leading.count() == 1
	}

	/// a file and, for a folder, every file in it, because a folder that makes room for a file goes with all it
	/// holds, while a folder by itself holds nothing that could be lost
	fn collect_below(top: &Path, path: PathBuf, found: &mut BTreeSet<PathBuf>) {
		// a link is not followed, and a repository of its own is one thing to git
		let metadata = top.join(&path).symlink_metadata();
		let is_folder = metadata.is_ok_and(|metadata| metadata.is_dir()) && !Self::is_git_directory(&path);
		if !is_folder {
			found.insert(path);
			return;
		}
		let inside = fs::read_dir(top.join(&path));
		for entry in inside.into_iter().flatten().flatten() {
			Self::collect_below(top, path.join(entry.file_name()), found);
		}
	}
}

#[cfg(test)]
mod tests {
	use {
		crate::{
			git::{Action, Done, GitError, Upto},
			sandbox::Sandbox,
		},
		std::{ffi::OsString, fs, path::PathBuf},
	};

	#[test]
	fn untracked_at_test_second_name_of_a_tracked_file_in_a_folder_that_makes_room_is_not_destroyed() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("second name", &[("d", b"committed\n")]);
		fs::remove_file(folder.join("d")).expect("removed");
		fs::create_dir(folder.join("d")).expect("a folder");
		fs::write(folder.join("d/tracked"), b"mine\n").expect("written");
		sandbox.git(&folder, &["add", "--all"]);
		// git doesn't know this name, and an undo of the discard would not bring it back
		fs::hard_link(folder.join("d/tracked"), folder.join("d/local")).expect("a second name");
		assert_eq!(sandbox.text(&folder, &["ls-files", "--others", "--exclude-standard"]), "d/local");
		let start = sandbox.snapshot(&folder);
		let discarded = sandbox.apply(&folder, Action::Discard(vec![PathBuf::from(".")], Upto::Commit));
		assert_eq!(sandbox.snapshot(&folder), start, "{discarded:?}");
		assert_eq!(discarded, Err(GitError::UntrackedInTheWay(PathBuf::from("d/local"))));
	}

	#[test]
	fn entry_test_second_name_in_another_folder_is_not_taken_for_a_spelling() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("second name beside", &[("d", b"committed\n")]);
		fs::remove_file(folder.join("d")).expect("removed");
		fs::create_dir_all(folder.join("d/known")).expect("a folder");
		fs::write(folder.join("d/known/tracked"), b"mine\n").expect("written");
		sandbox.git(&folder, &["add", "--all"]);
		// the one entry of its folder that leads to the file, and still a name that git doesn't know
		fs::create_dir(folder.join("d/other")).expect("a folder");
		fs::hard_link(folder.join("d/known/tracked"), folder.join("d/other/local")).expect("a second name");
		let start = sandbox.snapshot(&folder);
		let discarded = sandbox.apply(&folder, Action::Discard(vec![PathBuf::from(".")], Upto::Commit));
		assert_eq!(sandbox.snapshot(&folder), start, "{discarded:?}");
		assert_eq!(discarded, Err(GitError::UntrackedInTheWay(PathBuf::from("d/other/local"))));
	}

	#[test]
	fn untracked_at_test_tracked_file_with_an_accent_in_two_signs_and_a_second_name_makes_room() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("accent and a second name");
		fs::create_dir(folder.join("d")).expect("a folder");
		sandbox.commit(&folder, "d/e\u{301}", "1\n");
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "other"]);
		fs::remove_dir_all(folder.join("d")).expect("removed");
		sandbox.commit(&folder, "d", "a file\n");
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		fs::rename(folder.join("d/\u{e9}"), folder.join("d/e\u{301}")).expect("renamed");
		// a backup made of hard links has the file too, and in here git tracks it, committed and unchanged
		fs::hard_link(folder.join("d/e\u{301}"), sandbox.root().join("backup")).expect("a name");
		assert_eq!(sandbox.text(&folder, &["status", "--porcelain"]), "");
		assert_eq!(sandbox.apply(&folder, Action::Switch(OsString::from("other"))), Ok(Done::Quietly));
		assert_eq!(fs::read_to_string(folder.join("d")).ok(), Some(String::from("a file\n")));
	}
}
