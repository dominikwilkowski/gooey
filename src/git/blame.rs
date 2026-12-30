use {
	super::{Field, GitError, Person, Repository, Unreadable, Warnings},
	crate::command::{Effect, Invocation},
	std::{
		collections::BTreeMap,
		ffi::{OsStr, OsString},
		ops::RangeInclusive,
		os::unix::ffi::OsStringExt,
		path::Path,
	},
};

/// a commit that some lines of a file come from
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BlamedCommit {
	pub hash: String,
	pub author: Person,
	pub summary: OsString,
	/// the name the file had in that commit, which differs after a rename
	pub path: Vec<u8>,
	/// the commit that had the file before this one changed it, with the name it had there, and nothing where the
	/// file began
	pub previous: Option<(String, Vec<u8>)>,
	/// whether git was told not to look behind it, so that its lines can be older
	pub is_boundary: bool,
}

impl BlamedCommit {
	/// whether this stands for a change that is in no commit yet, which git writes as a hash of zeros
	pub fn is_uncommitted(&self) -> bool {
		self.hash.bytes().all(|digit| digit == b'0')
	}
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BlamedLine {
	/// the place of the commit in the list of commits
	pub commit: usize,
	/// the number of the line in the file as that commit had it, counted from one
	pub original: usize,
	/// without its line feed, and with a carriage return when the file has those
	pub content: Vec<u8>,
}

/// who last changed each line of a file
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Blame {
	/// in the order in which their lines first show up
	pub commits: Vec<BlamedCommit>,
	pub lines: Vec<BlamedLine>,
}

impl Blame {
	/// the form of the answer that is made for programs: a line with the hash and the line numbers, what is known
	/// about the commit when it shows up for the first time, and the line itself behind a tab
	/// with the content as it is, as in a diff, and not as a program of the settings would rewrite it for reading
	const OPTIONS: [&'static str; 4] = ["blame", "--porcelain", "--encoding=UTF-8", "--no-textconv"];

	pub fn parse(output: &[u8]) -> Option<Self> {
		let mut blame = Self::default();
		let mut places = BTreeMap::<String, usize>::new();
		let mut lines = output.split(|byte| *byte == b'\n');
		// the last line of the output ends with a line feed, which leaves one empty piece
		while let Some(header) = lines.next().filter(|header| !header.is_empty()) {
			let mut words = header.split(|byte| *byte == b' ');
			let hash = Field::hash(words.next()?)?;
			let original = Field::number(words.next()?)?;
			let commit = *places.entry(hash.clone()).or_insert_with(|| {
				blame.commits.push(BlamedCommit { hash, ..BlamedCommit::default() });
				blame.commits.len() - 1
			});
			// what follows the header says more about the commit, until the line itself comes behind a tab
			let content = loop {
				let line = lines.next()?;
				if let Some(content) = line.strip_prefix(b"\t") {
					break content;
				}
				let (name, value) = Field::split_once(line, b" ").unwrap_or((line, b""));
				let known = &mut blame.commits[commit];
				match name {
					b"author" => known.author.name = OsString::from_vec(value.to_vec()),
					b"author-mail" => {
						let plain = value.strip_prefix(b"<").and_then(|value| value.strip_suffix(b">"));
						known.author.email = OsString::from_vec(plain.unwrap_or(value).to_vec());
					}
					b"author-time" => known.author.when = Field::seconds(value),
					b"summary" => known.summary = OsString::from_vec(value.to_vec()),
					b"boundary" => known.is_boundary = true,
					b"filename" => known.path = Field::path(value)?,
					b"previous" => {
						let (hash, path) = Field::split_once(value, b" ")?;
						known.previous = Some((Field::hash(hash)?, Field::path(path)?));
					}
					_ => {}
				}
			};
			blame.lines.push(BlamedLine { commit, original, content: content.to_vec() });
		}
		Some(blame)
	}
}

impl Repository {
	/// who last changed each line of a file, as it is in the working copy or as it was in a commit
	pub async fn blame(&self, path: &Path, commit: Option<&OsStr>) -> Result<Blame, GitError> {
		// git runs the content filters of the repository on the working file
		self.check_programs().await?;
		let mut blame = Invocation::git(Effect::Reads, &self.folder, &Blame::OPTIONS);
		if let Some(commit) = commit {
			// this command takes the file for a commit when the word that ends the options stands before them
			blame = blame.hash(&self.resolved(commit).await?)?;
		}
		let output = Self::read(&self.runner, blame.paths([path]), Warnings::AreBesideThePoint).await?;
		Blame::parse(&output).ok_or(GitError::Unreadable(Unreadable::Blame))
	}

	/// who last changed some lines of a file that was made of a commit, up to where its history meets the one of
	/// another commit
	/// the lines are given by their numbers and come in the order of the file, each of them once
	/// a commit that my settings leave out of a blame counts here, or its lines would look unchanged
	pub(super) async fn blame_since(
		&self,
		path: &Path,
		content: &Path,
		lines: impl Iterator<Item = &RangeInclusive<usize>>,
		[tip, other]: [&str; 2],
	) -> Result<Blame, GitError> {
		let options = [&Blame::OPTIONS[..], &["--root"]].concat();
		let blame = Invocation::git(Effect::Reads, &self.folder, &options);
		let blame = blame.option("--ignore-revs-file", "");
		let blame = lines.fold(blame.option("--contents", content), |blame, lines| {
			blame.option("-L", format!("{},{}", lines.start(), lines.end()))
		});
		let blame = blame.hash(tip)?.without(other)?.paths([path]);
		let output = Self::read(&self.runner, blame, Warnings::AreBesideThePoint).await?;
		Blame::parse(&output).ok_or(GitError::Unreadable(Unreadable::Blame))
	}
}

#[cfg(test)]
mod tests {
	use {
		super::Blame,
		crate::{
			command::{Effect, Invocation},
			git::{Body, FileDiff, GitError},
			sandbox::{Random, Sandbox},
		},
		std::{ffi::OsString, fs, path::Path},
	};

	impl Sandbox {
		fn committed_by(&self, folder: &Path, author: &str, subject: &str) {
			self.git(folder, &["add", "--all"]);
			let commit = Invocation::git(Effect::Writes, folder, &["commit", "--quiet"])
				.option("--author", format!("{author} <{author}@example.com>"))
				.option("--message", subject);
			assert!(self.run(commit).succeeded());
		}

		fn blame(&self, folder: &Path, path: &str, commit: Option<&str>) -> Result<Blame, GitError> {
			let commit = commit.map(OsString::from);
			smol::block_on(self.open(folder).blame(Path::new(path), commit.as_deref()))
		}

		/// each line with the subject of the commit it comes from
		fn blamed(&self, folder: &Path, path: &str, commit: Option<&str>) -> Vec<(String, String)> {
			let blame = self.blame(folder, path, commit).expect("a blame");
			let lines = blame.lines.iter().map(|line| {
				let from = &blame.commits[line.commit];
				let subject = if from.is_uncommitted() {
					String::from("not committed")
				} else {
					from.summary.to_string_lossy().into_owned()
				};
				(String::from_utf8_lossy(&line.content).into_owned(), subject)
			});
			lines.collect()
		}
	}

	#[test]
	fn blame_test_each_line_names_the_commit_that_changed_it_last_also_across_a_rename() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("blame");
		fs::write(folder.join("old name"), "one\ntwo\n\tthree with a tab\nfour\n").expect("written");
		sandbox.committed_by(&folder, "first", "first commit");
		fs::write(folder.join("old name"), "one\nTWO\n\tthree with a tab\nfour\n").expect("written");
		sandbox.committed_by(&folder, "second", "second \"commit\" with <signs> & more");
		fs::rename(folder.join("old name"), folder.join("new name")).expect("renamed");
		sandbox.committed_by(&folder, "third", "renamed");
		// and a change that is in no commit, at the end of a file that then ends without a line feed
		fs::write(folder.join("new name"), "one\nTWO\n\tthree with a tab\nfour\nfive").expect("written");
		let expected = [
			("one", "first commit"),
			("TWO", "second \"commit\" with <signs> & more"),
			("\tthree with a tab", "first commit"),
			("four", "first commit"),
			("five", "not committed"),
		];
		let expected = expected.map(|(line, subject)| (String::from(line), String::from(subject)));
		assert_eq!(sandbox.blamed(&folder, "new name", None), expected);
		let blame = sandbox.blame(&folder, "new name", None).expect("a blame");
		let second = blame.commits.iter().find(|commit| commit.author.name == "second").expect("the second author");
		assert_eq!(second.author.email, "second@example.com");
		assert_eq!(second.path, b"old name");
		assert_eq!(second.hash, sandbox.text(&folder, &["rev-parse", "HEAD~1"]));
		assert!(second.author.when.is_some());
		assert_eq!(blame.lines[1].original, 2);
		// the change before it, and none before the commit that began the file
		let first = sandbox.text(&folder, &["rev-parse", "HEAD~2"]);
		assert_eq!(second.previous, Some((first, b"old name".to_vec())));
		assert_eq!(blame.commits[0].previous, None);
		// as the file was one commit earlier, under the name it had then
		assert_eq!(sandbox.blamed(&folder, "old name", Some("HEAD~1")), expected[..4]);
		assert!(sandbox.blame(&folder, "new name", Some("HEAD~1")).is_err());
	}

	#[test]
	fn blame_test_names_and_contents_that_are_easy_to_misread() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("odd");
		let names = ["-dash", "line\nfeed", "caf\u{e9} \u{1f600}", "*", ":(top)magic", "quote\"d", "tab\there"];
		for name in names {
			fs::write(folder.join(name), b"dos\r\nauthor someone else\nfilename other\n\xff\xfe not text\n")
				.expect("written");
		}
		fs::write(folder.join("empty"), b"").expect("written");
		sandbox.committed_by(&folder, "somebody", "odd names");
		for name in names {
			let blame = sandbox.blame(&folder, name, None).unwrap_or_else(|refused| panic!("{name:?}: {refused}"));
			let contents = blame.lines.iter().map(|line| &line.content[..]).collect::<Vec<_>>();
			let expected: [&[u8]; 4] = [b"dos\r", b"author someone else", b"filename other", b"\xff\xfe not text"];
			assert_eq!(contents, expected, "{name:?}");
			assert_eq!(blame.commits.len(), 1, "{name:?}");
			assert_eq!(blame.commits[0].author.name, "somebody", "{name:?}");
			assert_eq!(blame.commits[0].path, name.as_bytes(), "{name:?}");
		}
		assert_eq!(sandbox.blame(&folder, "empty", None), Ok(Blame::default()));
		// no file of the repository, and words that are no commit
		assert!(sandbox.blame(&folder, "nothing of that name", None).is_err());
		fs::write(folder.join("untracked"), b"1\n").expect("written");
		assert!(sandbox.blame(&folder, "untracked", None).is_err());
		for word in ["--output=stolen", "-L1,1", "", "HEAD HEAD", "nothing of that name", "HEAD..HEAD", "^HEAD"] {
			assert!(sandbox.blame(&folder, "empty", Some(word)).is_err(), "{word:?}");
		}
		assert!(!folder.join("stolen").exists());
	}

	#[test]
	fn blame_test_content_is_shown_as_it_is_and_not_as_a_program_rewrites_it() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("converted");
		// my own settings, because the repository would need my word first to name a program
		let settings = "[diff \"loud\"]\n\ttextconv = tr a-z A-Z <\n";
		fs::write(sandbox.root().join("home/.gitconfig"), settings).expect("written");
		fs::write(folder.join(".gitattributes"), "file diff=loud\n").expect("written");
		sandbox.commit(&folder, "file", "quiet\n");
		for commit in [None, Some("HEAD")] {
			let blame = sandbox.blame(&folder, "file", commit).expect("a blame");
			assert_eq!(blame.lines[0].content, b"quiet", "{commit:?}");
		}
	}

	#[test]
	fn parse_test_malformed_and_random_output_never_panics() {
		let mut random = Random(0xb1a3e);
		let alphabet = b"0123456789abcdef \t\t\n\n\"\\author filename";
		for _ in 0..3000 {
			let length = random.next() as usize % 300;
			let _ = Blame::parse(&random.bytes(alphabet, length));
		}
		// a header without its line, a line number that is none, and a name that ends in the middle of an escape
		for output in [
			&b"abc 1 1 1\n"[..],
			b"abc x 1\n\tline\n",
			b"xyz 1 1\n\tline\n",
			b"abc 1 1\nfilename \"a\\\"\n\tline\n",
			b"abc 1 1\nprevious abc\n\tline\n",
			b"abc 1 1\nprevious xyz file\n\tline\n",
		] {
			assert_eq!(Blame::parse(output), None, "{:?}", String::from_utf8_lossy(output));
		}
		assert_eq!(Blame::parse(b""), Some(Blame::default()));
	}

	#[test]
	fn blame_test_every_file_whose_lines_are_shown_says_who_changed_them() {
		let sandbox = Sandbox::new();
		// a generated file well within what is shown line by line, but git says more about a line than it holds
		let content = "0123456789012345678901234567890123456789\n".repeat(100_000);
		assert!(matches!(FileDiff::added(content.as_bytes()).body, Body::Text(_)));
		let folder = sandbox.committed("many lines", &[("file", content.as_bytes())]);
		let blame = sandbox.blame(&folder, "file", None);
		assert_eq!(blame.map(|blame| blame.lines.len()), Ok(100_000));
	}
}
