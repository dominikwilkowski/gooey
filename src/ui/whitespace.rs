use {
	super::diff_row::DiffRow,
	crate::git::{Hunk, Line, LineKind},
	gpui::{App, AvailableSpace, Hsla, IntoElement, SharedString, TextLayout, Window, canvas, div, prelude::*},
	std::collections::{BTreeMap, HashSet},
};

/// signs for the blanks of a line, each run with its place in the drawn words
/// they are only painted over the words, so that nothing that is copied or staged ever holds one
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Signs(Vec<(usize, SharedString)>);

impl Signs {
	const SPACE: &'static str = "\u{b7}";
	/// as wide as a tab is drawn
	const TAB: &'static str = "\u{2192}   ";
	const RETURN: &'static str = "\u{21b5}";

	fn of<'runs>(runs: impl Iterator<Item = &'runs (usize, String)>) -> Self {
		let runs = runs.map(|(place, signs)| (*place, SharedString::from(signs)));
		Self(runs.collect())
	}

	/// what lies over the words, whose layout says where each sign goes
	pub fn over(&self, words: TextLayout, color: Hsla) -> Option<impl IntoElement + use<>> {
		let signs = self.0.clone();
		let place = move |_, window: &mut Window, cx: &mut App| {
			let right = window.content_mask().bounds.right();
			let places = signs.into_iter().map_while(|(place, signs)| {
				let place = words.position_for_index(place)?;
				(place.x < right).then_some((place, signs))
			});
			let placed = places.map(|(place, signs)| {
				let mut signs = div()
					.debug_selector(|| format!("signs {signs}"))
					.whitespace_nowrap()
					.text_color(color)
					.child(signs)
					.into_any_element();
				signs.prepaint_as_root(place, AvailableSpace::min_size(), window, cx);
				signs
			});
			placed.collect::<Vec<_>>()
		};
		(!self.0.is_empty()).then(|| {
			canvas(place, |_, signs, window, cx| {
				for mut signs in signs {
					signs.paint(window, cx);
				}
			})
			.absolute()
			.size_full()
		})
	}
}

/// a line taken apart into its letters and the blanks before, between and after them
struct Bare {
	/// the place of the line in its chunk
	line: usize,
	letters: String,
	/// the signs of each run of blanks with its place in the drawn words, by the number of letters before it
	/// those of a long line end where its drawing does
	blanks: BTreeMap<usize, (usize, String)>,
}

impl Bare {
	fn of(line: usize, content: &[u8]) -> Self {
		let mut bare = Self { line, letters: String::with_capacity(content.len()), blanks: BTreeMap::new() };
		let mut place = 0;
		for sign in DiffRow::source(content).chars() {
			match sign {
				' ' => bare.add_blank(place, Signs::SPACE),
				'\t' => bare.add_blank(place, Signs::TAB),
				letter => bare.letters.push(letter),
			}
			place += match sign {
				'\t' => DiffRow::TAB.len(),
				sign => sign.len_utf8(),
			};
		}
		if content.ends_with(b"\r") {
			bare.add_blank(place, Signs::RETURN);
		}
		bare
	}

	fn add_blank(&mut self, place: usize, sign: &str) {
		if place >= DiffRow::DRAWN {
			return;
		}
		let run = self.blanks.entry(self.letters.len());
		let (_, signs) = run.or_insert_with(|| (place, String::new()));
		signs.push_str(sign);
	}

	/// the blanks that aren't the same in the other version of the line
	/// one next to letters that only this version has is a part of what else changed
	fn differing(&self, other: &Self, shared: &Shared) -> Signs {
		let differing = self.blanks.iter().filter(|(before, (_, signs))| {
			let (before, after) = (**before, self.letters.len() - **before);
			let there = if before == 0 || before < shared.start {
				before
			} else if after == 0 || after < shared.end {
				other.letters.len() - after
			} else {
				return false;
			};
			let others = other.blanks.get(&there);
			others.is_none_or(|(_, others)| others != signs)
		});
		Signs::of(differing.map(|(_, run)| run))
	}
}

/// how many letters two versions of a line have in common at the start and at the end, whatever is blank
struct Shared {
	start: usize,
	end: usize,
}

impl Shared {
	/// nothing for lines with less than half of their letters in common, which are no versions of one line
	fn of(old: &Bare, new: &Bare) -> Option<Self> {
		let (old, new) = (old.letters.as_bytes(), new.letters.as_bytes());
		let start = old.iter().zip(new).take_while(|(old, new)| old == new);
		let start = start.count();
		let ends = old[start..].iter().rev().zip(new[start..].iter().rev());
		let end = ends.take_while(|(old, new)| old == new).count();
		(2 * (start + end) >= old.len().max(new.len())).then_some(Self { start, end })
	}
}

/// what differs between the removed and the added lines of a chunk and can't be seen
pub struct Whitespace {
	/// one for each line of the chunk
	pub signs: Vec<Signs>,
	/// whether lines look the same that differ in more than the signs say
	pub looks_unchanged: bool,
}

impl Whitespace {
	/// how many letters may be compared in a chunk to find out which line became which, as for 250 removed and 250
	/// added lines of 64 letters, which takes some thousandths of a second
	const WORK: usize = 4_000_000;
	const NO_WIDTH: [char; 5] = ['\u{200b}', '\u{200e}', '\u{200f}', '\u{2060}', '\u{feff}'];

	pub fn of(hunk: &Hunk) -> Self {
		let mut signs = vec![Signs::default(); hunk.lines.len()];
		// the added lines whose signs say all that is different
		let mut told = HashSet::new();
		let mut work_left = Self::WORK;
		let lines = hunk.lines.iter().enumerate().collect::<Vec<_>>();
		let is_context = |line: &Line| line.kind == LineKind::Context;
		let blocks = lines.chunk_by(|(_, one), (_, next)| is_context(one) == is_context(next));
		for block in blocks {
			let of_kind = |kind| {
				let lines = block.iter().filter(move |(_, line)| line.kind == kind);
				let bare = lines.map(|(place, line)| Bare::of(*place, &line.content));
				bare.collect::<Vec<_>>()
			};
			let (removed, added) = (of_kind(LineKind::Removed), of_kind(LineKind::Added));
			for (old, new) in Self::pairs(&removed, &added, &mut work_left) {
				let Some(shared) = Shared::of(old, new) else {
					continue;
				};
				signs[old.line] = old.differing(new, &shared);
				signs[new.line] = new.differing(old, &shared);
				let [before, after] = [old, new].map(|bare| &hunk.lines[bare.line].content);
				let is_in_sight = before.len().max(after.len()) <= DiffRow::DRAWN;
				if is_in_sight && Self::letters(before).eq(Self::letters(after)) {
					told.insert(new.line);
				}
			}
		}
		Self { signs, looks_unchanged: Self::looks_unchanged(hunk, &told) }
	}

	/// the bytes that no sign stands for
	fn letters(content: &[u8]) -> impl Iterator<Item = &u8> {
		let line = content.strip_suffix(b"\r").unwrap_or(content);
		line.iter().filter(|byte| !matches!(byte, b' ' | b'\t'))
	}

	fn looks_unchanged(hunk: &Hunk, told: &HashSet<usize>) -> bool {
		let look = |line: &Line| DiffRow::text(&line.content).replace(Self::NO_WIDTH, "");
		let removed = hunk.lines.iter();
		let removed = removed.filter(|line| line.kind == LineKind::Removed);
		let (bytes, looks) = removed.map(|line| (&line.content[..], look(line))).unzip::<_, _, HashSet<_>, HashSet<_>>();
		let mut lines = hunk.lines.iter().enumerate();
		lines.any(|(place, line)| {
			line.kind == LineKind::Added
				&& !told.contains(&place)
				&& !bytes.contains(&line.content[..])
				&& looks.contains(&look(line))
		})
	}

	/// the lines that are two versions of one, as far as their places tell
	/// a file that got other blanks from top to bottom has the same letters in both, so what is the same at both ends
	/// needs no search however long it is, and what is too long for a search is taken line by line
	fn pairs<'block>(
		removed: &'block [Bare],
		added: &'block [Bare],
		work_left: &mut usize,
	) -> Vec<(&'block Bare, &'block Bare)> {
		let is_same = |(old, new): &(&Bare, &Bare)| old.letters == new.letters;
		let top = removed.iter().zip(added).take_while(is_same);
		let mut pairs = top.collect::<Vec<_>>();
		let (removed, added) = (&removed[pairs.len()..], &added[pairs.len()..]);
		let bottom = removed.iter().rev().zip(added.iter().rev());
		let bottom = bottom.take_while(is_same).collect::<Vec<_>>();
		let removed = &removed[..removed.len() - bottom.len()];
		let added = &added[..added.len() - bottom.len()];
		pairs.extend(bottom);
		let lengths = removed.iter().chain(added).map(|bare| bare.letters.len());
		// a pair of empty lines is some work, too
		let work = removed.len() * added.len() * lengths.max().unwrap_or_default().max(16);
		match work_left.checked_sub(work) {
			Some(left) => {
				*work_left = left;
				pairs.extend(Self::closest(removed, added));
			}
			None => pairs.extend(removed.iter().zip(added)),
		}
		pairs
	}

	/// pairs the lines in their order so that they have as many letters in common as can be
	fn closest<'block>(removed: &'block [Bare], added: &'block [Bare]) -> Vec<(&'block Bare, &'block Bare)> {
		let width = added.len() + 1;
		// what the lines from here on can have in common, by the removed and the added line
		let mut common = vec![0; (removed.len() + 1) * width];
		for (row, old) in removed.iter().enumerate().rev() {
			for (column, new) in added.iter().enumerate().rev() {
				let place = row * width + column;
				let apart = common[place + 1].max(common[place + width]);
				let paired = Shared::of(old, new).map(|shared| {
					let is_same = old.letters == new.letters;
					let own = shared.start + shared.end + 1 + usize::from(is_same);
					own + common[place + width + 1]
				});
				common[place] = paired.unwrap_or_default().max(apart);
			}
		}
		let mut pairs = Vec::new();
		let (mut row, mut column) = (0, 0);
		while row < removed.len() && column < added.len() {
			let place = row * width + column;
			if common[place] == common[place + 1] {
				column += 1;
			} else if common[place] == common[place + width] {
				row += 1;
			} else {
				pairs.push((&removed[row], &added[column]));
				(row, column) = (row + 1, column + 1);
			}
		}
		pairs
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{Signs, Whitespace},
		crate::{
			git::{Body, FileDiff},
			sandbox::Random,
			ui::diff_row::DiffRow,
		},
		std::time::{Duration, Instant},
	};

	impl Whitespace {
		/// a chunk of these lines, each with the sign that git puts in front of it
		fn read(lines: &[impl AsRef<[u8]>]) -> Self {
			let count = |sign: u8| {
				let lines = lines.iter().map(|line| line.as_ref()[0]);
				lines.filter(|first| [b' ', sign].contains(first)).count()
			};
			let (old, new) = (count(b'-'), count(b'+'));
			let mut diff =
				format!("diff --git a/f b/f\n--- a/f\n+++ b/f\n@@ -{},{old} +{},{new} @@\n", old.min(1), new.min(1))
					.into_bytes();
			for line in lines {
				diff.extend_from_slice(line.as_ref());
				diff.push(b'\n');
			}
			let files = FileDiff::parse(&diff).expect("a readable diff");
			let Body::Text(hunks) = &files[0].body else { panic!("text") };
			assert_eq!(hunks[0].lines.len(), lines.len());
			Self::of(&hunks[0])
		}

		/// the lines as they look with their signs, and whether the note stands above them
		fn seen(lines: &[impl AsRef<[u8]>]) -> (Vec<String>, bool) {
			let whitespace = Self::read(lines);
			let seen = lines.iter().zip(&whitespace.signs).map(|(line, signs)| {
				let (kind, line) = line.as_ref().split_at(1);
				let mut words = DiffRow::text(line).to_string();
				for (place, signs) in signs.0.iter().rev() {
					let end = place + signs.trim_end_matches(Signs::RETURN).chars().count();
					assert!(words[*place..end].chars().all(|sign| sign == ' '), "{words:?}");
					words.replace_range(*place..end, signs);
				}
				format!("{}{words}", String::from_utf8_lossy(kind))
			});
			(seen.collect(), whitespace.looks_unchanged)
		}

		#[track_caller]
		fn check(cases: &[(&[&str], &[&str])]) {
			for (lines, expected) in cases {
				let (seen, looks_unchanged) = Self::seen(lines);
				assert_eq!(seen, *expected, "{lines:?}");
				assert!(!looks_unchanged, "{lines:?}");
			}
		}
	}

	#[test]
	fn of_test_blanks_that_differ_have_their_signs_in_both_lines() {
		Whitespace::check(&[
			(&["-    a", "+\ta"], &["-····a", "+→   a"]),
			(&["-\ta", "+  \ta"], &["-→   a", "+··→   a"]),
			(&["-a = b", "+a\t=  b"], &["-a·=·b", "+a→   =··b"]),
			(&["-f(a,b)", "+f(a, b)"], &["-f(a,b)", "+f(a,·b)"]),
			(&["-é ü x", "+é ü  x"], &["-é ü·x", "+é ü··x"]),
			// at the end, and in a line that has nothing else
			(&["-a", "+a  "], &["-a", "+a··"]),
			(&["-a \t", "+a"], &["-a·→   ", "+a"]),
			(&["-", "+\t"], &["-", "+→   "]),
			// the line ending by itself
			(&["-a b\r", "+a b"], &["-a b↵", "+a b"]),
			(&["-a", "+a \r"], &["-a", "+a·↵"]),
			// some letters changed, too
			(&["-    let a = first(b);", "+\tlet a = second(b);"], &["-····let a = first(b);", "+→   let a = second(b);"]),
		]);
	}

	#[test]
	fn of_test_blanks_that_are_the_same_or_belong_to_another_change_have_no_sign() {
		let clean: [&[&str]; 14] = [
			&["-\tfoo(a) ", "+\tfoo(b) "],
			&["-    fs::create(a)?;", "+    // fs::create(a)?;"],
			&["-a b\r", "+a c\r"],
			&["-\tlet a = 1;", "+\tlet a = 1 + 2 + 3;"],
			&["-one two three", "+one three"],
			// nothing in common but the place
			&["-    red", "+\tgo"],
			&["-  a  \t", " \tb  "],
			&["-  a  "],
			&["+  a  b"],
			// nothing was there before, so what a new line has at its end is no difference
			&["+  a  "],
			&[" a", "+\t"],
			&["+a\t\r"],
			&[" \ta ", "+\tb", " \tc "],
			// a file with these line endings gets one more line
			&[" a\r", "+b\r"],
		];
		for lines in clean {
			assert_eq!(
				Whitespace::seen(lines),
				(
					lines.iter().map(|line| { String::from(line.trim_end_matches('\r')).replace('\t', DiffRow::TAB) }).collect(),
					false
				),
				"{lines:?}"
			);
		}
	}

	#[test]
	fn of_test_block_where_one_line_changed_its_words_too_and_others_came_or_went() {
		let old = ["-    let root = a();", "-    fs::create_dir_all(&root)?;", "-    }", "-", "-    Ok(root)", "-  }"];
		let new = ["+\tlet root = a();", "+\t// fs::create_dir_all(&root)?;", "+\t}", "+", "+\tOk(root)", "+  }"];
		let signs = |line: &&str| line.replace("    ", "····").replace('\t', "→   ");
		let expected = old.iter().chain(&new).map(signs).collect::<Vec<_>>();
		assert_eq!(Whitespace::seen(&[old, new].concat()), (expected.clone(), false));
		// a line that has no other version doesn't move the others apart, wherever it stands
		for place in 0..=6 {
			let mut lines = [old, new].concat();
			lines.insert(6 + place, "+\tentirely_new(\"x\")");
			let (mut seen, looks_unchanged) = Whitespace::seen(&lines);
			assert_eq!(seen.remove(6 + place), "+    entirely_new(\"x\")");
			assert_eq!((seen, looks_unchanged), (expected.clone(), false), "{place}");
			let mut lines = [old, new].concat();
			lines.insert(place, "-    entirely_old(\"x\")");
			let (mut seen, _) = Whitespace::seen(&lines);
			assert_eq!(seen.remove(place), "-    entirely_old(\"x\")");
			assert_eq!(seen, expected, "{place}");
		}
	}

	#[test]
	fn of_test_note_stays_only_where_the_signs_leave_something_out() {
		let cases: [(&[u8], &[u8], bool); 7] = [
			(b"-caf\xe8", b"+caf\xe9", true),
			(b"-\tcaf\xe8", b"+    caf\xe9", true),
			(b"-\tcaf\xe8", b"+    caf\xe8", false),
			(b"-a", b"+\xef\xbb\xbfa", true),
			("-ab".as_bytes(), "+a\u{200b}b".as_bytes(), true),
			(b"-a\r", b"+a", false),
			(b"-a", b"+b", false),
		];
		for (old, new, expected) in cases {
			let (seen, looks_unchanged) = Whitespace::seen(&[old, new]);
			assert_eq!(looks_unchanged, expected, "{seen:?}");
		}
	}

	#[test]
	fn of_test_random_lines_that_differ_only_in_blanks_always_show_it_and_equal_ones_never() {
		let mut random = Random(29);
		let mut some = |words: &[&'static str], count: usize| {
			let count = random.next() as usize % (count + 1);
			let words = (0..count).map(|_| words[random.next() as usize % words.len()]);
			words.collect::<Vec<_>>()
		};
		for round in 0..4_000 {
			let letters = some(&["a", "\u{e9}", "\u{1f980}", "\u{feff}", "\r-"], 5);
			let mut line = |kind: &str| {
				let mut line = String::from(kind);
				for letter in letters.iter().chain([&""]) {
					line.extend(some(&[" ", "\t"], 2));
					line.push_str(letter);
				}
				line.extend(some(&["\r"], 1));
				line
			};
			let (old, new) = (line("-"), line("+"));
			let (seen, looks_unchanged) = Whitespace::seen(&[&old, &new]);
			let differs = old[1..] != new[1..];
			let has_signs = seen.iter().any(|line| line.contains(['·', '→', '↵']));
			assert_eq!(has_signs, differs, "{round}: {old:?} {new:?}");
			assert_eq!(seen[0][1..] != seen[1][1..], differs, "{round}: {seen:?}");
			assert!(!looks_unchanged, "{round}: {old:?} {new:?}");
		}
	}

	#[test]
	fn of_test_largest_diffs_do_not_compare_every_line_with_every_other() {
		let block = |count: usize, line: &dyn Fn(usize) -> [String; 2]| {
			let pairs = (0..count).map(line).collect::<Vec<_>>();
			let old = pairs.iter().map(|[old, _]| format!("-{old}"));
			let new = pairs.iter().map(|[_, new]| format!("+{new}"));
			old.chain(new).collect::<Vec<_>>()
		};
		// a diff ends at 8 MB and 100,000 lines, and every line here got a tab for its spaces, one in ten with other words
		let indented = block(50_000, &|number| {
			let word = ["same", "other"][usize::from(number % 10 == 0)];
			[format!("    line {number} same"), format!("\tline {number} {word}")]
		});
		// no line is like any other, and all are long
		let unlike = block(100, &|number| {
			let long = |letter: &str| letter.repeat(20_000) + &number.to_string();
			[long("a "), long("b\t")]
		});
		// nearly the same from the start on
		let alike = block(1_000, &|number| {
			let long = "x ".repeat(2_000);
			[format!("{long}{number}"), format!("{long}\t{}", number + 1)]
		});
		for (name, lines) in [("indented", indented), ("unlike", unlike), ("alike", alike)] {
			let began = Instant::now();
			let whitespace = Whitespace::read(&lines);
			let took = began.elapsed();
			assert!(took < Duration::from_secs(20), "{name}: {took:?}");
			if name == "indented" {
				let is_marked = |signs: &Signs| !signs.0.is_empty();
				assert!(whitespace.signs.iter().all(is_marked));
				assert!(!whitespace.looks_unchanged);
			}
		}
	}
}
