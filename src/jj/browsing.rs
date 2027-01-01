use {
	super::Repository,
	crate::{
		command::{Effect, Invocation},
		query::Query,
		vcs::{Content, Failure},
	},
	std::{
		ffi::{OsStr, OsString},
		io::ErrorKind,
		os::unix::ffi::OsStringExt,
		path::{Path, PathBuf},
	},
};

impl Repository {
	/// every file of a commit, or without one every file of the current change
	pub async fn files_of(&self, commit: Option<&str>) -> Result<Vec<PathBuf>, Failure> {
		let revset = Self::revset(commit.map(OsStr::new))?;
		let list = |folder: &Path| {
			Invocation::jj(Effect::Reads, folder, &["file", "list", "--template=path ++ \"\\0\""])
				.option("--revision", revset)
		};
		let listed = self.ask(list).await?;
		let names = listed.split(|byte| *byte == 0).filter(|name| !name.is_empty());
		Ok(names.map(|name| PathBuf::from(OsString::from_vec(name.to_vec()))).collect())
	}

	/// the files that have every one of some words somewhere in them, in a commit, or without one on the disk
	/// git looks for them, because jj only looks for one word at a time
	/// of a file in conflict it only sees the side that jj keeps under the name of the file
	pub async fn files_holding(&self, words: &Query, commit: Option<&str>) -> Result<Vec<PathBuf>, Failure> {
		// the first commit of all has no files
		if commit.is_some_and(Self::is_root) {
			return Ok(Vec::new());
		}
		let mut found = self.git.files_holding(words, commit).await?;
		if commit.is_some() {
			found.retain(|file| !Self::is_for_git(file));
		}
		Ok(found)
	}

	/// whether this is one of the files that jj adds to a commit with conflicts, for somebody who looks at it with git
	fn is_for_git(file: &Path) -> bool {
		let top = file.iter().next().unwrap_or_default().as_encoded_bytes();
		top.starts_with(b".jjconflict-") || top == b"JJ-CONFLICT-README"
	}

	/// what one of these files holds, in the commit it was listed in or on the disk
	pub async fn file_content(&self, path: &Path, commit: Option<&str>) -> Result<Content, Failure> {
		if commit.is_some() {
			let revset = Self::revset(commit.map(OsStr::new))?;
			let list = |folder: &Path| {
				let list = ["file", "list", "--template=self.file_type()"];
				Invocation::jj(Effect::Reads, folder, &list).option("--revision", revset).paths([path])
			};
			match &self.ask(list).await?[..] {
				b"" => return Err(Failure::FileUnreadable(ErrorKind::NotFound)),
				// git only has one side of it under this name
				b"conflict" => return self.text_of(path, commit).await.map(Content::File),
				_ => {}
			}
		}
		self.git.file_content(path, commit).await
	}

	/// a text of the working copy as jj took it in the last time, which is what its lines are annotated by
	pub async fn converted(&self, path: &Path) -> Result<Vec<u8>, Failure> {
		self.text_of(path, None).await
	}

	/// a file as jj shows it, which writes both sides of a conflict into it
	async fn text_of(&self, path: &Path, commit: Option<&str>) -> Result<Vec<u8>, Failure> {
		let revset = Self::revset(commit.map(OsStr::new))?;
		// my own settings can put a line above the content
		let show = ["file", "show", "--template=\"\""];
		self.ask(|folder| Invocation::jj(Effect::Reads, folder, &show).option("--revision", revset).paths([path])).await
	}
}

#[cfg(test)]
mod tests {
	use {
		crate::{
			query::Query,
			sandbox::Sandbox,
			vcs::{Content, Failure},
		},
		std::{
			fs,
			io::ErrorKind,
			os::unix::fs::symlink,
			path::{Path, PathBuf},
		},
	};

	impl Sandbox {
		/// a commit that leaves two sides of one file in conflict, and takes a file from each of them
		pub(in crate::jj) fn jj_conflict(&self, folder: &Path) -> String {
			let file = folder.join("both");
			fs::write(&file, "start\n").expect("a file");
			self.jj(folder, &["commit", "--message=base"]);
			for side in ["left", "right"] {
				self.jj(folder, &["new", "subject(base)", "--message=side"]);
				self.jj(folder, &["bookmark", "create", side]);
				fs::write(&file, side).expect("a file");
				fs::write(folder.join(side), format!("only {side}\n")).expect("a file");
			}
			self.jj(folder, &["new", "left", "right", "--message=merge"]);
			self.jj_id(folder, "@")
		}
	}

	#[test]
	fn files_of_test_commit_lists_what_it_has_and_nothing_that_is_only_for_git() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("files");
		let merge = sandbox.jj_conflict(&folder);
		let odd = "line\nfeed \u{fc}";
		fs::write(folder.join(odd), "odd").expect("a file");
		sandbox.jj(&folder, &["status"]);
		let repository = sandbox.open_jj(&folder);
		let files = |commit: Option<&str>| {
			let files = smol::block_on(repository.files_of(commit)).expect("files");
			files.into_iter().map(PathBuf::into_os_string).collect::<Vec<_>>()
		};
		assert_eq!(files(None), ["both", "left", odd, "right"]);
		assert_eq!(files(Some(&merge)), ["both", "left", "right"]);
		assert_eq!(files(Some(&sandbox.jj_id(&folder, "left"))), ["both", "left"]);
		let root = sandbox.jj_id(&folder, "root()");
		assert!(files(Some(&root)).is_empty());
		let refused = smol::block_on(repository.files_of(Some("main | all()")));
		assert_eq!(refused, Err(Failure::NoSuchCommit));
	}

	#[test]
	fn files_holding_test_words_are_no_pattern() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("words");
		fs::write(folder.join("pattern"), "a.*b\nand MORE\n").expect("a file");
		fs::write(folder.join("plain"), "a--b\nand more\n").expect("a file");
		let merge = sandbox.jj_conflict(&folder);
		let repository = sandbox.open_jj(&folder);
		let holding = |words: &str, commit: Option<&str>| {
			let files = smol::block_on(repository.files_holding(&Query::new(words), commit)).expect("an answer");
			files.into_iter().map(PathBuf::into_os_string).collect::<Vec<_>>()
		};
		for commit in [None, Some(merge.as_str())] {
			assert_eq!(holding("a.*b", commit), ["pattern"]);
			assert_eq!(holding("more and", commit), ["pattern", "plain"]);
			assert_eq!(holding("only", commit), ["left", "right"]);
			assert!(holding("nowhere", commit).is_empty());
		}
		assert!(holding("a", Some(&sandbox.jj_id(&folder, "root()"))).is_empty());
		// a file that was never committed
		fs::write(folder.join("fresh"), "quite fresh\n").expect("a file");
		sandbox.jj(&folder, &["status"]);
		assert_eq!(holding("quite", None), ["fresh"]);
	}

	#[test]
	fn file_content_test_conflict_has_both_sides_and_everything_else_is_what_git_has() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("content");
		symlink("nowhere", folder.join("link")).expect("a link");
		fs::create_dir(folder.join("inside")).expect("a folder");
		fs::write(folder.join("inside/file"), "a\0b").expect("a file");
		let merge = sandbox.jj_conflict(&folder);
		let repository = sandbox.open_jj(&folder);
		let content = |name: &str, commit: Option<&str>| smol::block_on(repository.file_content(Path::new(name), commit));
		let gone = Err(Failure::FileUnreadable(ErrorKind::NotFound));
		for commit in [None, Some(merge.as_str())] {
			assert_eq!(content("inside/file", commit), Ok(Content::File(b"a\0b".to_vec())));
			assert_eq!(content("link", commit), Ok(Content::Link(b"nowhere".to_vec())));
			assert_eq!(content("left", commit), Ok(Content::File(b"only left\n".to_vec())));
			assert_eq!(content("gone", commit), gone);
			assert_eq!(content("inside", commit), gone);
			let Ok(Content::File(both)) = content("both", commit) else { panic!("no file") };
			let both = String::from_utf8(both).expect("a text");
			assert!(both.starts_with("<<<<<<<") && both.contains("left") && both.contains("right"), "{both}");
		}
		assert_eq!(content("left", Some(&sandbox.jj_id(&folder, "right"))), gone);
		assert_eq!(content("left", Some(&sandbox.jj_id(&folder, "root()"))), gone);
		let converted = smol::block_on(repository.converted(Path::new("both")));
		assert_eq!(converted, Ok(fs::read(folder.join("both")).expect("a file")));
	}
}
