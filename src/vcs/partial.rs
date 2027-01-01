use {
	super::{Hunk, Line, LineKind},
	std::collections::BTreeSet,
};

/// one line of a diff, named by the hunk it is in and its place in that hunk
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct LineId {
	pub hunk: usize,
	pub line: usize,
}

impl LineId {
	/// every changed line of some hunks together with its name, the unchanged lines between them left out
	pub fn changes(hunks: &[Hunk]) -> impl Iterator<Item = (Self, &Line)> {
		hunks.iter().enumerate().flat_map(|(hunk_index, hunk)| {
			let lines = hunk.lines.iter().enumerate().filter(|(_, line)| line.kind != LineKind::Context);
			lines.map(move |(line_index, line)| (Self { hunk: hunk_index, line: line_index }, line))
		})
	}
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PartialError {
	/// the content is not what the diff was made from, so nothing may be built on it
	Mismatch,
	/// the picked changes can't be separated from a change of the final line feed
	UnterminatedLine,
}

/// content with some of a diff's changes applied
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Applied {
	pub content: Vec<u8>,
	/// the selection had to grow, because the last line of a file can't change without its line feed
	pub widened: bool,
}

/// which of the two halves of a diff's changes go into the result
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Take {
	/// only the picked changes, which is what staging them means
	Picked,
	/// every change except the picked ones, which is what unstaging or discarding them means
	Rest,
}

impl Applied {
	/// applies part of the changes in `hunks` to `old`, the content those hunks were made from
	pub fn new(hunks: &[Hunk], old: &[u8], picked: &BTreeSet<LineId>, take: Take) -> Result<Self, PartialError> {
		match (Self::content(hunks, old, picked, take), take) {
			(Ok(content), _) => Ok(Self { content, widened: false }),
			// only when taking the picked lines can the selection grow, by the one change that gives the old last line
			// its line feed, and growing it for the rest would throw away changes that nobody picked
			(Err(PartialError::UnterminatedLine), Take::Picked) => {
				let content = Self::content(hunks, old, &Self::widen(hunks, picked), take)?;
				Ok(Self { content, widened: true })
			}
			(Err(error), _) => Err(error),
		}
	}

	fn content(hunks: &[Hunk], old: &[u8], picked: &BTreeSet<LineId>, take: Take) -> Result<Vec<u8>, PartialError> {
		let old_lines = old.split_inclusive(|byte| *byte == b'\n').collect::<Vec<_>>();
		let mut content = Vec::with_capacity(old.len());
		let mut next = 0;
		for (hunk_index, hunk) in hunks.iter().enumerate() {
			// a hunk that only adds names the line it comes after, every other hunk names its first line
			let start = if hunk.old_count == 0 {
				hunk.old_start
			} else {
				hunk.old_start.checked_sub(1).ok_or(PartialError::Mismatch)?
			};
			let before = old_lines.get(next..start).ok_or(PartialError::Mismatch)?;
			before.iter().try_for_each(|line| Self::push(&mut content, line))?;
			next = start;
			for (line_index, line) in hunk.lines.iter().enumerate() {
				let is_picked = picked.contains(&LineId { hunk: hunk_index, line: line_index });
				let applies = is_picked == (take == Take::Picked);
				if line.kind == LineKind::Added {
					if applies {
						Self::push(&mut content, &line.content)?;
						if line.ends_with_newline {
							content.push(b'\n');
						}
					}
					continue;
				}
				// the diff must describe exactly this content, line by line, or it belongs to something else
				let old_line = old_lines.get(next).ok_or(PartialError::Mismatch)?;
				let (text, ends_with_newline) = match old_line.split_last() {
					Some((b'\n', text)) => (text, true),
					_ => (*old_line, false),
				};
				if text != line.content || ends_with_newline != line.ends_with_newline {
					return Err(PartialError::Mismatch);
				}
				next += 1;
				if line.kind == LineKind::Context || !applies {
					Self::push(&mut content, old_line)?;
				}
			}
		}
		old_lines[next..].iter().try_for_each(|line| Self::push(&mut content, line))?;
		Ok(content)
	}

	/// takes the picked changes out of `new`, the content that the hunks lead to, and leaves every other line of it
	/// as it is, byte for byte
	/// the lines are those of a working file, which git can have shown in another form: without the line ends of
	/// windows, or as a filter of the repository made them, so only the lines that go are compared with what was
	/// shown, and the caller has git say what it makes of the result
	pub fn without(hunks: &[Hunk], new: &[u8], picked: &BTreeSet<LineId>) -> Result<Vec<u8>, PartialError> {
		let new_lines = new.split_inclusive(|byte| *byte == b'\n').collect::<Vec<_>>();
		let mut content = Vec::with_capacity(new.len());
		let mut next = 0;
		for (hunk_index, hunk) in hunks.iter().enumerate() {
			// a hunk that only removes names the line it comes after, every other hunk names its first line
			let start = if hunk.new_count == 0 {
				hunk.new_start
			} else {
				hunk.new_start.checked_sub(1).ok_or(PartialError::Mismatch)?
			};
			let before = new_lines.get(next..start).ok_or(PartialError::Mismatch)?;
			before.iter().try_for_each(|line| Self::push(&mut content, line))?;
			next = start;
			// where git showed lines of the file without the line end of windows that they have, a line that
			// comes back gets that line end too, unless it was shown with one of its own
			let shown = hunk.lines.iter();
			let shown = shown.filter(|line| line.kind != LineKind::Removed);
			let mut pairs = new_lines[start..].iter().zip(shown);
			let is_converted = pairs.any(|(line, shown)| line.ends_with(b"\r\n") && !shown.content.ends_with(b"\r"));
			for (line_index, line) in hunk.lines.iter().enumerate() {
				let is_picked = picked.contains(&LineId { hunk: hunk_index, line: line_index });
				if line.kind == LineKind::Removed {
					if is_picked {
						Self::push(&mut content, &line.content)?;
						let misses_carriage_return = is_converted && !line.content.ends_with(b"\r");
						if line.ends_with_newline && misses_carriage_return {
							content.push(b'\r');
						}
						if line.ends_with_newline {
							content.push(b'\n');
						}
					}
					continue;
				}
				let new_line = new_lines.get(next).ok_or(PartialError::Mismatch)?;
				next += 1;
				if line.kind == LineKind::Context || !is_picked {
					Self::push(&mut content, new_line)?;
					continue;
				}
				// the line that goes must be the line that was shown, or a filter has moved the lines of the file
				// away from the lines of the diff
				let text = new_line.strip_suffix(b"\n").unwrap_or(new_line);
				let without_end = text.strip_suffix(b"\r").filter(|_| is_converted);
				if text != line.content && without_end != Some(&line.content[..]) {
					return Err(PartialError::Mismatch);
				}
			}
		}
		new_lines[next..].iter().try_for_each(|line| Self::push(&mut content, line))?;
		Ok(content)
	}

	/// a line can only follow one that ended with a line feed, or two lines would be glued into one
	fn push(content: &mut Vec<u8>, line: &[u8]) -> Result<(), PartialError> {
		if content.last().is_some_and(|last| *last != b'\n') {
			return Err(PartialError::UnterminatedLine);
		}
		content.extend_from_slice(line);
		Ok(())
	}

	/// adds the one change that gives the old last line its line feed: that line as removed, and the same line
	/// as added with a line feed, and where the diff has no such pair, nothing is added
	fn widen(hunks: &[Hunk], picked: &BTreeSet<LineId>) -> BTreeSet<LineId> {
		let pairs = hunks.iter().enumerate().flat_map(|(hunk_index, hunk)| {
			let unterminated = |line: &Line| line.kind == LineKind::Removed && !line.ends_with_newline;
			let pair = hunk.lines.iter().position(unterminated).and_then(|removed| {
				let content = &hunk.lines[removed].content;
				// in a file of windows the line end that the line gets has two bytes, and the first one is
				// shown as part of the line
				let same_with_line_feed = |line: &Line| {
					line.kind == LineKind::Added
						&& line.ends_with_newline
						&& (line.content == *content || line.content.strip_suffix(b"\r") == Some(&content[..]))
				};
				// the line with its line feed stands below the line without it, and the same line further up is
				// another line that nobody picked
				let mut below = hunk.lines[removed..].iter();
				Some([removed, removed + below.position(same_with_line_feed)?])
			});
			pair.into_iter().flatten().map(move |line| LineId { hunk: hunk_index, line })
		});
		picked.iter().copied().chain(pairs).collect()
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{Applied, LineId, PartialError, Take},
		crate::{
			git::{Body, FileDiff, Hunk, LineKind},
			sandbox::{Random, Sandbox},
		},
		std::{collections::BTreeSet, fs},
	};

	impl Hunk {
		/// the hunks git itself makes for a change from `old` to `new`
		fn between(old: &[u8], new: &[u8]) -> Vec<Self> {
			let sandbox = Sandbox::new();
			let repository = sandbox.repository("between");
			fs::write(repository.join("file"), old).expect("write");
			sandbox.git(&repository, &["add", "file"]);
			fs::write(repository.join("file"), new).expect("write");
			let diff = sandbox.git(&repository, &FileDiff::OPTIONS).output;
			match FileDiff::parse(&diff).expect("readable").pop().map(|file| file.body) {
				Some(Body::Text(hunks)) => hunks,
				None => Vec::new(),
				other => panic!("expected text, got {other:?}"),
			}
		}

		/// the changed lines whose content is one of `wanted`, to pick lines the way a user sees them
		fn pick(hunks: &[Self], wanted: &[(LineKind, &[u8])]) -> BTreeSet<LineId> {
			let lines = LineId::changes(hunks);
			let picked = lines.filter(|(_, line)| wanted.contains(&(line.kind, &line.content[..])));
			let picked = picked.map(|(id, _)| id).collect::<BTreeSet<_>>();
			assert_eq!(picked.len(), wanted.len(), "every wanted line exists exactly once");
			picked
		}

		fn changed(hunks: &[Self]) -> Vec<LineId> {
			LineId::changes(hunks).map(|(id, _)| id).collect()
		}
	}

	impl Random {
		/// up to `most` short lines drawn from few values, so that old and new share lines by chance
		fn lines(&mut self, most: u64) -> String {
			(0..self.next() % most).map(|_| format!("{}\n", self.next() % 6)).collect()
		}
	}

	impl Applied {
		fn text(hunks: &[Hunk], old: &[u8], picked: &BTreeSet<LineId>, take: Take) -> (String, bool) {
			let applied = Self::new(hunks, old, picked, take).expect("the selection applies");
			(String::from_utf8_lossy(&applied.content).into_owned(), applied.widened)
		}
	}

	#[test]
	fn new_test_one_added_and_one_removed_line_out_of_several_changes() {
		let old = b"one\ntwo\nthree\nfour\nfive\n";
		let new = b"one\n2\nthree\nextra\nfour\n5\n";
		let hunks = Hunk::between(old, new);
		let picked = Hunk::pick(&hunks, &[(LineKind::Added, b"extra"), (LineKind::Removed, b"five")]);
		assert_eq!(
			Applied::text(&hunks, old, &picked, Take::Picked),
			(String::from("one\ntwo\nthree\nextra\nfour\n"), false)
		);
		assert_eq!(
			Applied::text(&hunks, old, &picked, Take::Rest),
			(String::from("one\n2\nthree\nfour\nfive\n5\n"), false)
		);
	}

	#[test]
	fn new_test_lines_far_apart_in_separate_hunks() {
		let old = (1..=60).map(|number| format!("line {number}\n")).collect::<String>();
		let new = old
			.replace("line 5\n", "line five\n")
			.replace("line 30\n", "")
			.replace("line 55\n", "line 55\nline 55 and a half\n");
		let hunks = Hunk::between(old.as_bytes(), new.as_bytes());
		assert_eq!(hunks.len(), 3);
		let picked = Hunk::pick(&hunks, &[(LineKind::Added, b"line 55 and a half")]);
		let expected = old.replace("line 55\n", "line 55\nline 55 and a half\n");
		assert_eq!(Applied::text(&hunks, old.as_bytes(), &picked, Take::Picked), (expected, false));
		let expected = old.replace("line 5\n", "line five\n").replace("line 30\n", "");
		assert_eq!(Applied::text(&hunks, old.as_bytes(), &picked, Take::Rest), (expected, false));
	}

	#[test]
	fn new_test_all_changes_give_the_new_content_and_none_gives_the_old() {
		let mut random = Random(99);
		for round in 0..40 {
			let (mut old, mut new) = (random.lines(12), random.lines(12));
			// both with and without a final line feed, on either side
			if round % 3 == 0 {
				old.pop();
			}
			if round % 4 == 0 {
				new.pop();
			}
			let hunks = Hunk::between(old.as_bytes(), new.as_bytes());
			let all = Hunk::changed(&hunks).into_iter().collect::<BTreeSet<_>>();
			let none = BTreeSet::new();
			assert_eq!(Applied::text(&hunks, old.as_bytes(), &all, Take::Picked), (new.clone(), false), "{old:?} to {new:?}");
			assert_eq!(Applied::text(&hunks, old.as_bytes(), &none, Take::Rest), (new.clone(), false), "{old:?} to {new:?}");
			assert_eq!(
				Applied::text(&hunks, old.as_bytes(), &none, Take::Picked),
				(old.clone(), false),
				"{old:?} to {new:?}"
			);
			assert_eq!(Applied::text(&hunks, old.as_bytes(), &all, Take::Rest), (old.clone(), false), "{old:?} to {new:?}");
		}
	}

	#[test]
	fn new_test_any_selection_gives_whole_lines_from_one_of_the_two_sides() {
		let mut random = Random(7);
		for _ in 0..40 {
			let numbered =
				|prefix: &str, count: u64| (0..=count).map(|number| format!("{prefix}{number}\n")).collect::<String>();
			let (old, new) = (numbered("old ", random.next() % 10), numbered("new ", random.next() % 10));
			let hunks = Hunk::between(old.as_bytes(), new.as_bytes());
			let picked = Hunk::changed(&hunks).into_iter().filter(|_| random.next() % 2 == 0).collect::<BTreeSet<_>>();
			for take in [Take::Picked, Take::Rest] {
				let (result, widened) = Applied::text(&hunks, old.as_bytes(), &picked, take);
				let known = |line: &str| old.lines().chain(new.lines()).any(|known| known == line);
				assert!(result.lines().all(known) && result.ends_with('\n') && !widened, "{old:?} to {new:?} gave {result:?}");
			}
		}
	}

	#[test]
	fn new_test_line_added_after_a_last_line_without_a_line_feed() {
		let (old, new) = (b"a\nb", b"a\nb\nc\n");
		let hunks = Hunk::between(old, new);
		let picked = Hunk::pick(&hunks, &[(LineKind::Added, b"c")]);
		// staging c alone would glue it to b, so the line feed after b comes along and the app says so
		assert_eq!(Applied::text(&hunks, old, &picked, Take::Picked), (String::from("a\nb\nc\n"), true));
		// discarding c alone leaves b with its new line feed, which needs no help
		assert_eq!(Applied::text(&hunks, old, &picked, Take::Rest), (String::from("a\nb\n"), false));
	}

	#[test]
	fn new_test_widening_never_takes_or_drops_lines_that_were_not_picked() {
		let (old, new) = (b"a\nb", b"a\nb\nc\nd\ne\n");
		let hunks = Hunk::between(old, new);
		// staging c needs the line feed after b, and nothing else: d and e stay unstaged
		let c = Hunk::pick(&hunks, &[(LineKind::Added, b"c")]);
		assert_eq!(Applied::text(&hunks, old, &c, Take::Picked), (String::from("a\nb\nc\n"), true));
		// discarding only the line feed after b would have to drop c, d and e with it, so it is refused
		let b = BTreeSet::from([LineId { hunk: 0, line: 1 }, LineId { hunk: 0, line: 2 }]);
		assert_eq!(Applied::new(&hunks, old, &b, Take::Rest), Err(PartialError::UnterminatedLine));
		// taking c back out again is possible without touching anything else
		assert_eq!(Applied::text(&hunks, old, &c, Take::Rest), (String::from("a\nb\nd\ne\n"), false));
	}

	#[test]
	fn new_test_widening_takes_only_the_line_feed_of_the_old_last_line() {
		// b gets its line feed, with a new line before it and one after it
		let (old, new) = (b"a\nb", b"a\nX\nb\nY\n");
		let hunks = Hunk::between(old, new);
		let y = Hunk::pick(&hunks, &[(LineKind::Added, b"Y")]);
		assert_eq!(Applied::text(&hunks, old, &y, Take::Picked), (String::from("a\nb\nY\n"), true));
		// b is replaced altogether, so there is no line feed to give it, and nothing else may come along
		let (old, new) = (b"a\nb", b"a\nX\nY\n");
		let hunks = Hunk::between(old, new);
		let y = Hunk::pick(&hunks, &[(LineKind::Added, b"Y")]);
		assert_eq!(Applied::new(&hunks, old, &y, Take::Picked), Err(PartialError::UnterminatedLine));
	}

	#[test]
	fn new_test_last_line_losing_its_line_feed_together_with_other_changes() {
		let (old, new) = (b"a\nb\nc\n", b"a\nB\nc");
		let hunks = Hunk::between(old, new);
		// git shows this change as one block: both old lines removed, then both new lines added
		let shown =
			hunks[0].lines.iter().map(|line| (line.kind, &line.content[..], line.ends_with_newline)).collect::<Vec<_>>();
		let expected: [(LineKind, &[u8], bool); 5] = [
			(LineKind::Context, b"a", true),
			(LineKind::Removed, b"b", true),
			(LineKind::Removed, b"c", true),
			(LineKind::Added, b"B", true),
			(LineKind::Added, b"c", false),
		];
		assert_eq!(shown, expected);
		// lines keep the place they have in that block, so the added line lands after the old line that stays
		let picked = Hunk::pick(&hunks, &[(LineKind::Removed, b"b"), (LineKind::Added, b"B")]);
		assert_eq!(Applied::text(&hunks, old, &picked, Take::Picked), (String::from("a\nc\nB\n"), false));
		assert_eq!(Applied::text(&hunks, old, &picked, Take::Rest), (String::from("a\nb\nc"), false));
		// the new last line alone goes below the old lines, where it may end without a line feed
		let last = BTreeSet::from([LineId { hunk: 0, line: 4 }]);
		assert_eq!(Applied::text(&hunks, old, &last, Take::Picked), (String::from("a\nb\nc\nc"), false));
		// leaving out only the new B would put the unterminated c in front of nothing, which is fine too
		let only_b = Hunk::pick(&hunks, &[(LineKind::Added, b"B")]);
		assert_eq!(Applied::text(&hunks, old, &only_b, Take::Rest), (String::from("a\nc"), false));
		// keeping the old c with its line feed is the mirror image of the first case
		let both_c = BTreeSet::from([LineId { hunk: 0, line: 2 }, LineId { hunk: 0, line: 4 }]);
		assert_eq!(Applied::text(&hunks, old, &both_c, Take::Rest), (String::from("a\nc\nB\n"), false));
	}

	#[test]
	fn new_test_bytes_are_kept_exactly() {
		let old = b"dos\r\nlatin caf\xE9\r\nbroken \xFF\xFE\nmac\rstill mac\n";
		let new = b"dos changed\r\nlatin caf\xE9\r\nbroken \xFF\xFE\nadded \xC3\x28\r\nmac\rstill mac\n";
		let hunks = Hunk::between(old, new);
		let picked = Hunk::pick(&hunks, &[(LineKind::Added, b"added \xC3\x28\r")]);
		let applied = Applied::new(&hunks, old, &picked, Take::Picked).expect("applies");
		assert_eq!(applied.content, b"dos\r\nlatin caf\xE9\r\nbroken \xFF\xFE\nadded \xC3\x28\r\nmac\rstill mac\n");
	}

	#[test]
	fn new_test_content_that_is_not_what_the_diff_was_made_from_is_refused() {
		let old = b"one\ntwo\nthree\nfour\nfive\nsix\nseven\neight\n";
		let hunks = Hunk::between(old, b"one\ntwo\nthree\nfour\n5\nsix\nseven\neight\n");
		let picked = Hunk::changed(&hunks).into_iter().collect::<BTreeSet<_>>();
		for changed in [
			&b"one\ntwo\nTHREE\nfour\nfive\nsix\nseven\neight\n"[..],
			b"one\ntwo\nthree\nfour\nFIVE\nsix\nseven\neight\n",
			b"zero\none\ntwo\nthree\nfour\nfive\nsix\nseven\neight\n",
			b"one\ntwo\nthree\nfour\nfive\nsix\nseven\neight",
			b"one\ntwo\nthree\nfour\nfive\r\nsix\nseven\neight\n",
			b"one\ntwo\n",
			b"",
		] {
			for take in [Take::Picked, Take::Rest] {
				assert_eq!(
					Applied::new(&hunks, changed, &picked, take),
					Err(PartialError::Mismatch),
					"{:?}",
					String::from_utf8_lossy(changed)
				);
			}
		}
	}

	#[test]
	fn new_test_hunks_that_make_no_sense_never_panic() {
		let mut random = Random(5);
		let hunks = Hunk::between(b"a\nb\nc\nd\ne\nf\ng\nh\ni\nj\nk\nl\n", b"a\nB\nc\nd\ne\nf\ng\nh\ni\nj\nK\nl\nm");
		for _ in 0..3000 {
			let mut damaged = hunks.clone();
			for hunk in &mut damaged {
				match random.next() % 5 {
					0 => hunk.old_start = random.next() as usize % 40,
					1 => hunk.old_count = random.next() as usize % 3,
					2 => hunk.old_start = usize::MAX,
					3 => hunk.lines.truncate(random.next() as usize % 4),
					_ => hunk.lines.reverse(),
				}
			}
			if random.next() % 2 == 0 {
				damaged.reverse();
			}
			let picked = Hunk::changed(&damaged).into_iter().filter(|_| random.next() % 2 == 0).collect::<BTreeSet<_>>();
			let length = random.next() as usize % 40;
			let old = random.bytes(b"abcdefghijkl\n\n\n", length);
			Applied::new(&damaged, &old, &picked, Take::Picked).ok();
			Applied::new(&damaged, b"a\nb\nc\nd\ne\nf\ng\nh\ni\nj\nk\nl\n", &picked, Take::Rest).ok();
		}
	}

	#[test]
	fn without_test_any_selection_leaves_what_the_other_way_round_leaves() {
		let mut random = Random(77);
		for round in 0..60 {
			let (mut old, mut new) = (random.lines(12), random.lines(12));
			if round % 3 == 0 {
				old.pop();
			}
			if round % 4 == 0 {
				new.pop();
			}
			let hunks = Hunk::between(old.as_bytes(), new.as_bytes());
			let picked = Hunk::changed(&hunks).into_iter().filter(|_| random.next() % 2 == 0).collect::<BTreeSet<_>>();
			// the old content with every other change, and the new content without these changes, are the same file
			let from_old = Applied::new(&hunks, old.as_bytes(), &picked, Take::Rest).map(|kept| kept.content);
			assert_eq!(Applied::without(&hunks, new.as_bytes(), &picked), from_old, "{old:?} to {new:?} without {picked:?}");
		}
	}

	#[test]
	fn without_test_every_other_line_stays_as_the_file_has_it_where_git_showed_it_in_another_form() {
		// git showed the file without the line ends of windows
		let hunks = Hunk::between(b"one\ntwo\nthree\n", b"ONE\ntwo\nTHREE\nfour\n");
		let picked = Hunk::pick(&hunks, &[(LineKind::Removed, b"one"), (LineKind::Added, b"ONE")]);
		assert_eq!(
			Applied::without(&hunks, b"ONE\r\ntwo\r\nTHREE\r\nfour\r\n", &picked),
			Ok(b"one\r\ntwo\r\nTHREE\r\nfour\r\n".to_vec())
		);
		// a line that comes back at the very end has only the line before it to go by
		let picked = Hunk::pick(&hunks, &[(LineKind::Removed, b"three")]);
		assert_eq!(
			Applied::without(&hunks, b"ONE\r\ntwo\r\nTHREE\r\nfour\r\n", &picked),
			Ok(b"ONE\r\ntwo\r\nthree\r\nTHREE\r\nfour\r\n".to_vec())
		);
		// a filter of the repository kept the end of the last line to itself
		let hunks = Hunk::between(b"one\ntwo\noutput\n", b"one\npicked\ntwo\nstays\noutput\n");
		let picked = Hunk::pick(&hunks, &[(LineKind::Added, b"picked")]);
		assert_eq!(
			Applied::without(&hunks, b"one\npicked\ntwo\nstays\noutput of a long run\n", &picked),
			Ok(b"one\ntwo\nstays\noutput of a long run\n".to_vec())
		);
		// a file with fewer lines than the diff counts is not the file of the diff
		assert_eq!(Applied::without(&hunks, b"one\npicked\n", &picked), Err(PartialError::Mismatch));
	}

	#[test]
	fn without_test_line_that_is_not_the_line_that_was_shown_does_not_go() {
		// a filter of the repository kept the first line of the file to itself, so every line is one further down
		let hunks = Hunk::between(b"one\ntwo\n", b"picked\none\ntwo\n");
		let picked = Hunk::pick(&hunks, &[(LineKind::Added, b"picked")]);
		assert_eq!(Applied::without(&hunks, b"header\npicked\none\ntwo\n", &picked), Err(PartialError::Mismatch));
		// the same line with the line end of windows that git had hidden is the line that was shown
		assert_eq!(Applied::without(&hunks, b"picked\r\none\r\ntwo\r\n", &picked), Ok(b"one\r\ntwo\r\n".to_vec()));
	}

	#[test]
	fn without_test_line_that_never_had_the_line_end_of_windows_comes_back_without_it() {
		// git showed every line as it is, and only the new lines end the way windows ends them
		let (old, new) = (&b"one\ntwo\nthree\n"[..], &b"ONE\r\nTWO\r\nthree\n"[..]);
		let hunks = Hunk::between(old, new);
		let picked = Hunk::pick(&hunks, &[(LineKind::Removed, b"one")]);
		let from_old = Applied::new(&hunks, old, &picked, Take::Rest).map(|kept| kept.content);
		assert_eq!(Applied::without(&hunks, new, &picked), from_old);
		assert_eq!(from_old, Ok(b"one\nONE\r\nTWO\r\nthree\n".to_vec()));
	}

	#[test]
	fn without_test_hunks_that_make_no_sense_never_panic() {
		let mut random = Random(6);
		let hunks = Hunk::between(b"a\nb\nc\nd\ne\nf\ng\nh\ni\nj\nk\nl\n", b"a\nB\nc\nd\ne\nf\ng\nh\ni\nj\nK\nl\nm");
		for _ in 0..3000 {
			let mut damaged = hunks.clone();
			for hunk in &mut damaged {
				match random.next() % 5 {
					0 => hunk.new_start = random.next() as usize % 40,
					1 => hunk.new_count = random.next() as usize % 3,
					2 => hunk.new_start = usize::MAX,
					3 => hunk.lines.truncate(random.next() as usize % 4),
					_ => hunk.lines.reverse(),
				}
			}
			if random.next() % 2 == 0 {
				damaged.reverse();
			}
			let picked = Hunk::changed(&damaged).into_iter().filter(|_| random.next() % 2 == 0).collect::<BTreeSet<_>>();
			let length = random.next() as usize % 40;
			let new = random.bytes(b"abcdefghijkl\r\n\n\n", length);
			Applied::without(&damaged, &new, &picked).ok();
		}
	}

	#[test]
	fn new_test_widening_finds_the_old_last_line_where_the_same_line_was_also_added_further_up() {
		// b is added at the top, and the old last line b gets its line feed further down
		let (old, new) = (b"a\nb", b"b\na\nb\nY\n");
		let hunks = Hunk::between(old, new);
		let y = Hunk::pick(&hunks, &[(LineKind::Added, b"Y")]);
		assert_eq!(Applied::text(&hunks, old, &y, Take::Picked), (String::from("a\nb\nY\n"), true));
	}
}
