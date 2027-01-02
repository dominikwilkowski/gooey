use {
	super::{Repository, Target},
	crate::{
		command::{Effect, Invocation},
		git::{Conflicted, Half, IndexEntry, NoLines, OpenConflict, Pick},
		vcs::{Body, ChangeId, Commit, Done, Failure, Field, FileDiff, Unreadable, Version, VersionContent},
	},
	smol::fs,
	std::{
		ffi::{OsStr, OsString},
		fs::File,
		ops::Range,
		os::unix::ffi::{OsStrExt, OsStringExt},
		path::{Path, PathBuf},
		sync::Arc,
	},
};

/// a file of a change that is in conflict there
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InConflict {
	pub path: PathBuf,
	pub sides: usize,
	/// how many conflicts are in it, where that was asked for and the file has lines
	pub conflicts: Option<usize>,
}

/// a change on top of another one that is in conflict in some of the same files
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Above {
	pub change: ChangeId,
	pub commit: String,
	pub subject: OsString,
	/// the files that both have in conflict
	pub paths: Vec<PathBuf>,
}

/// everything in conflict in a change, and the changes on top that have a conflict in the same files
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Conflicts {
	pub change: Commit,
	pub files: Vec<InConflict>,
	pub above: Vec<Above>,
}

/// what jj writes beside one side of a conflict, or beside what the sides were made from
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct Label {
	/// the start of the letters of its change and the start of its hash, where jj names them
	pub change: Option<(String, String)>,
	/// the first line of the description, and everything that jj wrote where it names no change
	pub words: String,
	/// what it has to do with the conflict, such as "rebase destination"
	pub remark: String,
}

/// what there is to choose from in a file in conflict
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Choices {
	Lines(Conflicted),
	/// only the file of one side, which has none where that side deleted it
	Whole(NoLines, Vec<Option<IndexEntry>>),
	/// nothing that jj would take, because a side is a link, a folder or a submodule
	Nothing,
}

/// a file in conflict, as one commit has it
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Opened {
	/// one for each side
	pub sides: Vec<Label>,
	/// what the sides were made from, one less than there are sides
	pub originals: Vec<Label>,
	pub choices: Choices,
}

/// how a file in conflict is solved, with what was chosen from
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Solved {
	Lines(Conflicted, Vec<Pick>),
	Whole(Vec<Option<IndexEntry>>, Half),
}

/// a file of a change whose conflict is to go away, which the files on the disk have nothing to do with
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Resolution {
	pub target: Target,
	pub path: PathBuf,
	pub solved: Solved,
}

/// a file in which jj wrote every side in full
struct Marked {
	conflicts: Vec<OpenConflict>,
	sides: Vec<Label>,
	originals: Vec<Label>,
}

impl Label {
	const NO_NEWLINE: &'static str = " (no terminating newline)";

	/// reads what jj puts together: a change, its first line in quotes and a remark, where each can be missing
	/// the line can have quotes and parentheses of its own, so the last quote is the end of it
	fn parse(label: &str) -> Self {
		let label = label.strip_suffix(Self::NO_NEWLINE).unwrap_or(label);
		let mut parts = label.splitn(3, ' ');
		let (letters, hash, rest) = (parts.next(), parts.next(), parts.next().unwrap_or_default());
		let change = letters.filter(|letters| Repository::is_change(letters)).zip(hash);
		let change = change.filter(|(_, hash)| Field::hash(hash.as_bytes()).is_some());
		let Some((letters, hash)) = change else {
			return Self { words: String::from(label), ..Self::default() };
		};
		let (words, remark) = match rest.strip_prefix('"').and_then(|rest| rest.rsplit_once('"')) {
			Some((words, remark)) => (words, remark.trim_start()),
			None => ("", rest),
		};
		let remark = remark.strip_prefix('(').and_then(|remark| remark.strip_suffix(')'));
		Self {
			change: Some((String::from(letters), String::from(hash))),
			words: String::from(words),
			remark: String::from(remark.unwrap_or_default()),
		}
	}

	/// the sides in what jj prints for a file that it has no markers for, such as a link
	fn listed(text: &[u8]) -> Vec<Self> {
		let text = String::from_utf8_lossy(text);
		let sides = text.lines().filter_map(|line| line.strip_prefix("  Adding "));
		let labels = sides.map(|side| {
			let label = side.split_once(" (").and_then(|(_, label)| label.strip_suffix(')'));
			label.map(Self::parse).unwrap_or_default()
		});
		labels.collect()
	}
}

impl Marked {
	/// the text behind the signs of a marker, which has to be exactly as long as the others of the file
	fn label(line: &[u8], sign: u8, length: usize) -> Option<&[u8]> {
		let signs = line.iter().take_while(|byte| **byte == sign).count();
		let label = line[signs..].trim_ascii_end();
		(signs == length && (label.is_empty() || label.starts_with(b" "))).then(|| label.trim_ascii_start())
	}

	/// whether a marker says "conflict 1 of 2", with the words that stand behind that
	fn is_number(label: &[u8], number: usize, count: usize, rest: &str) -> bool {
		label == format!("conflict {number} of {count}{rest}").as_bytes()
	}

	/// how many signs each marker has, and how many conflicts the file says it holds
	/// jj takes more of them than any line of the sides that looks like a marker has, so the longest is the real one
	fn measure(text: &[u8]) -> Option<(usize, usize)> {
		let firsts = text.split_inclusive(|byte| *byte == b'\n').filter_map(|line| {
			let length = line.iter().take_while(|byte| **byte == b'<').count();
			let count = Self::label(line, b'<', length)?.strip_prefix(b"conflict 1 of ")?;
			(length >= 7).then_some((length, Field::number(count)?))
		});
		firsts.max_by_key(|(length, _)| *length)
	}

	/// the conflicts of a file with so many sides, and nothing where anything in it isn't as jj writes it
	fn read(text: &[u8], count: usize) -> Option<Self> {
		let (length, total) = Self::measure(text)?;
		let mut at = 0;
		let lines = text.split_inclusive(|byte| *byte == b'\n').map(|line| {
			at += line.len();
			(at - line.len()..at, line)
		});
		let mut lines = lines.peekable();
		let is_marker = |line: &[u8]| b"<+->".iter().any(|sign| Self::label(line, *sign, length).is_some());
		let mut marked = Self { conflicts: Vec::new(), sides: Vec::new(), originals: Vec::new() };
		for number in 1..=total {
			let (start, first) = lines.find(|(_, line)| is_marker(line))?;
			if !Self::is_number(Self::label(first, b'<', length)?, number, total, "") {
				return None;
			}
			let (mut parts, mut labels) = (Vec::<Range<usize>>::new(), Vec::new());
			let end = loop {
				let (place, line) = lines.next()?;
				if let Some(label) = Self::label(line, b'>', length) {
					if !Self::is_number(label, number, total, " ends") {
						return None;
					}
					// with no newline behind the last marker, jj gave every part one that is in none of the files
					if !line.ends_with(b"\n") {
						let added = if first.ends_with(b"\r\n") { 2 } else { 1 };
						for part in &mut parts {
							let Range { start, end } = *part;
							*part = start..end.checked_sub(added).filter(|end| *end >= start)?;
						}
					}
					break place.end;
				}
				// a side is always followed by what the next one was made from
				let sign = if parts.len() % 2 == 0 { b'+' } else { b'-' };
				labels.push(Label::parse(&String::from_utf8_lossy(Self::label(line, sign, length)?)));
				let mut part = place.end..place.end;
				while let Some((place, _)) = lines.next_if(|(_, line)| !is_marker(line)) {
					part.end = place.end;
				}
				parts.push(part);
			};
			if parts.len() != 2 * count - 1 {
				return None;
			}
			let every = |from: usize| parts.iter().skip(from).step_by(2).cloned().collect::<Vec<_>>();
			let (sides, originals) = (every(0), every(1));
			let [here, there, more @ ..] = &sides[..] else {
				return None;
			};
			marked.conflicts.push(OpenConflict {
				block: start.start..end,
				here: here.clone(),
				there: there.clone(),
				more: more.to_vec(),
				originals,
				added: [0, 0],
			});
			if number == 1 {
				let mut labels = labels.into_iter();
				while let Some(side) = labels.next() {
					marked.sides.push(side);
					marked.originals.extend(labels.next());
				}
			}
		}
		// a marker behind the last conflict belongs to none
		lines.all(|(_, line)| !is_marker(line)).then_some(marked)
	}
}

impl Repository {
	/// how many files the number of conflicts is counted in
	const COUNTED: usize = 5;
	/// how many changes on top of one in conflict are looked at
	pub const ABOVE: usize = 100;

	/// the commit that a target is now, which has to be a single one that still counts
	pub async fn commit_of(&self, target: &Target) -> Result<String, Failure> {
		let commit = self.ask_about(target, "if(self.hidden(), \"-\", commit_id)").await?;
		Field::hash(&commit).ok_or(Failure::RewrittenSince)
	}

	/// what is in conflict in a change as it is now
	pub async fn conflicts_of(&self, target: &Target) -> Result<Conflicts, Failure> {
		let commit = self.commit_of(target).await?;
		let change = self.changes(&Self::revset(Some(OsStr::new(&commit)))?, 1).await?.pop();
		let files = self.in_conflict(&commit).await?;
		let above = if files.is_empty() { Vec::new() } else { self.in_conflict_above(&commit, &files).await? };
		Ok(Conflicts { change: change.ok_or(Failure::RewrittenSince)?, files, above })
	}

	/// the files that a commit has in conflict
	async fn in_conflict(&self, commit: &str) -> Result<Vec<InConflict>, Failure> {
		let template =
			"conflicted_files.map(|file| file.conflict_side_count() ++ \"\\0\" ++ file.path() ++ \"\\0\").join(\"\")";
		let revset = Self::revset(Some(OsStr::new(commit)))?;
		let listed = self.ask(|folder| Self::log_of(folder, template, revset)).await?;
		let mut fields = listed.split(|byte| *byte == 0);
		let mut files = Vec::new();
		while let (Some(sides), Some(path)) = (fields.next(), fields.next()) {
			let sides = Field::number(sides).ok_or(Failure::Unreadable(Unreadable::Log))?;
			files.push(InConflict { path: PathBuf::from(OsStr::from_bytes(path)), sides, conflicts: None });
		}
		Ok(files)
	}

	/// the changes on top of a commit that are in conflict in the same files, the closest one first
	async fn in_conflict_above(&self, commit: &str, files: &[InConflict]) -> Result<Vec<Above>, Failure> {
		let fields = ["\"\"", "commit_id", "description.first_line()"];
		let paths = "conflicted_files.len() ++ \"\\0\" ++ conflicted_files.map(|file| file.path() ++ \"\\0\").join(\"\")";
		let template = Self::template(&[&fields[..], &ChangeId::TEMPLATE, &[paths]].concat());
		let own = Self::revset(Some(OsStr::new(commit)))?;
		let revset = format!("({own}:: ~ {own}) & conflicts()");
		let listed = self.ask(|folder| Self::log_of(folder, &template, revset).option("--limit", Self::ABOVE.to_string()));
		let listed = listed.await?;
		let mut fields = listed.split(|byte| *byte == 0);
		let mut above = Vec::new();
		// every row begins with an empty field, and behind the last one there is nothing more
		while let (Some(_), Some(commit)) = (fields.next(), fields.next()) {
			let mut row = || {
				let subject = OsString::from_vec(fields.next()?.to_vec());
				let change = ChangeId::parse([fields.next()?, fields.next()?, fields.next()?])?;
				let count = Field::number(fields.next()?)?;
				let paths = fields.by_ref().take(count).map(|path| PathBuf::from(OsStr::from_bytes(path)));
				let paths = paths.collect::<Vec<_>>();
				Some(Above { change, commit: Field::hash(commit)?, subject, paths })
			};
			let mut row = row().ok_or(Failure::Unreadable(Unreadable::Log))?;
			row.paths.retain(|path| files.iter().any(|file| file.path == *path));
			above.extend((!row.paths.is_empty()).then_some(row));
		}
		above.reverse();
		Ok(above)
	}

	/// the same with how many conflicts the first files have, because jj has to be asked for each of them alone
	pub async fn counted_conflicts_of(&self, target: &Target) -> Result<Conflicts, Failure> {
		let mut conflicts = self.conflicts_of(target).await?;
		for file in conflicts.files.iter_mut().take(Self::COUNTED) {
			let text = self.marked_text(&conflicts.change.hash, &file.path).await?;
			let marked = FileDiff::without_lines(&text).is_none().then(|| Marked::read(&text, file.sides)).flatten();
			file.conflicts = marked.map(|marked| marked.conflicts.len());
		}
		Ok(conflicts)
	}

	/// a file in conflict with every side in full, whatever my own settings want the markers to look like
	async fn marked_text(&self, commit: &str, path: &Path) -> Result<Vec<u8>, Failure> {
		let revset = Self::revset(Some(OsStr::new(commit)))?;
		let show = ["file", "show", "--template=\"\"", "--config=ui.conflict-marker-style=\"snapshot\""];
		self.ask(|folder| Invocation::jj(Effect::Reads, folder, &show).option("--revision", revset).paths([path])).await
	}

	/// a file in conflict with what there is to choose from
	pub async fn conflict_in(&self, commit: &str, path: &Path) -> Result<Opened, Failure> {
		let files = self.in_conflict(commit).await?;
		let count = files.iter().find(|file| file.path == path).ok_or(Failure::ChangedSince)?.sides;
		let text = self.marked_text(commit, path).await?;
		let entries = self.sides_of(commit, path).await?;
		let marked = Marked::read(&text, count);
		let (mut sides, originals) = match &marked {
			Some(marked) => (marked.sides.clone(), marked.originals.clone()),
			None => (Label::listed(&text), Vec::new()),
		};
		sides.resize(count, Label::default());
		let is_file = |side: &Option<IndexEntry>| side.as_ref().is_none_or(|side| side.mode.starts_with("100"));
		let choices = if entries.len() != count || !entries.iter().all(is_file) {
			Choices::Nothing
		} else if entries.iter().any(Option::is_none) {
			Choices::Whole(NoLines::OneSided, entries)
		} else {
			match (FileDiff::without_lines(&text), marked) {
				(Some(Body::Binary), _) => Choices::Whole(NoLines::NotText, entries),
				(Some(_), _) => Choices::Whole(NoLines::TooLarge, entries),
				(None, None) => Choices::Whole(NoLines::NotAsWritten, entries),
				(None, Some(Marked { conflicts, .. })) => {
					let stages = (0..).zip(entries.into_iter().flatten());
					Choices::Lines(Conflicted {
						path: path.to_path_buf(),
						step: None,
						stages: stages.map(|(stage, entry)| IndexEntry { stage, ..entry }).collect(),
						disk: text,
						conflicts,
					})
				}
			}
		};
		Ok(Opened { sides, originals, choices })
	}

	/// what each side has at a name, in the order in which jj writes the sides
	/// the commit that git has for a change in conflict holds a whole tree for each of them
	async fn sides_of(&self, commit: &str, path: &Path) -> Result<Vec<Option<IndexEntry>>, Failure> {
		let count = self.git.entries_at(commit, &[]).await?;
		let count = count.iter().filter(|(name, _)| name.as_os_str().as_bytes().starts_with(b".jjconflict-side-")).count();
		// with a tree that a side was made from behind every side but the last
		let trees = (0..(2 * count).saturating_sub(1)).map(|place| {
			let kind = if place % 2 == 0 { "side" } else { "base" };
			Path::new(&format!(".jjconflict-{kind}-{}", place / 2)).join(path)
		});
		let trees = trees.collect::<Vec<_>>();
		if trees.is_empty() {
			return Ok(Vec::new());
		}
		let held = self.git.entries_at(commit, &trees.iter().map(|tree| tree.as_os_str()).collect::<Vec<_>>()).await?;
		let entry = |tree: &PathBuf| held.iter().find(|(name, _)| name == tree).map(|(_, entry)| entry.clone());
		Ok(Self::without_pairs(trees.iter().map(entry).collect()))
	}

	/// the sides that are left where a side and what another one was made from are the same, which jj takes out of
	/// the conflict of a file in just this order
	fn without_pairs(mut values: Vec<Option<IndexEntry>>) -> Vec<Option<IndexEntry>> {
		let mut side = 0;
		while side < values.len() {
			match (1..values.len()).step_by(2).find(|original| values[*original] == values[side]) {
				Some(original) => {
					values.swap(original + 1, side);
					values.drain(original..original + 2);
				}
				None => side += 2,
			}
		}
		values.into_iter().step_by(2).collect()
	}

	/// writes what was chosen into the change, while everything about the file is still as it was shown
	/// an edit of the same file on the disk is a part of the current change by now, and makes such a difference
	pub(super) async fn resolve_file(&self, resolution: &Resolution, alone: &Arc<File>) -> Result<Done, Failure> {
		let Resolution { target, path, solved } = resolution;
		let before = self.latest_operation().await?;
		let commit = self.commit_of(target).await?;
		let now = self.conflict_in(&commit, path).await?;
		let count = now.sides.len();
		let solve = |tool: &'static str| {
			let solve = Invocation::jj(Effect::Writes, self.folder(), &["resolve", tool]);
			solve.option("--revision", Self::as_seen(&commit)).operand(Self::fileset(path))
		};
		// jj takes a side of two by itself, also where that has no file, and so do its words for it
		let of_two = |half: Half| match half {
			_ if count != 2 => None,
			Half::Here => Some("--tool=:ours"),
			Half::There => Some("--tool=:theirs"),
			Half::More(_) => None,
		};
		let (content, whole) = match (solved, now.choices) {
			(Solved::Lines(shown, picks), Choices::Lines(now)) if *shown == now => {
				let content = shown.with(picks).ok_or(Failure::ChangedSince)?;
				// jj takes an empty file for an editor that was called off, and then one side is all that there is
				let side = match picks[..] {
					[Pick::Here] if content.is_empty() => of_two(Half::Here),
					[Pick::There] if content.is_empty() => of_two(Half::There),
					_ => None,
				};
				(Some(content), side)
			}
			(Solved::Whole(shown, half), Choices::Whole(_, now)) if *shown == now => {
				match (of_two(*half), &now.get(half.place())) {
					(Some(tool), _) => (None, Some(tool)),
					(None, None) => return Err(Failure::ChangedSince),
					(None, Some(None)) => (None, None),
					(None, Some(Some(entry))) => {
						let content = self.git.content_up_to(&Version::Stored(entry.blob.clone()), usize::MAX).await?;
						let VersionContent::Bytes(content) = content else {
							return Err(Failure::ChangedSince);
						};
						(Some(content), None)
					}
				}
			}
			_ => return Err(Failure::ChangedSince),
		};
		match (whole, content) {
			(Some(tool), _) => self.run_as_seen(solve(tool)?, &[&commit], alone).await?,
			(None, Some(content)) => {
				let passage = self.git.runner().passage().map_err(Failure::unwritable)?;
				let file = passage.file();
				fs::write(&file, content).await.map_err(Failure::unwritable)?;
				// jj puts the name of a file of its own behind this, which then gets everything that is in this one
				let copy = format!("ui.editor=[\"/bin/cp\", {}]", Invocation::quoted(&file.to_string_lossy()));
				self.run_as_seen(solve("--tool=:editor")?.option("--config", copy), &[&commit], alone).await?
			}
			(None, None) => {
				let restore = Invocation::jj(Effect::Writes, self.folder(), &["restore", "--from=root()"]);
				let restore = restore.option("--into", Self::as_seen(&commit)).operand(Self::fileset(path))?;
				self.run_as_seen(restore, &[&commit], alone).await?
			}
		};
		// the change is another commit by now, which one version of several can't be followed to
		let left = match self.commit_of(target).await {
			Ok(commit) => self.in_conflict(&commit).await.ok(),
			Err(_) => None,
		};
		let is_last = left.is_some_and(|left| left.is_empty());
		let note = if is_last { ", the last file in conflict in this change" } else { "" };
		let title = format!("Resolve {}", path.display());
		self.made_as(&before, title, String::from(note)).await
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{Choices, Label, Opened, Resolution, Solved},
		crate::{
			git::{Half, NoLines, Pick},
			jj::{Action, Target},
			sandbox::Sandbox,
			vcs::{Done, Failure},
		},
		std::{
			fs,
			os::unix::fs::symlink,
			path::{Path, PathBuf},
		},
	};

	impl Sandbox {
		/// what a commit has for a file, which is the place that it leads to for a link
		fn jj_content(&self, folder: &Path, revset: &str, name: &str) -> Option<Vec<u8>> {
			let commit = self.jj_id(folder, revset);
			let entry = smol::block_on(self.open(folder).entries_at(&commit, &[name.as_ref()])).expect("a list").pop()?.1;
			let content = smol::block_on(self.open(folder).content(&crate::vcs::Version::Stored(entry.blob)));
			match content.expect("readable") {
				crate::vcs::VersionContent::Bytes(content) => Some(content),
				crate::vcs::VersionContent::TooLarge(size) => panic!("{size} bytes"),
			}
		}

		/// a merge of some sides that each made something else of one file, where nothing means that a side has none
		/// the current change is an empty one on top of the merge
		pub fn jj_sides(&self, folder: &Path, name: &str, base: Option<&[u8]>, sides: &[Option<&[u8]>]) {
			const SIDES: [&str; 4] = ["one", "two", "three", "four"];
			const MESSAGES: [&str; 4] = ["--message=one", "--message=two", "--message=three", "--message=four"];
			let file = folder.join(name);
			let write = |content: Option<&[u8]>| match content {
				Some(content) => fs::write(&file, content).expect("a file"),
				None => drop(fs::remove_file(&file)),
			};
			write(base);
			self.jj(folder, &["commit", "--message=base"]);
			for (place, side) in sides.iter().enumerate() {
				self.jj(folder, &["new", "subject(base)", MESSAGES[place]]);
				self.jj(folder, &["bookmark", "create", SIDES[place]]);
				write(*side);
			}
			self.jj(folder, &[&["new", "--message=merge"], &SIDES[..sides.len()]].concat());
			self.jj(folder, &["new", "--message=top"]);
		}

		/// a merge of two sides with several files in conflict, and an empty change on top of it
		pub fn jj_files_in_conflict(&self, folder: &Path, names: &[&str]) {
			let write = |content: &str| names.iter().for_each(|name| fs::write(folder.join(name), content).expect("a file"));
			write("0\n");
			self.jj(folder, &["commit", "--message=start"]);
			for (message, side) in [("--message=one", "1\n"), ("--message=two", "2\n")] {
				self.jj(folder, &["new", "subject(start)", message]);
				write(side);
			}
			self.jj(folder, &["new", "subject(one)", "subject(two)", "--message=merge"]);
			self.jj(folder, &["new", "--message=top"]);
		}

		fn jj_opened(&self, folder: &Path, revset: &str, name: &str) -> Result<Opened, Failure> {
			let commit = self.jj_id(folder, revset);
			smol::block_on(self.open_jj(folder).conflict_in(&commit, Path::new(name)))
		}

		/// the change that a revset stands for with a file of it solved
		fn jj_solved(&self, folder: &Path, revset: &str, name: &str, solved: Solved) -> Action {
			let target = Target::Change(self.jj_change(folder, revset));
			Action::Resolve(Box::new(Resolution { target, path: PathBuf::from(name), solved }))
		}

		/// takes one side everywhere, by its lines where the file has some
		pub(in crate::jj) fn jj_take(&self, folder: &Path, revset: &str, name: &str, side: Half) -> Action {
			let solved = match self.jj_opened(folder, revset, name).expect("in conflict").choices {
				Choices::Lines(file) => {
					let picks = vec![side.pick(); file.conflicts.len()];
					Solved::Lines(file, picks)
				}
				Choices::Whole(_, sides) => Solved::Whole(sides, side),
				Choices::Nothing => panic!("nothing to take"),
			};
			self.jj_solved(folder, revset, name, solved)
		}
	}

	#[test]
	fn parse_test_labels_with_quotes_and_remarks_in_the_description() {
		let label = |change: bool, words: &str, remark: &str| Label {
			change: change.then(|| (String::from("nqrvuszk"), String::from("f6875072"))),
			words: String::from(words),
			remark: String::from(remark),
		};
		for (text, expected) in [
			("nqrvuszk f6875072 \"left\"", label(true, "left", "")),
			("nqrvuszk f6875072", label(true, "", "")),
			("nqrvuszk f6875072 (rebased revision)", label(true, "", "rebased revision")),
			("nqrvuszk f6875072 \"a \"b\" (c)\"", label(true, "a \"b\" (c)", "")),
			("nqrvuszk f6875072 \"a\" (rebase destination)", label(true, "a", "rebase destination")),
			("nqrvuszk f6875072 \"a\" (rebased revision) (no terminating newline)", label(true, "a", "rebased revision")),
			("side #1", label(false, "side #1", "")),
			("", label(false, "", "")),
		] {
			assert_eq!(Label::parse(text), expected, "{text}");
		}
	}

	#[test]
	fn resolve_test_every_side_comes_back_byte_for_byte() {
		let sandbox = Sandbox::new();
		// each side changes the same place, so that one of them everywhere is the whole file of that side
		let cases: [(&str, [&[u8]; 4]); 7] = [
			("plain", [b"a\nx\nb\n", b"a\n1\nb\n", b"a\n2\n2\nb\n", b"a\nb\n"]),
			("no newline", [b"a\nx", b"a\n1", b"a\n2\n", b"a\n3\n\n"]),
			("windows", [b"a\r\nx\r\nb\r\n", b"a\r\n1\r\nb\r\n", b"a\r\n2\r\nb\r\n", b"a\r\n3\r\nb\r\n"]),
			("windows without one", [b"a\r\nx", b"a\r\n1", b"a\r\n2\r\n", b"a\r\n3"]),
			("a \"b\" 'c' $d", [b"x\n", b"1\n", b"2\n", b"3\n"]),
			("binary", [b"x\0", b"1\0", b"2\0\n", b"3\0"]),
			(
				"markers",
				[
					b"<<<<<<< conflict 1 of 1\nx\n",
					b"<<<<<<< conflict 1 of 1\n+++++++ a\n1\n>>>>>>> conflict 1 of 1 ends\n",
					b"<<<<<<< conflict 1 of 1\n<<<<<<<<<<<< conflict 1 of 3\n",
					b"<<<<<<< conflict 1 of 1\n=======\n",
				],
			),
		];
		for count in [2, 3] {
			for (number, (name, [base, sides @ ..])) in cases.iter().enumerate() {
				let folder = sandbox.jj_repository(&format!("{count} {number}"));
				let sides = &sides[..count];
				sandbox.jj_sides(&folder, name, Some(base), &sides.iter().map(|side| Some(*side)).collect::<Vec<_>>());
				let opened = sandbox.jj_opened(&folder, "@-", name).expect("in conflict");
				let names = opened.sides.iter().map(|side| side.words.as_str()).collect::<Vec<_>>();
				assert_eq!(names, ["one", "two", "three"][..count], "{name}");
				let current = sandbox.jj_change(&folder, "@");
				for (place, side) in sides.iter().enumerate() {
					let before = sandbox.jj_id(&folder, "@");
					let states = sandbox.jj_states(&folder);
					let taken = sandbox.jj_take(&folder, "@-", name, Half::at(place));
					let done = sandbox.jj_apply(&folder, taken).expect("resolved");
					let Done::Made { back, note } = done else { panic!("{name}: {done:?}") };
					assert_eq!(note, ", the last file in conflict in this change");
					// one operation, and the change on top of it has the result too
					assert_eq!(sandbox.jj_states(&folder), states + 1, "{name}");
					for revset in ["@-", "@"] {
						assert_eq!(sandbox.jj_file(&folder, revset, name).as_deref(), Some(*side), "{count} {name} {place}");
					}
					assert_eq!(fs::read(folder.join(name)).expect("on the disk"), *side, "{name}");
					assert_eq!(sandbox.jj_change(&folder, "@"), current);
					sandbox.jj_apply(&folder, Action::Undo(back)).expect("undone");
					assert_eq!(sandbox.jj_id(&folder, "@"), before, "{name}");
				}
			}
		}
	}

	#[test]
	fn resolve_test_picks_of_different_sides_land_where_they_were_made() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("picks");
		let file = |first: &str, last: &str| format!("{first}\nk\nl\nm\nn\no\n{last}\n").into_bytes();
		let sides = [file("1", "one"), file("2", "two"), file("3", "three")];
		let sides = sides.iter().map(|side| Some(&side[..])).collect::<Vec<_>>();
		sandbox.jj_sides(&folder, "file", Some(&file("0", "zero")), &sides);
		let Choices::Lines(shown) = sandbox.jj_opened(&folder, "@-", "file").expect("in conflict").choices else {
			panic!("no lines")
		};
		assert_eq!(shown.conflicts.len(), 2);
		// a side that isn't there is no pick
		assert_eq!(shown.with(&[Pick::More(1), Pick::Here]), None);
		let solved = Solved::Lines(shown, vec![Pick::More(0), Pick::Here]);
		let action = sandbox.jj_solved(&folder, "@-", "file", solved);
		sandbox.jj_apply(&folder, action).expect("resolved");
		assert_eq!(sandbox.jj_file(&folder, "@-", "file"), Some(file("3", "one")));
	}

	#[test]
	fn resolve_test_deleted_and_empty_sides() {
		let sandbox = Sandbox::new();
		type Sides = &'static [Option<&'static [u8]>];
		let cases: [(Sides, bool); 4] = [
			(&[None, Some(b"2\n")], true),
			(&[Some(b"1\n"), None, Some(b"3\n")], true),
			(&[Some(b""), Some(b"2\n")], false),
			(&[Some(b"1\n"), Some(b"")], false),
		];
		for (number, (sides, is_whole)) in cases.into_iter().enumerate() {
			let folder = sandbox.jj_repository(&format!("case {number}"));
			sandbox.jj_sides(&folder, "file", Some(b"x\n"), sides);
			let choices = sandbox.jj_opened(&folder, "@-", "file").expect("in conflict").choices;
			assert_eq!(matches!(choices, Choices::Whole(NoLines::OneSided, _)), is_whole, "{number}: {choices:?}");
			for (place, side) in sides.iter().enumerate() {
				let taken = sandbox.jj_take(&folder, "@-", "file", Half::at(place));
				let done = sandbox.jj_apply(&folder, taken).expect("resolved");
				let Done::Made { back, .. } = done else { panic!("{done:?}") };
				assert_eq!(sandbox.jj_file(&folder, "@-", "file").as_deref(), *side, "{number} {place}");
				assert_eq!(fs::read(folder.join("file")).ok().as_deref(), *side, "{number} {place}");
				sandbox.jj_apply(&folder, Action::Undo(back)).expect("undone");
			}
		}
	}

	#[test]
	fn resolve_test_sides_that_jj_takes_out_of_a_conflict_are_not_offered() {
		let sandbox = Sandbox::new();
		// the side that left the file as it was is none, wherever it stands
		for (number, sides) in
			[[None, Some("2"), Some("3")], [Some("1"), None, Some("3")], [Some("1"), Some("2"), None]].into_iter().enumerate()
		{
			let folder = sandbox.jj_repository(&format!("same {number}"));
			// without text only what the trees hold says what a side is
			let content = sides.map(|side| format!("{}\0", side.unwrap_or("x")).into_bytes());
			let given = content.iter().map(|side| Some(&side[..])).collect::<Vec<_>>();
			// every side has to do something, or it is no change of its own
			sandbox.jj_sides(&folder, "file", Some(b"x\0"), &given);
			let left = content.iter().filter(|side| side[..] != *b"x\0").collect::<Vec<_>>();
			let opened = sandbox.jj_opened(&folder, "@-", "file").expect("in conflict");
			assert_eq!(opened.sides.len(), 2);
			for (place, content) in left.iter().enumerate() {
				let taken = sandbox.jj_take(&folder, "@-", "file", Half::at(place));
				let Ok(Done::Made { back, .. }) = sandbox.jj_apply(&folder, taken) else { panic!("not resolved") };
				assert_eq!(sandbox.jj_file(&folder, "@-", "file").as_ref(), Some(*content), "{number} {place}");
				// the name beside a side is the one of the change that it comes from
				let name = ["1", "2", "3"].iter().position(|side| content.starts_with(side.as_bytes())).expect("a side");
				assert_eq!(opened.sides[place].words, ["one", "two", "three"][name], "{number} {place}");
				sandbox.jj_apply(&folder, Action::Undo(back)).expect("undone");
			}
		}
	}

	#[test]
	fn resolve_test_file_that_i_edited_since_is_left_alone() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("edited");
		sandbox.jj_sides(&folder, "file", Some(b"x\nend\n"), &[Some(b"1\nend\n"), Some(b"2\nend\n")]);
		sandbox.jj(&folder, &["edit", "subject(merge)"]);
		let taken = sandbox.jj_take(&folder, "@", "file", Half::Here);
		let file = folder.join("file");
		let marked = fs::read_to_string(&file).expect("markers");
		// both with the conflict still in it and without
		for edited in [marked.replace("end\n", "my end\n"), marked.replace("+1\n", "+mine\n"), String::from("solved\n")] {
			assert_ne!(edited, marked);
			fs::write(&file, &edited).expect("written");
			assert_eq!(sandbox.jj_apply(&folder, taken.clone()), Err(Failure::ChangedSince), "{edited}");
			assert_eq!(fs::read_to_string(&file).expect("still there"), edited);
		}
	}

	#[test]
	fn resolve_test_rewritten_change_is_followed_and_one_that_is_gone_is_refused() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("rewritten");
		sandbox.jj_sides(&folder, "file", Some(b"x\n"), &[Some(b"1\n"), Some(b"2\n")]);
		let taken = sandbox.jj_take(&folder, "@-", "file", Half::There);
		// a new description says nothing about the file
		sandbox.jj(&folder, &["describe", "@-", "--message=other words"]);
		let Ok(Done::Made { back, .. }) = sandbox.jj_apply(&folder, taken.clone()) else { panic!("not resolved") };
		assert_eq!(sandbox.jj_file(&folder, "@-", "file").as_deref(), Some(&b"2\n"[..]));
		// it is solved by now
		assert_eq!(sandbox.jj_apply(&folder, taken.clone()), Err(Failure::ChangedSince));
		sandbox.jj_apply(&folder, Action::Undo(back)).expect("undone");
		// another side is another conflict
		fs::write(folder.join("other"), "1").expect("written");
		sandbox.jj(&folder, &["abandon", "@-"]);
		assert_eq!(sandbox.jj_apply(&folder, taken), Err(Failure::RewrittenSince));
	}

	#[test]
	fn resolve_test_immutable_change_is_refused_in_the_words_of_jj() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("immutable");
		sandbox.jj_sides(&folder, "file", Some(b"x\n"), &[Some(b"1\n"), Some(b"2\n")]);
		let taken = sandbox.jj_take(&folder, "@-", "file", Half::There);
		sandbox.jj(&folder, &["config", "set", "--repo", "revset-aliases.\"immutable_heads()\"", "subject(merge)"]);
		let refused = sandbox.jj_apply(&folder, taken).expect_err("refused");
		assert!(refused.to_string().contains("immutable"), "{refused}");
		assert!(matches!(sandbox.jj_opened(&folder, "@-", "file").expect("there").choices, Choices::Lines(_)));
	}

	#[test]
	fn conflict_in_test_link_has_its_sides_named_and_nothing_to_choose() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("link");
		sandbox.jj_sides(&folder, "file", Some(b"x\n"), &[Some(b"1\n"), Some(b"2\n")]);
		sandbox.jj(&folder, &["edit", "two"]);
		fs::remove_file(folder.join("file")).expect("removed");
		symlink("elsewhere", folder.join("file")).expect("a link");
		sandbox.jj(&folder, &["edit", "subject(top)"]);
		let opened = sandbox.jj_opened(&folder, "@-", "file").expect("in conflict");
		assert_eq!(opened.choices, Choices::Nothing);
		assert_eq!(opened.sides.iter().map(|side| side.words.as_str()).collect::<Vec<_>>(), ["one", "two"]);
		// the commands that the view names for it do what they say
		let (_, hash) = opened.sides[1].change.clone().expect("a change");
		let from: &'static str = format!("--from={hash}").leak();
		sandbox.jj(&folder, &["restore", from, "--into=@-", "root-file:\"file\""]);
		assert_eq!(sandbox.jj_content(&folder, "@-", "file").as_deref(), Some(&b"elsewhere"[..]));
		assert_eq!(sandbox.jj_opened(&folder, "@-", "file"), Err(Failure::ChangedSince));
	}

	#[test]
	fn conflicts_of_test_counts_and_the_changes_on_top_in_the_same_files() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("above");
		let file = |side: &str| format!("{side}\nk\nl\nm\nn\no\n{side}\n").into_bytes();
		sandbox.jj_sides(&folder, "file", Some(&file("0")), &[Some(&file("1")), Some(&file("2"))]);
		let of = |revset: &str| {
			let target = Target::Change(sandbox.jj_change(&folder, revset));
			smol::block_on(sandbox.open_jj(&folder).counted_conflicts_of(&target)).expect("known")
		};
		let conflicts = of("@-");
		assert_eq!(conflicts.change.subject, "merge");
		let files = conflicts.files.iter().map(|file| (file.path.to_str(), file.sides, file.conflicts)).collect::<Vec<_>>();
		assert_eq!(files, [(Some("file"), 2, Some(2))]);
		let above = conflicts.above.iter().map(|above| (above.subject.to_str(), above.paths.len())).collect::<Vec<_>>();
		assert_eq!(above, [(Some("top"), 1)]);
		assert_eq!(of("@").above, []);
		assert_eq!((of("one").files, of("one").above), (Vec::new(), Vec::new()));
	}
}
