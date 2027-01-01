use {
	super::{
		blame::BlameView,
		changed_image::ImageChange,
		diff_row::DiffRow,
		syntax::{Shades, Shading},
	},
	crate::{
		git::Repository,
		vcs::{Body, FileDiff, LineKind, Version, VersionContent},
	},
	gpui::{Context, HighlightStyle, SharedString, StyledText, Task, combine_highlights},
	gpui_component::Theme,
	std::{
		collections::{BTreeSet, HashMap, VecDeque},
		iter::{Peekable, from_fn},
		mem,
		ops::{Deref, Range},
		path::{Path, PathBuf},
		sync::Arc,
		vec::IntoIter,
	},
};

/// the shades of some rows, each with the place of its row
type RowShades = Vec<(usize, Shades)>;

/// the rows of a diff, and the colors of those that have some by now
#[derive(Clone, Default)]
pub struct ColoredRows {
	rows: Arc<Vec<DiffRow>>,
	/// by the places of the rows, and shorter than the rows while the first colors are still on their way
	shades: Arc<Vec<Shades>>,
}

impl Deref for ColoredRows {
	type Target = [DiffRow];

	fn deref(&self) -> &Self::Target {
		&self.rows
	}
}

impl ColoredRows {
	pub fn new(rows: Vec<DiffRow>) -> Self {
		Self { rows: Arc::new(rows), shades: Arc::default() }
	}

	/// takes over the colors of another diff of the same file for the lines that read the same, so that nothing
	/// blinks after some of them were staged
	pub fn colored_like(mut self, before: &Self) -> Self {
		if before.shades.is_empty() {
			return self;
		}
		// the heading of a chunk has no colors, and other numbers after a part of it was staged
		let is_line = |row: &DiffRow| matches!(row, DiffRow::Line { .. });
		let known = before.rows.iter().zip(before.shades.iter());
		let known = known.filter(|(row, _)| is_line(row));
		let mut known = known.map(|(row, shades)| (row.words(), shades)).collect::<Vec<_>>();
		let mut shades = vec![Shades::new(); self.rows.len()];
		let lines = self.rows.iter().zip(&mut shades);
		let lines = lines.filter(|(row, _)| is_line(row));
		let mut lines = lines.map(|(row, own)| (row.words(), own)).collect::<Vec<_>>();
		// the same words can be a comment in one place and code in another, so the order decides which line is which
		// what stands below a change is matched from the end, because a line that is gone moves all that follow
		let pairs = known.iter().rev().zip(lines.iter().rev());
		let below = pairs.take_while(|(known, line)| known.0 == line.0).count();
		let known_below = known.split_off(known.len() - below);
		let lines_below = lines.split_off(lines.len() - below);
		for ((_, shades), (_, own)) in known_below.into_iter().zip(lines_below) {
			own.clone_from(shades);
		}
		let mut others = HashMap::<_, VecDeque<_>>::new();
		for (words, shades) in known {
			others.entry(words).or_default().push_back(shades);
		}
		for (words, own) in lines {
			if let Some(shades) = others.get_mut(words).and_then(VecDeque::pop_front) {
				own.clone_from(shades);
			}
		}
		self.shades = Arc::new(shades);
		self
	}

	pub fn forget_colors(&mut self) {
		self.shades = Arc::default();
	}

	pub fn color(&mut self, batch: RowShades) {
		let shades = Arc::make_mut(&mut self.shades);
		shades.resize(self.rows.len(), Shades::new());
		for (row, colors) in batch {
			if let Some(shades) = shades.get_mut(row) {
				*shades = colors;
			}
		}
	}

	pub fn shades(&self, row: usize) -> Option<&Shades> {
		self.shades.get(row)
	}

	/// the words of a row in their colors, and behind them what is selected
	pub fn words(
		words: &SharedString,
		shades: Option<&Shades>,
		selected: Option<Range<usize>>,
		theme: &Theme,
	) -> StyledText {
		let words = DiffRow::in_sight(words);
		let looks = Self::looks(&words, shades, selected, theme);
		StyledText::new(words).with_highlights(looks)
	}

	fn looks(
		words: &str,
		shades: Option<&Shades>,
		selected: Option<Range<usize>>,
		theme: &Theme,
	) -> Vec<(Range<usize>, HighlightStyle)> {
		let whole = |part: Range<usize>| BlameView::whole_letters(words, part);
		let shades = shades.into_iter().flatten();
		let shades = shades.map(|(range, shade)| {
			// a line that is cut for drawing ends before its last color
			let range = range.start..range.end.min(words.len());
			(whole(range), shade.style(theme))
		});
		let selected = selected.map(|part| {
			let style = HighlightStyle { background_color: Some(theme.selection), ..HighlightStyle::default() };
			(whole(part), style)
		});
		combine_highlights(selected, shades).collect()
	}
}

/// the file that a diff is about, of which its rows are only pieces
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiffedFile {
	path: PathBuf,
	/// missing for a file that is new
	old: Option<Version>,
}

impl DiffedFile {
	/// nothing for what has no lines of code, such as a link or a submodule
	pub fn of(diff: &FileDiff, path: Option<&Path>) -> Option<Self> {
		let names = [path, diff.new_path.as_deref(), diff.old_path.as_deref()];
		let path = names.into_iter().flatten().next()?;
		let is_code = matches!(diff.body, Body::Text(_)) && ImageChange::is_about_files(diff);
		is_code.then(|| Self {
			path: path.to_path_buf(),
			old: diff.blobs.clone().and_then(|blobs| blobs.old).map(Version::Stored),
		})
	}

	/// colors the rows away from the window, some lines at a time, so that the text never waits
	/// colors that the rows took over from another diff are gone at the end where this one has none
	pub fn color<View: 'static>(
		self,
		rows: &ColoredRows,
		repository: Repository,
		cx: &mut Context<View>,
		take: impl Fn(&mut View, RowShades) + 'static,
	) -> Task<()> {
		let rows = rows.clone();
		let shading = async move {
			let taken_over = rows.shades.iter().enumerate();
			let taken_over = taken_over.filter(|(_, shades)| !shades.is_empty());
			let mut taken_over = taken_over.map(|(row, _)| row).collect::<BTreeSet<_>>();
			let mut steps = DiffShading::read(&self, &rows, &repository).await;
			Some(from_fn(move || {
				let batch = steps.as_mut().and_then(Iterator::next).or_else(|| {
					let left = mem::take(&mut taken_over).into_iter();
					let left = left.map(|row| (row, Shades::new())).collect::<RowShades>();
					(!left.is_empty()).then_some(left)
				})?;
				for (row, _) in &batch {
					taken_over.remove(row);
				}
				Some(batch)
			}))
		};
		Shading::in_background(shading, cx, take)
	}
}

/// one of the two files that a diff compares, colored from its top
struct Side {
	shading: Shading,
	/// the number of the last line that was colored
	line: usize,
	/// the lines that show, each with the place of its row
	shown: Peekable<IntoIter<(usize, usize)>>,
}

/// goes through both files of a diff in turns, and each step gives the shades of the next rows
/// a row alone doesn't say whether it is code: a comment can begin far above the chunk, and a page can hold a script
struct DiffShading {
	sides: VecDeque<Side>,
}

impl DiffShading {
	async fn read(file: &DiffedFile, rows: &[DiffRow], repository: &Repository) -> Option<Self> {
		let old = match &file.old {
			Some(version) => {
				let old = repository.content_up_to(version, Shading::FILE_LIMIT);
				match old.await.ok()? {
					VersionContent::Bytes(old) => old,
					VersionContent::TooLarge(_) => return None,
				}
			}
			None => Vec::new(),
		};
		Self::new(&file.path, &old, rows)
	}

	/// the new file is the old one with the rows in it, so it doesn't have to be read, and is what the diff shows
	/// also where the file on the disk is another one by now
	fn new(path: &Path, old: &[u8], rows: &[DiffRow]) -> Option<Self> {
		let old = old.split_inclusive(|byte| *byte == b'\n');
		let old = old.map(|line| DiffRow::source(line.strip_suffix(b"\n").unwrap_or(line)));
		let old = old.collect::<Vec<_>>();
		let mut new = Vec::with_capacity(old.len());
		let (mut removed, mut kept) = (Vec::new(), Vec::new());
		// the old lines that are behind already
		let mut next = 0;
		for (row, line) in rows.iter().enumerate() {
			let DiffRow::Line { kind, old: old_number, new: new_number, source, .. } = line else {
				continue;
			};
			if let Some(number) = new_number {
				// what lies between two chunks is the same in both
				let between = number.checked_sub(new.len() + 1)?;
				new.extend_from_slice(old.get(next..next + between)?);
				next += between;
				new.push(source.clone());
				kept.push((*number, row));
			}
			if let Some(number) = old_number {
				// another file would have its colors in other places
				if *number != next + 1 || old.get(next)? != source {
					return None;
				}
				next += 1;
				if *kind == LineKind::Removed {
					removed.push((*number, row));
				}
			}
		}
		let sides = [(new, kept), (old, removed)].into_iter();
		let sides = sides.filter(|(_, shown)| !shown.is_empty());
		let sides = sides.filter_map(|(lines, shown)| {
			Some(Side { shading: Shading::of(path, &lines)?, line: 0, shown: shown.into_iter().peekable() })
		});
		Some(Self { sides: sides.collect() })
	}
}

impl Iterator for DiffShading {
	type Item = RowShades;

	fn next(&mut self) -> Option<Self::Item> {
		let mut rows = RowShades::new();
		while rows.is_empty() {
			let mut side = self.sides.pop_front()?;
			let Some(batch) = side.shading.next() else {
				continue;
			};
			for shades in batch {
				side.line += 1;
				if let Some((_, row)) = side.shown.next_if(|(line, _)| *line == side.line) {
					rows.push((row, shades));
				}
			}
			// what comes after the last chunk is in nobody's sight
			if side.shown.peek().is_some() {
				self.sides.push_back(side);
			}
		}
		Some(rows)
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{ColoredRows, DiffShading, DiffedFile},
		crate::{
			git::Side,
			sandbox::{Random, Sandbox},
			ui::{
				Gooey,
				diff_row::DiffRow,
				syntax::{Shade, Shades, Shading},
			},
			vcs::LineKind,
		},
		gpui::{HighlightStyle, SharedString, TestAppContext},
		gpui_component::ActiveTheme,
		std::{fs, os::unix::fs::symlink, path::Path, slice},
	};

	impl ColoredRows {
		/// each colored word with the row it is in
		pub fn colored_words(&self) -> Vec<(usize, String, Shade)> {
			let rows = self.rows.iter().zip(self.shades.iter()).enumerate();
			let words = rows.flat_map(|(index, (row, shades))| {
				let words = shades.iter().map(move |(range, shade)| (index, String::from(&row.words()[range.clone()]), *shade));
				words.collect::<Vec<_>>()
			});
			words.collect()
		}
	}

	impl DiffShading {
		/// what a change of a file looks like, read the way a view reads it
		fn colored(sandbox: &Sandbox, name: &str, old: &[u8], new: &[u8]) -> ColoredRows {
			let folder = sandbox.committed(&format!("colors-{name}-{}", sandbox.entries().len()), &[(name, old)]);
			fs::write(folder.join(name), new).expect("written");
			let repository = sandbox.open(&folder);
			let diff = Sandbox::shown(&repository, Side::Unstaged, name);
			let mut rows = ColoredRows::new(DiffRow::from_files(slice::from_ref(&diff)));
			let file = DiffedFile::of(&diff, None).expect("a file of code");
			// what stands on the disk by now is not what the diff shows
			fs::write(folder.join(name), "\"").expect("written");
			let shading = smol::block_on(Self::read(&file, &rows, &repository));
			shading.into_iter().flatten().for_each(|batch| rows.color(batch));
			rows
		}
	}

	#[test]
	fn read_test_comment_that_begins_far_above_the_chunk_and_a_script_inside_of_a_page() {
		let sandbox = Sandbox::new();
		let above = "nothing here is code\n".repeat(20);
		let old = format!("/*\n{above}return 1\n*/\nfn a() {{}}\n");
		let new = old.replace("return 1", "return 2");
		let rows = DiffShading::colored(&sandbox, "a.rs", old.as_bytes(), new.as_bytes());
		let words = rows.colored_words();
		let comment = |row, words: &str| (row, String::from(words), Shade::Comment);
		assert!(words.contains(&comment(4, "return 1")), "{words:?}");
		assert!(words.contains(&comment(5, "return 2")), "{words:?}");
		let page = format!("<template>\n{}</template>\n<script>\n\n\n\nconst a = 1;\n</script>\n", "<p/>\n".repeat(9));
		let new = page.replace("const a", "let b");
		let rows = DiffShading::colored(&sandbox, "a.vue", page.as_bytes(), new.as_bytes());
		let words = rows.colored_words();
		let keyword = |row, words: &str| (row, String::from(words), Shade::Keyword);
		assert!(words.contains(&keyword(4, "const")), "{words:?}");
		assert!(words.contains(&keyword(5, "let")), "{words:?}");
	}

	#[test]
	fn read_test_every_row_has_the_colors_that_its_line_has_in_the_whole_file() {
		const LINES: [&str; 9] =
			["/* open", "close */", "let a = \"b\";", "\tfn c() -> u8 { 1 }", "// d", "", "r#\"raw", "\"#;", "é\t\"ü\" 2"];
		let sandbox = Sandbox::new();
		let mut random = Random(7);
		for round in 0..25 {
			let mut lines = |count: u64| {
				let lines = (0..count).map(|_| LINES[random.next() as usize % LINES.len()]);
				lines.collect::<Vec<_>>()
			};
			let old = lines(60);
			let mut new = old.clone();
			let extra = lines(6);
			new.splice(5..7, extra[..3].iter().copied());
			new.splice(30..31, extra[3..].iter().copied());
			new.remove(50);
			let end = ["\n", "\r\n"][round % 2];
			// also without a line feed at the end of a file
			let whole = |lines: &[&str]| lines.join(end).into_bytes();
			let rows = DiffShading::colored(&sandbox, "a.rs", &whole(&old), &whole(&new));
			let shades = |lines: &[&str]| {
				let shading = Shading::of(Path::new("a.rs"), lines).expect("a language");
				shading.flatten().collect::<Vec<Shades>>()
			};
			let (old, new) = (shades(&old), shades(&new));
			let mut seen = 0;
			for (index, row) in rows.iter().enumerate() {
				if let DiffRow::Line { kind, old: before, new: after, .. } = row {
					let line = match kind {
						LineKind::Removed => before.map(|number| &old[number - 1]),
						LineKind::Added | LineKind::Context => after.map(|number| &new[number - 1]),
					};
					assert_eq!(rows.shades(index), line, "{round}: {index}, {row:?}");
					seen += 1;
				}
			}
			assert!(seen > 10, "{round}");
		}
	}

	#[test]
	fn new_test_content_that_the_rows_were_not_made_from_gives_no_colors_and_no_crash() {
		let sandbox = Sandbox::new();
		let old = "fn a() {}\n".repeat(20);
		let folder = sandbox.committed("other", &[("a.rs", old.as_bytes())]);
		fs::write(folder.join("a.rs"), old.replacen("a()", "b()", 11)).expect("written");
		let diff = Sandbox::shown(&sandbox.open(&folder), Side::Unstaged, "a.rs");
		let rows = DiffRow::from_files(&[diff]);
		let shades = |old: &str| DiffShading::new(Path::new("a.rs"), old.as_bytes(), &rows).is_some();
		assert!(shades(&old));
		for other in ["", "fn a() {}\n", "\n", &old.replace("a()", "\u{1f600}")] {
			assert!(!shades(other), "{other:?}");
		}
	}

	#[test]
	fn read_test_file_above_the_limit_stays_plain_on_the_side_that_is_too_large() {
		let sandbox = Sandbox::new();
		let line = "let a = 1;\n";
		let most = line.repeat(Shading::FILE_LIMIT / line.len());
		for (more, is_colored) in [("", true), (line, false)] {
			let old = format!("{most}{more}");
			let new = old.replacen("let a", "let b", 1);
			let rows = DiffShading::colored(&sandbox, "a.rs", old.as_bytes(), new.as_bytes());
			assert_eq!(!rows.colored_words().is_empty(), is_colored, "{}", old.len());
			// git would write the whole of it to the drive before anybody sees how large it is
			let entries = sandbox.entries();
			let last = entries.last().map(|entry| entry.command.contains("unpack-file"));
			assert_eq!(last, Some(is_colored), "{}", old.len());
		}
	}

	#[test]
	fn of_test_link_and_image_are_no_code_and_a_new_file_needs_nothing_from_git() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("kinds", &[("a.rs", b"1\n"), ("b.rs", b"\0")]);
		fs::write(folder.join("b.rs"), b"\0\0").expect("written");
		fs::remove_file(folder.join("a.rs")).expect("removed");
		symlink("b.rs", folder.join("c.rs")).expect("a link");
		fs::write(folder.join("new.rs"), "fn a() {}\n").expect("written");
		sandbox.git(&folder, &["add", "c.rs", "new.rs"]);
		let repository = sandbox.open(&folder);
		let of = |side, path: &str| DiffedFile::of(&Sandbox::shown(&repository, side, path), None);
		assert_eq!(of(Side::Unstaged, "b.rs"), None);
		assert_eq!(of(Side::Staged, "c.rs"), None);
		let new = of(Side::Staged, "new.rs").expect("code");
		assert_eq!(new.old, None);
		assert!(of(Side::Unstaged, "a.rs").is_some_and(|gone| gone.old.is_some()));
	}

	#[test]
	fn colored_like_test_lines_that_read_the_same_keep_their_colors_and_new_ones_are_plain() {
		let sandbox = Sandbox::new();
		let rows = DiffShading::colored(&sandbox, "a.rs", b"let a = 1;\n", b"let a = 2;\nlet b = 3;\n");
		let colors = rows.colored_words();
		assert!(colors.iter().any(|(_, words, _)| words == "3"), "{colors:?}");
		let mut fewer = rows.to_vec();
		fewer.remove(1);
		fewer.push(DiffRow::Note(SharedString::from("let c = 4;")));
		let next = ColoredRows::new(fewer).colored_like(&rows);
		let moved = colors.into_iter().filter(|(row, _, _)| *row != 1);
		let moved = moved.map(|(row, words, shade)| (row - usize::from(row > 1), words, shade));
		assert_eq!(next.colored_words(), moved.collect::<Vec<_>>());
	}

	#[test]
	fn colored_like_test_line_that_stands_in_a_comment_and_in_code_keeps_both_of_its_colors() {
		let sandbox = Sandbox::new();
		let old = b"/*\nlet b = 2;\n*/\nlet b = 2;\nlet c = 3;\n";
		let new = b"/*\nlet b = 2;\n*/\nlet b = 2;\nlet c = 4;\n";
		let rows = DiffShading::colored(&sandbox, "a.rs", old, new);
		let colors = rows.colored_words();
		let shades = colors.iter().filter(|(_, words, _)| words.contains("2"));
		let shades = shades.map(|(_, _, shade)| *shade).collect::<Vec<_>>();
		assert!(shades.contains(&Shade::Comment) && shades.contains(&Shade::Number), "{colors:?}");
		// nothing about these lines has changed, so nothing about their colors may
		let next = ColoredRows::new(rows.to_vec()).colored_like(&rows);
		assert_eq!(next.colored_words(), colors);
	}

	#[test]
	fn colored_like_test_line_below_a_chunk_that_is_gone_keeps_its_own_colors() {
		let sandbox = Sandbox::new();
		let far = "\n".repeat(9);
		let old = format!("/*\nlet b = 2;\n1\n*/\n{far}let b = 2;\nlet c = 3;\n");
		let new = old.replace("\n1\n", "\n2\n").replace("c = 3", "c = 4");
		let rows = DiffShading::colored(&sandbox, "a.rs", old.as_bytes(), new.as_bytes());
		let headings = rows.iter().enumerate();
		let headings = headings.filter(|(_, row)| matches!(row, DiffRow::Hunk { .. }));
		let headings = headings.map(|(index, _)| index).collect::<Vec<_>>();
		let [_, second] = headings[..] else {
			panic!("{headings:?}");
		};
		let colors = rows.colored_words().into_iter();
		let colors = colors.filter(|(row, _, _)| *row > second);
		let colors = colors.map(|(row, words, shade)| (row - second, words, shade));
		let left = ColoredRows::new(rows[second..].to_vec()).colored_like(&rows);
		let left = left.colored_words();
		assert!(left.contains(&(3, String::from("let"), Shade::Keyword)), "{left:?}");
		assert_eq!(left, colors.collect::<Vec<_>>());
	}

	#[test]
	fn words_test_colors_end_with_the_part_that_is_drawn_and_never_inside_of_a_letter() {
		TestAppContext::single().update(|cx| {
			gpui_component::init(cx);
			Gooey::apply_theme(cx);
			let theme = cx.theme();
			let long = SharedString::from("a".repeat(DiffRow::DRAWN + 50));
			let end = DiffRow::DRAWN;
			let past = vec![(end - 5..end + 5, Shade::String), (end + 10..end + 20, Shade::Number)];
			let cut = DiffRow::in_sight(&long);
			let looks = ColoredRows::looks(&cut, Some(&past), None, theme);
			assert_eq!(looks, [(end - 5..end, Shade::String.style(theme))]);
			// gpui stops the app at a range that lies outside of the words
			ColoredRows::words(&long, Some(&past), Some(end - 2..end), theme);
			// the accent belongs to the letter in front of it
			let accent = "e\u{301}x";
			let color = Shade::String.style(theme);
			let looks = |shade, selected| ColoredRows::looks(accent, Some(&vec![(shade, Shade::String)]), selected, theme);
			assert_eq!(looks(1..4, None), [(0..4, color)]);
			// what is selected keeps its color
			let selected = HighlightStyle { background_color: Some(theme.selection), ..color };
			assert_eq!(looks(3..4, Some(3..4)), [(3..4, selected)]);
			assert_eq!(looks(3..4, Some(1..1)), [(3..4, color)]);
		});
	}
}
