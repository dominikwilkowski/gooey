use {
	super::{Field, GitError, Repository, Unreadable, Warnings},
	crate::{
		command::{Effect, Invocation},
		query::Query,
	},
	std::{
		collections::{HashMap, HashSet},
		ffi::{OsStr, OsString},
		os::unix::ffi::{OsStrExt, OsStringExt},
		path::{Path, PathBuf},
		sync::PoisonError,
	},
};

/// what a search of the history looks for
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Search {
	/// commits whose message holds each of these words
	Message(String),
	/// commits whose author has each of these words in the name or in the address
	Author(String),
	/// commits whose committer has each of these words there, who is somebody else after a rebase or a cherry-pick
	Committer(String),
	/// the commits of what is checked out that changed this file, also under the names git finds it had before,
	/// and git takes a file for an earlier name too when the new one began as a copy of it
	File(PathBuf),
	/// commits that changed a file whose path holds these words, whatever their case
	/// words that are the whole path of a file that is checked out ask for that file as above
	Path(String),
}

impl Search {
	/// what was typed, and nothing for a file that was picked
	pub fn words(&self) -> Option<&str> {
		match self {
			Self::Message(words) | Self::Author(words) | Self::Committer(words) | Self::Path(words) => Some(words),
			Self::File(_) => None,
		}
	}
}

/// one commit as the history list shows it
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Commit {
	pub hash: String,
	pub parents: Vec<String>,
	pub author: OsString,
	pub email: OsString,
	/// the first line of the message
	pub subject: OsString,
	/// when the author made the change, in seconds since 1970, and nothing when the commit holds no readable date
	pub authored: Option<i64>,
}

impl Commit {
	/// one line per commit with a zero byte between its parts, which neither a name nor a subject can hold
	/// the date comes last, so that no text of mine stands right before a line feed, where the activity log would
	/// take a word such as "token" for the name of a setting
	pub(super) const LIST: [&'static str; 7] = [
		"log",
		"--topo-order",
		"--format=%H%x00%P%x00%an%x00%ae%x00%s%x00%at",
		// my own settings can add signature checks to the output or change its encoding
		"--no-show-signature",
		"--encoding=UTF-8",
		"--ignore-missing",
		// which commits are meant is said on the input, where git never takes a name for a file
		"--stdin",
	];
	/// branches, remote branches, tags and what is checked out, but not the stash or what the app keeps for undo
	const EVERYTHING: &'static [u8] = b"--branches\n--remotes\n--tags\nHEAD\n";
	const CHECKED_OUT: &'static [u8] = b"HEAD\n";
	/// the commits that names on the input stand for, each one once, and a tag as the commit it points at
	const STARTS: [&'static str; 4] = ["rev-list", "--no-walk=unsorted", "--ignore-missing", "--stdin"];
	/// git names nothing by fewer digits than these
	const FEWEST_DIGITS: usize = 4;
	/// the digits of a sha-256 hash, and git ends in a crash when it is asked for more
	const MOST_DIGITS: usize = 64;
	/// what git writes into the list below a merge of more than two sides, when it is asked to merge again
	const NOT_MERGED_AGAIN: &'static [u8] = b"diff: warning: Skipping remerge-diff for octopus merges.";

	/// the start of a hash, which is all that a row and a menu have room for
	pub fn short(hash: &str) -> &str {
		// a hash holds plain digits only, so any place in it is the end of a letter
		hash.get(..8).unwrap_or(hash)
	}

	pub fn parse(output: &[u8]) -> Option<Vec<Self>> {
		let lines = output.split(|byte| *byte == b'\n').filter(|line| !line.is_empty() && *line != Self::NOT_MERGED_AGAIN);
		lines.map(Self::parse_line).collect()
	}

	/// the commits that git wrote the name of a file below, out of a list in which a zero byte stands before each
	fn with_names(output: &[u8]) -> Option<HashSet<String>> {
		let commits = output.split(|byte| *byte == 0).filter_map(|commit| Field::split_once(commit, b"\n\n"));
		let named = commits.filter(|(_, names)| !names.is_empty());
		named.map(|(hash, _)| Field::hash(hash)).collect()
	}

	fn parse_line(line: &[u8]) -> Option<Self> {
		let fields = line.split(|byte| *byte == 0).collect::<Vec<_>>();
		let [hash, parents, author, email, subject, authored] = fields[..] else {
			return None;
		};
		let parents = parents.split(|byte| *byte == b' ').filter(|parent| !parent.is_empty());
		Some(Self {
			hash: Field::hash(hash)?,
			parents: parents.map(Field::hash).collect::<Option<_>>()?,
			author: OsString::from_vec(author.to_vec()),
			email: OsString::from_vec(email.to_vec()),
			subject: OsString::from_vec(subject.to_vec()),
			authored: Field::seconds(authored),
		})
	}
}

/// what a commit waits for that only one side has, of the branch that is checked out and the one it follows
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Waiting {
	ToPush,
	ToPull,
}

/// the commits that the list in reading starts from, which a repository keeps between the parts of that list
#[derive(Debug, Default)]
pub(super) struct Starts {
	/// what was asked for, as git takes it on its input, and nothing before any list was read
	named: Vec<u8>,
	/// one hash on each line
	commits: Vec<u8>,
}

impl Repository {
	/// the largest number of commits git can be asked for
	const EVERY_COMMIT: usize = i32::MAX as usize;

	/// a part of the history, newest first and children before their parents
	/// the list is read in parts, because a long history is large and most of it is never looked at
	pub async fn history(&self, skip: usize, count: usize) -> Result<Vec<Commit>, GitError> {
		self.leading_to(Commit::EVERYTHING, skip, count).await
	}

	/// a part of the history that leads to some branches or tags alone, each named in full, where a name that is
	/// gone leads nowhere
	pub async fn history_of(&self, names: &[&OsStr], skip: usize, count: usize) -> Result<Vec<Commit>, GitError> {
		let named = names.iter().map(|name| name.as_bytes());
		let named = named.collect::<Vec<_>>().join(&b'\n');
		self.leading_to(&named, skip, count).await
	}

	async fn leading_to(&self, named: &[u8], skip: usize, count: usize) -> Result<Vec<Commit>, GitError> {
		let log = Invocation::git(Effect::Reads, &self.folder, &Commit::LIST)
			.option("--skip", skip.to_string())
			.option("--max-count", count.to_string());
		self.listed_from(named, skip, log).await
	}

	/// the commits that a list starts from, one hash on each line
	/// they are looked up for the first part of a list, and every part after it starts from the same ones: a
	/// commit that is made between two parts would otherwise push the rows down and show one twice, and a branch
	/// that is deleted would take rows away
	async fn starts(&self, named: &[u8], skip: usize) -> Result<Vec<u8>, GitError> {
		// a lock that another thread died with still holds what that thread wrote last
		let known = || self.starts.lock().unwrap_or_else(PoisonError::into_inner);
		if skip > 0 {
			let known = known();
			// the starts of another list, as of the history of one file, are not the ones of this list
			if known.named == named {
				return Ok(known.commits.clone());
			}
		}
		let asked = Invocation::git(Effect::Reads, &self.folder, &Commit::STARTS);
		let asked = asked.input(named.to_vec());
		let commits = Self::read(&self.runner, asked, Warnings::SpoilTheAnswer).await?;
		*known() = Starts { named: named.to_vec(), commits: commits.clone() };
		Ok(commits)
	}

	/// the commits that a log lists from where a list starts
	async fn listed_from(&self, named: &[u8], skip: usize, log: Invocation) -> Result<Vec<Commit>, GitError> {
		let starts = self.starts(named, skip).await?;
		// without a commit to start from, git would start from what is checked out
		if starts.is_empty() {
			return Ok(Vec::new());
		}
		self.listed_by(log.input(starts)).await
	}

	/// a part of the commits whose hash begins with these digits, in the order of the history
	/// they are looked for among all that the repository holds, also where no branch leads to them anymore
	pub async fn beginning_with(&self, digits: &str, skip: usize, count: usize) -> Result<Vec<Commit>, GitError> {
		let can_begin_a_hash =
			(Commit::FEWEST_DIGITS..=Commit::MOST_DIGITS).contains(&digits.len()) && Field::hash(digits.as_bytes()).is_some();
		if !can_begin_a_hash {
			return Ok(Vec::new());
		}
		// asked as digits and never as a name, which git would take for a branch or a tag first, and which
		// stands for nothing once two hashes begin with it
		let asked = Invocation::git(Effect::Reads, &self.folder, &["rev-parse"]);
		let asked = asked.hash_prefix(digits)?;
		let objects = Self::read(&self.runner, asked, Warnings::SpoilTheAnswer).await?;
		// without a commit to list, git would list what is checked out
		if objects.is_empty() {
			return Ok(Vec::new());
		}
		// a file or a folder among the objects is no commit, and git leaves it out without a word
		let log = [&Commit::LIST[..], &["--no-walk"]].concat();
		let log = Invocation::git(Effect::Reads, &self.folder, &log).input(objects);
		let commits = self.listed_by(log).await?;
		// a tag with words of its own is listed as the commit it points at, and of more digits than a hash has
		// git reads the first ones, so not every commit that comes back begins with what was asked for
		let digits = digits.to_ascii_lowercase();
		let commits = commits.into_iter().filter(|commit| commit.hash.starts_with(&digits));
		Ok(commits.skip(skip).take(count).collect())
	}

	/// a part of the commits that a search finds, in the order of the history
	pub async fn search(&self, search: &Search, skip: usize, count: usize) -> Result<Vec<Commit>, GitError> {
		match search {
			Search::File(path) => self.followed(path, skip, count).await,
			Search::Path(words) => self.changing(words, skip, count).await,
			Search::Message(_) | Search::Author(_) | Search::Committer(_) => self.saying(search, false, skip, count).await,
		}
	}

	/// a part of the commits that come near a search, for one that finds nothing: the longer words may have a typo, and
	/// a file also counts with the letters in their order
	pub async fn similar(&self, search: &Search, skip: usize, count: usize) -> Result<Vec<Commit>, GitError> {
		match search {
			Search::File(_) => Ok(Vec::new()),
			Search::Path(words) => self.changing_similar(words, skip, count).await,
			Search::Message(_) | Search::Author(_) | Search::Committer(_) => {
				match self.saying(search, true, skip, count).await {
					// a git that was built without perl patterns refuses them, and the search itself was answered before
					Err(GitError::Refused(_)) if skip == 0 => Ok(Vec::new()),
					found => found,
				}
			}
		}
	}

	/// a part of the commits with some words in the message or in the name of a person
	async fn saying(&self, search: &Search, forgives: bool, skip: usize, count: usize) -> Result<Vec<Commit>, GitError> {
		let (option, words) = match search {
			Search::Message(words) => ("--grep", words),
			Search::Author(words) => ("--author", words),
			Search::Committer(words) => ("--committer", words),
			Search::File(_) | Search::Path(_) => return Ok(Vec::new()),
		};
		let query = Query::new(words);
		if forgives && !query.forgives() {
			return Ok(Vec::new());
		}
		let is_message = matches!(search, Search::Message(_));
		let is_one = query.words().count() < 2;
		// a secret is one word on each line, and no person stands on two
		if query.is_secret() && !is_message && !is_one {
			return Ok(Vec::new());
		}
		// of several texts git wants every one in a message, and any one in a person whatever it is told, so there one
		// pattern looks ahead for all of them
		let (kind, texts) = match is_message || is_one {
			true => query.for_git(forgives),
			false => ("--perl-regexp", vec![query.person_for_git(forgives)]),
		};
		let options = [kind, "--regexp-ignore-case", "--all-match"];
		let log = [&Commit::LIST[..], &options].concat();
		let log = Invocation::git(Effect::Reads, &self.folder, &log)
			.option("--skip", skip.to_string())
			.option("--max-count", count.to_string())
			.as_spelled();
		let log = texts.into_iter().fold(log, |log, text| log.option(option, text));
		self.listed_from(Commit::EVERYTHING, skip, log).await
	}

	/// a part of the commits that changed a file with some words in its path
	/// a merge is one of them where it has such a file unlike one of its sides
	async fn changing(&self, words: &str, skip: usize, count: usize) -> Result<Vec<Commit>, GitError> {
		// asked in a way that is no failure in the activity log where the words are no file, which is most of the time
		// and asked for every part, because a list keeps nothing about its search: a file of exactly this name
		// that comes or goes between two parts mixes the two lists, until the refresh that such a change brings
		// reads the list anew
		let named = ["ls-tree", "-z", "--full-tree", "--format=%(objecttype) %(path)", "HEAD"];
		let named = Invocation::git(Effect::Reads, &self.folder, &named).paths([words]);
		// without a commit there is no file, and the search below finds nothing
		let named = Self::read(&self.runner, named, Warnings::AreBesideThePoint).await;
		if named.is_ok_and(|named| named == format!("blob {words}\0").as_bytes()) {
			return self.followed(Path::new(words), skip, count).await;
		}
		// a star of this kind also stands for the slashes between folders, and every sign that git would read as
		// a pattern is one that was typed
		let mut part = String::from(":(icase)*");
		for sign in words.chars() {
			if matches!(sign, '*' | '?' | '[' | '\\') {
				part.push('\\');
			}
			part.push(sign);
		}
		part.push('*');
		// where a merge took these files as one of its sides has them, git would never read the other side, and a
		// file that came and went there would not be found
		let log = [&["--no-literal-pathspecs"], &Commit::LIST[..], &["--full-history"]].concat();
		let log = Invocation::git(Effect::Reads, &self.folder, &log)
			.option("--skip", skip.to_string())
			.option("--max-count", count.to_string())
			.paths([part]);
		self.listed_from(Commit::EVERYTHING, skip, log).await
	}

	/// how many files a search for a part of a path that no file has goes on with, because each one is looked for by
	/// its whole name and the ones after these are hardly like it anymore
	const SIMILAR_FILES: usize = 50;

	/// a part of the commits that changed one of the files whose paths come near some words
	/// only the files that git tracks now are known by name, so one that is gone is found by a part of its path alone
	async fn changing_similar(&self, words: &str, skip: usize, count: usize) -> Result<Vec<Commit>, GitError> {
		let files = self.files_of(None).await?;
		let names = files.iter().map(|file| file.to_string_lossy());
		let names = names.collect::<Vec<_>>();
		let closest = Query::new(words).closest_files(names.iter().map(AsRef::as_ref));
		// without a file git would list every commit
		if closest.is_empty() {
			return Ok(Vec::new());
		}
		let closest = closest.into_iter().take(Self::SIMILAR_FILES);
		let log = [&Commit::LIST[..], &["--full-history"]].concat();
		let log = Invocation::git(Effect::Reads, &self.folder, &log)
			.option("--skip", skip.to_string())
			.option("--max-count", count.to_string())
			.paths(closest.map(|place| &files[place]));
		self.listed_from(Commit::EVERYTHING, skip, log).await
	}

	/// a part of the commits of what is checked out that changed one file
	/// a merge is asked for what it changed beyond joining its sides, which git finds by merging them again, with
	/// the programs that the repository names for merging
	async fn followed(&self, path: &Path, skip: usize, count: usize) -> Result<Vec<Commit>, GitError> {
		self.check_programs().await?;
		let checked_out = self.starts(Commit::CHECKED_OUT, skip).await?;
		// a branch without a commit has no history, and git would refuse to list one
		if checked_out.is_empty() {
			return Ok(Vec::new());
		}
		let read = |merges: &'static str, count: usize| {
			let log = self.follow(path, &[merges, "--no-patch"], &checked_out);
			let log = log.option("--max-count", count.to_string());
			Self::read(&self.runner, log, Warnings::SpoilTheAnswer)
		};
		// where git is told to skip some commits it also counts those that never touched the file, so the ones in
		// front are left out here
		let wanted = skip.saturating_add(count);
		let mut asked = wanted;
		let mut changed = None::<HashSet<String>>;
		let commits = loop {
			let mut output = read("--diff-merges=remerge", asked).await;
			if matches!(output, Err(GitError::Refused(_) | GitError::Warned(_))) {
				// git counts a merge it could not do again, and stops at one whose files are missing, so only
				// whole lists are the same for every part that is cut out of them
				asked = Self::EVERY_COMMIT;
				output = read("--diff-merges=remerge", asked).await;
			}
			let mut listed = match output {
				// merging again writes into the repository and reads every version of the file, which a disk that
				// can't be written or a clone without all files doesn't allow, and then the history is shown
				// without the merges that git didn't get to instead of not at all
				Err(GitError::Refused(outcome) | GitError::Warned(outcome)) => {
					let mut listed = Self::listed_in(&outcome.output)?;
					let known = listed.iter().map(|commit| commit.hash.clone());
					let known = known.collect::<HashSet<_>>();
					// not more than wanted, because further down git can need a missing file for this list too
					let others = Self::listed_in(&read("--diff-merges=off", wanted).await?)?;
					let others = others.into_iter();
					listed.extend(others.filter(|commit| !known.contains(&commit.hash)));
					listed
				}
				output => Self::listed_in(&output?)?,
			};
			let ended = listed.len() < asked;
			// more than two sides can't be merged again, and git lists every such merge instead
			if changed.is_none() && listed.iter().any(|commit| commit.parents.len() > 2) {
				changed = Some(self.changed_by_merges(path, &checked_out).await?);
			}
			if let Some(changed) = &changed {
				listed.retain(|commit| commit.parents.len() <= 2 || changed.contains(&commit.hash));
			}
			if ended || listed.len() >= wanted {
				break listed;
			}
			// git counted the merges that were taken out, and there can be many more of them further down, so
			// asking for only as many as are missing would read the history again for each
			asked = asked.saturating_mul(2);
		};
		Ok(commits.into_iter().skip(skip).take(count).collect())
	}

	/// the merges of more than two sides in which the file is as none of the sides had it
	/// following asks that under the name the file had at that time, but can miss a merge with a side that has the
	/// file under another name, so git is also asked without following, under the name of today
	/// still left out are a merge with such a side when the file was renamed again later, every merge of more than
	/// two sides from before one of two sides that moved the file itself, and one on a line beside the newest
	/// rename, where following loses the other commits too
	/// listed by mistake can be one that changed another file of this name, when a merge of two sides gave the file
	/// its name of today
	async fn changed_by_merges(&self, path: &Path, checked_out: &[u8]) -> Result<HashSet<String>, GitError> {
		let merges = ["--diff-merges=combined", "--name-only", "--format=%x00%H"];
		let merges = self.follow(path, &merges, checked_out);
		let mut found = match Self::read(&self.runner, merges, Warnings::SpoilTheAnswer).await {
			// this can need a file that a clone without all files doesn't have
			Err(GitError::Refused(_) | GitError::Warned(_)) => HashSet::new(),
			output => Commit::with_names(&output?).ok_or(GitError::Unreadable(Unreadable::History))?,
		};
		let under_this_name = |options: &[&'static str], commits: Vec<u8>| {
			let merges = ["--min-parents=3", "--no-follow"];
			let merges = [&Commit::LIST[..], &merges, options].concat();
			let merges = Invocation::git(Effect::Reads, &self.folder, &merges).paths([path]);
			self.listed_by(merges.input(commits))
		};
		let mut merges = under_this_name(&[], checked_out.to_vec()).await?;
		if merges.iter().any(|commit| !found.contains(&commit.hash)) {
			// before the file got its name of today, another file can have had that name
			let renames = ["--diff-merges=off", "--no-patch", "--diff-filter=RC", "--max-count=1"];
			let renamed = match self.listed_by(self.follow(path, &renames, checked_out)).await {
				// git stops at the same missing file when it lists the history, so no merge below it is asked for
				Err(GitError::Refused(_) | GitError::Warned(_)) => Vec::new(),
				renamed => renamed?,
			};
			if let Some(commit) = renamed.first() {
				let since = [checked_out, b"^", commit.hash.as_bytes(), b"\n"].concat();
				merges = under_this_name(&["--ancestry-path"], since).await?;
			}
		}
		found.extend(merges.into_iter().map(|commit| commit.hash));
		Ok(found)
	}

	/// git follows the file through its renames and decides by what each commit changed, so my own settings must
	/// not hide the changes of a first commit
	/// git's guess that a file belongs into a folder the other side renamed is no part of joining the sides, or a
	/// merge that kept the file in its place would look like the one that renamed it
	fn follow(&self, path: &Path, options: &[&'static str], checked_out: &[u8]) -> Invocation {
		let follow = [&Commit::LIST[..], &["--follow"], options].concat();
		Invocation::git(Effect::Reads, &self.folder, &follow)
			.setting("log.showRoot", "true")
			.setting("merge.directoryRenames", "false")
			.paths([path])
			.input(checked_out.to_vec())
	}

	pub(super) async fn listed_by(&self, log: Invocation) -> Result<Vec<Commit>, GitError> {
		let output = Self::read(&self.runner, log, Warnings::SpoilTheAnswer).await?;
		Self::listed_in(&output)
	}

	fn listed_in(output: &[u8]) -> Result<Vec<Commit>, GitError> {
		Commit::parse(output).ok_or(GitError::Unreadable(Unreadable::History))
	}

	/// every commit that waits to be pushed or to be pulled, which git refuses to say where no branch is followed
	pub async fn waiting(&self) -> Result<HashMap<String, Waiting>, GitError> {
		let list = ["rev-list", "--left-right", "--stdin"];
		let list = Invocation::git(Effect::Reads, &self.folder, &list).input(b"HEAD...@{upstream}\n".to_vec());
		let listed = Self::read(&self.runner, list, Warnings::SpoilTheAnswer).await?;
		let lines = listed.split(|byte| *byte == b'\n').filter(|line| !line.is_empty());
		let waiting = lines.map(|line| match line {
			[b'<', hash @ ..] => Some((Field::hash(hash)?, Waiting::ToPush)),
			[b'>', hash @ ..] => Some((Field::hash(hash)?, Waiting::ToPull)),
			_ => None,
		});
		let waiting = waiting.collect::<Option<_>>();
		waiting.ok_or(GitError::Unreadable(Unreadable::History))
	}

	/// the commits that only this branch holds, named in full as in `refs/heads/topic`
	/// they are what nothing shows anymore once the branch is deleted
	pub async fn only_on(&self, branch: &[u8]) -> Result<Vec<Commit>, GitError> {
		// a name starts with `refs/`, so no line of the input can be taken for an option that i didn't write
		let revisions = [branch, b"\n--not\n--exclude=", Self::short(branch), b"\n", Commit::EVERYTHING].concat();
		let log = Invocation::git(Effect::Reads, &self.folder, &Commit::LIST).input(revisions);
		self.listed_by(log).await
	}

	/// the commits that a commit holds, named by its hash, and that no branch, remote branch or tag holds
	/// they are what nothing shows anymore once a working tree goes that has the commit checked out by itself
	pub(super) async fn on_no_branch(&self, commit: &str) -> Result<Vec<Commit>, GitError> {
		// a hash has nothing but digits, so no line of the input can be taken for an option that i didn't write
		if Field::hash(commit.as_bytes()).is_none() {
			return Err(GitError::NoSuchCommit);
		}
		let revisions = format!("{commit}\n--not\n--branches\n--remotes\n--tags\n");
		let log = Invocation::git(Effect::Reads, &self.folder, &Commit::LIST).input(revisions.into_bytes());
		self.listed_by(log).await
	}

	/// the commits that no branch, remote branch or tag holds and that go with this working tree: checked out
	/// there, under a reference of its own, or changes that a merge or a rebase put aside until it ends
	/// a rebase keeps the hash of such changes in a file, which is given here
	pub(super) async fn only_in_this_tree(&self, put_aside: Option<String>) -> Result<Vec<Commit>, GitError> {
		// an empty line would end the input before the part that leaves commits out
		let put_aside = put_aside.map_or_else(String::new, |hash| format!("{hash}\n"));
		let revisions =
			format!("HEAD\nMERGE_AUTOSTASH\n--glob=refs/worktree\n{put_aside}--not\n--branches\n--remotes\n--tags\n");
		let log = Invocation::git(Effect::Reads, &self.folder, &Commit::LIST).input(revisions.into_bytes());
		self.listed_by(log).await
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{Commit, Search, Waiting},
		crate::{
			command::{Effect, Invocation},
			git::{GitError, Graph, Unreadable},
			query::Query,
			sandbox::{Random, Sandbox},
		},
		std::{
			collections::{HashMap, HashSet},
			ffi::OsString,
			fs,
			os::unix::{
				ffi::OsStringExt,
				fs::{PermissionsExt, symlink},
			},
			path::{Path, PathBuf},
			process::Command,
			slice,
		},
	};

	impl Sandbox {
		/// what a search that finds nothing lists instead
		fn similar(&self, folder: &Path, search: Search) -> Vec<String> {
			let commits = smol::block_on(self.open(folder).similar(&search, 0, 1000));
			let commits = commits.expect("a list").into_iter();
			commits.map(|commit| commit.subject.to_string_lossy().into_owned()).collect()
		}

		fn found(&self, folder: &Path, search: Search) -> Vec<String> {
			let commits = smol::block_on(self.open(folder).search(&search, 0, 1000)).expect("a list");
			let subjects = commits.iter().map(|commit| commit.subject.to_string_lossy().into_owned());
			subjects.collect()
		}

		pub(crate) fn written_by_author(&self, folder: &Path, author: &str, message: &str) {
			let commit = Invocation::git(Effect::Writes, folder, &["commit", "--quiet", "--allow-empty"])
				.option("--author", author)
				.option("--message", message);
			assert!(self.run(commit).succeeded());
		}
	}

	#[test]
	fn short_test_hash_of_any_length_and_none() {
		assert_eq!(Commit::short(&"0123456789abcdef".repeat(4)), "01234567");
		assert_eq!(Commit::short("0123456789abcdef0123456789abcdef01234567"), "01234567");
		// git never gives one this short, and a row must not panic over it
		assert_eq!(Commit::short("abc"), "abc");
		assert_eq!(Commit::short(""), "");
	}

	#[test]
	fn waiting_test_every_commit_that_only_one_side_has_and_no_other() {
		let sandbox = Sandbox::new();
		let config = "[init]\n\tdefaultObjectFormat = sha256\n";
		fs::write(sandbox.root().join("home/.gitconfig"), config).expect("written");
		let (folder, elsewhere) = sandbox.with_remote("waiting");
		let waiting = || smol::block_on(sandbox.open(&folder).waiting()).expect("the list is readable");
		assert_eq!(waiting(), HashMap::new());
		// two commits here, of which one came in with a merge, and the merge itself
		let mut expected = HashMap::new();
		let mut push = |options: &[&'static str]| {
			let commit = sandbox.text(&folder, options);
			expected.insert(commit, Waiting::ToPush);
		};
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "side"]);
		sandbox.commit(&folder, "side", "1\n");
		push(&["rev-parse", "HEAD"]);
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		sandbox.commit(&folder, "mine", "1\n");
		push(&["rev-parse", "HEAD"]);
		sandbox.git(&folder, &["merge", "--quiet", "--no-edit", "side"]);
		push(&["rev-parse", "HEAD"]);
		assert_eq!(waiting(), expected);
		for content in ["1\n", "2\n"] {
			let theirs = sandbox.pushed_from(&elsewhere, "theirs", content);
			expected.insert(theirs, Waiting::ToPull);
		}
		sandbox.git(&folder, &["fetch", "--quiet"]);
		// a file that is named like what git is asked for doesn't get in the way
		fs::write(folder.join("HEAD...@{upstream}"), "").expect("written");
		assert_eq!(waiting(), expected);
		// a branch that follows nothing, and no branch at all, have no other side
		for alone in [&["checkout", "--quiet", "side"][..], &["checkout", "--quiet", "--detach"]] {
			sandbox.git(&folder, alone);
			let refused = smol::block_on(sandbox.open(&folder).waiting());
			assert!(matches!(refused, Err(GitError::Refused(_))), "{alone:?}");
		}
	}

	#[test]
	fn waiting_test_answer_that_says_no_side_or_no_hash_is_refused() {
		for answer in ["abc123", "<", ">nothex", "=abc123", "<abc123\nabc124"] {
			let sandbox = Sandbox::with_program(&format!("printf '{answer}\n'"));
			let refused = smol::block_on(sandbox.open(sandbox.root()).waiting());
			let unreadable = GitError::Unreadable(Unreadable::History);
			assert_eq!(refused, Err(unreadable), "{answer:?}");
		}
	}

	#[test]
	fn search_test_words_are_found_as_written_in_any_case_on_every_branch_and_nowhere_else() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("search");
		sandbox.written_by_author(&folder, "Ada <ada@example.com>", "Fix the parser\n\nIt read a.c as abc");
		sandbox.written_by_author(&folder, "Grace <grace@example.org>", "abc is three letters");
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "other"]);
		sandbox.written_by_author(&folder, "Ada <ada@example.com>", "--all [x on the other branch");
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		// what the app keeps for undo is in no list
		sandbox.written_by_author(&folder, "Ada <ada@example.com>", "kept for undo");
		sandbox.git(&folder, &["update-ref", "refs/gooey/undo/1", "HEAD"]);
		sandbox.git(&folder, &["reset", "--quiet", "--hard", "HEAD~1"]);
		sandbox.written_by_author(&folder, "Zo\u{eb} <zoe@test.net>", "\u{dc}ber cool");
		let message = |words: &str| sandbox.found(&folder, Search::Message(String::from(words)));
		// in the first line and in the lines below, whatever the case
		assert_eq!(message("PARSER"), ["Fix the parser"]);
		// also where the letters are not the plain ones
		assert_eq!(message("\u{fc}BER"), ["\u{dc}ber cool"]);
		assert_eq!(message("read A.C as"), ["Fix the parser"]);
		// a dot is a dot, and a bracket that opens nothing is no mistake
		assert_eq!(message("a.c"), ["Fix the parser"]);
		assert_eq!(message("abc"), ["abc is three letters", "Fix the parser"]);
		assert_eq!(message("[x"), ["--all [x on the other branch"]);
		assert_eq!(message("--all"), ["--all [x on the other branch"]);
		assert_eq!(message("kept for undo"), [""; 0]);
		assert_eq!(message("nothing of that kind"), [""; 0]);
		let author = |words: &str| sandbox.found(&folder, Search::Author(String::from(words)));
		assert_eq!(author("grace"), ["abc is three letters"]);
		assert_eq!(author("ZO\u{cb}"), ["\u{dc}ber cool"]);
		assert_eq!(author("EXAMPLE.COM"), ["--all [x on the other branch", "Fix the parser"]);
		assert_eq!(author("a.a@"), [""; 0]);
		// the list comes in parts, like the history
		let part = smol::block_on(sandbox.open(&folder).search(&Search::Message(String::from("a")), 1, 1));
		let part = part.expect("a list");
		assert_eq!(part.len(), 1);
		assert_eq!(part[0].subject, "abc is three letters");
	}

	#[test]
	fn search_test_every_word_is_found_in_any_order_in_a_message_and_in_one_person() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("words");
		sandbox.written_by_author(
			&folder,
			"Ada King Lovelace <ada@example.com>",
			"Fix the parser\n\nIt read numbers wrong",
		);
		sandbox.written_by_author(&folder, "Ada <a.b@example.com>", "parser of numbers");
		sandbox.written_by_author(&folder, "Grace <king@example.org>", "a+b (c) $1 ^top {2}");
		let message = |words: &str| sandbox.found(&folder, Search::Message(String::from(words)));
		assert_eq!(message("numbers FIX"), ["Fix the parser"]);
		assert_eq!(message("numbers  parser"), ["parser of numbers", "Fix the parser"]);
		assert_eq!(message("fix gone"), [""; 0]);
		assert_eq!(message("{2} a+b ^top $1 (c)"), ["a+b (c) $1 ^top {2}"]);
		let author = |words: &str| sandbox.found(&folder, Search::Author(String::from(words)));
		// git alone would find the author that has any one of them
		assert_eq!(author("lovelace ADA"), ["Fix the parser"]);
		assert_eq!(author("king example.org"), ["a+b (c) $1 ^top {2}"]);
		assert_eq!(author("ada grace"), [""; 0]);
		// one word can be a part of the other one
		assert_eq!(author("ada da king"), ["Fix the parser"]);
		// no sign is a pattern, also where several words make one
		assert_eq!(author("ada a.b@"), ["parser of numbers"]);
		assert_eq!(author("ada a.a@"), [""; 0]);
		assert_eq!(author("ada .*"), [""; 0]);
		assert_eq!(author("ada x|"), [""; 0]);
		assert_eq!(author("--all ada"), [""; 0]);
	}

	#[test]
	fn search_test_accent_is_found_in_either_spelling() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("spellings");
		let tree = sandbox.text(&folder, &["write-tree"]);
		// written straight into the store, because git on a mac makes one sign of the two on its command line
		for (branch, name, message, at) in
			[("main", "Zoe\u{308}", "cafe\u{301} opens", 1), ("other", "Zo\u{eb}", "caf\u{e9} closes", 2)]
		{
			let person = format!("{name} <z@example.com> 170000000{at} +0000");
			let commit = format!("tree {tree}\nauthor {person}\ncommitter {person}\n\n{message}\n");
			sandbox.raw_commit(&folder, branch, commit.into_bytes());
		}
		let both = ["caf\u{e9} closes", "cafe\u{301} opens"];
		for spelled in ["CAF\u{c9}", "cafe\u{301}"] {
			let search = Search::Message(String::from(spelled));
			assert_eq!(sandbox.found(&folder, search), both, "{spelled}");
		}
		for spelled in ["zo\u{eb}", "zoe\u{308}"] {
			let search = Search::Author(String::from(spelled));
			assert_eq!(sandbox.found(&folder, search), both, "{spelled}");
		}
	}

	#[test]
	fn similar_test_a_typo_finds_the_message_and_the_person_and_no_sign_is_a_pattern() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("typos");
		sandbox.written_by_author(&folder, "Dominik <me@example.com>", "Tidy up\n\nMerge the *branch* of `a.b.c.d`");
		sandbox.written_by_author(&folder, "Grace <g@example.org>", "fix \u{fc}bung");
		let message = |words: &str| sandbox.similar(&folder, Search::Message(String::from(words)));
		for words in ["mrege", "mege", "merrge", "MARGE", "brnach mrege", "merg* the"] {
			assert_eq!(message(words), ["Tidy up"], "{words}");
		}
		assert_eq!(message("\u{fc}bugn"), ["fix \u{fc}bung"]);
		assert_eq!(message("ubung"), ["fix \u{fc}bung"]);
		// a short word has to be right, and one typo is all that a longer one may have
		assert_eq!(message("mrege fxi"), [""; 0]);
		assert_eq!(message("mereg branhc"), ["Tidy up"]);
		assert_eq!(message("mrgr"), [""; 0]);
		assert_eq!(message("fxi"), [""; 0]);
		// signs stand for themselves, and one of them can be the typo
		assert_eq!(message("a.b,c.d"), ["Tidy up"]);
		assert_eq!(message("a,b,c.d"), [""; 0]);
		assert_eq!(message(".*.*"), [""; 0]);
		assert_eq!(message("[x-z]"), [""; 0]);
		assert_eq!(message("(|a)"), [""; 0]);
		let author = |words: &str| sandbox.similar(&folder, Search::Author(String::from(words)));
		assert_eq!(author("domniik"), ["Tidy up"]);
		assert_eq!(author("exmaple.com domink"), ["Tidy up"]);
		assert_eq!(author("domink grace"), [""; 0]);
		let committer = Search::Committer(String::from("nobdy"));
		assert_eq!(sandbox.similar(&folder, committer), [""; 0]);
	}

	#[test]
	fn similar_test_message_with_bytes_that_are_no_text_is_searched_and_stops_nothing() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("bytes");
		let tree = sandbox.text(&folder, &["write-tree"]);
		let person = "A <a@example.com> 1700000000 +0000";
		let head = format!("tree {tree}\nauthor {person}\ncommitter {person}\n");
		for (branch, encoding, message) in [
			("one", "", &b"\xE9\xFF merge\n"[..]),
			("two", "encoding ISO-8859-1\n", b"merge \xFCbung\n"),
			("three", "", "merge \u{fc}bung\n".as_bytes()),
		] {
			let commit = [head.as_bytes(), encoding.as_bytes(), b"\n", message].concat();
			sandbox.raw_commit(&folder, branch, commit);
		}
		let search = |words: &str| Search::Message(String::from(words));
		assert_eq!(sandbox.similar(&folder, search("mrege")).len(), 3);
		assert_eq!(sandbox.similar(&folder, search("\u{dc}bugn")).len(), 2);
		// an accent makes a pattern of a search without a typo too
		assert_eq!(sandbox.found(&folder, search("merge \u{dc}BUNG")).len(), 2);
	}

	#[test]
	fn similar_test_git_finds_with_a_pattern_what_the_same_words_find_in_a_list() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("agree");
		let mut random = Random(11);
		let mut word = |length: usize| {
			let letters = random.bytes(b"ab.*", length);
			String::from_utf8(letters).expect("plain letters")
		};
		let messages = (0..12).map(|_| word(9)).collect::<Vec<_>>();
		for message in &messages {
			sandbox.committed_as(&folder, message);
		}
		let mut hits = 0;
		for typed in (0..80).map(|_| word(6)) {
			let query = Query::new(&typed);
			let expected = messages.iter().rev().filter(|text| query.is_nearly_in(text));
			let expected = expected.collect::<Vec<_>>();
			hits += expected.len();
			let found = sandbox.similar(&folder, Search::Message(typed.clone()));
			assert_eq!(found.iter().collect::<Vec<_>>(), expected, "{typed}");
		}
		assert!(hits > 20, "{hits}");
	}

	#[test]
	fn similar_test_file_is_found_by_letters_with_gaps_and_by_a_typo_and_git_gets_its_plain_name() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("near a path");
		fs::create_dir_all(folder.join("src/ui")).expect("a folder");
		for name in ["src/ui/history.rs", "src/ui/[x]*.rs", "-notes", "other"] {
			fs::write(folder.join(name), format!("{name}\n")).expect("written");
			sandbox.git(&folder, &["add", "--all"]);
			sandbox.committed_as(&folder, name);
		}
		let path = |words: &str| sandbox.similar(&folder, Search::Path(String::from(words)));
		assert_eq!(path("uihist"), ["src/ui/history.rs"]);
		assert_eq!(path("histroy.rs"), ["src/ui/history.rs"]);
		assert_eq!(path("history ui"), ["src/ui/history.rs"]);
		// a name full of signs leads to that file alone
		assert_eq!(path("[*r"), ["src/ui/[x]*.rs"]);
		assert_eq!(path("nots"), ["-notes"]);
		// nothing at all is not everything
		assert_eq!(path("zzz"), [""; 0]);
		let file = Search::File(PathBuf::from("othr"));
		assert_eq!(sandbox.similar(&folder, file), [""; 0]);
	}

	#[test]
	fn similar_test_refusal_of_a_later_part_is_told_and_the_list_does_not_look_complete() {
		// as from a git without perl patterns, or from one that stops at a damaged commit further down
		let sandbox = Sandbox::with_program("echo 'fatal: refused' >&2; exit 128");
		let repository = sandbox.open(sandbox.root());
		let search = Search::Message(String::from("mrege"));
		let first = smol::block_on(repository.similar(&search, 0, 10));
		assert_eq!(first, Ok(Vec::new()));
		let second = smol::block_on(repository.similar(&search, 10, 10));
		assert!(matches!(second, Err(GitError::Refused(_))), "{second:?}");
	}

	#[test]
	fn similar_test_password_in_the_words_is_not_guessed_at_and_not_shown_in_pieces() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("secret");
		sandbox.committed_as(&folder, "start");
		for typed in ["https://me:hunter2secret@example.com/x", "token: hunter2secret"] {
			for search in
				[Search::Message(String::from(typed)), Search::Author(String::from(typed)), Search::Path(String::from(typed))]
			{
				assert_eq!(sandbox.found(&folder, search.clone()), [""; 0]);
				assert_eq!(sandbox.similar(&folder, search), [""; 0]);
			}
		}
		assert!(!sandbox.log_shows(b"hunter2"));
	}

	#[test]
	fn search_test_file_is_followed_through_its_renames_under_any_name() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("file history");
		for (number, name) in [
			"-dash",
			"with space",
			"caf\u{e9}",
			"line\nfeed",
			":(top)x",
			// a star is a name and not every file
			"*",
		]
		.into_iter()
		.enumerate()
		{
			let first = format!("first name {number}");
			// git takes a new file that is much like another one for a copy of it, so each has lines of its own
			let content = (0..5).map(|line| format!("{number} {line}\n")).collect::<String>();
			fs::write(folder.join(&first), &content).expect("written");
			sandbox.git(&folder, &["add", "--all"]);
			sandbox.committed_as(&folder, &format!("add {number}"));
			fs::rename(folder.join(&first), folder.join(name)).expect("renamed");
			sandbox.git(&folder, &["add", "--all"]);
			sandbox.committed_as(&folder, &format!("rename {number}"));
			fs::write(folder.join(name), format!("{content}changed\n")).expect("written");
			sandbox.git(&folder, &["add", "--all"]);
			sandbox.committed_as(&folder, &format!("change {number}"));
			assert_eq!(
				sandbox.found(&folder, Search::File(PathBuf::from(name))),
				[format!("change {number}"), format!("rename {number}"), format!("add {number}")],
				"{name:?}"
			);
		}
		assert_eq!(sandbox.found(&folder, Search::File(PathBuf::from("never there"))), [""; 0]);
		// the list comes in parts, with commits of other files between the ones of this file
		let star = Search::File(PathBuf::from("*"));
		let part = |skip: usize| {
			let commits = smol::block_on(sandbox.open(&folder).search(&star, skip, 1)).expect("a list");
			let subjects = commits.iter().map(|commit| commit.subject.to_string_lossy().into_owned());
			subjects.collect::<Vec<_>>()
		};
		sandbox.committed_as(&folder, "nothing to do with the file");
		assert_eq!(part(0), ["change 5"]);
		assert_eq!(part(1), ["rename 5"]);
		assert_eq!(part(2), ["add 5"]);
		assert_eq!(part(3), [""; 0]);
	}

	#[test]
	fn search_test_part_of_a_path_finds_every_file_with_it_and_no_sign_in_it_is_a_pattern() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("part of a path");
		fs::create_dir_all(folder.join("doc/Sponsors")).expect("a folder");
		for name in [
			"doc/Sponsors/Logo.PNG",
			"doc/notes.txt",
			"pngs",
			"a*b",
			"a-b",
			"what?",
			"[x]",
			"back\\slash",
			":(top)",
			"-dash",
			"caf\u{e9}",
		] {
			fs::write(folder.join(name), format!("{name}\n")).expect("written");
			sandbox.git(&folder, &["add", "--all"]);
			sandbox.committed_as(&folder, name);
		}
		let path = |words: &str| sandbox.found(&folder, Search::Path(String::from(words)));
		// the newest first, in any case, also in the name of a folder and over the slash between two
		assert_eq!(path("png"), ["pngs", "doc/Sponsors/Logo.PNG"]);
		assert_eq!(path("sponsors"), ["doc/Sponsors/Logo.PNG"]);
		assert_eq!(path("ors/lo"), ["doc/Sponsors/Logo.PNG"]);
		assert_eq!(path("doc/"), ["doc/notes.txt", "doc/Sponsors/Logo.PNG"]);
		assert_eq!(path("\u{e9}"), ["caf\u{e9}"]);
		// every sign stands for itself, where git would take a star for anything and a colon or a dash for an order
		assert_eq!(path("*"), ["a*b"]);
		assert_eq!(path("a*"), ["a*b"]);
		assert_eq!(path("?"), ["what?"]);
		assert_eq!(path("[x"), ["[x]"]);
		assert_eq!(path("[a-z]"), [""; 0]);
		assert_eq!(path("\\"), ["back\\slash"]);
		assert_eq!(path(":(top)"), [":(top)"]);
		assert_eq!(path(":"), [":(top)"]);
		assert_eq!(path("-d"), ["-dash"]);
		assert_eq!(path("--all"), [""; 0]);
		assert_eq!(path("nowhere"), [""; 0]);
	}

	#[test]
	fn search_test_part_of_a_path_looks_in_every_branch_and_a_whole_path_follows_that_file() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("whole path");
		let content = (0..5).map(|line| format!("line {line}\n"));
		fs::write(folder.join("old name"), content.collect::<String>()).expect("written");
		sandbox.git(&folder, &["add", "--all"]);
		sandbox.committed_as(&folder, "add");
		fs::rename(folder.join("old name"), folder.join("name.png")).expect("renamed");
		sandbox.git(&folder, &["add", "--all"]);
		sandbox.committed_as(&folder, "rename");
		sandbox.git(&folder, &["switch", "--quiet", "--create", "side"]);
		fs::write(folder.join("other.png"), "side\n").expect("written");
		sandbox.git(&folder, &["add", "--all"]);
		sandbox.committed_as(&folder, "on the side");
		sandbox.git(&folder, &["switch", "--quiet", "main"]);
		let path = |words: &str| sandbox.found(&folder, Search::Path(String::from(words)));
		// the same commits as a search for a message or an author, so also those of a branch beside this one
		assert_eq!(path("png"), ["on the side", "rename"]);
		// one file by its whole name is asked for with the names it had before, which a part of it is not
		assert_eq!(path("name.png"), ["rename", "add"]);
		assert_eq!(path("NAME.png"), ["rename"]);
		// the file of the other branch is none of what is checked out
		assert_eq!(path("other.png"), ["on the side"]);
		// the list comes in parts
		let part = |skip: usize| {
			let search = Search::Path(String::from("png"));
			let commits = smol::block_on(sandbox.open(&folder).search(&search, skip, 1)).expect("a list");
			let subjects = commits.iter().map(|commit| commit.subject.to_string_lossy().into_owned());
			subjects.collect::<Vec<_>>()
		};
		assert_eq!(part(0), ["on the side"]);
		assert_eq!(part(1), ["rename"]);
		assert_eq!(part(2), [""; 0]);
	}

	#[test]
	fn search_test_part_of_a_path_finds_a_file_that_came_and_went_on_a_merged_side() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("came and went");
		sandbox.committed_as(&folder, "start");
		sandbox.git(&folder, &["switch", "--quiet", "--create", "side"]);
		fs::write(folder.join("logo.png"), "a picture\n").expect("written");
		sandbox.git(&folder, &["add", "--all"]);
		sandbox.committed_as(&folder, "add logo");
		sandbox.git(&folder, &["rm", "--quiet", "logo.png"]);
		sandbox.committed_as(&folder, "remove logo");
		sandbox.git(&folder, &["switch", "--quiet", "main"]);
		sandbox.committed_as(&folder, "main moves on");
		let merge = ["merge", "--quiet", "--no-ff", "--message=join", "side"];
		sandbox.git(&folder, &merge);
		sandbox.git(&folder, &["branch", "--quiet", "--delete", "side"]);
		// the merge has the file as little as the side of main, which is where git would stop reading
		let found = ["remove logo", "add logo"];
		assert_eq!(sandbox.found(&folder, Search::Path(String::from("png"))), found);
		assert_eq!(sandbox.found(&folder, Search::Message(String::from("logo"))), found);
		// in parts as well
		let search = Search::Path(String::from("png"));
		let part = smol::block_on(sandbox.open(&folder).search(&search, 1, 1)).expect("a list");
		assert_eq!(part.len(), 1);
		assert_eq!(part[0].subject, "add logo");
	}

	#[test]
	fn search_test_repository_without_a_commit_has_nothing_to_find() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("unborn");
		for search in [
			Search::Message(String::new()),
			Search::Author(String::from("a")),
			Search::File(PathBuf::from("file")),
			Search::Path(String::from("file")),
		] {
			assert_eq!(sandbox.found(&folder, search.clone()), [""; 0], "{search:?}");
		}
	}

	impl Sandbox {
		fn subjects(&self, folder: &Path) -> Vec<String> {
			let commits = smol::block_on(self.open(folder).history(0, 1000)).expect("a history");
			commits.iter().map(|commit| commit.subject.to_string_lossy().into_owned()).collect()
		}

		pub(crate) fn committed_as(&self, folder: &Path, subject: &str) {
			let commit = Invocation::git(Effect::Writes, folder, &["commit", "--quiet", "--allow-empty"]);
			assert!(self.run(commit.option("--message", subject)).succeeded());
		}
	}

	impl Sandbox {
		fn only_on(&self, folder: &Path, branch: &str) -> Vec<String> {
			let branch = format!("refs/heads/{branch}");
			let commits = smol::block_on(self.open(folder).only_on(branch.as_bytes())).expect("a list");
			let subjects = commits.iter().map(|commit| commit.subject.to_string_lossy().into_owned());
			subjects.collect()
		}
	}

	#[test]
	fn on_no_branch_test_commits_under_a_name_are_not_counted_and_a_word_is_never_read_as_an_option() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("no name");
		let subjects = |commit: &str| {
			let commits = smol::block_on(sandbox.open(&folder).on_no_branch(commit)).expect("a list");
			let subjects = commits.iter().map(|commit| commit.subject.to_string_lossy().into_owned());
			subjects.collect::<Vec<_>>()
		};
		let head = || sandbox.text(&folder, &["rev-parse", "HEAD"]);
		// what is checked out is no name that lasts, so it counts for nothing here
		sandbox.git(&folder, &["checkout", "--quiet", "--detach"]);
		assert_eq!(subjects(&head()), [""; 0]);
		sandbox.committed_as(&folder, "tagged");
		sandbox.git(&folder, &["tag", "kept"]);
		sandbox.committed_as(&folder, "pushed");
		sandbox.git(&folder, &["push", "--quiet", "origin", "HEAD:refs/heads/pushed"]);
		sandbox.committed_as(&folder, "on a branch");
		sandbox.git(&folder, &["branch", "topic"]);
		sandbox.committed_as(&folder, "older");
		sandbox.committed_as(&folder, "newer");
		assert_eq!(subjects(&head()), ["newer", "older"]);
		sandbox.git(&folder, &["tag", "--delete", "kept"]);
		sandbox.git(&folder, &["branch", "--quiet", "-D", "topic"]);
		assert_eq!(subjects(&head()), ["newer", "older", "on a branch"]);
		// every commit of the repository would be listed if one of these were read as an option
		for word in ["--all", "HEAD", "", "--branches\n--all", "abc --all"] {
			let listed = smol::block_on(sandbox.open(&folder).on_no_branch(word));
			assert_eq!(listed, Err(GitError::NoSuchCommit), "{word:?}");
		}
	}

	#[test]
	fn only_on_test_commits_that_a_tag_a_remote_branch_or_another_branch_holds_are_not_counted() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("only");
		sandbox.committed_as(&folder, "root");
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "topic"]);
		sandbox.committed_as(&folder, "tagged");
		sandbox.git(&folder, &["tag", "kept"]);
		sandbox.committed_as(&folder, "on a remote");
		sandbox.git(&folder, &["update-ref", "refs/remotes/origin/topic", "HEAD"]);
		sandbox.committed_as(&folder, "on another branch too");
		sandbox.git(&folder, &["branch", "topic-2"]);
		sandbox.committed_as(&folder, "only here 1");
		sandbox.committed_as(&folder, "only here 2");
		// what the app keeps for undo and what a stash holds would not show the commits to anybody
		sandbox.git(&folder, &["update-ref", "refs/gooey/undo/1", "HEAD"]);
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		assert_eq!(sandbox.only_on(&folder, "topic"), ["only here 2", "only here 1"]);
		assert_eq!(sandbox.only_on(&folder, "topic-2"), [""; 0]);
		assert_eq!(sandbox.only_on(&folder, "main"), [""; 0], "the checked-out branch is held by itself");
		// a branch whose name is the start of another one holds its own commits alone
		sandbox.git(&folder, &["branch", "topic-22", "topic"]);
		assert_eq!(sandbox.only_on(&folder, "topic"), [""; 0]);
		sandbox.git(&folder, &["branch", "--quiet", "-D", "topic-22"]);
		// checked out without a branch, the commits are still on screen
		sandbox.git(&folder, &["checkout", "--quiet", "--detach", "topic"]);
		assert_eq!(sandbox.only_on(&folder, "topic"), [""; 0]);
	}

	#[test]
	fn only_on_test_branch_with_a_pattern_in_its_name_and_a_repository_without_a_commit() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("patterns");
		assert_eq!(sandbox.only_on(&folder, "main"), [""; 0]);
		sandbox.committed_as(&folder, "root");
		// git allows these signs in a name, and as a pattern they would leave out more than the one branch
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "feature/{a,b}"]);
		sandbox.committed_as(&folder, "only here");
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "feature/a"]);
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		assert_eq!(sandbox.only_on(&folder, "feature/{a,b}"), [""; 0], "feature/a holds the same commit");
		sandbox.git(&folder, &["branch", "--quiet", "-D", "feature/a"]);
		assert_eq!(sandbox.only_on(&folder, "feature/{a,b}"), ["only here"]);
	}

	#[test]
	fn history_test_repository_without_a_commit_has_an_empty_history() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("unborn");
		assert_eq!(sandbox.subjects(&folder), [""; 0]);
	}

	#[test]
	fn history_test_every_branch_tag_and_what_is_checked_out_but_nothing_the_app_or_a_stash_keeps() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("all");
		sandbox.committed_as(&folder, "root");
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "side"]);
		sandbox.committed_as(&folder, "on a branch that is not checked out");
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		sandbox.git(&folder, &["checkout", "--quiet", "--detach"]);
		sandbox.committed_as(&folder, "only a tag points here");
		sandbox.git(&folder, &["tag", "kept"]);
		sandbox.committed_as(&folder, "checked out without a branch");
		// a stash, and a staged version that the app keeps for undo, are no part of the history
		fs::write(folder.join("file"), "stashed\n").expect("write");
		sandbox.git(&folder, &["add", "--all"]);
		sandbox.git(&folder, &["stash", "--quiet"]);
		fs::write(folder.join("file"), "staged\n").expect("write");
		sandbox.git(&folder, &["add", "--all"]);
		fs::write(folder.join("file"), "staged again\n").expect("write");
		smol::block_on(sandbox.open(&folder).stage(&[Path::new("file")])).expect("staged");
		assert!(sandbox.text(&folder, &["for-each-ref", "refs/gooey", "refs/stash"]).lines().count() >= 2);
		let mut subjects = sandbox.subjects(&folder);
		subjects.sort();
		let expected =
			["checked out without a branch", "on a branch that is not checked out", "only a tag points here", "root"];
		assert_eq!(subjects, expected);
	}

	#[test]
	fn history_test_children_come_before_parents_and_parts_fit_together() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("order");
		sandbox.committed_as(&folder, "root");
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "side"]);
		sandbox.committed_as(&folder, "side 1");
		sandbox.committed_as(&folder, "side 2");
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		sandbox.committed_as(&folder, "main 1");
		sandbox.git(&folder, &["merge", "--quiet", "--no-edit", "side"]);
		sandbox.committed_as(&folder, "after the merge");
		let repository = sandbox.open(&folder);
		let whole = smol::block_on(repository.history(0, 100)).expect("a history");
		assert_eq!(whole.len(), 6);
		for (position, commit) in whole.iter().enumerate() {
			for parent in &commit.parents {
				let of_parent = whole.iter().position(|other| other.hash == *parent).expect("the parent is listed");
				assert!(of_parent > position, "{:?} comes after its parent", commit.subject);
			}
		}
		assert_eq!(whole.iter().filter(|commit| commit.parents.len() == 2).count(), 1);
		// read in parts, the list is the same and the graph goes on where it stopped
		let parts = [(0, 2), (2, 3), (5, 100)]
			.map(|(skip, count)| smol::block_on(repository.history(skip, count)).expect("a history"));
		assert_eq!(parts.concat(), whole);
		let mut graph = Graph::default();
		let widest = whole.iter().map(|commit| graph.row(commit).lane).max();
		assert_eq!(widest, Some(1), "one branch beside the main line");
		assert_eq!(graph, Graph::default(), "a line runs out of the end of the history");
	}

	#[test]
	fn parse_test_names_and_subjects_of_every_kind_and_a_date_far_away() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("odd");
		let subject = "sub\tject with \u{fc}n\u{ef}code, \"quotes\" and a \\ backslash";
		let commit = Invocation::git(Effect::Writes, &folder, &["commit", "--quiet", "--allow-empty"])
			.option("--message", format!("{subject}\n\nand a body\nof two lines"))
			.option("--author", "Caf\u{e9} \u{1F980} <odd+name@example.invalid>")
			.option("--date", "2099-12-31T23:59:59+0000");
		assert!(sandbox.run(commit).succeeded());
		let commits = smol::block_on(sandbox.open(&folder).history(0, 10)).expect("a history");
		let expected = Commit {
			hash: sandbox.text(&folder, &["rev-parse", "HEAD"]),
			parents: Vec::new(),
			author: OsString::from("Caf\u{e9} \u{1F980}"),
			email: OsString::from("odd+name@example.invalid"),
			subject: OsString::from(subject),
			authored: Some(4_102_444_799),
		};
		assert_eq!(commits, [expected]);
	}

	#[test]
	fn history_test_file_branch_and_tag_that_are_named_like_what_is_checked_out() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("named head");
		sandbox.committed_as(&folder, "root");
		// on this disk a file named head is the same file as one named HEAD
		fs::write(folder.join("head"), "a file\n").expect("write");
		for reference in ["refs/heads/HEAD", "refs/tags/HEAD"] {
			let update = Invocation::git(Effect::Writes, &folder, &["update-ref"]).operand(reference);
			assert!(sandbox.run(update.and_then(|update| update.operand("HEAD")).expect("names")).succeeded());
		}
		assert_eq!(sandbox.subjects(&folder), ["root"]);
	}

	#[test]
	fn history_test_commit_with_a_broken_date_does_not_hide_the_others() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("broken date");
		sandbox.committed_as(&folder, "root");
		let (tree, root) =
			(sandbox.text(&folder, &["rev-parse", "HEAD^{tree}"]), sandbox.text(&folder, &["rev-parse", "HEAD"]));
		let dates = ["soon +0000", "-5 +0000", "99999999999999999999999 +0000", ""];
		for (number, date) in dates.into_iter().enumerate() {
			let commit = format!(
				"tree {tree}\nparent {root}\nauthor Somebody <mail@example.invalid> {date}\ncommitter Somebody <mail@example.invalid> 1700000000 +0000\n\nbroken date {date}\n"
			);
			sandbox.raw_commit(&folder, &format!("broken-{number}"), commit.into_bytes());
		}
		let commits = smol::block_on(sandbox.open(&folder).history(0, 100)).expect("a history");
		assert_eq!(commits.len(), 5);
		assert_eq!(commits.iter().filter(|commit| commit.authored.is_some()).count(), 1, "{commits:?}");
	}

	#[test]
	fn history_test_my_own_settings_for_logs_do_not_change_the_list() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("settings");
		// a commit that is signed with a throwaway key, in a repository that checks signatures in every log
		let key = sandbox.root().join("throwaway key");
		let made =
			Command::new("ssh-keygen").args(["-q", "-t", "ed25519", "-N", "", "-C", "test", "-f"]).arg(&key).status();
		assert!(made.expect("ssh-keygen runs").success());
		sandbox.git(&folder, &["config", "gpg.format", "ssh"]);
		let signing_key =
			Invocation::git(Effect::Writes, &folder, &["config"]).option("user.signingKey", key.with_extension("pub"));
		assert!(sandbox.run(signing_key).succeeded());
		let subject = "sign\u{e9}";
		let commit = Invocation::git(Effect::Writes, &folder, &["commit", "--quiet", "--allow-empty", "--gpg-sign"]);
		let signed = sandbox.run(commit.option("--message", subject));
		assert!(signed.succeeded(), "{}", String::from_utf8_lossy(&signed.errors));
		sandbox.git(&folder, &["config", "log.showSignature", "true"]);
		sandbox.git(&folder, &["config", "i18n.logOutputEncoding", "UTF-16"]);
		assert_eq!(sandbox.subjects(&folder), [subject]);
	}

	#[test]
	fn history_test_subject_with_a_secret_word_takes_nothing_out_of_the_activity_log() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("words");
		sandbox.committed_as(&folder, "root");
		sandbox.committed_as(&folder, "fix token handling");
		sandbox.committed_as(&folder, "rename the password field");
		assert_eq!(sandbox.subjects(&folder).len(), 3);
		let listed = sandbox.entries().pop().expect("the list is logged");
		assert!(listed.command.starts_with("git log "), "{}", listed.command);
		assert!(!listed.removed, "a hash was taken for a secret");
	}

	impl Sandbox {
		/// a commit with exactly these bytes, on a branch of its own
		pub(crate) fn raw_commit(&self, folder: &Path, branch: &str, commit: Vec<u8>) -> String {
			let options = ["hash-object", "-t", "commit", "-w", "--stdin", "--literally"];
			let written = self.run(Invocation::git(Effect::Writes, folder, &options).input(commit));
			assert!(written.succeeded());
			let hash = String::from(String::from_utf8_lossy(&written.output).trim());
			let update = Invocation::git(Effect::Writes, folder, &["update-ref"])
				.operand(format!("refs/heads/{branch}"))
				.and_then(|update| update.operand(&hash));
			assert!(self.run(update.expect("names")).succeeded());
			hash
		}
	}

	#[test]
	fn search_test_author_is_found_under_the_name_the_list_shows_beside_a_mailmap() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("mailmap", &[(".mailmap", b"New Name <new@example.com> <old@example.com>\n")]);
		sandbox.written_by_author(&folder, "Old Name <old@example.com>", "by the old name");
		let shown = smol::block_on(sandbox.open(&folder).history(0, 1)).expect("a history");
		assert_eq!(shown[0].author, "Old Name");
		assert_eq!(shown[0].email, "old@example.com");
		let author = |words: &str| sandbox.found(&folder, Search::Author(String::from(words)));
		assert_eq!(author("Old Name"), ["by the old name"]);
		assert_eq!(author("old@example.com"), ["by the old name"]);
	}

	#[test]
	fn search_test_words_with_a_line_feed_are_one_text_and_not_several() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("line feed");
		sandbox.committed_as(&folder, "unrelated");
		sandbox.committed_as(&folder, "only the first");
		sandbox.committed_as(&folder, "title\n\nthe first\nand the second");
		let message = |words: &str| sandbox.found(&folder, Search::Message(String::from(words)));
		assert_eq!(message("first\nand"), ["title"]);
	}

	#[test]
	fn search_test_pasted_line_feed_at_the_end_does_not_find_every_commit() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("pasted");
		sandbox.committed_as(&folder, "unrelated");
		sandbox.committed_as(&folder, "fix");
		for search in [Search::Message(String::from("nowhere\n")), Search::Author(String::from("nobody\n"))] {
			assert_eq!(sandbox.found(&folder, search.clone()), [""; 0], "{search:?}");
		}
	}

	#[test]
	fn search_test_author_words_on_two_lines_do_not_find_the_author_of_either_line() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("two authors");
		sandbox.written_by_author(&folder, "Ada <ada@example.com>", "by ada");
		sandbox.written_by_author(&folder, "Grace <grace@example.org>", "by grace");
		let author = |words: &str| sandbox.found(&folder, Search::Author(String::from(words)));
		assert_eq!(author("ada\ngrace"), [""; 0]);
		assert_eq!(author("ada\r\ngrace\n"), [""; 0]);
		// a line feed around the words is no second line, in the way a mac or windows writes it
		for around in ["\nada\r\n", "\r\nada", "ada\r\n\r\n"] {
			assert_eq!(author(around), ["by ada"], "{around:?}");
		}
	}

	#[test]
	fn search_test_author_and_committer_of_one_commit_are_each_found_under_their_own_choice_alone() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("two people");
		let tree = sandbox.text(&folder, &["write-tree"]);
		let [ada, grace] = ["Ada <ada@example.com>", "Grace <grace@example.org>"];
		let commit = format!("tree {tree}\nauthor {ada} 1700000000 +0000\ncommitter {grace} 1700000000 +0000\n\npicked\n");
		sandbox.raw_commit(&folder, "main", commit.into_bytes());
		let author = |words: &str| sandbox.found(&folder, Search::Author(String::from(words)));
		let committer = |words: &str| sandbox.found(&folder, Search::Committer(String::from(words)));
		assert_eq!((author("ADA"), committer("ada")), (vec![String::from("picked")], vec![]));
		assert_eq!((author("grace"), committer("GRACE")), (vec![], vec![String::from("picked")]));
		assert_eq!(committer("example.org"), ["picked"]);
		// no committer stands on two lines either, and a line feed around the words is no second line
		assert_eq!(committer("grace\nada"), [""; 0]);
		assert_eq!(committer("grace\r\n"), ["picked"]);
	}

	#[test]
	fn search_test_accent_written_as_two_signs_is_found_as_it_is_written() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("two signs");
		sandbox.git(&folder, &["config", "core.precomposeUnicode", "true"]);
		let tree = sandbox.text(&folder, &["write-tree"]);
		let person = "Zoe\u{308} <zoe@example.com> 1700000000 +0000";
		let commit = format!("tree {tree}\nauthor {person}\ncommitter {person}\n\ncafe\u{301} opens\n");
		sandbox.raw_commit(&folder, "main", commit.into_bytes());
		for search in [Search::Message(String::from("cafe\u{301}")), Search::Author(String::from("Zoe\u{308}"))] {
			assert_eq!(sandbox.found(&folder, search.clone()), ["cafe\u{301} opens"], "{search:?}");
		}
	}

	#[test]
	fn search_test_words_are_found_beside_bytes_that_are_no_valid_text() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("invalid");
		let tree = sandbox.text(&folder, &["write-tree"]);
		let commit = [
			format!("tree {tree}\nauthor Ren").as_bytes(),
			b"\xe9 Parser <rene@example.com> 1700000000 +0000\ncommitter C <c@example.com> 1700000000 +0000\n\ncaf\xe9 fixes the parser\n",
		]
		.concat();
		sandbox.raw_commit(&folder, "main", commit);
		for search in [
			Search::Message(String::from("the parser")),
			Search::Message(String::from("THE PARSER")),
			Search::Author(String::from("parser")),
			Search::Author(String::from("rene@")),
		] {
			assert_eq!(sandbox.found(&folder, search.clone()).len(), 1, "{search:?}");
		}
		for search in [Search::Message(String::from("\u{dc}ber")), Search::Author(String::from("\u{dc}ber"))] {
			assert_eq!(sandbox.found(&folder, search.clone()).len(), 0, "{search:?}");
		}
	}

	#[test]
	fn history_test_repository_with_grafts_still_shows_its_commits() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("grafts");
		sandbox.committed_as(&folder, "root");
		sandbox.committed_as(&folder, "second");
		sandbox.committed_as(&folder, "third");
		let head = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		fs::write(folder.join(".git/info/grafts"), format!("{head}\n")).expect("written");
		assert_eq!(sandbox.subjects(&folder), ["third"]);
	}

	#[test]
	fn history_test_remote_head_that_points_nowhere_hides_nothing() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("dangling");
		sandbox.committed_as(&folder, "root");
		sandbox.git(&folder, &["symbolic-ref", "refs/remotes/origin/HEAD", "refs/remotes/origin/gone"]);
		assert_eq!(sandbox.subjects(&folder), ["root"]);
		assert_eq!(sandbox.only_on(&folder, "main"), [""; 0]);
	}

	#[test]
	fn history_test_branch_without_a_commit_beside_others() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("orphan", &[("file", b"1\n")]);
		sandbox.git(&folder, &["checkout", "--quiet", "--orphan", "empty"]);
		assert_eq!(sandbox.subjects(&folder), ["start"]);
		assert_eq!(sandbox.found(&folder, Search::Message(String::from("start"))), ["start"]);
		assert_eq!(sandbox.found(&folder, Search::File(PathBuf::from("file"))), [""; 0]);
	}

	#[test]
	fn search_test_file_under_settings_that_change_logs_and_renames() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("settings of my own");
		let content = |more: &str| format!("1\n2\n3\n4\n5\n6\n7\n8\n{more}");
		for number in 0..4 {
			fs::write(folder.join(format!("other {number}")), format!("{number}\n")).expect("written");
		}
		fs::write(folder.join("old"), content("")).expect("written");
		sandbox.git(&folder, &["add", "--all"]);
		sandbox.committed_as(&folder, "add");
		for number in 0..4 {
			fs::rename(folder.join(format!("other {number}")), folder.join(format!("moved {number}"))).expect("renamed");
		}
		fs::remove_file(folder.join("old")).expect("removed");
		fs::write(folder.join("new"), content("9\n")).expect("written");
		sandbox.git(&folder, &["add", "--all"]);
		sandbox.committed_as(&folder, "rename");
		for (name, value) in [
			("diff.renames", "false"),
			("log.follow", "true"),
			("log.date", "relative"),
			("log.diffMerges", "first-parent"),
			("diff.stat", "true"),
			("color.ui", "always"),
			("format.pretty", "oneline"),
			("log.decorate", "full"),
			("grep.patternType", "perl"),
			("diff.relative", "true"),
			("format.notes", "true"),
			("log.graph", "true"),
			("core.abbrev", "4"),
			("log.abbrevCommit", "true"),
		] {
			let set = Invocation::git(Effect::Writes, &folder, &["config"]).operand(name).expect("a name");
			assert!(sandbox.run(set.value(value)).succeeded());
			assert_eq!(sandbox.found(&folder, Search::File(PathBuf::from("new"))), ["rename", "add"], "{name}");
			assert_eq!(sandbox.subjects(&folder), ["rename", "add"], "{name}");
			assert_eq!(sandbox.found(&folder, Search::Message(String::from("d"))), ["add"], "{name}");
		}
	}

	#[test]
	fn search_test_file_changed_on_a_merged_branch_and_in_the_merge_itself() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("merged", &[("file", b"1\n"), ("other", b"1\n")]);
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "side"]);
		fs::write(folder.join("file"), "side\n").expect("written");
		sandbox.git(&folder, &["add", "--all"]);
		sandbox.committed_as(&folder, "side");
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		fs::write(folder.join("other"), "main\n").expect("written");
		sandbox.git(&folder, &["add", "--all"]);
		sandbox.committed_as(&folder, "main");
		sandbox.git(&folder, &["merge", "--quiet", "--no-commit", "side"]);
		fs::write(folder.join("file"), "changed by the merge\n").expect("written");
		sandbox.git(&folder, &["add", "--all"]);
		sandbox.committed_as(&folder, "merge");
		// git without following renames lists the merge, because it differs from both of its parents
		assert_eq!(sandbox.text(&folder, &["log", "--format=%s", "--", "file"]), "merge\nside\nstart");
		assert_eq!(sandbox.found(&folder, Search::File(PathBuf::from("file"))), ["merge", "side", "start"]);
	}

	#[test]
	fn search_test_file_renamed_and_changed_on_a_branch_that_was_merged() {
		let sandbox = Sandbox::new();
		let content = "1\n2\n3\n4\n5\n6\n7\n8\n";
		let files = [("old", content.as_bytes()), ("other", &b"1\n"[..])];
		let folder = sandbox.committed("merged rename", &files);
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "side"]);
		fs::write(folder.join("twin"), content).expect("written");
		sandbox.git(&folder, &["add", "--all"]);
		sandbox.committed_as(&folder, "copy");
		fs::rename(folder.join("old"), folder.join("new")).expect("renamed");
		sandbox.git(&folder, &["add", "--all"]);
		sandbox.committed_as(&folder, "rename");
		for number in 0..2 {
			fs::write(folder.join("new"), format!("{content}edit {number}\n")).expect("written");
			sandbox.git(&folder, &["add", "--all"]);
			sandbox.committed_as(&folder, &format!("edit {number}"));
		}
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		fs::write(folder.join("other"), "main\n").expect("written");
		sandbox.git(&folder, &["add", "--all"]);
		sandbox.committed_as(&folder, "main");
		sandbox.git(&folder, &["merge", "--quiet", "--no-edit", "side"]);
		let file = |name: &str| sandbox.found(&folder, Search::File(PathBuf::from(name)));
		// the merge changed nothing itself, and to main the file is new under its new name
		assert_eq!(file("new"), ["edit 1", "edit 0", "rename", "start"]);
		assert_eq!(file("twin"), ["copy", "start"]);
	}

	#[test]
	fn search_test_file_whose_merges_had_conflicts_in_text_and_in_bytes() {
		let sandbox = Sandbox::new();
		let files = [("file", &b"1\n"[..]), ("bytes", b"\0start")];
		let folder = sandbox.committed("conflicts", &files);
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "side"]);
		fs::write(folder.join("file"), "side\n").expect("written");
		fs::write(folder.join("bytes"), b"\0side").expect("written");
		sandbox.git(&folder, &["add", "--all"]);
		sandbox.committed_as(&folder, "side");
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		fs::write(folder.join("file"), "main\n").expect("written");
		fs::write(folder.join("bytes"), b"\0main").expect("written");
		sandbox.git(&folder, &["add", "--all"]);
		sandbox.committed_as(&folder, "main");
		let merge = Invocation::git(Effect::Writes, &folder, &["merge", "--quiet", "side"]);
		assert!(!sandbox.run(merge).succeeded(), "both files are in conflict");
		fs::write(folder.join("file"), "both\n").expect("written");
		fs::write(folder.join("bytes"), b"\0both").expect("written");
		sandbox.git(&folder, &["add", "--all"]);
		sandbox.committed_as(&folder, "merge");
		let stored = || sandbox.text(&folder, &["count-objects", "--verbose"]);
		let before = stored();
		for name in ["file", "bytes"] {
			assert_eq!(
				sandbox.found(&folder, Search::File(PathBuf::from(name))),
				["merge", "side", "main", "start"],
				"{name}"
			);
		}
		// git merges again to see what a merge changed, and nothing of that stays in the repository
		assert_eq!(stored(), before);
	}

	#[test]
	fn search_test_file_below_a_merge_of_three_branches_keeps_its_history() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("three", &[("file", b"1\n")]);
		for branch in ["first", "second"] {
			let create = Invocation::git(Effect::Writes, &folder, &["branch"]).operand(branch);
			assert!(sandbox.run(create.expect("a name")).succeeded());
		}
		for (branch, file) in [("first", "file"), ("second", "other")] {
			let switch = Invocation::git(Effect::Writes, &folder, &["checkout", "--quiet"]);
			assert!(sandbox.run(switch.operand(branch).expect("a name")).succeeded());
			fs::write(folder.join(file), format!("{branch}\n")).expect("written");
			sandbox.git(&folder, &["add", "--all"]);
			sandbox.committed_as(&folder, branch);
		}
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		sandbox.commit(&folder, "mine", "main\n");
		sandbox.git(&folder, &["merge", "--quiet", "--no-edit", "first", "second"]);
		sandbox.committed_as(&folder, "after");
		let whole = smol::block_on(sandbox.open(&folder).history(0, 10)).expect("a history");
		assert!(whole.iter().any(|commit| commit.parents.len() == 3));
		assert_eq!(sandbox.found(&folder, Search::File(PathBuf::from("file"))), ["first", "start"]);
	}

	#[test]
	fn search_test_file_does_not_run_a_merge_program_that_was_named_after_opening() {
		let sandbox = Sandbox::new();
		let files = [("file", &b"1\n"[..]), (".gitattributes", b"file merge=evil\n")];
		let folder = sandbox.committed("merge program", &files);
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "side"]);
		sandbox.commit(&folder, "file", "side\n");
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		sandbox.commit(&folder, "file", "main\n");
		let merge = Invocation::git(Effect::Writes, &folder, &["merge", "--quiet", "side"]);
		assert!(!sandbox.run(merge).succeeded(), "the file is in conflict");
		sandbox.commit(&folder, "file", "both\n");
		let search = Search::File(PathBuf::from("file"));
		let found = || smol::block_on(sandbox.open(&folder).search(&search, 0, 10));
		assert_eq!(found().expect("a list").len(), 4);
		// to see what the merge changed git would merge again, with the program that the settings name by then
		let ran = sandbox.root().join("ran");
		let named = Invocation::git(Effect::Writes, &folder, &["config"])
			.option("merge.evil.driver", format!("touch '{}'", ran.display()));
		assert!(sandbox.run(named).succeeded());
		let found = found();
		assert!(!ran.exists(), "the program ran before anybody was asked");
		assert!(matches!(found, Err(GitError::NamesPrograms(_))), "{found:?}");
	}

	#[test]
	fn search_test_file_that_was_deleted_and_came_back_with_every_kind_of_change() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("back", &[("file", b"1\n2\n3\n")]);
		Sandbox::make_executable(&folder.join("file"));
		sandbox.git(&folder, &["add", "--all"]);
		sandbox.committed_as(&folder, "mode");
		fs::remove_file(folder.join("file")).expect("removed");
		sandbox.git(&folder, &["add", "--all"]);
		sandbox.committed_as(&folder, "delete");
		let file = || sandbox.found(&folder, Search::File(PathBuf::from("file")));
		assert_eq!(file(), ["delete", "mode", "start"]);
		symlink("somewhere", folder.join("file")).expect("a link");
		sandbox.git(&folder, &["add", "--all"]);
		sandbox.committed_as(&folder, "link");
		assert_eq!(file(), ["link", "delete", "mode", "start"]);
	}

	#[test]
	fn search_test_file_with_a_name_that_is_no_valid_text() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("bytes", &[("file", b"1\n")]);
		let blob = sandbox.text(&folder, &["rev-parse", "HEAD:file"]);
		let line = [format!("100644 {blob}\t").as_bytes(), b"bad\xff\xfename\0"].concat();
		let add = Invocation::git(Effect::Writes, &folder, &["update-index", "-z", "--index-info"]);
		assert!(sandbox.run(add.input(line)).succeeded());
		sandbox.committed_as(&folder, "odd name");
		sandbox.committed_as(&folder, "nothing");
		let name = PathBuf::from(OsString::from_vec(b"bad\xff\xfename".to_vec()));
		assert_eq!(sandbox.found(&folder, Search::File(name))[0], "odd name");
	}

	#[test]
	fn history_test_random_history_is_the_same_in_parts_of_any_size() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("random");
		let tree = sandbox.text(&folder, &["write-tree"]);
		let mut random = Random(77);
		let mut hashes = Vec::<String>::new();
		for number in 0..60 {
			let mut parents =
				(0..random.next() % 4).filter_map(|_| hashes.get(random.next() as usize % 60).cloned()).collect::<Vec<_>>();
			parents.sort();
			parents.dedup();
			let parents = parents.iter().map(|parent| format!("parent {parent}\n")).collect::<String>();
			let date = 1_700_000_000 + random.next() % 5;
			let person = format!("A <a@example.com> {date} +0000");
			let commit = format!("tree {tree}\n{parents}author {person}\ncommitter {person}\n\ncommit {number}\n");
			hashes.push(sandbox.raw_commit(&folder, &format!("b{number}"), commit.into_bytes()));
		}
		let repository = sandbox.open(&folder);
		let search = Search::Message(String::from("COMMIT"));
		let whole = smol::block_on(repository.history(0, 1000)).expect("a history");
		assert_eq!(whole.len(), 60);
		assert_eq!(smol::block_on(repository.search(&search, 0, 1000)).expect("a list"), whole);
		for size in [1, 7, 59, 60] {
			let parts = (0..60).step_by(size);
			let of_history = parts.clone().map(|skip| smol::block_on(repository.history(skip, size)).expect("a part"));
			assert_eq!(of_history.collect::<Vec<_>>().concat(), whole, "{size}");
			let of_search = parts.map(|skip| smol::block_on(repository.search(&search, skip, size)).expect("a part"));
			assert_eq!(of_search.collect::<Vec<_>>().concat(), whole, "{size}");
		}
	}

	#[test]
	fn history_test_commits_with_random_bytes_and_encodings_never_hide_the_others() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("hostile");
		let tree = sandbox.text(&folder, &["write-tree"]);
		let mut random = Random(4711);
		let mut hashes = Vec::new();
		let encodings =
			["UTF-7", "UTF-16", "UTF-16LE", "UTF-32", "ISO-2022-JP", "ISO-8859-1", "EBCDIC-US", "nonsense", "", "SHIFT_JIS"];
		for number in 0..120 {
			let name = random.bytes(b"ab \0\r\t\xff\xc3+AAo-<>\x1b", 14);
			let message = random.bytes(b"ab \n\n\0\r\xff\xc3+AAo-\x1b$B", 30);
			let encoding = encodings[number % encodings.len()];
			let commit = [
				format!("tree {tree}\nauthor ").as_bytes(),
				&name,
				format!(
					" <a@example.com> 1700000000 +0000\ncommitter C <c@example.com> 1700000000 +0000\nencoding {encoding}\n\n"
				)
				.as_bytes(),
				&message,
			]
			.concat();
			hashes.push(sandbox.raw_commit(&folder, &format!("b{number}"), commit));
		}
		hashes.sort();
		hashes.dedup();
		let whole = smol::block_on(sandbox.open(&folder).history(0, 1000)).expect("a history");
		let mut listed = whole.into_iter().map(|commit| commit.hash).collect::<Vec<_>>();
		listed.sort();
		assert_eq!(listed, hashes);
		for hash in &hashes {
			let details = smol::block_on(sandbox.open(&folder).details(&OsString::from(hash)));
			assert_eq!(details.expect("details").hash, *hash);
		}
	}

	#[test]
	fn history_test_shallow_clone_and_a_message_of_megabytes() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("deep", &[("file", b"1\n")]);
		let long = "word ".repeat(1_000_000);
		let commit = Invocation::git(Effect::Writes, &folder, &["commit", "--quiet", "--allow-empty", "--file=-"]);
		assert!(sandbox.run(commit.input(long.clone().into_bytes())).succeeded());
		sandbox.committed_as(&folder, "last");
		let clone = Invocation::git(Effect::Writes, sandbox.root(), &["clone", "--quiet", "--depth=2"])
			.operand(format!("file://{}", folder.display()))
			.and_then(|clone| clone.operand("shallow"));
		assert!(sandbox.run(clone.expect("names")).succeeded());
		let shallow = sandbox.root().join("shallow");
		let commits = smol::block_on(sandbox.open(&shallow).history(0, 10)).expect("a history");
		assert_eq!(commits.len(), 2);
		assert_eq!(commits[1].subject.len(), long.trim_end().len());
		assert_eq!(commits[1].parents, [""; 0]);
		assert_eq!(sandbox.found(&shallow, Search::File(PathBuf::from("file"))).len(), 1);
	}

	#[test]
	fn history_test_mailmap_that_is_a_link_does_not_hide_every_commit() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("linked mailmap", &[("people", b"New <new@example.com>\n")]);
		symlink("people", folder.join(".mailmap")).expect("a link");
		sandbox.git(&folder, &["add", "--all"]);
		sandbox.committed_as(&folder, "link the mailmap");
		assert_eq!(sandbox.subjects(&folder), ["link the mailmap", "start"]);
	}

	#[test]
	fn search_test_message_in_another_encoding_and_letters_of_another_alphabet() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("encodings");
		let tree = sandbox.text(&folder, &["write-tree"]);
		let person = "A <a@example.com> 1700000000 +0000";
		let commit =
			[format!("tree {tree}\nauthor {person}\ncommitter {person}\nencoding ISO-8859-1\n\n").as_bytes(), b"caf\xe9\n"]
				.concat();
		sandbox.raw_commit(&folder, "main", commit);
		sandbox.committed_as(&folder, "\u{41f}\u{440}\u{438}\u{432}\u{435}\u{442}");
		let message = |words: &str| sandbox.found(&folder, Search::Message(String::from(words)));
		assert_eq!(message("CAF\u{c9}"), ["caf\u{e9}"]);
		assert_eq!(message("\u{43f}\u{420}\u{418}"), ["\u{41f}\u{440}\u{438}\u{432}\u{435}\u{442}"]);
	}

	#[test]
	fn search_test_password_in_the_words_or_in_a_message_is_not_shown_in_the_activity_log() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("secret");
		let tree = sandbox.text(&folder, &["write-tree"]);
		let person = "A <a@example.com> 1700000000 +0000";
		// written straight into the store, because the command that commits would be logged too
		let message = "clone https://me:hunter2secret@example.com/x";
		let content = format!("tree {tree}\nauthor {person}\ncommitter {person}\n\n{message}\n");
		sandbox.raw_commit(&folder, "main", content.into_bytes());
		assert_eq!(sandbox.subjects(&folder), [message]);
		assert_eq!(sandbox.found(&folder, Search::Message(String::from(message))), [message]);
		assert!(!sandbox.log_shows(b"hunter2secret"));
	}

	#[test]
	fn history_test_replaced_commit_keeps_its_hash_and_shows_its_new_parents() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("replaced");
		sandbox.committed_as(&folder, "root");
		sandbox.committed_as(&folder, "second");
		sandbox.committed_as(&folder, "third");
		let head = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		sandbox.git(&folder, &["replace", "--graft", "HEAD", "HEAD~2"]);
		assert_eq!(sandbox.subjects(&folder), ["third", "root"]);
		let details = smol::block_on(sandbox.open(&folder).details(&OsString::from("HEAD")));
		assert_eq!(details.expect("details").hash, head);
	}

	#[test]
	fn search_test_file_has_its_first_commit_whatever_my_settings_say_about_first_commits() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("first commit", &[("file", b"1\n")]);
		let file = || sandbox.found(&folder, Search::File(PathBuf::from("file")));
		assert_eq!(file(), ["start"]);
		sandbox.git(&folder, &["config", "log.showRoot", "false"]);
		assert_eq!(file(), ["start"]);
	}

	#[test]
	fn parse_test_malformed_and_random_output_never_panics() {
		let good = b"abc123\0def456 789abc\0Name\0mail@example.invalid\0subject\x001700000000\n";
		assert_eq!(Commit::parse(good).map(|commits| commits[0].parents.len()), Some(2));
		let damaged: [&[u8]; 4] = [
			b"abc123\0\0Name\0mail\x001700000000\n",
			b"nothex\0\0Name\0mail\0subject\x001700000000\n",
			b"abc123\0nothex\0Name\0mail\0subject\x001700000000\n",
			b"abc123\0\0Name\0mail\0subject\x001700000000\0more\n",
		];
		for output in damaged {
			assert_eq!(Commit::parse(output), None, "{:?}", String::from_utf8_lossy(output));
		}
		let mut random = Random(5);
		for _ in 0..5000 {
			let length = random.next() as usize % 80;
			Commit::parse(&random.bytes(b"abc123\0\n -17 name", length));
		}
	}

	#[test]
	fn with_names_test_file_named_with_a_space_and_a_hash_that_is_none() {
		// one commit without a change, one merge without a change and three with a name
		let output = b"\0aa\n\0bb\n\n\0cc\n\n \n\0dd\n\nfile\n\0ee\n\n\"line\\nfeed\"\n";
		let named = ["cc", "dd", "ee"].map(String::from);
		assert_eq!(Commit::with_names(output), Some(HashSet::from(named)));
		assert_eq!(Commit::with_names(b""), Some(HashSet::new()));
		// a merge must not go missing without a word
		assert_eq!(Commit::with_names(b"\0aa\n\nfile\n\0no hash\n\nfile\n"), None);
	}

	#[test]
	fn history_test_token_in_a_subject_with_a_mail_address_is_not_shown_in_the_activity_log() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("token in a subject");
		let tree = sandbox.text(&folder, &["write-tree"]);
		let person = "A <a@example.com> 1700000000 +0000";
		// written straight into the store, because the command that commits would be logged too
		let message = "see https://h.example/r?token=HUNTER2 cc: me@h.example";
		let content = format!("tree {tree}\nauthor {person}\ncommitter {person}\n\n{message}\n");
		sandbox.raw_commit(&folder, "main", content.into_bytes());
		// what is sent to a command is logged as well, and there the token is found
		assert!(!sandbox.log_shows(b"HUNTER2"), "the setup shows the token");
		assert_eq!(sandbox.subjects(&folder), [message]);
		assert!(!sandbox.log_shows(b"HUNTER2"));
	}

	impl Sandbox {
		/// a repository whose two branches changed different lines of one file and were merged without a conflict
		fn merged_cleanly(&self, name: &str) -> PathBuf {
			let folder = self.committed(name, &[("file", b"1\n2\n3\n4\n5\n6\n7\n")]);
			self.git(&folder, &["checkout", "--quiet", "-b", "side"]);
			self.commit(&folder, "file", "side\n2\n3\n4\n5\n6\n7\n");
			self.git(&folder, &["checkout", "--quiet", "main"]);
			self.commit(&folder, "file", "1\n2\n3\n4\n5\n6\nmain\n");
			self.git(&folder, &["merge", "--quiet", "--no-edit", "side"]);
			folder
		}
	}

	#[test]
	fn search_test_file_in_a_repository_that_can_only_be_read() {
		let sandbox = Sandbox::new();
		let folder = sandbox.merged_cleanly("read only");
		let objects = folder.join(".git/objects");
		let allow = |mode: u32| fs::set_permissions(&objects, fs::Permissions::from_mode(mode)).expect("a mode");
		allow(0o555);
		let search = Search::File(PathBuf::from("file"));
		let whole = smol::block_on(sandbox.open(&folder).history(0, 10));
		let found = smol::block_on(sandbox.open(&folder).search(&search, 0, 10));
		allow(0o755);
		assert_eq!(whole.expect("a history").len(), 4);
		// the merge changed nothing itself
		assert_eq!(found.expect("a list").len(), 3);
	}

	#[test]
	fn search_test_file_in_a_partial_clone_with_a_merge() {
		let sandbox = Sandbox::new();
		let folder = sandbox.merged_cleanly("whole");
		let partial = sandbox.cloned_without_files(&folder, &[]);
		assert_eq!(sandbox.subjects(&partial).len(), 4);
		// git follows the file there without asking the server for anything
		let follow = Invocation::git(Effect::Reads, &partial, &["log", "--follow", "--format=%s"]);
		let follow = sandbox.run(follow.paths([Path::new("file")]));
		assert_eq!(follow.output, b"commit\ncommit\nstart\n");
		assert_eq!(follow.errors, b"");
		let search = Search::File(PathBuf::from("file"));
		let found = smol::block_on(sandbox.open(&partial).search(&search, 0, 10));
		let subjects = found.expect("a list").into_iter().map(|commit| commit.subject);
		assert_eq!(subjects.collect::<Vec<_>>(), ["commit", "commit", "start"]);
	}

	impl Sandbox {
		/// a repository where one branch renamed a folder while the other added a file to it, which git's merge
		/// moves to the new folder and reports as a conflict
		fn added_to_a_renamed_folder(&self, name: &str) -> PathBuf {
			let folder = self.repository(name);
			fs::create_dir(folder.join("old")).expect("a folder");
			for number in 0..3 {
				let content = format!("{number}\nmore of {number}\n");
				fs::write(folder.join(format!("old/{number}")), content).expect("written");
			}
			self.git(&folder, &["add", "--all"]);
			self.committed_as(&folder, "start");
			self.git(&folder, &["checkout", "--quiet", "-b", "side"]);
			fs::rename(folder.join("old"), folder.join("new")).expect("renamed");
			self.git(&folder, &["add", "--all"]);
			self.committed_as(&folder, "rename the folder");
			self.git(&folder, &["checkout", "--quiet", "main"]);
			fs::write(folder.join("old/added"), "a file\nof its own\n").expect("written");
			self.git(&folder, &["add", "--all"]);
			self.committed_as(&folder, "add");
			let merge = Invocation::git(Effect::Writes, &folder, &["merge", "--quiet", "side"]);
			assert!(!self.run(merge).succeeded(), "the place is in conflict");
			assert!(folder.join("new/added").exists());
			folder
		}
	}

	#[test]
	fn search_test_file_that_a_merge_kept_in_a_folder_the_other_side_renamed() {
		let sandbox = Sandbox::new();
		let folder = sandbox.added_to_a_renamed_folder("kept");
		fs::create_dir_all(folder.join("old")).expect("a folder");
		fs::rename(folder.join("new/added"), folder.join("old/added")).expect("renamed");
		sandbox.git(&folder, &["add", "--all"]);
		sandbox.committed_as(&folder, "merge");
		// the file has had this one name since the commit that added it
		let found = sandbox.found(&folder, Search::File(PathBuf::from("old/added")));
		assert!(found.iter().any(|subject| subject == "add"), "{found:?}");
	}

	#[test]
	fn search_test_file_that_a_merge_moved_into_the_renamed_folder() {
		let sandbox = Sandbox::new();
		let folder = sandbox.added_to_a_renamed_folder("moved");
		sandbox.git(&folder, &["add", "--all"]);
		sandbox.committed_as(&folder, "merge");
		// git without following renames lists the merge, because no parent has a file of this name
		assert_eq!(sandbox.text(&folder, &["log", "--format=%s", "--", "new/added"]), "merge");
		assert_eq!(sandbox.found(&folder, Search::File(PathBuf::from("new/added"))), ["merge", "add"]);
	}

	impl Sandbox {
		/// a repository where a merge of three branches changed a file that none of the three had touched
		fn changed_by_a_merge_of_three(&self) -> PathBuf {
			let folder = self.committed("three sides", &[("file", b"1\n")]);
			let root = self.text(&folder, &["rev-parse", "HEAD"]);
			self.commit(&folder, "file", "changed by the merge\n");
			let changed = self.text(&folder, &["rev-parse", "HEAD^{tree}"]);
			self.merge_of_three(&folder, "main", &changed, &root);
			folder
		}
	}

	#[test]
	fn search_test_file_that_a_merge_of_three_branches_changed_itself() {
		let sandbox = Sandbox::new();
		let folder = sandbox.changed_by_a_merge_of_three();
		assert_eq!(sandbox.text(&folder, &["log", "--format=%s", "--", "file"]), "main\nstart");
		assert_eq!(sandbox.found(&folder, Search::File(PathBuf::from("file"))), ["main", "start"]);
	}

	#[test]
	fn search_test_merge_of_three_branches_keeps_its_row_when_the_branch_moves_between_two_parts() {
		let sandbox = Sandbox::new();
		let folder = sandbox.changed_by_a_merge_of_three();
		let repository = sandbox.open(&folder);
		let search = Search::File(PathBuf::from("file"));
		let part = |skip: usize| {
			let part = smol::block_on(repository.search(&search, skip, 1));
			let commits = part.expect("a list").into_iter();
			commits.map(|commit| commit.subject.to_string_lossy().into_owned()).collect::<Vec<_>>()
		};
		let first = part(0);
		// the merge is no longer in what is checked out, and without it the row below it would be skipped
		sandbox.git(&folder, &["reset", "--quiet", "--hard", "HEAD~1"]);
		assert_eq!([first, part(1)].concat(), ["main", "start"]);
	}

	#[test]
	fn search_test_file_in_parts_below_merges_of_three_branches_that_left_it_alone() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("counted", &[("file", b"1\n")]);
		let tree = sandbox.text(&folder, &["rev-parse", "HEAD^{tree}"]);
		// two merges of three sides, one on top of the other, and none of them changed anything
		let mut top = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		for merge in ["lower", "main"] {
			top = sandbox.merge_of_three(&folder, merge, &tree, &top);
		}
		let search = Search::File(PathBuf::from("file"));
		let part = |skip: usize| {
			let commits = smol::block_on(sandbox.open(&folder).search(&search, skip, 1)).expect("a list");
			let subjects = commits.iter().map(|commit| commit.subject.to_string_lossy().into_owned());
			subjects.collect::<Vec<_>>()
		};
		// git counts each of the merges as one of the commits that were asked for
		assert_eq!(part(0), ["start"]);
		assert_eq!(part(1), [""; 0]);
	}

	impl Sandbox {
		/// the hashes of the commits that these digits find
		fn beginning_with(&self, folder: &Path, digits: &str) -> Vec<String> {
			let commits = smol::block_on(self.open(folder).beginning_with(digits, 0, 1000));
			let commits = commits.expect("a list").into_iter();
			commits.map(|commit| commit.hash).collect()
		}
	}

	#[test]
	fn beginning_with_test_hash_of_a_tag_a_folder_or_a_file_is_not_the_hash_of_a_commit() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("objects", &[("file", b"1\n")]);
		sandbox.git(&folder, &["tag", "--annotate", "--message=words", "v1"]);
		let commit = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		assert_eq!(sandbox.beginning_with(&folder, &commit), slice::from_ref(&commit));
		// the tag has words of its own and with them a hash of its own, which git shows as the commit
		for object in ["v1", "HEAD^{tree}", "HEAD:file"] {
			let hash = sandbox.text(&folder, &["rev-parse", object]);
			assert_ne!(hash, commit);
			assert_eq!(sandbox.beginning_with(&folder, &hash), [""; 0], "{object}");
			assert_eq!(sandbox.beginning_with(&folder, &hash[..8]), [""; 0], "{object}");
		}
		// a file that is only staged, where nothing is checked out that git could list in its place
		let unborn = sandbox.repository("unborn");
		fs::write(unborn.join("file"), "staged\n").expect("written");
		sandbox.git(&unborn, &["add", "--all"]);
		let staged = sandbox.text(&unborn, &["rev-parse", ":file"]);
		assert_eq!(sandbox.beginning_with(&unborn, &staged), [""; 0]);
	}

	#[test]
	fn beginning_with_test_fewer_digits_than_git_takes_and_more_than_a_hash_has_find_nothing() {
		let sandbox = Sandbox::new();
		for format in ["sha1", "sha256"] {
			let folder = sandbox.root().join(format);
			fs::create_dir(&folder).expect("a new folder");
			let init = Invocation::git(Effect::Writes, &folder, &["init", "--quiet", "--initial-branch=main"]);
			assert!(sandbox.run(init.option("--object-format", format)).succeeded());
			sandbox.committed_as(&folder, "only");
			let commit = sandbox.text(&folder, &["rev-parse", "HEAD"]);
			// one commit begins with any digits of its hash, so only their number can keep it from being found
			for length in 0..4 {
				let found = sandbox.beginning_with(&folder, &commit[..length]);
				assert_eq!(found, [""; 0], "{format} {length}");
			}
			for length in [4, 5, commit.len() - 1, commit.len()] {
				let found = sandbox.beginning_with(&folder, &commit[..length]);
				assert_eq!(found, slice::from_ref(&commit), "{format} {length}");
				// git writes a hash in small letters, and reads it in any
				let capitals = commit[..length].to_ascii_uppercase();
				let found = sandbox.beginning_with(&folder, &capitals);
				assert_eq!(found, slice::from_ref(&commit), "{format} {length}");
			}
			for more in [1, 24, 25, 200] {
				let digits = format!("{commit}{}", "0".repeat(more));
				assert_eq!(sandbox.beginning_with(&folder, &digits), [""; 0], "{format} {more}");
			}
		}
	}

	#[test]
	fn beginning_with_test_commits_come_in_parts_and_also_where_no_branch_leads_to_them() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("left behind");
		sandbox.committed_as(&folder, "root");
		sandbox.committed_as(&folder, "left behind");
		let left = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		sandbox.git(&folder, &["reset", "--quiet", "--hard", "HEAD~1"]);
		assert_eq!(sandbox.subjects(&folder), ["root"]);
		assert_eq!(sandbox.beginning_with(&folder, &left[..12]), slice::from_ref(&left));
		let part = |skip: usize, count: usize| {
			let part = smol::block_on(sandbox.open(&folder).beginning_with(&left, skip, count));
			part.expect("a list").len()
		};
		assert_eq!([part(0, 1), part(0, 0), part(1, 1)], [1, 0, 0]);
	}

	impl Sandbox {
		/// changes a file and commits it under a subject
		fn changed_as(&self, folder: &Path, file: &str, subject: &str) {
			fs::write(folder.join(file), format!("{subject}\n")).expect("written");
			self.git(folder, &["add", "--all"]);
			self.committed_as(folder, subject);
		}
	}

	#[test]
	fn search_test_commit_made_between_two_parts_moves_no_row_of_any_search() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("moving");
		for subject in ["row 1", "row 2", "row 3", "row 4"] {
			sandbox.changed_as(&folder, "file", subject);
		}
		let repository = sandbox.open(&folder);
		for search in
			[Search::Message(String::from("row")), Search::Author(String::from("@")), Search::File(PathBuf::from("file"))]
		{
			let part = |skip: usize, count: usize| {
				let part = smol::block_on(repository.search(&search, skip, count));
				let commits = part.expect("a list").into_iter();
				commits.map(|commit| commit.subject.to_string_lossy().into_owned()).collect::<Vec<_>>()
			};
			let first = part(0, 2);
			// a commit from a terminal, which every search would find
			sandbox.changed_as(&folder, "file", "row 5");
			let both = [first, part(2, 2)].concat();
			assert_eq!(both, ["row 4", "row 3", "row 2", "row 1"], "{search:?}");
			// a list that is read anew starts from what is there now
			assert_eq!(part(0, 2), ["row 5", "row 4"], "{search:?}");
			sandbox.git(&folder, &["reset", "--quiet", "--hard", "HEAD~1"]);
		}
	}

	#[test]
	fn history_test_branch_deleted_between_two_parts_takes_no_row_away() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("deleted");
		sandbox.committed_as(&folder, "root");
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "side"]);
		sandbox.committed_as(&folder, "side 1");
		sandbox.committed_as(&folder, "side 2");
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		let repository = sandbox.open(&folder);
		let part = |skip: usize, count: usize| {
			let part = smol::block_on(repository.history(skip, count));
			let commits = part.expect("a history").into_iter();
			commits.map(|commit| commit.subject.to_string_lossy().into_owned()).collect::<Vec<_>>()
		};
		let first = part(0, 1);
		sandbox.git(&folder, &["branch", "--quiet", "-D", "side"]);
		let both = [first, part(1, 10)].concat();
		assert_eq!(both, ["side 2", "side 1", "root"]);
		assert_eq!(part(0, 10), ["root"]);
	}

	#[test]
	fn search_test_part_of_one_list_does_not_start_from_the_commits_of_another_list() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("two lists");
		sandbox.changed_as(&folder, "file", "main 1");
		sandbox.changed_as(&folder, "file", "main 2");
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "side"]);
		sandbox.changed_as(&folder, "file", "side 1");
		sandbox.changed_as(&folder, "file", "side 2");
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		let repository = sandbox.open(&folder);
		let subjects = |commits: Result<Vec<Commit>, GitError>| {
			let commits = commits.expect("a list").into_iter();
			commits.map(|commit| commit.subject.to_string_lossy().into_owned()).collect::<Vec<_>>()
		};
		let file = Search::File(PathBuf::from("file"));
		// the history of every branch is read first, and the file has a history only on what is checked out
		let everything = subjects(smol::block_on(repository.history(0, 1)));
		assert_eq!(everything, ["side 2"]);
		let of_file = subjects(smol::block_on(repository.search(&file, 1, 10)));
		assert_eq!(of_file, ["main 1"]);
		// and the other way around
		let everything = subjects(smol::block_on(repository.history(1, 10)));
		assert_eq!(everything, ["side 1", "main 2", "main 1"]);
	}

	impl Sandbox {
		/// a commit of a tree with any number of parents, on a branch of its own and with its name for a subject
		fn commit_of(&self, folder: &Path, branch: &str, tree: &str, parents: &[&str]) -> String {
			let person = "A <a@example.com> 1700000000 +0000";
			let parents = parents.iter().map(|parent| format!("parent {parent}\n"));
			let parents = parents.collect::<String>();
			let content = format!("tree {tree}\n{parents}author {person}\ncommitter {person}\n\n{branch}\n");
			self.raw_commit(folder, branch, content.into_bytes())
		}

		/// a merge of three new sides that hold what the commit below holds, while the merge itself holds a tree
		fn merge_of_three(&self, folder: &Path, subject: &str, tree: &str, below: &str) -> String {
			let below_tree =
				Invocation::git(Effect::Reads, folder, &["rev-parse", "--verify"]).operand(format!("{below}^{{tree}}"));
			let below_tree = self.run(below_tree.expect("a name")).output;
			let below_tree = String::from_utf8(below_tree).expect("a hash");
			let [one, two, three] = ["one", "two", "three"].map(|side| {
				let side = format!("{subject}-{side}");
				self.commit_of(folder, &side, below_tree.trim_end(), &[below])
			});
			self.commit_of(folder, subject, tree, &[&one, &two, &three])
		}

		/// a clone that holds no version of a file until it is needed, and never gets one that is missing
		fn cloned_without_files(&self, whole: &Path, options: &[&'static str]) -> PathBuf {
			self.git(whole, &["config", "uploadpack.allowFilter", "true"]);
			let clone = [&["clone", "--quiet", "--filter=blob:none"], options].concat();
			let clone = Invocation::git(Effect::Writes, self.root(), &clone)
				.operand(format!("file://{}", whole.display()))
				.and_then(|clone| clone.operand("partial"));
			assert!(self.run(clone.expect("names")).succeeded());
			self.root().join("partial")
		}
	}

	#[test]
	fn search_test_file_that_a_merge_of_three_branches_changed_before_it_was_renamed() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("renamed after", &[("earlier", b"1\n2\n3\n")]);
		let root = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		sandbox.commit(&folder, "earlier", "1\nchanged by the merge\n3\n");
		let changed = sandbox.text(&folder, &["rev-parse", "HEAD^{tree}"]);
		let merge = sandbox.merge_of_three(&folder, "changes", &changed, &root);
		// this one leaves the file alone, so it must not be listed under any name
		sandbox.merge_of_three(&folder, "leaves-alone", &changed, &merge);
		sandbox.git(&folder, &["reset", "--quiet", "--hard", "leaves-alone"]);
		let file = |name: &str| sandbox.found(&folder, Search::File(PathBuf::from(name)));
		assert_eq!(file("earlier"), ["changes", "start"]);
		fs::rename(folder.join("earlier"), folder.join("now")).expect("renamed");
		sandbox.git(&folder, &["add", "--all"]);
		sandbox.committed_as(&folder, "rename");
		assert_eq!(file("now"), ["rename", "changes", "start"]);
	}

	#[test]
	fn search_test_file_below_many_merges_of_three_branches_does_not_take_a_command_for_each() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("many merges", &[("file", b"1\n")]);
		let tree = sandbox.text(&folder, &["rev-parse", "HEAD^{tree}"]);
		let mut top = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		let merges = 30;
		for _ in 0..merges {
			top = sandbox.merge_of_three(&folder, "main", &tree, &top);
		}
		let search = Search::File(PathBuf::from("file"));
		let before = sandbox.entries().len();
		let found = smol::block_on(sandbox.open(&folder).search(&search, 0, 1));
		let commands = sandbox.entries().len() - before;
		let found = found.expect("a list");
		assert_eq!(found.len(), 1);
		assert_eq!(found[0].subject, "start");
		// each command walks the whole history again, so one for each merge takes minutes below some hundred of them
		assert!(commands < merges / 2, "{commands} commands for {merges} merges");
	}

	#[test]
	fn search_test_file_that_merges_of_three_branches_changed_before_and_after_a_rename_on_a_merged_branch() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("renamed aside", &[("earlier", b"1\n2\n3\n4\n")]);
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "side"]);
		// a merge that holds another content of the file than the commit below it, which all of its sides hold
		let changed_by_merge = |name: &str, content: &str, subject: &str| {
			let below = sandbox.text(&folder, &["rev-parse", "HEAD"]);
			sandbox.commit(&folder, name, content);
			let tree = sandbox.text(&folder, &["rev-parse", "HEAD^{tree}"]);
			sandbox.merge_of_three(&folder, subject, &tree, &below)
		};
		changed_by_merge("earlier", "1\n2\n3\nold\n", "before");
		sandbox.git(&folder, &["reset", "--quiet", "--hard", "before"]);
		fs::rename(folder.join("earlier"), folder.join("now")).expect("renamed");
		sandbox.git(&folder, &["add", "--all"]);
		sandbox.committed_as(&folder, "rename");
		let after = changed_by_merge("now", "1\n2\n3\nnew\n", "after");
		// more merges that left the file alone than one, so that a part asks for more than it needs
		let tree = sandbox.text(&folder, &["rev-parse", "after^{tree}"]);
		let alone = sandbox.merge_of_three(&folder, "alone-1", &tree, &after);
		sandbox.merge_of_three(&folder, "alone-2", &tree, &alone);
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		sandbox.commit(&folder, "other", "main\n");
		sandbox.git(&folder, &["merge", "--quiet", "--no-edit", "alone-2"]);
		let expected = ["after", "rename", "before", "start"];
		let search = Search::File(PathBuf::from("now"));
		assert_eq!(sandbox.found(&folder, search.clone()), expected);
		for count in 0..=5 {
			for skip in 0..=5 {
				let part = smol::block_on(sandbox.open(&folder).search(&search, skip, count));
				let subjects = part.expect("a list").into_iter().map(|commit| commit.subject);
				let rest = expected.into_iter().skip(skip).take(count);
				assert_eq!(subjects.collect::<Vec<_>>(), rest.collect::<Vec<_>>(), "{count} after {skip}");
			}
		}
	}

	#[test]
	fn search_test_file_in_a_partial_clone_with_a_merge_that_kept_what_one_of_three_sides_deleted() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("whole", &[("file", b"1\n"), ("other", b"2\n")]);
		let root = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		let tree = sandbox.text(&folder, &["rev-parse", "HEAD^{tree}"]);
		fs::remove_file(folder.join("file")).expect("removed");
		sandbox.git(&folder, &["add", "--all"]);
		sandbox.committed_as(&folder, "delete");
		let deleted = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		let [one, two] = ["one", "two"].map(|side| sandbox.commit_of(&folder, side, &tree, &[&root]));
		sandbox.commit_of(&folder, "main", &tree, &[&one, &two, &deleted]);
		let partial = sandbox.cloned_without_files(&folder, &["--no-checkout"]);
		// to the side that deleted the file it is new, and git then reads the other files to find an earlier name
		assert_eq!(sandbox.found(&partial, Search::File(PathBuf::from("file"))), ["delete", "start"]);
	}

	#[test]
	fn search_test_file_that_a_merge_of_three_branches_changed_while_only_one_of_them_renamed_it() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("renamed on one side", &[("earlier", b"1\n2\n3\n4\n")]);
		let root = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		let tree = sandbox.text(&folder, &["rev-parse", "HEAD^{tree}"]);
		fs::rename(folder.join("earlier"), folder.join("now")).expect("renamed");
		sandbox.git(&folder, &["add", "--all"]);
		sandbox.committed_as(&folder, "rename");
		let rename = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		let renamed = sandbox.text(&folder, &["rev-parse", "HEAD^{tree}"]);
		// still so much like the file before that git takes that one for its earlier name
		sandbox.commit(&folder, "now", "1\n2\n3\nnew\n");
		let changed = sandbox.text(&folder, &["rev-parse", "HEAD^{tree}"]);
		let [one, two] = ["one", "two"].map(|side| sandbox.commit_of(&folder, side, &tree, &[&root]));
		let found = || sandbox.found(&folder, Search::File(PathBuf::from("now")));
		// this one only takes over what the side did
		sandbox.commit_of(&folder, "main", &renamed, &[&one, &two, &rename]);
		assert_eq!(found(), ["rename", "start"]);
		sandbox.commit_of(&folder, "main", &changed, &[&one, &two, &rename]);
		assert_eq!(found(), ["main", "rename", "start"]);
		// a setting of my own that follows every file must not hide it
		sandbox.git(&folder, &["config", "log.follow", "true"]);
		assert_eq!(found(), ["main", "rename", "start"]);
	}

	#[test]
	fn search_test_file_that_a_merge_of_three_branches_renamed_itself() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("renamed by the merge", &[("earlier", b"1\n2\n3\n")]);
		let root = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		fs::rename(folder.join("earlier"), folder.join("now")).expect("renamed");
		sandbox.git(&folder, &["add", "--all"]);
		sandbox.committed_as(&folder, "rename");
		let renamed = sandbox.text(&folder, &["rev-parse", "HEAD^{tree}"]);
		sandbox.merge_of_three(&folder, "main", &renamed, &root);
		// git without following renames lists the merge, because no parent has a file of this name
		assert_eq!(sandbox.text(&folder, &["log", "--format=%s", "--", "now"]), "main");
		assert_eq!(sandbox.found(&folder, Search::File(PathBuf::from("now"))), ["main"]);
	}

	#[test]
	fn search_test_file_does_not_list_a_merge_of_three_branches_that_changed_another_file_of_its_name() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("name used twice", &[("now", b"another\nfile\n"), ("earlier", b"1\n2\n3\n")]);
		let root = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		sandbox.commit(&folder, "now", "another\nfile changed by the merge\n");
		let changed = sandbox.text(&folder, &["rev-parse", "HEAD^{tree}"]);
		sandbox.merge_of_three(&folder, "changes-another", &changed, &root);
		sandbox.git(&folder, &["reset", "--quiet", "--hard", "changes-another"]);
		fs::remove_file(folder.join("now")).expect("removed");
		sandbox.git(&folder, &["add", "--all"]);
		sandbox.committed_as(&folder, "delete another");
		fs::rename(folder.join("earlier"), folder.join("now")).expect("renamed");
		sandbox.git(&folder, &["add", "--all"]);
		sandbox.committed_as(&folder, "rename");
		// at the time of the merge the file had its earlier name, and the merge left it alone
		assert_eq!(sandbox.found(&folder, Search::File(PathBuf::from("earlier"))), ["rename", "start"]);
		assert_eq!(sandbox.found(&folder, Search::File(PathBuf::from("now"))), ["rename", "start"]);
	}

	impl Sandbox {
		/// a clone without the older versions of its files, whose history holds a merge that git can't do again,
		/// with a merge of my own on top that solved a conflict in the file
		fn merged_in_a_partial_clone(&self) -> PathBuf {
			let whole = self.merged_cleanly("whole");
			let partial = self.cloned_without_files(&whole, &[]);
			let change = |content: &str, subject: &str| {
				fs::write(partial.join("file"), content).expect("written");
				self.git(&partial, &["add", "--all"]);
				self.committed_as(&partial, subject);
			};
			self.git(&partial, &["checkout", "--quiet", "-b", "mine"]);
			change("side\n2\n3\nmine\n5\n6\nmain\n", "mine");
			self.git(&partial, &["checkout", "--quiet", "main"]);
			change("side\n2\n3\nours\n5\n6\nmain\n", "ours");
			let merge = Invocation::git(Effect::Writes, &partial, &["merge", "--quiet", "mine"]);
			assert!(!self.run(merge).succeeded(), "the line is in conflict");
			change("side\n2\n3\nsolved\n5\n6\nmain\n", "solved");
			partial
		}

		fn found_part(&self, folder: &Path, file: &str, skip: usize, count: usize) -> Vec<String> {
			let search = Search::File(PathBuf::from(file));
			let commits = smol::block_on(self.open(folder).search(&search, skip, count));
			let commits = commits.expect("a list").into_iter();
			let subjects = commits.map(|commit| commit.subject.to_string_lossy().into_owned());
			subjects.collect()
		}
	}

	#[test]
	fn search_test_file_in_parts_of_a_partial_clone_does_not_leave_out_a_commit_between_two_parts() {
		let sandbox = Sandbox::new();
		let partial = sandbox.merged_in_a_partial_clone();
		// git can do my merge again but not the older one, and whether mine is listed is not what this is about
		let whole = ["mine", "ours", "commit", "commit", "start"];
		for size in [1000, 1, 2, 3, 4, 5] {
			let parts = (0..6).flat_map(|part| sandbox.found_part(&partial, "file", part * size, size));
			let without_mine = parts.filter(|subject| subject != "solved");
			assert_eq!(without_mine.collect::<Vec<_>>(), whole, "in parts of {size}");
		}
	}

	#[test]
	fn search_test_file_keeps_my_merge_in_a_partial_clone_below_a_merge_of_three_branches() {
		let sandbox = Sandbox::new();
		let partial = sandbox.merged_in_a_partial_clone();
		let found = || sandbox.found_part(&partial, "file", 0, 3);
		assert_eq!(found(), ["solved", "mine", "ours"]);
		let top = sandbox.text(&partial, &["rev-parse", "HEAD"]);
		let tree = sandbox.text(&partial, &["rev-parse", "HEAD^{tree}"]);
		// this one leaves the file alone
		sandbox.merge_of_three(&partial, "main", &tree, &top);
		// one commit more than wanted is enough, and git reads that many without a file that is missing
		let options =
			["log", "--topo-order", "--follow", "--diff-merges=remerge", "--no-patch", "--format=%s", "--max-count=4"];
		let log = Invocation::git(Effect::Reads, &partial, &options).paths([Path::new("file")]);
		let log = sandbox.run(log);
		assert!(log.succeeded());
		assert!(log.output.ends_with(b"\nsolved\nmine\nours\n"));
		assert_eq!(found(), ["solved", "mine", "ours"]);
	}

	#[test]
	fn search_test_file_does_not_list_a_merge_that_changed_another_file_of_its_name_beside_the_rename() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("name used beside", &[("now", b"another\nfile\n"), ("earlier", b"1\n2\n3\n4\n")]);
		let root = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		sandbox.commit(&folder, "now", "another\nfile changed by the merge\n");
		let changed = sandbox.text(&folder, &["rev-parse", "HEAD^{tree}"]);
		let another = sandbox.merge_of_three(&folder, "changes-another", &changed, &root);
		let back = Invocation::git(Effect::Writes, &folder, &["reset", "--quiet", "--hard"]);
		assert!(sandbox.run(back.operand(&root).expect("a hash")).succeeded());
		fs::remove_file(folder.join("now")).expect("removed");
		sandbox.git(&folder, &["add", "--all"]);
		sandbox.committed_as(&folder, "delete another");
		fs::rename(folder.join("earlier"), folder.join("now")).expect("renamed");
		sandbox.git(&folder, &["add", "--all"]);
		sandbox.committed_as(&folder, "rename");
		let rename = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		// a merge that takes the file of neither side makes git look for changes on both of them
		sandbox.commit(&folder, "now", "1\n2\n3\n4\nsolved\n");
		let solved = sandbox.text(&folder, &["rev-parse", "HEAD^{tree}"]);
		sandbox.commit_of(&folder, "main", &solved, &[&another, &rename]);
		assert_eq!(sandbox.found(&folder, Search::File(PathBuf::from("now"))), ["main", "rename", "start"]);
	}

	#[test]
	fn search_test_file_in_parts_of_a_repository_that_can_only_be_read_with_merges_of_every_kind() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("read only parts", &[("file", b"1\n2\n3\n")]);
		let root = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		sandbox.commit(&folder, "file", "1\nthree sides\n3\n");
		let changed = sandbox.text(&folder, &["rev-parse", "HEAD^{tree}"]);
		sandbox.merge_of_three(&folder, "three-sides", &changed, &root);
		sandbox.git(&folder, &["reset", "--quiet", "--hard", "three-sides"]);
		let change = |content: &str, subject: &str| {
			fs::write(folder.join("file"), content).expect("written");
			sandbox.git(&folder, &["add", "--all"]);
			sandbox.committed_as(&folder, subject);
		};
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "side"]);
		change("1\nside\n3\n", "side");
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		change("1\nmain\n3\n", "main");
		let merge = Invocation::git(Effect::Writes, &folder, &["merge", "--quiet", "side"]);
		assert!(!sandbox.run(merge).succeeded(), "the line is in conflict");
		change("1\nsolved\n3\n", "solved");
		change("1\ntop\n3\n", "top");
		let objects = folder.join(".git/objects");
		let allow = |mode: u32| fs::set_permissions(&objects, fs::Permissions::from_mode(mode)).expect("a mode");
		allow(0o555);
		let parts = [1000, 1, 2, 3]
			.map(|size| (0..6).flat_map(|part| sandbox.found_part(&folder, "file", part * size, size)).collect::<Vec<_>>());
		allow(0o755);
		for part in parts {
			assert_eq!(part, ["top", "side", "main", "three-sides", "start"]);
		}
	}

	#[test]
	fn search_test_first_parts_of_a_file_whose_first_commit_can_not_be_read_in_a_partial_clone() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("whole", &[("other", b"1\n2\n3\nother\n")]);
		let change = |folder: &Path, content: &str, subject: &str| {
			fs::write(folder.join("file"), content).expect("written");
			sandbox.git(folder, &["add", "--all"]);
			sandbox.committed_as(folder, subject);
		};
		change(&folder, "1\n2\n3\n4\n5\n", "add");
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "side"]);
		change(&folder, "side\n2\n3\n4\n5\n", "side");
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		change(&folder, "1\n2\n3\n4\nmain\n", "main");
		sandbox.git(&folder, &["merge", "--quiet", "--no-edit", "side"]);
		let partial = sandbox.cloned_without_files(&folder, &[]);
		change(&partial, "side\n2\nmine\n4\nmain\n", "mine");
		let part = |count: usize| sandbox.found_part(&partial, "file", 0, count);
		assert_eq!(part(1), ["mine"]);
		assert_eq!(part(3), ["mine", "side", "main"]);
		// to look for an earlier name git reads the other file as it was then, which the clone doesn't have
		let whole = Search::File(PathBuf::from("file"));
		let whole = smol::block_on(sandbox.open(&partial).search(&whole, 0, 4));
		assert!(matches!(whole, Err(GitError::Refused(_))), "{whole:?}");
		let mine = sandbox.text(&partial, &["rev-parse", "HEAD"]);
		change(&partial, "side\n2\nthree sides\n4\nmain\n", "three sides");
		let tree = sandbox.text(&partial, &["rev-parse", "HEAD^{tree}"]);
		sandbox.merge_of_three(&partial, "main", &tree, &mine);
		assert_eq!(part(1), ["main"]);
		assert_eq!(part(3), ["main", "mine", "side"]);
	}

	#[test]
	fn search_test_word_of_two_dashes_is_a_word_and_not_the_end_of_the_options() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("dashes");
		sandbox.committed_as(&folder, "run git log -- file");
		sandbox.committed_as(&folder, "other");
		let mut refused = Vec::new();
		for typed in ["log -- file", "git log --", "-- file"] {
			for search in [Search::Message, Search::Author, Search::Committer] {
				let search = search(String::from(typed));
				let found = smol::block_on(sandbox.open(&folder).search(&search, 0, 10));
				let count = found.as_ref().map(Vec::len);
				let expected = usize::from(matches!(search, Search::Message(_)));
				if count != Ok(expected) {
					refused.push(format!(
						"{search:?}: {}",
						found.map_or_else(|error| error.to_string(), |found| found.len().to_string())
					));
				}
			}
			let query = Query::new(typed);
			let held = smol::block_on(sandbox.open(&folder).files_holding(&query, None));
			assert_eq!(held, Ok(Vec::new()), "{typed}");
		}
		assert_eq!(refused, [""; 0]);
	}

	#[test]
	fn search_test_backslash_and_a_capital_e_is_no_way_out_of_a_plain_text() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("signs", &[("file", b"anything\n")]);
		sandbox.committed_as(&folder, "anything");
		for typed in ["\\E", "\\E.*", "zzz\\E|any", "zzz\\E|any thing"] {
			assert_eq!(sandbox.found(&folder, Search::Message(String::from(typed))), [""; 0], "{typed}");
			let query = Query::new(typed);
			let held = smol::block_on(sandbox.open(&folder).files_holding(&query, None));
			assert_eq!(held, Ok(Vec::new()), "{typed} in a file");
		}
	}
}
