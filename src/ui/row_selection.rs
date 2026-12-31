use {
	super::{diff_row::DiffRow, text_pane::TextPane},
	gpui::{
		AnyElement, App, Bounds, Context, Hitbox, HitboxBehavior, Pixels, Point, TextLayout, UniformListScrollHandle,
		Window, canvas, div, prelude::*, px, size,
	},
	gpui_base::{
		TextSelectionContentKey, TextSelectionCoverage, TextSelectionEndpoint, TextSelectionEvent, TextSelectionHandle,
		TextSelectionRegistration, TextSelectionRun,
	},
	gpui_component::ElementExt,
	std::ops::{Range, RangeInclusive},
};

/// a place in the words of a list of rows, whether that row is drawn or not
/// the row must have the same number for as long as something is selected, also when others come and go
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Spot {
	pub row: usize,
	pub byte: usize,
}

impl Spot {
	const FIRST: Self = Self { row: 0, byte: 0 };
	const LAST: Self = Self { row: usize::MAX, byte: usize::MAX };

	/// the place in the words of a row that is closest to a place in the window, by the length of the words
	pub fn closest(row: usize, drawn: &TextLayout, across: Pixels, length: usize) -> Option<Self> {
		let line = drawn.line_layouts();
		let line = &line.first()?.unwrapped_layout;
		let byte = line.closest_index_for_x(across - drawn.bounds().left());
		Some(Self {
			row,
			// a name can be cut where it is drawn, and at the end of that all of it is meant
			byte: match byte < line.len {
				true => byte,
				false => length,
			},
		})
	}
}

/// a row as it was drawn last
#[derive(Clone)]
pub(super) struct DrawnRow {
	pub index: usize,
	/// the part of it that is seen
	pub place: Bounds<Pixels>,
	pub words: TextLayout,
}

/// the selection of the window remembers a place by one number, of which the row takes the upper half
impl From<Spot> for TextSelectionContentKey {
	fn from(spot: Spot) -> Self {
		Self::new((spot.row as u64) << 32 | spot.byte as u64)
	}
}

impl From<TextSelectionContentKey> for Spot {
	fn from(key: TextSelectionContentKey) -> Self {
		Self { row: (key.value() >> 32) as usize, byte: key.value() as u32 as usize }
	}
}

/// what the selection of the window has of a list of rows, which stays the same when they are scrolled out of sight
pub(super) struct SelectedRows(Range<Spot>);

impl SelectedRows {
	/// lets the rows of a view be selected together with every other text, also those that are not drawn
	/// `spot` finds the place under the pointer, counted from the corner of the first row, and `copied` says what is
	/// selected as it is in the file
	pub fn handle<View: 'static>(
		spot: fn(&View, Point<Pixels>) -> Option<Spot>,
		copied: fn(&View, &App) -> Option<String>,
		cx: &mut Context<View>,
	) -> TextSelectionHandle {
		let selection = TextSelectionHandle::new("", cx);
		let view = cx.weak_entity();
		let (found, read) = (view.clone(), view.clone());
		let find = move |pointer: Point<Pixels>, cx: &App| {
			let spot = spot(found.upgrade()?.read(cx), pointer)?;
			Some(TextSelectionContentKey::from(spot))
		};
		selection.resolve_content_key_with(find, cx);
		let copy = move |cx: &mut App| {
			let copied = read.upgrade().and_then(|view| copied(view.read(cx), cx));
			copied.unwrap_or_default()
		};
		selection.copy_with(copy, cx);
		let changes = move |event: &TextSelectionEvent, cx: &mut App| {
			if matches!(event, TextSelectionEvent::SelectionChanged(_)) {
				view.update(cx, |_, cx| cx.notify()).ok();
			}
		};
		selection.subscribe(changes, cx).detach();
		selection
	}

	/// tells the selection of the window where the rows are that were just painted, among all rows, seen or not
	pub fn register(
		selection: &TextSelectionHandle,
		all: Bounds<Pixels>,
		drawn: &[DrawnRow],
		hitbox: Hitbox,
		window: &mut Window,
		cx: &mut App,
	) {
		// a drag can begin beside the words, too
		let places = drawn.iter().map(|row| row.place).collect();
		let runs = drawn.iter().map(|row| {
			TextSelectionRun::new(row.words.text(), row.words.clone(), row.place).with_document_order(row.index as u64)
		});
		let runs = runs.collect::<Vec<_>>();
		let registration = TextSelectionRegistration::new(hitbox, all)
			.with_text_bounds(places)
			.with_rendered_element(selection, window, cx)
			.in_paint_order();
		selection.register(registration, window, cx);
		selection.update_runs(&runs, cx);
	}

	pub fn of(selection: &TextSelectionHandle, cx: &App) -> Option<Self> {
		let snapshot = selection.snapshot(cx)?;
		let own = |end: TextSelectionEndpoint| {
			let is_here = end.entity_id() == Some(selection.entity_id());
			end.content_key().filter(|_| is_here).map(Spot::from)
		};
		let (anchor, cursor) = (own(snapshot.anchor()), own(snapshot.cursor()));
		Some(Self(match snapshot.coverage() {
			TextSelectionCoverage::Bounded => anchor?.min(cursor?)..anchor?.max(cursor?),
			TextSelectionCoverage::FromStart => Spot::FIRST..anchor.or(cursor)?,
			TextSelectionCoverage::ToEnd => anchor.or(cursor)?..Spot::LAST,
			TextSelectionCoverage::Full => Spot::FIRST..Spot::LAST,
		}))
	}

	/// the rows that it touches
	pub fn rows(&self) -> RangeInclusive<usize> {
		self.0.start.row..=self.0.end.row
	}

	/// the part of a row that is selected, by the length of its words
	pub fn within(&self, row: usize, length: usize) -> Range<usize> {
		let Range { start, end } = &self.0;
		let from = if row == start.row { start.byte } else { 0 };
		let to = if row == end.row { end.byte } else { length };
		match (start.row..=end.row).contains(&row) {
			true => from.min(length)..to.min(length),
			false => 0..0,
		}
	}
}

/// the rows of a list, each as tall as a line of a diff, as the selection of the window knows them
pub(super) struct SelectableRows {
	/// the part that the rows have in the selection of the window
	pub selection: TextSelectionHandle,
	/// where all rows are, seen or not
	place: Bounds<Pixels>,
	pub drawn: Vec<(usize, TextLayout)>,
}

impl SelectableRows {
	pub fn new<View: 'static>(
		spot: fn(&View, Point<Pixels>) -> Option<Spot>,
		copied: fn(&View, &App) -> Option<String>,
		cx: &mut Context<View>,
	) -> Self {
		Self { selection: SelectedRows::handle(spot, copied, cx), place: Bounds::default(), drawn: Vec::new() }
	}

	/// the place in the words that is closest to a place counted from the corner of the first row, where `length`
	/// says how long the words of a row are
	pub fn spot(&self, pointer: Point<Pixels>, length: impl Fn(usize) -> Option<usize>) -> Option<Spot> {
		let row = (pointer.y / px(DiffRow::HEIGHT)).max(0.) as usize;
		// a drag can be above or below what is seen
		let (row, words) = self.drawn.iter().min_by_key(|(drawn, _)| drawn.abs_diff(row))?;
		Spot::closest(*row, words, self.place.left() + pointer.x, length(*row)?)
	}

	/// the list with so many rows, whose words can be selected in it
	/// `own` finds these rows in the view, which says there what it has drawn
	pub fn pane<View: 'static>(
		&self,
		list: impl IntoElement,
		scroll: &UniformListScrollHandle,
		count: usize,
		own: fn(&mut View) -> Option<&mut Self>,
		cx: &Context<View>,
	) -> AnyElement {
		let (view, selection, scrolled) = (cx.entity(), self.selection.clone(), scroll.clone());
		// tells the selection of the window where the rows are, once they are drawn
		let rows = canvas(
			|pane, window, _| window.insert_hitbox(pane, HitboxBehavior::Normal),
			move |pane, hitbox, window, cx| {
				let mut place = pane;
				place.origin.y += scrolled.0.borrow().base_handle.offset().y;
				place.size.height = px(DiffRow::HEIGHT) * count as f32;
				let drawn = view.update(cx, |view, _| {
					let own = own(view)?;
					own.place = place;
					let drawn = own.drawn.iter().map(|(index, words)| {
						let mut row = Bounds::new(place.origin, size(pane.size.width, px(DiffRow::HEIGHT)));
						row.origin.y += px(DiffRow::HEIGHT) * *index as f32;
						DrawnRow { index: *index, place: row.intersect(&pane), words: words.clone() }
					});
					Some(drawn.collect::<Vec<_>>())
				});
				SelectedRows::register(&selection, place, &drawn.unwrap_or_default(), hitbox, window, cx);
			},
		);
		let list = div()
			// a name of its own for each file, because what is selected is remembered by it
			.id(("text", self.selection.entity_id()))
			.relative()
			.size_full()
			.child(list)
			.child(rows.absolute().inset_0());
		TextPane::new(scroll, list.contain_text_selection("text")).into_any_element()
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{SelectedRows, Spot},
		gpui_base::TextSelectionContentKey,
	};

	#[test]
	fn within_test_rows_between_the_ends_are_whole_and_nothing_goes_past_the_end_of_a_row() {
		let within = |start, end| {
			let spot = |(row, byte)| Spot { row, byte };
			let selected = SelectedRows(spot(start)..spot(end));
			[(0, 8), (1, 0), (2, 5), (3, 3)].map(|(row, length)| selected.within(row, length))
		};
		assert_eq!(within((0, 2), (0, 6)), [2..6, 0..0, 0..0, 0..0]);
		assert_eq!(within((0, 2), (3, 1)), [2..8, 0..0, 0..5, 0..1]);
		assert_eq!(within((1, 0), (2, 5)), [0..0, 0..0, 0..5, 0..0]);
		// rows can be shorter than they were when the place was taken
		assert_eq!(within((2, 99), (3, 99)), [0..0, 0..0, 5..5, 0..3]);
		let all = SelectedRows(Spot::FIRST..Spot::LAST);
		assert_eq!(all.within(7, 4), 0..4);
		assert!(all.rows().contains(&7));
	}

	#[test]
	fn from_test_a_place_far_down_and_far_to_the_right_comes_back_and_keeps_its_order() {
		let spots = [(0, 0), (0, 70_000), (1, 0), (99_999, 5), (5_000_000, 9_000_000)];
		let spots = spots.map(|(row, byte)| Spot { row, byte });
		let keys = spots.map(TextSelectionContentKey::from);
		assert!(keys.map(TextSelectionContentKey::value).is_sorted());
		assert_eq!(keys.map(Spot::from), spots);
	}
}
