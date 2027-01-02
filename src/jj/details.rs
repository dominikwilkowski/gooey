use {
	super::Repository,
	crate::{
		command::{Effect, Invocation},
		vcs::{
			Blobs, Body, ChangeId, Details, Failure, Field, FileDiff, FileStatus, Hunk, Line, LineCounts, LineKind, Parent,
			Person, Revision, Signature, SignedBy, Unreadable,
		},
	},
	std::{
		ffi::{OsStr, OsString},
		iter::Peekable,
		os::unix::ffi::OsStringExt,
		path::{Path, PathBuf},
	},
};

impl Parent {
	fn parse(line: &[u8]) -> Option<Self> {
		let fields = line.splitn(5, |byte| *byte == b' ').collect::<Vec<_>>();
		let [hash, letters, unique, offset, subject] = fields[..] else {
			return None;
		};
		let change = (ChangeId::parse([letters, unique, offset])?, OsString::from_vec(subject.to_vec()));
		Some(Self { hash: Field::hash(hash)?, change: Some(change) })
	}
}

impl Details {
	/// what stands in front of what only jj knows, and of the message, which comes last
	const TEMPLATE: [&'static str; 8] = [
		"self.commit_id()",
		// each in a line of its own, with the words last
		"self.parents().map(|parent| parent.commit_id() ++ \" \" ++ parent.change_id() ++ \" \" ++ \
		 parent.change_id().shortest().prefix().len() ++ \" \" ++ \
		 if(parent.divergent() || parent.hidden(), parent.change_offset()) ++ \" \" ++ \
		 parent.description().first_line()).join(\"\\n\")",
		"self.author().name()",
		"self.author().email()",
		// the first commit of all was made by nobody
		"if(self.root(), \"\", self.author().timestamp().format(\"%s\"))",
		"self.committer().name()",
		"self.committer().email()",
		"if(self.root(), \"\", self.committer().timestamp().format(\"%s\"))",
	];

	fn parse_shown(output: &[u8]) -> Option<Self> {
		// the message is the last one and can hold anything
		let count = Self::TEMPLATE.len() + Revision::TEMPLATE.len() + 1;
		let fields = output.splitn(count, |byte| *byte == 0).collect::<Vec<_>>();
		let [hash, parents, name, email, when, by, at, committed, ref revision @ .., message] = fields[..] else {
			return None;
		};
		let parents = parents.split(|byte| *byte == b'\n').filter(|parent| !parent.is_empty());
		Some(Self {
			hash: Field::hash(hash)?,
			tree: String::new(),
			parents: parents.map(Parent::parse).collect::<Option<_>>()?,
			author: Person::parse([name, email, when]),
			committer: Person::parse([by, at, committed]),
			message: message.to_vec(),
			revision: Some(Box::new(Revision::parse(revision)?)),
		})
	}
}

/// a file on one side of a change
struct Side {
	/// as git writes it
	mode: &'static str,
	/// missing for a file in conflict, which is no single object
	blob: Option<String>,
}

impl Side {
	const SUBMODULE: &'static str = "160000";

	/// nothing in it for a side that has no such file
	fn parse(kind: &[u8], id: &[u8]) -> Option<Option<Self>> {
		let mode = match kind {
			b"" => return Some(None),
			b"file" | b"conflict" => "100644",
			b"file*" | b"conflict*" => "100755",
			b"symlink" => "120000",
			b"git-submodule" => Self::SUBMODULE,
			_ => return None,
		};
		let blob = if kind.starts_with(b"conflict") { None } else { Some(Field::hash(id)?) };
		Some(Some(Self { mode, blob }))
	}

	/// what the file is, without whether it can be run
	fn kind(&self) -> &str {
		&self.mode[..3]
	}
}

/// one file in the list of what a commit changed, which has the names, the modes and the ids of it
struct Changed<'output> {
	is_copy: bool,
	old_name: &'output [u8],
	new_name: &'output [u8],
	old: Option<Side>,
	new: Option<Side>,
}

impl<'output> Changed<'output> {
	const TEMPLATE: [&'static str; 7] = [
		"file.status_char()",
		"file.source().path()",
		"file.target().path()",
		"file.source().file_type() ++ if(file.source().executable(), \"*\")",
		"file.source().normal_value()",
		"file.target().file_type() ++ if(file.target().executable(), \"*\")",
		"file.target().normal_value()",
	];
	/// how the lines between the names of a file and its content begin, which the list says better
	const KNOWN: [&'static [u8]; 5] = [b"old mode ", b"new mode ", b"new file mode ", b"deleted file mode ", b"index "];

	/// the list of the files, each part of it with a zero byte behind it and one more at the end, and then all of their
	/// lines as jj prints them for git
	/// both are made from one answer, so they always tell of the same files in the same order
	fn template(diff: &str) -> String {
		let file = Repository::template(&Self::TEMPLATE);
		format!("{diff}.files().map(|file| {file} ++ \"\\0\").join(\"\") ++ \"\\0\" ++ {diff}.git(3)")
	}

	fn parse(output: &'output [u8]) -> Option<Vec<FileDiff>> {
		let (mut listed, mut rest) = (Vec::new(), output);
		let mut next = || {
			let (field, after) = Field::split_once(rest, b"\0")?;
			rest = after;
			Some(field)
		};
		loop {
			let status = next()?;
			if status.is_empty() {
				break;
			}
			let (old_name, new_name) = (next()?, next()?);
			let (old, new) = (Side::parse(next()?, next()?)?, Side::parse(next()?, next()?)?);
			listed.push(Self { is_copy: status == b"C", old_name, new_name, old, new });
		}
		let mut lines = rest.split_inclusive(|byte| *byte == b'\n').peekable();
		let mut room = FileDiff::DISPLAY_LIMIT;
		let mut files = Vec::with_capacity(listed.len());
		for changed in listed {
			let body = changed.body(&mut lines)?;
			let mut file = changed.with(body).within_limits();
			// the same limit as for git, over all files of a commit
			if let Body::Text(hunks) = &file.body {
				let lines = hunks.iter().flat_map(|hunk| &hunk.lines);
				match room.checked_sub(lines.map(|line| line.content.len() + 2).sum()) {
					Some(left) => room = left,
					None => file.body = Body::TooLarge,
				}
			}
			files.push(file);
		}
		lines.next().is_none().then_some(files)
	}

	/// the content of this file, which has to come next
	/// jj writes a name as it is, also one with a line feed in it, so that no line can be taken for what it looks like
	/// it is only ever looked for what the list makes certain, and the lines of the content are counted
	fn body<Lines: Iterator<Item = &'output [u8]> + Clone>(&self, lines: &mut Peekable<Lines>) -> Option<Body> {
		let (old, new) = (self.old_name, self.new_name);
		let side = |side: &Option<Side>, letter: &[u8], name: &[u8]| match side {
			Some(_) => [letter, name].concat(),
			None => b"/dev/null".to_vec(),
		};
		let (from, to) = (side(&self.old, b"a/", old), side(&self.new, b"b/", new));
		if !Self::skips(lines, &[b"diff --git a/", old, b" b/", new]) {
			return None;
		}
		let named: [[&[u8]; 2]; 6] = [
			[b"rename from ", old],
			[b"rename to ", new],
			[b"copy from ", old],
			[b"copy to ", new],
			[b"--- ", &from],
			[b"+++ ", &to],
		];
		while named.iter().any(|named| Self::skips(lines, named))
			|| lines.next_if(|line| Self::KNOWN.iter().any(|known| line.starts_with(known))).is_some()
		{}
		if Self::skips(lines, &[b"Binary files ", &from, b" and ", &to, b" differ"]) {
			return Some(Body::Binary);
		}
		let mut hunks = Vec::new();
		while let Some(header) = lines.next_if(|line| line.starts_with(b"@@ ")) {
			hunks.push(FileDiff::hunk(header, lines)?);
		}
		Some(Body::Text(if hunks.is_empty() { self.submodule() } else { hunks }))
	}

	/// what git says about a submodule in place of its lines, where jj says nothing
	fn submodule(&self) -> Vec<Hunk> {
		let line = |side: &Option<Side>, kind| {
			let commit = side.as_ref().filter(|side| side.mode == Side::SUBMODULE)?.blob.as_ref()?;
			let content = format!("Subproject commit {commit}").into_bytes();
			Some(Line { kind, content, ends_with_newline: true })
		};
		let (old, new) = (line(&self.old, LineKind::Removed), line(&self.new, LineKind::Added));
		let (old_count, new_count) = (usize::from(old.is_some()), usize::from(new.is_some()));
		let lines = old.into_iter().chain(new).collect::<Vec<_>>();
		let hunk = Hunk { old_start: old_count, old_count, new_start: new_count, new_count, heading: Vec::new(), lines };
		if hunk.lines.is_empty() { Vec::new() } else { vec![hunk] }
	}

	/// goes past some words and the end of their line, and stays where it is when something else comes next
	fn skips<Lines: Iterator<Item = &'output [u8]> + Clone>(lines: &mut Peekable<Lines>, words: &[&[u8]]) -> bool {
		let words = [&words.concat()[..], b"\n"].concat();
		let mut ahead = lines.clone();
		let is_next = words.split_inclusive(|byte| *byte == b'\n').all(|line| ahead.next() == Some(line));
		if is_next {
			*lines = ahead;
		}
		is_next
	}

	/// the same file as git would tell of it, with the header that the views read
	fn with(self, body: Body) -> FileDiff {
		let (old, new) = (Field::written(self.old_name), Field::written(self.new_name));
		let mut header = [b"diff --git a/", &old[..], b" b/", &new, b"\n"].concat();
		let mut says = |words: &str, what: &[u8]| header.extend([words.as_bytes(), what, b"\n"].concat());
		let mut kept_mode = None;
		match (&self.old, &self.new) {
			// a file that became a link, or anything else of another type, is a deleted one and a new one for git
			(Some(old), Some(new)) if old.kind() != new.kind() => {
				says("deleted file mode ", old.mode.as_bytes());
				says("new file mode ", new.mode.as_bytes());
			}
			(Some(old), Some(new)) if old.mode != new.mode => {
				says("old mode ", old.mode.as_bytes());
				says("new mode ", new.mode.as_bytes());
			}
			(Some(old), Some(_)) => kept_mode = Some(old.mode),
			(Some(old), None) => says("deleted file mode ", old.mode.as_bytes()),
			(None, Some(new)) => says("new file mode ", new.mode.as_bytes()),
			(None, None) => {}
		}
		if self.old.is_some() && self.new.is_some() && old != new {
			let (from, to) = if self.is_copy { ("copy from ", "copy to ") } else { ("rename from ", "rename to ") };
			says(from, &old);
			says(to, &new);
		}
		let path =
			|side: &Option<Side>, name: &[u8]| side.as_ref().map(|_| PathBuf::from(OsString::from_vec(name.to_vec())));
		let (old_path, new_path) = (path(&self.old, self.old_name), path(&self.new, self.new_name));
		let is_in_conflict = [&self.old, &self.new].into_iter().flatten().any(|side| side.blob.is_none());
		let blobs = Blobs { old: self.old.and_then(|side| side.blob), new: self.new.and_then(|side| side.blob) };
		// git names none either where the content is the same
		let blobs = (!is_in_conflict && blobs.old != blobs.new).then_some(blobs);
		if let Some(blobs) = &blobs {
			let id = |blob: &Option<String>| blob.clone().unwrap_or_else(|| String::from("0000000000"));
			let mode = kept_mode.map(|mode| format!(" {mode}")).unwrap_or_default();
			says("index ", format!("{}..{}{mode}", id(&blobs.old), id(&blobs.new)).as_bytes());
		}
		FileDiff { header, old_path, new_path, blobs, body }
	}
}

impl Repository {
	/// what a template says about one commit, or without one about the current change, and no such commit where it says
	/// nothing at all
	async fn shown(&self, commit: Option<&OsStr>, template: String) -> Result<Vec<u8>, Failure> {
		let revset = Self::revset(commit)?;
		let options = [
			"log",
			"--no-graph",
			// my own settings can break a long line in two, or leave out the letters in front of the names in a diff
			"--config=ui.log-word-wrap=false",
			"--config=diff.git.show-path-prefix=true",
		];
		let log = |folder: &Path| {
			Invocation::jj(Effect::Reads, folder, &options).option("--revisions", revset).option("--template", template)
		};
		let shown = self.ask(log).await?;
		if shown.is_empty() { Err(Failure::NoSuchCommit) } else { Ok(shown) }
	}

	pub async fn details(&self, commit: &OsStr) -> Result<Details, Failure> {
		let fields = [&Details::TEMPLATE[..], &Revision::TEMPLATE, &["self.description()"]].concat();
		let shown = self.shown(Some(commit), Self::template(&fields)).await?;
		Details::parse_shown(&shown).ok_or(Failure::Unreadable(Unreadable::Commit))
	}

	/// what a commit changed in the given files, or in every file when none is given
	/// a merge is compared with what jj makes of its parents, so that only what was changed by hand is in it
	pub async fn changes_of(&self, commit: &OsStr, paths: &[&Path]) -> Result<Vec<FileDiff>, Failure> {
		self.changed(Some(commit), paths).await
	}

	/// what the current change does to one of its files
	pub async fn changes_in(&self, file: &FileStatus) -> Result<Vec<FileDiff>, Failure> {
		self.changed(None, &[&file.path]).await
	}

	/// how many lines the current change adds and removes
	pub async fn changed_lines(&self) -> Result<LineCounts, Failure> {
		// in the way git prints them, for all files at once
		let counts = "self.diff().stat().total_added() ++ \"\\t\" ++ self.diff().stat().total_removed() ++ \"\\t\\n\"";
		let shown = self.shown(None, String::from(counts)).await?;
		LineCounts::parse(&shown).ok_or(Failure::Unreadable(Unreadable::Diff))
	}

	async fn changed(&self, commit: Option<&OsStr>, paths: &[&Path]) -> Result<Vec<FileDiff>, Failure> {
		let paths = paths.iter().map(|path| Self::fileset(path)).collect::<Vec<_>>().join(" | ");
		let paths = if paths.is_empty() { paths } else { Invocation::quoted(&paths) };
		Self::parse_changed(&self.shown(commit, Changed::template(&format!("self.diff({paths})"))).await?)
	}

	/// a template for what a part of another one changed, whose answer `parse_changed` reads
	pub(super) fn changed_template(diff: &str) -> String {
		Changed::template(diff)
	}

	pub(super) fn parse_changed(shown: &[u8]) -> Result<Vec<FileDiff>, Failure> {
		Changed::parse(shown).ok_or(Failure::Unreadable(Unreadable::Diff))
	}

	/// what the signature of each of some commits is worth, in the order they are named
	pub async fn signatures(&self, commits: &[String]) -> Result<Vec<(String, Signature)>, Failure> {
		// git would refuse all of them for the one it doesn't know
		let known = commits.iter().filter(|commit| !Self::is_root(commit)).cloned().collect::<Vec<_>>();
		let mut signatures = self.git.signatures(&known).await?;
		for (place, root) in commits.iter().enumerate().filter(|(_, commit)| Self::is_root(commit)) {
			signatures.insert(place.min(signatures.len()), (root.clone(), Signature::Unsigned));
		}
		Ok(signatures)
	}

	/// what the signature of one commit is worth, with the words that say why
	pub async fn signed_by(&self, commit: &str) -> Result<SignedBy, Failure> {
		if Self::is_root(commit) {
			return Ok(SignedBy { signature: Signature::Unsigned, person: String::new(), key: String::new() });
		}
		self.git.signed_by(commit).await
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{Changed, Side},
		crate::{
			command::{Effect, Invocation},
			sandbox::{Random, Sandbox},
			vcs::{Body, Failure, FileDiff, Hunk, Immutable, Line, LineKind, Signature, Version, VersionContent},
		},
		std::{
			ffi::OsStr,
			fs::{self, Permissions},
			os::unix::fs::{PermissionsExt, symlink},
			path::{Path, PathBuf},
		},
	};

	impl Sandbox {
		/// the changes of the commit before the current one, for which the folder is committed first
		fn jj_changes(&self, folder: &Path) -> Vec<FileDiff> {
			self.jj(folder, &["commit", "--message=changes"]);
			self.jj_changes_of(folder, "@-")
		}

		/// how many files changed, each of which both tools tell the same about
		fn jj_changes_as_in_git(&self, folder: &Path) -> usize {
			let changes = self.jj_changes(folder);
			let commit = self.jj_id(folder, "@-");
			let known = smol::block_on(self.open_jj(folder).git().changes_of(OsStr::new(&commit), &[]));
			let mut known = known.expect("changes");
			// jj goes by the name that a file has now, and git by the one that it had
			known.sort_by_key(|file| file.new_path.clone().or(file.old_path.clone()));
			assert_eq!(FileDiff::names(&changes), FileDiff::names(&known));
			for (shown, known) in changes.iter().zip(known) {
				assert_eq!(shown.clone().without_words(), known.without_words());
			}
			changes.len()
		}

		pub fn jj_changes_of(&self, folder: &Path, revset: &str) -> Vec<FileDiff> {
			let commit = self.jj_id(folder, revset);
			smol::block_on(self.open_jj(folder).changes_of(OsStr::new(&commit), &[])).expect("changes")
		}
	}

	impl FileDiff {
		fn names(files: &[Self]) -> Vec<(Option<&str>, Option<&str>)> {
			fn name(path: &Option<PathBuf>) -> Option<&str> {
				path.as_deref().and_then(Path::to_str)
			}
			files.iter().map(|file| (name(&file.old_path), name(&file.new_path))).collect()
		}

		fn hunks(&self) -> &[Hunk] {
			let Body::Text(hunks) = &self.body else { panic!("no text: {self:?}") };
			hunks
		}

		/// the lines that were added, as one text
		fn added_text(&self) -> String {
			let lines = self.hunks().iter().flat_map(|hunk| &hunk.lines);
			let lines = lines.filter(|line| line.kind == LineKind::Added);
			String::from_utf8(lines.flat_map(|line| [&line.content[..], b"\n"].concat()).collect()).expect("a text")
		}

		/// without what the two tools put into words in their own way: the lines of the header that only git has, and the
		/// line of code that stands beside the numbers of a hunk
		fn without_words(mut self) -> Self {
			let lines = self.header.split_inclusive(|byte| *byte == b'\n');
			let wordy = [&b"similarity "[..], b"--- ", b"+++ ", b"Binary files "];
			self.header =
				lines.filter(|line| !wordy.iter().any(|words| line.starts_with(words))).flatten().copied().collect();
			// a side without a file has as many zeros as an id has digits in git
			let header = String::from_utf8(self.header).expect("a text");
			self.header = header.replace(&"0".repeat(40), "0000000000").into_bytes();
			if let Body::Text(hunks) = &mut self.body {
				hunks.iter_mut().for_each(|hunk| hunk.heading.clear());
			}
			self
		}
	}

	#[test]
	fn details_test_description_whole_and_both_ids() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("details");
		let message = "subject with \u{fc}\n\nbody  \n\n  more\t\n";
		fs::write(folder.join("file"), "one").expect("a file");
		let described = Invocation::jj(Effect::Writes, &folder, &["commit"]);
		assert!(sandbox.run(described.option("--message", message)).succeeded());
		let commit = sandbox.jj_id(&folder, "@-");
		let repository = sandbox.open_jj(&folder);
		let details = |commit: &str| smol::block_on(repository.details(OsStr::new(commit)));
		let shown = details(&commit).expect("details");
		let known = smol::block_on(repository.git().details(OsStr::new(&commit))).expect("details");
		assert_eq!(shown.message, known.message);
		assert_eq!((&shown.hash, shown.parents.len()), (&commit, 1));
		let root = &shown.parents[0];
		let (change, words) = root.change.as_ref().expect("a change");
		assert_eq!((&root.hash, &change.letters, &**words), (&"0".repeat(40), &"z".repeat(32), OsStr::new("")));
		assert_eq!((&shown.author, &shown.committer), (&known.author, &known.committer));
		let revision = shown.revision.expect("a revision");
		assert_eq!(revision.change.letters, sandbox.jj_change(&folder, "@-"));
		assert!(!revision.is_empty && revision.immutable.is_none() && !revision.is_conflicted);
		assert!(known.revision.is_none());
		// the first commit of all, which git has never heard of
		let root = details(&"0".repeat(40)).expect("details");
		assert!(root.parents.is_empty() && root.message.is_empty() && root.author.when.is_none());
		assert!(root.revision.is_some_and(|revision| revision.immutable == Some(Immutable::InTrunk)));
		assert_eq!(details(&"f".repeat(40)), Err(Failure::NoSuchCommit));
		assert_eq!(details("@"), Err(Failure::NoSuchCommit));
		// a commit that was written anew is still there under its old id
		sandbox.jj(&folder, &["describe", "@-", "--message=other"]);
		let replaced = details(&commit).expect("details");
		assert_eq!(replaced.message, known.message);
		let replaced = replaced.revision.expect("a revision");
		assert!(replaced.change.offset.is_some() && replaced.is_hidden && !replaced.is_divergent());
		// what is made on it now has its words, with every sign that parts them
		sandbox.jj(&folder, &["describe", "@-", "--message=a  b \\ c"]);
		let current = details(&sandbox.jj_id(&folder, "@")).expect("details");
		let words = current.parents.iter().map(|parent| parent.change.as_ref().expect("a change").1.clone());
		assert_eq!(words.collect::<Vec<_>>(), ["a  b \\ c"]);
	}

	#[test]
	fn changes_of_test_same_as_git_for_a_plain_commit() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("plain");
		let write = |name: &str, content: &[u8]| fs::write(folder.join(name), content).expect("a file");
		let runs = |name: &str| fs::set_permissions(folder.join(name), Permissions::from_mode(0o755)).expect("a mode");
		let long = (1..40).map(|line| format!("{line}\n")).collect::<String>();
		for name in ["edited", "gone", "old name", "moved and run", "run"] {
			write(name, format!("{name}\n{long}").as_bytes());
		}
		write("binary", b"a\0b");
		write("unended", b"one\ntwo");
		write("returns", b"one\r\ntwo\r\n");
		symlink("edited", folder.join("link")).expect("a link");
		sandbox.jj_commit(&folder, "base");
		write("edited", format!("edited\n{}", long.replace("\n7\n", "\nseven\n").replace("\n30\n", "\n")).as_bytes());
		for gone in ["gone", "link"] {
			fs::remove_file(folder.join(gone)).expect("the file goes");
		}
		for (old, new) in [("old name", "new name"), ("moved and run", "a new place")] {
			fs::rename(folder.join(old), folder.join(new)).expect("the file moves");
		}
		runs("a new place");
		runs("run");
		write("binary", b"a\0c");
		write("unended", b"one\ntwo\n");
		write("returns", b"one\r\n2\r\n");
		write("new", b"new\n");
		write("new binary", b"\0");
		write("new and empty", b"");
		symlink("new", folder.join("link")).expect("a link");
		// my own settings don't change the answer
		for setting in [
			["config", "set", "--user", "diff.git.show-path-prefix", "false"],
			["config", "set", "--user", "diff.git.context", "0"],
			["config", "set", "--user", "ui.log-word-wrap", "true"],
			["config", "set", "--user", "ui.diff-formatter", ":summary"],
		] {
			sandbox.jj(&folder, &setting);
		}
		assert_eq!(sandbox.jj_changes_as_in_git(&folder), 12);
		let commit = sandbox.jj_id(&folder, "@-");
		let repository = sandbox.open_jj(&folder);
		// only what was asked for, where a renamed file still says where it comes from
		let asked = [Path::new("new name"), Path::new("gone")];
		let some = smol::block_on(repository.changes_of(OsStr::new(&commit), &asked)).expect("changes");
		assert_eq!(FileDiff::names(&some), [(Some("gone"), None), (Some("old name"), Some("new name"))]);
		assert_eq!(smol::block_on(repository.changes_of(OsStr::new(&"0".repeat(40)), &[])), Ok(Vec::new()));
		// git takes a new empty file for the one that went, so this is a commit of its own
		fs::remove_file(folder.join("new and empty")).expect("the file goes");
		assert_eq!(sandbox.jj_changes_as_in_git(&folder), 1);
	}

	#[test]
	fn changes_of_test_file_of_another_type_is_told_as_git_tells_it() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("types");
		let file = folder.join("file");
		fs::write(&file, "text\n").expect("a file");
		sandbox.jj_commit(&folder, "base");
		fs::remove_file(&file).expect("the file goes");
		symlink("target", &file).expect("a link");
		let changes = sandbox.jj_changes(&folder);
		let [link] = &changes[..] else { panic!("{changes:?}") };
		let header = String::from_utf8_lossy(&link.header);
		assert!(header.contains("\ndeleted file mode 100644\nnew file mode 120000\n"), "{header}");
		assert_eq!(FileDiff::names(&changes), [(Some("file"), Some("file"))]);
		assert_eq!(link.added_text(), "target\n");
	}

	#[test]
	fn changes_of_test_merge_is_compared_with_its_merged_parents() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("merge");
		sandbox.jj_commit(&folder, "base");
		for side in ["left", "right"] {
			sandbox.jj(&folder, &["new", "subject(base)"]);
			fs::write(folder.join(side), format!("{side}\n")).expect("a file");
			sandbox.jj(&folder, &["bookmark", "create", side]);
		}
		sandbox.jj(&folder, &["new", "left", "right", "--message=merge"]);
		assert!(sandbox.jj_changes_of(&folder, "@").is_empty());
		fs::write(folder.join("left"), "by hand\n").expect("a file");
		let changes = sandbox.jj_changes(&folder);
		assert_eq!(FileDiff::names(&changes), [(Some("left"), Some("left"))]);
		assert_eq!(changes[0].added_text(), "by hand\n");
		// what stood there before is a real object, so an image can be compared too
		let blobs = changes[0].blobs.clone().expect("ids");
		let old = Version::Stored(blobs.old.expect("an id"));
		let old = smol::block_on(sandbox.open_jj(&folder).git().content(&old));
		assert_eq!(old, Ok(VersionContent::Bytes(b"left\n".to_vec())));
	}

	#[test]
	fn changes_of_test_conflict_shows_what_jj_shows() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("conflict");
		sandbox.jj_conflict(&folder);
		// jj merges the parents again and finds the same conflict, so the merge itself changed nothing
		assert!(sandbox.jj_changes_of(&folder, "@").is_empty());
		sandbox.jj(&folder, &["new", "--message=solved"]);
		fs::write(folder.join("both"), "both\n").expect("a file");
		let changes = sandbox.jj_changes(&folder);
		let [solved] = &changes[..] else { panic!("{changes:?}") };
		assert_eq!(FileDiff::names(&changes), [(Some("both"), Some("both"))]);
		// a conflict is no single object, and nobody may take it for a file that wasn't there
		assert_eq!(solved.blobs, None);
		let removed = solved.hunks()[0].lines.iter().filter(|line| line.kind == LineKind::Removed);
		let removed = removed.map(|line| &line.content[..]).collect::<Vec<_>>();
		assert!(removed[0].starts_with(b"<<<<<<<") && removed.last().is_some_and(|line| line.starts_with(b">>>>>>>")));
		assert_eq!(solved.added_text(), "both\n");
		let header = String::from_utf8_lossy(&solved.header);
		assert_eq!(header, "diff --git a/both b/both\n");
	}

	#[test]
	fn changes_of_test_name_with_a_line_feed_or_a_quote_keeps_its_own_lines() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("names");
		let names = [
			"a\n--- a/a",
			"b\nindex 0..1",
			"c\n@@ -1,1 +1,1 @@",
			"d\"quote\"",
			"e\\n",
			"f b/f",
			"g\tt",
			"h\ndiff --git a/h b/h",
			"i\u{fc}",
			"z",
		];
		for name in names {
			let file = folder.join(name);
			fs::create_dir_all(file.parent().expect("a folder")).expect("a folder");
			fs::write(file, format!("of {name:?}\n")).expect("a file");
		}
		let text = |name: &str| format!("of {name:?}\n");
		let changes = sandbox.jj_changes(&folder);
		assert_eq!(FileDiff::names(&changes), names.map(|name| (None, Some(name))));
		for (file, name) in changes.iter().zip(names) {
			assert_eq!(file.added_text(), text(name), "{name:?}");
			// a name never gets a line of its own, which would be shown as something that jj says
			assert_eq!(file.header.iter().filter(|byte| **byte == b'\n').count(), 3, "{name:?}");
		}
		// the same names where they are renamed, and where the content is no text
		for name in names {
			fs::rename(folder.join(name), folder.join(format!("{name}2"))).expect("the file moves");
		}
		fs::write(folder.join("h\nbinary"), "\0").expect("a file");
		let changes = sandbox.jj_changes(&folder);
		assert_eq!(changes.len(), names.len() + 1);
		let renamed = changes.iter().filter(|file| file.old_path.is_some()).cloned().collect::<Vec<_>>();
		let expected = names.map(|name| (Some(String::from(name)), Some(format!("{name}2"))));
		let expected = expected.iter().map(|(old, new)| (old.as_deref(), new.as_deref())).collect::<Vec<_>>();
		assert_eq!(FileDiff::names(&renamed), expected);
		assert!(renamed.iter().all(|file| file.hunks().is_empty() && file.blobs.is_none()));
		let binary = changes.iter().find(|file| file.old_path.is_none()).expect("the new file");
		assert_eq!(binary.body, Body::Binary);
	}

	#[test]
	fn changes_of_test_file_that_reads_like_a_header_is_no_new_file() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("looks");
		let content = "diff --git a/x b/x\nnew file mode 100644\n@@ -1 +1 @@\nBinary files a/x and b/x differ\n\\ No\n";
		fs::write(folder.join("a"), content).expect("a file");
		fs::write(folder.join("b"), "b\n").expect("a file");
		let changes = sandbox.jj_changes(&folder);
		assert_eq!(FileDiff::names(&changes), [(None, Some("a")), (None, Some("b"))]);
		assert_eq!((changes[0].added_text(), changes[1].added_text()), (String::from(content), String::from("b\n")));
	}

	#[test]
	fn changes_of_test_submodule_says_which_commit() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("outer");
		let inner = sandbox.repository("outer/inner");
		sandbox.commit(&inner, "file", "one");
		sandbox.commit(&folder, "file", "one");
		let first = sandbox.text(&inner, &["rev-parse", "HEAD"]);
		sandbox.commit(&inner, "file", "two");
		let second = sandbox.text(&inner, &["rev-parse", "HEAD"]);
		sandbox.commit(&folder, "file", "two");
		sandbox.jj_repository("config");
		sandbox.jj(&folder, &["git", "init", "--colocate"]);
		let changes = sandbox.jj_changes_of(&folder, "@-");
		let inner =
			changes.iter().find(|file| file.new_path.as_deref() == Some(Path::new("inner"))).expect("the submodule");
		let blobs = inner.blobs.clone().expect("ids");
		assert_eq!((blobs.old, blobs.new), (Some(first.trim().into()), Some(second.trim().into())));
		// this is what the views know a submodule by
		assert!(inner.header.ends_with(b" 160000\n"), "{}", String::from_utf8_lossy(&inner.header));
		assert_eq!(inner.added_text(), format!("Subproject commit {}\n", second.trim()));
	}

	#[test]
	fn signatures_test_first_commit_of_all_takes_no_answer_away_from_the_others() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("signatures");
		sandbox.jj_commit(&folder, "a");
		let [root, commit, current] = ["root()", "@-", "@"].map(|revset| sandbox.jj_id(&folder, revset));
		let repository = sandbox.open_jj(&folder);
		for commits in [vec![&commit, &root, &current], vec![&root], vec![&current, &commit], vec![]] {
			let commits = commits.into_iter().cloned().collect::<Vec<_>>();
			let expected = commits.iter().map(|commit| (commit.clone(), Signature::Unsigned)).collect();
			assert_eq!(smol::block_on(repository.signatures(&commits)), Ok(expected));
		}
		for commit in [&root, &commit] {
			let signed = smol::block_on(repository.signed_by(commit)).expect("an answer");
			assert_eq!(signed.signature, Signature::Unsigned);
		}
	}

	#[test]
	fn parse_test_lines_that_do_not_belong_to_the_list_are_refused() {
		let list = b"M\0a\0a\0file\0aa\0file\0bb\0\0";
		let header = b"diff --git a/a b/a\nindex aa..bb 100644\n--- a/a\n+++ b/a\n";
		let hunk = b"@@ -1,1 +1,1 @@\n-1\n+2\n";
		let parse = |parts: &[&[u8]]| Changed::parse(&parts.concat()).map(|files| files.len());
		assert_eq!(parse(&[list, header, hunk]), Some(1));
		assert_eq!(parse(&[b"\0"]), Some(0));
		for wrong in [
			&[&list[..]][..],
			&[list, hunk],
			&[list, b"diff --git a/b b/b\n", hunk],
			&[list, header, hunk, b"more\n"],
			&[list, header, hunk, header, hunk],
			&[list, header, b"@@ -1,2 +1,1 @@\n-1\n+2\n"],
			&[b"\0", header, hunk],
			&[b"M\0a\0a\0tree\0aa\0file\0bb\0\0", header, hunk],
			&[b"M\0a\0a\0file\0<Error>\0file\0bb\0\0", header, hunk],
			&[b""],
		] {
			assert_eq!(parse(wrong), None, "{}", String::from_utf8_lossy(&wrong.concat()));
		}
		let mut random = Random(97);
		for _ in 0..5000 {
			let length = random.next() as usize % 60;
			let noise = random.bytes(b"\0\n+- @diff--git a/b,1M", length);
			Changed::parse(&[&list[..], header, &noise].concat());
			Changed::parse(&noise);
		}
	}

	#[test]
	fn parse_test_commit_with_too_much_to_show_keeps_every_name() {
		let line = "x".repeat(1000);
		let count = FileDiff::DISPLAY_LIMIT / 1100;
		let (mut list, mut text) = (Vec::new(), Vec::new());
		for (name, count) in [("a", count), ("b", count), ("c", 1)] {
			list.extend(format!("A\0{name}\0{name}\0\0\0file\0aa\0").into_bytes());
			text
				.extend(format!("diff --git a/{name} b/{name}\n--- /dev/null\n+++ b/{name}\n@@ -0,0 +1,{count} @@\n").bytes());
			text.extend(format!("+{line}\n").repeat(count).bytes());
		}
		let files = Changed::parse(&[list, b"\0".to_vec(), text].concat()).expect("the files");
		assert_eq!(FileDiff::names(&files), ["a", "b", "c"].map(|name| (None, Some(name))));
		assert_eq!(files.iter().filter(|file| file.body == Body::TooLarge).count(), 1);
		assert_eq!(
			files[2].hunks()[0].lines,
			[Line { kind: LineKind::Added, content: line.into(), ends_with_newline: true }]
		);
	}

	#[test]
	fn parse_test_side_that_is_not_there_is_no_conflict() {
		assert!(Side::parse(b"", b"").is_some_and(|side| side.is_none()));
		let conflict = Side::parse(b"conflict*", b"").flatten().expect("a side");
		assert_eq!((conflict.mode, conflict.blob), ("100755", None));
		assert!(Side::parse(b"file", b"").is_none());
	}

	#[test]
	fn changes_in_test_file_of_the_current_change_alone_where_a_renamed_one_says_what_it_was() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("current");
		fs::write(folder.join("old"), "1\n2\n3\n4\n").expect("written");
		sandbox.jj_commit(&folder, "base");
		fs::rename(folder.join("old"), folder.join("new")).expect("renamed");
		fs::write(folder.join("new"), "1\n2\n3\nfour\n").expect("written");
		fs::write(folder.join("base.txt"), "other").expect("written");
		let repository = sandbox.open_jj(&folder);
		let status = smol::block_on(repository.reading(false)).status.expect("a status");
		let renamed = status.files.iter().find(|file| file.path == Path::new("new")).expect("listed");
		let changes = smol::block_on(repository.changes_in(renamed)).expect("changes");
		assert_eq!(FileDiff::names(&changes), [(Some("old"), Some("new"))]);
		assert_eq!(changes[0].hunks().len(), 1);
	}
}
