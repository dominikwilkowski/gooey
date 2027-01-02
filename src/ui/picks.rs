use {
	super::{changeset::Changeset, diff_row::Place},
	crate::{
		jj::{Part, Parts},
		vcs::{FileDiff, LineId},
	},
	std::{collections::BTreeSet, ops::Range, slice},
};

/// how much of a file is picked
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tick {
	None,
	Some,
	All,
}

/// which files and which lines of a change are picked
#[derive(Default)]
pub struct Picks {
	files: Vec<FileDiff>,
	lines: BTreeSet<Place>,
	/// the files that go in one piece, by their place
	whole: BTreeSet<usize>,
	/// the line that was clicked last, where a range with shift begins
	anchor: Option<Place>,
}

impl Picks {
	/// everything or nothing of a change
	pub fn of(files: Vec<FileDiff>, is_all: bool) -> Self {
		let mut picks = Self { files, ..Self::default() };
		if is_all {
			(0..picks.files.len()).for_each(|file| picks.set(file, true));
		}
		picks
	}

	pub fn files(&self) -> &[FileDiff] {
		&self.files
	}

	fn places(&self, file: usize) -> impl Iterator<Item = Place> {
		let hunks = self.files.get(file).map(Parts::hunks).unwrap_or_default();
		LineId::changes(hunks).map(move |(line, _)| Place { file, line })
	}

	pub fn has(&self, place: &Place) -> bool {
		self.lines.contains(place)
	}

	/// whether some lines of a file can go without the others
	pub fn has_lines(&self, file: usize) -> bool {
		self.places(file).next().is_some()
	}

	pub fn tick(&self, file: usize) -> Tick {
		if !self.has_lines(file) {
			return if self.whole.contains(&file) { Tick::All } else { Tick::None };
		}
		let count = self.lines.range(Self::of_file(file)).count();
		match count {
			0 => Tick::None,
			_ if count == self.places(file).count() => Tick::All,
			_ => Tick::Some,
		}
	}

	fn of_file(file: usize) -> Range<Place> {
		let first = LineId { hunk: 0, line: 0 };
		Place { file, line: first }..Place { file: file + 1, line: first }
	}

	pub fn set(&mut self, file: usize, on: bool) {
		if !self.has_lines(file) {
			match on {
				true => self.whole.insert(file),
				false => self.whole.remove(&file),
			};
			return;
		}
		let places = self.places(file).collect::<Vec<_>>();
		self.put(places, on);
	}

	/// one that is picked in part is picked whole next
	pub fn toggle(&mut self, file: usize) {
		self.set(file, self.tick(file) != Tick::All);
	}

	fn of_hunk(&self, file: usize, hunk: usize) -> impl Iterator<Item = Place> {
		let found = self.files.get(file).and_then(|file| Parts::hunks(file).get(hunk));
		let lines = LineId::changes(found.map(slice::from_ref).unwrap_or_default());
		lines.map(move |(line, _)| Place { file, line: LineId { hunk, ..line } })
	}

	pub fn has_hunk(&self, file: usize, hunk: usize) -> bool {
		self.of_hunk(file, hunk).all(|place| self.has(&place))
	}

	pub fn toggle_hunk(&mut self, file: usize, hunk: usize) {
		let places = self.of_hunk(file, hunk).collect::<Vec<_>>();
		self.put(places, !self.has_hunk(file, hunk));
	}

	/// a click on a line turns it over, and with shift every line from the one clicked last becomes as that one is
	pub fn click(&mut self, place: Place, shift: bool) {
		let anchor = self.anchor.filter(|anchor| shift && anchor.file == place.file);
		let (places, on) = match anchor {
			Some(anchor) => {
				let range = anchor.min(place)..=anchor.max(place);
				(self.places(place.file).filter(|place| range.contains(place)).collect(), self.has(&anchor))
			}
			None => {
				self.anchor = Some(place);
				(vec![place], !self.has(&place))
			}
		};
		self.put(places, on);
	}

	fn put(&mut self, places: Vec<Place>, on: bool) {
		match on {
			true => self.lines.extend(places),
			false => places.iter().for_each(|place| {
				self.lines.remove(place);
			}),
		}
	}

	/// the same picks for the files as they are by now, and whether some lines had to be let go of
	/// lines are places in one diff, so they only stay where the change of their file is the same
	pub fn taken_over(&self, files: Vec<FileDiff>, is_all: bool) -> (Self, bool) {
		let (mut picks, mut has_lost) = (Self::of(files, false), false);
		for file in 0..picks.files.len() {
			let now = &picks.files[file];
			let names = Parts::names(now);
			let Some(before) = self.files.iter().position(|before| Parts::names(before) == names) else {
				if is_all && self.is_all() {
					picks.set(file, true);
				}
				continue;
			};
			match self.tick(before) {
				Tick::All => picks.set(file, true),
				Tick::None => {}
				Tick::Some if self.files[before] == *now => {
					let lines = self.lines.range(Self::of_file(before));
					picks.lines.extend(lines.map(|place| Place { file, ..*place }));
				}
				Tick::Some => has_lost = true,
			}
		}
		(picks, has_lost)
	}

	pub fn is_all(&self) -> bool {
		(0..self.files.len()).all(|file| self.tick(file) == Tick::All)
	}

	pub fn is_empty(&self) -> bool {
		self.lines.is_empty() && self.whole.is_empty()
	}

	pub fn parts(&self) -> Parts {
		let mut parts = Parts::default();
		for (place, file) in self.files.iter().enumerate() {
			match self.tick(place) {
				Tick::None => {}
				Tick::All => parts.whole.extend(Parts::names(file)),
				Tick::Some => {
					let lines = self.lines.range(Self::of_file(place)).map(|place| place.line);
					parts.some.push(Part { file: file.clone(), lines: lines.collect() });
				}
			}
		}
		parts
	}

	/// whether the words for it are about one thing
	pub fn is_one(&self) -> bool {
		["1 file", "1 line"].contains(&&*self.counted())
	}

	/// what is picked in words, where a file that is picked in part counts by its lines
	pub fn counted(&self) -> String {
		let ticks = (0..self.files.len()).map(|file| (file, self.tick(file)));
		let (mut files, mut lines) = (0, 0);
		for (file, tick) in ticks {
			match tick {
				Tick::None => {}
				Tick::All => files += 1,
				Tick::Some => lines += self.lines.range(Self::of_file(file)).count(),
			}
		}
		let files = (files > 0).then(|| Changeset::counted(files, "file", "files"));
		let lines = (lines > 0).then(|| Changeset::counted(lines, "line", "lines"));
		let words = files.into_iter().chain(lines).collect::<Vec<_>>();
		if words.is_empty() { String::from("Nothing") } else { words.join(" and ") }
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{Picks, Tick},
		crate::{
			ui::diff_row::Place,
			vcs::{FileDiff, LineId},
		},
		std::path::PathBuf,
	};

	impl Picks {
		/// a file with two hunks, one that is only renamed and one with a single line
		fn sample(first: &str) -> Vec<FileDiff> {
			let diff = format!(
				"diff --git a/a b/a\nindex 12ab..34cd 100644\n--- a/a\n+++ b/a\n@@ -1,2 +1,2 @@\n-one\n+{first}\n two\n\
				 @@ -9,1 +9,2 @@\n nine\n+ten\ndiff --git a/old b/new\nsimilarity index 100%\nrename from old\nrename to new\n\
				 diff --git a/c b/c\nindex 12ab..34cd 100644\n--- a/c\n+++ b/c\n@@ -1,1 +0,0 @@\n-gone\n"
			);
			FileDiff::parse(diff.as_bytes()).expect("a diff")
		}

		fn ticks(&self) -> [Tick; 3] {
			[0, 1, 2].map(|file| self.tick(file))
		}
	}

	fn place(file: usize, hunk: usize, line: usize) -> Place {
		Place { file, line: LineId { hunk, line } }
	}

	#[test]
	fn click_test_line_turns_over_and_shift_makes_the_others_like_the_first_one() {
		let mut picks = Picks::of(Picks::sample("1"), false);
		assert!(picks.is_empty());
		picks.click(place(0, 0, 1), false);
		assert_eq!((picks.ticks(), picks.counted()), ([Tick::Some, Tick::None, Tick::None], String::from("1 line")));
		picks.click(place(0, 1, 1), true);
		assert_eq!(picks.counted(), "2 lines");
		picks.click(place(0, 0, 0), true);
		assert_eq!(picks.ticks()[0], Tick::All);
		picks.click(place(0, 0, 1), false);
		picks.click(place(0, 1, 1), true);
		assert_eq!(picks.counted(), "1 line");
		// no range leads from one file into another
		picks.click(place(2, 0, 0), true);
		assert_eq!((picks.ticks(), picks.counted().as_str()), ([Tick::Some, Tick::None, Tick::All], "1 file and 1 line"));
	}

	#[test]
	fn parts_test_file_without_lines_goes_whole_under_both_of_its_names() {
		let mut picks = Picks::of(Picks::sample("1"), true);
		assert!(picks.is_all());
		picks.toggle_hunk(0, 1);
		assert!(picks.has_hunk(0, 0) && !picks.has_hunk(0, 1) && !picks.is_all());
		let parts = picks.parts();
		assert_eq!(parts.whole, ["new", "old", "c"].map(PathBuf::from));
		assert_eq!(parts.some.iter().map(|part| part.lines.len()).collect::<Vec<_>>(), [2]);
		picks.toggle(0);
		assert!(picks.is_all());
		(0..3).for_each(|file| picks.toggle(file));
		assert!(picks.is_empty() && picks.parts() == Default::default());
	}

	#[test]
	fn taken_over_test_lines_stay_only_where_their_diff_is_the_same() {
		let mut picks = Picks::of(Picks::sample("1"), false);
		picks.click(place(0, 0, 1), false);
		picks.toggle(2);
		let mut fewer = Picks::sample("1");
		fewer.remove(1);
		let (same, has_lost) = picks.taken_over(fewer, false);
		assert!(!has_lost && same.has(&place(0, 0, 1)) && same.tick(1) == Tick::All);
		let (other, has_lost) = picks.taken_over(Picks::sample("uno"), false);
		assert!(has_lost);
		assert_eq!(other.ticks(), [Tick::None, Tick::None, Tick::All]);
		// what is new goes along where all of it does
		let all = Picks::of(Picks::sample("1").split_off(1), true);
		assert!(all.taken_over(Picks::sample("1"), true).0.is_all());
		assert_eq!(all.taken_over(Picks::sample("1"), false).0.tick(0), Tick::None);
	}
}
