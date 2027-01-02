use {
	super::{
		BlamedCommit, Body, Conflict, Done, Failure, Field, FileDiff, FileState, FileStatus, IndexEntry, IndexPath,
		Operation, Repository, StagedPath, Unreadable, Version, VersionContent, Warnings, discarding::Glance,
	},
	crate::{
		command::{Effect, Invocation},
		undo::{Entry, JournalError, Kind, Own, State},
	},
	serde::{Deserialize, Serialize},
	smol::{fs, io::AsyncReadExt},
	std::{
		collections::{BTreeMap, BTreeSet},
		ffi::{OsStr, OsString},
		io::ErrorKind,
		iter::{self, Peekable},
		ops::Range,
		os::unix::{
			ffi::{OsStrExt, OsStringExt},
			fs::PermissionsExt,
		},
		path::{Path, PathBuf},
		pin::Pin,
	},
};

/// a file in conflict as it is on disk, with the conflicts that are still open in it
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Conflicted {
	pub path: PathBuf,
	/// nothing for a change of jj, which has its conflicts inside of it and stops nowhere
	pub(crate) step: Option<Stop>,
	/// what the index or the change holds of the file, so that two looks at it are only equal while every side is the
	/// same
	pub(crate) stages: Vec<IndexEntry>,
	/// the file with its markers, which is on disk for git
	pub disk: Vec<u8>,
	/// at least one, from the top of the file to its end
	pub conflicts: Vec<OpenConflict>,
}

/// where git stopped, because the next step of a rebase can leave the same bytes and the same versions, and what i
/// picked in one step says nothing about another, and neither does its undo
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stop {
	commit: Option<String>,
	/// nothing where git leaves no mark of what it did, as for a stash
	operation: Option<Operation>,
	/// the number of the patch, as git keeps it, because an operation with patches doesn't name one
	patch: Option<Vec<u8>>,
}

/// a file in conflict as a whole, for one that has no lines to choose from
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Sides {
	path: PathBuf,
	step: Stop,
	stages: Vec<IndexEntry>,
	/// the state of files that says what stands on disk, without the bytes, which can be very many
	file: State,
	/// whether marks of a conflict are still in the file on disk, and nothing where there is no file
	pub has_marks: Option<bool>,
}

/// a file whose conflict was solved, by me or in a terminal, before what git stopped in is committed
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Resolved {
	pub path: PathBuf,
	step: Stop,
	/// the versions that were in conflict
	stages: Vec<IndexEntry>,
	/// what is staged now, and nothing where the file was deleted
	staged: Option<IndexEntry>,
	/// the side that has the file just as it is staged, and nothing where that is both, none or in doubt
	pub taken: Option<Half>,
}

/// one of the two sides of a conflict: what was checked out or rebased onto, or what comes in
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Half {
	Here,
	There,
	/// one of the further sides that only jj has, counted from zero
	More(usize),
}

/// how a file in conflict is resolved, with the file as it was shown, which it must still be
#[derive(Clone, Debug, PartialEq)]
pub enum Solution {
	/// one pick for each of its conflicts
	Lines(Conflicted, Vec<Pick>),
	/// the file as one side has it, which can be no file at all
	Whole(Sides, Half),
}

/// what stands at the name of a file
#[derive(Clone, Debug, PartialEq, Eq)]
enum Standing {
	Nothing,
	File {
		content: Vec<u8>,
		mode: u32,
	},
	/// a link by where it leads
	Link(PathBuf),
}

/// one conflict that stands in the file as git wrote it, as ranges of the bytes on disk
/// here is what was checked out or rebased onto, and there is what comes in
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpenConflict {
	/// both sides with all of their markers, which a pick replaces
	pub block: Range<usize>,
	pub here: Range<usize>,
	pub there: Range<usize>,
	/// the further sides, and what each side was made from, which both only jj writes down
	pub more: Vec<Range<usize>>,
	pub originals: Vec<Range<usize>>,
	/// how many bytes at the end of here and of there are in neither version, because git ended a last line without
	/// a newline to give its marker a line of its own
	pub(crate) added: [usize; 2],
}

/// which lines stay in the place of a conflict
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pick {
	Here,
	There,
	/// the lines of here and then the ones of there
	Both,
	More(usize),
}

/// why a file in conflict has no lines to choose from
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NoLines {
	/// one side has no such file
	OneSided,
	NotText,
	TooLarge,
	/// the file on disk is not what git left there, apart from edits around its conflicts and conflicts that are gone
	NotAsWritten,
}

/// where the lines of one side of a conflict come from
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Credit {
	Commit { commit: Box<BlamedCommit>, is_replayed: bool },
	Unchanged,
	Deleted,
	Uncommitted,
}

/// what is read after the lines are on screen: for each conflict here and there, and nothing where git can't say
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Credits {
	pub places: Vec<[Option<Credit>; 2]>,
	/// the one branch that holds the picked commit, which is only looked up for a cherry-pick
	pub holder: Option<OsString>,
}

/// one conflict as git cuts it out of the three versions, wherever it is on disk
#[derive(Debug, PartialEq, Eq)]
struct Split {
	here: Vec<u8>,
	/// only there where my settings have git write it into the file
	base: Option<Vec<u8>>,
	there: Vec<u8>,
}

impl Solution {
	pub fn path(&self) -> &Path {
		match self {
			Self::Lines(file, _) => &file.path,
			Self::Whole(file, _) => &file.path,
		}
	}
}

impl OpenConflict {
	/// the lines of one side, which are none where there is no such side
	pub fn side(&self, half: Half) -> Range<usize> {
		match half {
			Half::Here => self.here.clone(),
			Half::There => self.there.clone(),
			Half::More(more) => self.more.get(more).cloned().unwrap_or_default(),
		}
	}
}

impl Half {
	/// the side that is at this place, where here comes first
	pub fn at(place: usize) -> Self {
		match place {
			0 => Self::Here,
			1 => Self::There,
			more => Self::More(more - 2),
		}
	}

	pub fn place(self) -> usize {
		match self {
			Self::Here => 0,
			Self::There => 1,
			Self::More(more) => more + 2,
		}
	}

	fn stage(self) -> u8 {
		match self {
			Self::Here => 2,
			Self::There | Self::More(_) => 3,
		}
	}

	pub fn pick(self) -> Pick {
		match self {
			Self::Here => Pick::Here,
			Self::There => Pick::There,
			Self::More(more) => Pick::More(more),
		}
	}
}

impl IndexEntry {
	/// what one side of a conflict has, or both had
	fn of(stages: &[Self], number: u8) -> Option<&Self> {
		stages.iter().find(|entry| entry.stage == number)
	}

	fn is_file(&self) -> bool {
		self.mode.starts_with("100")
	}
}

impl Resolved {
	pub fn is_deleted(&self) -> bool {
		self.staged.is_none()
	}

	/// how it stands among the changed files where git lists no change of it
	pub fn unchanged(&self) -> FileStatus {
		FileStatus {
			path: self.path.clone(),
			original: None,
			state: FileState::UNCHANGED,
			submodule: false,
			is_gone: self.is_deleted(),
		}
	}
}

impl Sides {
	fn stage(&self, number: u8) -> Option<&IndexEntry> {
		IndexEntry::of(&self.stages, number)
	}

	/// which sides have the file, as the index says it and not the status, which can be older
	pub fn conflict(&self) -> Conflict {
		match [1, 2, 3].map(|stage| self.stage(stage).is_some()) {
			[true, true, true] => Conflict::BothModified,
			[false, true, true] => Conflict::BothAdded,
			[true, false, true] => Conflict::DeletedByUs,
			[true, true, false] => Conflict::DeletedByThem,
			[false, true, false] => Conflict::AddedByUs,
			[false, false, true] => Conflict::AddedByThem,
			[_, false, false] => Conflict::BothDeleted,
		}
	}

	/// the file of one side, if that has it
	pub fn version(&self, half: Half) -> Option<Version> {
		let entry = self.stage(half.stage())?;
		Some(Version::Stored(entry.blob.clone()))
	}
}

impl Standing {
	/// whether the same stands in both, but for the mode, because a disk such as exfat keeps none
	fn is_like(&self, other: &Self) -> bool {
		match (self, other) {
			(Self::File { content, .. }, Self::File { content: other, .. }) => content == other,
			_ => self == other,
		}
	}
}

impl Split {
	/// the conflicts in a merge of versions whose lines all begin with a letter, and whether the last one ends it
	/// every line without the letter is a marker, whatever the versions hold
	fn cut(merged: &[u8]) -> (Vec<Self>, bool) {
		let mut lines = merged.split_inclusive(|byte| *byte == b'\n').peekable();
		let mut splits = Vec::new();
		loop {
			let between = Self::content(&mut lines);
			if lines.next().is_none() {
				return (splits, between.is_empty());
			}
			let here = Self::content(&mut lines);
			let base = lines.next_if(|line| line.starts_with(b"|"));
			let base = base.map(|_| Self::content(&mut lines));
			// the marker between the two sides, and below the one behind them
			lines.next();
			let there = Self::content(&mut lines);
			lines.next();
			splits.push(Self { here, base, there });
		}
	}

	/// everything up to the next marker, without the letters
	fn content<'merged>(lines: &mut Peekable<impl Iterator<Item = &'merged [u8]>>) -> Vec<u8> {
		let mut content = Vec::new();
		while let Some(line) = lines.next_if(|line| line.starts_with(b"a")) {
			content.extend_from_slice(&line[1..]);
		}
		content
	}

	/// this conflict, if exactly its lines and markers stand at a place on disk
	fn stands_at(&self, disk: &[u8], start: usize) -> Option<OpenConflict> {
		let here = Self::lines(disk, Self::marker(disk, start, b'<')?, &self.here)?;
		let mut end = here.end;
		if let Some(base) = &self.base {
			end = Self::lines(disk, Self::marker(disk, end, b'|')?, base)?.end;
		}
		let there = Self::lines(disk, Self::marker(disk, end, b'=')?, &self.there)?;
		let end = Self::marker(disk, there.end, b'>')?;
		Some(OpenConflict { block: start..end, here, there, more: Vec::new(), originals: Vec::new(), added: [0, 0] })
	}

	/// where the line behind a marker begins, whose label can say anything, while git writes none behind equals signs
	fn marker(disk: &[u8], start: usize, sign: u8) -> Option<usize> {
		let line = disk[start..].split_inclusive(|byte| *byte == b'\n').next()?;
		let label = line.strip_prefix(&[sign; 7])?.strip_suffix(b"\n")?;
		let is_git = matches!(label, b"" | b"\r") || (sign != b'=' && label.starts_with(b" "));
		is_git.then_some(start + line.len())
	}

	fn lines(disk: &[u8], start: usize, lines: &[u8]) -> Option<Range<usize>> {
		let end = start + lines.len();
		(disk.get(start..end)? == lines).then_some(start..end)
	}

	fn has_the_sides_of(&self, other: &Self) -> bool {
		(&self.here, &self.there) == (&other.here, &other.there)
	}
}

impl Conflicted {
	/// the conflicts of git's own merge that still stand in the file, and nothing where any of it is in doubt,
	/// because a pick would then replace lines of mine
	/// `ends` says whether the last conflict ends the merge, and the versions are the whole files of here and there
	fn find(disk: &[u8], splits: &[Split], ends: bool, versions: [&[u8]; 2]) -> Option<Vec<OpenConflict>> {
		let has = |signs: &[u8]| {
			let mut lines = versions.into_iter().flat_map(|version| version.split_inclusive(|byte| *byte == b'\n'));
			lines.any(|line| line.starts_with(signs))
		};
		let mut markers = vec![b"<<<<<<<", b"|||||||", b">>>>>>>"];
		// a version with an example of a conflict, which can't be told from a real one
		if markers.iter().any(|signs| has(*signs)) {
			return None;
		}
		// under a line of text it is a heading, and else it is left of a conflict that was solved by hand
		let has_headings = has(b"=======");
		if !has_headings {
			markers.push(b"=======");
		}
		let (mut found, mut left, mut at) = (Vec::new(), splits, 0);
		while let Some(line) = disk[at..].split_inclusive(|byte| *byte == b'\n').next() {
			if !markers.iter().any(|signs| line.starts_with(*signs)) {
				at += line.len();
				continue;
			}
			let mut fitting = left.iter().enumerate().filter_map(|(number, split)| {
				let conflict = split.stands_at(disk, at)?;
				Some((number, split, conflict))
			});
			let (number, split, mut conflict) = fitting.next()?;
			// the same bytes can be two conflicts, where a line of equals signs belongs to one of the sides
			if has_headings && fitting.any(|(_, other, _)| !split.has_the_sides_of(other)) {
				return None;
			}
			if ends && left.last() == Some(split) && conflict.block.end == disk.len() {
				let [here, there] = versions;
				conflict.added = [Self::added(&split.here, here), Self::added(&split.there, there)];
			}
			at = conflict.block.end;
			left = &left[number + 1..];
			found.push(conflict);
		}
		(!found.is_empty()).then_some(found)
	}

	/// how many bytes git put behind the last line of a version to end it
	fn added(lines: &[u8], version: &[u8]) -> usize {
		if version.ends_with(b"\n") {
			return 0;
		}
		let ends = |end: &&[u8]| {
			let text = lines.strip_suffix(*end);
			text.is_some_and(|text| version.ends_with(text))
		};
		let end = [&b"\n"[..], b"\r\n"].into_iter().find(ends);
		end.map_or(0, <[u8]>::len)
	}

	/// the file with one pick for each of its conflicts, where every byte around them is the one on disk
	/// there is none where the picks are not as many as the conflicts, or one is of a side that there isn't
	pub fn with(&self, picks: &[Pick]) -> Option<Vec<u8>> {
		if picks.len() != self.conflicts.len() {
			return None;
		}
		let (mut file, mut copied) = (Vec::with_capacity(self.disk.len()), 0);
		for (conflict, pick) in self.conflicts.iter().zip(picks) {
			file.extend_from_slice(&self.disk[copied..conflict.block.start]);
			let here = &self.disk[conflict.here.clone()];
			let there = &self.disk[conflict.there.clone()];
			let more = |more: usize| Some(self.disk[conflict.more.get(more)?.clone()].to_vec());
			let [here_added, there_added] = conflict.added;
			// only what is written last may end without a newline, or two lines would become one
			let (lines, added) = match (pick, there.is_empty()) {
				(Pick::Here, _) | (Pick::Both, true) => (here.to_vec(), here_added),
				(Pick::There, _) => (there.to_vec(), there_added),
				(Pick::Both, false) => ([here, there].concat(), there_added),
				(Pick::More(place), _) => (more(*place)?, 0),
			};
			file.extend_from_slice(&lines[..lines.len() - added]);
			copied = conflict.block.end;
		}
		file.extend_from_slice(&self.disk[copied..]);
		Some(file)
	}
}

/// the lines of one side in every conflict, and where git found each of them
struct Blamed<'file> {
	/// the numbers of the lines of each conflict in the file with this side everywhere, counted from one
	places: Vec<Range<usize>>,
	/// how many lines that file has
	count: usize,
	/// the commit of a line and its number there, also for the lines right above and below each conflict
	lines: BTreeMap<usize, (&'file BlamedCommit, usize)>,
}

impl Blamed<'_> {
	/// where the lines of a conflict come from, and nothing where that can't be told
	fn credit(&self, place: &Range<usize>) -> Option<Credit> {
		let own = place.clone().map(|line| self.lines.get(&line).copied());
		let own = own.collect::<Option<Vec<_>>>()?;
		if own.iter().any(|(commit, _)| commit.is_uncommitted()) {
			return Some(Credit::Uncommitted);
		}
		let since = own.iter().filter(|(commit, _)| !commit.is_boundary);
		if let Some((newest, _)) = since.max_by_key(|(commit, _)| commit.author.when) {
			return Some(Credit::Commit { commit: Box::new((*newest).clone()), is_replayed: false });
		}
		let (old, _) = own.first()?;
		// two branches can have met more than once, and then the numbers are of two files
		if own.iter().any(|(commit, _)| commit.hash != old.hash) {
			return None;
		}
		let beside = |line| {
			let (commit, number) = self.lines.get(&line)?;
			(commit.hash == old.hash).then_some(*number)
		};
		let above = match place.start {
			1 => Some(0),
			start => beside(start - 1),
		};
		let below = beside(place.end);
		let numbers = own.iter().map(|(_, number)| *number);
		let numbers = above.into_iter().chain(numbers).chain(below);
		let numbers = numbers.collect::<Vec<_>>();
		// numbers with a gap between them had other lines there
		if numbers.windows(2).any(|two| two[0] + 1 != two[1]) {
			return Some(Credit::Deleted);
		}
		// a newer line right beside the conflict says nothing about the old ones that it stands for
		let is_told = above.is_some() && (below.is_some() || place.end > self.count);
		is_told.then_some(Credit::Unchanged)
	}
}

impl Repository {
	/// who wrote the lines of each side that is a branch, where a side that is one commit has them all from it
	/// it only reads, and takes too long to wait for before the lines show
	pub async fn credits(&self, file: &Conflicted) -> Result<Credits, Failure> {
		// git runs the content filters of the repository on what it looks for
		self.check_programs().await?;
		let mut credits = Credits { places: vec![[None, None]; file.conflicts.len()], holder: None };
		let Some(step) = &file.step else {
			return Ok(credits);
		};
		let marked = step.operation.clone();
		let (Some(head), Some(operation)) = (&step.commit, self.behind(&file.path, marked).await?) else {
			return Ok(credits);
		};
		let Some(other) = operation.incoming() else {
			return Ok(credits);
		};
		let here = self.credits_of(file, Half::Here, [head, other]).await?;
		let is_branch = match &operation {
			Operation::Merge(_) | Operation::Squash(_) => true,
			Operation::Rebase(rebase) => rebase.merged.is_some(),
			_ => false,
		};
		let there = match is_branch {
			true => self.credits_of(file, Half::There, [other, head]).await?,
			false => vec![None; file.conflicts.len()],
		};
		let places = here.into_iter().zip(there);
		credits.places = places.map(|(here, there)| [here, there]).collect();
		match &operation {
			Operation::Rebase(rebase) if let Some(onto) = &rebase.onto => {
				let made = Invocation::git(Effect::Reads, &self.folder, &["rev-list"]);
				let made = made.hash(head)?.without(onto)?;
				let made = Self::read(&self.runner, made, Warnings::AreBesideThePoint).await?;
				let made = Self::lines(&made).filter_map(Field::hash);
				let made = made.collect::<BTreeSet<_>>();
				for [here, _] in &mut credits.places {
					if let Some(Credit::Commit { commit, is_replayed }) = here {
						*is_replayed = made.contains(&commit.hash);
					}
				}
			}
			Operation::CherryPick(_) => credits.holder = self.holder(other).await?,
			_ => {}
		}
		Ok(credits)
	}

	/// where the lines come from that a commit has in each conflict, as far as another commit doesn't have them from
	/// the same place
	async fn credits_of(
		&self,
		file: &Conflicted,
		side: Half,
		[tip, other]: [&str; 2],
	) -> Result<Vec<Option<Credit>>, Failure> {
		let content = file.with(&vec![side.pick(); file.conflicts.len()]);
		let content = content.unwrap_or_default();
		let count = |bytes: &[u8]| bytes.split_inclusive(|byte| *byte == b'\n').count();
		let (mut next, mut read) = (1, 0);
		let places = file.conflicts.iter().map(|conflict| {
			let start = next + count(&file.disk[read..conflict.block.start]);
			next = start + count(&file.disk[conflict.side(side)]);
			read = conflict.block.end;
			start..next
		});
		let places = places.collect::<Vec<_>>();
		let length = count(&content);
		let asked = places.iter().filter(|place| !place.is_empty());
		// with the line above and the one below, where there are some
		let asked = asked.map(|place| (place.start - 1).max(1)..=place.end.min(length));
		let asked = asked.collect::<Vec<_>>();
		if asked.is_empty() {
			return Ok(vec![None; places.len()]);
		}
		let passage = self.runner.passage().map_err(Failure::unwritable)?;
		let written = passage.folder().join("side");
		fs::write(&written, &content).await.map_err(Failure::unwritable)?;
		let text = |line: &[u8]| {
			let line = line.strip_suffix(b"\n").unwrap_or(line);
			line.strip_suffix(b"\r").unwrap_or(line).to_vec()
		};
		let content = content.split_inclusive(|byte| *byte == b'\n').map(text);
		let content = content.collect::<Vec<_>>();
		let blame = self.blame_since(&file.path, &written, asked.iter(), [tip, other]);
		let blame = match blame.await {
			// it has its reasons, as where the commit has the file under another name
			Err(Failure::Refused(_)) => return Ok(vec![None; places.len()]),
			blame => blame?,
		};
		let numbers = asked.into_iter().flatten().collect::<BTreeSet<_>>();
		let expected = numbers.iter().filter_map(|line| content.get(line - 1));
		// a content filter that takes lines out has git count in another file
		let found = blame.lines.iter().map(|line| text(&line.content));
		if !found.eq(expected.cloned()) {
			return Ok(vec![None; places.len()]);
		}
		let found = blame.lines.iter();
		let found = found.map(|line| (&blame.commits[line.commit], line.original));
		let blamed = Blamed { places, count: length, lines: numbers.into_iter().zip(found).collect() };
		let credits = blamed.places.iter().map(|place| blamed.credit(place));
		let mut credits = credits.collect::<Vec<_>>();
		// asked once, because a file can have hundreds of conflicts and the answer is the same for all of them
		let is_staged = credits.contains(&Some(Credit::Uncommitted)) && self.is_staged_anew(file, side, tip).await?;
		for (credit, place) in credits.iter_mut().zip(&blamed.places) {
			match credit {
				Some(Credit::Uncommitted) if !is_staged => *credit = None,
				// this only takes a command where no old line is left below
				Some(Credit::Unchanged) if self.ends_earlier(&blamed, place).await? => {
					*credit = Some(Credit::Deleted);
				}
				_ => {}
			}
		}
		let is_first = |credit: &Option<Credit>| match credit {
			Some(Credit::Commit { commit, .. }) => commit.previous.is_none(),
			_ => false,
		};
		// where the history is cut off, its first commit seems to have written all that it holds
		if credits.iter().any(is_first) && self.has_whole_history().await.is_err() {
			for credit in credits.iter_mut().filter(|credit| is_first(credit)) {
				*credit = None;
			}
		}
		Ok(credits)
	}

	/// whether something was staged on top of the commit, which is the only way for its side to have lines that are
	/// in no commit
	/// git also says so of lines that it can't find, as where the commit has the file under another name
	async fn is_staged_anew(&self, file: &Conflicted, side: Half, tip: &str) -> Result<bool, Failure> {
		if side != Half::Here {
			return Ok(false);
		}
		let name = [tip.as_bytes(), b":", file.path.as_os_str().as_bytes()].concat();
		let asked = Invocation::git(Effect::Reads, &self.folder, &["rev-parse", "--verify", "--quiet"]);
		let asked = asked.as_spelled().operand(OsString::from_vec(name))?;
		let committed = self.optional(asked).await?;
		let staged = file.stages.iter().find(|entry| entry.stage == 2);
		Ok(committed.is_some_and(|committed| staged.is_some_and(|staged| staged.blob.as_bytes() != committed)))
	}

	/// whether the commit that old lines come from had more lines below them than stand there now, where none of
	/// those is left
	async fn ends_earlier(&self, blamed: &Blamed<'_>, place: &Range<usize>) -> Result<bool, Failure> {
		let last = blamed.lines.get(&(place.end - 1));
		let last = last.filter(|_| place.end > blamed.count);
		let Some((commit, number)) = last else {
			return Ok(false);
		};
		let name = [commit.hash.as_bytes(), b":", &commit.path].concat();
		let old = Invocation::git(Effect::Reads, &self.folder, &["cat-file", "blob"]);
		let old = old.as_spelled().operand(OsString::from_vec(name))?;
		let old = Self::read(&self.runner, old, Warnings::AreBesideThePoint).await?;
		Ok(old.split_inclusive(|byte| *byte == b'\n').count() > *number)
	}

	/// the one branch that holds a commit, where the one of a remote with the same name is no other one
	async fn holder(&self, commit: &str) -> Result<Option<OsString>, Failure> {
		let list = ["for-each-ref", "--format=%(symref)%00%(refname)"];
		let list = Invocation::git(Effect::Reads, &self.folder, &list)
			.option("--contains", commit)
			.operand("refs/heads")?
			.operand("refs/remotes")?;
		let list = Self::read(&self.runner, list, Warnings::AreBesideThePoint).await?;
		// what a remote names as its default is only another name for one of its branches
		let holders = Self::lines(&list).filter_map(|line| line.strip_prefix(b"\0"));
		let holders = holders.collect::<Vec<_>>();
		let mine = holders.iter().filter_map(|name| name.strip_prefix(b"refs/heads/"));
		let theirs = holders.iter().filter_map(|name| name.strip_prefix(b"refs/remotes/"));
		let theirs = theirs.collect::<Vec<_>>();
		let own = theirs.iter().map(|name| {
			let own = Field::split_once(name, b"/");
			own.map_or(*name, |(_, own)| own)
		});
		let names = mine.clone().chain(own).collect::<BTreeSet<_>>();
		if names.len() != 1 {
			return Ok(None);
		}
		let holder = mine.chain(theirs.iter().copied().filter(|_| theirs.len() == 1));
		Ok(holder.take(1).find_map(Field::name))
	}

	/// a file in conflict with the places where git left both sides, or why there are none to choose from
	/// it only reads, and a conflict that i solved by hand is not among them
	pub async fn conflicted(&self, path: &Path) -> Result<Result<Conflicted, NoLines>, Failure> {
		let (step, stages) = self.in_conflict(path).await?;
		let stage = |number| IndexEntry::of(&stages, number);
		let (Some(here), Some(there)) = (stage(2), stage(3)) else {
			return Ok(Err(NoLines::OneSided));
		};
		if !here.is_file() || !there.is_file() {
			return Ok(Err(NoLines::NotText));
		}
		let (file, metadata) = match self.file_on_disk(path).await {
			Err(Failure::FileUnreadable(ErrorKind::NotFound)) => {
				return Ok(Err(NoLines::NotAsWritten));
			}
			on_disk => on_disk?,
		};
		if !metadata.is_file() {
			return Ok(Err(NoLines::NotAsWritten));
		}
		if metadata.len() > FileDiff::DISPLAY_LIMIT as u64 {
			return Ok(Err(NoLines::TooLarge));
		}
		// git merges two files as if they had no base where that is something else, such as a link
		let base = stage(1).filter(|base| base.is_file());
		let mut versions = [const { Vec::new() }; 3];
		for (content, entry) in versions.iter_mut().zip([Some(here), base, Some(there)]) {
			let Some(entry) = entry else {
				continue;
			};
			let version = Version::Stored(entry.blob.clone());
			*content = match self.content(&version).await? {
				VersionContent::Bytes(bytes) => bytes,
				VersionContent::TooLarge(_) => return Ok(Err(NoLines::TooLarge)),
			};
		}
		let disk = Self::content_of(&file).await?;
		for content in versions.iter().chain([&disk]) {
			match FileDiff::without_lines(content) {
				None => {}
				Some(Body::Binary) => return Ok(Err(NoLines::NotText)),
				Some(_) => return Ok(Err(NoLines::TooLarge)),
			}
		}
		// a merge goes by my setting, or by the first of these, and a check out that writes the markers anew by the
		// other one, whatever is set
		let merges_by = self.diff_algorithm().await?;
		let merges_by = merges_by.unwrap_or_else(|| b"histogram".to_vec());
		let anew = (merges_by != b"myers").then(|| b"myers".to_vec());
		let [here, _, there] = &versions;
		for algorithm in iter::once(merges_by).chain(anew) {
			let merged = self.merged_with_letters(&versions, algorithm).await?;
			let (splits, ends) = Split::cut(&merged);
			if let Some(conflicts) = Conflicted::find(&disk, &splits, ends, [here, there]) {
				let path = path.to_path_buf();
				return Ok(Ok(Conflicted { path, step: Some(step), stages, disk, conflicts }));
			}
		}
		Ok(Err(NoLines::NotAsWritten))
	}

	/// a file in conflict for taking the whole of one side, and nothing where no side can be taken: for a submodule,
	/// and where a folder or anything else stands that is neither a file nor a link
	pub async fn sides(&self, path: &Path) -> Result<Option<Sides>, Failure> {
		let (step, stages) = self.in_conflict(path).await?;
		if stages.iter().any(|side| side.mode == IndexEntry::SUBMODULE) {
			return Ok(None);
		}
		let has_marks = match self.file_on_disk(path).await {
			Err(Failure::FileUnreadable(ErrorKind::NotFound)) => None,
			on_disk => {
				let (file, metadata) = on_disk?;
				if !metadata.is_file() && !metadata.is_symlink() {
					return Ok(None);
				}
				Some(metadata.is_file() && Self::has_marks(&file).await?)
			}
		};
		Ok(Some(Sides {
			path: path.to_path_buf(),
			step,
			stages,
			file: self.files_at(vec![path.to_path_buf()]).await?,
			has_marks,
		}))
	}

	/// whether a line of a file on disk begins as a mark of git does
	/// a line of equals signs doesn't count, because it can just as well be below a heading
	/// git's own search skips what the attributes call binary, and text in utf-16, where a mark has zero bytes in it
	/// the file is read part by part, because one without line feeds can be as large as the disk
	async fn has_marks(file: &Path) -> Result<bool, Failure> {
		let mut file = fs::File::open(file).await.map_err(Failure::unreadable)?;
		let mut part = vec![0; 1 << 16];
		// a mark can begin in one part and end in the next
		let mut start = Vec::with_capacity(7);
		loop {
			let read = file.read(&mut part).await.map_err(Failure::unreadable)?;
			if read == 0 {
				return Ok(false);
			}
			for byte in &part[..read] {
				match byte {
					b'\n' => start.clear(),
					0 => {}
					_ if start.len() < 7 => {
						start.push(*byte);
						if b"<|>".iter().any(|sign| start == [*sign; 7]) {
							return Ok(true);
						}
					}
					_ => {}
				}
			}
		}
	}

	/// where git stopped and what the index holds of a file, which has to be in conflict
	/// asked before anything else about the file, and the step first, so that one that ends meanwhile makes a
	/// difference later
	async fn in_conflict(&self, path: &Path) -> Result<(Stop, Vec<IndexEntry>), Failure> {
		let stop = self.stop().await?;
		let mut listed = self.index_paths(&StagedPath::CONFLICTS).await?.into_iter();
		let listed = listed.find(|listed| listed.path == path.as_os_str().as_bytes());
		Ok((stop, listed.ok_or(Failure::ChangedSince)?.entries))
	}

	pub(super) async fn stop(&self) -> Result<Stop, Failure> {
		let commit = self.commit_id().await?;
		Ok(Stop {
			operation: self.marked_operation(commit.as_deref()).await?,
			patch: self.kept("rebase-apply/next").await?,
			commit,
		})
	}

	/// writes a file in conflict as it was picked and stages it, if everything about it is still as it was shown
	pub(super) async fn resolve(&self, solution: &Solution) -> Result<Done, Failure> {
		let path = solution.path();
		let title = format!("Resolve {}", path.display());
		let before = self.staged_beside(path.to_path_buf()).await?;
		let known = self.journal().ids()?.first().copied();
		let mut written = None;
		let resolve = async {
			let seen = Glance::at(&self.folder.join(path));
			let solved = self.solved_as(solution).await?;
			let put = self.put(path, solved.clone(), seen).await;
			put.map_err(|refusal| match refusal {
				Failure::WrittenMeanwhile(_) => Failure::ChangedSince,
				refusal => refusal,
			})?;
			written = Some(solved);
			// the file can be one that the settings of the repository read in, and git runs filters from here on
			self.check_programs().await?;
			let stage = Invocation::git(Effect::Writes, &self.folder, &Self::STAGE);
			let name = path.as_os_str().as_bytes().to_vec();
			self.succeed(stage.input(name)).await
		};
		let resolved = self.change(Kind::Staged, title, before, resolve).await;
		self.settled(path, known, resolved, written).await
	}

	/// how an action ended that was to write one file, given the number of the newest entry before it
	async fn settled(
		&self,
		path: &Path,
		known: Option<u64>,
		done: Result<Option<u64>, Failure>,
		written: Option<Standing>,
	) -> Result<Done, Failure> {
		// an editor that saved the file by now can have done so before the look at what the action left, and then an
		// undo would take that work for the action's own and write over it
		let entry = self.journal().ids()?.first().copied();
		let Some(id) = entry.filter(|id| Some(*id) > known) else {
			return done.map(|_| Done::Quietly);
		};
		let now = Self::standing(&self.folder.join(path)).await;
		match written {
			// all that changed is the work of others
			None => self.journal().retire(id)?,
			Some(written) if !now.as_ref().is_ok_and(|now| now.is_like(&written)) => {
				let entry = self.journal().read(id)?;
				self.journal().retire(id)?;
				let saved = || Failure::SavedMeanwhile(path.to_path_buf());
				return Err(self.all_copies_kept(&entry, done.err().unwrap_or_else(saved)));
			}
			Some(_) => {}
		}
		done.map(|_| Done::Quietly)
	}

	/// the files whose conflict was solved, for as long as what git stopped in is not committed
	/// git remembers them for longer, but how it calls both sides is only written down until then
	pub async fn solved_files(&self) -> Result<Vec<Resolved>, Failure> {
		if !self.has("MERGE_LABELS")? {
			return Ok(Vec::new());
		}
		let remembered = self.index_paths(&Self::SOLVED).await?;
		if remembered.is_empty() {
			return Ok(Vec::new());
		}
		let step = self.stop().await?;
		let mut listed = self.entries_of(&remembered).await?;
		let mut resolved = Vec::with_capacity(remembered.len());
		for IndexPath { path, entries } in remembered {
			// a submodule in conflict is solved in its own folder and with the commands of git
			let is_submodule = |entry: &IndexEntry| entry.mode == IndexEntry::SUBMODULE;
			if entries.iter().any(is_submodule) {
				continue;
			}
			let staged = listed.remove(&path).unwrap_or_default();
			// one that an undo brought back is remembered as well
			if staged.iter().any(|entry| entry.stage > 0) {
				continue;
			}
			let staged = staged.into_iter().next();
			let is_as_staged = |half: Half| {
				let side = IndexEntry::of(&entries, half.stage());
				let file = |entry: &IndexEntry| (entry.mode.clone(), entry.blob.clone());
				side.map(file) == staged.as_ref().map(file)
			};
			resolved.push(Resolved {
				path: Self::path(&path),
				step: step.clone(),
				taken: match [Half::Here, Half::There].map(is_as_staged) {
					[true, false] => Some(Half::Here),
					[false, true] => Some(Half::There),
					_ => None,
				},
				stages: entries,
				staged,
			});
		}
		let taken = resolved.iter().find(|resolved| resolved.taken.is_some());
		if let Some(first) = taken {
			// both sides then go by names of something else
			let is_known = step.operation.is_some() && self.behind(&first.path, step.operation.clone()).await?.is_some();
			if !is_known {
				resolved.iter_mut().for_each(|resolved| resolved.taken = None);
			}
		}
		Ok(resolved)
	}

	/// what the index holds of some paths, where one that it doesn't hold is missing
	async fn entries_of(&self, paths: &[IndexPath]) -> Result<BTreeMap<Vec<u8>, Vec<IndexEntry>>, Failure> {
		let mut found = BTreeMap::new();
		for some in paths.chunks(Self::PATHS_AT_ONCE) {
			let list = Invocation::git(Effect::Reads, &self.folder, &IndexPath::LIST);
			let list = list.paths(some.iter().map(|wanted| OsStr::from_bytes(&wanted.path)));
			let list = Self::read(&self.runner, list, Warnings::SpoilTheAnswer).await?;
			let listed = IndexPath::parse(&list);
			let listed = listed.ok_or(Failure::Unreadable(Unreadable::Index))?;
			found.extend(listed.into_iter().map(|held| (held.path, held.entries)));
		}
		Ok(found)
	}

	/// what a commit holds at a name
	pub(super) async fn committed(&self, commit: Option<&str>, path: &[u8]) -> Result<Option<IndexEntry>, Failure> {
		let Some(commit) = commit else {
			return Ok(None);
		};
		Ok(self.entries_at(commit, &[OsStr::from_bytes(path)]).await?.pop().map(|(_, entry)| entry))
	}

	/// what a commit holds at some names, or right at its top without one
	pub(crate) async fn entries_at(&self, commit: &str, paths: &[&OsStr]) -> Result<Vec<(PathBuf, IndexEntry)>, Failure> {
		let list = Invocation::git(Effect::Reads, &self.folder, &["ls-tree", "-z"]);
		let list = list.operand(commit)?.paths(paths);
		let list = Self::read(&self.runner, list, Warnings::SpoilTheAnswer).await?;
		let entries = list.split(|byte| *byte == 0).filter(|entry| !entry.is_empty());
		let entries = entries.map(|entry| {
			let (held, name) = Field::split_once(entry, b"\t")?;
			let held = held.split(|byte| *byte == b' ').collect::<Vec<_>>();
			let [mode, _, blob] = held[..] else {
				return None;
			};
			let entry = IndexEntry { mode: Field::mode(mode)?, blob: Field::hash(blob)?, stage: 0 };
			Some((PathBuf::from(OsStr::from_bytes(name)), entry))
		});
		entries.collect::<Option<_>>().ok_or(Failure::Unreadable(Unreadable::Index))
	}

	/// brings the conflict of a file back as git left it, if everything about it is still as it was shown
	/// what i typed in the file before or after it was solved is not a part of that, and undo has the last of it
	pub(super) async fn reopen(&self, shown: &Resolved) -> Result<Done, Failure> {
		let path = &shown.path;
		let title = format!("Reopen conflict in {}", path.display());
		// git runs a filter or a merge program of the repository to write the file
		self.check_programs().await?;
		let left = self.as_git_left(shown).await?;
		let before = self.staged_beside(path.clone()).await?;
		let stood = match &before {
			State::Index { file, .. } => file.clone(),
			_ => None,
		};
		let own = Own::Stopped(Box::new(shown.step.clone()));
		let known = self.journal().ids()?.first().copied();
		let reopen = async {
			let seen = Glance::at(&self.folder.join(path));
			if !self.solved_files().await?.contains(shown) {
				return Err(Failure::ChangedSince);
			}
			if let Some((_, stood)) = stood
				&& self.files_at(vec![path.clone()]).await? != *stood
			{
				return Err(Failure::ChangedSince);
			}
			if self.has_another_there(shown).await? {
				return Err(Failure::StandsInThePlace(path.clone()));
			}
			let entries = [IndexPath { path: path.as_os_str().as_bytes().to_vec(), entries: shown.stages.clone() }];
			self.put_together(path, left.clone(), seen, &entries).await
		};
		let reopened = self.change_with(Kind::Staged, title, before, Some(own), reopen);
		let reopened = reopened.await;
		self.settled(path, known, reopened, Some(left)).await
	}

	/// whether the name of a file that was solved is in use for something else, on disk or in the index
	async fn has_another_there(&self, shown: &Resolved) -> Result<bool, Failure> {
		let on_disk = fs::symlink_metadata(self.folder.join(&shown.path)).await;
		let is_other = |metadata: fs::Metadata| shown.is_deleted() || !(metadata.is_file() || metadata.is_symlink());
		if on_disk.is_ok_and(is_other) {
			return Ok(true);
		}
		// git would drop a file that is staged below the name, or where one of its folders was
		let list = Invocation::git(Effect::Reads, &self.folder, &["ls-files", "-z"]);
		let list = list.paths(shown.path.ancestors().filter(|path| *path != Path::new("")));
		let list = Self::read(&self.runner, list, Warnings::SpoilTheAnswer).await?;
		let name = shown.path.as_os_str().as_bytes();
		let others = list.split(|byte| *byte == 0);
		let others = others.filter(|other| !other.is_empty() && *other != name);
		Ok(Self::is_in_the_way(name, &others.collect()))
	}

	/// what git had at the name of a file when it stopped, as far as the versions in conflict say it
	async fn as_git_left(&self, shown: &Resolved) -> Result<Standing, Failure> {
		let stage = |number| IndexEntry::of(&shown.stages, number);
		let (here, there) = (stage(2), stage(3));
		if here.is_none() && there.is_none() {
			return Ok(Standing::Nothing);
		}
		let own = self.with_own_index()?;
		let own = &own.repository;
		let entries = shown.stages.clone();
		let path = shown.path.as_os_str().as_bytes().to_vec();
		own.write_index(&[IndexPath { path, entries }]).await?;
		let (Some(here), Some(there)) = (here, there) else {
			let half = here.map_or(Half::There, |_| Half::Here);
			return own.side(&shown.path, half).await;
		};
		// of two links git leaves the one from here
		if !here.is_file() || !there.is_file() {
			return own.side(&shown.path, Half::Here).await;
		}
		let written = own.passed(&shown.path, |folder| Invocation::conflict_into(&own.folder, folder));
		let mut written = written.await?;
		// git goes by there alone when it writes the marks anew, and a merge takes the mode that changed
		let changed = match here.mode == there.mode || stage(1).is_some_and(|base| base.mode == here.mode) {
			true => there,
			false => here,
		};
		if let Standing::File { mode, .. } = &mut written {
			*mode = match changed.mode == "100755" {
				true => *mode | (*mode & 0o444) >> 2,
				false => *mode & !0o111,
			};
		}
		Ok(written)
	}

	/// a refusal that also says where every copy of an entry is, if it has any
	pub(super) fn all_copies_kept(&self, entry: &Entry, refusal: Failure) -> Failure {
		let files = entry.before.copies().iter();
		let files = files.map(|copy| Self::path(&copy.path));
		let files = files.collect::<BTreeSet<_>>();
		match files.is_empty() {
			true => Self::link_told(entry, refusal),
			false => self.copies_kept(entry, &files, refusal),
		}
	}

	/// a refusal that also says where the link led that a resolved file was before, if it was one
	pub(super) fn link_told(entry: &Entry, refusal: Failure) -> Failure {
		if let State::Index { file: Some((_, stood)), .. } = &entry.before
			&& let State::Files { links, .. } = &**stood
			&& let [(path, target), ..] = &links[..]
		{
			return Failure::LinkReplaced { refusal: Box::new(refusal), path: Self::path(path), target: Self::path(target) };
		}
		refusal
	}

	/// what is to stand at the name of a file in conflict, once it is sure that the file is still as it was shown
	async fn solved_as(&self, solution: &Solution) -> Result<Standing, Failure> {
		match solution {
			Solution::Lines(shown, picks) => {
				if self.conflicted(&shown.path).await?.as_ref() != Ok(shown) {
					return Err(Failure::ChangedSince);
				}
				let metadata = fs::symlink_metadata(self.folder.join(&shown.path)).await;
				Ok(Standing::File {
					content: shown.with(picks).ok_or(Failure::ChangedSince)?,
					mode: metadata.map_err(Failure::unreadable)?.permissions().mode() & 0o7777,
				})
			}
			Solution::Whole(shown, half) => {
				// git can take long to write a side, as where a filter downloads the file, so the look comes after it
				let side = match shown.stage(half.stage()) {
					Some(_) => self.side(&shown.path, *half).await,
					None => Ok(Standing::Nothing),
				};
				if self.sides(&shown.path).await?.as_ref() != Some(shown) {
					return Err(Failure::ChangedSince);
				}
				side
			}
		}
	}

	/// the file of one side as git checks it out, with its filters, its rules for line ends and its mode
	async fn side(&self, path: &Path, half: Half) -> Result<Standing, Failure> {
		let option = match half {
			Half::Here => "--stage=2",
			Half::There | Half::More(_) => "--stage=3",
		};
		let write = |folder: &Path| {
			let write = Invocation::git(Effect::Reads, &self.folder, &["checkout-index", option]);
			// git puts these words right in front of the path, so they have to end with a slash
			write.option("--prefix", folder.join(""))
		};
		self.passed(path, write).await
	}

	/// what a command writes at the name of a file in a folder of the app
	async fn passed(&self, path: &Path, write: impl FnOnce(&Path) -> Invocation) -> Result<Standing, Failure> {
		let passage = self.runner.passage().map_err(Failure::unwritable)?;
		// a link on the way to the folder of the app is mine, and the look below follows none
		let folder = fs::canonicalize(passage.folder()).await;
		let folder = folder.map_err(Failure::unwritable)?;
		let write = write(&folder).paths([path]);
		Self::read(&self.runner, write, Warnings::AreBesideThePoint).await?;
		match Self::standing(&folder.join(path)).await? {
			// taken for what is to stand there, this would delete the file
			Standing::Nothing => Err(Failure::FileUnreadable(ErrorKind::NotFound)),
			written => Ok(written),
		}
	}

	async fn standing(file: &Path) -> Result<Standing, Failure> {
		let metadata = match fs::symlink_metadata(file).await {
			Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Standing::Nothing),
			metadata => metadata.map_err(Failure::unreadable)?,
		};
		if metadata.is_symlink() {
			let target = fs::read_link(file).await.map_err(Failure::unreadable)?;
			return Ok(Standing::Link(target));
		}
		if !metadata.is_file() {
			// reading a pipe would wait forever
			return Err(Failure::FileUnreadable(ErrorKind::InvalidInput));
		}
		Ok(Standing::File { content: Self::content_of(file).await?, mode: metadata.permissions().mode() & 0o7777 })
	}

	/// has something else stand at the name of a file, in one step, and only while what the caller saw there still does
	async fn put(&self, path: &Path, wanted: Standing, seen: Glance) -> Result<(), Failure> {
		// a folder on the way that became a link would lead out of the repository
		match self.file_on_disk(path).await {
			Ok(_) | Err(Failure::FileUnreadable(ErrorKind::NotFound)) => {}
			Err(refusal) => return Err(refusal),
		}
		let file = self.folder.join(path);
		match wanted {
			Standing::Nothing if Glance::at(&file) != seen => Err(Failure::WrittenMeanwhile(path.to_path_buf())),
			Standing::Nothing if seen == Glance::NOTHING => Ok(()),
			Standing::Nothing => fs::remove_file(&file).await.map_err(Failure::unwritable),
			// no content is ever written through a link, so the file that takes its place is made beside it
			Standing::File { content, mode } if file.is_symlink() => {
				let beside = Self::free_draft(&file)?;
				let (folder, nothing) = (&self.folder, Glance::NOTHING);
				Self::replace(folder, &beside, content, Some(mode), nothing).await?;
				self.take_the_place(&beside, path, seen).await
			}
			Standing::File { content, mode } => Self::replace(&self.folder, path, content, Some(mode), seen).await,
			Standing::Link(target) => {
				if let Some(folder) = file.parent() {
					fs::create_dir_all(folder).await.map_err(Failure::unwritable)?;
				}
				let beside = Self::free_draft(&file)?;
				let made = fs::unix::symlink(target, &beside).await;
				made.map_err(Failure::unwritable)?;
				self.take_the_place(&beside, path, seen).await
			}
		}
	}

	fn free_draft(file: &Path) -> Result<PathBuf, Failure> {
		let mut drafts = Self::drafts(file);
		let free = drafts.find(|beside| beside.symlink_metadata().is_err());
		free.ok_or(Failure::FileUnwritable(ErrorKind::AlreadyExists))
	}

	/// gives a draft the name of its file, or takes the draft away again
	async fn take_the_place(&self, beside: &Path, path: &Path, seen: Glance) -> Result<(), Failure> {
		let file = self.folder.join(path);
		let taken = match Glance::at(&file) == seen {
			true => fs::rename(beside, &file).await.map_err(Failure::unwritable),
			false => Err(Failure::WrittenMeanwhile(path.to_path_buf())),
		};
		if taken.is_err() {
			fs::remove_file(beside).await.ok();
		}
		taken
	}

	/// everything that is staged together with one file as it is on disk, for an action that writes both
	/// kept off the stack, because every undo asks it
	pub(super) fn staged_beside(
		&self,
		path: PathBuf,
	) -> Pin<Box<dyn Future<Output = Result<State, Failure>> + Send + '_>> {
		Box::pin(async move {
			let mut staged = self.staged().await?;
			if let State::Index { file, .. } = &mut staged {
				let name = path.as_os_str().as_bytes().to_vec();
				*file = Some((name, Box::new(self.files_at(vec![path]).await?)));
			}
			Ok(staged)
		})
	}

	/// puts the entries of a file that was resolved back into the index, and then what stood at its name, or neither
	/// kept off the stack, because it is a part of every undo of what is staged
	pub(super) fn put_conflict_back<'undo>(
		&'undo self,
		entry: &'undo Entry,
		path: &'undo [u8],
		left: &'undo State,
		restored: &'undo [IndexPath],
	) -> Pin<Box<dyn Future<Output = Result<(), Failure>> + Send + 'undo>> {
		Box::pin(async move {
			let stale = || Failure::UndoStale(entry.title.clone());
			let path = Self::path(path);
			let seen = Glance::at(&self.folder.join(&path));
			let is_as_left = self.files_at(vec![path.clone()]).await? == *left;
			if left.files().is_empty() && seen != Glance::NOTHING {
				return Err(Failure::StandsThereAgain(path));
			}
			let copies = entry.before.copies().iter().enumerate().collect::<Vec<_>>();
			if !is_as_left || !self.holds_copies(entry.id, &copies).await? {
				return Err(stale());
			}
			let old = self.stood_before(entry).await?;
			let put = self.put_together(&path, old, seen, restored).await;
			put.map_err(|refusal| match refusal {
				Failure::ChangedSince => stale(),
				refusal => refusal,
			})
		})
	}

	/// gives some paths these entries in the index and has something stand at the name of a file, or neither
	/// the index comes first, because a crash in between then leaves a file in conflict without its markers, and never
	/// the markers of one that counts as resolved, which the next commit would take along
	async fn put_together(
		&self,
		path: &Path,
		wanted: Standing,
		seen: Glance,
		entries: &[IndexPath],
	) -> Result<(), Failure> {
		// a solution can be what the commit holds, and then no state names its entry
		let mut held = self.entries_of(entries).await?;
		if !entries.is_empty() {
			self.write_index(entries).await?;
		}
		let Err(refusal) = self.put(path, wanted, seen).await else {
			return Ok(());
		};
		if !entries.is_empty() {
			let held = entries
				.iter()
				.map(|wanted| IndexPath { path: wanted.path.clone(), entries: held.remove(&wanted.path).unwrap_or_default() });
			self.write_index(&held.collect::<Vec<_>>()).await?;
		}
		Err(match refusal {
			Failure::WrittenMeanwhile(_) => Failure::ChangedSince,
			refusal => refusal,
		})
	}

	/// what stood at the name of a file before it was resolved, with the bytes that the entry keeps
	async fn stood_before(&self, entry: &Entry) -> Result<Standing, Failure> {
		let State::Index { file: Some((_, file)), .. } = &entry.before else {
			return Err(Failure::Journal(JournalError::Damaged));
		};
		Ok(match &**file {
			State::Files { copies, links } => match (&copies[..], &links[..]) {
				([copy, ..], _) => Standing::File {
					content: Self::content_of(&self.journal().copy(entry.id, 0)).await?,
					mode: copy.mode.unwrap_or(0o644),
				},
				([], [(_, target), ..]) => Standing::Link(Self::path(target)),
				([], []) => Standing::Nothing,
			},
			_ => return Err(Failure::Journal(JournalError::Damaged)),
		})
	}

	/// what git makes of here, the base and there, with a letter in front of every line of all three
	/// the letter keeps the lines apart from the markers of git, and without it this command joins two conflicts
	/// with only brackets and blank lines between them, which no other merge of git does
	async fn merged_with_letters(&self, versions: &[Vec<u8>; 3], algorithm: Vec<u8>) -> Result<Vec<u8>, Failure> {
		let passage = self.runner.passage().map_err(Failure::unwritable)?;
		let files = ["here", "base", "there"].map(|name| passage.folder().join(name));
		for (file, version) in files.iter().zip(versions) {
			let lines = version.split_inclusive(|byte| *byte == b'\n');
			let lettered = lines.flat_map(|line| [b"a", line]).collect::<Vec<_>>();
			fs::write(file, lettered.concat()).await.map_err(Failure::unwritable)?;
		}
		// the merge takes the place of the first file, because what a command prints goes into the activity log
		// how a conflict is written stays unsaid, because git reads that from my settings here as in every merge
		let merge = Invocation::git(Effect::Reads, &self.folder, &["merge-file", "--quiet"])
			.option("--diff-algorithm", OsString::from_vec(algorithm))
			.paths(&files);
		let outcome = self.runner.run(merge).await.map_err(Failure::Run)?;
		outcome.logged.map_err(Failure::Unlogged)?;
		// the number of conflicts, where 127 also stands for more of them
		if !matches!(outcome.exit, Some(0..=127)) {
			return Err(Failure::Refused(outcome));
		}
		let [merged, ..] = &files;
		fs::read(merged).await.map_err(Failure::unreadable)
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{Conflicted, Credit, Credits, Half, NoLines, Pick, Resolved, Sides, Solution},
		crate::{
			command::{Effect, Invocation},
			git::{Action, Done, Failure, FileDiff, FileState, Repository},
			sandbox::{Random, Sandbox, Snapshot},
		},
		rustix::process::{Resource, Rlimit, setrlimit},
		std::{
			env,
			fs::{self, File, Permissions},
			io::ErrorKind,
			os::unix::fs::{PermissionsExt, symlink},
			panic,
			path::{Path, PathBuf},
			process::Command,
			thread,
		},
	};

	/// the three versions of a file, where here is the one that is checked out when git stops
	#[derive(Debug)]
	struct Versions {
		base: Vec<u8>,
		here: Vec<u8>,
		there: Vec<u8>,
	}

	impl Versions {
		fn new(base: impl AsRef<[u8]>, here: impl AsRef<[u8]>, there: impl AsRef<[u8]>) -> Self {
			let [base, here, there] = [base.as_ref(), here.as_ref(), there.as_ref()].map(Vec::from);
			Self { base, here, there }
		}

		/// three conflicts far apart, and nothing else that differs
		fn with_three_conflicts() -> Self {
			let [base, here, there] = ["", "1", "2"].map(|side| {
				["top", "x", "y", "z"]
					.map(|line| format!("{line}{side}\nk\nl\nm\nn\no\n"))
					.concat()
					.replace(&format!("top{side}"), "top")
			});
			Self::new(base, here, there)
		}

		/// a file like code: some hundred lines, many of them alike, and changes of both sides near each other
		fn like_code(random: &mut Random) -> Self {
			let mut pick = |count: usize| random.next() as usize % count;
			let line = |pick: &mut dyn FnMut(usize) -> usize| match pick(12) {
				0 | 1 => String::from("}"),
				2 => String::from("\t}"),
				3 => String::from("});"),
				4 | 5 => String::new(),
				6 => String::from("\treturn value;"),
				7 => String::from("// ---"),
				_ => format!("\tlet value_{} = call({});", pick(60), pick(4)),
			};
			let base = (0..300 + pick(150)).map(|_| line(&mut pick)).collect::<Vec<_>>();
			let places = (0..30).map(|_| pick(base.len())).collect::<Vec<_>>();
			let mut changed = || {
				let mut lines = base.clone();
				for place in &places {
					// a side leaves some places alone
					if pick(5) == 0 {
						continue;
					}
					let start = (place + pick(5)).min(lines.len());
					let end = (start + pick(6)).min(lines.len());
					let new = (0..pick(6)).map(|_| line(&mut pick)).collect::<Vec<_>>();
					lines.splice(start..end, new);
				}
				lines
			};
			let [here, there] = [changed(), changed()];
			let [base, here, there] = [base, here, there].map(|lines| lines.join("\n") + "\n");
			Self::new(base, here, there)
		}

		/// a short file with lines like the markers of git, other line ends, and sometimes no newline at the end
		fn tricky(random: &mut Random) -> Self {
			const LINES: [&str; 14] = [
				"let a = 1;",
				"let b = 2;",
				"call(a)",
				"if x {",
				"return y",
				"end",
				"}",
				"",
				"\t}",
				"});",
				"=======",
				"======= x",
				"<<<<<< six",
				"a",
			];
			let mut pick = |count: usize| random.next() as usize % count;
			let end = ["\n", "\n", "\r\n"][pick(3)];
			let base = (0..pick(40)).map(|_| LINES[pick(LINES.len())]).collect::<Vec<_>>();
			let mut changed = |changes: usize| {
				let mut lines = base.clone();
				for _ in 0..changes {
					let start = pick(lines.len() + 1);
					let stop = (start + pick(3)).min(lines.len());
					let new = (0..pick(3)).map(|_| LINES[pick(LINES.len())]);
					let new = new.collect::<Vec<_>>();
					lines.splice(start..stop, new);
				}
				let text = lines.join(end);
				match lines.is_empty() || pick(3) == 0 {
					true => text,
					false => text + end,
				}
			};
			Self::new(changed(0), changed(6), changed(6))
		}
	}

	#[derive(Clone, Copy)]
	enum Step {
		/// writes one version of every file and commits it
		Base,
		Here,
		There,
		/// writes there and commits nothing
		Edit,
		Git(&'static [&'static str]),
	}

	/// one way to come into conflicts
	struct Way {
		name: &'static str,
		steps: &'static [Step],
		stops: &'static [&'static str],
	}

	impl Way {
		/// there is on topic and here on main, which is checked out
		const PARTED: [Step; 5] = [
			Step::Base,
			Step::Git(&["checkout", "--quiet", "-b", "topic"]),
			Step::There,
			Step::Git(&["checkout", "--quiet", "main"]),
			Step::Here,
		];

		const MERGE: Self = Self { name: "merge", steps: &Self::PARTED, stops: &["merge", "topic"] };

		const ALL: [Self; 12] = [
			Self::MERGE,
			Self { name: "pull", steps: &Self::PARTED, stops: &["pull", "--no-rebase", ".", "topic"] },
			Self { name: "squash", steps: &Self::PARTED, stops: &["merge", "--squash", "topic"] },
			Self { name: "rebase", steps: &Self::PARTED, stops: &["rebase", "main", "topic"] },
			Self { name: "rebase the older way", steps: &Self::PARTED, stops: &["rebase", "--apply", "main", "topic"] },
			Self {
				name: "merge step of a rebase",
				steps: &[
					Step::Base,
					Step::Git(&["checkout", "--quiet", "-b", "topic"]),
					Step::There,
					Step::Git(&["checkout", "--quiet", "main"]),
					Step::Here,
					Step::Git(&["merge", "--quiet", "--strategy-option=ours", "topic"]),
					Step::Git(&["checkout", "--quiet", "-b", "onto", "main~2"]),
					Step::Git(&["commit", "--quiet", "--allow-empty", "--message=onto"]),
				],
				stops: &["rebase", "--rebase-merges", "onto", "main"],
			},
			Self { name: "pick", steps: &Self::PARTED, stops: &["cherry-pick", "topic"] },
			Self { name: "staged pick", steps: &Self::PARTED, stops: &["cherry-pick", "--no-commit", "topic"] },
			Self { name: "revert", steps: &[Step::There, Step::Base, Step::Here], stops: &["revert", "--no-edit", "main~1"] },
			Self {
				name: "staged revert",
				steps: &[Step::There, Step::Base, Step::Here],
				stops: &["revert", "--no-commit", "main~1"],
			},
			Self {
				name: "stash",
				steps: &[Step::Base, Step::Edit, Step::Git(&["stash", "push", "--quiet"]), Step::Here],
				stops: &["stash", "apply"],
			},
			Self {
				name: "patches",
				steps: &[
					Step::Base,
					Step::Git(&["checkout", "--quiet", "-b", "topic"]),
					Step::There,
					Step::Git(&["format-patch", "--quiet", "-1", "--output=../patch"]),
					Step::Git(&["checkout", "--quiet", "main"]),
					Step::Here,
				],
				stops: &["am", "--3way", "../patch"],
			},
		];
	}

	impl Sandbox {
		/// a repository right before git stops, whose files are named by their number
		fn before(&self, settings: &[[&'static str; 2]], format: &'static str, way: &Way, files: &[Versions]) -> PathBuf {
			let folder = self.root().join("conflicted");
			fs::create_dir(&folder).expect("a new folder");
			self.git(&folder, &["init", "--quiet", "--initial-branch=main", format]);
			for [name, value] in settings {
				self.git(&folder, &["config", *name, *value]);
			}
			let write = |version: fn(&Versions) -> &Vec<u8>| {
				for (number, file) in files.iter().enumerate() {
					fs::write(folder.join(number.to_string()), version(file)).expect("written");
				}
			};
			for step in way.steps {
				match step {
					Step::Base => write(|file| &file.base),
					Step::Here => write(|file| &file.here),
					Step::There | Step::Edit => write(|file| &file.there),
					Step::Git(options) => {
						self.git(&folder, options);
						continue;
					}
				}
				if !matches!(step, Step::Edit) {
					self.git(&folder, &["add", "--all"]);
					self.git(&folder, &["commit", "--quiet", "--message=commit"]);
				}
			}
			folder
		}

		/// a merge of one file named 0 that waits
		fn merging(&self, file: Versions) -> PathBuf {
			let folder = self.before(&[], "--object-format=sha1", &Way::MERGE, &[file]);
			self.stops(&folder, Way::MERGE.stops);
			folder
		}

		fn conflicted(&self, folder: &Path, path: &str) -> Result<Result<Conflicted, NoLines>, Failure> {
			smol::block_on(self.open(folder).conflicted(Path::new(path)))
		}

		/// a file that has to have open conflicts
		fn shown_conflicts(&self, folder: &Path, path: &str) -> Conflicted {
			let shown = self.conflicted(folder, path).expect("readable");
			shown.unwrap_or_else(|reason| panic!("{path} has no lines: {reason:?}"))
		}

		/// how a file that has to have open conflicts is resolved with these picks
		fn picked(&self, folder: &Path, picks: &[Pick]) -> Action {
			let shown = self.shown_conflicts(folder, "0");
			Action::Resolve(Box::new(Solution::Lines(shown, picks.to_vec())))
		}

		fn sides(&self, folder: &Path, path: &str) -> Option<Sides> {
			smol::block_on(self.open(folder).sides(Path::new(path))).expect("readable")
		}

		/// how a file is resolved by the whole of one side
		fn whole(&self, folder: &Path, path: &str, half: Half) -> Action {
			let shown = self.sides(folder, path).expect("two sides");
			Action::Resolve(Box::new(Solution::Whole(shown, half)))
		}

		fn solved_files(&self, folder: &Path) -> Vec<Resolved> {
			smol::block_on(self.open(folder).solved_files()).expect("readable")
		}

		/// how the conflict of a file that has to be solved is opened again
		fn reopening(&self, folder: &Path, path: &str) -> Action {
			let mut solved = self.solved_files(folder).into_iter();
			let solved = solved.find(|solved| solved.path == Path::new(path));
			Action::Reopen(Box::new(solved.unwrap_or_else(|| panic!("{path} isn't solved"))))
		}

		/// opens the conflict of a solved file again, which has to bring back all there was, and takes that back too
		fn reopens(&self, folder: &Path, path: &str, start: &Snapshot, said: &str) {
			let solved = self.snapshot(folder);
			let reopened = self.apply(folder, self.reopening(folder, path));
			assert_eq!(reopened, Ok(Done::Quietly), "{said}");
			assert_eq!(self.snapshot(folder), *start, "{said}");
			assert_eq!(self.undoable(folder), Ok(Some(format!("Reopen conflict in {path}"))), "{said}");
			self.undoes(folder);
			assert_eq!(self.snapshot(folder), solved, "{said}");
		}

		/// a merge of one file with a conflict that is solved, and a git that does something of its own once the app
		/// has written the conflict into my index
		fn reopening_with(script: &str) -> (Self, PathBuf, Snapshot) {
			let sandbox = Self::with_program(&format!(
				"case \"$GIT_INDEX_FILE $*\" in ' update-index -z --index-info'*) if [ -e ../reopening ]; then rm ../reopening; git \"$@\"; {script}; exit; fi;; esac\nexec git \"$@\""
			));
			let folder = sandbox.merging(Versions::new("old\n", "here\n", "there\n"));
			let start = sandbox.snapshot(&folder);
			let resolved = sandbox.apply(&folder, sandbox.whole(&folder, "0", Half::There));
			assert_eq!(resolved, Ok(Done::Quietly));
			fs::write(sandbox.root().join("reopening"), "").expect("written");
			(sandbox, folder, start)
		}

		/// a merge of one file with a conflict, and a git that does something of its own when the file is staged
		fn merging_with(script: &str) -> (Self, PathBuf) {
			let sandbox = Self::with_program(&format!("case \"$*\" in 'add --sparse'*) {script};; esac\nexec git \"$@\""));
			let folder = sandbox.merging(Versions::new("old\n", "here\n", "there\n"));
			(sandbox, folder)
		}

		/// a merge of a file that there deleted and here changed
		fn merging_with_a_deleted_file() -> (Self, PathBuf) {
			let sandbox = Self::new();
			let folder = sandbox.committed("deleted", &[("0", b"old\n"), ("other", b"1\n")]);
			sandbox.git(&folder, &["checkout", "--quiet", "-b", "topic"]);
			sandbox.git(&folder, &["rm", "--quiet", "0"]);
			sandbox.git(&folder, &["commit", "--quiet", "--message=there"]);
			sandbox.git(&folder, &["checkout", "--quiet", "main"]);
			sandbox.commit(&folder, "0", "here\n");
			sandbox.stops(&folder, &["merge", "topic"]);
			(sandbox, folder)
		}

		/// an undo that has to go through
		fn undoes(&self, folder: &Path) {
			let undone = self.apply(folder, Action::Undo(None));
			assert!(matches!(undone, Ok(Done::Undone(_))), "{undone:?}");
		}
	}

	impl Failure {
		/// the failure inside and what the one copy that it names holds
		fn with_copy(self) -> (Self, Vec<u8>) {
			let Self::CopiesKept { refusal, files, copies, folder } = self else { panic!("no copy is named: {self:?}") };
			assert_eq!(files, [Path::new("0")]);
			assert_eq!(copies.len(), 1);
			(*refusal, fs::read(folder.join(&copies[0])).expect("a copy"))
		}
	}

	impl Conflicted {
		fn all(&self, pick: Pick) -> Vec<u8> {
			let picks = vec![pick; self.conflicts.len()];
			self.with(&picks).expect("a pick for each")
		}

		/// both sides of each conflict as the markers of git show them, which only holds for a file without lines
		/// that look like markers
		fn between_markers(disk: &[u8]) -> Vec<[Vec<u8>; 2]> {
			let (mut sides, mut at) = (Vec::<[Vec<u8>; 2]>::new(), None);
			for line in disk.split_inclusive(|byte| *byte == b'\n') {
				at = match line.get(..7) {
					Some(b"<<<<<<<") => {
						sides.push(Default::default());
						Some(0)
					}
					Some(b"=======") => Some(1),
					Some(b"|||||||" | b">>>>>>>") => None,
					_ => {
						if let (Some(at), Some(sides)) = (at, sides.last_mut()) {
							sides[at].extend_from_slice(line);
						}
						at
					}
				};
			}
			sides
		}

		fn sides(&self) -> Vec<[Vec<u8>; 2]> {
			let sides = self
				.conflicts
				.iter()
				.map(|conflict| [&conflict.here, &conflict.there].map(|side| self.disk[side.clone()].to_vec()));
			sides.collect()
		}
	}

	#[test]
	fn conflicted_test_every_operation_and_style_is_found_as_git_wrote_it() {
		let settings: [(&[[&'static str; 2]], &'static str); 6] = [
			(&[], "--object-format=sha1"),
			(&[["merge.conflictStyle", "diff3"]], "--object-format=sha1"),
			(&[["merge.conflictStyle", "zdiff3"]], "--object-format=sha1"),
			(&[["diff.algorithm", "myers"]], "--object-format=sha256"),
			(&[["merge.conflictStyle", "diff3"], ["diff.algorithm", "patience"]], "--object-format=sha256"),
			(&[["merge.conflictStyle", "zdiff3"], ["diff.algorithm", "myers"]], "--object-format=sha256"),
		];
		let seen = |seed: u64, way: &Way| {
			let mut random = Random(seed);
			let mut seen = 0;
			for (settings, format) in settings {
				let files = [(); 3].map(|()| Versions::like_code(&mut random));
				let sandbox = Sandbox::new();
				let folder = sandbox.before(settings, format, way, &files);
				sandbox.stops(&folder, way.stops);
				for number in 0..files.len() {
					let said = format!("{} {settings:?} seed {seed} file {number}", way.name);
					let name = number.to_string();
					let disk = fs::read(folder.join(&name)).expect("readable");
					let written = Conflicted::between_markers(&disk);
					if written.is_empty() {
						continue;
					}
					let shown = sandbox.conflicted(&folder, &name).expect("readable");
					let shown = shown.unwrap_or_else(|reason| panic!("{said}: {reason:?}"));
					assert_eq!(shown.sides(), written, "{said}");
					assert_eq!(shown.disk, disk, "{said}");
					seen += written.len();
				}
				assert_eq!(sandbox.left_behind(), 0);
			}
			seen
		};
		thread::scope(|scope| {
			let running = Way::ALL.iter().zip(1..).map(|(way, seed)| {
				let running = scope.spawn(move || seen(seed, way));
				(way.name, running)
			});
			for (name, running) in running.collect::<Vec<_>>() {
				let seen = running.join().unwrap_or_else(|_| panic!("{name} failed"));
				assert!(seen > 50, "only {seen} conflicts of a {name}");
			}
		});
	}

	#[test]
	fn conflicted_test_markers_that_a_check_out_wrote_anew_are_found() {
		let mut random = Random(5);
		let files = [(); 60].map(|()| Versions::like_code(&mut random));
		let sandbox = Sandbox::new();
		let folder = sandbox.before(&[], "--object-format=sha1", &Way::ALL[0], &files);
		sandbox.stops(&folder, Way::ALL[0].stops);
		let sides = |number: usize| {
			let disk = fs::read(folder.join(number.to_string())).expect("readable");
			Conflicted::between_markers(&disk)
		};
		let merged = (0..files.len()).map(sides).collect::<Vec<_>>();
		sandbox.git(&folder, &["checkout", "--quiet", "--merge", "--", "."]);
		let mut cut_anew = 0;
		for (number, merged) in merged.into_iter().enumerate() {
			let written = sides(number);
			// what is left without a conflict by either way has nothing to pick
			if written.is_empty() {
				continue;
			}
			let shown = sandbox.shown_conflicts(&folder, &number.to_string());
			assert_eq!(shown.sides(), written, "file {number}");
			cut_anew += usize::from(written != merged);
		}
		// else nothing here was cut another way than by the merge
		assert!(cut_anew > 0);
	}

	#[test]
	fn conflicted_test_conflicts_with_only_brackets_between_them_stay_two() {
		let [base, here, there] = ["", "1", "2"].map(|side| format!("top\nx{side}\n}}\n\n}}\n\n}}\ny{side}\nend\n"));
		let sandbox = Sandbox::new();
		let folder = sandbox.merging(Versions::new(base, here, there));
		let shown = sandbox.shown_conflicts(&folder, "0");
		assert_eq!(
			shown.sides(),
			[["x1\n", "x2\n"], ["y1\n", "y2\n"]].map(|sides| sides.map(|side| side.as_bytes().to_vec()))
		);
		assert_eq!(shown.with(&[Pick::There, Pick::Here]).as_deref(), Some(&b"top\nx2\n}\n\n}\n\n}\ny1\nend\n"[..]));
	}

	#[test]
	fn conflicted_test_both_added_without_a_base() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("added", &[("other", b"1\n")]);
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "topic"]);
		sandbox.commit(&folder, "new", "same\nthere\nalso the same\nend\n");
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		sandbox.commit(&folder, "new", "same\nhere\nalso the same\nend\n");
		for style in ["merge", "diff3", "zdiff3"] {
			sandbox.git(&folder, &["config", "merge.conflictStyle", style]);
			sandbox.stops(&folder, &["merge", "topic"]);
			let shown = sandbox.shown_conflicts(&folder, "new");
			let [here, there] = [Pick::Here, Pick::There].map(|pick| shown.all(pick));
			assert_eq!(here, b"same\nhere\nalso the same\nend\n", "{style}");
			assert_eq!(there, b"same\nthere\nalso the same\nend\n", "{style}");
			sandbox.git(&folder, &["merge", "--abort"]);
		}
	}

	#[test]
	fn conflicted_test_base_that_was_a_link_counts_as_none() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("link", &[("other", b"1\n")]);
		let file = folder.join("file");
		// taken for the base, this would leave nothing in conflict
		symlink("old\nk\nl\nhere\n", &file).expect("a link");
		sandbox.git(&folder, &["add", "--all"]);
		sandbox.git(&folder, &["commit", "--quiet", "--message=link"]);
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "topic"]);
		fs::remove_file(&file).expect("removed");
		sandbox.commit(&folder, "file", "same\nk\nl\nthere\n");
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		fs::remove_file(&file).expect("removed");
		sandbox.commit(&folder, "file", "same\nk\nl\nhere\n");
		sandbox.stops(&folder, &["merge", "topic"]);
		let shown = sandbox.shown_conflicts(&folder, "file");
		assert_eq!(shown.all(Pick::Here), b"same\nk\nl\nhere\n");
		assert_eq!(shown.all(Pick::There), b"same\nk\nl\nthere\n");
	}

	#[test]
	fn conflicted_test_base_that_is_a_merge_with_markers_of_its_own() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("crossed", &[("file", b"top\nbase\nend\n")]);
		sandbox.git(&folder, &["config", "merge.conflictStyle", "diff3"]);
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "topic"]);
		sandbox.commit(&folder, "file", "top\nthere\nend\n");
		sandbox.git(&folder, &["tag", "first"]);
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		sandbox.commit(&folder, "file", "top\nhere\nend\n");
		sandbox.git(&folder, &["tag", "second"]);
		// each takes the other in and solves it another way, so the next merge has two bases
		for (branch, other, solved) in [("main", "first", "top\nmain\nend\n"), ("topic", "second", "top\ntopic\nend\n")] {
			sandbox.git(&folder, &["checkout", "--quiet", branch]);
			sandbox.stops(&folder, &["merge", other]);
			sandbox.commit(&folder, "file", solved);
		}
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		sandbox.stops(&folder, &["merge", "topic"]);
		let disk = fs::read_to_string(folder.join("file")).expect("text");
		assert!(disk.contains("\n<<<<<<<<< "), "no markers in the base: {disk}");
		let shown = sandbox.shown_conflicts(&folder, "file");
		assert_eq!(shown.all(Pick::Here), b"top\nmain\nend\n");
		assert_eq!(shown.all(Pick::There), b"top\ntopic\nend\n");
	}

	#[test]
	fn conflicted_test_look_changes_nothing_and_names_are_no_patterns() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("names");
		fs::create_dir(folder.join("sub")).expect("a new folder");
		// git on a mac makes one sign of a letter and its accent, unless the name comes from another system
		sandbox.git(&folder, &["config", "core.precomposeUnicode", "false"]);
		let names = ["-a", ":(top)*", "sub/a [b]\n\u{e9}", "sub/e\u{301}"];
		let write = |side: &str| {
			for (number, name) in names.iter().enumerate() {
				let content = format!("secret {number}{side}\n");
				fs::write(folder.join(name), content).expect("written");
			}
			sandbox.git(&folder, &["add", "--all"]);
			sandbox.git(&folder, &["commit", "--quiet", "--message=commit"]);
		};
		write("");
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "topic"]);
		write(" there");
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		write(" here");
		sandbox.stops(&folder, &["merge", "topic"]);
		let before = sandbox.snapshot(&folder);
		for (number, name) in names.iter().enumerate() {
			let shown = sandbox.shown_conflicts(&folder, name);
			let there = format!("secret {number} there\n");
			assert_eq!(shown.all(Pick::There), there.as_bytes(), "{name:?}");
		}
		assert_eq!(sandbox.snapshot(&folder), before);
		assert_eq!(sandbox.left_behind(), 0);
		assert!(!sandbox.log_holds(b"secret"));
		// a folder is no file, and neither is a file that is not in conflict
		for name in ["sub", "gone"] {
			let shown = sandbox.conflicted(&folder, name);
			assert_eq!(shown, Err(Failure::ChangedSince), "{name}");
		}
	}

	#[test]
	fn conflicted_test_link_submodule_binary_huge_and_one_sided_files_have_no_lines() {
		let sandbox = Sandbox::new();
		let long = |last: &str| "\n".repeat(FileDiff::LINE_LIMIT) + last + "\n";
		let folder = sandbox.committed("kinds", &[("gone", b"1\n"), ("left", b"1\n")]);
		sandbox.git(&folder, &["rm", "--quiet", "--cached", "gone"]);
		let write = |side: &str, number: &'static str| {
			fs::write(folder.join("binary"), format!("a\0{side}\n")).expect("written");
			fs::write(folder.join("long"), long(side)).expect("written");
			fs::write(folder.join("grown"), format!("{side}\n")).expect("written");
			for name in ["edited", "removed", "replaced"] {
				fs::write(folder.join(name), format!("{side}\n")).expect("written");
			}
			fs::remove_file(folder.join("link")).ok();
			symlink(side, folder.join("link")).expect("a link");
			sandbox.git(&folder, &["add", "--all"]);
			sandbox.git(&folder, &["update-index", "--add", "--cacheinfo", number]);
			sandbox.git(&folder, &["commit", "--quiet", "--message=commit"]);
		};
		write("base", "160000,1111111111111111111111111111111111111111,module");
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "topic"]);
		fs::write(folder.join("left"), "there\n").expect("written");
		fs::remove_file(folder.join("gone")).expect("removed");
		write("there", "160000,2222222222222222222222222222222222222222,module");
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		fs::remove_file(folder.join("left")).expect("removed");
		fs::write(folder.join("gone"), "here\n").expect("written");
		write("here", "160000,3333333333333333333333333333333333333333,module");
		sandbox.stops(&folder, &["merge", "topic"]);
		// what somebody did to the files since
		let grown = File::options().write(true).open(folder.join("grown"));
		let grown = grown.and_then(|file| file.set_len(FileDiff::DISPLAY_LIMIT as u64 + 1));
		grown.expect("a file that takes no room");
		fs::remove_file(folder.join("removed")).expect("removed");
		fs::rename(folder.join("replaced"), folder.join("beside")).expect("moved");
		symlink("beside", folder.join("replaced")).expect("a link");
		let before = sandbox.snapshot(&folder);
		for (name, reason) in [
			("gone", NoLines::OneSided),
			("left", NoLines::OneSided),
			("link", NoLines::NotText),
			("module", NoLines::NotText),
			("binary", NoLines::NotText),
			("long", NoLines::TooLarge),
			("grown", NoLines::TooLarge),
			("removed", NoLines::NotAsWritten),
			("replaced", NoLines::NotAsWritten),
		] {
			assert_eq!(sandbox.conflicted(&folder, name), Ok(Err(reason)), "{name}");
		}
		assert_eq!(sandbox.shown_conflicts(&folder, "edited").conflicts.len(), 1);
		assert_eq!(sandbox.snapshot(&folder), before);
	}

	#[test]
	fn find_test_random_files_give_what_git_gives_for_ours_and_theirs() {
		let seen = |style: &'static str, seed: u64| {
			let mut random = Random(seed);
			let files = [(); 50].map(|()| Versions::tricky(&mut random));
			let sandbox = Sandbox::new();
			let settings = [["merge.conflictStyle", style]];
			let folder = sandbox.before(&settings, "--object-format=sha1", &Way::MERGE, &files);
			let read = |number: usize| fs::read(folder.join(number.to_string())).expect("readable");
			let attributes = folder.join(".git/info/attributes");
			// what git makes of every file when it picks one side, or both, for every conflict by itself
			let [ours, theirs, both] = ["ours", "theirs", ""].map(|side| {
				if side.is_empty() {
					fs::write(&attributes, "* merge=union\n").expect("written");
				}
				let merge = Invocation::git(Effect::Writes, &folder, &["merge", "--quiet"]);
				let merge = match side {
					"" => merge,
					side => merge.option("--strategy-option", side),
				};
				let merged = sandbox.run(merge.operand("topic").expect("a name"));
				assert!(merged.succeeded(), "{side}: {merged:?}");
				let made = (0..files.len()).map(read).collect::<Vec<_>>();
				sandbox.git(&folder, &["reset", "--quiet", "--hard", "HEAD~1"]);
				made
			});
			fs::remove_file(&attributes).expect("removed");
			sandbox.stops(&folder, Way::MERGE.stops);
			let mut seen = 0;
			for number in 0..files.len() {
				let said = format!("{style} seed {seed} {:?}", files[number]);
				let name = number.to_string();
				let shown = match sandbox.conflicted(&folder, &name) {
					// it went through without a conflict
					Err(Failure::ChangedSince) => continue,
					shown => shown.expect("readable"),
				};
				let shown = shown.unwrap_or_else(|reason| panic!("{said}: {reason:?}"));
				let made = [Pick::Here, Pick::There, Pick::Both].map(|pick| shown.all(pick));
				let mut wanted = [&ours, &theirs, &both].map(|side| side[number].clone());
				let last = shown.conflicts.last().expect("a conflict");
				let is_glued_to_nothing = last.block.end == shown.disk.len() && last.there.is_empty();
				if is_glued_to_nothing && !ours[number].ends_with(b"\n") {
					// git ends a last line of here for the lines of there, also where there are none
					let end = if shown.disk.ends_with(b"\r\n") { 2 } else { 1 };
					let ended = wanted[2].split_off(wanted[2].len() - end);
					assert!([&b"\n"[..], b"\r\n"].contains(&&*ended), "{said}");
				}
				assert_eq!(
					made.map(|file| file.escape_ascii().to_string()),
					wanted.map(|file| file.escape_ascii().to_string()),
					"{said}"
				);
				seen += 1;
			}
			seen
		};
		thread::scope(|scope| {
			let styles = [("merge", 1), ("diff3", 2), ("zdiff3", 3)];
			let running = styles.map(|(style, seed)| scope.spawn(move || seen(style, seed)));
			for running in running {
				let seen = running.join().expect("no difference");
				assert!(seen > 20, "only {seen} files in conflict");
			}
		});
	}

	#[test]
	fn find_test_example_in_a_guide_is_never_offered() {
		let example = "<<<<<<< HEAD\nfoo\n=======\nbar\n>>>>>>> topic\n";
		let guide = |line: &str| format!("Guide\n{example}text one\ntext two\n{line}\nend\n");
		let sandbox = Sandbox::new();
		let folder = sandbox.merging(Versions::new(guide("old"), guide("foo"), guide("bar")));
		let refused = Ok(Err(NoLines::NotAsWritten));
		assert_eq!(sandbox.conflicted(&folder, "0"), refused);
		// the real one is solved by hand, and the example has the same lines
		fs::write(folder.join("0"), guide("foo and bar")).expect("written");
		assert_eq!(sandbox.conflicted(&folder, "0"), refused);
	}

	#[test]
	fn conflicted_test_same_merge_is_never_run_twice() {
		for (algorithm, merges) in [("myers", 1), ("histogram", 2)] {
			let sandbox = Sandbox::new();
			let folder = sandbox.merging(Versions::new("old\n", "here\n", "there\n"));
			sandbox.git(&folder, &["config", "diff.algorithm", algorithm]);
			fs::write(folder.join("0"), "solved\n").expect("written");
			let shown = sandbox.conflicted(&folder, "0");
			assert_eq!(shown, Ok(Err(NoLines::NotAsWritten)));
			let entries = sandbox.entries();
			let run = entries.iter().filter(|entry| entry.command.contains("merge-file"));
			assert_eq!(run.count(), merges, "{algorithm}");
		}
	}

	#[test]
	fn sides_test_marks_are_found_among_any_bytes_and_a_heading_is_none() {
		let sandbox = Sandbox::new();
		let folder = sandbox.merging(Versions::new("old\n", "here\n", "there\n"));
		// my own settings for a search mean something else by the same words
		sandbox.git(&folder, &["config", "grep.patternType", "fixed"]);
		let has_marks = || sandbox.sides(&folder, "0").expect("two sides").has_marks;
		for (disk, expected) in [
			(&b"a\xffb\n\xc3\n<<<<<<< HEAD\r\nx\n"[..], true),
			(b"x\n>>>>>>> topic", true),
			(b"x\n||||||| 1234567\n", true),
			(b"Install\n=======\nx <<<<<<< HEAD\n<<<<<< x\n", false),
			(b"", false),
			// a mark that a part of the file ends in the middle of, as itself and in utf-16
			(&[&[b'x'; (1 << 16) - 4][..], b"\n<<<<<<< HEAD\n"].concat(), true),
			(&[&[b'x'; (1 << 16) - 3][..], b"\n\0<\0<\0<\0<\0<\0<\0<\0 "].concat(), true),
			(&[&[b'x'; (1 << 16) - 4][..], b"\n<<<x<<<<\n<<<\n<<<<"].concat(), false),
		] {
			fs::write(folder.join("0"), disk).expect("written");
			let said = String::from_utf8_lossy(disk);
			assert_eq!(has_marks(), Some(expected), "{said}");
		}
		fs::remove_file(folder.join("0")).expect("removed");
		assert_eq!(has_marks(), None);
		symlink("<<<<<<< HEAD", folder.join("0")).expect("a link");
		assert_eq!(has_marks(), Some(false));
	}

	#[test]
	fn find_test_twins_with_another_split_are_refused() {
		let between = "k\nl\nm\nn\n";
		let sandbox = Sandbox::new();
		let folder = sandbox.merging(Versions::new(
			format!("one\n{between}two\nz\n"),
			format!("a\n=======\nb\n{between}a\nz\n"),
			format!("c\n{between}b\n=======\nc\nz\n"),
		));
		let twin = "<<<<<<< HEAD\na\n=======\nb\n=======\nc\n>>>>>>> topic\n";
		let file = folder.join("0");
		let disk = fs::read_to_string(&file).expect("text");
		assert_eq!(disk, format!("{twin}{between}{twin}z\n"));
		let refused = Ok(Err(NoLines::NotAsWritten));
		assert_eq!(sandbox.conflicted(&folder, "0"), refused);
		fs::write(&file, format!("solved\n{between}{twin}z\n")).expect("written");
		assert_eq!(sandbox.conflicted(&folder, "0"), refused);
	}

	#[test]
	fn find_test_twins_with_the_same_sides_are_offered_whichever_was_solved() {
		let text = |side: &str| format!("{side}\nk\nl\nm\nn\n{side}\nk\nl\nm\nn\n{side}\n");
		let sandbox = Sandbox::new();
		let folder = sandbox.merging(Versions::new(text("old"), text("here"), text("there")));
		let file = folder.join("0");
		let disk = fs::read_to_string(&file).expect("text");
		assert_eq!(sandbox.shown_conflicts(&folder, "0").conflicts.len(), 3);
		let twin = "<<<<<<< HEAD\nhere\n=======\nthere\n>>>>>>> topic\n";
		fs::write(&file, disk.replacen(twin, "solved\n", 1)).expect("written");
		let shown = sandbox.shown_conflicts(&folder, "0");
		assert_eq!(
			shown.with(&[Pick::Here, Pick::There]).as_deref(),
			Some(&b"solved\nk\nl\nm\nn\nhere\nk\nl\nm\nn\nthere\n"[..])
		);
	}

	#[test]
	fn find_test_equals_signs_as_a_heading_go_to_the_right_side() {
		let heading = "Title\n=======\ntext\n";
		for (here, there) in [(heading, "other\n"), ("other\n", heading), (heading, "Name\n=======\n")] {
			let [base, here, there] = ["old\n", here, there].map(|side| format!("top\n{side}end\n"));
			let sandbox = Sandbox::new();
			let folder = sandbox.merging(Versions::new(base, &here, &there));
			let shown = sandbox.shown_conflicts(&folder, "0");
			assert_eq!(shown.all(Pick::Here), here.as_bytes());
			assert_eq!(shown.all(Pick::There), there.as_bytes());
		}
	}

	#[test]
	fn find_test_edits_outside_and_a_solved_conflict_stay() {
		let sandbox = Sandbox::new();
		let folder = sandbox.merging(Versions::with_three_conflicts());
		let file = folder.join("0");
		let disk = fs::read_to_string(&file).expect("text");
		let edited = disk.replacen("top\n", "a line of mine\ntop\n", 1).replacen(
			"<<<<<<< HEAD\ny1\n=======\ny2\n>>>>>>> topic\n",
			"y both\n",
			1,
		);
		// and one without a newline at the end
		fs::write(&file, edited + "mine too").expect("written");
		let shown = sandbox.shown_conflicts(&folder, "0");
		let between = "k\nl\nm\nn\no\n";
		let wanted = format!("a line of mine\ntop\n{between}x2\n{between}y both\n{between}z1\n{between}mine too");
		let made = shown.with(&[Pick::There, Pick::Here]).expect("two picks");
		assert_eq!(String::from_utf8_lossy(&made), wanted);
	}

	#[test]
	fn find_test_unknown_marker_is_refused() {
		let sandbox = Sandbox::new();
		let folder = sandbox.merging(Versions::with_three_conflicts());
		let file = folder.join("0");
		let disk = fs::read_to_string(&file).expect("text");
		let sized = |size: usize| {
			["<", "=", ">"].into_iter().fold(disk.clone(), |text, sign| text.replace(&sign.repeat(7), &sign.repeat(size)))
		};
		let wide = disk.encode_utf16().flat_map(u16::to_le_bytes);
		let first = "<<<<<<< HEAD\nx1\n=======\nx2\n>>>>>>> topic\n";
		let left_of_the_first = |left| disk.replacen(first, left, 1).into_bytes();
		let cases = [
			("signs left alone", left_of_the_first("=======\n")),
			("signs below a side", left_of_the_first("x1\n=======\n")),
			("only here left", left_of_the_first("<<<<<<< HEAD\nx1\n")),
			("only there left", left_of_the_first("x2\n>>>>>>> topic\n")),
			("an edit inside", disk.replace("y2\n", "y3\n").into_bytes()),
			("a line more", disk.replace("y2\n", "y2\n\n").into_bytes()),
			("no last marker", disk.replacen(">>>>>>> topic\n", "", 1).into_bytes()),
			("no middle marker", disk.replacen("=======\n", "", 1).into_bytes()),
			("no first marker", disk.replacen("<<<<<<< HEAD\n", "", 1).into_bytes()),
			("a marker moved", disk.replace("x1\n=======\n", "=======\nx1\n").into_bytes()),
			("a marker with a word", disk.replacen("=======\n", "=======x\n", 1).into_bytes()),
			("a separator with a note", disk.replacen("=======\n", "======= a note\n", 1).into_bytes()),
			("a marker twice", disk.replacen(">>>>>>> topic\n", ">>>>>>> topic\n>>>>>>> topic\n", 1).into_bytes()),
			("an old base", disk.replacen("=======\n", "||||||| base\nx\n=======\n", 1).into_bytes()),
			("five signs", sized(5).into_bytes()),
			("ten signs", sized(10).into_bytes()),
			("line ends of windows", disk.replace('\n', "\r\n").into_bytes()),
			("cut off", disk.as_bytes()[..disk.len() - 20].to_vec()),
			("empty", Vec::new()),
			("solved", disk.lines().filter(|line| line.len() < 7).collect::<String>().into_bytes()),
			("a conflict twice", disk.repeat(2).into_bytes()),
		];
		for (said, text) in cases {
			assert_ne!(text, disk.as_bytes(), "{said}");
			fs::write(&file, text).expect("written");
			let shown = sandbox.conflicted(&folder, "0");
			assert_eq!(shown, Ok(Err(NoLines::NotAsWritten)), "{said}");
		}
		fs::write(&file, wide.collect::<Vec<_>>()).expect("written");
		assert_eq!(sandbox.conflicted(&folder, "0"), Ok(Err(NoLines::NotText)));
		// the label is only for me to read
		fs::write(&file, disk.replace(" topic", "").replace(" HEAD", " a b")).expect("written");
		assert_eq!(sandbox.shown_conflicts(&folder, "0").conflicts.len(), 3);
	}

	#[test]
	fn find_test_what_git_itself_writes_another_way_is_refused() {
		for (attributes, settings) in [
			("0 conflict-marker-size=9\n", &[][..]),
			("0 text eol=crlf\n", &[]),
			("", &[["core.autocrlf", "true"]]),
			("0 merge=union\n", &[]),
		] {
			let sandbox = Sandbox::new();
			let format = "--object-format=sha1";
			let files = [Versions::with_three_conflicts()];
			let folder = sandbox.before(settings, format, &Way::MERGE, &files);
			let into = folder.join(".git/info/attributes");
			fs::write(into, attributes).expect("written");
			let merge = Invocation::git(Effect::Writes, &folder, Way::MERGE.stops);
			let stops = !sandbox.run(merge).succeeded();
			let shown = sandbox.conflicted(&folder, "0");
			let wanted = match stops {
				true => Ok(Err(NoLines::NotAsWritten)),
				false => Err(Failure::ChangedSince),
			};
			assert_eq!(shown, wanted, "{attributes:?} {settings:?}");
			assert_eq!(stops, !attributes.contains("union"));
		}
	}

	#[test]
	fn with_test_bytes_that_are_no_text_come_through() {
		let line = |side: &[u8]| [&b"\xff\xfe top\r\x0b\n"[..], side, b"\n\x80 end\r\r\n"].concat();
		let (here, there) = (line(b"\xc3 here\r"), line(b"\xed\xa0\x80 there\x1b"));
		let sandbox = Sandbox::new();
		let folder = sandbox.merging(Versions::new(line(b"old"), &here, &there));
		let shown = sandbox.shown_conflicts(&folder, "0");
		assert_eq!(shown.all(Pick::Here), here);
		assert_eq!(shown.all(Pick::There), there);
	}

	#[test]
	fn with_test_both_keeps_the_order_and_glues_no_lines() {
		for end in ["\n", "\r\n"] {
			// what each side ends with, and what both make together
			for (here, there, both) in [
				("1|", "2|", "1|2|"),
				("1", "2", "1|2"),
				("1|", "2", "1|2"),
				("1", "2|", "1|2|"),
				("1", "", "1"),
				("1|", "", "1|"),
				("", "2", "2"),
			] {
				let [base, here, there, both] = ["0|", here, there, both].map(|text| format!("top|{text}").replace('|', end));
				let said = format!("{here:?} {there:?}");
				let sandbox = Sandbox::new();
				let folder = sandbox.merging(Versions::new(base, &here, &there));
				let shown = sandbox.shown_conflicts(&folder, "0");
				let made = [Pick::Here, Pick::There, Pick::Both].map(|pick| shown.all(pick));
				let made = made.map(|file| String::from_utf8_lossy(&file).into_owned());
				assert_eq!(made, [here, there, both], "{said}");
				assert_eq!(shown.with(&[]), None);
				assert_eq!(shown.with(&[Pick::Here; 2]), None);
			}
		}
	}

	#[test]
	fn with_test_newline_that_git_added_stays_where_i_wrote_on_below_it() {
		let sandbox = Sandbox::new();
		let folder = sandbox.merging(Versions::new("top\nold", "top\nhere", "top\nthere"));
		let file = folder.join("0");
		let mut disk = fs::read(&file).expect("readable");
		disk.extend_from_slice(b"mine\n");
		fs::write(&file, disk).expect("written");
		let shown = sandbox.shown_conflicts(&folder, "0");
		assert_eq!(shown.all(Pick::Here), b"top\nhere\nmine\n");
	}

	#[test]
	fn with_test_newline_of_my_own_stays_where_i_deleted_all_that_came_below_it() {
		// the last line of the version is like the one in the conflict and has no newline
		// the merge ends in that line or in a conflict of its own
		for last in [["same"; 3], ["old", "same", "there too"]] {
			let sides = ["old", "same", "there"].into_iter().zip(last);
			let [base, here, there] = sides
				.map(|(side, last)| format!("top\n{side}\nk\nl\nm\nn\n{last}"))
				.collect::<Vec<_>>()
				.try_into()
				.expect("three versions");
			let sandbox = Sandbox::new();
			let folder = sandbox.merging(Versions::new(base, here, there));
			let file = folder.join("0");
			let disk = fs::read_to_string(&file).expect("text");
			let (kept, _) = disk.split_once("k\n").expect("lines below the first conflict");
			fs::write(&file, kept).expect("written");
			let shown = sandbox.shown_conflicts(&folder, "0");
			assert_eq!(shown.all(Pick::Here), b"top\nsame\n", "{last:?}");
		}
	}

	#[test]
	fn resolve_test_file_index_or_step_changed_since_writes_nothing() {
		let sandbox = Sandbox::new();
		let folder = sandbox.merging(Versions::new("old\n", "here\n", "there\n"));
		let file = folder.join("0");
		let disk = fs::read(&file).expect("readable");
		let actions = [sandbox.picked(&folder, &[Pick::There]), sandbox.whole(&folder, "0", Half::There)];
		let refused = |said: &str| {
			let start = sandbox.snapshot(&folder);
			for action in &actions {
				let resolved = sandbox.apply(&folder, action.clone());
				assert_eq!(resolved, Err(Failure::ChangedSince), "{said}");
				assert_eq!(sandbox.snapshot(&folder), start, "{said}");
				assert_eq!(sandbox.undoable(&folder), Ok(None), "{said}");
			}
		};
		// all that was shown of the conflict is still there, below a line of mine
		fs::write(&file, [&b"mine\n"[..], &disk].concat()).expect("written");
		refused("an edit");
		fs::remove_file(&file).expect("removed");
		refused("a file that is gone");
		fs::write(&file, &disk).expect("written");
		sandbox.git(&folder, &["add", "0"]);
		refused("staged in a terminal");
	}

	#[test]
	fn resolve_test_same_bytes_and_versions_in_a_later_step_of_a_rebase_are_another_file() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("steps", &[("0", b"old\n")]);
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "topic"]);
		// the first and the last commit make the same change
		for content in ["there\n", "old\n", "there\n"] {
			sandbox.commit(&folder, "0", content);
		}
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		sandbox.commit(&folder, "0", "here\n");
		sandbox.stops(&folder, &["rebase", "main", "topic"]);
		let disk = fs::read(folder.join("0")).expect("readable");
		let first = sandbox.snapshot(&folder);
		let actions = [sandbox.picked(&folder, &[Pick::There]), sandbox.whole(&folder, "0", Half::There)];
		sandbox.stops(&folder, &["rebase", "--skip"]);
		sandbox.stops(&folder, &["rebase", "--skip"]);
		// but for the name of the commit behind the last marker, which i can take out
		fs::write(folder.join("0"), disk).expect("written");
		assert_eq!(sandbox.snapshot(&folder), first, "the test needs twins");
		for action in actions {
			let resolved = sandbox.apply(&folder, action);
			assert_eq!(resolved, Err(Failure::ChangedSince));
			assert_eq!(sandbox.snapshot(&folder), first);
		}
	}

	#[test]
	fn resolve_test_save_while_staging_is_never_overwritten_by_undo() {
		for script in ["printf 'mine\\n' > 0", "git \"$@\"; status=$?; printf 'mine\\n' > 0; exit $status"] {
			let (sandbox, folder) = Sandbox::merging_with(script);
			let disk = fs::read(folder.join("0")).expect("readable");
			let resolved = sandbox.apply(&folder, sandbox.picked(&folder, &[Pick::There]));
			let (refusal, copy) = resolved.expect_err("a save in between").with_copy();
			assert_eq!(refusal, Failure::SavedMeanwhile(PathBuf::from("0")));
			assert_eq!(copy, disk, "{script}");
			let left = sandbox.snapshot(&folder);
			assert_eq!(Sandbox::read(&folder, "0"), "mine\n");
			let undone = sandbox.apply(&folder, Action::Undo(None));
			assert_eq!(undone, Ok(Done::NothingToUndo), "{script}");
			assert_eq!(sandbox.snapshot(&folder), left, "{script}");
		}
	}

	#[test]
	fn resolve_test_side_that_names_a_program_never_runs_it() {
		let sandbox = Sandbox::new();
		let ran = sandbox.root().join("ran");
		let naming = format!("[filter \"planted\"]\n\tclean = touch '{}'; cat\n", ran.display());
		// the settings of the repository read the file in conflict in
		let folder = sandbox.before(
			&[["include.path", "../0"]],
			"--object-format=sha1",
			&Way::MERGE,
			&[Versions::new("# old\n", "# here\n", &naming)],
		);
		let attributes = "0 -merge filter=planted\n";
		fs::write(folder.join(".git/info/attributes"), attributes).expect("written");
		sandbox.stops(&folder, Way::MERGE.stops);
		fs::write(folder.join("0"), "# mine\n").expect("written");
		let start = sandbox.snapshot(&folder);
		let resolved = sandbox.apply(&folder, sandbox.whole(&folder, "0", Half::There));
		assert!(!ran.exists(), "the program ran");
		let (refusal, copy) = resolved.expect_err("nobody allowed it").with_copy();
		assert!(matches!(refusal, Failure::NamesPrograms(_)), "{refusal:?}");
		assert_eq!(copy, b"# mine\n");
		assert_eq!(Sandbox::read(&folder, "0"), naming);
		assert_eq!(sandbox.snapshot(&folder).index, start.index);
		assert_eq!(sandbox.undoable(&folder), Ok(None));
	}

	#[test]
	fn resolve_test_second_name_of_a_deleted_file_keeps_its_bytes() {
		let (sandbox, folder) = Sandbox::merging_with_a_deleted_file();
		let second = sandbox.root().join("second");
		fs::hard_link(folder.join("0"), &second).expect("a second name");
		let start = sandbox.snapshot(&folder);
		let resolved = sandbox.apply(&folder, sandbox.whole(&folder, "0", Half::There));
		assert_eq!(resolved, Ok(Done::Quietly));
		assert!(!folder.join("0").exists());
		assert_eq!(fs::read(&second).expect("readable"), b"here\n");
		sandbox.undoes(&folder);
		assert_eq!(sandbox.snapshot(&folder), start);
		assert_eq!(fs::read(&second).expect("readable"), b"here\n");
	}

	#[test]
	fn resolve_test_read_only_folder_link_and_hard_link_change_nothing() {
		let sandbox = Sandbox::new();
		let folder = sandbox.merging(Versions::new("old\n", "here\n", "there\n"));
		let file = folder.join("0");
		let refused = |action: Action, why: Option<Failure>| {
			let start = sandbox.snapshot(&folder);
			let refusal = sandbox.apply(&folder, action).expect_err("a refusal");
			assert!(why.is_none_or(|why| why == refusal), "{refusal:?}");
			assert_eq!(sandbox.snapshot(&folder), start);
			assert_eq!(sandbox.undoable(&folder), Ok(None));
		};
		let actions = || [sandbox.picked(&folder, &[Pick::There]), sandbox.whole(&folder, "0", Half::There)];
		let second = sandbox.root().join("second");
		fs::hard_link(&file, &second).expect("a second name");
		for action in actions() {
			refused(action, Some(Failure::HardLinked));
		}
		fs::remove_file(&second).expect("removed");
		for action in actions() {
			fs::set_permissions(&folder, Permissions::from_mode(0o555)).expect("read-only");
			let denied = Failure::FileUnwritable(ErrorKind::PermissionDenied);
			refused(action, Some(denied));
			fs::set_permissions(&folder, Permissions::from_mode(0o755)).expect("writable");
		}
		// the file moved out of the repository, with a link in its place
		let shown = actions();
		fs::rename(&file, &second).expect("moved");
		symlink(&second, &file).expect("a link");
		let outside = fs::read(&second).expect("readable");
		for action in shown {
			refused(action, Some(Failure::ChangedSince));
		}
		assert_eq!(fs::read(&second).expect("readable"), outside);
	}

	#[test]
	fn resolve_test_folder_that_became_a_link_leads_nowhere() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("linked");
		let into = folder.join("sub");
		fs::create_dir(&into).expect("a folder");
		sandbox.commit(&folder, "sub/file", "old\n");
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "topic"]);
		sandbox.commit(&folder, "sub/file", "there\n");
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		sandbox.commit(&folder, "sub/file", "here\n");
		sandbox.stops(&folder, &["merge", "topic"]);
		let lines = Solution::Lines(sandbox.shown_conflicts(&folder, "sub/file"), vec![Pick::There]);
		let actions = [Action::Resolve(Box::new(lines)), sandbox.whole(&folder, "sub/file", Half::There)];
		let outside = sandbox.root().join("outside");
		fs::rename(&into, &outside).expect("moved");
		symlink(&outside, &into).expect("a link");
		let start = (sandbox.snapshot(&folder), fs::read(outside.join("file")));
		for action in actions {
			let resolved = sandbox.apply(&folder, action);
			assert!(resolved.is_err(), "{resolved:?}");
			let now = (sandbox.snapshot(&folder), fs::read(outside.join("file")));
			assert_eq!(now.0, start.0);
			assert_eq!(now.1.ok(), start.1.as_ref().ok().cloned());
		}
	}

	#[test]
	fn resolve_test_full_disk_changes_nothing_and_neither_does_its_undo() {
		// a limit on the size of a file fails a write in the middle, as a full disk does, and it holds for a whole
		// process, so the test runs once more in one of its own
		const FULL: &str = "GOOEY_TEST_WITH_A_FULL_DISK";
		if env::var_os(FULL).is_none() {
			let name = "git::resolving::tests::resolve_test_full_disk_changes_nothing_and_neither_does_its_undo";
			let ran = Command::new("/bin/sh")
				.args(["-c", "trap '' XFSZ; exec \"$0\" --exact \"$1\""])
				.arg(env::current_exe().expect("this program"))
				.arg(name)
				.env(FULL, "1")
				.output()
				.expect("the test starts");
			let said = String::from_utf8_lossy(&ran.stdout);
			assert!(ran.status.success() && said.contains("1 passed"), "{ran:?}");
			return;
		}
		let limit = |size: Option<u64>| {
			let limit = Rlimit { current: size, maximum: None };
			setrlimit(Resource::Fsize, limit).expect("a limit");
		};
		// git itself has room, so that the write of the app is the one that fails
		let sandbox = Sandbox::with_program("ulimit -S -f unlimited\nexec git \"$@\"");
		let long = |side: &str| [side.as_bytes(), &[0; 200_000]].concat();
		let folder = sandbox.merging(Versions::new("\0old", "\0here", long("there")));
		let action = sandbox.whole(&folder, "0", Half::There);
		let start = sandbox.snapshot(&folder);
		limit(Some(100_000));
		let resolved = sandbox.apply(&folder, action);
		limit(None);
		assert!(matches!(resolved, Err(Failure::FileUnwritable(_))), "{resolved:?}");
		assert_eq!(sandbox.snapshot(&folder), start);
		assert_eq!(sandbox.undoable(&folder), Ok(None));
		// and what stood there before is the long one
		fs::write(folder.join("0"), long("mine")).expect("written");
		let start = sandbox.snapshot(&folder);
		let action = sandbox.whole(&folder, "0", Half::Here);
		assert_eq!(sandbox.apply(&folder, action), Ok(Done::Quietly));
		let solved = sandbox.snapshot(&folder);
		limit(Some(100_000));
		let undone = sandbox.apply(&folder, Action::Undo(None));
		limit(None);
		assert!(matches!(undone, Err(Failure::FileUnwritable(_))), "{undone:?}");
		assert_eq!(sandbox.snapshot(&folder), solved);
		sandbox.undoes(&folder);
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn resolve_test_mode_and_sparse_file_stay() {
		let sandbox = Sandbox::new();
		let files = [Versions::new("old\n", "here\n", "there\n"), Versions::new("1\n", "1\n", "1\n")];
		let folder = sandbox.before(&[], "--object-format=sha1", &Way::MERGE, &files);
		sandbox.git(&folder, &["sparse-checkout", "set", "--no-cone", "/1"]);
		assert!(!folder.join("0").exists(), "the test needs it left out");
		sandbox.stops(&folder, Way::MERGE.stops);
		let mode = Permissions::from_mode(0o750);
		fs::set_permissions(folder.join("0"), mode).expect("a mode");
		let start = sandbox.snapshot(&folder);
		let resolved = sandbox.apply(&folder, sandbox.picked(&folder, &[Pick::Both]));
		assert_eq!(resolved, Ok(Done::Quietly));
		let solved = sandbox.snapshot(&folder);
		assert_eq!(solved.files[Path::new("0")], b"here\nthere\n mode 100750", "{solved:?}");
		assert_eq!(sandbox.staged(&folder, "0"), b"here\nthere\n");
		sandbox.undoes(&folder);
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn resolve_test_killed_after_the_write_names_the_old_bytes() {
		let (sandbox, folder) = Sandbox::merging_with(": > ../dead; exec sleep 20");
		let disk = [&b"mine\n"[..], &fs::read(folder.join("0")).expect("read")].concat();
		fs::write(folder.join("0"), &disk).expect("written");
		sandbox.cut_off(&folder, sandbox.picked(&folder, &[Pick::There]));
		assert_eq!(Sandbox::read(&folder, "0"), "mine\nthere\n");
		let undone = sandbox.apply(&folder, Action::Undo(None));
		let (refusal, copy) = undone.expect_err("nobody knows").with_copy();
		assert_eq!(refusal, Failure::UndoInterrupted(String::from("Resolve 0")));
		assert_eq!(copy, disk);
	}

	#[test]
	fn resolve_test_failed_add_can_be_undone() {
		let (sandbox, folder) = Sandbox::merging_with("echo 'no room' >&2; exit 1");
		let start = sandbox.snapshot(&folder);
		let resolved = sandbox.apply(&folder, sandbox.picked(&folder, &[Pick::There]));
		assert!(matches!(resolved, Err(Failure::Refused(_))), "{resolved:?}");
		assert_eq!(Sandbox::read(&folder, "0"), "there\n");
		sandbox.undoes(&folder);
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn undo_test_resolved_file_gets_its_bytes_its_mode_and_three_stages_back() {
		for format in ["--object-format=sha1", "--object-format=sha256"] {
			let sandbox = Sandbox::new();
			let files = [Versions::with_three_conflicts()];
			let folder = sandbox.before(&[], format, &Way::MERGE, &files);
			sandbox.stops(&folder, Way::MERGE.stops);
			let file = folder.join("0");
			let edited = [&b"mine \xff\r\n"[..], &fs::read(&file).expect("readable"), b"no end"];
			fs::write(&file, edited.concat()).expect("written");
			Sandbox::make_executable(&file);
			let start = sandbox.snapshot(&folder);
			// twice in a row, and also once git no longer remembers that there was a conflict
			for forgets in [false, false, true] {
				let picks = [Pick::Here, Pick::There, Pick::Both];
				let wanted = sandbox.shown_conflicts(&folder, "0").with(&picks);
				let resolved = sandbox.apply(&folder, sandbox.picked(&folder, &picks));
				assert_eq!(resolved, Ok(Done::Quietly));
				assert_eq!(fs::read(&file).ok(), wanted);
				assert_eq!(Some(sandbox.staged(&folder, "0")), wanted);
				assert_eq!(sandbox.undoable(&folder), Ok(Some(String::from("Resolve 0"))));
				let remembered = sandbox.text(&folder, &["ls-files", "--resolve-undo"]);
				assert_eq!(remembered.lines().count(), 3, "{remembered}");
				if forgets {
					let forget = ["update-index", "--clear-resolve-undo"];
					sandbox.git(&folder, &forget);
				}
				sandbox.undoes(&folder);
				assert_eq!(sandbox.snapshot(&folder), start, "{format} {forgets}");
			}
			assert_eq!(sandbox.left_behind(), 0);
		}
	}

	#[test]
	fn undo_test_edit_after_resolving_stays_and_the_copy_is_named() {
		let sandbox = Sandbox::new();
		let folder = sandbox.merging(Versions::new("old\n", "here\n", "there\n"));
		let disk = fs::read(folder.join("0")).expect("readable");
		let resolved = sandbox.apply(&folder, sandbox.picked(&folder, &[Pick::There]));
		assert_eq!(resolved, Ok(Done::Quietly));
		fs::write(folder.join("0"), "edited since\n").expect("written");
		let left = sandbox.snapshot(&folder);
		let undone = sandbox.apply(&folder, Action::Undo(None));
		let (refusal, copy) = undone.expect_err("an edit since").with_copy();
		assert_eq!(refusal, Failure::UndoStale(String::from("Resolve 0")));
		assert_eq!(copy, disk);
		assert_eq!(sandbox.snapshot(&folder), left);
	}

	#[test]
	fn undo_test_what_stands_in_the_place_of_a_deleted_file_is_never_overwritten() {
		let (sandbox, folder) = Sandbox::merging_with_a_deleted_file();
		let start = sandbox.snapshot(&folder);
		let resolved = sandbox.apply(&folder, sandbox.whole(&folder, "0", Half::There));
		assert_eq!(resolved, Ok(Done::Quietly));
		fs::write(folder.join("0"), "new\n").expect("written");
		let left = sandbox.snapshot(&folder);
		let undone = sandbox.apply(&folder, Action::Undo(None));
		let in_the_way = Failure::StandsThereAgain(PathBuf::from("0"));
		assert_eq!(undone, Err(in_the_way));
		assert_eq!(sandbox.snapshot(&folder), left);
		// and once it is out of the way, all comes back
		fs::remove_file(folder.join("0")).expect("removed");
		sandbox.undoes(&folder);
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn undo_test_locked_index_or_file_that_cannot_be_written_leaves_the_solution_staged() {
		// what is checked out is picked as well, because no list of what is staged names such a solution
		for pick in [Pick::Here, Pick::There] {
			let sandbox = Sandbox::new();
			let folder = sandbox.merging(Versions::new("old\n", "here\n", "there\n"));
			let start = sandbox.snapshot(&folder);
			let resolved = sandbox.apply(&folder, sandbox.picked(&folder, &[pick]));
			assert_eq!(resolved, Ok(Done::Quietly));
			let solved = sandbox.snapshot(&folder);
			let lock = folder.join(".git/index.lock");
			fs::write(&lock, "").expect("a lock");
			let undone = sandbox.apply(&folder, Action::Undo(None));
			assert!(undone.is_err(), "{undone:?}");
			assert!(lock.exists(), "the lock is not ours to delete");
			fs::remove_file(&lock).expect("removed");
			assert_eq!(sandbox.snapshot(&folder), solved, "{pick:?}");
			fs::set_permissions(&folder, Permissions::from_mode(0o555)).expect("read-only");
			let undone = sandbox.apply(&folder, Action::Undo(None));
			fs::set_permissions(&folder, Permissions::from_mode(0o755)).expect("writable");
			let denied = Failure::FileUnwritable(ErrorKind::PermissionDenied);
			assert_eq!(undone, Err(denied), "{pick:?}");
			assert_eq!(sandbox.snapshot(&folder), solved, "{pick:?}");
			sandbox.undoes(&folder);
			assert_eq!(sandbox.snapshot(&folder), start, "{pick:?}");
		}
	}

	#[test]
	fn undo_test_file_that_cannot_be_written_leaves_all_staged_that_came_along() {
		// a terminal stages another file while the solution is staged, and the entry takes that for its own
		let (sandbox, folder) = Sandbox::merging_with("git add other");
		fs::write(folder.join("other"), "mine\n").expect("written");
		let start = sandbox.snapshot(&folder);
		let resolved = sandbox.apply(&folder, sandbox.picked(&folder, &[Pick::There]));
		assert_eq!(resolved, Ok(Done::Quietly));
		let solved = sandbox.snapshot(&folder);
		assert_eq!(sandbox.staged(&folder, "other"), b"mine\n");
		fs::set_permissions(&folder, Permissions::from_mode(0o555)).expect("read-only");
		let undone = sandbox.apply(&folder, Action::Undo(None));
		fs::set_permissions(&folder, Permissions::from_mode(0o755)).expect("writable");
		let denied = Failure::FileUnwritable(ErrorKind::PermissionDenied);
		assert_eq!(undone, Err(denied));
		assert_eq!(sandbox.snapshot(&folder), solved);
		sandbox.undoes(&folder);
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn undo_test_many_files_that_came_along_are_asked_about_together() {
		// after a git add of everything, one command for each of them would hold the undo up for minutes
		let sandbox = Sandbox::with_program(
			"case \"$*\" in 'add --sparse'*) git add others;; 'ls-files --stage'*) echo >> ../looks;; esac\nexec git \"$@\"",
		);
		let folder = sandbox.merging(Versions::new("old\n", "here\n", "there\n"));
		let others = folder.join("others");
		fs::create_dir(&others).expect("a new folder");
		for number in 0..Repository::PATHS_AT_ONCE {
			fs::write(others.join(number.to_string()), "mine\n").expect("written");
		}
		let start = sandbox.snapshot(&folder);
		let resolved = sandbox.apply(&folder, sandbox.picked(&folder, &[Pick::Here]));
		assert_eq!(resolved, Ok(Done::Quietly));
		let solved = sandbox.snapshot(&folder);
		let looks = sandbox.root().join("looks");
		fs::write(&looks, "").expect("written");
		fs::set_permissions(&folder, Permissions::from_mode(0o555)).expect("read-only");
		let undone = sandbox.apply(&folder, Action::Undo(None));
		fs::set_permissions(&folder, Permissions::from_mode(0o755)).expect("writable");
		let denied = Failure::FileUnwritable(ErrorKind::PermissionDenied);
		assert_eq!(undone, Err(denied));
		// the file in conflict is one more than fits into one command
		assert_eq!(fs::read_to_string(&looks).expect("readable"), "\n\n");
		assert_eq!(sandbox.snapshot(&folder), solved);
		sandbox.undoes(&folder);
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn undo_test_cut_off_between_the_index_and_the_file_goes_on_the_next_time() {
		for pick in [Pick::Here, Pick::There] {
			let sandbox = Sandbox::with_program(
				"case \"$*\" in 'update-index -z --index-info'*) if [ -e ../undoing ]; then rm ../undoing; git \"$@\"; : > ../dead; exec sleep 20; fi;; esac\nexec git \"$@\"",
			);
			let folder = sandbox.merging(Versions::new("old\n", "here\n", "there\n"));
			let start = sandbox.snapshot(&folder);
			let resolved = sandbox.apply(&folder, sandbox.picked(&folder, &[pick]));
			assert_eq!(resolved, Ok(Done::Quietly));
			fs::write(sandbox.root().join("undoing"), "").expect("written");
			sandbox.cut_off(&folder, Action::Undo(None));
			let between = sandbox.snapshot(&folder);
			assert_eq!(between.index, start.index);
			assert_ne!(between.files, start.files);
			sandbox.undoes(&folder);
			assert_eq!(sandbox.snapshot(&folder), start, "{pick:?}");
		}
	}

	#[test]
	fn undo_test_after_abort_commit_and_continue_is_not_offered() {
		for (stops, ends) in [
			(Way::MERGE.stops, &["merge", "--abort"][..]),
			(Way::MERGE.stops, &["commit", "--quiet", "--no-edit"]),
			(&["rebase", "main", "topic"], &["rebase", "--continue"]),
			(&["rebase", "main", "topic"], &["rebase", "--skip"]),
		] {
			let sandbox = Sandbox::new();
			let files = [Versions::new("old\n", "here\n", "there\n")];
			let folder = sandbox.before(&[], "--object-format=sha1", &Way::MERGE, &files);
			sandbox.git(&folder, &["config", "core.editor", "true"]);
			sandbox.stops(&folder, stops);
			let resolved = sandbox.apply(&folder, sandbox.picked(&folder, &[Pick::Both]));
			assert_eq!(resolved, Ok(Done::Quietly));
			sandbox.git(&folder, ends);
			let left = sandbox.snapshot(&folder);
			let undone = sandbox.apply(&folder, Action::Undo(None));
			let refusal = undone.expect_err("it is over");
			let stale = Failure::UndoStale(String::from("Resolve 0"));
			assert_eq!(*refusal.cause(), stale, "{ends:?}");
			assert_eq!(sandbox.snapshot(&folder), left, "{ends:?}");
			assert_eq!(sandbox.undoable(&folder), Ok(None), "{ends:?}");
		}
	}

	#[test]
	fn resolve_test_whole_side_of_every_kind_is_as_git_checks_it_out_and_undo_brings_all_back() {
		let sandbox = Sandbox::new();
		sandbox
			.with_my_config("[filter \"upper\"]\n\tsmudge = tr a-z A-Z\n\tclean = tr A-Z a-z\n[core]\n\tautocrlf = false\n");
		let folder = sandbox.repository("every kind");
		fs::create_dir(folder.join("deep")).expect("a folder");
		let attributes = "dos text eol=crlf\nupper filter=upper\n";
		fs::write(folder.join(".gitattributes"), attributes).expect("written");
		fs::write(folder.join("moved"), "one\ntwo\nthree\nfour\n").expect("written");
		let long = |side: &str| "\n".repeat(FileDiff::LINE_LIMIT) + side + "\n";
		let modules = [
			"160000,1111111111111111111111111111111111111111,module",
			"160000,2222222222222222222222222222222222222222,module",
			"160000,3333333333333333333333333333333333333333,module",
		];
		let write = |side: &str, module: &'static str| {
			for name in ["gone here", "deep/gone there", "tool", "dos", "upper", "edited"] {
				fs::write(folder.join(name), format!("{side}\n")).expect("written");
			}
			fs::write(folder.join("binary"), format!("a\0{side}\n")).expect("written");
			fs::write(folder.join("long"), long(side)).expect("written");
			fs::remove_file(folder.join("link")).ok();
			symlink(side, folder.join("link")).expect("a link");
			match side {
				"here" => fs::remove_file(folder.join("gone here")).expect("removed"),
				"there" => {
					fs::remove_file(folder.join("deep/gone there")).expect("removed");
					Sandbox::make_executable(&folder.join("tool"));
				}
				_ => {}
			}
			if side != "old" {
				let name = format!("moved {side}");
				fs::rename(folder.join("moved"), folder.join(name)).expect("moved");
			}
			sandbox.git(&folder, &["add", "--all"]);
			sandbox.git(&folder, &["update-index", "--add", "--cacheinfo", module]);
			sandbox.git(&folder, &["commit", "--quiet", "--message=commit"]);
		};
		write("old", modules[0]);
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "topic"]);
		write("there", modules[1]);
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		write("here", modules[2]);
		sandbox.stops(&folder, &["merge", "topic"]);
		// what i typed goes with the file, and has to come back with it
		for name in ["edited", "binary", "gone here"] {
			let file = folder.join(name);
			let typed = [&fs::read(&file).expect("readable")[..], b"mine\xff"].concat();
			fs::write(&file, typed).expect("written");
		}
		assert_eq!(sandbox.sides(&folder, "module"), None);
		let plain = |content: &str| Some(format!("{content} mode 100644"));
		let moved = "one\ntwo\nthree\nfour\n";
		let start = sandbox.snapshot(&folder);
		let listed = smol::block_on(sandbox.open(&folder).status()).expect("a status");
		for (name, here, there) in [
			("gone here", None, plain("there\n")),
			("deep/gone there", plain("here\n"), None),
			("link", Some(String::from("here")), Some(String::from("there"))),
			("binary", plain("a\0here\n"), plain("a\0there\n")),
			("long", plain(&long("here")), plain(&long("there"))),
			("tool", plain("here\n"), Some(String::from("there\n mode 100755"))),
			("dos", plain("here\r\n"), plain("there\r\n")),
			("upper", plain("HERE\n"), plain("THERE\n")),
			("edited", plain("here\n"), plain("there\n")),
			("moved", None, None),
			("moved here", plain(moved), None),
			("moved there", None, plain(moved)),
		] {
			// the entries of the index tell which side has the file in the same words as git
			let kind = sandbox.sides(&folder, name).expect("two sides").conflict();
			let mut listed = listed.files.iter();
			let listed = listed.find(|file| file.path == Path::new(name));
			let state = listed.map(|file| &file.state);
			assert_eq!(state, Some(&FileState::Conflicted(kind)), "{name}");
			for (half, stage, wanted) in [(Half::Here, 2, here), (Half::There, 3, there)] {
				let said = format!("{name} {half:?}");
				let resolved = sandbox.apply(&folder, sandbox.whole(&folder, name, half));
				assert_eq!(resolved, Ok(Done::Quietly), "{said}");
				let solved = sandbox.snapshot(&folder);
				let mut files = start.files.clone();
				files.remove(Path::new(name));
				files.extend(wanted.map(|file| (PathBuf::from(name), file.into_bytes())));
				assert_eq!(solved.files, files, "{said}");
				let of_the_side = format!(" {stage}\t{name}");
				let index = start.index.split('\0').filter_map(|entry| {
					match (entry.strip_suffix(&of_the_side), entry.split_once('\t')) {
						(Some(taken), _) => Some(format!("{taken} 0\t{name}")),
						(None, Some((_, other))) if other == name => None,
						_ => Some(String::from(entry)),
					}
				});
				let index = index.collect::<Vec<_>>();
				assert_eq!(solved.index.split('\0').collect::<Vec<_>>(), index, "{said}");
				sandbox.undoes(&folder);
				assert_eq!(sandbox.snapshot(&folder), start, "{said}");
			}
		}
		assert_eq!(sandbox.left_behind(), 0);
		assert!(!Sandbox::names_in(&folder).contains(&".gooey-unfinished".into()));
	}

	#[test]
	fn resolve_test_link_and_file_give_way_to_each_other_and_come_back() {
		let sandbox = Sandbox::new();
		let folder = sandbox.merging(Versions::new("\0old", "\0here", "\0there"));
		let file = folder.join("0");
		// somebody put a link where git left the file
		fs::remove_file(&file).expect("removed");
		let mine = sandbox.root().join("mine");
		fs::write(&mine, "mine\n").expect("written");
		symlink(&mine, &file).expect("a link");
		let start = sandbox.snapshot(&folder);
		let resolved = sandbox.apply(&folder, sandbox.whole(&folder, "0", Half::There));
		assert_eq!(resolved, Ok(Done::Quietly));
		assert_eq!(fs::read(&file).expect("readable"), b"\0there");
		assert!(!file.is_symlink());
		sandbox.undoes(&folder);
		assert_eq!(sandbox.snapshot(&folder), start);
		assert_eq!(fs::read(&mine).expect("readable"), b"mine\n");
	}

	#[test]
	fn resolve_test_folder_or_pipe_in_the_place_of_the_file_is_never_offered() {
		let sandbox = Sandbox::new();
		let folder = sandbox.merging(Versions::new("\0old", "\0here", "\0there"));
		let file = folder.join("0");
		let shown = sandbox.whole(&folder, "0", Half::There);
		fs::remove_file(&file).expect("removed");
		fs::create_dir(&file).expect("a folder");
		fs::write(file.join("mine"), "mine\n").expect("written");
		assert_eq!(sandbox.sides(&folder, "0"), None);
		let start = sandbox.snapshot(&folder);
		assert!(sandbox.apply(&folder, shown).is_err());
		assert_eq!(sandbox.snapshot(&folder), start);
		fs::remove_dir_all(&file).expect("removed");
		let made = Command::new("mkfifo").arg(&file).status();
		assert!(made.expect("mkfifo starts").success());
		assert_eq!(sandbox.sides(&folder, "0"), None);
	}

	#[test]
	fn undo_test_solution_that_i_staged_myself_after_a_failed_add_never_gets_the_old_bytes() {
		for pick in [Pick::Here, Pick::There] {
			let (sandbox, folder) = Sandbox::merging_with("if [ -e ../full ]; then echo 'no room' >&2; exit 1; fi");
			fs::write(sandbox.root().join("full"), "").expect("written");
			let resolved = sandbox.apply(&folder, sandbox.picked(&folder, &[pick]));
			assert!(matches!(resolved, Err(Failure::Refused(_))), "{resolved:?}");
			sandbox.git(&folder, &["add", "0"]);
			let left = sandbox.snapshot(&folder);
			let undone = sandbox.apply(&folder, Action::Undo(None));
			assert!(undone.is_err(), "{pick:?}: {undone:?}");
			assert_eq!(sandbox.snapshot(&folder), left, "{pick:?}");
		}
	}

	#[test]
	fn undo_test_abort_after_a_failed_add_never_gets_the_conflict_back() {
		for (stops, ends) in [
			(Way::MERGE.stops, &["merge", "--abort"][..]),
			(&["rebase", "main", "topic"], &["rebase", "--abort"]),
			(&["rebase", "main", "topic"], &["rebase", "--skip"]),
			(&["cherry-pick", "topic"], &["cherry-pick", "--abort"]),
			(&["merge", "--squash", "topic"], &["reset", "--quiet", "--hard"]),
			// these leave the index and the file as they are, so only where git stopped says that it is over
			(Way::MERGE.stops, &["merge", "--quit"]),
			(&["rebase", "main", "topic"], &["rebase", "--quit"]),
			(&["cherry-pick", "topic"], &["cherry-pick", "--quit"]),
		] {
			let (sandbox, folder) = Sandbox::merging_with("echo 'no room' >&2; exit 1");
			sandbox.git(&folder, &["merge", "--abort"]);
			sandbox.stops(&folder, stops);
			let resolved = sandbox.apply(&folder, sandbox.picked(&folder, &[Pick::Here]));
			assert!(matches!(resolved, Err(Failure::Refused(_))), "{resolved:?}");
			sandbox.git(&folder, ends);
			let left = sandbox.snapshot(&folder);
			let undone = sandbox.apply(&folder, Action::Undo(None));
			assert_eq!(sandbox.snapshot(&folder), left, "{ends:?}: {undone:?}");
		}
	}

	#[test]
	fn undo_test_continue_that_left_an_empty_step_out_never_gets_the_conflict_back() {
		for whole in [false, true] {
			let sandbox = Sandbox::new();
			let files = [Versions::new("old\n", "here\n", "there\n")];
			let folder = sandbox.before(&[], "--object-format=sha1", &Way::MERGE, &files);
			sandbox.git(&folder, &["config", "core.editor", "true"]);
			sandbox.stops(&folder, &["rebase", "main", "topic"]);
			let action = match whole {
				true => sandbox.whole(&folder, "0", Half::Here),
				false => sandbox.picked(&folder, &[Pick::Here]),
			};
			assert_eq!(sandbox.apply(&folder, action), Ok(Done::Quietly));
			sandbox.git(&folder, &["rebase", "--continue"]);
			assert!(!folder.join(".git/rebase-merge").exists(), "the test needs it over");
			let left = sandbox.snapshot(&folder);
			let undone = sandbox.apply(&folder, Action::Undo(None));
			assert_eq!(sandbox.snapshot(&folder), left, "{undone:?}");
		}
	}

	#[test]
	fn undo_test_other_merge_after_an_abort_never_gets_the_conflict_of_the_first() {
		let sandbox = Sandbox::new();
		let files = [Versions::new("old\n", "here\n", "there\n")];
		let folder = sandbox.before(&[], "--object-format=sha1", &Way::MERGE, &files);
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "other"]);
		sandbox.commit(&folder, "0", "there\n");
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		sandbox.stops(&folder, Way::MERGE.stops);
		let resolved = sandbox.apply(&folder, sandbox.picked(&folder, &[Pick::There]));
		assert_eq!(resolved, Ok(Done::Quietly));
		sandbox.git(&folder, &["merge", "--abort"]);
		sandbox.git(&folder, &["merge", "--no-commit", "--no-ff", "other"]);
		let left = sandbox.snapshot(&folder);
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(sandbox.snapshot(&folder), left, "{undone:?}");
	}

	#[test]
	fn undo_test_save_after_a_write_that_failed_stays() {
		// the first list of what is staged comes before the file is touched, and the second one once the write failed
		let sandbox = Sandbox::with_program(
			"case \"$*\" in *diff-index*) if [ -e ../listed ]; then printf 'mine\\n' > 0; fi; if [ -e ../armed ]; then : > ../listed; fi;; esac\nexec git \"$@\"",
		);
		let folder = sandbox.merging(Versions::new("old\n", "here\n", "there\n"));
		let action = sandbox.picked(&folder, &[Pick::There]);
		fs::write(sandbox.root().join("armed"), "").expect("written");
		// the folder takes no new file, and the file in it can still be written
		fs::set_permissions(&folder, Permissions::from_mode(0o555)).expect("read-only");
		let resolved = sandbox.apply(&folder, action);
		fs::set_permissions(&folder, Permissions::from_mode(0o755)).expect("writable");
		let denied = Failure::FileUnwritable(ErrorKind::PermissionDenied);
		assert_eq!(resolved, Err(denied));
		assert_eq!(Sandbox::read(&folder, "0"), "mine\n", "the test needs a save");
		for file in ["armed", "listed"] {
			fs::remove_file(sandbox.root().join(file)).expect("removed");
		}
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(Sandbox::read(&folder, "0"), "mine\n", "{undone:?}");
	}

	#[test]
	fn resolve_test_disk_that_keeps_no_modes_still_has_an_undo() {
		let sandbox = Sandbox::new();
		let (image, disk) = (sandbox.root().join("disk.dmg"), sandbox.root().join("disk"));
		fs::create_dir(&disk).expect("made");
		let hdiutil = |options: &[&str], file: &Path| {
			let ran = Command::new("hdiutil").args(options).arg(file).output();
			let ran = ran.expect("hdiutil starts");
			assert!(ran.status.success(), "{ran:?}");
		};
		hdiutil(&["create", "-quiet", "-size", "8m", "-fs", "ExFAT"], &image);
		let at = disk.to_str().expect("a name");
		hdiutil(&["attach", "-quiet", "-nobrowse", "-mountpoint", at], &image);
		// the disk goes again whatever becomes of the rest
		let done = panic::catch_unwind(|| {
			let folder = sandbox.committed("disk/there", &[("0", b"old\n")]);
			sandbox.git(&folder, &["checkout", "--quiet", "-b", "topic"]);
			sandbox.commit(&folder, "0", "there\n");
			sandbox.git(&folder, &["checkout", "--quiet", "main"]);
			sandbox.commit(&folder, "0", "here\n");
			sandbox.stops(&folder, &["merge", "topic"]);
			let start = fs::read(folder.join("0")).expect("readable");
			let resolved = sandbox.apply(&folder, sandbox.whole(&folder, "0", Half::There));
			let undone = sandbox.apply(&folder, Action::Undo(None));
			let is_back = fs::read(folder.join("0")).expect("readable") == start;
			(resolved, undone, is_back)
		});
		hdiutil(&["detach", "-quiet", "-force"], &disk);
		let (resolved, undone, is_back) = done.expect("no panic");
		assert_eq!(resolved, Ok(Done::Quietly));
		assert_eq!(undone, Ok(Done::Undone(String::from("Resolve 0"))));
		assert!(is_back);
	}

	#[test]
	fn resolve_test_same_bytes_and_versions_in_a_later_patch_are_another_file() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("patches", &[("0", b"old\n")]);
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "topic"]);
		for content in ["there\n", "old\n", "there\n"] {
			sandbox.commit(&folder, "0", content);
		}
		sandbox.git(&folder, &["format-patch", "--quiet", "-3", "--output-directory=../patches"]);
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		sandbox.commit(&folder, "0", "here\n");
		sandbox.stops(
			&folder,
			&["am", "--3way", "../patches/0001-commit.patch", "../patches/0002-commit.patch", "../patches/0003-commit.patch"],
		);
		let first = sandbox.snapshot(&folder);
		let actions = [sandbox.picked(&folder, &[Pick::There]), sandbox.whole(&folder, "0", Half::There)];
		sandbox.stops(&folder, &["am", "--skip"]);
		sandbox.stops(&folder, &["am", "--skip"]);
		assert_eq!(sandbox.snapshot(&folder), first, "the test needs twins");
		for action in actions {
			let resolved = sandbox.apply(&folder, action);
			assert_eq!(resolved, Err(Failure::ChangedSince));
			assert_eq!(sandbox.snapshot(&folder), first);
		}
	}

	#[test]
	fn resolve_test_killed_after_a_link_of_mine_went_says_where_it_led() {
		let (sandbox, folder) = Sandbox::merging_with(": > ../dead; exec sleep 20");
		fs::remove_file(folder.join("0")).expect("removed");
		symlink("where/i/put/it", folder.join("0")).expect("a link");
		sandbox.cut_off(&folder, sandbox.whole(&folder, "0", Half::There));
		assert_eq!(Sandbox::read(&folder, "0"), "there\n");
		let undone = sandbox.apply(&folder, Action::Undo(None));
		let refusal = undone.expect_err("nobody knows").to_string();
		assert!(refusal.contains("where/i/put/it"), "{refusal}");
	}

	impl Sandbox {
		/// writes a file and commits it with words of its own
		fn commits(&self, folder: &Path, file: &str, content: &str, subject: &str) {
			fs::write(folder.join(file), content).expect("written");
			self.git(folder, &["add", "--all"]);
			let commit = Invocation::git(Effect::Writes, folder, &["commit", "--quiet"]);
			let commit = commit.option("--message", subject);
			assert!(self.run(commit).succeeded(), "{subject}");
		}

		/// a branch named topic and main, which is checked out, with a commit for each content of the file, and one
		/// more on both that has nothing to do with it
		fn parted(&self, base: &str, main: &[&str], topic: &[&str]) -> PathBuf {
			let folder = self.repository("parted");
			self.commits(&folder, "file", base, "base");
			self.git(&folder, &["checkout", "--quiet", "-b", "topic"]);
			for (branch, contents) in [("topic", topic), ("main", main)] {
				for (content, number) in contents.iter().zip(1..) {
					self.commits(&folder, "file", content, &format!("{branch} {number}"));
				}
				self.commits(&folder, branch, "1\n", &format!("tip of {branch}"));
				self.git(&folder, &["checkout", "--quiet", "main"]);
			}
			folder
		}

		fn credits(&self, folder: &Path, path: &str) -> Credits {
			let shown = self.shown_conflicts(folder, path);
			smol::block_on(self.open(folder).credits(&shown)).expect("readable")
		}

		/// each side of each conflict in a word or by the subject of its commit
		fn credited(&self, folder: &Path) -> Vec<[String; 2]> {
			let places = self.credits(folder, "file").places.into_iter();
			let places = places.map(|sides| {
				sides.map(|side| match side {
					None => String::from("-"),
					Some(Credit::Commit { commit, is_replayed }) => {
						let replayed = if is_replayed { "replayed " } else { "" };
						format!("{replayed}{}", commit.summary.display())
					}
					Some(credit) => format!("{credit:?}"),
				})
			});
			places.collect()
		}
	}

	/// lines that both sides added, so that git makes two conflicts of what is around them
	const BETWEEN: &str = "k\nk\nk\nk\n";

	#[test]
	fn credits_test_commit_of_these_lines_and_not_the_tip() {
		let sandbox = Sandbox::new();
		let text = |x: &str, y: &str| format!("top\n{x}\n1\n2\n3\n4\n5\n{y}\nend\n");
		let folder =
			sandbox.parted(&text("x", "y"), &[&text("x1", "y"), &text("x1", "y1")], &[&text("x", "y2"), &text("x2", "y2")]);
		let expected = [["main 1", "topic 2"], ["main 2", "topic 1"]];
		for command in [&["merge", "topic"][..], &["merge", "--squash", "topic"]] {
			sandbox.stops(&folder, command);
			assert_eq!(sandbox.credited(&folder), expected, "{command:?}");
			// a solved one is no place anymore, and an edit above moves nothing
			let disk = fs::read_to_string(folder.join("file")).expect("readable");
			let start = disk.find("<<<<<<<").expect("a conflict");
			let end = disk.find(">>>>>>> ").expect("its end");
			let end = end + disk[end..].find('\n').expect("a line") + 1;
			let solved = format!("mine\nmine\n{}both\n{}", &disk[..start], &disk[end..]);
			fs::write(folder.join("file"), solved).expect("written");
			assert_eq!(sandbox.credited(&folder), expected[1..], "{command:?}");
			sandbox.git(&folder, &["reset", "--quiet", "--merge"]);
		}
		sandbox.stops(&folder, &["merge", "topic"]);
		let credits = sandbox.credits(&folder, "file");
		let Some(Credit::Commit { commit, .. }) = &credits.places[0][1] else {
			panic!("{credits:?}");
		};
		assert_eq!(commit.hash, sandbox.text(&folder, &["rev-parse", "topic~1"]));
		assert!(commit.author.when.is_some());
		assert_eq!(credits.holder, None);
		assert_eq!(sandbox.left_behind(), 0);
	}

	#[test]
	fn credits_test_deleted_line_is_not_called_unchanged() {
		// the first conflict of a merge in which main took lines out, or left all of them alone
		// where topic moved n1 and n2 past the line x, git has the old x and no newer line beside the conflict
		for (base, main, topic, expected) in [
			("a\nx\nm\nn1\nn2\nq\n", "a\nx\nKq1\n", "n1\nn2\na2\nx\nKq2\n", "Unchanged"),
			("top\na\nb\nx\nm\nn1\nn2\nq\n", "top\na\nb\nx\nKq1\n", "top\nn1\nn2\na2\nb2\nx\nKq2\n", "Unchanged"),
			("z\na\nq\n", "a\nKq1\n", "z2\na2\nKq2\n", "Deleted"),
			("top\nz\na\nq\n", "top\na\nKq1\n", "top\nz2\na2\nKq2\n", "Deleted"),
			("a\nz\nb\nq\n", "a\nb\nKq1\n", "a2\nz2\nb2\nKq2\n", "Deleted"),
			// at the end of the file, with and without a newline there
			("q\nn1\nn2\nm\nx\na\n", "q1\nKx\na\n", "q2\nKx\na2\nn1\nn2\n", "Unchanged"),
			("q\nn1\nn2\nm\nx\na", "q1\nKx\na", "q2\nKx\na2\nn1\nn2\n", "Unchanged"),
			("q\nn1\nn2\nm\nx\na\nz\n", "q1\nKx\na\n", "q2\nKx\na2\nz2\nn1\nn2\n", "Deleted"),
		] {
			let sandbox = Sandbox::new();
			let [main, topic] = [main, topic].map(|text| text.replace('K', BETWEEN));
			let folder = sandbox.parted(base, &[&main], &[&topic]);
			sandbox.stops(&folder, &["merge", "topic"]);
			let credited = sandbox.credited(&folder);
			assert_eq!(credited.len(), 2, "{main:?}");
			let place = usize::from(base.starts_with('q'));
			assert_eq!(credited[place], [expected, "topic 1"], "{main:?}");
			// and the same with the sides the other way around
			sandbox.git(&folder, &["merge", "--abort"]);
			sandbox.git(&folder, &["checkout", "--quiet", "topic"]);
			sandbox.stops(&folder, &["merge", "main"]);
			assert_eq!(sandbox.credited(&folder)[place], ["topic 1", expected], "{main:?}");
		}
	}

	#[test]
	fn credits_test_earlier_step_of_a_rebase_is_marked() {
		let sandbox = Sandbox::new();
		let text = |x: &str, y: &str| format!("top\n{x}\n1\n2\n3\n4\n5\n{y}\nend\n");
		let folder = sandbox.parted(&text("x", "y"), &[&text("x1", "y1")], &[&text("x2", "y"), &text("x3", "y3")]);
		sandbox.git(&folder, &["checkout", "--quiet", "topic"]);
		for command in [&["rebase", "main"][..], &["rebase", "--apply", "main"]] {
			sandbox.stops(&folder, command);
			assert_eq!(sandbox.credited(&folder), [["main 1", "-"]], "{command:?}");
			// solved with lines of the commit, so that the next one runs into them
			fs::write(folder.join("file"), text("x1 and x2", "y1")).expect("written");
			sandbox.git(&folder, &["add", "file"]);
			sandbox.stops(&folder, &["-c", "core.editor=true", "rebase", "--continue"]);
			assert_eq!(sandbox.credited(&folder), [["replayed topic 1", "-"], ["main 1", "-"]], "{command:?}");
			sandbox.git(&folder, &["rebase", "--abort"]);
		}
	}

	#[test]
	fn credits_test_merge_step_of_a_rebase_credits_both_sides() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_a_merge_to_make_again("again");
		let Credits { places, holder } = sandbox.credits(&folder, "file");
		assert_eq!(holder, None);
		let hashes = places[0].clone().map(|side| match side {
			Some(Credit::Commit { commit, .. }) => commit.hash,
			credit => panic!("{credit:?}"),
		});
		for (hash, side) in hashes.iter().zip(["2", "3"]) {
			let show = |name: String| {
				let show = Invocation::git(Effect::Reads, &folder, &["cat-file", "blob"]);
				sandbox.run(show.operand(name).expect("a name")).output
			};
			assert_eq!(show(format!("{hash}:file")), show(format!(":{side}:file")));
		}
	}

	#[test]
	fn credits_test_staged_lines_name_no_commit() {
		let sandbox = Sandbox::new();
		let folder = sandbox.parted("a\n", &["main\n"], &["topic\n"]);
		fs::write(folder.join("file"), "staged\n").expect("written");
		sandbox.git(&folder, &["add", "file"]);
		sandbox.stops(&folder, &["cherry-pick", "--no-commit", "topic~1"]);
		assert_eq!(sandbox.credited(&folder), [["Uncommitted", "-"]]);
		// and without anything staged it is the commit
		sandbox.git(&folder, &["reset", "--quiet", "--merge"]);
		sandbox.stops(&folder, &["cherry-pick", "--no-commit", "topic~1"]);
		assert_eq!(sandbox.credited(&folder), [["main 1", "-"]]);
	}

	#[test]
	fn credits_test_many_conflicts_take_no_more_commands_than_two() {
		let commands = [2, 40].map(|count| {
			let sandbox = Sandbox::new();
			let text = |side: &str| {
				let conflicts = (0..count).map(|place| format!("{side} {place}\n1\n2\n3\n4\n5\n"));
				conflicts.collect::<String>()
			};
			let folder = sandbox.parted(&text("a"), &[&text("main")], &[&text("topic")]);
			fs::write(folder.join("file"), text("staged")).expect("written");
			sandbox.git(&folder, &["add", "file"]);
			sandbox.stops(&folder, &["cherry-pick", "--no-commit", "topic~1"]);
			let shown = sandbox.shown_conflicts(&folder, "file");
			let repository = sandbox.open(&folder);
			let before = sandbox.entries().len();
			let credits = smol::block_on(repository.credits(&shown)).expect("readable");
			let commands = sandbox.entries().len() - before;
			assert_eq!(credits.places, vec![[Some(Credit::Uncommitted), None]; count]);
			commands
		});
		assert_eq!(commands[0], commands[1]);
	}

	#[test]
	fn credits_test_renamed_file_says_nothing_wrong() {
		// so much came in under the new name that git no longer finds the old file behind the lines of main
		for (more, expected) in [(0, Some("main 1")), (8, None)] {
			let sandbox = Sandbox::new();
			let long = |line: &str| format!("1\n2\n3\n4\n5\n6\n{line}\n7\n8\n9\n");
			let topic = (0..more).map(|line| format!("new {line}\n"));
			let topic = long("topic") + &topic.collect::<String>();
			let folder = sandbox.parted(&long("a"), &[&long("main")], &[&topic]);
			sandbox.git(&folder, &["checkout", "--quiet", "topic"]);
			sandbox.git(&folder, &["mv", "file", "moved"]);
			sandbox.git(&folder, &["commit", "--quiet", "--message=renamed"]);
			sandbox.git(&folder, &["checkout", "--quiet", "main"]);
			sandbox.stops(&folder, &["merge", "--strategy-option=find-renames=20%", "topic"]);
			let Credits { places, .. } = sandbox.credits(&folder, "moved");
			let subjects = places[0].each_ref().map(|side| match side {
				Some(Credit::Commit { commit, .. }) => commit.summary.to_str(),
				None => None,
				credit => panic!("{credit:?}"),
			});
			assert_eq!(subjects, [expected, Some("topic 1")], "{more}");
		}
	}

	#[test]
	fn credits_test_pick_held_by_two_branches_names_none() {
		let sandbox = Sandbox::new();
		let folder = sandbox.parted("a\n", &["main\n"], &["topic\n"]);
		sandbox.stops(&folder, &["cherry-pick", "topic~1"]);
		let holder = || {
			let holder = sandbox.credits(&folder, "file").holder;
			holder.map(|holder| holder.to_string_lossy().into_owned())
		};
		assert_eq!(holder().as_deref(), Some("topic"));
		let at = |name: &'static str| {
			sandbox.git(&folder, &["update-ref", name, "topic"]);
		};
		// the same branch on a remote, and the default of that remote
		at("refs/remotes/origin/topic");
		let default = "refs/remotes/origin/HEAD";
		sandbox.git(&folder, &["symbolic-ref", default, "refs/remotes/origin/topic"]);
		assert_eq!(holder().as_deref(), Some("topic"));
		at("refs/heads/release");
		assert_eq!(holder(), None);
		sandbox.git(&folder, &["update-ref", "-d", "refs/heads/release"]);
		at("refs/remotes/origin/fix/topic");
		assert_eq!(holder(), None);
		sandbox.git(&folder, &["update-ref", "-d", "refs/remotes/origin/fix/topic"]);
		sandbox.git(&folder, &["update-ref", "refs/remotes/origin/topic", "topic"]);
		sandbox.git(&folder, &["branch", "--quiet", "-D", "topic"]);
		assert_eq!(holder().as_deref(), Some("origin/topic"));
		let twin = ["update-ref", "refs/remotes/more/topic", "origin/topic"];
		sandbox.git(&folder, &twin);
		assert_eq!(holder(), None);
		// a commit that no branch holds
		for name in ["refs/remotes/origin/topic", "refs/remotes/more/topic"] {
			sandbox.git(&folder, &["update-ref", "-d", name]);
		}
		assert_eq!(holder(), None);
	}

	#[test]
	fn credits_test_side_that_is_one_commit_or_a_stash_is_left_to_its_name() {
		let sandbox = Sandbox::new();
		let folder = sandbox.parted("a\nb\n", &["x\nb\n", "y\nb\n"], &["topic\nb\n"]);
		// what turned a into x can't be taken back from y
		sandbox.stops(&folder, &["revert", "--no-edit", "main~2"]);
		assert_eq!(sandbox.credited(&folder), [["main 2", "-"]]);
		sandbox.git(&folder, &["revert", "--abort"]);
		fs::write(folder.join("file"), "put aside\nb\n").expect("written");
		sandbox.git(&folder, &["stash", "push", "--quiet"]);
		sandbox.commits(&folder, "file", "z\nb\n", "main 3");
		sandbox.stops(&folder, &["stash", "apply"]);
		assert_eq!(sandbox.credited(&folder), [["main 3", "-"]]);
		sandbox.git(&folder, &["reset", "--quiet", "--merge"]);
		let patch = ["format-patch", "--quiet", "-1", "--output=../patch", "topic~1"];
		sandbox.git(&folder, &patch);
		sandbox.stops(&folder, &["am", "--3way", "../patch"]);
		assert_eq!(sandbox.credited(&folder), [["-", "-"]]);
	}

	#[test]
	fn credits_test_names_that_are_easy_to_misread() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("names");
		let names = ["-L1,1", ":(top)x", "caf\u{e9}", "a\nb", "*"];
		let all = |content: &str, subject: &str| {
			for name in names {
				fs::write(folder.join(name), content).expect("written");
			}
			sandbox.commits(&folder, "last", content, subject);
		};
		all("a\n", "base");
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "topic"]);
		all("topic\n", "of topic");
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		all("main\n", "of main");
		sandbox.stops(&folder, &["merge", "topic"]);
		for name in names {
			let places = sandbox.credits(&folder, name).places;
			let subjects = places[0].clone().map(|side| match side {
				Some(Credit::Commit { commit, .. }) => commit.summary,
				credit => panic!("{name:?}: {credit:?}"),
			});
			assert_eq!(subjects, ["of main", "of topic"], "{name:?}");
		}
	}

	#[test]
	fn credits_test_commit_that_blame_leaves_out_does_not_make_its_lines_unchanged() {
		let sandbox = Sandbox::new();
		let folder = sandbox.parted(
			"top\ncall(alpha,beta,gamma)\nend\n",
			&["top\ncall(alpha, beta, gamma)\nend\n"],
			&["top\ntopic\nend\n"],
		);
		sandbox.stops(&folder, &["merge", "topic"]);
		// the commit that only formats is one of the two sides now
		let formatted = sandbox.text(&folder, &["rev-parse", "main~1"]);
		fs::write(folder.join(".git/formatted"), formatted + "\n").expect("written");
		sandbox.set(&folder, "blame.ignoreRevsFile", ".git/formatted");
		let [here, _] = &sandbox.credited(&folder)[0];
		assert!(["main 1", "-"].contains(&&here[..]), "{here}");
	}

	#[test]
	fn credits_test_first_commit_of_a_shallow_clone_did_not_write_all_that_it_holds() {
		let sandbox = Sandbox::new();
		let text = |x: &str, y: &str| format!("top\n{x}\n1\n2\n3\n4\n5\n{y}\n");
		let folder =
			sandbox.parted(&text("a", "b"), &[&text("a", "main")], &[&text("topic", "b"), &text("topic, later", "b")]);
		let shallow = sandbox.root().join("shallow");
		let clone = ["clone", "--quiet", "--no-single-branch", "--depth=2"];
		let clone = Invocation::git(Effect::Writes, sandbox.root(), &clone);
		let clone = clone.operand(format!("file://{}", folder.display()));
		let clone = clone.and_then(|clone| clone.operand(&shallow));
		assert!(sandbox.run(clone.expect("names")).succeeded());
		// main 1 changed the last line alone, and what came before it isn't here
		sandbox.stops(&shallow, &["cherry-pick", "origin/topic~1"]);
		let shown = sandbox.shown_conflicts(&shallow, "file");
		let first = &shown.disk[shown.conflicts[0].here.clone()];
		assert_eq!(first, b"a\n");
		let [here, _] = &sandbox.credited(&shallow)[0];
		assert!(["-", "Unchanged"].contains(&&here[..]), "{here}");
	}

	#[test]
	fn credits_test_filter_that_takes_a_line_out_shifts_no_credit() {
		let sandbox = Sandbox::new();
		// mine, so that the repository needs no leave to run it
		let filter = "[filter \"head\"]\n\tclean = sed 1d\n\tsmudge = sed 's/^x$/made by a tool\\\\\\nx/'\n";
		fs::write(sandbox.root().join("home/.gitconfig"), filter).expect("written");
		let folder = sandbox.repository("filtered");
		fs::write(folder.join(".gitattributes"), "file filter=head\n").expect("written");
		let text = |y: &str| format!("made by a tool\nx\n{y}\n1\n2\n3\n");
		sandbox.commits(&folder, "file", &text("base"), "base");
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "topic"]);
		sandbox.commits(&folder, "file", &text("topic"), "topic 1");
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		sandbox.commits(&folder, "file", &text("main"), "main 1");
		sandbox.stops(&folder, &["merge", "topic"]);
		let disk = fs::read_to_string(folder.join("file")).expect("readable");
		assert!(disk.starts_with("made by a tool\nx\n<<<<<<<"), "{disk}");
		for (credit, own) in sandbox.credited(&folder)[0].iter().zip(["main 1", "topic 1"]) {
			assert!([own, "-"].contains(&&credit[..]), "{credit} for {own}");
		}
	}

	#[test]
	fn credits_test_line_deleted_below_one_that_both_changed_is_not_called_unchanged() {
		let sandbox = Sandbox::new();
		// git takes the line that both changed alike out of the conflict
		let folder = sandbox.parted("top\nz\na\nq\n", &["both\na\nq\n"], &["both\nz2\na2\nq\n"]);
		sandbox.stops(&folder, &["merge", "topic"]);
		let shown = sandbox.shown_conflicts(&folder, "file");
		assert_eq!(&shown.disk[shown.conflicts[0].here.clone()], b"a\n");
		assert_ne!(sandbox.credited(&folder)[0][0], "Unchanged");
	}

	#[test]
	fn credits_test_newer_line_right_beside_a_conflict_leaves_no_answer() {
		// main left the line a alone, and whether lines are gone beside it can't be told by the lines there
		for (base, main, topic) in [
			("1\n2\n3\n4\n5\nz\nz\na\nq\n", "new\nnew\nnew\n1\n2\n3\n4\n5\nboth\na\nq\n", "1\n2\n3\n4\n5\nboth\nz2\na2\nq\n"),
			("q\na\nz\nz\n", "q\na\nboth\n", "q\na2\nz2\nboth\n"),
			("q\na\nz\n", "q\na\nboth\n", "q\na2\nboth\n"),
			("q\nz\na\n", "q\nboth\na\n", "q\nboth\na2\n"),
		] {
			let sandbox = Sandbox::new();
			let folder = sandbox.parted(base, &[main], &[topic]);
			sandbox.stops(&folder, &["merge", "topic"]);
			let shown = sandbox.shown_conflicts(&folder, "file");
			let here = shown.conflicts.last().expect("a conflict").here.clone();
			assert_eq!(&shown.disk[here], b"a\n", "{main:?}");
			let credited = sandbox.credited(&folder);
			assert_eq!(credited.last().expect("a conflict"), &["-", "topic 1"], "{main:?}");
		}
	}

	#[test]
	fn sides_test_marks_are_found_where_the_attributes_switch_the_diff_off_or_name_an_encoding() {
		let mut missed = Vec::new();
		for (attribute, in_utf16) in [("0 -diff", false), ("0 working-tree-encoding=UTF-16LE", true)] {
			let encoded = |text: &str| match in_utf16 {
				true => text.encode_utf16().flat_map(u16::to_le_bytes).collect(),
				false => Vec::from(text),
			};
			let [base, here, there] = ["old\n", "here\n", "there\n"].map(encoded);
			let sandbox = Sandbox::new();
			let folder = sandbox.root().join("conflicted");
			let files = [Versions::new(base, here, there)];
			let attributes = sandbox.root().join("attributes");
			fs::write(&attributes, attribute).expect("written");
			let settings: [[&'static str; 2]; 1] = [["core.attributesFile", "../attributes"]];
			sandbox.before(&settings, "--object-format=sha1", &Way::MERGE, &files);
			sandbox.stops(&folder, Way::MERGE.stops);
			let disk = fs::read(folder.join("0")).expect("a file");
			assert!(disk.starts_with(&encoded("<<<<<<< ")), "{attribute}: {disk:?}");
			let sides = sandbox.sides(&folder, "0").expect("two sides");
			if sides.has_marks != Some(true) {
				missed.push(attribute);
			}
		}
		assert_eq!(missed, [""; 0]);
	}

	#[test]
	fn reopen_test_every_operation_brings_the_file_back_byte_for_byte_and_undo_takes_that_back() {
		let settings: [(&[[&'static str; 2]], &'static str, &str); 4] = [
			(&[], "--object-format=sha1", "\n"),
			(&[["merge.conflictStyle", "zdiff3"]], "--object-format=sha256", "\n"),
			(&[["core.autocrlf", "true"]], "--object-format=sha1", "\r\n"),
			// the last line has no end
			(&[], "--object-format=sha1", ""),
		];
		// every way with one of them, because all with all take a minute
		for (way, (settings, format, ends)) in Way::ALL.iter().zip(settings.into_iter().cycle()) {
			let said = format!("{} {settings:?} {ends:?}", way.name);
			let mut file = Versions::with_three_conflicts();
			for side in [&mut file.base, &mut file.here, &mut file.there] {
				let text = String::from_utf8(side.clone()).expect("text");
				*side = match ends {
					"" => text.replace("z", "z\nend").trim_end().into(),
					ends => text.replace('\n', ends).into(),
				};
			}
			let sandbox = Sandbox::new();
			let folder = sandbox.before(settings, format, way, &[file]);
			sandbox.stops(&folder, way.stops);
			let start = sandbox.snapshot(&folder);
			assert_eq!(sandbox.solved_files(&folder), [], "{said}");
			// in the app, and in a terminal with a file that is as before the merge, so git lists no change
			let resolved = sandbox.apply(&folder, sandbox.whole(&folder, "0", Half::There));
			assert_eq!(resolved, Ok(Done::Quietly), "{said}");
			sandbox.reopens(&folder, "0", &start, &said);
			sandbox.undoes(&folder);
			assert_eq!(sandbox.snapshot(&folder), start, "{said}");
			assert_eq!(sandbox.solved_files(&folder), [], "{said}");
			sandbox.git(&folder, &["checkout", "--quiet", "--ours", "--", "0"]);
			sandbox.git(&folder, &["add", "0"]);
			let listed = sandbox.text(&folder, &["status", "--porcelain", "0"]);
			assert_eq!(listed, "", "{said}: the test needs no change");
			sandbox.reopens(&folder, "0", &start, &said);
			assert_eq!(sandbox.left_behind(), 0);
		}
	}

	#[test]
	fn reopen_test_every_kind_of_conflict_comes_back_from_either_side() {
		let sandbox = Sandbox::new();
		sandbox.with_my_config(
			"[filter \"upper\"]\n\tsmudge = tr a-z A-Z\n\tclean = tr A-Z a-z\n[core]\n\tautocrlf = false\n\tprecomposeUnicode = false\n",
		);
		let folder = sandbox.repository("every kind");
		fs::create_dir(folder.join("deep")).expect("a folder");
		let attributes = "dos text eol=crlf\nupper filter=upper\nauto text=auto\n";
		fs::write(folder.join(".gitattributes"), attributes).expect("written");
		fs::write(folder.join("moved"), "one\ntwo\nthree\nfour\n").expect("written");
		let write = |side: &str| {
			for name in [
				"gone here",
				"deep/gone there",
				"tool there",
				"tool here",
				"dos",
				"auto",
				"upper",
				"-f",
				"with\nline",
				"cafe\u{301} x",
			] {
				let end = if name == "auto" { "\r\n" } else { "\n" };
				let content = format!("{side}{end}");
				fs::write(folder.join(name), content).expect("written");
			}
			fs::write(folder.join("binary"), format!("a\0{side}\n")).expect("written");
			fs::remove_file(folder.join("link")).ok();
			symlink(side, folder.join("link")).expect("a link");
			if side != "old" {
				Sandbox::make_executable(&folder.join(format!("tool {side}")));
				let lost = match side {
					"here" => "gone here",
					_ => "deep/gone there",
				};
				fs::remove_file(folder.join(lost)).expect("removed");
				let name = format!("moved {side}");
				fs::rename(folder.join("moved"), folder.join(name)).expect("moved");
				fs::write(folder.join("added"), format!("{side}\n")).expect("written");
				if side == "there" {
					Sandbox::make_executable(&folder.join("added"));
				}
			}
			sandbox.git(&folder, &["add", "--all"]);
			sandbox.git(&folder, &["commit", "--quiet", "--message=commit"]);
		};
		write("old");
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "topic"]);
		write("there");
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		write("here");
		sandbox.stops(&folder, &["merge", "topic"]);
		let start = sandbox.snapshot(&folder);
		for name in [
			"gone here",
			"deep/gone there",
			"tool there",
			"tool here",
			"dos",
			"auto",
			"upper",
			"-f",
			"with\nline",
			"cafe\u{301} x",
			"binary",
			"link",
			"added",
			"moved",
			"moved here",
			"moved there",
		] {
			for half in [Half::Here, Half::There] {
				let said = format!("{name} {half:?}");
				let shown = sandbox.sides(&folder, name).expect("two sides");
				let is_deleted = shown.version(half).is_none();
				let both_lack_it = name == "moved";
				let resolved = sandbox.apply(&folder, sandbox.whole(&folder, name, half));
				assert_eq!(resolved, Ok(Done::Quietly), "{said}");
				let solved = sandbox.solved_files(&folder);
				let [solved] = &solved[..] else {
					panic!("{said}: {solved:?}");
				};
				assert_eq!(solved.is_deleted(), is_deleted, "{said}");
				let taken = (!both_lack_it).then_some(half);
				assert_eq!(solved.taken, taken, "{said}");
				sandbox.reopens(&folder, name, &start, &said);
				sandbox.undoes(&folder);
				assert_eq!(sandbox.snapshot(&folder), start, "{said}");
			}
		}
		assert_eq!(sandbox.left_behind(), 0);
		assert!(!Sandbox::names_in(&folder).contains(&".gooey-unfinished".into()));
	}

	#[test]
	fn reopen_test_edit_of_the_solved_file_is_kept_for_the_undo() {
		let sandbox = Sandbox::new();
		let folder = sandbox.merging(Versions::new("old\n", "here\n", "there\n"));
		let start = sandbox.snapshot(&folder);
		for half in [Half::Here, Half::There] {
			let resolved = sandbox.apply(&folder, sandbox.whole(&folder, "0", half));
			assert_eq!(resolved, Ok(Done::Quietly));
			fs::write(folder.join("0"), b"nowhere else \xff\r\n").expect("written");
			Sandbox::make_executable(&folder.join("0"));
			sandbox.reopens(&folder, "0", &start, "an edit");
			// a file that i deleted since, whose deletion is not staged
			fs::remove_file(folder.join("0")).expect("removed");
			sandbox.reopens(&folder, "0", &start, "a deletion");
			sandbox.git(&folder, &["checkout", "--quiet", "--merge", "--", "0"]);
			assert_eq!(sandbox.snapshot(&folder), start, "the test needs it back");
		}
	}

	#[test]
	fn reopen_test_what_stands_in_the_place_of_a_deleted_file_is_never_overwritten() {
		let (sandbox, folder) = Sandbox::merging_with_a_deleted_file();
		let start = sandbox.snapshot(&folder);
		let resolved = sandbox.apply(&folder, sandbox.whole(&folder, "0", Half::There));
		assert_eq!(resolved, Ok(Done::Quietly));
		let file = folder.join("0");
		let refuses = |said: &str| {
			let left = sandbox.snapshot(&folder);
			let reopened = sandbox.apply(&folder, sandbox.reopening(&folder, "0"));
			let refusal = Failure::StandsInThePlace(PathBuf::from("0"));
			assert_eq!(reopened, Err(refusal), "{said}");
			assert_eq!(sandbox.snapshot(&folder), left, "{said}");
		};
		fs::write(&file, "nowhere else\n").expect("written");
		refuses("an untracked file");
		fs::remove_file(&file).expect("removed");
		symlink("nowhere", &file).expect("a link");
		refuses("a link");
		fs::remove_file(&file).expect("removed");
		fs::create_dir(&file).expect("a folder");
		fs::write(file.join("mine"), "nowhere else\n").expect("written");
		refuses("a folder");
		sandbox.git(&folder, &["add", "0/mine"]);
		fs::remove_dir_all(&file).expect("removed");
		refuses("a file that is only staged");
		sandbox.git(&folder, &["rm", "--quiet", "--cached", "0/mine"]);
		// the undo of the solution is still there, and so is the way back
		let reopened = sandbox.apply(&folder, sandbox.reopening(&folder, "0"));
		assert_eq!(reopened, Ok(Done::Quietly));
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn reopen_test_changed_since_it_was_shown_writes_nothing() {
		let sandbox = Sandbox::new();
		let folder = sandbox.merging(Versions::new("old\n", "here\n", "there\n"));
		let resolved = sandbox.apply(&folder, sandbox.whole(&folder, "0", Half::There));
		assert_eq!(resolved, Ok(Done::Quietly));
		let shown = sandbox.reopening(&folder, "0");
		let refuses = |said: &str| {
			let left = sandbox.snapshot(&folder);
			let undoable = sandbox.undoable(&folder);
			let reopened = sandbox.apply(&folder, shown.clone());
			assert_eq!(reopened, Err(Failure::ChangedSince), "{said}");
			assert_eq!(sandbox.snapshot(&folder), left, "{said}");
			assert_eq!(sandbox.undoable(&folder), undoable, "{said}");
		};
		fs::write(folder.join("0"), "mine\n").expect("written");
		sandbox.git(&folder, &["add", "0"]);
		refuses("staged anew");
		sandbox.git(&folder, &["checkout", "--quiet", "--merge", "--", "0"]);
		refuses("in conflict again");
		fs::write(folder.join("0"), "there\n").expect("written");
		sandbox.git(&folder, &["add", "0"]);
		sandbox.git(&folder, &["commit", "--quiet", "--no-edit"]);
		refuses("committed");
	}

	#[test]
	fn reopen_test_save_while_it_writes_stays_and_the_file_stays_solved() {
		let (sandbox, folder, _) = Sandbox::reopening_with("printf 'mine\\n' > 0");
		let solved = sandbox.snapshot(&folder);
		let reopened = sandbox.apply(&folder, sandbox.reopening(&folder, "0"));
		assert_eq!(reopened, Err(Failure::ChangedSince));
		assert_eq!(Sandbox::read(&folder, "0"), "mine\n");
		assert_eq!(sandbox.snapshot(&folder).index, solved.index);
		assert_eq!(sandbox.undoable(&folder), Ok(Some(String::from("Resolve 0"))));
	}

	#[test]
	fn reopen_test_file_that_can_not_be_written_stays_solved() {
		let sandbox = Sandbox::new();
		let folder = sandbox.merging(Versions::new("old\n", "here\n", "there\n"));
		for half in [Half::Here, Half::There] {
			let resolved = sandbox.apply(&folder, sandbox.whole(&folder, "0", half));
			assert_eq!(resolved, Ok(Done::Quietly));
			let solved = sandbox.snapshot(&folder);
			fs::set_permissions(&folder, Permissions::from_mode(0o555)).expect("read-only");
			let reopened = sandbox.apply(&folder, sandbox.reopening(&folder, "0"));
			fs::set_permissions(&folder, Permissions::from_mode(0o755)).expect("writable");
			let denied = Failure::FileUnwritable(ErrorKind::PermissionDenied);
			assert_eq!(reopened, Err(denied));
			assert_eq!(sandbox.snapshot(&folder), solved);
			sandbox.undoes(&folder);
		}
	}

	#[test]
	fn reopen_test_killed_between_the_index_and_the_file_leaves_a_conflict_without_marks() {
		let (sandbox, folder, start) = Sandbox::reopening_with(": > ../dead; exec sleep 20");
		fs::write(folder.join("0"), "nowhere else\n").expect("written");
		sandbox.cut_off(&folder, sandbox.reopening(&folder, "0"));
		// a file with marks that counts as solved would go into the commit with them
		assert_eq!(sandbox.snapshot(&folder).index, start.index);
		assert_eq!(Sandbox::read(&folder, "0"), "nowhere else\n");
		let undone = sandbox.apply(&folder, Action::Undo(None));
		let interrupted = Failure::UndoInterrupted(String::from("Reopen conflict in 0"));
		assert_eq!(undone, Err(interrupted));
		assert_eq!(Sandbox::read(&folder, "0"), "nowhere else\n");
		// and it can be solved again
		let resolved = sandbox.apply(&folder, sandbox.whole(&folder, "0", Half::Here));
		assert_eq!(resolved, Ok(Done::Quietly));
		sandbox.reopens(&folder, "0", &start, "again");
	}

	#[test]
	fn reopen_test_killed_after_the_write_names_the_old_bytes() {
		let sandbox = Sandbox::with_program(
			"case \"$*\" in 'diff-index --cached'*) if [ -e ../reopening ] && grep -q '<<<<<<<' 0; then rm ../reopening; : > ../dead; exec sleep 20; fi;; esac\nexec git \"$@\"",
		);
		let folder = sandbox.merging(Versions::new("old\n", "here\n", "there\n"));
		let start = sandbox.snapshot(&folder);
		let resolved = sandbox.apply(&folder, sandbox.whole(&folder, "0", Half::There));
		assert_eq!(resolved, Ok(Done::Quietly));
		fs::write(folder.join("0"), "nowhere else\n").expect("written");
		fs::write(sandbox.root().join("reopening"), "").expect("written");
		sandbox.cut_off(&folder, sandbox.reopening(&folder, "0"));
		assert_eq!(sandbox.snapshot(&folder), start);
		let undone = sandbox.apply(&folder, Action::Undo(None));
		let (refusal, copy) = undone.expect_err("nobody knows").with_copy();
		let interrupted = Failure::UndoInterrupted(String::from("Reopen conflict in 0"));
		assert_eq!(refusal, interrupted);
		assert_eq!(copy, b"nowhere else\n");
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn reopen_test_neither_a_hook_nor_a_program_that_nobody_allowed_runs() {
		let sandbox = Sandbox::new();
		let folder = sandbox.merging(Versions::new("old\n", "here\n", "there\n"));
		let start = sandbox.snapshot(&folder);
		let ran = sandbox.root().join("ran");
		let runs = format!("touch '{}'", ran.display());
		// an index that is written runs its hook, as with git, but none may see the folder of the app as a working tree
		let strays = format!("[ -z \"$GIT_WORK_TREE\" ] || {runs}; :");
		Sandbox::with_hook(&folder, "post-checkout", &runs);
		Sandbox::with_hook(&folder, "post-index-change", &strays);
		sandbox.set(&folder, "hook.planted.command", &runs);
		sandbox.set(&folder, "hook.planted.event", "post-checkout");
		sandbox.set(&folder, "hook.stray.command", &strays);
		sandbox.set(&folder, "hook.stray.event", "post-index-change");
		let resolved = sandbox.apply(&folder, sandbox.whole(&folder, "0", Half::There));
		assert_eq!(resolved, Ok(Done::Quietly));
		sandbox.reopens(&folder, "0", &start, "a hook");
		assert!(!ran.exists(), "the hook ran");
		let shown = sandbox.reopening(&folder, "0");
		sandbox.set(&folder, "merge.planted.driver", runs);
		let attributes = "0 merge=planted\n";
		fs::write(folder.join(".git/info/attributes"), attributes).expect("written");
		let solved = sandbox.snapshot(&folder);
		let reopened = sandbox.apply(&folder, shown);
		assert!(matches!(reopened, Err(Failure::NamesPrograms(_))), "{reopened:?}");
		assert!(!ran.exists(), "the program ran");
		assert_eq!(sandbox.snapshot(&folder), solved);
	}

	#[test]
	fn solved_files_test_none_is_left_after_the_commit_the_abort_or_the_next_step() {
		for (stops, ends) in [
			(Way::MERGE.stops, &["merge", "--abort"][..]),
			(Way::MERGE.stops, &["reset", "--quiet", "--hard"]),
			(Way::MERGE.stops, &["commit", "--quiet", "--no-edit"]),
			(&["merge", "--squash", "topic"], &["commit", "--quiet", "--no-edit"]),
			(&["rebase", "main", "topic"], &["rebase", "--abort"]),
			(&["rebase", "main", "topic"], &["rebase", "--continue"]),
			(&["rebase", "main", "topic"], &["rebase", "--skip"]),
			(&["cherry-pick", "topic"], &["cherry-pick", "--abort"]),
			(&["cherry-pick", "topic"], &["cherry-pick", "--continue"]),
			(&["cherry-pick", "topic"], &["cherry-pick", "--quit"]),
		] {
			let sandbox = Sandbox::new();
			let files = [Versions::new("old\n", "here\n", "there\n")];
			let folder = sandbox.before(&[], "--object-format=sha1", &Way::MERGE, &files);
			sandbox.git(&folder, &["config", "core.editor", "true"]);
			sandbox.stops(&folder, stops);
			let resolved = sandbox.apply(&folder, sandbox.picked(&folder, &[Pick::Both]));
			assert_eq!(resolved, Ok(Done::Quietly));
			let reopened = sandbox.apply(&folder, sandbox.reopening(&folder, "0"));
			assert_eq!(reopened, Ok(Done::Quietly));
			let resolved = sandbox.apply(&folder, sandbox.picked(&folder, &[Pick::Both]));
			assert_eq!(resolved, Ok(Done::Quietly));
			assert_eq!(sandbox.solved_files(&folder).len(), 1, "{ends:?}");
			sandbox.git(&folder, ends);
			let left = sandbox.snapshot(&folder);
			// what git was told to forget still has its changes, and can still be opened again
			if !ends.contains(&"--quit") {
				assert_eq!(sandbox.solved_files(&folder), [], "{ends:?}");
				let undone = sandbox.apply(&folder, Action::Undo(None));
				assert!(!matches!(undone, Ok(Done::Undone(_))), "{ends:?}: {undone:?}");
				assert_eq!(sandbox.snapshot(&folder), left, "{ends:?}");
			}
		}
	}

	#[test]
	fn solved_files_test_only_the_ones_of_what_waits_now() {
		// git remembers what the merge before had in conflict, also once it is committed
		for (stops, second) in [
			(&["merge", "topic"][..], &["merge", "later"][..]),
			(&["merge", "topic"], &["cherry-pick", "later"]),
			(&["merge", "topic"], &["stash", "pop"]),
		] {
			let sandbox = Sandbox::new();
			let folder = sandbox.committed("twice", &[("0", b"old\n"), ("1", b"old\n")]);
			for (branch, file) in [("topic", "0"), ("later", "1")] {
				sandbox.git(&folder, &["checkout", "--quiet", "-b", branch, "main"]);
				sandbox.commit(&folder, file, "there\n");
			}
			sandbox.git(&folder, &["checkout", "--quiet", "main"]);
			fs::write(folder.join("1"), "stashed\n").expect("written");
			sandbox.git(&folder, &["stash", "--quiet"]);
			sandbox.commit(&folder, "0", "here\n");
			sandbox.commit(&folder, "1", "here\n");
			sandbox.stops(&folder, stops);
			sandbox.git(&folder, &["checkout", "--quiet", "--theirs", "0"]);
			sandbox.git(&folder, &["add", "0"]);
			sandbox.git(&folder, &["commit", "--quiet", "--no-edit"]);
			let remembered = sandbox.text(&folder, &["ls-files", "--resolve-undo"]);
			assert_ne!(remembered, "", "the test needs git to remember it");
			sandbox.stops(&folder, second);
			assert_eq!(sandbox.solved_files(&folder), [], "{second:?}");
			sandbox.git(&folder, &["checkout", "--quiet", "--ours", "1"]);
			sandbox.git(&folder, &["add", "1"]);
			let solved = sandbox.solved_files(&folder);
			let paths = solved.iter().map(|solved| solved.path.as_path());
			assert_eq!(paths.collect::<Vec<_>>(), [Path::new("1")], "{second:?}");
		}
	}

	#[test]
	fn undo_test_reopened_conflict_is_not_offered_after_an_abort() {
		for in_the_app in [true, false] {
			let sandbox = Sandbox::new();
			let folder = sandbox.merging(Versions::new("old\n", "here\n", "there\n"));
			let resolved = sandbox.apply(&folder, sandbox.whole(&folder, "0", Half::Here));
			assert_eq!(resolved, Ok(Done::Quietly));
			// without the entry of the solution, which would go by itself
			sandbox.undoes(&folder);
			sandbox.git(&folder, &["checkout", "--quiet", "--theirs", "0"]);
			sandbox.git(&folder, &["add", "0"]);
			let reopened = sandbox.apply(&folder, sandbox.reopening(&folder, "0"));
			assert_eq!(reopened, Ok(Done::Quietly));
			if in_the_app {
				let repository = sandbox.open(&folder);
				let status = smol::block_on(repository.status()).expect("a status");
				let shown = smol::block_on(repository.in_progress(&status));
				let shown = shown.expect("readable").expect("a merge");
				let aborted = sandbox.apply(&folder, Action::Abort(shown));
				assert_eq!(aborted, Ok(Done::Quietly));
				assert_eq!(sandbox.undoable(&folder), Ok(None));
				continue;
			}
			sandbox.git(&folder, &["merge", "--abort"]);
			let left = sandbox.snapshot(&folder);
			let undone = sandbox.apply(&folder, Action::Undo(None));
			let refusal = undone.expect_err("it is over");
			let stale = Failure::UndoStale(String::from("Reopen conflict in 0"));
			assert_eq!(*refusal.cause(), stale);
			assert_eq!(sandbox.snapshot(&folder), left);
		}
	}

	#[test]
	fn reopen_test_file_that_a_sparse_checkout_left_out_opens_and_its_undo_brings_the_solution_back() {
		for both_deleted in [false, true] {
			let sandbox = Sandbox::new();
			let folder = match both_deleted {
				false => sandbox.merging(Versions::new("old\n", "here\n", "there\n")),
				true => {
					let folder = sandbox.committed("moved", &[("0", b"1\n2\n3\n4\n")]);
					for (branch, name) in [("topic", "there"), ("main", "here")] {
						if branch == "topic" {
							sandbox.git(&folder, &["checkout", "--quiet", "-b", "topic"]);
						} else {
							sandbox.git(&folder, &["checkout", "--quiet", "main"]);
						}
						fs::rename(folder.join("0"), folder.join(name)).expect("moved");
						sandbox.git(&folder, &["add", "--all"]);
						sandbox.git(&folder, &["commit", "--quiet", "--message=moved"]);
					}
					sandbox.stops(&folder, &["merge", "topic"]);
					folder
				}
			};
			fs::write(folder.join("0"), "my long solution\n").expect("written");
			sandbox.git(&folder, &["add", "0"]);
			let shown = sandbox.reopening(&folder, "0");
			// what a sparse checkout does with a file that it leaves out
			sandbox.git(&folder, &["update-index", "--skip-worktree", "0"]);
			fs::remove_file(folder.join("0")).expect("removed");
			let left = sandbox.snapshot(&folder);
			let reopened = sandbox.apply(&folder, shown);
			assert_eq!(reopened, Ok(Done::Quietly), "both deleted: {both_deleted}");
			sandbox.undoes(&folder);
			assert_eq!(sandbox.snapshot(&folder), left, "both deleted: {both_deleted}");
		}
	}

	#[test]
	fn reopen_test_file_outside_of_a_sparse_checkout_comes_back() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("sparse", &[("top", b"1\n")]);
		for name in ["in", "out"] {
			fs::create_dir(folder.join(name)).expect("a folder");
		}
		let write = |content: &str| {
			fs::write(folder.join("in/f"), content).expect("written");
			fs::write(folder.join("out/f"), content).expect("written");
			fs::write(folder.join("out/other"), "1\n").expect("written");
			sandbox.git(&folder, &["add", "--all"]);
			sandbox.git(&folder, &["commit", "--quiet", "--message=commit"]);
		};
		write("old\n");
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "topic"]);
		write("there\n");
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		write("here\n");
		sandbox.git(&folder, &["sparse-checkout", "set", "in"]);
		assert!(!folder.join("out").exists());
		sandbox.stops(&folder, &["merge", "topic"]);
		let start = sandbox.snapshot(&folder);
		for name in ["in/f", "out/f"] {
			for half in [Half::Here, Half::There] {
				let said = format!("{name} {half:?}");
				let resolved = sandbox.apply(&folder, sandbox.whole(&folder, name, half));
				assert_eq!(resolved, Ok(Done::Quietly), "{said}");
				sandbox.reopens(&folder, name, &start, &said);
				sandbox.undoes(&folder);
				assert_eq!(sandbox.snapshot(&folder), start, "{said}");
			}
		}
		// git clears what is solved and outside away as soon as it is told to
		let resolved = sandbox.apply(&folder, sandbox.whole(&folder, "out/f", Half::Here));
		assert_eq!(resolved, Ok(Done::Quietly));
		sandbox.git(&folder, &["sparse-checkout", "reapply"]);
		let left = sandbox.snapshot(&folder);
		let reopened = sandbox.apply(&folder, sandbox.reopening(&folder, "out/f"));
		assert_eq!(reopened, Ok(Done::Quietly));
		sandbox.undoes(&folder);
		assert_eq!(sandbox.snapshot(&folder), left);
		// a file in conflict can't keep its mark, and git gives it back when it is told to clear away again
		sandbox.git(&folder, &["sparse-checkout", "reapply"]);
		assert_eq!(sandbox.snapshot(&folder), left);
		let marks = sandbox.text(&folder, &["ls-files", "-t", "out/f"]);
		assert_eq!(marks, "S out/f");
	}
}
