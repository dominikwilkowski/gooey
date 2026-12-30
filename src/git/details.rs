use {
	super::{Field, FileDiff, GitError, Repository, Unreadable, Warnings},
	crate::command::{Effect, Invocation},
	std::{
		ffi::{OsStr, OsString},
		os::unix::ffi::OsStringExt,
		path::Path,
	},
};

/// who wrote or committed a change, and when
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Person {
	pub name: OsString,
	pub email: OsString,
	/// in seconds since 1970, and nothing when the commit holds no readable date
	pub when: Option<i64>,
}

/// everything about one commit that the history shows beside the list
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Details {
	pub hash: String,
	pub tree: String,
	pub parents: Vec<String>,
	pub author: Person,
	pub committer: Person,
	/// the whole message as git shows it, which can be in any encoding and ends at a zero byte if it holds one
	pub message: Vec<u8>,
}

impl Details {
	/// the parts with a zero byte between them, and the message last, because it is the one part with line feeds
	const SHOW: [&'static str; 5] = [
		"show",
		"--no-patch",
		"--format=%H%x00%T%x00%P%x00%an%x00%ae%x00%at%x00%cn%x00%ce%x00%ct%x00%B",
		// my own settings can add signature checks to the output or change its encoding
		"--no-show-signature",
		"--encoding=UTF-8",
	];
	/// the changes of a commit as a diff with the shape the app reads, for a merge against its first parent, which
	/// is the branch it was merged into
	/// my own settings can hide what the first commit of a history added
	const CHANGES: [&'static str; 4] = ["show", "--format=", "--diff-merges=first-parent", "--no-show-signature"];

	pub fn parse(output: &[u8]) -> Option<Self> {
		let mut parts = output.splitn(10, |byte| *byte == 0);
		let mut next = || parts.next();
		let (hash, tree) = (Field::hash(next()?)?, Field::hash(next()?)?);
		let parents = next()?.split(|byte| *byte == b' ').filter(|parent| !parent.is_empty());
		let parents = parents.map(Field::hash).collect::<Option<_>>()?;
		let mut person = || {
			Some(Person {
				name: OsString::from_vec(next()?.to_vec()),
				email: OsString::from_vec(next()?.to_vec()),
				when: Field::seconds(next()?),
			})
		};
		let (author, committer) = (person()?, person()?);
		// git ends what it prints with a line feed of its own
		let message = next()?;
		let message = message.strip_suffix(b"\n").unwrap_or(message).to_vec();
		Some(Self { hash, tree, parents, author, committer, message })
	}
}

impl Repository {
	pub async fn details(&self, commit: &OsStr) -> Result<Details, GitError> {
		// asked for by its hash, so that a tag is shown as the commit it points at and a word which stands for
		// several commits shows none of them
		let commit = self.resolved(commit).await?;
		let show = Invocation::git(Effect::Reads, &self.folder, &Details::SHOW).operand(commit)?;
		let output = Self::read(&self.runner, show, Warnings::SpoilTheAnswer).await?;
		Details::parse(&output).ok_or(GitError::Unreadable(Unreadable::Commit))
	}

	/// what a commit changed in the given files, or in every file when none is given
	pub async fn changes_of(&self, commit: &OsStr, paths: &[&Path]) -> Result<Vec<FileDiff>, GitError> {
		// a diff is where git runs content filters
		self.check_programs().await?;
		let options = [&Details::CHANGES[..], &FileDiff::OPTIONS[1..]].concat();
		// asked for by its hash, so that a word which stands for several commits shows none of them
		let commit = self.resolved(commit).await?;
		let show = Invocation::git(Effect::Reads, &self.folder, &options).setting("log.showRoot", "true");
		let show = show.operand(commit)?.paths(paths);
		let files = self.read_diff(show, paths).await?;
		Ok(FileDiff::with_type_changes_as_one(files))
	}
}

#[cfg(test)]
mod tests {
	use {
		super::Details,
		crate::{
			command::{Effect, Invocation},
			git::{Body, GitError},
			sandbox::{Random, Sandbox},
		},
		std::{
			ffi::OsString,
			fs,
			os::unix::fs::symlink,
			path::{Path, PathBuf},
		},
	};

	impl Sandbox {
		fn details(&self, folder: &Path, commit: &str) -> Result<Details, GitError> {
			smol::block_on(self.open(folder).details(&OsString::from(commit)))
		}

		/// the paths a commit changed, old and new name of each file
		fn changed_in(&self, folder: &Path, commit: &str, paths: &[&Path]) -> Vec<(Option<PathBuf>, Option<PathBuf>)> {
			let changes = smol::block_on(self.open(folder).changes_of(&OsString::from(commit), paths));
			let changes = changes.expect("a diff");
			changes.into_iter().map(|file| (file.old_path, file.new_path)).collect()
		}
	}

	#[test]
	fn details_test_every_part_is_what_git_stored_also_where_the_message_looks_like_a_format() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("details", &[("file", b"1\n")]);
		fs::write(folder.join("file"), b"2\n").expect("the file is written");
		sandbox.git(&folder, &["add", "--all"]);
		let message = "%H %an%x00 caf\u{e9}\n\nsecond paragraph  \n\ttabbed\n\n# not a comment";
		let commit = Invocation::git(Effect::Writes, &folder, &["commit", "--quiet", "--cleanup=verbatim"])
			.option("--author", "A. U. Thor <author@example.com>")
			.option("--date", "2001-02-03T04:05:06+0700")
			.option("--message", message);
		assert!(sandbox.run(commit).succeeded());
		let hash = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		let details = sandbox.details(&folder, &hash).expect("details");
		assert_eq!(details.hash, hash);
		assert_eq!(details.tree, sandbox.text(&folder, &["rev-parse", "HEAD^{tree}"]));
		assert_eq!(details.parents, [sandbox.text(&folder, &["rev-parse", "HEAD~1"])]);
		assert_eq!(details.author.name, "A. U. Thor");
		assert_eq!(details.author.email, "author@example.com");
		assert_eq!(details.author.when, Some(981_147_906));
		assert_ne!(details.committer.name, details.author.name);
		assert_ne!(details.committer.when, details.author.when);
		assert_eq!(String::from_utf8_lossy(&details.message), format!("{message}\n"));
	}

	#[test]
	fn details_test_first_commit_merge_and_tag_and_hashes_of_both_lengths() {
		let sandbox = Sandbox::new();
		for format in ["sha1", "sha256"] {
			let folder = sandbox.root().join(format);
			fs::create_dir(&folder).expect("a new folder");
			let init = Invocation::git(Effect::Writes, &folder, &["init", "--quiet", "--initial-branch=main"]);
			assert!(sandbox.run(init.option("--object-format", format)).succeeded());
			sandbox.commit(&folder, "file", "1\n");
			sandbox.git(&folder, &["checkout", "--quiet", "-b", "other"]);
			sandbox.commit(&folder, "theirs", "theirs\n");
			sandbox.git(&folder, &["checkout", "--quiet", "main"]);
			sandbox.commit(&folder, "mine", "mine\n");
			sandbox.git(&folder, &["merge", "--quiet", "--no-edit", "other"]);
			sandbox.git(&folder, &["tag", "--annotate", "--message=a tag with words of its own", "v1"]);
			let first = sandbox.text(&folder, &["rev-list", "--max-parents=0", "HEAD"]);
			assert_eq!(sandbox.details(&folder, &first).expect("details").parents, [""; 0]);
			// a tag is shown as the commit it points at, not as the tag
			let merge = sandbox.details(&folder, "v1").expect("details");
			assert_eq!(merge.hash, sandbox.text(&folder, &["rev-parse", "HEAD"]));
			assert_eq!(merge.parents.len(), 2);
			assert_eq!(merge.hash.len(), if format == "sha1" { 40 } else { 64 });
			assert!(String::from_utf8_lossy(&merge.message).starts_with("Merge branch 'other'"));
			// the merge shows what came in from the other branch, not what main had already
			assert_eq!(sandbox.changed_in(&folder, "v1", &[]), [(None, Some(PathBuf::from("theirs")))]);
			// the first commit shows everything it added, whatever my settings say about first commits
			sandbox.git(&folder, &["config", "log.showRoot", "false"]);
			let whole = sandbox.changed_in(&folder, &first, &[]);
			assert_eq!(whole, [(None, Some(PathBuf::from("file")))]);
		}
	}

	#[test]
	fn details_test_words_that_are_no_commit_show_nothing() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("words", &[("file", b"1\n")]);
		sandbox.git(&folder, &["tag", "tree-tag", "HEAD^{tree}"]);
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "other"]);
		sandbox.commit(&folder, "file", "2\n");
		sandbox.commit(&folder, "file", "3\n");
		// a word that stands for two commits must not show both as one
		for word in [
			"-1",
			"--all",
			"",
			"nothing of that name",
			"HEAD HEAD",
			"tree-tag",
			"--output=stolen",
			"HEAD:file",
			"main..other",
			"^main",
			"main...other",
		] {
			assert!(sandbox.details(&folder, word).is_err(), "{word:?}");
			let changes = smol::block_on(sandbox.open(&folder).changes_of(&OsString::from(word), &[]));
			assert!(changes.is_err(), "{word:?}");
		}
		assert!(!folder.join("stolen").exists());
	}

	#[test]
	fn changes_of_test_only_the_asked_files_also_with_names_that_look_like_something_else() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("changes", &[("file", b"1\n")]);
		let names = ["-dash", "with space", "line\nfeed", "caf\u{e9}", "*", ":(top)magic", "deep/er/file"];
		fs::create_dir_all(folder.join("deep/er")).expect("folders");
		for name in names {
			fs::write(folder.join(name), b"new\n").expect("the file is written");
		}
		fs::remove_file(folder.join("file")).expect("removed");
		sandbox.git(&folder, &["add", "--all"]);
		sandbox.git(&folder, &["commit", "--quiet", "--message=many"]);
		let all = sandbox.changed_in(&folder, "HEAD", &[]);
		assert_eq!(all.len(), names.len() + 1, "{all:?}");
		assert!(all.contains(&(Some(PathBuf::from("file")), None)));
		for name in names {
			let one = sandbox.changed_in(&folder, "HEAD", &[Path::new(name)]);
			assert_eq!(one, [(None, Some(PathBuf::from(name)))], "{name:?}");
		}
		// the lines are there too, as in the diff of the working copy
		let changes = smol::block_on(sandbox.open(&folder).changes_of(&OsString::from("HEAD"), &[Path::new("*")]));
		let changes = changes.expect("a diff");
		assert!(matches!(&changes[0].body, Body::Text(hunks) if hunks[0].lines[0].content == b"new"));
	}

	impl Sandbox {
		/// the message that is shown of a commit with these headers after its author and this message
		fn message_shown(&self, folder: &Path, headers: &str, message: &[u8]) -> Vec<u8> {
			let tree = self.text(folder, &["write-tree"]);
			let person = "A <a@example.com> 1700000000 +0000";
			let commit =
				[format!("tree {tree}\nauthor {person}\ncommitter {person}\n{headers}\n").as_bytes(), message].concat();
			let hash = self.raw_commit(folder, "shown", commit);
			self.details(folder, &hash).expect("details").message
		}
	}

	#[test]
	fn details_test_message_is_whole_whatever_lines_it_starts_and_ends_with() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("messages");
		for message in
			[&b""[..], b"\n", b"no end", b"end\n", b"end\n\n\n", b"\n\n  lead\n", b"a\r\nb\r\n", b"caf\xe9\n", b" \n"]
		{
			assert_eq!(
				String::from_utf8_lossy(&sandbox.message_shown(&folder, "", message)),
				String::from_utf8_lossy(message),
				"{message:?}"
			);
		}
		assert_eq!(sandbox.message_shown(&folder, "encoding ISO-8859-1\n", b"caf\xe9\n"), "caf\u{e9}\n".as_bytes());
		assert_eq!(sandbox.message_shown(&folder, "encoding nonsense\n", b"caf\xe9\n"), b"caf\xe9\n");
	}

	#[test]
	fn changes_of_test_my_own_settings_for_diffs_do_not_change_the_answer() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("diff settings", &[("a", b"1\n2\n3\n4\n5\n"), ("b", b"1\n")]);
		fs::rename(folder.join("a"), folder.join("c")).expect("renamed");
		fs::write(folder.join("b"), b"1\n \n2 \n").expect("written");
		fs::write(folder.join("d"), b"1\n2\n3\n4\n5\n").expect("written");
		fs::write(folder.join("empty"), b"").expect("written");
		sandbox.git(&folder, &["add", "--all"]);
		sandbox.git(&folder, &["commit", "--quiet", "--message=many"]);
		let shown = || {
			smol::block_on(sandbox.open(&folder).changes_of(&OsString::from("HEAD"), &[]))
				.unwrap_or_else(|error| panic!("{error}"))
		};
		let plain = shown();
		for (name, value) in [
			("diff.noPrefix", "true"),
			("diff.mnemonicPrefix", "true"),
			("diff.srcPrefix", "x/"),
			("color.ui", "always"),
			("diff.colorMoved", "zebra"),
			("diff.wordDiff", "color"),
			("log.showRoot", "false"),
			("log.diffMerges", "off"),
			("diff.stat", "true"),
			("diff.relative", "true"),
			("format.notes", "true"),
			("log.showSignature", "true"),
			("diff.wsErrorHighlight", "all"),
			("core.quotePath", "true"),
			("diff.renames", "copies"),
		] {
			let set = Invocation::git(Effect::Writes, &folder, &["config"]).operand(name).expect("a name");
			assert!(sandbox.run(set.value(value)).succeeded());
			let now = shown();
			if name == "diff.renames" {
				assert_eq!(now.len(), plain.len());
			} else {
				assert_eq!(now, plain, "{name}");
			}
		}
	}

	#[test]
	fn details_test_mailmap_that_is_a_link_does_not_hide_the_commit() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("linked", &[("people", b"New <new@example.com>\n")]);
		symlink("people", folder.join(".mailmap")).expect("a link");
		let details = sandbox.details(&folder, "HEAD").expect("details");
		assert_eq!(details.message, b"start\n");
	}

	#[test]
	fn parse_test_malformed_and_random_output_never_panics() {
		let mut random = Random(0x5eed);
		let alphabet = b"0123456789abcdef \x00\x00\n\xff%";
		for _ in 0..2000 {
			let length = random.next() as usize % 200;
			let _ = Details::parse(&random.bytes(alphabet, length));
		}
		for output in [&b""[..], b"\0", b"abc\0def", b"\0\0\0\0\0\0\0\0\0\0\0"] {
			assert_eq!(Details::parse(output), None);
		}
	}

	#[test]
	fn changes_of_test_file_of_any_content_that_changes_its_type_is_one_file_in_both_directions() {
		let sandbox = Sandbox::new();
		let files = [("text", &b"content\n"[..]), ("picture", b"\x89PNG\0\0one"), ("a gone", b"gone\n")];
		let folder = sandbox.committed("types", &files);
		symlink("text", folder.join("link")).expect("a link");
		sandbox.git(&folder, &["add", "--all"]);
		sandbox.git(&folder, &["commit", "--quiet", "--message=link"]);
		for name in ["text", "picture"] {
			fs::remove_file(folder.join(name)).expect("removed");
			symlink("somewhere", folder.join(name)).expect("a link");
		}
		fs::remove_file(folder.join("link")).expect("removed");
		fs::write(folder.join("link"), b"a file now\n").expect("written");
		fs::remove_file(folder.join("a gone")).expect("removed");
		fs::write(folder.join("a new"), b"new\n").expect("written");
		sandbox.git(&folder, &["add", "--all"]);
		sandbox.git(&folder, &["commit", "--quiet", "--message=types"]);
		let path = |name: &str| Some(PathBuf::from(name));
		// a file that is gone right before a new one of another name stays two files
		assert_eq!(
			sandbox.changed_in(&folder, "HEAD", &[]),
			[
				(path("a gone"), None),
				(None, path("a new")),
				(path("link"), path("link")),
				(path("picture"), path("picture")),
				(path("text"), path("text")),
			]
		);
		assert_eq!(sandbox.changed_in(&folder, "HEAD", &[Path::new("text")]), [(path("text"), path("text"))]);
		let changes = smol::block_on(sandbox.open(&folder).changes_of(&OsString::from("HEAD"), &[]));
		let changes = changes.expect("a diff");
		let lines = |body: &Body| match body {
			Body::Text(hunks) => {
				let lines = hunks.iter().flat_map(|hunk| &hunk.lines);
				let lines = lines.map(|line| String::from_utf8_lossy(&line.content).into_owned());
				Some(lines.collect::<Vec<_>>())
			}
			_ => None,
		};
		let both = |old: &str, new: &str| Some(vec![String::from(old), String::from(new)]);
		assert_eq!(lines(&changes[2].body), both("text", "a file now"));
		assert_eq!(changes[3].body, Body::Binary);
		assert_eq!(lines(&changes[4].body), both("content", "somewhere"));
		let blobs = changes[4].blobs.as_ref().expect("the file names its blobs");
		assert_eq!(
			[blobs.old.clone(), blobs.new.clone()],
			[
				Some(sandbox.text(&folder, &["rev-parse", "HEAD~1:text"])),
				Some(sandbox.text(&folder, &["rev-parse", "HEAD:text"]))
			]
		);
	}
}
