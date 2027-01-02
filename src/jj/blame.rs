use {
	super::Repository,
	crate::{
		command::{Effect, Invocation},
		vcs::{Blame, BlamedCommit, BlamedLine, Failure, Field, Person, Revision, Unreadable},
	},
	std::{
		collections::BTreeMap,
		ffi::{OsStr, OsString},
		os::unix::ffi::{OsStrExt, OsStringExt},
		path::Path,
	},
};

impl Blame {
	/// what is said about the commit of a line, where the commit above it is another one
	const TEMPLATE: [&'static str; 5] = [
		"commit.commit_id()",
		"commit.author().name()",
		"commit.author().email()",
		// the first commit of all has no files, so every line was written at some time
		"commit.author().timestamp().format(\"%s\")",
		"commit.description().first_line()",
	];

	/// a line has the number it had in its commit, and its content comes last and ends with the line feed of the file
	fn template(path: &Path) -> String {
		let file = Invocation::quoted(&Repository::fileset(path));
		let before =
			format!("commit.parents().filter(|parent| parent.files({file})).map(|parent| parent.commit_id()).join(\" \")");
		let revision = Revision::TEMPLATE.map(|part| part.replace("self.", "commit."));
		let revision = revision.iter().map(String::as_str).collect::<Vec<_>>();
		let commit = Repository::template(&[&Self::TEMPLATE[..], &[&before], &revision].concat());
		format!("if(first_line_in_hunk, {commit}) ++ \"\\0\" ++ original_line_number ++ \"\\0\" ++ content")
	}

	fn parse_annotated(output: &[u8], path: &Path) -> Option<Self> {
		let mut blame = Self::default();
		let mut places = BTreeMap::<String, usize>::new();
		let (mut rest, mut commit) = (output, 0);
		while !rest.is_empty() {
			let mut next = || {
				let (field, after) = Field::split_once(rest, b"\0")?;
				rest = after;
				Some(field)
			};
			let hash = next()?;
			if !hash.is_empty() {
				let hash = Field::hash(hash)?;
				let author = Person::parse([next()?, next()?, next()?]);
				let (summary, before) = (next()?, next()?);
				let revision = Revision::TEMPLATE.iter().map(|_| next()).collect::<Option<Vec<_>>>()?;
				commit = *places.entry(hash.clone()).or_insert(blame.commits.len());
				if commit == blame.commits.len() {
					// the first parent comes first, and a file that came from two of them began in neither
					let before = before.split(|byte| *byte == b' ').next().and_then(Field::hash);
					let path = path.as_os_str().as_bytes().to_vec();
					blame.commits.push(BlamedCommit {
						hash,
						author,
						summary: OsString::from_vec(summary.to_vec()),
						previous: before.map(|before| (before, path.clone())),
						path,
						is_boundary: false,
						revision: Some(Box::new(Revision::parse(&revision)?)),
					});
				}
			}
			let original = Field::number(next()?)?;
			// only the last line of a file can be without a line feed
			let (content, after) = Field::split_once(rest, b"\n").unwrap_or((rest, b""));
			rest = after;
			if commit == blame.commits.len() {
				return None;
			}
			blame.lines.push(BlamedLine { commit, original, content: content.to_vec() });
		}
		Some(blame)
	}
}

impl Repository {
	/// who last changed each line of a file, as it is in the current change or as it was in a commit
	/// jj doesn't look behind a rename, so the lines of a renamed file begin there
	pub async fn blame(&self, path: &Path, commit: Option<&OsStr>) -> Result<Blame, Failure> {
		let revset = Self::revset(commit)?;
		let annotate = |folder: &Path| {
			let annotate = Invocation::jj(Effect::Reads, folder, &["file", "annotate"]).option("--revision", revset);
			// this command takes a plain path and none of the words in front of one
			annotate.option("--template", Blame::template(path)).plain_paths([Path::new(".").join(path)])
		};
		Blame::parse_annotated(&self.ask(annotate).await?, path).ok_or(Failure::Unreadable(Unreadable::Blame))
	}
}

#[cfg(test)]
mod tests {
	use {
		crate::{
			sandbox::Sandbox,
			vcs::{Blame, Failure},
		},
		std::{ffi::OsStr, fs, path::Path},
	};

	impl Sandbox {
		fn annotated(&self, folder: &Path, path: &str, commit: Option<&str>) -> Result<Blame, Failure> {
			smol::block_on(self.open_jj(folder).blame(Path::new(path), commit.map(OsStr::new)))
		}
	}

	#[test]
	fn blame_test_lines_name_the_change_they_came_from() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("annotated");
		// a name that is a word of the language for templates
		let file = folder.join("self.rs");
		fs::write(&file, "one\ntwo\nthree\n").expect("a file");
		sandbox.jj_commit(&folder, "first");
		fs::write(&file, "new\none\n2\0\r\nthree\nend").expect("a file");
		sandbox.jj_commit(&folder, "second");
		let [first, second] = ["@--", "@-"].map(|revset| sandbox.jj_id(&folder, revset));
		let blame = sandbox.annotated(&folder, "self.rs", None).expect("a blame");
		let lines = blame.lines.iter().map(|line| {
			let commit = &blame.commits[line.commit];
			(commit.hash.as_str(), line.original, &line.content[..])
		});
		let expected = [
			(&*second, 1, &b"new"[..]),
			(&first, 1, b"one"),
			(&second, 3, b"2\0\r"),
			(&first, 3, b"three"),
			(&second, 5, b"end"),
		];
		assert_eq!(lines.collect::<Vec<_>>(), expected);
		// each commit is there once, however often its lines are interrupted
		let [newer, older] = &blame.commits[..] else { panic!("{blame:?}") };
		assert_eq!((newer.summary.to_str(), older.summary.to_str()), (Some("second"), Some("first")));
		assert_eq!(newer.author.name, "Test Author");
		assert!(newer.author.when.is_some_and(|when| when > 0));
		assert_eq!(newer.previous, Some((first.clone(), b"self.rs".to_vec())));
		assert_eq!(older.previous, None);
		assert!(!newer.is_uncommitted());
		let change = |revset| sandbox.jj_change(&folder, revset);
		let known = blame.commits.iter().map(|commit| commit.revision.as_ref().expect("a revision").change.letters.clone());
		assert_eq!(known.collect::<Vec<_>>(), [change("@-"), change("@--")]);
		// as it was in a commit
		let before = sandbox.annotated(&folder, "self.rs", Some(&first)).expect("a blame");
		assert_eq!((before.commits.len(), before.lines.len()), (1, 3));
	}

	#[test]
	fn blame_test_odd_names_empty_files_and_files_that_are_not_there() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("odd");
		let names = ["-dash", "root:\"a\"", "line\nfeed", "a*b", "back\\slash", "in a/folder"];
		fs::create_dir(folder.join("in a")).expect("a folder");
		for name in names {
			fs::write(folder.join(name), name).expect("a file");
		}
		fs::write(folder.join("empty"), "").expect("a file");
		sandbox.jj_commit(&folder, "names");
		for name in names {
			let blame = sandbox.annotated(&folder, name, None).expect(name);
			let lines = blame.lines.iter().map(|line| &line.content[..]).collect::<Vec<_>>();
			assert_eq!(lines.join(&b'\n'), name.as_bytes());
			assert_eq!(blame.commits[0].path, name.as_bytes());
		}
		assert_eq!(sandbox.annotated(&folder, "empty", None), Ok(Blame::default()));
		for gone in ["gone", "in a"] {
			assert!(matches!(sandbox.annotated(&folder, gone, None), Err(Failure::Refused(_))), "{gone}");
		}
		assert_eq!(sandbox.annotated(&folder, "empty", Some("@ | all()")), Err(Failure::NoSuchCommit));
	}
}
