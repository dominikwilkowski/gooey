use {
	super::{
		Gooey,
		changed_image::ImageChange,
		sideways::Sideways,
		whitespace::{Signs, Whitespace},
	},
	crate::vcs::{Body, Commit, FileDiff, Hunk, LineId, LineKind},
	gpui::{Div, Hsla, ParentElement, Role, SharedString, Stateful, Styled, StyledText, div, prelude::*, px, rgb, white},
	gpui_component::{Theme, h_flex},
	std::ops::Range,
};

/// one changed line of the diff pane: which of the shown files it is in, and where
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Place {
	pub file: usize,
	pub line: LineId,
}

/// one row of the diff pane, already turned into text that can be drawn
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DiffRow {
	Hunk {
		file: usize,
		hunk: usize,
		ranges: SharedString,
	},
	Line {
		kind: LineKind,
		old: Option<usize>,
		new: Option<usize>,
		text: SharedString,
		/// the text as the file has it, with the tabs that are drawn as spaces
		source: SharedString,
		/// for the blanks that a change is about
		signs: Signs,
		/// only a changed line can be picked, so only a changed line has a place
		place: Option<Place>,
	},
	Note(SharedString),
}

impl DiffRow {
	pub const HEIGHT: f32 = 18.;
	const BINARY: &'static str = "Binary file";
	const TOO_LARGE: &'static str = "Too large to show line by line";
	pub(super) const TAB: &'static str = "    ";
	/// the bytes of a line that are drawn, which is far more than the widest window has room for
	pub(super) const DRAWN: usize = 10_000;
	/// header lines that only repeat what the rows below show, and the line that begins the second half of a file
	/// whose type changed, which names the file once more
	const PLUMBING: [&'static [u8]; 5] = [b"index ", b"--- ", b"+++ ", b"Binary files ", b"diff --git "];

	pub fn from_files(files: &[FileDiff]) -> Vec<Self> {
		let mut rows = Vec::new();
		for (file_index, file) in files.iter().enumerate() {
			// what git says about the file besides its content, such as a new mode or a rename
			let notes = file
				.header
				.split(|byte| *byte == b'\n')
				.skip(1)
				.filter(|line| !line.is_empty() && !Self::PLUMBING.iter().any(|prefix| line.starts_with(prefix)));
			rows.extend(notes.map(|note| Self::Note(Self::text(note))));
			match &file.body {
				Body::Binary => rows.push(Self::note(Self::BINARY)),
				Body::TooLarge => rows.push(Self::note(Self::TOO_LARGE)),
				Body::Conflict(text) => {
					// once the file equals one side of the conflict, git prints no lines at all
					let lines = text.strip_suffix(b"\n").unwrap_or(text).split(|byte| *byte == b'\n');
					let lines = lines.filter(|_| !text.is_empty());
					rows.extend(lines.map(|line| {
						let source = Self::source(line);
						Self::Line {
							kind: LineKind::Context,
							old: None,
							new: None,
							text: Self::drawn(&source),
							source,
							signs: Signs::default(),
							place: None,
						}
					}));
				}
				// git only names the content of a file where it changed, and has said by now what else did
				Body::Text(hunks) if hunks.is_empty() && file.blobs.is_none() && ImageChange::is_named(file) => {
					rows.push(Self::note("The image itself hasn't changed"));
				}
				Body::Text(hunks) => {
					let hunks = hunks.iter().enumerate();
					rows.extend(hunks.flat_map(|(hunk_index, hunk)| match Self::submodule(&file.header, hunk) {
						Some(words) => vec![Self::Note(words.into())],
						None => Self::hunk(file_index, hunk_index, hunk),
					}));
				}
			}
		}
		rows
	}

	/// what became of a submodule, which has no lines to stage one by one, and nothing for a hunk of a file
	pub fn submodule(header: &[u8], hunk: &Hunk) -> Option<String> {
		// a file can have a name that ends like a mode, or take the place of a submodule, so each side is one only
		// where git gives that side the mode of one
		let has = |mode: &[u8]| {
			let mut lines = header.split(|byte| *byte == b'\n');
			lines.any(|line| line == mode || line.starts_with(b"index ") && line.ends_with(b" 160000"))
		};
		let (mut old, mut new) = (None, None);
		for line in &hunk.lines {
			let commit = line.content.strip_prefix(b"Subproject commit ")?;
			let commit = Commit::short(str::from_utf8(commit).ok()?);
			match line.kind {
				LineKind::Removed if has(b"deleted file mode 160000") => old = Some(commit),
				LineKind::Added if has(b"new file mode 160000") => new = Some(commit),
				_ => return None,
			}
		}
		Some(match (old, new) {
			(Some(old), Some(new)) => {
				format!("The submodule goes from commit {old} to commit {new}")
			}
			(None, Some(new)) => format!("A submodule is added at commit {new}"),
			(Some(old), None) => format!("The submodule at commit {old} is removed"),
			(None, None) => return None,
		})
	}

	/// the heading of a hunk and its lines, each with the number it has in the old and in the new file
	fn hunk(file: usize, hunk_index: usize, hunk: &Hunk) -> Vec<Self> {
		let heading = String::from_utf8_lossy(&hunk.heading);
		let ranges =
			format!("@@ -{},{} +{},{} @@ {heading}", hunk.old_start, hunk.old_count, hunk.new_start, hunk.new_count);
		let ranges = SharedString::from(ranges.trim_end().to_owned());
		let mut rows = vec![Self::Hunk { file, hunk: hunk_index, ranges }];
		let whitespace = Whitespace::of(hunk);
		if whitespace.looks_unchanged {
			rows.push(Self::note(
				"Some lines below look the same but differ in ways that aren't marked, such as the text encoding or characters without a width",
			));
		}
		let (mut old, mut new) = (hunk.old_start, hunk.new_start);
		let lines = hunk.lines.iter().zip(whitespace.signs);
		for (line_index, (line, signs)) in lines.enumerate() {
			let (old_number, new_number) = match line.kind {
				LineKind::Context => (Some(old), Some(new)),
				LineKind::Removed => (Some(old), None),
				LineKind::Added => (None, Some(new)),
			};
			old += usize::from(old_number.is_some());
			new += usize::from(new_number.is_some());
			let place = Place { file, line: LineId { hunk: hunk_index, line: line_index } };
			let source = Self::source(&line.content);
			rows.push(Self::Line {
				kind: line.kind,
				old: old_number,
				new: new_number,
				text: Self::drawn(&source),
				source,
				signs,
				place: (line.kind != LineKind::Context).then_some(place),
			});
			if !line.ends_with_newline {
				rows.push(Self::note("No newline at end of file"));
			}
		}
		rows
	}

	/// whether the row only says that there are no lines, which an image that shows makes needless
	pub fn has_no_lines(&self) -> bool {
		matches!(self, Self::Note(note) if [Self::BINARY, Self::TOO_LARGE].contains(&note.as_str()))
	}

	pub fn place(&self) -> Option<Place> {
		match self {
			Self::Line { place, .. } => *place,
			Self::Hunk { .. } | Self::Note(_) => None,
		}
	}

	fn note(text: &'static str) -> Self {
		Self::Note(SharedString::from(text))
	}

	/// what the row says as it is drawn, without the numbers and the sign of a line
	pub fn words(&self) -> &SharedString {
		match self {
			Self::Hunk { ranges, .. } => ranges,
			Self::Line { text, .. } => text,
			Self::Note(note) => note,
		}
	}

	/// what a part of the drawn words is in the file, where some of the spaces are a tab
	pub fn copied(&self, part: Range<usize>) -> String {
		match self {
			Self::Line { source, .. } => Self::from_source(source, part),
			_ => String::from(self.words().get(part).unwrap_or_default()),
		}
	}

	/// what a part of a line as it is drawn is in the line as the file has it
	pub fn from_source(source: &str, part: Range<usize>) -> String {
		let signs = source.chars().scan(0, |next, sign| {
			let place = *next;
			*next += match sign {
				'\t' => Self::TAB.len(),
				sign => sign.len_utf8(),
			};
			Some((place, sign))
		});
		let signs = signs.filter(|(place, _)| part.contains(place));
		signs.map(|(_, sign)| sign).collect()
	}

	/// a changed line has only a hint of green or red, which leaves the words and their colors easy to read
	/// the dark takes a little more of it to be seen
	pub(super) fn ground(kind: LineKind, theme: &Theme) -> Hsla {
		let strength = if theme.is_dark() { 0.12 } else { 0.1 };
		match kind {
			LineKind::Context => theme.background,
			LineKind::Added => theme.green.opacity(strength),
			LineKind::Removed => theme.red.opacity(strength),
		}
	}

	/// how the row looks with its words, to which the diff pane adds what a click on it does
	pub fn render(
		&self,
		index: usize,
		picked: Option<bool>,
		words: StyledText,
		sideways: &Sideways,
		theme: &Theme,
	) -> Stateful<Div> {
		let row =
			h_flex().id(index).role(Role::ListItem).aria_label(Self::in_sight(self.words())).h(px(Self::HEIGHT)).w_full();
		match self {
			Self::Hunk { .. } => row
				.bg(theme.muted)
				.border_t_1()
				.border_color(theme.border)
				.text_color(theme.muted_foreground)
				.px_2()
				.child(div().flex_1().truncate().child(words)),
			Self::Note(_) => {
				row.text_color(theme.muted_foreground).px_2().italic().child(div().flex_1().truncate().child(words))
			}
			Self::Line { kind, old, new, signs, .. } => {
				// the sign of a changed line stands with its number
				let sign = match kind {
					LineKind::Context => "",
					LineKind::Added => "+",
					LineKind::Removed => "-",
				};
				let number = |number: Option<usize>| {
					let text = number.map(|number| format!("{sign}{number}")).unwrap_or_default();
					div().flex_none().w(px(46.)).pr_2().text_right().child(text)
				};
				let numbers = h_flex()
					.flex_none()
					.h_full()
					.mr_2()
					.border_r_1()
					.border_color(theme.border)
					.text_color(theme.muted_foreground)
					// the words beside them can be selected, so only here the mouse says that a click picks the line
					.when(picked.is_some(), Styled::cursor_pointer)
					.when(picked == Some(true), |numbers| {
						numbers
							// the blue of a picked line
							.bg(rgb(Gooey::SELECTED))
							.text_color(white())
					})
					.child(number(*old))
					.child(number(*new));
				let layout = words.layout().clone();
				let signs = signs.over(layout.clone(), theme.muted_foreground);
				row.bg(Self::ground(*kind, theme)).child(numbers).child(sideways.text(
					index,
					&layout,
					div().child(words).children(signs),
				))
			}
		}
	}

	/// the start of a line, because one can be a whole file of a megabyte and would take a second to draw
	pub fn in_sight(text: &SharedString) -> SharedString {
		match text.floor_char_boundary(Self::DRAWN) {
			end if end < text.len() => SharedString::from(String::from(&text[..end])),
			_ => text.clone(),
		}
	}

	/// text for drawing only, the bytes git gave stay untouched wherever they are used for a command
	pub fn text(bytes: &[u8]) -> SharedString {
		Self::drawn(&Self::source(bytes))
	}

	/// a line as it is drawn, and as the file has it with its tabs
	pub fn text_and_source(bytes: &[u8]) -> (SharedString, SharedString) {
		let source = Self::source(bytes);
		(Self::drawn(&source), source)
	}

	pub fn source(bytes: &[u8]) -> SharedString {
		let line = bytes.strip_suffix(b"\r").unwrap_or(bytes);
		SharedString::from(String::from_utf8_lossy(line).into_owned())
	}

	/// a mark of the byte order is drawn as a word joiner, which is as long and shows as little: macos leaves the
	/// mark out where a piece of text begins with it and gpui still counts it, so that every color and every
	/// selection behind it is a letter off
	fn drawn(source: &SharedString) -> SharedString {
		match source.contains(['\t', '\u{feff}']) {
			true => {
				let drawn = source.replace('\t', Self::TAB);
				SharedString::from(drawn.replace('\u{feff}', "\u{2060}"))
			}
			false => source.clone(),
		}
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{super::whitespace::Signs, DiffRow},
		crate::{
			git::Side,
			sandbox::Sandbox,
			ui::{Gooey, syntax::Shade},
			vcs::{Body, FileDiff, LineKind},
		},
		gpui::{SharedString, TestAppContext, rgb, white},
		gpui_component::{ActiveTheme, Theme, ThemeMode},
		std::{fs, path::Path},
	};

	impl DiffRow {
		fn of(diff: &str) -> Vec<Self> {
			Self::shown(&FileDiff::parse(diff.as_bytes()).expect("a readable diff"))
		}

		/// the rows as they look, for the tests that are about text and numbers and not about what can be picked
		fn shown(files: &[FileDiff]) -> Vec<Self> {
			let rows = Self::from_files(files).into_iter();
			let rows = rows.map(|row| match row {
				Self::Hunk { ranges, .. } => Self::heading(&ranges),
				Self::Line { kind, old, new, text, .. } => {
					Self::Line { kind, old, new, source: text.clone(), text, signs: Signs::default(), place: None }
				}
				note => note,
			});
			rows.collect()
		}

		fn heading(ranges: &str) -> Self {
			Self::Hunk { file: 0, hunk: 0, ranges: SharedString::from(ranges.to_owned()) }
		}

		fn line(kind: LineKind, old: Option<usize>, new: Option<usize>, text: &'static str) -> Self {
			Self::Line {
				kind,
				old,
				new,
				text: SharedString::from(text),
				source: SharedString::from(text),
				signs: Signs::default(),
				place: None,
			}
		}
	}

	#[test]
	fn ground_test_every_color_of_code_can_be_read_on_a_changed_line_which_still_shows() {
		let contrast = Gooey::contrast;
		let shades = [Shade::Comment, Shade::Keyword, Shade::String, Shade::Number, Shade::Type, Shade::Function];
		TestAppContext::single().update(|cx| {
			gpui_component::init(cx);
			Gooey::apply_theme(cx);
			for mode in [ThemeMode::Light, ThemeMode::Dark] {
				Theme::change(mode, None, cx);
				let theme = cx.theme();
				let page = theme.background;
				let kinds = [LineKind::Context, LineKind::Added, LineKind::Removed];
				let grounds = kinds.map(|kind| page.blend(DiffRow::ground(kind, theme)));
				for ground in grounds {
					let shades = shades.iter().filter_map(|shade| shade.style(theme).color);
					for color in shades.chain([theme.foreground]) {
						let apart = contrast(color, ground);
						assert!(apart >= 4.5, "{mode:?}: {apart}");
						let selected = contrast(color, ground.blend(theme.selection));
						assert!(selected >= 4.5, "{mode:?}, selected: {selected}");
					}
					// the signs of the blanks can be seen and stay behind the words
					for ground in [ground, ground.blend(theme.selection)] {
						let signs = contrast(theme.muted_foreground, ground);
						let words = contrast(theme.foreground, ground);
						assert!(signs >= 3. && signs < words / 1.5, "{mode:?}: {signs}, {words}");
					}
				}
				let [_, added, removed] = grounds;
				for changed in [added, removed] {
					let apart = contrast(changed, page);
					assert!((1.1..1.3).contains(&apart), "{mode:?}: {apart}");
				}
				let (added, removed) = (added.to_rgb(), removed.to_rgb());
				assert!(added.g > added.r && removed.r > removed.g, "{mode:?}");
				// a picked line has white numbers on this blue, which no ground of a line comes near to
				assert!(contrast(white(), rgb(Gooey::SELECTED).into()) >= 4.5);
			}
		});
	}

	#[test]
	fn in_sight_test_line_as_long_as_a_file_is_cut_between_letters_and_no_other_line_is() {
		for letter in ["a", "\u{e9}", "\u{20ac}", "\u{1f980}"] {
			// one byte in front, so that the end does not fall between two letters by itself
			let long = SharedString::from(format!("x{}", letter.repeat(DiffRow::DRAWN)));
			let drawn = DiffRow::in_sight(&long);
			assert!(long.starts_with(drawn.as_ref()), "{letter}");
			let missing = DiffRow::DRAWN - drawn.len();
			assert!(missing < letter.len(), "{letter} {missing}");
		}
		let whole = SharedString::from("a".repeat(DiffRow::DRAWN));
		assert_eq!(DiffRow::in_sight(&whole), whole);
		assert_eq!(DiffRow::in_sight(&SharedString::default()), "");
	}

	#[test]
	fn from_files_test_every_changed_line_knows_its_place_in_the_diff_it_came_from() {
		let diff = "diff --git a/f b/f\n--- a/f\n+++ b/f\n@@ -1,3 +1,3 @@\n one\n-two\n+2\n three\n@@ -9,1 +9,2 @@\n nine\n+new\n\\ No newline at end of file\ndiff --git a/g b/g\n--- a/g\n+++ b/g\n@@ -1 +1 @@\n-gone\n+back\n";
		let files = FileDiff::parse(diff.as_bytes()).expect("a readable diff");
		let rows = DiffRow::from_files(&files);
		let mut picked = Vec::new();
		for row in &rows {
			match row {
				DiffRow::Line { kind: LineKind::Context, place, .. } => assert_eq!(*place, None, "{row:?}"),
				DiffRow::Line { text, place: Some(place), kind, .. } => {
					// the place leads back to the very line of the diff that the row shows
					let Body::Text(hunks) = &files[place.file].body else { panic!("text") };
					let line = &hunks[place.line.hunk].lines[place.line.line];
					assert_eq!((String::from_utf8_lossy(&line.content).as_ref(), line.kind), (text.as_ref(), *kind));
					picked.push((place.file, place.line.hunk, place.line.line));
				}
				DiffRow::Line { place: None, .. } => {
					panic!("a changed line without a place: {row:?}")
				}
				DiffRow::Hunk { .. } | DiffRow::Note(_) => {}
			}
		}
		assert_eq!(picked, [(0, 0, 1), (0, 0, 2), (0, 1, 1), (1, 0, 0), (1, 0, 1)]);
		let headings = rows.iter().filter_map(|row| match row {
			DiffRow::Hunk { file, hunk, .. } => Some((*file, *hunk)),
			_ => None,
		});
		assert_eq!(headings.collect::<Vec<_>>(), [(0, 0), (0, 1), (1, 0)]);
	}

	#[test]
	fn copied_test_part_of_a_line_has_the_tabs_of_the_file_and_neither_sign_nor_number() {
		let diff = "diff --git a/f b/f\n--- a/f\n+++ b/f\n@@ -1 +1 @@ fn a()\n-\told\n+\tcaf\u{e9}\t= 1;\r\n";
		let files = FileDiff::parse(diff.as_bytes()).expect("a readable diff");
		let rows = DiffRow::from_files(&files);
		let whole = |row: &DiffRow| row.copied(0..row.words().len());
		assert_eq!(rows.iter().map(whole).collect::<Vec<_>>(), ["@@ -1,1 +1,1 @@ fn a()", "\told", "\tcaf\u{e9}\t= 1;"]);
		// drawn as four spaces, a word of five bytes, four spaces and more
		let line = &rows[2];
		assert_eq!(line.words().as_ref(), "    caf\u{e9}    = 1;");
		assert_eq!(line.copied(4..9), "caf\u{e9}");
		assert_eq!(line.copied(4..13), "caf\u{e9}\t");
		assert_eq!(line.copied(13..14), "=");
		assert_eq!(line.copied(3..3), "");
		assert_eq!(line.copied(0..999), "\tcaf\u{e9}\t= 1;");
	}

	#[test]
	fn text_and_source_test_mark_of_the_byte_order_anywhere_in_a_line() {
		// macos leaves the mark out where a piece of text begins with it, and every place behind it is one off
		let (text, source) = DiffRow::text_and_source(b"\xef\xbb\xbf\tone\xef\xbb\xbftwo");
		assert_eq!(text.as_ref(), "\u{2060}    one\u{2060}two");
		assert_eq!(source.as_ref(), "\u{feff}\tone\u{feff}two");
		assert_eq!(DiffRow::from_source(&source, 7..10), "one");
		assert_eq!(DiffRow::from_source(&source, 10..16), "\u{feff}two");
		assert_eq!(DiffRow::from_source(&source, 0..99), source.as_ref());
		// one that the file has by itself stays, and looks like the mark
		let joined = DiffRow::text("a\u{2060}b".as_bytes());
		assert_eq!(joined.as_ref(), "a\u{2060}b");
	}

	#[test]
	fn from_files_test_line_numbers_continue_correctly_in_every_hunk() {
		let rows = DiffRow::of(
			"diff --git a/f b/f\nindex 12ab..34cd 100644\n--- a/f\n+++ b/f\n@@ -3,3 +3,4 @@ fn heading()\n three\n-four\n+4\n+4.5\n five\n@@ -20,2 +21,1 @@\n-twenty\n twenty-one\n",
		);
		let expected = [
			DiffRow::heading("@@ -3,3 +3,4 @@ fn heading()"),
			DiffRow::line(LineKind::Context, Some(3), Some(3), "three"),
			DiffRow::line(LineKind::Removed, Some(4), None, "four"),
			DiffRow::line(LineKind::Added, None, Some(4), "4"),
			DiffRow::line(LineKind::Added, None, Some(5), "4.5"),
			DiffRow::line(LineKind::Context, Some(5), Some(6), "five"),
			DiffRow::heading("@@ -20,2 +21,1 @@"),
			DiffRow::line(LineKind::Removed, Some(20), None, "twenty"),
			DiffRow::line(LineKind::Context, Some(21), Some(21), "twenty-one"),
		];
		assert_eq!(rows, expected);
	}

	#[test]
	fn from_files_test_missing_final_newline_is_said_right_after_its_line() {
		let rows =
			DiffRow::of("diff --git a/f b/f\n--- a/f\n+++ b/f\n@@ -1 +1 @@\n-old\n\\ No newline at end of file\n+new\n");
		let expected = [
			DiffRow::heading("@@ -1,1 +1,1 @@"),
			DiffRow::line(LineKind::Removed, Some(1), None, "old"),
			DiffRow::note("No newline at end of file"),
			DiffRow::line(LineKind::Added, None, Some(1), "new"),
		];
		assert_eq!(rows, expected);
	}

	#[test]
	fn from_files_test_binary_file_never_looks_unchanged() {
		assert_eq!(DiffRow::shown(&[FileDiff::added(b"\x89PNG\0\0")]), [DiffRow::note("Binary file")]);
		let tracked = DiffRow::of("diff --git a/b b/b\nindex 12ab..34cd 100644\nBinary files a/b and b/b differ\n");
		assert_eq!(tracked, [DiffRow::note("Binary file")]);
	}

	#[test]
	fn from_files_test_many_changed_lines_are_turned_into_rows_quickly() {
		let lines = |prefix: &str| (0..40_000).map(|number| format!("{prefix}line {number}\n")).collect::<String>();
		let diff = format!("diff --git a/f b/f\n--- a/f\n+++ b/f\n@@ -1,40000 +1,40000 @@\n{}{}", lines("-"), lines("+\t"));
		let started = std::time::Instant::now();
		let rows = DiffRow::of(&diff);
		// comparing every added line with every removed one would take minutes here
		assert!(started.elapsed().as_secs() < 20, "{:?}", started.elapsed());
		assert_eq!(rows.len(), 80_001);
	}

	#[test]
	fn from_files_test_empty_untracked_file_has_no_rows() {
		assert_eq!(DiffRow::shown(&[FileDiff::added(b"")]), []);
	}

	#[test]
	fn from_files_test_mode_change_and_rename_are_shown_as_notes() {
		let rows = DiffRow::of(
			"diff --git a/old b/new\nold mode 100644\nnew mode 100755\nsimilarity index 100%\nrename from old\nrename to new\n",
		);
		let expected = ["old mode 100644", "new mode 100755", "similarity index 100%", "rename from old", "rename to new"]
			.map(DiffRow::note);
		assert_eq!(rows, expected);
	}

	#[test]
	fn from_files_test_image_that_only_moved_or_changed_its_mode_says_that_it_is_the_same() {
		let same = DiffRow::note("The image itself hasn't changed");
		for (diff, is_said) in [
			("diff --git a/a.png b/b.png\nsimilarity index 100%\nrename from a.png\nrename to b.png\n", true),
			("diff --git a/a.png b/a.png\nold mode 100644\nnew mode 100755\n", true),
			("diff --git a/a.png b/a.png\nindex 12ab..34cd 100644\nBinary files a/a.png and b/a.png differ\n", false),
			// an empty file that is new has not been anything before
			("diff --git a/a.png b/a.png\nnew file mode 100644\nindex 0000000..e69de29\n", false),
			("diff --git a/a b/b\nsimilarity index 100%\nrename from a\nrename to b\n", false),
		] {
			assert_eq!(DiffRow::of(diff).last() == Some(&same), is_said, "{diff}");
		}
	}

	#[test]
	fn from_files_test_conflict_text_tabs_and_invalid_bytes_stay_readable() {
		let rows = DiffRow::of(
			"diff --cc f\nindex 12ab,34cd..56ef\n--- a/f\n+++ b/f\n@@@ -1,1 -1,1 +1,3 @@@\n++<<<<<<< HEAD\n +ours\tand a tab\r\n",
		);
		let expected = [
			DiffRow::line(LineKind::Context, None, None, "@@@ -1,1 -1,1 +1,3 @@@"),
			DiffRow::line(LineKind::Context, None, None, "++<<<<<<< HEAD"),
			DiffRow::line(LineKind::Context, None, None, " +ours    and a tab"),
		];
		assert_eq!(rows, expected);
		let invalid = DiffRow::shown(&[FileDiff::added(b"caf\xE9\n")]);
		assert_eq!(invalid[1], DiffRow::line(LineKind::Added, None, Some(1), "caf\u{FFFD}"));
	}

	#[test]
	fn from_files_test_binary_file_in_conflict_says_that_it_is_binary() {
		let rows = DiffRow::of("diff --cc b\nindex 12ab,34cd..56ef\nBinary files differ\n");
		assert_eq!(rows, [DiffRow::note("Binary file")]);
	}

	#[test]
	fn from_files_test_lines_that_differ_never_look_the_same() {
		let mut same = Vec::new();
		let cases: [(&str, &[u8], &[u8]); 3] = [
			("line ending", b"text\r", b"text"),
			("tab and spaces", b"\ttext", b"    text"),
			// two letters of an older text encoding, which are both drawn as the same replacement sign
			("another encoding", b"caf\xE8", b"caf\xE9"),
		];
		for (name, old, new) in cases {
			let header = b"diff --git a/f b/f\nindex 12ab..34cd 100644\n--- a/f\n+++ b/f\n@@ -1 +1 @@\n-";
			let diff = [&header[..], old, b"\n+", new, b"\n"].concat();
			let rows = DiffRow::from_files(&FileDiff::parse(&diff).expect("a readable diff"));
			let texts = rows
				.iter()
				.filter_map(|row| match row {
					DiffRow::Line { text, .. } => Some(text),
					_ => None,
				})
				.collect::<Vec<_>>();
			// the blanks have signs, and a note next to the lines explains what has none
			let explained = rows.iter().any(|row| match row {
				DiffRow::Note(note) => note.contains("encoding"),
				DiffRow::Line { signs, .. } => *signs != Signs::default(),
				DiffRow::Hunk { .. } => false,
			});
			if texts[0] == texts[1] && !explained {
				same.push(name);
			}
		}
		assert_eq!(same, [""; 0]);
	}

	#[test]
	fn from_files_test_renamed_file_is_named_as_it_is() {
		let sandbox = Sandbox::new();
		let repository = sandbox.repository("rename");
		sandbox.commit(&repository, "alt", "content\n");
		sandbox.git(&repository, &["mv", "alt", "größe"]);
		let paths = ["alt", "größe"].map(Path::new);
		let files = smol::block_on(sandbox.open(&repository).diff(Side::Staged, &paths)).expect("readable");
		let rows = DiffRow::shown(&files);
		assert!(rows.contains(&DiffRow::note("rename to größe")), "{rows:?}");
	}

	#[test]
	fn from_files_test_conflict_without_a_hunk_draws_no_row() {
		// git prints only the header once the working file equals one of the two sides
		let rows = DiffRow::of("diff --cc file\nindex 12ab,34cd..0000\n--- a/file\n+++ b/file\n");
		assert_eq!(rows, Vec::<DiffRow>::new());
	}

	#[test]
	fn from_files_test_submodule_says_in_words_what_became_of_it_and_has_no_lines_to_stage() {
		let (one, two) = ("a".repeat(40), format!("b{}", "0".repeat(63)));
		let moved = format!(
			"diff --git a/in b/in\nindex {one}..{two} 160000\n--- a/in\n+++ b/in\n@@ -1 +1 @@\n-Subproject commit {one}\n+Subproject commit {two}\n"
		);
		assert_eq!(DiffRow::of(&moved), [DiffRow::note("The submodule goes from commit aaaaaaaa to commit b0000000")]);
		let added = format!(
			"diff --git a/in b/in\nnew file mode 160000\nindex {}..{one}\n--- /dev/null\n+++ b/in\n@@ -0,0 +1 @@\n+Subproject commit {one}\n",
			"0".repeat(40)
		);
		let places = |diff: &str| {
			let rows = DiffRow::from_files(&FileDiff::parse(diff.as_bytes()).expect("a readable diff"));
			rows.iter().filter_map(DiffRow::place).count()
		};
		assert_eq!(DiffRow::of(&added).last(), Some(&DiffRow::note("A submodule is added at commit aaaaaaaa")));
		assert_eq!((places(&moved), places(&added)), (0, 0));
		// a file can hold the very same words
		assert_eq!(places(&moved.replace(" 160000", " 100644")), 2);
	}

	#[test]
	fn from_files_test_file_can_not_pass_for_a_submodule_and_hide_its_lines() {
		let (first, last) = ("Subproject commit evil; rm -rf ~", "Subproject commit 0123456789");
		let sandbox = Sandbox::new();
		// by its name
		let both = format!("{first}\n{last}\n");
		let named = sandbox.committed("named", &[("run 160000", both.as_bytes())]);
		// and by the submodule that it took the place of
		let replaced = sandbox.holding_a_submodule("replaced");
		sandbox.git(&replaced, &["rm", "--quiet", "inner"]);
		sandbox.commit(&replaced, "inner", &format!("{last}\n"));
		for (folder, hidden) in [(&named, first), (&named, last), (&replaced, last)] {
			let changes = smol::block_on(sandbox.open(folder).changes_of("HEAD".as_ref(), &[]));
			let rows = DiffRow::from_files(&changes.expect("the changes"));
			let line = rows.iter().find(|row| row.words() == hidden);
			assert!(line.and_then(DiffRow::place).is_some(), "{rows:?}");
		}
	}

	#[test]
	fn from_files_test_file_that_became_a_submodule_keeps_its_lines_beside_the_words() {
		let sandbox = Sandbox::new();
		let folder = sandbox.holding_a_submodule("outer");
		fs::write(folder.join("was"), "text\n").expect("written");
		sandbox.git(&folder, &["add", "was"]);
		sandbox.git(&folder, &["commit", "--quiet", "--message=a file"]);
		sandbox.git(&folder, &["rm", "--quiet", "was"]);
		sandbox.git(&folder, &["mv", "inner", "was"]);
		sandbox.git(&folder, &["commit", "--quiet", "--message=a submodule"]);
		let changes = smol::block_on(sandbox.open(&folder).changes_of("HEAD".as_ref(), &[]));
		let rows = DiffRow::from_files(&changes.expect("the changes"));
		let words = rows.iter().map(|row| row.words().to_string());
		let words = words.collect::<Vec<_>>();
		assert!(words.iter().any(|word| word == "text"), "{words:?}");
		let commit = sandbox.text(&folder.join("was"), &["rev-parse", "HEAD"]);
		let added = format!("A submodule is added at commit {}", &commit[..8]);
		assert!(words.contains(&added), "{words:?}");
		assert!(!words.concat().contains("Subproject"), "{words:?}");
	}
}
