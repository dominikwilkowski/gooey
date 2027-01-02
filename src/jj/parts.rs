use {
	super::{Repository, Seen, Target},
	crate::{
		command::{Effect, Invocation, Passage},
		vcs::{Applied, Body, Done, Failure, FileDiff, Hunk, LineId, Take},
	},
	smol::{fs, io::AsyncWriteExt},
	std::{
		collections::BTreeSet,
		fs::File,
		os::unix::fs::OpenOptionsExt,
		path::{Component, PathBuf},
		sync::Arc,
	},
};

/// a file of which only some lines are meant, as its diff was on screen
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Part {
	pub file: FileDiff,
	pub lines: BTreeSet<LineId>,
}

/// what of a change is meant, where everything else in it is not
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Parts {
	/// every name of the files that are meant as a whole
	pub whole: Vec<PathBuf>,
	pub some: Vec<Part>,
}

/// files as they are to be with only some lines of their change, in a folder that goes with this
pub(super) struct Prepared {
	files: Vec<(PathBuf, Vec<u8>)>,
	_passage: Passage,
}

impl Parts {
	/// the names that a change has to do with, which are two for a renamed file
	/// the file that a copy was made from can have a change of its own, which is another one
	pub fn names(file: &FileDiff) -> Vec<PathBuf> {
		let old = file.old_path.as_ref().filter(|_| !Self::says(file, b"copy from "));
		let names = [old, file.new_path.as_ref()].into_iter().flatten().cloned().collect::<BTreeSet<_>>();
		names.into_iter().collect()
	}

	/// the lines of a file that can go one by one, and none for anything that has to stay in one piece, such as a link
	pub fn hunks(file: &FileDiff) -> &[Hunk] {
		let is_plain = |mode: &[u8]| mode.starts_with(b"100");
		match &file.body {
			Body::Text(hunks) if Self::modes(file).all(is_plain) => hunks,
			_ => Default::default(),
		}
	}

	fn says(file: &FileDiff, words: &[u8]) -> bool {
		file.header.split(|byte| *byte == b'\n').any(|line| line.starts_with(words))
	}

	/// every mode that the header names, the one that the file ends up with last
	fn modes(file: &FileDiff) -> impl Iterator<Item = &[u8]> {
		const WORDS: [&[u8]; 4] = [b"deleted file mode ", b"old mode ", b"new mode ", b"new file mode "];
		let lines = || file.header.split(|byte| *byte == b'\n');
		let named = WORDS.iter().flat_map(move |words| lines().filter_map(move |line| line.strip_prefix(*words)));
		// the line with both contents names it where it stays the same
		let kept = lines().filter(|line| line.starts_with(b"index ")).filter_map(|line| {
			let mut words = line.split(|byte| *byte == b' ').skip(2);
			words.next()
		});
		kept.chain(named)
	}
}

impl Repository {
	/// what jj runs in the place of an editor for a diff: it puts the prepared files over the ones of jj
	/// it replaces a link and never goes through one, and a file that it can't write makes jj give up before anything
	/// has changed
	const PUTS_OVER: &'static str = "/usr/bin/rsync";

	/// limits a command to some parts of a change, where the files stay as they are after `take`
	pub(super) async fn only(
		&self,
		asked: Invocation,
		commit: &str,
		parts: &Parts,
		take: Take,
	) -> Result<(Invocation, Option<Prepared>), Failure> {
		let some = parts.some.iter().flat_map(|part| Parts::names(&part.file));
		let names = parts.whole.iter().cloned().chain(some).collect::<BTreeSet<_>>();
		let asked = Self::filesets(asked, &names.into_iter().collect::<Vec<_>>())?;
		if parts.some.is_empty() {
			return Ok((asked, None));
		}
		let passage = self.git.runner().passage().map_err(Failure::unwritable)?;
		let mut files = Vec::new();
		for part in &parts.some {
			let path = part.file.new_path.as_ref().or(part.file.old_path.as_ref()).ok_or(Failure::ChangedSince)?;
			// jj has no other names, and nothing may get out of the folder
			if !path.components().all(|component| matches!(component, Component::Normal(_))) {
				return Err(Failure::ChangedSince);
			}
			let content = self.content_with(part, commit, take).await?;
			let (to, is_program) = (passage.folder().join(path), Parts::modes(&part.file).last() == Some(b"100755"));
			if let Some(folder) = to.parent() {
				fs::create_dir_all(folder).await.map_err(Failure::unwritable)?;
			}
			let mode = if is_program { 0o700 } else { 0o600 };
			// two names can be the same file on this disk
			let open = std::fs::OpenOptions::new().write(true).create_new(true).mode(mode).open(&to);
			let mut file = fs::File::from(open.map_err(Failure::unwritable)?);
			file.write_all(&content).await.map_err(Failure::unwritable)?;
			file.flush().await.map_err(Failure::unwritable)?;
			files.push((path.clone(), content));
		}
		let quoted = |text: &str| Invocation::quoted(text);
		let from = format!("{}/", passage.folder().to_string_lossy());
		let words = ["--recursive", "--perms", "--ignore-times", &from, "$right"].map(quoted).join(", ");
		let asked = asked
			.option("--config", "ui.diff-instructions=false")
			.option("--config", format!("merge-tools.gooey.program={}", quoted(Self::PUTS_OVER)))
			.option("--config", format!("merge-tools.gooey.edit-args=[{words}]"))
			.option("--tool", "gooey");
		Ok((asked, Some(Prepared { files, _passage: passage })))
	}

	/// a file with only the picked lines of its change, or with all but those
	async fn content_with(&self, part: &Part, commit: &str, take: Take) -> Result<Vec<u8>, Failure> {
		let hunks = Parts::hunks(&part.file);
		let new = match &part.file.new_path {
			Some(path) => self.text_of(path, Some(commit)).await?,
			None => Vec::new(),
		};
		let all = LineId::changes(hunks).map(|(line, _)| line).collect::<BTreeSet<_>>();
		let old = Applied::without(hunks, &new, &all)?;
		Ok(Applied::new(hunks, &old, &part.lines, take)?.content)
	}

	/// runs a command on parts of a change and looks at what came of it, where `holds` is the change that has the
	/// picked ones then
	/// jj leaves out a deleted file that is ignored when some of it is to come back, and a setting for line ends could
	/// change others, so that what is not as it was picked is taken back
	pub(super) async fn run_on_parts(
		&self,
		asked: Invocation,
		prepared: Option<Prepared>,
		seen: &[&str],
		holds: &Target,
		alone: &Arc<File>,
	) -> Result<Done, Failure> {
		let before = self.latest_operation().await?;
		self.run_as_seen(asked, seen, alone).await?;
		let made = self.made_since(&before, String::new()).await?;
		for (path, content) in prepared.iter().flat_map(|prepared| &prepared.files) {
			// one of several versions of a change has another commit now, which nothing names
			if let Target::Commit(_) = holds {
				break;
			}
			let commit = String::from_utf8_lossy(&self.ask_about(holds, "commit_id").await?).into_owned();
			if self.text_of(path, Some(&commit)).await.is_ok_and(|now| now == *content) {
				continue;
			}
			// the files that it moved go back too
			if let Done::Made { back, .. } = made {
				self.restore(back, alone).await.ok();
			}
			return Err(Failure::NotAsPicked(path.clone()));
		}
		Ok(made)
	}

	/// takes parts of a change into one of their own, which stays the same change, and puts the rest on top of it
	pub(super) async fn split(
		&self,
		change: &Seen,
		parts: &Parts,
		message: String,
		alone: &Arc<File>,
	) -> Result<Done, Failure> {
		self.check_that_it_is_as_seen(change).await?;
		let split = Invocation::jj(Effect::Writes, self.folder(), &["split"])
			.option("--revision", Self::as_seen(&change.commit))
			.option("--message", message);
		let (split, prepared) = self.only(split, &change.commit, parts, Take::Picked).await?;
		self.run_on_parts(split, prepared, &[&change.commit], &change.target, alone).await
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{Part, Parts},
		crate::{
			command::{Effect, Invocation},
			jj::{Action, Target},
			sandbox::{Random, Sandbox},
			vcs::{Applied, Done, Failure, FileDiff, LineId, Take},
		},
		std::{
			collections::BTreeSet,
			fs::{self, Permissions},
			os::unix::fs::{PermissionsExt, symlink},
			path::{Path, PathBuf},
		},
	};

	impl Sandbox {
		/// a file as a change has it, and nothing where it has none
		fn jj_file(&self, folder: &Path, revset: &str, path: &str) -> Option<Vec<u8>> {
			let show = Invocation::jj(Effect::Reads, folder, &["file", "show"]).option("--revision", revset);
			let shown = self.run(show.paths([path]));
			shown.succeeded().then_some(shown.output)
		}

		/// what stands in the list of files for each, with a star behind one that can run
		fn jj_kinds(&self, folder: &Path, revset: &str) -> String {
			let template = "path ++ \" \" ++ file_type ++ if(executable, \"*\") ++ \"\\n\"";
			let list = Invocation::jj(Effect::Reads, folder, &["file", "list"]).option("--template", template);
			String::from_utf8(self.run(list.option("--revision", revset)).output).expect("text")
		}

		/// whether the folder that files pass through is empty again
		fn has_passed(&self) -> bool {
			fs::read_dir(self.root().join("downloads")).is_ok_and(|mut left| left.next().is_none())
		}
	}

	impl FileDiff {
		fn is_about(&self, path: &str) -> bool {
			[&self.old_path, &self.new_path].into_iter().flatten().any(|name| name == Path::new(path))
		}
	}

	type Shape = (&'static str, Option<&'static [u8]>, Option<&'static [u8]>);

	/// what a file was and what it is, under names that mean something to a shell, to jj or to rsync
	const SHAPES: [Shape; 12] = [
		("plain", Some(b"1\n2\n3\n4\n5\n6\n7\n8\n9\n"), Some(b"1\ntwo\n3\n4\n5\n6\n7\neight\n9\nten\n")),
		("windows", Some(b"1\r\n2\r\n3\r\n"), Some(b"1\r\ntwo\r\n3\r\nfour\r\n")),
		("mixed ends", Some(b"1\r\n2\n3\r\n"), Some(b"1\n2\r\n3\n")),
		("no end", Some(b"1\n2\n3"), Some(b"one\n2\n3\n4")),
		("loses its end", Some(b"1\n2\n3\n"), Some(b"1\n2\nthree")),
		("dir/new \"one\"", None, Some(b"a\nb\nc\n")),
		("-gone's", Some(b"a\nb\nc\nd\n"), None),
		("JJ-INSTRUCTIONS", Some(b"mine\nof the repository\n"), Some(b"mine\nchanged\nmore\n")),
		("$right", Some(b"1\n2\n"), Some(b"1\n")),
		("dir/caf\u{e9} [x] *", Some(b"\xff\xfe\n2\n"), Some(b"\xff\n2\n\xfe\n")),
		("empties", Some(b"1\n2\n"), Some(b"")),
		(".hidden/~#", Some(b"\n\n\n"), Some(b"\n \n\t\n")),
	];

	#[test]
	fn split_test_picked_lines_of_files_of_every_shape_are_in_the_one_and_nothing_is_lost_in_the_other() {
		let mut random = Random(11);
		for round in 0..4 {
			let sandbox = Sandbox::new();
			let folder = sandbox.jj_repository("shapes");
			for (name, old, _) in SHAPES {
				if let Some(old) = old {
					let file = folder.join(name);
					fs::create_dir_all(file.parent().expect("a folder")).expect("made");
					fs::write(file, old).expect("written");
				}
			}
			sandbox.jj(&folder, &["commit", "--message=before"]);
			for (name, _, new) in SHAPES {
				let file = folder.join(name);
				fs::create_dir_all(file.parent().expect("a folder")).expect("made");
				match new {
					Some(new) => fs::write(file, new).expect("written"),
					None => fs::remove_file(file).expect("removed"),
				}
			}
			sandbox.jj(&folder, &["describe", "--message=all of it"]);
			if round % 2 == 1 {
				// an older one, with a change on top of it
				sandbox.jj(&folder, &["new"]);
				sandbox.jj_commit(&folder, "on top");
				sandbox.jj(&folder, &["describe", "--message=last"]);
			}
			let what = "subject(\"all of it\")";
			let whole_was = SHAPES.map(|(name, ..)| sandbox.jj_file(&folder, what, name));
			let mut parts = Parts::default();
			let mut expected = Vec::new();
			for file in sandbox.jj_changes_of(&folder, what) {
				let shape = SHAPES.into_iter().find(|(name, ..)| file.is_about(name));
				let (name, old, new) = shape.expect("one of them");
				let all = LineId::changes(Parts::hunks(&file)).map(|(line, _)| line).collect::<BTreeSet<_>>();
				let lines = all.iter().copied().filter(|_| random.next() % 2 == 0).collect::<BTreeSet<_>>();
				if lines.is_empty() {
					expected.push((name, old.map(<[_]>::to_vec)));
				} else if lines == all {
					parts.whole.extend(Parts::names(&file));
					expected.push((name, new.map(<[_]>::to_vec)));
				} else {
					let content = Applied::new(Parts::hunks(&file), old.unwrap_or_default(), &lines, Take::Picked);
					expected.push((name, Some(content.expect("applies").content)));
					parts.some.push(Part { file, lines });
				}
			}
			assert!(!parts.some.is_empty());
			let change = sandbox.jj_seen(&folder, what);
			let split = Action::Split { change: change.clone(), parts, message: String::from("picked") };
			let before = sandbox.jj_id(&folder, "@");
			let done = sandbox.jj_apply(&folder, split).expect("split");
			for (name, content) in expected {
				let now = sandbox.jj_file(&folder, "subject(picked)", name);
				assert_eq!(now, content, "{name} in round {round}");
			}
			let whole_is = SHAPES.map(|(name, ..)| sandbox.jj_file(&folder, what, name));
			assert_eq!(whole_is, whole_was);
			assert_eq!(sandbox.jj_id(&folder, &format!("{what}-")), sandbox.jj_id(&folder, "subject(picked)"));
			assert_eq!(Target::Change(sandbox.jj_change(&folder, "subject(picked)")), change.target);
			assert!(sandbox.has_passed());
			let Done::Made { back, .. } = done else { panic!("{done:?}") };
			sandbox.jj_apply(&folder, Action::Undo(back)).expect("undone");
			assert_eq!(sandbox.jj_id(&folder, "@"), before);
		}
	}

	/// a change with things in it that stay in one piece, beside a file that can run and is a renamed one
	fn in_one_piece(sandbox: &Sandbox) -> PathBuf {
		let folder = sandbox.jj_repository("pieces");
		let outside = sandbox.root().join("outside");
		fs::create_dir(&outside).expect("made");
		fs::write(outside.join("file"), "mine\n").expect("written");
		for (name, content) in [
			("was", "the first\nthe second\nthe third\nthe fourth\n5\n"),
			("becomes", "a\nb\n"),
			("way", "1\n"),
			("bytes", "\0"),
		] {
			fs::write(folder.join(name), content).expect("written");
		}
		sandbox.jj(&folder, &["commit", "--message=before"]);
		fs::rename(folder.join("was"), folder.join("is")).expect("renamed");
		fs::write(folder.join("is"), "the first\nthe second\nthe third\nthe fourth\nfive\nsix\n").expect("written");
		fs::set_permissions(folder.join("is"), Permissions::from_mode(0o755)).expect("set");
		fs::write(folder.join("bytes"), "\0\0").expect("written");
		for name in ["becomes", "way"] {
			fs::remove_file(folder.join(name)).expect("removed");
		}
		symlink(outside.join("file"), folder.join("becomes")).expect("a link");
		symlink(&outside, folder.join("way")).expect("a link");
		sandbox.jj(&folder, &["describe", "--message=all of it"]);
		folder
	}

	#[test]
	fn split_test_renamed_file_that_can_run_goes_in_part_and_links_and_bytes_go_whole() {
		let sandbox = Sandbox::new();
		let folder = in_one_piece(&sandbox);
		let files = sandbox.jj_changes_of(&folder, "@");
		let mut parts = Parts::default();
		for file in files {
			match LineId::changes(Parts::hunks(&file)).map(|(line, _)| line).last() {
				Some(last) => parts.some.push(Part { file, lines: BTreeSet::from([last]) }),
				None => parts.whole.extend(Parts::names(&file)),
			}
		}
		assert_eq!(parts.some.iter().map(|part| Parts::names(&part.file).len()).collect::<Vec<_>>(), [2]);
		let split = Action::Split { change: sandbox.jj_seen(&folder, "@"), parts, message: String::from("picked") };
		sandbox.jj_apply(&folder, split).expect("split");
		let kinds = sandbox.jj_kinds(&folder, "@-");
		assert_eq!(kinds, "becomes symlink\nbytes file\nis file*\nway symlink\n");
		assert_eq!(
			sandbox.jj_file(&folder, "@-", "is"),
			Some(b"the first\nthe second\nthe third\nthe fourth\n5\nsix\n".to_vec())
		);
		assert_eq!(sandbox.jj_changes_of(&folder, "@").len(), 1);
		assert_eq!(fs::read_to_string(sandbox.root().join("outside/file")).expect("the file"), "mine\n");
		assert_eq!(fs::read_dir(sandbox.root().join("outside")).expect("the folder").count(), 1);
		let whole = "the first\nthe second\nthe third\nthe fourth\nfive\nsix\n";
		assert_eq!(fs::read_to_string(folder.join("is")).expect("the file"), whole);
	}

	#[test]
	fn split_test_bookmark_and_description_stay_with_the_rest_and_a_change_since_is_refused() {
		let sandbox = Sandbox::new();
		let folder = in_one_piece(&sandbox);
		sandbox.jj(&folder, &["bookmark", "create", "mark", "--revision=@"]);
		let change = sandbox.jj_seen(&folder, "@");
		let parts = Parts { whole: vec![PathBuf::from("bytes")], some: Vec::new() };
		let split = Action::Split { change, parts, message: String::new() };
		sandbox.jj_apply(&folder, split.clone()).expect("split");
		assert_eq!(sandbox.jj_id(&folder, "mark"), sandbox.jj_id(&folder, "@"));
		assert_eq!(sandbox.jj_id(&folder, "@ & subject(\"all of it\")").len(), 40);
		assert_eq!(sandbox.jj_id(&folder, "@- & description(exact:\"\")").len(), 40);
		assert_eq!(sandbox.jj_apply(&folder, split), Err(Failure::RewrittenSince));
	}

	#[test]
	fn split_test_lines_that_jj_does_not_take_as_picked_are_taken_back() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("ignored");
		fs::write(folder.join("log"), "1\n2\n").expect("written");
		sandbox.jj(&folder, &["commit", "--message=before"]);
		fs::remove_file(folder.join("log")).expect("removed");
		fs::write(folder.join(".gitignore"), "log\n").expect("written");
		sandbox.jj(&folder, &["describe", "--message=all of it"]);
		let mut parts = Parts { whole: vec![PathBuf::from(".gitignore")], some: Vec::new() };
		let file = sandbox.jj_changes_of(&folder, "@").into_iter().find(|file| file.is_about("log")).expect("listed");
		parts.some.push(Part { file, lines: BTreeSet::from([LineId { hunk: 0, line: 0 }]) });
		let (before, files) = (sandbox.jj_id(&folder, "@"), sandbox.jj_kinds(&folder, "@"));
		let split = Action::Split { change: sandbox.jj_seen(&folder, "@"), parts, message: String::from("picked") };
		assert_eq!(sandbox.jj_apply(&folder, split), Err(Failure::NotAsPicked(PathBuf::from("log"))));
		assert_eq!((sandbox.jj_id(&folder, "@"), sandbox.jj_kinds(&folder, "@")), (before, files));
		// the files still belong to the change, so that an edit gets into it
		fs::write(folder.join("edit"), "1").expect("written");
		sandbox.jj(&folder, &["status"]);
		assert_eq!(sandbox.jj_kinds(&folder, "@"), ".gitignore file\nedit file\n");
	}
}
