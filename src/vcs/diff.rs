use {
	super::Field,
	std::{
		ffi::OsString,
		iter::Peekable,
		os::unix::ffi::OsStringExt,
		path::{Path, PathBuf},
	},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LineKind {
	Context,
	Added,
	Removed,
}

/// one line of a hunk as bytes, because a diff may hold any encoding and any line ending
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Line {
	pub kind: LineKind,
	/// the line without its leading marker and without its final line feed
	pub content: Vec<u8>,
	/// false for a last line that has no line feed in the file
	pub ends_with_newline: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hunk {
	pub old_start: usize,
	pub old_count: usize,
	pub new_start: usize,
	pub new_count: usize,
	/// what git prints after the second pair of at signs, usually the enclosing function
	pub heading: Vec<u8>,
	pub lines: Vec<Line>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Body {
	Text(Vec<Hunk>),
	Binary,
	/// the combined diff of a file in conflict, kept as git printed it because it can't be staged in parts
	Conflict(Vec<u8>),
	/// more content than can be shown line by line without filling the memory
	TooLarge,
}

/// the blob on each side of a diff, from which the content with only the picked lines is built
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Blobs {
	/// missing for a file that is new
	pub old: Option<String>,
	/// missing for a file that is deleted
	pub new: Option<String>,
}

/// the changes of one file, parsed from `git diff --full-index`
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileDiff {
	/// everything before the first hunk, kept byte for byte
	pub header: Vec<u8>,
	/// the path on each side, missing for the side that does not exist and when the header names none
	pub old_path: Option<PathBuf>,
	pub new_path: Option<PathBuf>,
	/// the blob on each side, missing when git names none, as for a file whose mode alone changed
	pub blobs: Option<Blobs>,
	pub body: Body,
}

impl FileDiff {
	const BINARY_PROBE: usize = 8000;
	/// above this the app does not split content into lines, because millions of rows would fill the memory
	pub const DISPLAY_LIMIT: usize = 8 * 1024 * 1024;
	/// more lines than this are not shown either, because every line of a diff becomes a row with a life of its own
	pub const LINE_LIMIT: usize = 100_000;

	pub const OPTIONS: [&'static str; 9] = [
		"diff",
		"--no-color",
		"--no-ext-diff",
		"--no-textconv",
		"--full-index",
		// the lines around a change tell how the lines of the file end, whatever my own config says about how many
		// of them to show
		"--unified=3",
		// the prefixes git documents, whatever my own config says, because the paths are read from the header
		"--default-prefix",
		// what happens inside a submodule is shown when it is opened by itself, and its own config stays out of this
		"--ignore-submodules=dirty",
		"--patch",
	];

	/// the same file with a note in place of its lines, when it has more lines than can be shown
	pub(crate) fn within_limits(mut self) -> Self {
		let lines = match &self.body {
			Body::Text(hunks) => hunks.iter().map(|hunk| hunk.lines.len()).sum::<usize>(),
			Body::Conflict(diff) => diff.iter().filter(|byte| **byte == b'\n').count(),
			Body::Binary | Body::TooLarge => 0,
		};
		if lines > Self::LINE_LIMIT {
			self.body = Body::TooLarge;
		}
		self
	}

	/// a file that is too large to show
	pub fn too_large() -> Self {
		Self::without_header(Body::TooLarge)
	}

	/// a section that git did not print, so it has no header, no paths and no blobs
	fn without_header(body: Body) -> Self {
		Self { header: Vec::new(), old_path: None, new_path: None, blobs: None, body }
	}

	/// whether this section is about one of the given paths, which git's own path matching does not promise:
	/// asked for a deleted file, it also prints the files of a folder that took its name
	pub fn touches(&self, paths: &[&Path]) -> bool {
		let known = [&self.old_path, &self.new_path].into_iter().flatten().collect::<Vec<_>>();
		// a section whose paths could not be read is shown, because hiding a change is worse than showing one too many
		known.is_empty() || known.iter().any(|path| paths.contains(&path.as_path()))
	}

	/// what stands in place of the lines of a file that is no text or has too much of it
	pub(crate) fn without_lines(content: &[u8]) -> Option<Body> {
		// the same test git uses: a zero byte near the start means binary
		if content.iter().take(Self::BINARY_PROBE).any(|byte| *byte == 0) {
			Some(Body::Binary)
		} else if content.len() > Self::DISPLAY_LIMIT
			|| content.iter().filter(|byte| **byte == b'\n').count() > Self::LINE_LIMIT
		{
			Some(Body::TooLarge)
		} else {
			None
		}
	}

	/// the diff of a file that is new as a whole, built without git because git has no index entry to compare with
	pub fn added(content: &[u8]) -> Self {
		let body = if let Some(body) = Self::without_lines(content) {
			body
		} else if content.is_empty() {
			Body::Text(Vec::new())
		} else {
			let lines = content.split_inclusive(|byte| *byte == b'\n').map(|line| match line.split_last() {
				Some((b'\n', content)) => Line { kind: LineKind::Added, content: content.to_vec(), ends_with_newline: true },
				_ => Line { kind: LineKind::Added, content: line.to_vec(), ends_with_newline: false },
			});
			let lines = lines.collect::<Vec<_>>();
			Body::Text(vec![Hunk {
				old_start: 0,
				old_count: 0,
				new_start: 1,
				new_count: lines.len(),
				heading: Vec::new(),
				lines,
			}])
		};
		Self::without_header(body)
	}

	/// the files of a diff of any size, of which every one keeps its name
	/// what is too much to show line by line says so in place of its lines: a file with too many lines, and a
	/// file whose section no longer fits into what the files before it left of the limit
	pub fn parse_within_limits(output: &[u8]) -> Option<Vec<Self>> {
		let (mut files, mut room, mut rest) = (Vec::new(), Self::DISPLAY_LIMIT, output);
		while !rest.is_empty() {
			let section = Self::first_section(rest);
			rest = &rest[section.len()..];
			match room.checked_sub(section.len()) {
				Some(left) => {
					room = left;
					let shown = Self::parse(section)?.into_iter();
					files.extend(shown.map(Self::within_limits));
				}
				None => {
					// the lines of a hunk are never looked at, so they fill no memory
					let lines = section.split_inclusive(|byte| *byte == b'\n');
					let header = lines.take_while(|line| !line.starts_with(b"@@"));
					let header = &section[..header.map(<[u8]>::len).sum()];
					let named = Self::parse(header)?.into_iter();
					files.extend(named.map(|file| Self { body: Body::TooLarge, ..file }));
				}
			}
		}
		Some(files)
	}

	/// what a diff says about its first file, which ends where the next line begins a file
	/// no line of a hunk can do that, because each of them starts with the sign of its kind
	fn first_section(output: &[u8]) -> &[u8] {
		let mut lines = output.split_inclusive(|byte| *byte == b'\n');
		let first = lines.next().map_or(0, <[u8]>::len);
		let others = lines.take_while(|line| !line.starts_with(b"diff --"));
		&output[..first + others.map(<[u8]>::len).sum::<usize>()]
	}

	/// the files of a commit as git counts them
	/// a file that became a link, or anything else of another type, comes as two sections of one name, a deleted
	/// file and a new one, and is one file here that holds what git says about both
	pub fn with_type_changes_as_one(files: Vec<Self>) -> Vec<Self> {
		let mut counted = Vec::<Self>::with_capacity(files.len());
		for file in files {
			let is_new_type = |deleted: &mut Self| {
				deleted.old_path.is_some()
					&& deleted.new_path.is_none()
					&& file.old_path.is_none()
					&& file.new_path == deleted.old_path
			};
			let file = match counted.pop_if(is_new_type) {
				Some(deleted) => deleted.followed_by(file),
				None => file,
			};
			counted.push(file);
		}
		counted
	}

	/// the deleted file and the new one of a changed type as one file
	fn followed_by(mut self, new: Self) -> Self {
		self.header.extend(new.header);
		Self {
			header: self.header,
			old_path: self.old_path,
			new_path: new.new_path,
			blobs: self.blobs.zip(new.blobs).map(|(old, new)| Blobs { old: old.old, new: new.new }),
			body: match (self.body, new.body) {
				(Body::Text(mut old), Body::Text(new)) => {
					old.extend(new);
					Body::Text(old)
				}
				// the lines of one side alone would look like the whole change
				(Body::Text(_), unshown) | (unshown, _) => unshown,
			},
		}
	}

	/// a type change and some renames come as more than one file section, so the result is a list
	pub fn parse(output: &[u8]) -> Option<Vec<Self>> {
		// git prints this note for a file in conflict, and the status already lists the file
		let mut lines =
			output.split_inclusive(|byte| *byte == b'\n').filter(|line| !line.starts_with(b"* Unmerged path ")).peekable();
		let mut files = Vec::new();
		while let Some(first) = lines.next() {
			if !first.starts_with(b"diff --") {
				return None;
			}
			let mut file =
				Self { header: first.to_vec(), old_path: None, new_path: None, blobs: None, body: Body::Text(Vec::new()) };
			let combined = first.starts_with(b"diff --cc ");
			while let Some(line) = lines.next_if(|line| !line.starts_with(b"diff --") && !line.starts_with(b"@@")) {
				if let Some(blobs) = line.strip_prefix(b"index ").filter(|_| !combined) {
					file.blobs = Some(Self::blobs(blobs)?);
				}
				if line.starts_with(b"Binary files ") {
					file.body = Body::Binary;
				}
				file.header.extend_from_slice(line);
			}
			(file.old_path, file.new_path) = Self::paths(&file.header);
			if combined {
				let rest = std::iter::from_fn(|| lines.next_if(|line| !line.starts_with(b"diff --")));
				let text = rest.flatten().copied().collect::<Vec<_>>();
				if file.body != Body::Binary {
					file.body = Body::Conflict(text);
				}
			} else {
				let mut hunks = Vec::new();
				while let Some(header) = lines.next_if(|line| line.starts_with(b"@@ ")) {
					hunks.push(Self::hunk(header, &mut lines)?);
				}
				if !hunks.is_empty() {
					file.body = Body::Text(hunks);
				}
			}
			files.push(file);
		}
		Some(files)
	}

	/// the path on each side, read from the header lines that name one
	fn paths(header: &[u8]) -> (Option<PathBuf>, Option<PathBuf>) {
		let path = |bytes: Vec<u8>| PathBuf::from(OsString::from_vec(bytes));
		// git puts a tab after a name with a space in it, for tools that read the lines apart at white space
		let side = |written: &[u8], prefix: &[u8]| {
			let written = written.strip_suffix(b"\t").unwrap_or(written);
			let name = Field::path(written)?;
			(name != b"/dev/null").then(|| name.strip_prefix(prefix).map(|name| path(name.to_vec()))).flatten()
		};
		let (mut old, mut new, mut header_path) = (None, None, None);
		for line in header.split(|byte| *byte == b'\n') {
			if let Some(written) = line.strip_prefix(b"--- ") {
				old = side(written, b"a/");
			} else if let Some(written) = line.strip_prefix(b"+++ ") {
				new = side(written, b"b/");
			} else if let Some(written) = line.strip_prefix(b"rename from ").or_else(|| line.strip_prefix(b"copy from ")) {
				old = Field::path(written).map(path);
			} else if let Some(written) = line.strip_prefix(b"rename to ").or_else(|| line.strip_prefix(b"copy to ")) {
				new = Field::path(written).map(path);
			} else if let Some(written) = line.strip_prefix(b"diff --cc ") {
				header_path = Field::path(written).map(path);
			} else if let Some(both) = line.strip_prefix(b"diff --git ") {
				header_path = Self::same_path_twice(both).map(path);
			}
		}
		let has = |line: &[u8]| header.split(|byte| *byte == b'\n').any(|header_line| header_line.starts_with(line));
		match (old, new) {
			// a section without those lines is about one path: a mode change, a binary file or an empty one
			(None, None) if has(b"new file mode ") => (None, header_path),
			(None, None) if has(b"deleted file mode ") => (header_path, None),
			(None, None) => (header_path.clone(), header_path),
			sides => sides,
		}
	}

	/// the path in `a/path b/path`, which can be split without guessing because both halves are the same
	fn same_path_twice(both: &[u8]) -> Option<Vec<u8>> {
		if both.starts_with(b"\"") {
			let end = both.windows(3).position(|window| window == b"\" \"")?;
			return Field::path(&both[..=end])?.strip_prefix(b"a/").map(<[u8]>::to_vec);
		}
		let half = both.len().checked_sub(1)? / 2;
		let (old, new) = (both.get(..half)?, both.get(half + 1..)?);
		let (old, new) = (old.strip_prefix(b"a/")?, new.strip_prefix(b"b/")?);
		(old == new && both[half] == b' ').then(|| old.to_vec())
	}

	/// `old..new` with an optional file mode after it, where a hash of zeros means the side does not exist
	fn blobs(line: &[u8]) -> Option<Blobs> {
		let hashes = line.split(|byte| byte.is_ascii_whitespace()).next()?;
		let (old, new) = Field::split_once(hashes, b"..")?;
		let blob = |hash: &[u8]| {
			let exists = hash.iter().any(|digit| *digit != b'0');
			Field::hash(hash).map(|hash| exists.then_some(hash))
		};
		Some(Blobs { old: blob(old)?, new: blob(new)? })
	}

	/// the hunk that begins with this line, whose lines are counted, so that nothing in them can end it early
	pub(crate) fn hunk<'output>(
		header: &[u8],
		lines: &mut Peekable<impl Iterator<Item = &'output [u8]>>,
	) -> Option<Hunk> {
		let (ranges, heading) = Field::split_once(header.strip_prefix(b"@@ -")?, b" @@")?;
		let (old, new) = Field::split_once(ranges, b" +")?;
		let (old_start, old_count) = Self::range(old)?;
		let (new_start, new_count) = Self::range(new)?;
		let heading = heading.trim_ascii().to_vec();
		let mut hunk = Hunk { old_start, old_count, new_start, new_count, heading, lines: Vec::new() };
		let (mut old_left, mut new_left) = (old_count, new_count);
		while old_left > 0 || new_left > 0 {
			let line = lines.next()?;
			let (marker, content) = line.split_first()?;
			let kind = match marker {
				b' ' => LineKind::Context,
				b'+' => LineKind::Added,
				b'-' => LineKind::Removed,
				b'\\' => {
					hunk.lines.last_mut()?.ends_with_newline = false;
					continue;
				}
				_ => return None,
			};
			if kind != LineKind::Added {
				old_left = old_left.checked_sub(1)?;
			}
			if kind != LineKind::Removed {
				new_left = new_left.checked_sub(1)?;
			}
			let (content, ends_with_newline) = match content.split_last() {
				Some((b'\n', content)) => (content, true),
				// only the very last line of the output can lack a line feed, and git marks that case itself
				_ => return None,
			};
			hunk.lines.push(Line { kind, content: content.to_vec(), ends_with_newline });
		}
		// the marker for the very last line comes after the counts are used up
		if lines.next_if(|line| line.starts_with(b"\\")).is_some() {
			hunk.lines.last_mut()?.ends_with_newline = false;
		}
		Some(hunk)
	}

	/// `start,count`, where a missing count means one line
	fn range(text: &[u8]) -> Option<(usize, usize)> {
		match Field::split_once(text, b",") {
			Some((start, count)) => Some((Field::number(start)?, Field::number(count)?)),
			None => Some((Field::number(text)?, 1)),
		}
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{Blobs, Body, FileDiff, Hunk, Line, LineKind},
		crate::{
			command::{Effect, Invocation},
			git::{Allowed, Repository, Side},
			sandbox::{Random, Sandbox},
			vcs::Failure,
		},
		std::{
			fs::{self, Permissions},
			iter,
			os::unix::fs::{PermissionsExt, symlink},
			path::{Path, PathBuf},
			sync::Arc,
		},
	};

	impl Sandbox {
		fn diff(&self, folder: &Path, side: Side, path: &str) -> Vec<FileDiff> {
			smol::block_on(self.open(folder).diff(side, &[Path::new(path)])).expect("the diff is readable")
		}

		/// a repository where `file` is committed with `old` and then overwritten with `new`
		fn changed(&self, old: &[u8], new: &[u8]) -> Vec<Hunk> {
			let repository = self.repository("changed");
			fs::write(repository.join("file"), old).expect("write");
			self.git(&repository, &["add", "file"]);
			self.git(&repository, &["commit", "--quiet", "--message=commit"]);
			fs::write(repository.join("file"), new).expect("write");
			match self.diff(&repository, Side::Unstaged, "file").pop().map(|file| file.body) {
				Some(Body::Text(hunks)) => hunks,
				other => panic!("expected one text diff, got {other:?}"),
			}
		}
	}

	impl Line {
		fn new(kind: LineKind, content: &[u8]) -> Self {
			Self { kind, content: content.to_vec(), ends_with_newline: true }
		}

		fn unterminated(kind: LineKind, content: &[u8]) -> Self {
			Self { kind, content: content.to_vec(), ends_with_newline: false }
		}
	}

	#[test]
	fn parse_test_plain_change_with_blob_ids() {
		let sandbox = Sandbox::new();
		let repository = sandbox.repository("plain");
		sandbox.commit(&repository, "file", "one\ntwo\nthree\n");
		fs::write(repository.join("file"), "one\n2\nthree\nfour\n").expect("write");
		let files = sandbox.diff(&repository, Side::Unstaged, "file");
		let expected = Hunk {
			old_start: 1,
			old_count: 3,
			new_start: 1,
			new_count: 4,
			heading: Vec::new(),
			lines: vec![
				Line::new(LineKind::Context, b"one"),
				Line::new(LineKind::Removed, b"two"),
				Line::new(LineKind::Added, b"2"),
				Line::new(LineKind::Context, b"three"),
				Line::new(LineKind::Added, b"four"),
			],
		};
		assert_eq!(files.len(), 1);
		assert_eq!(files[0].body, Body::Text(vec![expected]));
		let blobs = Blobs {
			old: Some(sandbox.text(&repository, &["rev-parse", ":file"])),
			new: Some(sandbox.text(&repository, &["hash-object", "file"])),
		};
		assert_eq!(files[0].blobs, Some(blobs));
		assert!(files[0].header.starts_with(b"diff --git a/file b/file\nindex "));
	}

	#[test]
	fn parse_test_missing_newline_at_the_end_on_either_side() {
		let removed_then_added = |old: Line, new: Line| vec![Line::new(LineKind::Context, b"a"), old, new];
		for (old, new, expected) in [
			(
				&b"a\nb"[..],
				&b"a\nb\n"[..],
				removed_then_added(Line::unterminated(LineKind::Removed, b"b"), Line::new(LineKind::Added, b"b")),
			),
			(
				b"a\nb\n",
				b"a\nb",
				removed_then_added(Line::new(LineKind::Removed, b"b"), Line::unterminated(LineKind::Added, b"b")),
			),
			(
				b"a\nb",
				b"a\nc",
				removed_then_added(Line::unterminated(LineKind::Removed, b"b"), Line::unterminated(LineKind::Added, b"c")),
			),
			(
				b"a",
				b"a\nb",
				vec![
					Line::unterminated(LineKind::Removed, b"a"),
					Line::new(LineKind::Added, b"a"),
					Line::unterminated(LineKind::Added, b"b"),
				],
			),
		] {
			let hunks = Sandbox::new().changed(old, new);
			assert_eq!(hunks.len(), 1);
			assert_eq!(hunks[0].lines, expected, "{old:?} to {new:?}");
		}
	}

	#[test]
	fn parse_test_line_endings_and_encodings_survive_byte_for_byte() {
		let hunks = Sandbox::new()
			.changed(b"dos\r\nmac\rstill mac\nunix\n", b"dos changed\r\nmac\rstill mac\ncaf\xE9 \xFF\xFE\n\r\n");
		let expected = vec![
			Line::new(LineKind::Removed, b"dos\r"),
			Line::new(LineKind::Added, b"dos changed\r"),
			Line::new(LineKind::Context, b"mac\rstill mac"),
			Line::new(LineKind::Removed, b"unix"),
			Line::new(LineKind::Added, b"caf\xE9 \xFF\xFE"),
			Line::new(LineKind::Added, b"\r"),
		];
		assert_eq!(hunks[0].lines, expected);
	}

	#[test]
	fn parse_test_content_that_looks_like_diff_syntax() {
		let tricky: [&[u8]; 9] = [
			b"diff --git a/x b/x",
			b"@@ -1,2 +1,2 @@ fake",
			b"\\ No newline at end of file",
			b"--- a/file",
			b"+++ b/file",
			b"",
			b" ",
			b"+",
			b"-",
		];
		let mut new = tricky.join(&b'\n');
		new.push(b'\n');
		let hunks = Sandbox::new().changed(b"", &new);
		let expected = tricky.map(|line| Line::new(LineKind::Added, line));
		assert_eq!(hunks.len(), 1);
		assert_eq!(hunks[0].lines, expected);
	}

	#[test]
	fn parse_test_binary_empty_deleted_and_mode_changes() {
		let sandbox = Sandbox::new();
		let repository = sandbox.repository("kinds");
		for (file, content) in [("binary", &b"\0\x01\x02"[..]), ("deleted", b"gone\n"), ("mode", b"same\n")] {
			fs::write(repository.join(file), content).expect("write");
		}
		sandbox.git(&repository, &["add", "--all"]);
		sandbox.git(&repository, &["commit", "--quiet", "--message=commit"]);
		fs::write(repository.join("binary"), b"\0\x03").expect("write");
		fs::remove_file(repository.join("deleted")).expect("remove");
		fs::set_permissions(repository.join("mode"), Permissions::from_mode(0o755)).expect("chmod");
		fs::write(repository.join("empty"), b"").expect("write");
		sandbox.git(&repository, &["add", "empty"]);

		let binary = sandbox.diff(&repository, Side::Unstaged, "binary");
		assert_eq!(binary[0].body, Body::Binary);

		let deleted = sandbox.diff(&repository, Side::Unstaged, "deleted");
		let Body::Text(hunks) = &deleted[0].body else { panic!("a deleted text file has a hunk") };
		assert_eq!(hunks[0].lines, [Line::new(LineKind::Removed, b"gone")]);
		let blobs = deleted[0].blobs.as_ref().expect("git names the blobs of a deleted file");
		assert_eq!((blobs.old.is_some(), &blobs.new), (true, &None));

		let mode = sandbox.diff(&repository, Side::Unstaged, "mode");
		assert_eq!(mode[0].body, Body::Text(Vec::new()));
		assert_eq!(mode[0].blobs, None, "a mode change names no blobs, which is not the same as a missing file");
		assert!(mode[0].header.windows(15).any(|window| window == b"new mode 100755"));

		let empty = sandbox.diff(&repository, Side::Staged, "empty");
		assert_eq!(empty[0].body, Body::Text(Vec::new()));
		let blobs = empty[0].blobs.as_ref().expect("git names the blobs of an added file");
		assert_eq!((&blobs.old, blobs.new.is_some()), (&None, true));
		assert_eq!(sandbox.diff(&repository, Side::Staged, "mode"), [], "nothing is staged for this file");
	}

	#[test]
	fn parse_test_type_change_comes_as_two_sections() {
		let sandbox = Sandbox::new();
		let repository = sandbox.repository("typechange");
		sandbox.commit(&repository, "file", "content\n");
		fs::remove_file(repository.join("file")).expect("remove");
		symlink("target", repository.join("file")).expect("symlink");
		let files = sandbox.diff(&repository, Side::Unstaged, "file");
		assert_eq!(files.len(), 2);
		let Body::Text(link) = &files[1].body else { panic!("a symlink is shown as text") };
		assert_eq!(link[0].lines, [Line::unterminated(LineKind::Added, b"target")]);
	}

	#[test]
	fn parse_test_rename_with_a_change_is_one_section() {
		let sandbox = Sandbox::new();
		let repository = sandbox.repository("rename");
		sandbox.commit(&repository, "old name", "one\ntwo\nthree\nfour\nfive\nsix\n");
		sandbox.git(&repository, &["mv", "--", "old name", "-new name ünï"]);
		fs::write(repository.join("-new name ünï"), "one\ntwo\nthree\nfour\nfive\n6\n").expect("write");
		sandbox.git(&repository, &["add", "--all"]);
		let files = smol::block_on(
			sandbox.open(&repository).diff(Side::Staged, &[Path::new("old name"), Path::new("-new name ünï")]),
		);
		let files = files.expect("the diff is readable");
		assert_eq!(files.len(), 1);
		assert!(files[0].header.windows(20).any(|window| window == b"rename from old name"));
		let Body::Text(hunks) = &files[0].body else { panic!("text") };
		assert_eq!(hunks[0].lines[3..], [Line::new(LineKind::Removed, b"six"), Line::new(LineKind::Added, b"6")]);
	}

	#[test]
	fn parse_test_file_in_conflict_is_kept_as_git_printed_it() {
		let sandbox = Sandbox::new();
		let repository = sandbox.repository("conflict");
		sandbox.commit(&repository, "file", "base\n");
		sandbox.git(&repository, &["switch", "--quiet", "--create", "other"]);
		sandbox.commit(&repository, "file", "theirs\n");
		sandbox.git(&repository, &["switch", "--quiet", "main"]);
		sandbox.commit(&repository, "file", "ours\n");
		sandbox.run(Invocation::git(Effect::Writes, &repository, &["merge", "other"]));
		let files = sandbox.diff(&repository, Side::Unstaged, "file");
		let [FileDiff { body: Body::Conflict(text), blobs: None, .. }] = &files[..] else {
			panic!("expected one conflict section, got {files:?}");
		};
		assert!(
			text.starts_with(b"@@@ ") && text.windows(8).any(|window| window == b"++<<<<<<"),
			"{}",
			String::from_utf8_lossy(text)
		);
	}

	#[test]
	fn parse_test_every_kind_of_conflict_is_readable_on_both_sides() {
		let sandbox = Sandbox::new();
		let repository = sandbox.repository("conflicts");
		for file in ["both", "gone here", "gone there"] {
			sandbox.commit(&repository, file, "base\n");
		}
		sandbox.git(&repository, &["switch", "--quiet", "--create", "other"]);
		sandbox.commit(&repository, "both", "theirs\n");
		sandbox.commit(&repository, "gone here", "theirs\n");
		sandbox.git(&repository, &["rm", "--quiet", "gone there"]);
		sandbox.commit(&repository, "clean", "theirs\n");
		sandbox.git(&repository, &["switch", "--quiet", "main"]);
		sandbox.commit(&repository, "both", "ours\n");
		sandbox.git(&repository, &["rm", "--quiet", "gone here"]);
		sandbox.commit(&repository, "gone there", "ours\n");
		sandbox.run(Invocation::git(Effect::Writes, &repository, &["merge", "other"]));
		fs::write(repository.join("unrelated"), "new\n").expect("write");
		sandbox.git(&repository, &["add", "unrelated"]);
		for side in [Side::Unstaged, Side::Staged] {
			for file in ["both", "gone here", "gone there"] {
				let files = smol::block_on(sandbox.open(&repository).diff(side, &[Path::new(file)]));
				assert!(files.is_ok(), "{file} on the {side:?} side: {files:?}");
			}
			let all =
				smol::block_on(sandbox.open(&repository).diff(side, &[])).expect("one conflict must not hide the other files");
			if side == Side::Staged {
				assert!(all.iter().any(|file| file.header.starts_with(b"diff --git a/unrelated b/unrelated")), "{all:?}");
			}
		}
	}

	#[test]
	fn parse_test_my_own_diff_settings_do_not_change_the_shape() {
		let sandbox = Sandbox::new();
		let repository = sandbox.repository("settings");
		sandbox.commit(&repository, "file", "one\n\nthree\n");
		for (name, value) in [
			("diff.suppressBlankEmpty", "true"),
			("diff.noprefix", "true"),
			("diff.mnemonicPrefix", "true"),
			("diff.srcPrefix", "old/"),
			("diff.dstPrefix", "new/"),
			("diff.submodule", "log"),
			("diff.external", "false"),
			("color.ui", "always"),
		] {
			sandbox.run(Invocation::git(Effect::Writes, &repository, &["config"]).option(name, value));
		}
		fs::write(repository.join("file"), "one\n\n3\n").expect("write");
		// the repository names a program now, which needs my permission, and even with it the diff keeps its shape
		let open =
			|allowed: &[Allowed]| smol::block_on(Repository::open(&repository, Arc::clone(sandbox.runner()), allowed));
		let Err(Failure::NamesPrograms(asked)) = open(&[]) else { panic!("an external diff program needs permission") };
		let allowed = open(std::slice::from_ref(&asked)).expect("what was allowed opens");
		let files = smol::block_on(allowed.diff(Side::Unstaged, &[Path::new("file")])).expect("the diff is readable");
		assert!(
			files[0].header.starts_with(b"diff --git a/file b/file\n"),
			"{}",
			String::from_utf8_lossy(&files[0].header)
		);
		let Body::Text(hunks) = &files[0].body else { panic!("text") };
		let expected = [
			Line::new(LineKind::Context, b"one"),
			Line::new(LineKind::Context, b""),
			Line::new(LineKind::Removed, b"three"),
			Line::new(LineKind::Added, b"3"),
		];
		assert_eq!(hunks[0].lines, expected);
	}

	#[test]
	fn parse_test_conflict_note_never_ends_up_inside_another_section() {
		let note = "* Unmerged path conflicted\n";
		let mode = "diff --git a/m b/m\nold mode 100644\nnew mode 100755\n";
		let binary = "diff --git a/b b/b\nindex 12ab..34cd 100644\nBinary files a/b and b/b differ\n";
		let combined = "diff --cc c\nindex 12ab,34cd..56ef\n--- a/c\n+++ b/c\n@@@ -1,1 -1,1 +1,5 @@@\n++<<<<<<< HEAD\n";
		let with_notes = format!("{note}{mode}{note}{binary}{note}{combined}{note}");
		let without_notes = format!("{mode}{binary}{combined}");
		let files = FileDiff::parse(with_notes.as_bytes()).expect("readable");
		assert_eq!(files.len(), 3);
		assert_eq!(Some(files), FileDiff::parse(without_notes.as_bytes()));
	}

	#[test]
	fn untracked_diff_test_content_is_shown_exactly_whatever_the_name() {
		let sandbox = Sandbox::new();
		let repository = sandbox.repository("untracked");
		for (name, content, expected) in [
			("-", &b"dash\n"[..], vec![Line::new(LineKind::Added, b"dash")]),
			("-new file", b"one\ntwo\n", vec![Line::new(LineKind::Added, b"one"), Line::new(LineKind::Added, b"two")]),
			(
				"\u{fc}n\u{ef} c\u{f6}d\u{e9}",
				b"dos\r\ncaf\xE9\n",
				vec![Line::new(LineKind::Added, b"dos\r"), Line::new(LineKind::Added, b"caf\xE9")],
			),
			(
				"no newline",
				b"one\ntwo",
				vec![Line::new(LineKind::Added, b"one"), Line::unterminated(LineKind::Added, b"two")],
			),
		] {
			fs::write(repository.join(name), content).expect("write");
			let diff = smol::block_on(sandbox.open(&repository).untracked_diff(Path::new(name))).expect("readable");
			let Body::Text(hunks) = &diff.body else { panic!("{name} is text") };
			assert_eq!(hunks[0].lines, expected, "{name}");
			assert_eq!((hunks[0].old_count, hunks[0].new_start, hunks[0].new_count), (0, 1, expected.len()), "{name}");
		}
	}

	#[test]
	fn untracked_diff_test_empty_binary_linked_and_unreadable_files() {
		let sandbox = Sandbox::new();
		let repository = sandbox.repository("untracked");
		let diff = |name: &str| smol::block_on(sandbox.open(&repository).untracked_diff(Path::new(name)));
		fs::write(repository.join("empty"), b"").expect("write");
		assert_eq!(diff("empty").map(|file| file.body), Ok(Body::Text(Vec::new())));
		fs::write(repository.join("binary"), b"\x89PNG\r\n\0\0data").expect("write");
		assert_eq!(diff("binary").map(|file| file.body), Ok(Body::Binary));
		// a file with a hole instead of data, so the test needs no disk space
		let huge = fs::File::create(repository.join("huge")).expect("create");
		huge.set_len(FileDiff::DISPLAY_LIMIT as u64 + 1).expect("sparse file");
		assert_eq!(diff("huge").map(|file| file.body), Ok(Body::TooLarge));

		// a link to a folder that holds a file called null must show the link, never that other file
		fs::create_dir(repository.join("folder")).expect("folder");
		fs::write(repository.join("folder/null"), b"content of another file\n").expect("write");
		symlink("folder", repository.join("link to folder")).expect("symlink");
		symlink("missing target", repository.join("dangling link")).expect("symlink");
		for (link, target) in [("link to folder", &b"folder"[..]), ("dangling link", b"missing target")] {
			let Ok(Body::Text(hunks)) = diff(link).map(|file| file.body) else { panic!("{link} is shown as text") };
			assert_eq!(hunks[0].lines, [Line::unterminated(LineKind::Added, target)], "{link}");
		}

		// git lists a repository inside the repository as one untracked entry, and that entry is a folder
		sandbox.repository("untracked/nested");
		for unreadable in ["nested", "nested/", "folder", "does not exist"] {
			assert!(matches!(diff(unreadable), Err(Failure::FileUnreadable(_))), "{unreadable}: {:?}", diff(unreadable));
		}
	}

	#[test]
	fn parse_test_every_section_knows_its_paths_whatever_the_name() {
		let sandbox = Sandbox::new();
		let repository = sandbox.repository("paths");
		let names =
			["plain", "with space", "tab\there", "line\nbreak", "quote\"d", "back\\slash", "ünï cödé", "a b/c d", " b/x"];
		fs::create_dir(repository.join("a b")).expect("folder");
		fs::create_dir(repository.join(" b")).expect("folder");
		for name in names {
			fs::write(repository.join(name), "old\n").expect("write");
		}
		sandbox.git(&repository, &["add", "--all"]);
		sandbox.git(&repository, &["commit", "--quiet", "--message=commit"]);
		for name in names {
			fs::write(repository.join(name), "new\n").expect("write");
		}
		let files = smol::block_on(sandbox.open(&repository).diff(Side::Unstaged, &[])).expect("readable");
		let mut paths = files.iter().map(|file| (file.old_path.clone(), file.new_path.clone())).collect::<Vec<_>>();
		let mut expected = names.map(|name| (Some(PathBuf::from(name)), Some(PathBuf::from(name)))).to_vec();
		paths.sort();
		expected.sort();
		assert_eq!(paths, expected);
		for name in names {
			assert_eq!(sandbox.diff(&repository, Side::Unstaged, name).len(), 1, "{name:?}");
		}
	}

	#[test]
	fn parse_test_paths_of_sections_without_content_lines() {
		let sandbox = Sandbox::new();
		let repository = sandbox.repository("kinds");
		for (file, content) in
			[("mode change", &b"same\n"[..]), ("bin ary", b"\0\x01"), ("renamed from", b"some text that is long enough\n")]
		{
			fs::write(repository.join(file), content).expect("write");
		}
		sandbox.git(&repository, &["add", "--all"]);
		sandbox.git(&repository, &["commit", "--quiet", "--message=commit"]);
		fs::set_permissions(repository.join("mode change"), Permissions::from_mode(0o755)).expect("chmod");
		fs::write(repository.join("bin ary"), b"\0\x02").expect("write");
		sandbox.git(&repository, &["mv", "renamed from", "renamed\tto"]);
		fs::write(repository.join("empty added"), b"").expect("write");
		sandbox.git(&repository, &["add", "--all"]);
		let files = smol::block_on(sandbox.open(&repository).diff(Side::Staged, &[])).expect("readable");
		let mut paths = files
			.iter()
			.map(|file| (file.old_path.as_deref().and_then(Path::to_str), file.new_path.as_deref().and_then(Path::to_str)))
			.collect::<Vec<_>>();
		paths.sort();
		let expected = [
			(None, Some("empty added")),
			(Some("bin ary"), Some("bin ary")),
			(Some("mode change"), Some("mode change")),
			(Some("renamed from"), Some("renamed\tto")),
		];
		assert_eq!(paths, expected);
	}

	#[test]
	fn untracked_diff_test_folder_that_became_a_link_never_leads_outside() {
		let sandbox = Sandbox::new();
		let repository = sandbox.repository("inside");
		let outside = sandbox.root().join("outside");
		fs::create_dir(&outside).expect("folder");
		fs::write(outside.join("file"), "a secret of another folder\n").expect("write");
		// the file list showed dir/file, and before the click the folder was swapped for a link
		symlink(&outside, repository.join("dir")).expect("symlink");
		let diff = smol::block_on(sandbox.open(&repository).untracked_diff(Path::new("dir/file")));
		assert!(matches!(diff, Err(Failure::FileUnreadable(_))), "{diff:?}");
		for climbing in ["../outside/file", "/etc/hosts", "dir/../../outside/file"] {
			let diff = smol::block_on(sandbox.open(&repository).untracked_diff(Path::new(climbing)));
			assert!(matches!(diff, Err(Failure::FileUnreadable(_))), "{climbing}: {diff:?}");
		}
	}

	#[test]
	fn untracked_diff_test_pipe_is_refused_instead_of_read_forever() {
		let sandbox = Sandbox::new();
		let repository = sandbox.repository("pipe");
		let made = std::process::Command::new("mkfifo").arg(repository.join("pipe")).status().expect("mkfifo runs");
		assert!(made.success());
		let diff = smol::block_on(sandbox.open(&repository).untracked_diff(Path::new("pipe")));
		assert!(matches!(diff, Err(Failure::FileUnreadable(_))), "{diff:?}");
	}

	#[test]
	fn diff_test_too_many_short_lines_are_not_turned_into_rows() {
		let sandbox = Sandbox::new();
		let repository = sandbox.repository("many lines");
		sandbox.commit(&repository, "file", "small\n");
		// far below the limit in bytes, and still a row for every line
		fs::write(repository.join("file"), "\n".repeat(FileDiff::LINE_LIMIT + 1)).expect("write");
		fs::write(repository.join("untracked"), "\n".repeat(FileDiff::LINE_LIMIT + 1)).expect("write");
		let files = sandbox.diff(&repository, Side::Unstaged, "file");
		assert_eq!(files.iter().map(|file| &file.body).collect::<Vec<_>>(), [&Body::TooLarge]);
		// the name stays, so the file can still be staged as a whole
		assert_eq!(files[0].new_path.as_deref(), Some(Path::new("file")));
		let untracked = smol::block_on(sandbox.open(&repository).untracked_diff(Path::new("untracked")));
		assert_eq!(untracked.expect("readable").body, Body::TooLarge);
		fs::write(repository.join("file"), "\n".repeat(FileDiff::LINE_LIMIT - 1)).expect("write");
		let files = sandbox.diff(&repository, Side::Unstaged, "file");
		assert!(matches!(files[0].body, Body::Text(_)));
	}

	#[test]
	fn diff_test_too_much_to_show_is_said_instead_of_filling_the_memory() {
		let sandbox = Sandbox::new();
		let repository = sandbox.repository("large");
		sandbox.commit(&repository, "file", "small\n");
		fs::write(repository.join("file"), "\n".repeat(FileDiff::DISPLAY_LIMIT)).expect("write");
		let files = sandbox.diff(&repository, Side::Unstaged, "file");
		assert_eq!(files.iter().map(|file| &file.body).collect::<Vec<_>>(), [&Body::TooLarge]);
		fs::write(repository.join("untracked"), "\n".repeat(FileDiff::DISPLAY_LIMIT + 1)).expect("write");
		let untracked = smol::block_on(sandbox.open(&repository).untracked_diff(Path::new("untracked"))).expect("readable");
		assert_eq!(untracked.body, Body::TooLarge);
	}

	#[test]
	fn parse_test_many_hunks_in_a_large_file() {
		let old = (0..60_000).map(|number| format!("line {number}\n")).collect::<String>();
		let new = (0..60_000)
			.map(|number| if number % 100 == 0 { format!("changed {number}\n") } else { format!("line {number}\n") })
			.collect::<String>();
		let hunks = Sandbox::new().changed(old.as_bytes(), new.as_bytes());
		assert_eq!(hunks.len(), 600);
		let added = hunks.iter().flat_map(|hunk| &hunk.lines).filter(|line| line.kind == LineKind::Added).count();
		assert_eq!(added, 600);
		assert!(hunks.iter().all(|hunk| hunk.lines.len() == hunk.old_count + 1 && hunk.old_count == hunk.new_count));
	}

	#[test]
	fn parse_test_malformed_output_is_refused() {
		let header = "diff --git a/f b/f\nindex 1234abc..5678def 100644\n--- a/f\n+++ b/f\n";
		for body in [
			"@@ -1,2 +1,2 @@\n one\n",
			"@@ -1 +1 @@\n-one\n",
			"@@ -1 +1 @@\n-one\n+two",
			"@@ -1 +1 @@\n-one\n?two\n",
			"@@ -1 +1 @@\n\n",
			"@@ -1 +1 @@\n\\ No newline at end of file\n",
			"@@ -1 +1\n-one\n+two\n",
			"@@ -x +1 @@\n-one\n+two\n",
			"@@ -1,99999999999999999999999 +1 @@\n-one\n+two\n",
			"@@ -0,0 +1 @@\n+one\n+two\n",
		] {
			assert_eq!(FileDiff::parse(format!("{header}{body}").as_bytes()), None, "{body:?}");
		}
		for output in
			["garbage\n", "@@ -1 +1 @@\n-a\n+b\n", "diff --git a/f b/f\nindex zz..11\n", "diff --git a/f b/f\nindex 1234\n"]
		{
			assert_eq!(FileDiff::parse(output.as_bytes()), None, "{output:?}");
		}
		assert_eq!(FileDiff::parse(b""), Some(Vec::new()));
	}

	#[test]
	fn parse_test_random_and_cut_off_output_never_panics() {
		let real = b"diff --git a/f b/f\nindex 1234abc..5678def 100644\n--- a/f\n+++ b/f\n@@ -1,3 +1,3 @@ heading\n one\n-two\n\\ No newline at end of file\n+2\n three\n* Unmerged path u\ndiff --cc g\nindex 1,2..3\n@@@ -1,1 -1,1 +1,5 @@@\n++x\ndiff --git a/h b/h\nBinary files a/h and b/h differ\n";
		assert_eq!(FileDiff::parse(real).map(|files| files.len()), Some(3));
		for length in 0..real.len() {
			FileDiff::parse(&real[..length]);
		}
		let mut random = Random(11);
		for _ in 0..5000 {
			let mut damaged = real.to_vec();
			for _ in 0..=random.next() % 4 {
				let position = random.next() as usize % damaged.len();
				damaged[position] = random.next() as u8;
			}
			FileDiff::parse(&damaged);
			let length = random.next() as usize % 150;
			FileDiff::parse(&random.bytes(b"dif --gtcindex@ +-,.0123456789\\\n\n\n ", length));
		}
	}

	#[test]
	fn within_limits_test_file_in_conflict_with_more_lines_than_can_be_shown() {
		let lines = |count: usize| FileDiff::without_header(Body::Conflict(b"+ line\n".repeat(count)));
		assert_eq!(lines(FileDiff::LINE_LIMIT + 1).within_limits().body, Body::TooLarge);
		assert!(matches!(lines(FileDiff::LINE_LIMIT).within_limits().body, Body::Conflict(_)));
	}

	impl FileDiff {
		/// a new file as git prints it, in exactly this many bytes
		fn printed(name: &str, bytes: usize) -> Vec<u8> {
			let count = (bytes / 1024).max(1);
			let mut printed = format!(
				"diff --git a/{name} b/{name}\nnew file mode 100644\nindex 0000000..1234567\n--- /dev/null\n+++ b/{name}\n@@ -0,0 +1,{count} @@\n"
			)
			.into_bytes();
			let room = bytes - printed.len();
			for line in 0..count {
				// the last line takes what the others leave
				let length = match line + 1 == count {
					true => room - (count - 1) * (room / count),
					false => room / count,
				};
				printed.push(b'+');
				printed.extend(iter::repeat_n(b'x', length - 2));
				printed.push(b'\n');
			}
			assert_eq!(printed.len(), bytes);
			printed
		}

		/// the name of each file of a diff, and whether its lines are there
		fn names_and_lines(diff: &[u8]) -> Vec<(String, bool)> {
			let files = Self::parse_within_limits(diff).expect("a readable diff");
			let files = files.iter().map(|file| {
				let name = file.new_path.as_deref().map(Path::to_string_lossy);
				let has_lines = match &file.body {
					Body::Text(hunks) => !hunks.is_empty(),
					Body::TooLarge => false,
					other => panic!("neither lines nor too large: {other:?}"),
				};
				(name.unwrap_or_default().into_owned(), has_lines)
			});
			files.collect()
		}
	}

	#[test]
	fn parse_within_limits_test_file_beyond_the_limit_keeps_its_name_between_files_that_keep_their_lines() {
		let diff = [
			FileDiff::printed("before", 200),
			FileDiff::printed("huge", FileDiff::DISPLAY_LIMIT + 1),
			FileDiff::printed("after", 200),
		]
		.concat();
		assert_eq!(
			FileDiff::names_and_lines(&diff),
			[(String::from("before"), true), (String::from("huge"), false), (String::from("after"), true)]
		);
		// what git says about the file besides its lines is all there
		let files = FileDiff::parse_within_limits(&diff).expect("a readable diff");
		assert_eq!(
			String::from_utf8_lossy(&files[1].header),
			"diff --git a/huge b/huge\nnew file mode 100644\nindex 0000000..1234567\n--- /dev/null\n+++ b/huge\n"
		);
		assert_eq!(files[1].old_path, None);
		let blobs = Blobs { old: None, new: Some(String::from("1234567")) };
		assert_eq!(files[1].blobs, Some(blobs));
	}

	#[test]
	fn parse_within_limits_test_limit_is_met_exactly_and_holds_for_all_files_together() {
		let limit = FileDiff::DISPLAY_LIMIT;
		assert_eq!(FileDiff::names_and_lines(&FileDiff::printed("whole", limit)), [(String::from("whole"), true)]);
		// two halves fill what can be shown, and nothing fits behind them, however small it is
		let diff = [
			FileDiff::printed("half", limit / 2),
			FileDiff::printed("other half", limit / 2),
			FileDiff::printed("small", 200),
		]
		.concat();
		assert_eq!(
			FileDiff::names_and_lines(&diff),
			[(String::from("half"), true), (String::from("other half"), true), (String::from("small"), false)]
		);
		// a file that doesn't fit takes no room from the ones behind it
		let diff =
			[FileDiff::printed("most", limit - 300), FileDiff::printed("large", 400), FileDiff::printed("small", 200)]
				.concat();
		assert_eq!(
			FileDiff::names_and_lines(&diff),
			[(String::from("most"), true), (String::from("large"), false), (String::from("small"), true)]
		);
	}

	#[test]
	fn parse_within_limits_test_lines_of_a_file_beyond_the_limit_are_never_read() {
		// a line that no hunk can hold, which a reader of the lines would stumble over
		let unreadable = &b"neither added nor removed\n"[..];
		let small = [&FileDiff::printed("small", 200), unreadable].concat();
		assert_eq!(FileDiff::parse_within_limits(&small), None);
		let huge = FileDiff::printed("huge", FileDiff::DISPLAY_LIMIT + 1);
		let diff = [&huge, unreadable, &FileDiff::printed("after", 200)].concat();
		assert_eq!(FileDiff::names_and_lines(&diff), [(String::from("huge"), false), (String::from("after"), true)]);
	}

	#[test]
	fn parse_within_limits_test_damaged_and_cut_off_output_is_read_or_refused_as_by_parse() {
		let real = b"diff --git a/f b/f\nindex 1234abc..5678def 100644\n--- a/f\n+++ b/f\n@@ -1,3 +1,3 @@ heading\n one\n-two\n\\ No newline at end of file\n+2\n three\n* Unmerged path u\ndiff --cc g\nindex 1,2..3\n@@@ -1,1 -1,1 +1,5 @@@\n++x\ndiff --git a/h b/h\nBinary files a/h and b/h differ\n";
		let whole = |output: &[u8]| {
			let files = FileDiff::parse(output)?.into_iter();
			Some(files.map(FileDiff::within_limits).collect::<Vec<_>>())
		};
		assert_eq!(FileDiff::parse_within_limits(real).map(|files| files.len()), Some(3));
		for length in 0..=real.len() {
			let cut = &real[..length];
			assert_eq!(FileDiff::parse_within_limits(cut), whole(cut), "{length}");
		}
		let mut random = Random(13);
		for _ in 0..5000 {
			let mut damaged = real.to_vec();
			for _ in 0..=random.next() % 4 {
				let position = random.next() as usize % damaged.len();
				damaged[position] = random.next() as u8;
			}
			assert_eq!(FileDiff::parse_within_limits(&damaged), whole(&damaged), "{:?}", String::from_utf8_lossy(&damaged));
			let length = random.next() as usize % 150;
			let noise = random.bytes(b"dif --gtcindex@ +-,.0123456789\\\n\n\n ", length);
			assert_eq!(FileDiff::parse_within_limits(&noise), whole(&noise));
		}
		// more than can be shown, and no diff at all
		let noise = b"garbage\n".repeat(FileDiff::DISPLAY_LIMIT / 8 + 1);
		assert_eq!(FileDiff::parse_within_limits(&noise), None);
	}

	impl FileDiff {
		/// what git prints for a file that is gone, with its one line or as a file that is no text
		fn printed_deleted(name: &str, is_text: bool) -> String {
			let content = match is_text {
				true => format!("--- a/{name}\n+++ /dev/null\n@@ -1 +0,0 @@\n-old\n"),
				false => format!("Binary files a/{name} and /dev/null differ\n"),
			};
			format!("diff --git a/{name} b/{name}\ndeleted file mode 100644\nindex 1234567..0000000\n{content}")
		}

		/// what git prints for a new link
		fn printed_link(name: &str) -> String {
			format!(
				"diff --git a/{name} b/{name}\nnew file mode 120000\nindex 0000000..89abcde\n--- /dev/null\n+++ b/{name}\n@@ -0,0 +1 @@\n+new\n\\ No newline at end of file\n"
			)
		}

		/// the old and the new name of each file that git counts in a diff
		fn counted(diff: &str) -> Vec<(Option<PathBuf>, Option<PathBuf>)> {
			let files = Self::parse(diff.as_bytes()).expect("a readable diff");
			let files = Self::with_type_changes_as_one(files).into_iter();
			files.map(|file| (file.old_path, file.new_path)).collect()
		}
	}

	#[test]
	fn with_type_changes_as_one_test_only_a_deleted_file_right_before_a_new_one_of_its_name_is_one_file() {
		let (deleted, link) = (FileDiff::printed_deleted, FileDiff::printed_link);
		let path = |name: &str| Some(PathBuf::from(name));
		assert_eq!(FileDiff::counted(&[deleted("a", true), link("a")].concat()), [(path("a"), path("a"))]);
		assert_eq!(FileDiff::counted(&[deleted("a", true), link("b")].concat()), [(path("a"), None), (None, path("b"))]);
		// git never prints them the other way around, and if it did, they would not be one change
		assert_eq!(FileDiff::counted(&[link("a"), deleted("a", true)].concat()), [(None, path("a")), (path("a"), None)]);
		assert_eq!(
			FileDiff::counted(&[deleted("a", true), link("a"), link("a")].concat()),
			[(path("a"), path("a")), (None, path("a"))]
		);
		// a file that is gone and then there again as itself is nothing git prints, and no change of type
		let again = "diff --git a/a b/a\n--- a/a\n+++ b/a\n@@ -1 +1 @@\n-old\n+new\n";
		assert_eq!(
			FileDiff::counted(&[&deleted("a", true)[..], again].concat()),
			[(path("a"), None), (path("a"), path("a"))]
		);
		// two sections that name no file are not one file
		let nameless = vec![FileDiff::too_large(), FileDiff::too_large()];
		assert_eq!(FileDiff::with_type_changes_as_one(nameless).len(), 2);
	}

	#[test]
	fn with_type_changes_as_one_test_one_file_holds_what_git_says_about_both_halves() {
		let (deleted, link) = (FileDiff::printed_deleted("a", true), FileDiff::printed_link("a"));
		let halves = FileDiff::parse([&deleted[..], &link].concat().as_bytes()).expect("readable");
		let one = FileDiff::with_type_changes_as_one(halves.clone());
		assert_eq!(one.len(), 1);
		assert_eq!(one[0].header, [&halves[0].header[..], &halves[1].header].concat());
		let blobs = Blobs { old: Some(String::from("1234567")), new: Some(String::from("89abcde")) };
		assert_eq!(one[0].blobs, Some(blobs));
		let (Body::Text(old), Body::Text(new)) = (&halves[0].body, &halves[1].body) else { panic!("both halves are text") };
		assert_eq!(one[0].body, Body::Text([&old[..], new].concat()));
		assert_eq!(new[0].lines, [Line::unterminated(LineKind::Added, b"new")]);
		// lines of one half alone would look like all that changed, so a half without lines leaves none
		let binary = FileDiff::printed_deleted("a", false);
		let halves = FileDiff::parse([&binary[..], &link].concat().as_bytes()).expect("readable");
		let one = FileDiff::with_type_changes_as_one(halves);
		assert_eq!(one.len(), 1);
		assert_eq!(one[0].body, Body::Binary);
		let mut halves = FileDiff::parse([&deleted[..], &link].concat().as_bytes()).expect("readable");
		halves[1].body = Body::TooLarge;
		let one = FileDiff::with_type_changes_as_one(halves);
		assert_eq!(one[0].body, Body::TooLarge);
	}
}
