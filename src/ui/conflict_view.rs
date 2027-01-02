use {
	super::{
		Gooey,
		changed_image::Side as ImageSide,
		changeset::Changeset,
		conflicts::{Side, Source},
		diff_row::DiffRow,
		file_row::FileRow,
		history::When,
		off::Off,
		open_menu::{Hinted, OpenMenu},
	},
	crate::{
		git::{Conflicted, Credit, Credits, Half, NoLines, OpenConflict, Pick, Solution},
		vcs::{Commit, Conflict, LineKind, Tool},
	},
	gpui::{
		AnyElement, App, Context, Div, ElementId, EventEmitter, FontWeight, Hsla, IntoElement, ListAlignment, ListOffset,
		ListState, ParentElement, Pixels, Render, RenderImage, SharedString, Styled, Text, Window, canvas, div, list,
		prelude::*, px, rgb,
	},
	gpui_base::ScrollBounce,
	gpui_component::{
		ActiveTheme, Icon, Sizable, blue,
		button::{Button, ButtonVariants},
		h_flex, orange, purple,
		scroll::ScrollableElement,
		v_flex,
	},
	gpui_kit_assets::IconName,
	jiff::tz::TimeZone,
	std::{
		cell::Cell,
		iter,
		ops::Range,
		path::{Path, PathBuf},
		rc::Rc,
		sync::Arc,
	},
};

/// how a side looks in the picker: here is on the left in blue, and there on the right in orange
/// more sides stand below each other, and the third one is purple
impl Half {
	const ALL: [Self; 2] = [Self::Here, Self::There];

	/// the columns whose lines a pick keeps, in the order in which they are written
	fn of(pick: Pick) -> Vec<Self> {
		match pick {
			Pick::Here => vec![Self::Here],
			Pick::There => vec![Self::There],
			Pick::Both => Self::ALL.to_vec(),
			Pick::More(more) => vec![Self::More(more)],
		}
	}

	/// the color that the grounds of the side have a part of, softer in the dark like everything there
	fn color(self, cx: &App) -> Hsla {
		match (self, cx.theme().is_dark()) {
			(Self::Here, false) => blue(500),
			(Self::There, false) => orange(500),
			(Self::More(_), false) => purple(500),
			(Self::Here, true) => rgb(0x8db4f0).into(),
			(Self::There, true) => rgb(0xeca572).into(),
			(Self::More(_), true) => rgb(0xc4a5f2).into(),
		}
	}

	/// the name of the side and the strip beside its lines
	fn strong(self, cx: &App) -> Hsla {
		match self {
			_ if cx.theme().is_dark() => self.color(cx),
			Self::Here => blue(600),
			// the darker ones of the scale turn red, which stands for something else here
			Self::There => Hsla { l: 0.34, ..orange(500) },
			Self::More(_) => purple(600),
		}
	}

	fn id(self) -> SharedString {
		match self {
			Self::Here => "left".into(),
			Self::There => "right".into(),
			Self::More(more) => format!("side {}", more + 3).into(),
		}
	}

	/// what is behind a card and a headline
	fn ground(self, cx: &App) -> Hsla {
		let theme = cx.theme();
		let strength = if theme.is_dark() { 0.14 } else { 0.1 };
		theme.background.blend(self.color(cx).opacity(strength))
	}

	/// what is behind lines, which are read for longer than a headline
	fn pale(self, cx: &App) -> Hsla {
		self.color(cx).opacity(0.05)
	}

	fn edge(self, cx: &App) -> Hsla {
		self.color(cx).opacity(0.35)
	}
}

impl Side {
	const PADDING: Pixels = px(12.);
	/// how much room a name has before the button beside it goes below it
	const NAME: Pixels = px(110.);

	/// a gray that also reads on the color of a card
	fn gray(cx: &App) -> Hsla {
		let theme = cx.theme();
		theme.muted_foreground.blend(theme.foreground.opacity(0.1))
	}

	/// what is behind the cards and behind the buttons for the whole file
	fn band(cx: &App) -> Hsla {
		cx.theme().muted.opacity(0.4)
	}

	/// gray words by a name that nothing beside them has, for a screen reader
	pub fn small(name: impl Into<ElementId>, words: impl Into<SharedString>, cx: &App) -> Div {
		div().truncate().text_sm().text_color(Self::gray(cx)).child(Text::new(name.into(), words.into()))
	}

	/// a branch often differs from another one only in how it ends, so a long name is cut in its middle
	fn title(name: &SharedString, column: Half, cx: &App) -> Div {
		div()
			.whitespace_nowrap()
			.overflow_hidden()
			.text_ellipsis_middle()
			.font_weight(FontWeight::SEMIBOLD)
			.text_color(column.strong(cx))
			.child(Text::new(("name", column.place()).into(), FileRow::one_line(name)))
	}

	/// the side as it stands above the file, with the button that takes it
	fn card(&self, column: Half, more: Option<String>, button: Button, cx: &App) -> Div {
		let name = FileRow::one_line(&self.name);
		let words = v_flex()
			.id(("side", column.place()))
			.flex_1()
			.min_w(Self::NAME)
			.child(Self::small("role", self.role.clone(), cx))
			.child(Self::title(&self.name, column, cx))
			.children(self.detail.clone().map(|detail| Self::small("detail", detail, cx)))
			.children(more.map(|more| Self::small("more", more, cx)))
			.tooltip(OpenMenu::hint(name));
		h_flex()
			.flex_1()
			.min_w_0()
			.flex_wrap()
			.content_center()
			.gap_2()
			.px(Self::PADDING)
			.py_2()
			.rounded(cx.theme().radius_lg)
			.border_1()
			.border_color(column.edge(cx))
			.bg(column.ground(cx))
			.child(words)
			.child(button)
	}

	/// a side that was chosen, in its color, or no side by its name, with the button that takes the choice back
	pub fn chosen(column: Option<Half>, words: Div, change: Button, cx: &App) -> Div {
		let theme = cx.theme();
		let (strong, ground) = match column {
			Some(column) => (column.strong(cx), column.ground(cx)),
			None => (theme.muted_foreground, theme.muted),
		};
		h_flex()
			.h(px(36.))
			.pl_2()
			.pr_3()
			.gap_2()
			.border_l(ConflictView::STRIP)
			.border_color(strong)
			.bg(ground)
			.child(Icon::new(IconName::Check).small().flex_none().text_color(strong))
			.child(words.flex_1().min_w_0())
			.child(change)
	}

	/// a side by its name, which gives way to the words behind it only once those have no room left
	pub fn beside(&self, column: Half, words: impl Into<SharedString>, cx: &App) -> Div {
		let is_branch = matches!(self.source, Source::Branch { .. });
		let role = (!is_branch).then(|| Self::small("role", FileRow::one_line(&self.role), cx).flex_none());
		h_flex()
			.gap_2()
			.children(role)
			.child(Self::title(&self.name, column, cx).flex_shrink_1())
			.child(Self::small("rest", words, cx).flex_1().min_w(px(80.)))
	}

	/// the name of the file, which stays where it is while the lines scroll
	fn heading(path: &Path, count: Option<String>, cx: &App) -> Div {
		h_flex()
			.flex_none()
			.h(px(32.))
			.px_3()
			.gap_2()
			.border_b_1()
			.border_color(cx.theme().border)
			.child(Icon::new(IconName::File).small())
			.child(
				div()
					.flex_1()
					.truncate()
					.font_weight(FontWeight::MEDIUM)
					.child(Text::new("path".into(), FileRow::one_line(&path.to_string_lossy()))),
			)
			.children(count.map(|count| Self::small("conflicts", count, cx).flex_none()))
	}

	/// both sides beside each other for a file that is taken as a whole, or more than two below each other
	fn cards(cards: Vec<Div>, cx: &App) -> Div {
		div()
			.flex_none()
			.flex()
			.when(cards.len() > 2, |band| band.flex_col())
			.gap_3()
			.p_3()
			.border_b_1()
			.border_color(cx.theme().border)
			.bg(Self::band(cx))
			.children(cards)
	}
}

/// one line of the file on disk, as its bytes with the line feed
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Line {
	/// the number it has in the file with its side in every conflict, which no pick changes
	number: usize,
	start: usize,
	end: usize,
}

impl Line {
	/// the lines of a part of the file, whose first one has this number
	fn all(disk: &[u8], part: Range<usize>, first: usize) -> Vec<Self> {
		let lines = disk[part.clone()].split_inclusive(|byte| *byte == b'\n');
		let lines = lines.zip(first..).scan(part.start, |next, (line, number)| {
			let start = *next;
			*next += line.len();
			Some(Self { number, start, end: *next })
		});
		lines.collect()
	}

	fn bytes(self, file: &Conflicted) -> &[u8] {
		&file.disk[self.start..self.end]
	}

	/// what one side made of the lines that it was made from
	fn compared(file: &Conflicted, old: &[Self], new: &[Self]) -> Vec<(LineKind, Self)> {
		/// two long parts would take a long time, and are then all that changed
		const CELLS: usize = 1_000_000;
		let is_same = |(old, new): &(&Self, &Self)| old.bytes(file) == new.bytes(file);
		let above = old.iter().zip(new).take_while(is_same).count();
		let (old, same, new) = (&old[above..], &new[..above], &new[above..]);
		let below = old.iter().rev().zip(new.iter().rev()).take_while(is_same).count();
		let (old, same_below, new) = (&old[..old.len() - below], &new[new.len() - below..], &new[..new.len() - below]);
		let every = |kind: LineKind, lines: &[Self]| lines.iter().map(|line| (kind, *line)).collect::<Vec<_>>();
		let mut compared = every(LineKind::Context, same);
		if old.len() * new.len() > CELLS {
			compared.extend(every(LineKind::Removed, old));
			compared.extend(every(LineKind::Added, new));
		} else {
			// how many lines are the same from a line of each on
			let width = new.len() + 1;
			let mut same = vec![0_usize; (old.len() + 1) * width];
			for (row, line) in old.iter().enumerate().rev() {
				for (column, other) in new.iter().enumerate().rev() {
					let at = row * width + column;
					same[at] = match is_same(&(line, other)) {
						true => same[at + width + 1] + 1,
						false => same[at + width].max(same[at + 1]),
					};
				}
			}
			let (mut row, mut column) = (0, 0);
			while let (Some(line), Some(other)) = (old.get(row), new.get(column)) {
				let at = row * width + column;
				if is_same(&(line, other)) {
					compared.push((LineKind::Context, *other));
					(row, column) = (row + 1, column + 1);
				} else if same[at + width] >= same[at + 1] {
					compared.push((LineKind::Removed, *line));
					row += 1;
				} else {
					compared.push((LineKind::Added, *other));
					column += 1;
				}
			}
			compared.extend(every(LineKind::Removed, &old[row..]));
			compared.extend(every(LineKind::Added, &new[column..]));
		}
		compared.extend(every(LineKind::Context, same_below));
		compared
	}
}

/// one row of the file below the bar
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Row {
	/// a line without a conflict
	Line(Line),
	/// so many lines that are too far from any conflict to show
	Fold(usize),
	/// the number of an open conflict
	Bar(usize),
	/// where the lines of both sides of an open conflict come from
	Headlines(usize),
	/// a line of each side beside each other, as long as they have some
	Pair {
		conflict: usize,
		lines: [Option<Line>; 2],
	},
	/// what more than two sides were made from, which stands above them
	Before {
		conflict: usize,
		original: usize,
	},
	BeforeLine {
		conflict: usize,
		line: Line,
	},
	/// where one of more than two sides comes from, above what it changed
	Headline {
		conflict: usize,
		column: Half,
	},
	Changed {
		conflict: usize,
		column: Half,
		kind: LineKind,
		line: Line,
	},
	/// what was picked for a conflict
	Picked {
		conflict: usize,
		pick: Pick,
	},
	PickedLine {
		conflict: usize,
		column: Half,
		line: Line,
	},
}

impl Row {
	/// how many lines show above and below a conflict
	const AROUND: usize = 3;
	/// how many of them stay in sight above a conflict that is gone to
	const ABOVE: usize = 2;

	/// the whole file with one pick for each conflict, or none where it is still open
	fn of(file: &Conflicted, picks: &[Option<Pick>]) -> Vec<Self> {
		let first = &file.conflicts[0];
		// the sides first, and then what they were made from
		let (mut rows, mut at) = (Vec::new(), 0);
		let mut next = vec![1; 2 + first.more.len() + first.originals.len()];
		for (conflict, (open, pick)) in file.conflicts.iter().zip(picks).enumerate() {
			let between = Line::all(&file.disk, at..open.block.start, next[0]);
			rows.extend(Self::between(&between, conflict > 0, true));
			let parts = [&open.here, &open.there].into_iter().chain(&open.more).chain(&open.originals);
			let parts = parts.zip(&mut next).map(|(part, next)| {
				let lines = Line::all(&file.disk, part.clone(), *next + between.len());
				*next += between.len() + lines.len();
				lines
			});
			let parts = parts.collect::<Vec<_>>();
			let (sides, originals) = parts.split_at(2 + open.more.len());
			match *pick {
				None if open.more.is_empty() => {
					let (here, there) = (&sides[0], &sides[1]);
					rows.extend([Self::Bar(conflict), Self::Headlines(conflict)]);
					let pairs = (0..here.len().max(there.len()))
						.map(|line| Self::Pair { conflict, lines: [here.get(line).copied(), there.get(line).copied()] });
					rows.extend(pairs);
				}
				None => {
					rows.push(Self::Bar(conflict));
					for (original, lines) in originals.iter().enumerate() {
						if Self::before(open, &file.disk, original) == original {
							rows.push(Self::Before { conflict, original });
							rows.extend(lines.iter().map(|line| Self::BeforeLine { conflict, line: *line }));
						}
					}
					for (place, lines) in sides.iter().enumerate() {
						let column = Half::at(place);
						rows.push(Self::Headline { conflict, column });
						let compared = Line::compared(file, &originals[place.saturating_sub(1)], lines).into_iter();
						rows.extend(compared.map(|(kind, line)| Self::Changed { conflict, column, kind, line }));
					}
				}
				Some(pick) => {
					rows.push(Self::Picked { conflict, pick });
					for column in Half::of(pick) {
						let lines = sides[column.place()].iter();
						rows.extend(lines.map(|line| Self::PickedLine { conflict, column, line: *line }));
					}
				}
			}
			at = open.block.end;
		}
		let rest = Line::all(&file.disk, at..file.disk.len(), next[0]);
		rows.extend(Self::between(&rest, true, false));
		rows
	}

	/// the first one that is the same as an original, which stands for all that are
	fn before(open: &OpenConflict, disk: &[u8], original: usize) -> usize {
		let same = open.originals.iter().position(|other| disk[other.clone()] == disk[open.originals[original].clone()]);
		same.unwrap_or(original)
	}

	/// the lines without a conflict that show, and how many don't
	fn between(lines: &[Line], is_below_one: bool, is_above_one: bool) -> Vec<Self> {
		let shown = |is_near: bool| if is_near { Self::AROUND } else { 0 };
		let (first, last) = (shown(is_below_one), shown(is_above_one));
		let hidden = lines.len().saturating_sub(first + last);
		let drawn = |lines: &[Line]| lines.iter().copied().map(Self::Line).collect::<Vec<_>>();
		// a row that says one line is hidden has room for that line
		if hidden < 2 {
			return drawn(lines);
		}
		let mut rows = drawn(&lines[..first]);
		rows.push(Self::Fold(hidden));
		rows.extend(drawn(&lines[first + hidden..]));
		rows
	}

	fn conflict(&self) -> Option<usize> {
		match *self {
			Self::Line(_) | Self::Fold(_) => None,
			Self::Bar(conflict)
			| Self::Headlines(conflict)
			| Self::Pair { conflict, .. }
			| Self::Before { conflict, .. }
			| Self::BeforeLine { conflict, .. }
			| Self::Headline { conflict, .. }
			| Self::Changed { conflict, .. }
			| Self::Picked { conflict, .. }
			| Self::PickedLine { conflict, .. } => Some(conflict),
		}
	}

	/// whether it holds lines and doesn't stand above them
	fn has_lines(&self) -> bool {
		!matches!(
			self,
			Self::Bar(_) | Self::Headlines(_) | Self::Before { .. } | Self::Headline { .. } | Self::Picked { .. }
		)
	}

	/// whether the lines of both rows stand together without anything between them
	fn goes_on(&self, other: Option<&Self>) -> bool {
		other.is_some_and(|other| other.has_lines() && other.conflict() == self.conflict())
	}

	/// the bar of the next open conflict: below the one that was last at hand, or without one from this row on, and
	/// else the first one of the file
	fn next(rows: &[Self], last: Option<usize>, from: usize) -> Option<usize> {
		let bars = rows.iter().enumerate();
		let mut bars = bars.filter_map(|(row, kind)| match kind {
			Self::Bar(conflict) => Some((row, *conflict)),
			_ => None,
		});
		let first = bars.clone().next()?;
		let below = bars.find(|(row, conflict)| match last {
			Some(last) => *conflict > last,
			None => *row >= from,
		});
		Some(below.unwrap_or(first).0)
	}
}

/// a file in conflict, where i pick a side for each conflict, and nothing is written before the last click
pub struct ConflictView {
	file: Conflicted,
	/// one for each side that the conflicts have, and the names of what they were made from, where jj says them
	sides: Vec<Side>,
	originals: Vec<Side>,
	picks: Vec<Option<Pick>>,
	/// nothing until git has answered
	credits: Option<Credits>,
	/// the conflicts whose sides look the same because only their line endings differ
	alike: Vec<bool>,
	rows: Vec<Row>,
	/// as wide as the longest number of a line
	numbers: Pixels,
	list: ListState,
	/// the width for which the heights of the rows out of sight were guessed
	guessed: Rc<Cell<Pixels>>,
	/// the conflict that was gone to, picked or changed last
	last: Option<usize>,
	/// whether picks went because the file or a side changed
	lost_picks: bool,
	is_busy: bool,
	zone: TimeZone,
}

/// every conflict of the file has a pick, and now they are to be written
impl EventEmitter<Solution> for ConflictView {}

/// what a headline says about the lines below it
#[derive(Debug, PartialEq, Eq)]
struct Headline {
	words: Option<String>,
	detail: Option<String>,
}

impl ConflictView {
	const LACKS_LINES: &'static str = "Doesn't have these lines";
	const STRIP: Pixels = px(3.);
	/// beyond what is in sight the list measures so much more
	const OVERDRAW: Pixels = px(200.);
	/// how tall the row is that says how much is picked
	pub const FOOT: Pixels = px(44.);

	pub fn new(file: Conflicted, sides: impl Into<Vec<Side>>) -> Self {
		let sides = sides.into();
		let alike = file.conflicts.iter().map(|conflict| {
			let lines = |side: Half| {
				let lines = file.disk[conflict.side(side)].split(|byte| *byte == b'\n');
				lines.map(|line| line.strip_suffix(b"\r").unwrap_or(line))
			};
			(1..sides.len()).all(|side| lines(Half::Here).eq(lines(Half::at(side))))
		});
		let picks = vec![None; file.conflicts.len()];
		let rows = Row::of(&file, &picks);
		let lines = file.disk.iter().filter(|byte| **byte == b'\n');
		let digits = lines.count().max(100).ilog10() + 1;
		let list = ListState::new(rows.len(), ListAlignment::Top, Self::OVERDRAW);
		Self::guess_heights(&list);
		Self {
			alike: alike.collect(),
			picks,
			credits: None,
			rows,
			numbers: px(10. + 7.5 * digits as f32),
			list,
			guessed: Rc::default(),
			last: None,
			lost_picks: false,
			is_busy: false,
			zone: TimeZone::system(),
			file,
			sides,
			originals: Vec::new(),
		}
	}

	/// the same with the names of what its sides were made from
	pub fn made_from(mut self, originals: Vec<Side>) -> Self {
		self.originals = originals;
		self
	}

	/// the tool that wrote the conflicts, where jj says itself what each of them was
	fn tool(&self) -> Tool {
		if self.file.step.is_some() { Tool::Git } else { Tool::Jj }
	}

	fn columns(&self) -> impl Iterator<Item = Half> + use<> {
		(0..self.sides.len()).map(Half::at)
	}

	/// the view that takes the place of this one, or nothing where the file is the same and git does the same with it
	/// it has to be an entity of its own, so that no click or answer meant for the old file gets to the new one
	/// a side alone can get another name, as when a fetch moves its branch, and that says nothing about the picks
	pub fn after(&mut self, file: Conflicted, sides: impl Into<Vec<Side>>, cx: &mut Context<Self>) -> Option<Self> {
		let sides = sides.into();
		let mut roles = self.sides.iter().zip(&sides);
		let is_same = self.file == file && roles.all(|(old, new)| old.role == new.role);
		if !is_same {
			return Some(Self {
				lost_picks: self.lost_picks || self.picks.iter().any(Option::is_some),
				is_busy: self.is_busy,
				..Self::new(file, sides)
			});
		}
		if self.sides != sides {
			self.sides = sides;
			// a headline can have more lines with another name
			self.list.remeasure();
			cx.notify();
		}
		None
	}

	pub fn set_credits(&mut self, credits: Credits, cx: &mut Context<Self>) {
		self.credits = Some(credits);
		// a headline can have more lines from now on
		self.list.remeasure();
		cx.notify();
	}

	/// no file is resolved while another change runs
	pub fn set_busy(&mut self, is_busy: bool, cx: &mut Context<Self>) {
		if self.is_busy != is_busy {
			self.is_busy = is_busy;
			cx.notify();
		}
	}

	/// takes the rows out of sight for lines, without which the list would count them as nothing and neither the
	/// scrollbar nor the wheel would get to them
	fn guess_heights(list: &ListState) {
		drop(list.clone().with_uniform_item_height(px(DiffRow::HEIGHT)));
	}

	/// puts other picks in the place of the ones there are, while what is in sight stays where it is
	fn set_picks(&mut self, picks: Vec<Option<Pick>>, cx: &mut Context<Self>) {
		let rows = Row::of(&self.file, &picks);
		let blocks = |rows: &[Row]| {
			let blocks = rows.chunk_by(|one, other| one.conflict() == other.conflict());
			let blocks = blocks.map(|block| (block[0].conflict(), block.len()));
			blocks.collect::<Vec<_>>()
		};
		let mut start = 0;
		// no pick adds a block or takes one away
		for ((conflict, old), (_, new)) in blocks(&self.rows).into_iter().zip(blocks(&rows)) {
			if conflict.is_some_and(|conflict| self.picks[conflict] != picks[conflict]) {
				self.list.splice(start..start + old, new);
			}
			start += new;
		}
		(self.rows, self.picks, self.lost_picks) = (rows, picks, false);
		Self::guess_heights(&self.list);
		cx.notify();
	}

	fn pick(&mut self, conflict: usize, pick: Option<Pick>, cx: &mut Context<Self>) {
		let mut picks = self.picks.clone();
		picks[conflict] = pick;
		self.last = Some(conflict);
		self.set_picks(picks, cx);
	}

	fn pick_all(&mut self, pick: Pick, cx: &mut Context<Self>) {
		self.set_picks(vec![Some(pick); self.picks.len()], cx);
	}

	/// the picks, once there is one for every conflict
	fn picked(&self) -> Option<Vec<Pick>> {
		self.picks.iter().copied().collect()
	}

	pub fn has_picks(&self) -> bool {
		self.picks.iter().any(Option::is_some)
	}

	/// what the picks make of the file, once there is one for every conflict
	pub fn solution(&self) -> Option<Solution> {
		Some(Solution::Lines(self.file.clone(), self.picked()?))
	}

	fn resolve(&mut self, cx: &mut Context<Self>) {
		if let Some(solution) = self.solution().filter(|_| !self.is_busy) {
			cx.emit(solution);
		}
	}

	fn go_to_next(&mut self, cx: &mut Context<Self>) {
		let place = self.list.viewport_bounds();
		// scrolled away from the last one, i mean what is below the place where i am now
		let last = self.last.filter(|last| {
			let row = self.rows.iter().position(|row| row.conflict() == Some(*last));
			let seen = row.and_then(|row| self.list.bounds_for_item(row));
			seen.is_some_and(|seen| seen.bottom() > place.top() && seen.top() < place.bottom())
		});
		let from = self.list.logical_scroll_top().item_ix;
		let Some(bar) = Row::next(&self.rows, last, from) else {
			return;
		};
		let above = self.rows[..bar].iter().rev().take(Row::ABOVE);
		let above = above.take_while(|row| row.conflict().is_none()).count();
		self.last = self.rows[bar].conflict();
		self.list.scroll_to(ListOffset { item_ix: bar - above, offset_in_item: px(0.) });
		cx.notify();
	}

	fn has_lines(&self, conflict: usize, column: Half) -> bool {
		!self.file.conflicts[conflict].side(column).is_empty()
	}

	/// the side, whose role also names the branch that holds a picked commit once that is known
	fn role(&self, column: Half) -> SharedString {
		let side = &self.sides[column.place()];
		let holder = self.credits.as_ref();
		let holder = holder.and_then(|credits| credits.holder.as_ref());
		match (&side.source, holder) {
			(Source::Change, Some(holder)) => format!("{} from {}", side.role, holder.to_string_lossy()).into(),
			_ => side.role.clone(),
		}
	}

	fn headline(&self, conflict: usize, column: Half) -> Headline {
		let side = &self.sides[column.place()];
		let lacks_lines = !self.has_lines(conflict, column);
		let lacks_lines = lacks_lines.then(|| String::from(Self::LACKS_LINES));
		let Source::Branch { since, replayed } = &side.source else {
			return Headline { words: lacks_lines, detail: side.detail.as_ref().map(|detail| detail.to_string()) };
		};
		let credit = self.credits.as_ref();
		let credit = credit.and_then(|credits| credits.places.get(conflict)?[column.place()].as_ref());
		let (words, detail) = match credit {
			_ if lacks_lines.is_some() => (lacks_lines, None),
			None => (None, None),
			Some(Credit::Commit { commit, is_replayed }) => {
				let day = When::day(commit.author.when, &self.zone);
				let from = replayed.as_ref().filter(|_| *is_replayed);
				let parts = [String::from(Commit::short(&commit.hash)), commit.author.name.to_string_lossy().into_owned(), day];
				let parts = parts.into_iter().filter(|part| !part.is_empty());
				let parts = parts.chain(from.map(|branch| format!("from {branch}")));
				let detail = parts.collect::<Vec<_>>().join(Side::BETWEEN);
				(Some(commit.summary.to_string_lossy().into_owned()), Some(detail))
			}
			Some(Credit::Unchanged) => (Some(format!("Not changed since {since}")), None),
			Some(Credit::Deleted) => (Some(format!("Lines deleted since {since}")), None),
			Some(Credit::Uncommitted) => (Some(String::from("Not committed yet")), None),
		};
		Headline { words, detail }
	}

	/// a line for drawing only
	fn text(&self, line: Line) -> SharedString {
		let bytes = &self.file.disk[line.start..line.end];
		let bytes = bytes.strip_suffix(b"\n").unwrap_or(bytes);
		// with a letter more, which is four bytes at most, so that none is cut apart in what is drawn
		let text = DiffRow::text(&bytes[..bytes.len().min(DiffRow::DRAWN + 4)]);
		match DiffRow::in_sight(&text) {
			whole if whole == text => whole,
			start => format!("{start}\u{2026}").into(),
		}
	}

	/// a line with its number, which wraps so that all of what gets written can be seen
	fn line(&self, line: Line, cx: &App) -> Div {
		let number = div()
			.flex_none()
			.w(self.numbers)
			.text_right()
			.text_color(Side::gray(cx))
			.child(SharedString::from(line.number.to_string()));
		// two lines beside each other often have the same number, but no two begin at the same byte
		let text = Text::new(("line", line.start).into(), self.text(line));
		let text = div().flex_1().min_w_0().child(text);
		div().flex().w_full().min_h(px(DiffRow::HEIGHT)).gap_3().pr_3().child(number).child(text)
	}

	/// one half of a row of an open conflict, with the strip in the color of its side
	fn half(column: Half, cx: &App) -> Div {
		div().flex_1().min_w_0().border_l(Self::STRIP).border_color(column.strong(cx))
	}

	fn button(id: impl Into<SharedString>, conflict: usize, label: &'static str) -> Button {
		let id = id.into();
		Button::new((id.clone(), conflict))
			.label(label)
			.small()
			.flex_none()
			.debug_selector(move || format!("{id} {conflict}"))
	}

	fn bar(&self, conflict: usize, cx: &Context<Self>) -> Div {
		let theme = cx.theme();
		let count = self.picks.len();
		let alike = match self.alike[conflict] {
			true => ", only the line endings differ",
			false => "",
		};
		let more = match &self.sides[..] {
			// jj has no such pick either
			_ if self.tool() == Tool::Jj => (self.sides.len() > 2)
				.then(|| Side::small("changes", "Each side shows what it changed", cx).flex_none().into_any_element()),
			[here, there, ..] => {
				let (here, there) = (&here.in_words, &there.in_words);
				let hint = format!("Keeps the lines of both, first the ones of {here} and then the ones of {there}");
				let both = Self::button("both", conflict, "Use Both").hinted(hint);
				let both = both.on_click(cx.listener(move |this, _, _, cx| this.pick(conflict, Some(Pick::Both), cx)));
				Some(both.into_any_element())
			}
			_ => None,
		};
		h_flex()
			.h(px(36.))
			.px_3()
			.gap_2()
			.border_y_1()
			.border_color(theme.border)
			.bg(theme.muted)
			.child(
				div()
					.flex_1()
					.truncate()
					.font_weight(FontWeight::SEMIBOLD)
					.child(Text::new("conflict".into(), format!("Conflict {} of {count}{alike}", conflict + 1).into())),
			)
			.children(more)
	}

	fn headlines(&self, conflict: usize, cx: &Context<Self>) -> Div {
		div().flex().children(Half::ALL.map(|column| self.headline_row(conflict, column, cx)))
	}

	/// where the lines of a side come from, with the button that takes them
	fn headline_row(&self, conflict: usize, column: Half, cx: &Context<Self>) -> Div {
		let side = &self.sides[column.place()];
		let Headline { words, detail } = self.headline(conflict, column);
		let is_branch = matches!(side.source, Source::Branch { .. });
		let role = (!is_branch).then(|| Side::small("role", self.role(column), cx));
		// a commit says it in its column, where a branch has its words here
		let words = words.filter(|_| is_branch);
		let button = Self::button(column.id(), conflict, "Use This").on_click(cx.listener(move |this, _, _, cx| {
			this.pick(conflict, Some(column.pick()), cx);
		}));
		let words = v_flex()
			.id(("side", column.place()))
			.flex_1()
			.min_w(Side::NAME)
			.children(role)
			.child(Side::title(&side.name, column, cx))
			.children(words.map(|words| {
				let words = Text::new("words".into(), FileRow::one_line(&words));
				div().truncate().text_sm().child(words)
			}))
			.children(detail.map(|detail| Side::small("detail", detail, cx)));
		Self::half(column, cx).bg(column.ground(cx)).child(
			h_flex()
				.size_full()
				.flex_wrap()
				.content_start()
				.items_start()
				.gap_2()
				.pl_2()
				.pr_3()
				.py_2()
				.border_b_1()
				.border_color(column.edge(cx))
				.child(words)
				.child(button),
		)
	}

	/// what stands above the lines that the sides were made from
	fn before(&self, conflict: usize, original: usize, cx: &App) -> Div {
		let open = &self.file.conflicts[conflict];
		let is_only = (0..open.originals.len()).all(|other| Row::before(open, &self.file.disk, other) == original);
		// with more than one of them, a side says by its place which one it changed
		let used = (0..self.sides.len()).filter(|side| {
			let made_from = side.saturating_sub(1);
			!is_only && Row::before(open, &self.file.disk, made_from) == original
		});
		let used = used.map(|side| format!("side {}", side + 1)).collect::<Vec<_>>();
		let role = match used.is_empty() {
			true => String::from("Before"),
			false => format!("Before {}", used.join(" and ")),
		};
		let name = self.originals.get(original).map(|side| {
			let words = iter::once(side.name.clone()).chain(side.detail.clone()).collect::<Vec<_>>();
			Side::small("name", FileRow::one_line(&words.join(Side::BETWEEN)), cx).flex_1()
		});
		let lacks_lines = open.originals[original].is_empty();
		h_flex()
			.h(px(32.))
			.pl(Self::STRIP + px(8.))
			.pr_3()
			.gap_2()
			.child(div().flex_none().font_weight(FontWeight::MEDIUM).child(Text::new("before".into(), role.into())))
			.children(name)
			.children(lacks_lines.then(|| Side::small("lacks-lines", Self::LACKS_LINES, cx).flex_none()))
	}

	/// the side that every conflict of the file is picked from, however that came about
	fn whole(&self) -> Option<Half> {
		self.columns().find(|half| self.picks.iter().all(|pick| *pick == Some(half.pick())))
	}

	/// one side for the whole file, apart from the conflicts below, which each have a choice of their own
	fn whole_bar(&self, cx: &Context<Self>) -> Div {
		let theme = cx.theme();
		let count = self.picks.len();
		let conflicts = match count {
			1 => String::from("the conflict"),
			count => format!("all {count} conflicts"),
		};
		let whole = self.whole();
		let hint = whole.is_none().then(|| {
			let hint = format!("Use one side for {conflicts}");
			Side::small("whole-hint", hint, cx).flex_1()
		});
		let heading = h_flex()
			.px_3()
			.gap_2()
			.child(
				div().flex_none().font_weight(FontWeight::SEMIBOLD).child(Text::new("whole-file".into(), "Whole File".into())),
			)
			.children(hint);
		let choice = match whole {
			Some(column) => {
				let change = Self::button("change all", 0, "Change")
					.on_click(cx.listener(|this, _, _, cx| this.set_picks(vec![None; this.picks.len()], cx)));
				let words = format!("used for {conflicts}");
				let words = self.side(column).beside(column, words, cx);
				Side::chosen(Some(column), words, change, cx)
			}
			None => h_flex().px_3().gap_3().children(self.columns().map(|column| self.use_all(column, cx))),
		};
		v_flex()
			.flex_none()
			.debug_selector(|| String::from("whole file"))
			.pt_2()
			.pb_2()
			.gap_1()
			.border_b_2()
			.border_color(theme.border)
			.bg(Side::band(cx))
			.child(heading)
			// as tall with a choice as without one, so that the lines below stay where they are
			.child(choice.h(px(48.)))
	}

	/// what a side is, and the button that takes it for every conflict
	fn use_all(&self, column: Half, cx: &Context<Self>) -> Div {
		let side = self.side(column);
		let words = match self.picks.len() {
			1 => "Use",
			_ => "Use All From",
		};
		let (name, tool) = (&side.in_words, self.tool());
		// the first line of the description tells more than letters do, as long as it tells the sides apart
		let is_told = tool == Tool::Jj && side.detail.is_some() && side.name != "(no description set)";
		let is_alone = self.columns().filter(|other| self.side(*other).name == side.name).count() == 1;
		let told = if is_told && is_alone { side.name.clone() } else { side.in_words.clone() };
		let hint = format!("Uses {name} in every conflict of this file. Lines that {tool} merged on its own stay.");
		let dot = div().flex_none().size_2().rounded_full().bg(column.strong(cx));
		let name = div().min_w_0().overflow_hidden().text_ellipsis_middle().child(FileRow::one_line(&told));
		let button = Button::new(("all", column.place()))
			.accessibility_label(format!("{words} {}", FileRow::one_line(&side.in_words)))
			.child(dot)
			.child(div().flex_none().child(words))
			.child(name)
			.small()
			.max_w_full()
			.debug_selector(move || format!("all {}", column.place()))
			.hinted(hint)
			.on_click(cx.listener(move |this, _, _, cx| this.pick_all(column.pick(), cx)));
		let what = iter::once(side.role).chain(side.detail);
		let what = what.collect::<Vec<_>>().join(Side::BETWEEN);
		v_flex()
			.flex_1()
			.min_w_0()
			.items_start()
			.gap_1()
			.child(Side::small(("what", column.place()), what, cx).max_w_full())
			.child(button)
	}

	/// a side with the role that names the branch of a picked commit as well
	fn side(&self, column: Half) -> Side {
		Side { role: self.role(column), ..self.sides[column.place()].clone() }
	}

	/// what stands above the lines of a pick
	fn picked_row(&self, conflict: usize, pick: Pick, cx: &Context<Self>) -> Div {
		let columns = Half::of(pick);
		let first = columns[0];
		let name = |column: Half| {
			let name = Side::title(&self.sides[column.place()].name, column, cx);
			name.flex_shrink_1()
		};
		let words = match pick {
			Pick::Both => h_flex()
				.gap_2()
				.child(name(Half::Here))
				.child(Side::small("then", "then", cx).flex_none())
				.child(name(Half::There)),
			Pick::Here | Pick::There | Pick::More(_) => {
				let Headline { words, detail } = self.headline(conflict, first);
				let rest = words.into_iter().chain(detail).collect::<Vec<_>>();
				let rest = FileRow::one_line(&rest.join(Side::BETWEEN));
				self.side(first).beside(first, rest, cx)
			}
		};
		let change = Self::button("change", conflict, "Change")
			.on_click(cx.listener(move |this, _, _, cx| this.pick(conflict, None, cx)));
		Side::chosen(Some(first), words, change, cx)
	}

	fn row(&self, index: usize, cx: &Context<Self>) -> AnyElement {
		let Some(row) = self.rows.get(index) else {
			return div().into_any_element();
		};
		let theme = cx.theme();
		// some room between lines and what is above and below them
		let above = index.checked_sub(1).and_then(|above| self.rows.get(above));
		let is_first = !row.goes_on(above);
		let is_last = !row.goes_on(self.rows.get(index + 1));
		let spaced = |line: Div| line.when(is_first, |line| line.pt_1p5()).when(is_last, |line| line.pb_1p5());
		let drawn = match *row {
			Row::Line(line) => spaced(self.line(line, cx).pl(Self::STRIP).text_color(theme.muted_foreground)),
			Row::Fold(count) => spaced(
				div()
					.pl(Self::STRIP + self.numbers + px(12.))
					.text_color(theme.muted_foreground)
					.child(Text::new("fold".into(), format!("\u{22ef} {count} lines without a conflict").into())),
			),
			Row::Bar(conflict) => self.bar(conflict, cx),
			Row::Headlines(conflict) => self.headlines(conflict, cx),
			Row::Pair { conflict, lines } => {
				let halves = Half::ALL.map(|column| {
					let is_change = self.sides[column.place()].source == Source::Change;
					let lacks_lines = is_change && !self.has_lines(conflict, column);
					let lacks_lines = (is_first && lacks_lines)
						.then(|| Side::small("lacks-lines", Self::LACKS_LINES, cx).font_family(theme.font_family.clone()).pl_2());
					let line = lines[column.place()];
					let line = line.map(|line| self.line(line, cx));
					spaced(Self::half(column, cx).children(line).children(lacks_lines))
				});
				div().flex().when(is_last, |pair| pair.border_b_1().border_color(theme.border)).children(halves)
			}
			Row::Before { conflict, original } => self.before(conflict, original, cx),
			Row::BeforeLine { line, .. } => spaced(self.line(line, cx).pl(Self::STRIP).text_color(theme.muted_foreground)),
			Row::Headline { conflict, column } => self.headline_row(conflict, column, cx).w_full(),
			Row::Changed { column, kind, line, .. } => {
				let sign = match kind {
					LineKind::Context => "",
					LineKind::Added => "+",
					LineKind::Removed => "-",
				};
				let sign = div().flex_none().w(px(18.)).pl_2().child(sign);
				let line = div().flex().child(sign).child(self.line(line, cx).flex_1().min_w_0());
				spaced(Self::half(column, cx).child(line.bg(DiffRow::ground(kind, theme))))
			}
			Row::Picked { conflict, pick } => self.picked_row(conflict, pick, cx),
			Row::PickedLine { column, line, .. } => {
				spaced(self.line(line, cx).border_l(Self::STRIP).border_color(column.strong(cx)).bg(column.pale(cx)))
			}
		};
		let drawn = match row.has_lines() {
			true => drawn.font_family(theme.mono_font_family.clone()).text_size(px(12.)).line_height(px(DiffRow::HEIGHT)),
			false => drawn,
		};
		drawn.id(("row", index)).w_full().into_any_element()
	}

	fn count(&self) -> String {
		let count = self.picks.len();
		let picked = self.picks.iter().flatten().count();
		let count = format!("{picked} of {count} picked. Nothing is written until you resolve the file.");
		match self.lost_picks {
			true => format!("The file changed, so pick again. {count}"),
			false => count,
		}
	}

	fn foot(&self, cx: &Context<Self>) -> Div {
		let theme = cx.theme();
		let is_picked = self.picked().is_some();
		let next = (self.picks.len() > 1 && !is_picked).then(|| {
			Button::new("next")
				.label("Next Conflict")
				.small()
				.flex_none()
				.debug_selector(|| String::from("next"))
				.on_click(cx.listener(|this, _, _, cx| this.go_to_next(cx)))
		});
		let resolve = Button::new("resolve")
			.label("Resolve File")
			.primary()
			.small()
			.flex_none()
			.off(!is_picked || self.is_busy)
			.debug_selector(|| String::from("resolve"))
			.on_click(cx.listener(|this, _, _, cx| this.resolve(cx)));
		h_flex()
			.flex_none()
			.debug_selector(|| String::from("picker foot"))
			.h(Self::FOOT)
			.px_3()
			.gap_2()
			.border_t_1()
			.border_color(theme.border)
			.bg(Side::band(cx))
			.child(Side::small("picked", self.count(), cx).flex_1())
			.children(next)
			.child(resolve)
	}
}

impl Render for ConflictView {
	fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
		let theme = cx.theme();
		let count = Changeset::counted(self.picks.len(), "conflict", "conflicts");
		let rows = cx.processor(|this: &mut Self, index, _, cx| this.row(index, cx));
		let rows = list(self.list.clone(), rows).size_full().pb(px(Gooey::ROOM));
		// the list forgets every height when it gets another width, and only guesses once before that
		let (list, guessed) = (self.list.clone(), Rc::clone(&self.guessed));
		let guess = canvas(
			move |_, _, _| {
				let width = list.viewport_bounds().size.width;
				if guessed.replace(width) != width {
					Self::guess_heights(&list);
				}
			},
			|_, _, _, _| {},
		);
		let rows = div()
			.relative()
			.flex_1()
			.min_h_0()
			.child(ScrollBounce::new("bounce", &self.list, rows))
			.child(guess.absolute().size_0())
			.vertical_scrollbar(&self.list);
		v_flex()
			.size_full()
			.bg(theme.background)
			.child(Side::heading(&self.file.path, Some(count), cx))
			.child(self.whole_bar(cx))
			.child(rows)
			.child(self.foot(cx))
	}
}

/// what is to become of a whole file
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UseWhole {
	/// the file of one side, or none where that side has none
	Side(Half),
	/// the file as it is on disk, with everything that is in it
	OnDisk,
}

/// a file in conflict without lines to choose from, where one click takes the file of a side as it is
pub struct WholeView {
	path: PathBuf,
	/// what became of the file on each side that has none
	missing: Vec<Option<String>>,
	reason: NoLines,
	sides: Vec<Side>,
	/// whether it is in a change of jj, which has nothing to do with the disk
	is_in_change: bool,
	/// whether the file on disk still has marks of a conflict, and nothing where there is no file to keep
	has_marks: Option<bool>,
	/// the file of each side, where it is an image
	pictures: Vec<Option<Arc<RenderImage>>>,
	is_busy: bool,
}

impl EventEmitter<UseWhole> for WholeView {}

impl WholeView {
	pub fn new(path: PathBuf, conflict: Conflict, reason: NoLines, sides: [Side; 2], has_marks: Option<bool>) -> Self {
		let missing = Half::ALL.map(|column| Self::gone(conflict, column, &sides[column.place()].in_words));
		let (missing, sides) = (missing.to_vec(), sides.to_vec());
		Self { path, missing, reason, sides, is_in_change: false, has_marks, pictures: Vec::new(), is_busy: false }
	}

	/// one in a change of jj, by which of its sides have the file
	pub fn in_change(path: PathBuf, has: &[bool], reason: NoLines, sides: Vec<Side>) -> Self {
		let missing = has.iter().zip(&sides).map(|(has, side)| (!has).then(|| format!("Deleted in {}", side.in_words)));
		let missing = missing.collect();
		let pictures = Vec::new();
		Self { path, missing, reason, sides, is_in_change: true, has_marks: None, pictures, is_busy: false }
	}

	pub fn set_pictures(&mut self, pictures: impl Into<Vec<Option<Arc<RenderImage>>>>, cx: &mut Context<Self>) {
		self.pictures = pictures.into();
		cx.notify();
	}

	/// no file is resolved while another change runs
	pub fn set_busy(&mut self, is_busy: bool, cx: &mut Context<Self>) {
		if self.is_busy != is_busy {
			self.is_busy = is_busy;
			cx.notify();
		}
	}

	/// whether it still says why there are no lines, and names the sides as they are called now
	pub fn is_about(&self, reason: NoLines, sides: &[Side]) -> bool {
		self.reason == reason && self.sides == *sides
	}

	/// what became of the file on a side that has none
	fn gone(conflict: Conflict, column: Half, name: &str) -> Option<String> {
		match (conflict, column) {
			(Conflict::DeletedByUs, Half::Here) | (Conflict::DeletedByThem, Half::There) => {
				Some(format!("Deleted in {name}"))
			}
			(Conflict::BothDeleted, _) => Some(format!("Deleted or renamed in {name}")),
			(Conflict::AddedByUs, Half::There) | (Conflict::AddedByThem, Half::Here) => Some(format!("Not in {name}")),
			_ => None,
		}
	}

	fn missing(&self, column: Half) -> Option<String> {
		self.missing.get(column.place())?.clone()
	}

	fn columns(&self) -> impl Iterator<Item = Half> + use<> {
		(0..self.sides.len()).map(Half::at)
	}

	/// why there are no lines
	fn reason(&self) -> String {
		let name = self.path.file_name().unwrap_or(self.path.as_os_str());
		let name = format!("\u{201c}{}\u{201d}", FileRow::one_line(&name.to_string_lossy()));
		match self.reason {
			NoLines::OneSided if self.sides.len() > 2 => format!("{name} isn't on every side."),
			NoLines::OneSided => format!("{name} isn't on both sides."),
			NoLines::NotText => format!("{name} isn't text."),
			NoLines::TooLarge => format!("{name} is too large to choose line by line."),
			NoLines::NotAsWritten if self.is_in_change => {
				format!("Gooey can't tell which lines in {name} belong to the conflicts.")
			}
			NoLines::NotAsWritten if self.has_marks.is_none() => {
				format!("{name} is gone from the disk. Use This brings it back.")
			}
			NoLines::NotAsWritten => format!(
				"Gooey can't tell which lines in {name} belong to the conflicts. It may have been edited or resolved already, so check the file first. Use This replaces everything in it, your edits too, and Undo brings them back."
			),
		}
	}

	fn picture(&self, column: Half, cx: &App) -> Div {
		let picture = self.pictures.get(column.place()).and_then(Option::as_ref);
		let missing = || {
			let missing = self.missing(column);
			missing.unwrap_or_else(|| String::from("This image can't be shown"))
		};
		let caption = picture.map_or_else(missing, |picture| {
			let size = picture.size(0);
			format!("{} \u{d7} {} pixels", size.width.0, size.height.0)
		});
		div()
			.flex_1()
			.min_w_0()
			.p_4()
			.text_center()
			.children(picture.map(|picture| ImageSide::picture(column.id(), picture, cx)))
			.child(Side::small(("caption", column.place()), caption, cx).pt_2())
	}
}

impl Render for WholeView {
	fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
		let theme = cx.theme();
		let cards = self.columns().map(|column| {
			let missing = self.missing(column);
			let label = match missing {
				Some(_) => "Delete File",
				None => "Use This",
			};
			let button = ConflictView::button("whole", column.place(), label)
				.off(self.is_busy)
				.on_click(cx.listener(move |_, _, _, cx| cx.emit(UseWhole::Side(column))));
			self.sides[column.place()].card(column, missing, button, cx)
		});
		let keep = self.has_marks.map(|has_marks| {
			let marks = has_marks.then_some("The file still has conflict marks.");
			let button = Button::new("keep")
				.label("Keep the File as It Is")
				.small()
				.flex_none()
				.off(self.is_busy)
				.debug_selector(|| String::from("keep"))
				.on_click(cx.listener(|_, _, _, cx| cx.emit(UseWhole::OnDisk)));
			h_flex()
				.flex_none()
				.justify_end()
				.px_3()
				.py_2()
				.gap_2()
				.border_b_1()
				.border_color(theme.border)
				.bg(Side::band(cx))
				.children(marks.map(|marks| {
					let marks = Side::small("marks", marks, cx).flex_1();
					marks.debug_selector(|| String::from("marks"))
				}))
				.child(button)
		});
		let has_pictures = self.pictures.iter().any(Option::is_some);
		// a picture says by itself that it isn't text, but not that a click replaces what i edited
		let is_said = !has_pictures || self.reason == NoLines::NotAsWritten;
		let reason = is_said.then(|| {
			div()
				.p_3()
				.text_color(theme.muted_foreground)
				.debug_selector(|| String::from("reason"))
				.child(Text::new("why".into(), self.reason().into()))
		});
		let pictures =
			has_pictures.then(|| div().flex().gap_3().px_3().children(self.columns().map(|column| self.picture(column, cx))));
		v_flex()
			.size_full()
			.bg(theme.background)
			.child(Side::heading(&self.path, None, cx))
			.child(Side::cards(cards.collect(), cx))
			.children(keep)
			.child(div().id("whole").flex_1().min_h_0().overflow_y_scroll().children(reason).children(pictures))
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{ConflictView, Headline, Line, Row, Side, Source, WholeView},
		crate::{
			git::{Conflicted, Credit, Credits, Half, NoLines, Pick, Solution},
			sandbox::{Random, Sandbox},
			ui::{Gooey, image_heading::ImageHeading, message_images::MessageImages},
			vcs::{BlamedCommit, Conflict, LineKind, Person},
		},
		gpui::{
			App, AppContext, Context, Entity, IntoElement, ListOffset, Modifiers, MouseDownEvent, MouseUpEvent,
			ParentElement, PlatformInput, Render, ScrollDelta, ScrollEvent, SharedString, Styled, SvgRenderer,
			TestAppContext, VisualTestContext, Window, div, point, px, size,
		},
		gpui_component::{ActiveTheme, Theme, ThemeMode},
		std::{
			cell::RefCell,
			ffi::OsString,
			fs,
			path::{Path, PathBuf},
			rc::Rc,
			sync::Arc,
		},
	};

	impl Sandbox {
		/// the file of a merge that stopped, from what it was before and what both sides made of it
		pub fn in_conflict(&self, [base, here, there]: [&[u8]; 3]) -> Conflicted {
			let folder = self.committed("conflict", &[("file", base)]);
			let commit = |content: &[u8]| {
				fs::write(folder.join("file"), content).expect("written");
				self.git(&folder, &["commit", "--quiet", "--all", "--message=commit"]);
			};
			self.git(&folder, &["checkout", "--quiet", "-b", "topic"]);
			commit(there);
			self.git(&folder, &["checkout", "--quiet", "main"]);
			commit(here);
			self.stops(&folder, &["merge", "topic"]);
			let shown = smol::block_on(self.open(&folder).conflicted(Path::new("file")));
			fs::remove_dir_all(&folder).expect("removed");
			shown.expect("readable").expect("lines")
		}

		/// a file with so many conflicts at most, because git makes one of two that are close to each other, with more
		/// or fewer lines between them and on each side
		fn random_conflict(&self, random: &mut Random, count: usize) -> Conflicted {
			let mut versions = [const { Vec::new() }; 3];
			for conflict in 0..count {
				let between = 1 + random.next() % 12;
				for line in 0..between {
					for version in &mut versions {
						version.extend(format!("between {conflict} {line}\n").bytes());
					}
				}
				versions[0].extend(format!("old {conflict}\n").bytes());
				let mut lines = [random.next() % 5, random.next() % 5];
				lines[0] += u64::from(lines == [0, 0]);
				for (side, lines) in lines.into_iter().enumerate() {
					for line in 0..lines {
						versions[side + 1].extend(format!("side {side} {conflict} {line}").bytes());
						versions[side + 1].extend([b"\n".as_slice(), b"\r\n", b" \xff\t\n"][line as usize % 3]);
					}
				}
			}
			let last = ["the end\n", "the end", "a\nb\nc\nd\ne\nf"][random.next() as usize % 3];
			for version in &mut versions {
				version.extend(last.bytes());
			}
			self.in_conflict([&versions[0], &versions[1], &versions[2]])
		}
	}

	impl Side {
		pub fn branch(role: &'static str, name: &'static str, since: &'static str) -> Self {
			Self {
				role: role.into(),
				name: name.into(),
				detail: None,
				in_words: name.into(),
				source: Source::Branch { since: since.into(), replayed: None },
			}
		}

		pub fn change(role: &'static str, name: &'static str, detail: &'static str, words: &'static str) -> Self {
			Self {
				role: role.into(),
				name: name.into(),
				detail: Some(detail.into()),
				in_words: words.into(),
				source: Source::Change,
			}
		}

		pub fn merge() -> [Self; 2] {
			[
				Self::branch("Merging into", "topic", "it split from origin/fixes/explicit-shell-syntax"),
				Self::branch("Merging", "origin/fixes/explicit-shell-syntax", "it split from topic"),
			]
		}
	}

	impl Row {
		/// the pick that a number stands for, where some stand for none
		fn picks(random: &mut Random, count: usize) -> Vec<Option<Pick>> {
			let picks = [None, Some(Pick::Here), Some(Pick::There), Some(Pick::Both)];
			let picks = (0..count).map(|_| picks[random.next() as usize % picks.len()]);
			picks.collect()
		}
	}

	#[test]
	fn of_test_rows_without_an_open_conflict_are_the_file_that_is_written() {
		let sandbox = Sandbox::new();
		let mut random = Random(1);
		for round in 0..12 {
			let file = sandbox.random_conflict(&mut random, 1 + round % 6);
			let count = file.conflicts.len();
			for _ in 0..8 {
				let picks = Row::picks(&mut random, count);
				let picks = picks.into_iter().map(|pick| pick.unwrap_or(Pick::Both));
				let picks = picks.collect::<Vec<_>>();
				let written = file.with(&picks).expect("a pick for each");
				let mut written = written.split_inclusive(|byte| *byte == b'\n');
				let rows = Row::of(&file, &picks.iter().copied().map(Some).collect::<Vec<_>>());
				for row in rows {
					match row {
						Row::Line(line) | Row::PickedLine { line, .. } => {
							let shown = line.bytes(&file);
							let written = written.next().expect("as many lines");
							// the line feed that git added to the end of a file is on disk and in no version
							let ends = shown.strip_suffix(b"\n") == Some(written);
							assert!(shown == written || ends, "{shown:?} {written:?}");
						}
						Row::Fold(count) => {
							assert_eq!(written.by_ref().take(count).count(), count);
						}
						Row::Picked { .. } => {}
						row => panic!("{row:?} with every pick made"),
					}
				}
				assert_eq!(written.next(), None);
			}
		}
	}

	#[test]
	fn compared_test_kept_lines_with_the_removed_or_the_added_ones_are_the_old_or_the_new_part() {
		let sandbox = Sandbox::new();
		let mut random = Random(5);
		let mut file = sandbox.random_conflict(&mut random, 1);
		for _ in 0..200 {
			file.disk.clear();
			let mut part = |lines: u64| {
				let start = file.disk.len();
				for _ in 0..lines {
					file.disk.extend([b"a\n", b"b\n", b"c\n"][random.next() as usize % 3]);
				}
				start..file.disk.len()
			};
			let (old, new) = (part(7), part(5));
			let (old, new) = (Line::all(&file.disk, old, 1), Line::all(&file.disk, new, 1));
			let compared = Line::compared(&file, &old, &new);
			let without = |gone: LineKind| {
				let left = compared.iter().filter(|(kind, _)| *kind != gone);
				left.flat_map(|(_, line)| line.bytes(&file).to_vec()).collect::<Vec<_>>()
			};
			let bytes = |lines: &[Line]| lines.iter().flat_map(|line| line.bytes(&file).to_vec()).collect::<Vec<_>>();
			assert_eq!((without(LineKind::Added), without(LineKind::Removed)), (bytes(&old), bytes(&new)));
		}
	}

	#[test]
	fn of_test_pick_changes_only_its_conflict() {
		let sandbox = Sandbox::new();
		let mut random = Random(2);
		let file = sandbox.random_conflict(&mut random, 9);
		let count = file.conflicts.len();
		let others = |rows: Vec<Row>, conflict: usize| {
			let rows = rows.into_iter();
			let rows = rows.filter(|row| row.conflict() != Some(conflict));
			rows.collect::<Vec<_>>()
		};
		for _ in 0..50 {
			let mut picks = Row::picks(&mut random, count);
			let conflict = random.next() as usize % count;
			let before = others(Row::of(&file, &picks), conflict);
			picks[conflict] = Row::picks(&mut random, 1)[0];
			assert_eq!(others(Row::of(&file, &picks), conflict), before);
		}
	}

	#[test]
	fn of_test_numbers_per_side_never_move() {
		let sandbox = Sandbox::new();
		let mut random = Random(3);
		let file = sandbox.random_conflict(&mut random, 9);
		let count = file.conflicts.len();
		let versions = [Pick::Here, Pick::There].map(|pick| file.with(&vec![pick; count]).expect("a pick for each"));
		let check = |column: Half, line: Line| {
			let mut lines = versions[column.place()].split(|byte| *byte == b'\n');
			let shown = line.bytes(&file);
			assert_eq!(lines.nth(line.number - 1), Some(shown.strip_suffix(b"\n").unwrap_or(shown)), "{column:?} {line:?}");
		};
		for _ in 0..30 {
			for row in Row::of(&file, &Row::picks(&mut random, count)) {
				match row {
					Row::Line(line) => check(Half::Here, line),
					Row::PickedLine { column, line, .. } => check(column, line),
					Row::Pair { lines, .. } => {
						for (column, line) in Half::ALL.into_iter().zip(lines) {
							line.into_iter().for_each(|line| check(column, line));
						}
					}
					_ => {}
				}
			}
		}
	}

	#[test]
	fn of_test_open_conflict_shows_every_line_of_both_sides() {
		let sandbox = Sandbox::new();
		let mut random = Random(7);
		for _ in 0..8 {
			let file = sandbox.random_conflict(&mut random, 6);
			let rows = Row::of(&file, &vec![None; file.conflicts.len()]);
			for (number, conflict) in file.conflicts.iter().enumerate() {
				let mut shown = [const { Vec::<&u8>::new() }; 2];
				for row in &rows {
					if let Row::Pair { conflict, lines } = row
						&& *conflict == number
					{
						for (shown, line) in shown.iter_mut().zip(lines) {
							shown.extend(line.iter().flat_map(|line| line.bytes(&file)));
						}
					}
				}
				let written = [&conflict.here, &conflict.there];
				let written = written.map(|side| file.disk[side.clone()].iter().collect::<Vec<_>>());
				assert_eq!(shown, written, "{number}");
			}
		}
	}

	#[test]
	fn between_test_lines_near_a_conflict_show_and_no_row_takes_the_room_of_the_one_line_it_hides() {
		let text = b"x\n".repeat(20);
		let words = |count: usize, below, above| {
			let lines = Line::all(&text, 0..count * 2, 1);
			let rows = Row::between(&lines, below, above).into_iter();
			let rows = rows.map(|row| match row {
				Row::Line(line) => line.number.to_string(),
				Row::Fold(count) => format!("+{count}"),
				row => panic!("{row:?}"),
			});
			rows.collect::<Vec<_>>().join(" ")
		};
		assert_eq!(words(9, true, true), "1 2 3 +3 7 8 9");
		assert_eq!(words(8, true, true), "1 2 3 +2 6 7 8");
		assert_eq!(words(7, true, true), "1 2 3 4 5 6 7");
		assert_eq!(words(9, false, true), "+6 7 8 9");
		assert_eq!(words(9, true, false), "1 2 3 +6");
		assert_eq!(words(0, true, true), "");
	}

	#[test]
	fn next_test_goes_down_from_where_i_am_and_then_to_the_open_one_above() {
		let picked = |conflict| Row::Picked { conflict, pick: Pick::Here };
		let rows = [Row::Bar(0), Row::Fold(2), picked(1), Row::Bar(2), Row::Fold(9), Row::Bar(3)];
		assert_eq!(Row::next(&rows, None, 0), Some(0));
		assert_eq!(Row::next(&rows, None, 1), Some(3));
		assert_eq!(Row::next(&rows, Some(0), 0), Some(3));
		assert_eq!(Row::next(&rows, Some(1), 0), Some(3));
		assert_eq!(Row::next(&rows, Some(2), 0), Some(5));
		assert_eq!(Row::next(&rows, Some(3), 0), Some(0));
		assert_eq!(Row::next(&rows, None, 6), Some(0));
		assert_eq!(Row::next(&[picked(0)], None, 0), None);
	}

	/// a pane around the view, which puts another one in its place as the working copy does
	struct Pane(Entity<ConflictView>);

	impl Pane {
		fn refresh(&mut self, file: Conflicted, sides: [Side; 2], cx: &mut Context<Self>) {
			let after = |view: &mut ConflictView, cx: &mut Context<_>| view.after(file, sides, cx);
			if let Some(view) = self.0.update(cx, after) {
				self.0 = cx.new(|_| view);
				cx.notify();
			}
		}
	}

	impl Render for Pane {
		fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
			div().size_full().child(self.0.clone())
		}
	}

	/// a view in a window of its own, and what the first one has asked for
	struct Shown<'app> {
		pane: Entity<Pane>,
		asked: Rc<RefCell<Vec<Solution>>>,
		cx: &'app mut VisualTestContext,
	}

	impl<'app> Shown<'app> {
		fn new(file: Conflicted, app: &'app mut TestAppContext) -> Self {
			app.update(gpui_component::init);
			let (pane, cx) = app.add_window_view(|_, cx| Pane(cx.new(|_| ConflictView::new(file, Side::merge()))));
			cx.simulate_resize(size(px(900.), px(600.)));
			let asked = Rc::new(RefCell::new(Vec::new()));
			let heard = Rc::clone(&asked);
			cx.update(|_, cx| {
				let view = pane.read(cx).0.clone();
				cx.subscribe(&view, move |_, event: &Solution, _| {
					heard.borrow_mut().push(event.clone());
				})
				.detach();
			});
			cx.run_until_parked();
			Self { pane, asked, cx }
		}

		fn click(&mut self, button: &'static str) {
			let place = self.cx.debug_bounds(button);
			let place = place.unwrap_or_else(|| panic!("no button {button}"));
			self.cx.simulate_click(place.center(), Modifiers::default());
			self.cx.run_until_parked();
		}

		fn read<Value>(&mut self, read: impl FnOnce(&ConflictView) -> Value) -> Value {
			self.cx.update(|_, cx| read(self.pane.read(cx).0.read(cx)))
		}

		fn update(&mut self, change: impl FnOnce(&mut ConflictView, &mut Context<ConflictView>)) {
			self.cx.update(|_, cx| {
				let view = self.pane.read(cx).0.clone();
				view.update(cx, change);
			});
			self.cx.run_until_parked();
		}

		/// looks for all these words in what a screen reader is given
		fn says(&mut self, words: &[&str]) {
			let tree = self.cx.update(|window, cx| {
				window.draw(cx).clear(cx);
				window.debug_a11y_tree_json()
			});
			let tree = tree.expect("a tree");
			for words in words {
				let given = ["value", "label"].map(|kind| format!("\"{kind}\": \"{words}\""));
				assert!(given.iter().any(|given| tree.contains(given)), "{words}: {tree}");
			}
		}

		fn refresh(&mut self, file: &Conflicted, sides: [Side; 2]) {
			let refresh = |pane: &mut Pane, cx: &mut Context<Pane>| {
				pane.refresh(file.clone(), sides, cx);
			};
			self.cx.update(|_, cx| self.pane.update(cx, refresh));
			self.cx.run_until_parked();
		}
	}

	#[test]
	fn foot_test_button_is_off_until_every_conflict_is_picked() {
		let sandbox = Sandbox::new();
		let file = sandbox.in_conflict([b"a\nk\nl\nm\nn\nb\n", b"a1\nk\nl\nm\nn\nb1\n", b"a2\nk\nl\nm\nn\nb2\n"]);
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(file.clone(), &mut app);
		shown.click("resolve");
		shown.click("right 0");
		shown.click("resolve");
		assert!(shown.asked.borrow().is_empty());
		assert!(shown.read(ConflictView::count).starts_with("1 of 2 picked."));
		shown.click("both 1");
		assert!(shown.cx.debug_bounds("next").is_none());
		// a change that runs would be in the way
		shown.update(|view, cx| view.set_busy(true, cx));
		shown.click("resolve");
		assert!(shown.asked.borrow().is_empty());
		shown.update(|view, cx| view.set_busy(false, cx));
		shown.click("resolve");
		let asked = shown.asked.borrow_mut().pop().expect("asked for");
		let Solution::Lines(asked, picks) = asked else {
			panic!("no picks: {asked:?}");
		};
		assert_eq!((asked, picks), (file, vec![Pick::There, Pick::Both]));
		// taken back, it is open again
		shown.click("change 0");
		shown.click("resolve");
		assert!(shown.asked.borrow().is_empty());
		shown.click("all 0");
		assert_eq!(shown.read(ConflictView::picked), Some(vec![Pick::Here; 2]));
	}

	#[test]
	fn whole_test_choice_shows_exactly_while_every_conflict_has_the_same_side() {
		let sandbox = Sandbox::new();
		let file = sandbox.random_conflict(&mut Random(8), 3);
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(file, &mut app);
		let picks = [None, Some(Pick::Here), Some(Pick::There), Some(Pick::Both)];
		// every way to pick three conflicts, however it came about
		for number in 0..64 {
			let picked = [number % 4, number / 4 % 4, number / 16].map(|pick| picks[pick]);
			shown.update(|view, cx| view.set_picks(picked.to_vec(), cx));
			let taken = match picked {
				[Some(Pick::Here), Some(Pick::Here), Some(Pick::Here)] => Some(Half::Here),
				[Some(Pick::There), Some(Pick::There), Some(Pick::There)] => Some(Half::There),
				_ => None,
			};
			assert_eq!(shown.read(ConflictView::whole), taken, "{picked:?}");
			let has_change = shown.cx.debug_bounds("change all 0").is_some();
			assert_eq!(has_change, taken.is_some(), "{picked:?}");
			for button in ["all 0", "all 1"] {
				let is_there = shown.cx.debug_bounds(button).is_some();
				assert_eq!(is_there, taken.is_none(), "{picked:?} {button}");
			}
		}
	}

	#[test]
	fn whole_bar_test_change_opens_every_conflict_and_one_other_pick_brings_both_buttons_back() {
		let sandbox = Sandbox::new();
		let file = sandbox.random_conflict(&mut Random(8), 3);
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(file, &mut app);
		shown.cx.simulate_accessibility_activation();
		shown.says(&["Whole File", "Use one side for all 3 conflicts"]);
		let bar = |shown: &mut Shown| shown.cx.debug_bounds("whole file").expect("a bar");
		let open = bar(&mut shown);
		shown.click("all 1");
		assert_eq!(shown.read(ConflictView::picked), Some(vec![Pick::There; 3]));
		shown.says(&["Whole File", "used for all 3 conflicts"]);
		// or the lines would jump under the mouse
		assert_eq!(bar(&mut shown), open);
		shown.click("change all 0");
		assert_eq!(shown.read(|view| view.picks.clone()), [None; 3]);
		assert_eq!(bar(&mut shown), open);
		shown.click("all 0");
		shown.click("change 0");
		assert!(shown.cx.debug_bounds("all 0").is_some());
		// what was picked in the others stays
		let picks = [None, Some(Pick::Here), Some(Pick::Here)];
		assert_eq!(shown.read(|view| view.picks.clone()), picks);
		shown.click("left 0");
		assert!(shown.cx.debug_bounds("change all 0").is_some());
	}

	#[test]
	fn whole_bar_test_long_names_stay_beside_each_other_in_a_narrow_pane_and_one_conflict_has_no_count() {
		let sandbox = Sandbox::new();
		let file = sandbox.in_conflict([b"a\nold\nb\n", b"a\nhere\nb\n", b"a\nthere\nb\n"]);
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(file.clone(), &mut app);
		let long = "feature/a-very-long-name-of-a-branch-that-nobody-would-ever-type-again-by-hand";
		let sides = [Side::branch("Merging into", long, "it split"), Side::branch("Merging", long, "it split")];
		shown.refresh(&file, sides);
		for width in [900., 340.] {
			shown.cx.simulate_resize(size(px(width), px(600.)));
			shown.cx.run_until_parked();
			let place = |shown: &mut Shown, name| shown.cx.debug_bounds(name).expect(name);
			let [left, right] = ["all 0", "all 1"].map(|name| place(&mut shown, name));
			assert!(left.left() >= px(0.) && left.right() < right.left(), "{width}");
			assert!(right.right() <= px(width), "{width}: {right:?}");
			assert_eq!(left.top(), right.top(), "{width}");
			let bar = place(&mut shown, "whole file");
			assert!(left.bottom() < bar.bottom(), "{width}");
			assert!(bar.bottom() <= place(&mut shown, "both 0").top(), "{width}");
			shown.click("all 0");
			let change = place(&mut shown, "change all 0");
			assert!(change.right() <= px(width), "{width}: {change:?}");
			shown.click("change all 0");
		}
		shown.cx.simulate_accessibility_activation();
		shown.says(&["Merging into", "Use one side for the conflict", &format!("Use {long}")]);
		shown.click("all 0");
		shown.says(&["used for the conflict"]);
	}

	#[test]
	fn use_all_test_revert_names_the_state_that_it_brings_back_and_not_the_commit_it_takes_out() {
		let sandbox = Sandbox::new();
		let file = sandbox.random_conflict(&mut Random(8), 3);
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(file.clone(), &mut app);
		let sides = [
			Side::branch("Reverting on", "main", "257501bc"),
			Side::change(
				"Before the commit",
				"Fix the login of everybody who has two accounts with the same address",
				"257501bc \u{b7} Ada \u{b7} 2026-12-24",
				"the state before 257501bc",
			),
		];
		shown.refresh(&file, sides);
		for width in [900., 340.] {
			shown.cx.simulate_resize(size(px(width), px(600.)));
			shown.cx.run_until_parked();
			let buttons = ["all 0", "all 1"].map(|name| shown.cx.debug_bounds(name).expect(name));
			let [left, right] = buttons;
			assert!(left.right() < right.left(), "{width}: {buttons:?}");
			assert!(right.right() <= px(width), "{width}: {buttons:?}");
			assert_eq!(left.size.height, right.size.height, "{width}");
		}
		shown.cx.simulate_accessibility_activation();
		shown.says(&["Use All From main", "Use All From the state before 257501bc"]);
	}

	#[test]
	fn set_picks_test_list_knows_every_row_and_stays_where_it_is() {
		let sandbox = Sandbox::new();
		let mut random = Random(4);
		let file = sandbox.random_conflict(&mut random, 90);
		let count = file.conflicts.len();
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(file, &mut app);
		for _ in 0..20 {
			let top = random.next() as usize % shown.read(|view| view.rows.len() / 2);
			let before = shown.read(|view| {
				view.list.scroll_to(ListOffset { item_ix: top, offset_in_item: px(0.) });
				view.rows[top]
			});
			let picks = Row::picks(&mut random, count);
			shown.update(|view, cx| view.set_picks(picks, cx));
			shown.read(|view| {
				assert_eq!(view.list.item_count(), view.rows.len());
				let after = view.rows[view.list.logical_scroll_top().item_ix];
				// a conflict that got another pick shows from its first row
				assert!(
					after == before || after.conflict() == before.conflict() && after.conflict().is_some(),
					"{before:?} {after:?}"
				);
				// the scrollbar gets to the end, whose rows nobody has drawn yet
				let height = view.list.max_offset_for_scrollbar().y;
				assert!(height > px(view.rows.len() as f32 * 10.), "{height:?}");
			});
		}
	}

	#[test]
	fn guess_heights_test_wheel_and_scrollbar_reach_the_end_also_in_another_width() {
		let sandbox = Sandbox::new();
		let file = sandbox.random_conflict(&mut Random(6), 90);
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(file, &mut app);
		for width in [900., 640., 1200.] {
			shown.cx.simulate_resize(size(px(width), px(600.)));
			shown.cx.run_until_parked();
			let height = shown.read(|view| {
				view.list.scroll_to(ListOffset::default());
				(view.list.max_offset_for_scrollbar().y, view.rows.len())
			});
			assert!(height.0 > px(height.1 as f32 * 15.), "{width} {height:?}");
			shown.cx.run_until_parked();
			shown.cx.simulate_event(ScrollEvent {
				position: point(px(300.), px(300.)),
				delta: ScrollDelta::Pixels(point(px(0.), px(-1_000_000.))),
				..ScrollEvent::default()
			});
			shown.cx.run_until_parked();
			let last = shown.read(|view| view.rows.len() - 1);
			let place = shown.read(|view| view.list.bounds_for_item(last));
			assert!(place.is_some(), "{width}: the last row is out of reach");
		}
	}

	#[test]
	fn go_to_next_test_every_open_conflict_comes_into_sight_one_after_the_other() {
		let sandbox = Sandbox::new();
		let file = sandbox.random_conflict(&mut Random(5), 12);
		let count = file.conflicts.len();
		assert!(count > 5);
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(file, &mut app);
		let mut seen = Vec::new();
		for _ in 0..=count {
			shown.click("next");
			let conflict = shown.read(|view| view.last.expect("one that was gone to"));
			let button = format!("both {conflict}").leak();
			assert!(shown.cx.debug_bounds(button).is_some(), "{conflict} is out of sight");
			seen.push(conflict);
		}
		assert_eq!(seen, (0..count).chain([0]).collect::<Vec<_>>());
	}

	#[test]
	fn after_test_click_that_began_on_the_old_file_picks_nothing_in_the_new_one() {
		let sandbox = Sandbox::new();
		let two = sandbox.in_conflict([b"a\nk\nl\nm\nn\nb\n", b"a1\nk\nl\nm\nn\nb1\n", b"a2\nk\nl\nm\nn\nb2\n"]);
		// the first one is solved, so another one stands in its place
		let one = sandbox.in_conflict([b"a\nk\nl\nm\nn\nb\n", b"b1\nk\nl\nm\nn\nb\n", b"b2\nk\nl\nm\nn\nb\n"]);
		for (button, is_drawn) in [("left 0", true), ("left 0", false), ("left 1", false)] {
			let mut app = TestAppContext::single();
			let mut shown = Shown::new(two.clone(), &mut app);
			let place = shown.cx.debug_bounds(button).expect("a button").center();
			let down =
				PlatformInput::MouseDown(MouseDownEvent { position: place, click_count: 1, ..MouseDownEvent::default() });
			let up = PlatformInput::MouseUp(MouseUpEvent { position: place, click_count: 1, ..MouseUpEvent::default() });
			let pane = shown.pane.clone();
			let refresh = |cx: &mut App| {
				pane.update(cx, |pane, cx| pane.refresh(one.clone(), Side::merge(), cx));
			};
			if is_drawn {
				shown.cx.update(|window, cx| window.dispatch_event(down, cx));
				shown.cx.update(|_, cx| refresh(cx));
				shown.cx.run_until_parked();
				shown.cx.update(|window, cx| window.dispatch_event(up, cx));
			} else {
				// both come before the new file is on screen
				shown.cx.update(|window, cx| {
					refresh(cx);
					window.dispatch_event(down, cx);
					window.dispatch_event(up, cx);
				});
			}
			shown.cx.run_until_parked();
			let picks = shown.read(|view| view.picks.clone());
			assert_eq!(picks, [None], "{button} {is_drawn}");
		}
	}

	#[test]
	fn after_test_lost_picks_are_said_until_i_pick_again_however_often_the_file_is_saved() {
		let sandbox = Sandbox::new();
		let [one, two, three] = ["x", "y", "z"].map(|here| {
			let here = format!("a\n{here}\nb\n");
			sandbox.in_conflict([b"a\nold\nb\n", here.as_bytes(), b"a\nthere\nb\n"])
		});
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(one.clone(), &mut app);
		let words = "Nothing is written until you resolve the file.";
		let lost = format!("The file changed, so pick again. 0 of 1 picked. {words}");
		shown.refresh(&two, Side::merge());
		assert_eq!(shown.read(ConflictView::count), format!("0 of 1 picked. {words}"));
		shown.click("left 0");
		shown.refresh(&two, Side::merge());
		assert_eq!(shown.read(ConflictView::picked), Some(vec![Pick::Here]));
		shown.update(|view, cx| view.set_busy(true, cx));
		for file in [&one, &three, &three] {
			shown.refresh(file, Side::merge());
			assert_eq!(shown.read(ConflictView::count), lost);
			assert_eq!(shown.read(ConflictView::picked), None);
			assert!(shown.read(|view| view.is_busy));
		}
		shown.click("left 0");
		assert_eq!(shown.read(ConflictView::count), format!("1 of 1 picked. {words}"));
	}

	#[test]
	fn after_test_same_file_with_other_sides_keeps_neither_picks_nor_who_wrote_the_lines() {
		let sandbox = Sandbox::new();
		let file = sandbox.in_conflict([b"a\nold\nb\n", b"a\nhere\nb\n", b"a\nthere\nb\n"]);
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(file.clone(), &mut app);
		shown.click("left 0");
		shown.update(|view, cx| {
			let credits = Credits { places: vec![[Some(Credit::Unchanged), None]], holder: Some(OsString::from("release")) };
			view.set_credits(credits, cx);
		});
		let main = Side::branch("Picking onto", "main", "it split from topic");
		let commit = Side::change("Commit", "Other", "6dddb023", "commit 6dddb023");
		shown.refresh(&file, [main, commit]);
		assert_eq!(shown.read(ConflictView::picked), None);
		assert_eq!(shown.read(|view| view.role(Half::There)), "Commit");
		assert_eq!(shown.read(|view| view.headline(0, Half::Here).words), None);
	}

	#[test]
	fn after_test_side_that_only_gets_another_name_shows_it_and_the_picks_stay() {
		let sandbox = Sandbox::new();
		let file = sandbox.in_conflict([b"a\nold\nb\n", b"a\nhere\nb\n", b"a\nthere\nb\n"]);
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(file.clone(), &mut app);
		shown.click("left 0");
		let [here, mut there] = Side::merge();
		there.name = "Merge the topic".into();
		shown.refresh(&file, [here, there.clone()]);
		assert_eq!(shown.read(ConflictView::picked), Some(vec![Pick::Here]));
		assert_eq!(shown.read(|view| view.sides[1].clone()), there);
	}

	#[test]
	fn headline_test_waiting_or_failed_blame_shows_the_name_alone() {
		let sandbox = Sandbox::new();
		let file = sandbox.in_conflict([b"a\nold\nb\n", b"a\nhere\nb\n", b"a\nb\n"]);
		let mut view = ConflictView::new(file, Side::merge());
		let nothing = || Headline { words: None, detail: None };
		let lacks = Headline { words: Some(String::from("Doesn't have these lines")), detail: None };
		assert_eq!(view.headline(0, Half::Here), nothing());
		// this needs no answer of git
		assert_eq!(view.headline(0, Half::There), lacks);
		for places in [Vec::new(), vec![[None, None]]] {
			view.credits = Some(Credits { places, holder: None });
			assert_eq!(view.headline(0, Half::Here), nothing());
		}
		view.credits = Some(Credits { places: vec![[Some(Credit::Unchanged), None]], holder: None });
		let words = view.headline(0, Half::Here).words;
		assert_eq!(words.as_deref(), Some("Not changed since it split from origin/fixes/explicit-shell-syntax"));
	}

	#[test]
	fn headline_test_commit_of_an_earlier_step_names_its_branch() {
		let sandbox = Sandbox::new();
		let file = sandbox.in_conflict([b"old\n", b"here\n", b"there\n"]);
		let mut main = Side::branch("Rebasing onto", "main", "it split from topic");
		main.source = Source::Branch { since: "it split from topic".into(), replayed: Some("topic".into()) };
		let commit = Side::change("Commit", "Add --env", "6dddb023", "commit 6dddb023");
		let mut view = ConflictView::new(file, [main, commit]);
		view.zone = jiff::tz::TimeZone::UTC;
		let mut detail = |is_replayed: bool| {
			let commit = BlamedCommit {
				hash: "0123456789".repeat(4),
				summary: OsString::from("Words"),
				author: Person { name: OsString::from("Me"), when: Some(0), ..Person::default() },
				..BlamedCommit::default()
			};
			let credit = Credit::Commit { commit: Box::new(commit), is_replayed };
			let holder = Some(OsString::from("release-2.0"));
			view.credits = Some(Credits { places: vec![[Some(credit), None]], holder });
			view.headline(0, Half::Here).detail
		};
		assert_eq!(detail(false).as_deref(), Some("01234567 \u{b7} Me \u{b7} 1/1/1970"));
		assert_eq!(detail(true).as_deref(), Some("01234567 \u{b7} Me \u{b7} 1/1/1970 \u{b7} from topic"));
		// the branch that holds a commit belongs to the commit alone
		assert_eq!(view.role(Half::Here), "Rebasing onto");
		assert_eq!(view.role(Half::There), "Commit from release-2.0");
	}

	#[test]
	fn text_test_line_as_long_as_a_file_is_cut_between_letters_and_bytes_that_are_no_text_show() {
		let line = |content: &[u8]| {
			let disk = [content, b"\r\n"].concat();
			let line = Line { number: 1, start: 0, end: disk.len() };
			(disk, line)
		};
		let sandbox = Sandbox::new();
		let file = sandbox.in_conflict([b"old\n", b"here\n", b"there\n"]);
		let mut view = ConflictView::new(file, Side::merge());
		let mut text = |content: &[u8]| -> SharedString {
			let (disk, line) = line(content);
			view.file.disk = disk;
			view.text(line)
		};
		assert_eq!(text(b"\ta \xff"), "    a \u{fffd}");
		assert_eq!(text(b""), "");
		for letter in ["a", "\u{e9}", "\u{20ac}", "\u{1f980}"] {
			let long = format!("x{}", letter.repeat(20_000));
			let drawn = text(long.as_bytes());
			let drawn = drawn.strip_suffix('\u{2026}').expect("a sign that it goes on");
			assert!(long.starts_with(drawn) && drawn.len() > 9_990, "{letter}");
		}
		// no letter ends anywhere near
		assert!(text(&b"\x80".repeat(20_000)).ends_with('\u{2026}'));
	}

	#[test]
	fn render_test_screen_reader_gets_every_word_of_open_and_picked_conflicts() {
		let sandbox = Sandbox::new();
		let file = sandbox.in_conflict([b"a\nk\nl\nm\nn\nb\n", b"a1\nk\nl\nm\nn\nb1\n", b"a2\nk\nl\nm\nn\n"]);
		let main = Side::branch("Picking onto", "main", "it split from release");
		let commit = Side::change("Commit", "Fix the timer", "6dddb023", "commit 6dddb023");
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(file.clone(), &mut app);
		shown.refresh(&file, [main, commit]);
		shown.update(|view, cx| {
			let credits = Credits {
				places: vec![[Some(Credit::Unchanged), None], [None, None]],
				holder: Some(OsString::from("release")),
			};
			view.set_credits(credits, cx);
		});
		// two things under one name would end a debug build here, and one of them be missing in a release build
		shown.cx.simulate_accessibility_activation();
		shown.says(&[
			"file",
			"2 conflicts",
			"Picking onto",
			"main",
			"Commit from release",
			"Fix the timer",
			"6dddb023",
			"Conflict 1 of 2",
			"Not changed since it split from release",
			"Doesn't have these lines",
			"a1",
			"a2",
			"k",
			"0 of 2 picked. Nothing is written until you resolve the file.",
		]);
		shown.click("both 0");
		shown.click("right 1");
		shown.says(&["then", "a1", "a2", "Doesn't have these lines \u{b7} 6dddb023"]);
	}

	#[test]
	fn ground_test_every_word_can_be_read_in_both_looks_and_nothing_in_the_dark_is_gray() {
		let app = TestAppContext::single();
		app.update(|cx| {
			gpui_component::init(cx);
			Gooey::apply_theme(cx);
			for mode in [ThemeMode::Light, ThemeMode::Dark] {
				Theme::change(mode, None, cx);
				let theme = cx.theme();
				let (page, words) = (theme.background, theme.foreground);
				let quiet = theme.muted_foreground;
				let mut grounds = vec![
					("line", page, vec![quiet]),
					("bar", theme.muted, vec![words, Side::gray(cx)]),
					("band", page.blend(Side::band(cx)), vec![Side::gray(cx)]),
				];
				for column in Half::ALL {
					let (card, pale) = (column.ground(cx), page.blend(column.pale(cx)));
					let strong = column.strong(cx);
					grounds.push(("card", card, vec![words, Side::gray(cx), strong]));
					grounds.push(("picked line", pale, vec![words, Side::gray(cx)]));
				}
				for (name, ground, words) in grounds {
					for words in words {
						let apart = Gooey::contrast(words, ground);
						assert!(apart >= 4.5, "{mode:?}, {name}: {apart}");
					}
					let color = ground.to_rgb();
					let most = color.r.max(color.g).max(color.b);
					let tint = most - color.r.min(color.g).min(color.b);
					assert!(!mode.is_dark() || tint > 0.03, "{name}: {color:?}");
				}
			}
		});
	}

	#[test]
	fn small_test_gray_words_and_names_can_be_read_on_both_cards_in_both_looks() {
		let app = TestAppContext::single();
		app.update(|cx| {
			gpui_component::init(cx);
			Gooey::apply_theme(cx);
			for mode in [ThemeMode::Light, ThemeMode::Dark] {
				Theme::change(mode, None, cx);
				for column in Half::ALL {
					for words in [Side::gray(cx), column.strong(cx)] {
						let apart = Gooey::contrast(words, column.ground(cx));
						assert!(apart >= 4.5, "{mode:?} {column:?} {apart}");
					}
				}
			}
		});
	}

	#[test]
	fn render_test_pictures_hide_no_warning_that_edits_are_replaced() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("pictures", &[("file", b"a")]);
		let repository = sandbox.open(&folder).into();
		let picture = ImageHeading::made(&sandbox, "png", "300", "500");
		let renderer = SvgRenderer::new(Arc::new(()));
		let picture = smol::block_on(MessageImages::alone(&repository, picture, renderer));
		assert!(picture.is_some());
		for (reason, is_said) in [(NoLines::NotAsWritten, true), (NoLines::NotText, false)] {
			let mut app = TestAppContext::single();
			app.update(gpui_component::init);
			let (view, cx) = app.add_window_view(|_, _| {
				let path = PathBuf::from("logo.svg");
				WholeView::new(path, Conflict::BothModified, reason, Side::merge(), Some(true))
			});
			cx.simulate_resize(size(px(700.), px(500.)));
			// it would end this test if two things had one name
			cx.simulate_accessibility_activation();
			cx.run_until_parked();
			assert!(cx.debug_bounds("reason").is_some());
			let pictures = [picture.clone(), picture.clone()];
			cx.update(|_, cx| view.update(cx, |view, cx| view.set_pictures(pictures, cx)));
			cx.run_until_parked();
			let picture = cx.debug_bounds("image left").expect("a picture");
			let said = cx.debug_bounds("reason");
			assert_eq!(said.is_some(), is_said, "{reason:?}");
			assert!(said.is_none_or(|said| said.bottom() <= picture.top()));
		}
	}

	#[test]
	fn reason_test_file_that_is_gone_is_not_said_to_hold_edits() {
		let reason = |has_marks| {
			let path = PathBuf::from("a.rs");
			let (conflict, reason) = (Conflict::BothModified, NoLines::NotAsWritten);
			WholeView::new(path, conflict, reason, Side::merge(), has_marks).reason()
		};
		assert_eq!(reason(None), "\u{201c}a.rs\u{201d} is gone from the disk. Use This brings it back.");
		// a file with conflicts of an older merge has all of its marks, so nothing is said about how they look
		let unknown = concat!(
			"Gooey can't tell which lines in \u{201c}a.rs\u{201d} belong to the conflicts. ",
			"It may have been edited or resolved already, so check the file first. ",
			"Use This replaces everything in it, your edits too, and Undo brings them back.",
		);
		assert_eq!(reason(Some(true)), unknown);
		assert_eq!(reason(Some(false)), unknown);
	}

	#[test]
	fn missing_test_only_the_side_without_the_file_deletes_it() {
		let missing = |conflict| {
			let path = PathBuf::from("a.rs");
			let view = WholeView::new(path, conflict, NoLines::OneSided, Side::merge(), None);
			Half::ALL.map(|column| view.missing(column).unwrap_or_default())
		};
		let right = "origin/fixes/explicit-shell-syntax";
		assert_eq!(missing(Conflict::DeletedByUs), ["Deleted in topic", ""]);
		assert_eq!(missing(Conflict::DeletedByThem), ["", &format!("Deleted in {right}")]);
		assert_eq!(missing(Conflict::AddedByUs), ["", &format!("Not in {right}")]);
		assert_eq!(missing(Conflict::AddedByThem), ["Not in topic", ""]);
		assert_eq!(missing(Conflict::BothModified), ["", ""]);
	}
}
