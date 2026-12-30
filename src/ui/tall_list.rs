use {
	super::sticky::StickyHeading,
	gpui::{Bounds, Pixels, Point, Size, point, px, size},
	gpui_component::scroll::ScrollbarHandle,
	std::{cell::Cell, collections::HashMap, hash::Hash, ops::Range, rc::Rc},
};

/// how far a tall list is scrolled, in numbers that still tell one pixel from the next in millions of lines, which
/// the ones that gpui scrolls with don't
#[derive(Clone, Copy, Debug, Default)]
struct Scrolled {
	top: f64,
	content: f64,
	viewport: Bounds<Pixels>,
}

impl Scrolled {
	fn height(&self) -> f64 {
		f64::from(f32::from(self.viewport.size.height))
	}

	fn to(self, top: f64) -> Self {
		Self { top: top.min(self.content - self.height()).max(0.), ..self }
	}
}

/// the scrolled place as the list and its scrollbar share it
#[derive(Clone, Default)]
pub struct TallScroll(Rc<Cell<Scrolled>>);

impl TallScroll {
	fn to(&self, top: f64) {
		self.0.set(self.0.get().to(top));
	}
}

impl ScrollbarHandle for TallScroll {
	fn viewport_bounds(&self) -> Bounds<Pixels> {
		self.0.get().viewport
	}

	fn offset(&self) -> Point<Pixels> {
		point(px(0.), px(-self.0.get().top as f32))
	}

	fn set_offset(&self, offset: Point<Pixels>) {
		self.to(-f64::from(f32::from(offset.y)));
	}

	fn content_size(&self) -> Size<Pixels> {
		let scrolled = self.0.get();
		size(scrolled.viewport.size.width, px(scrolled.content as f32))
	}
}

/// rows of any height below each other, however tall they are together, of which only the ones in sight are asked for
pub struct TallList<Row> {
	rows: Vec<Row>,
	/// where each row begins, and last where the list ends
	tops: Vec<f64>,
	/// where the list stood last while it was held still at its top and new rows waited above
	held: f64,
	/// the empty room that it scrolls over below its last row
	room: f64,
	/// what a heading that stays at the upper edge takes away from what is in sight
	heading: f64,
	pub scroll: TallScroll,
}

impl<Row: Copy + Eq + Hash> TallList<Row> {
	pub fn new(room: f64, heading: f64) -> Self {
		Self { rows: Vec::new(), tops: vec![0.], held: 0., room, heading, scroll: TallScroll::default() }
	}

	/// puts other rows in the place of the ones there are, and what is in sight stays where it is, unless the list
	/// stands at its top, where new rows come into sight
	/// a list that is held stands still there as well, and once it is let go it is at its top again, unless it was
	/// scrolled in the meantime
	/// the first row in sight stays that is no heading, because new rows come in right below one
	pub fn replace(
		&mut self,
		rows: impl IntoIterator<Item = (Row, f64)>,
		is_heading: impl Fn(&Row) -> bool,
		is_held: bool,
	) {
		let scrolled = self.scroll.0.get();
		let visible = self.visible();
		let first = visible.clone().find(|row| !is_heading(&self.rows[*row]));
		let first = first.unwrap_or(visible.start);
		let mut end = 0.;
		let (rows, mut tops) = rows
			.into_iter()
			.map(|(row, height)| {
				let top = end;
				end += height;
				(row, top)
			})
			.unzip::<_, _, Vec<_>, Vec<_>>();
		tops.push(end);
		let is_at_top = scrolled.top <= 0. || scrolled.top == self.held;
		let mut top = 0.;
		if is_held || !is_at_top {
			top = scrolled.top;
			let same = self.rows.get(first);
			let same = rows.iter().position(|row| Some(row) == same);
			let kept = same.map(|new| (first, new)).or_else(|| {
				// a row that is gone hands its place to the last one above it that is still there
				let places = rows.iter().enumerate().map(|(place, row)| (row, place));
				let places = places.collect::<HashMap<_, _>>();
				let mut above = (0..first.min(self.rows.len())).rev();
				above.find_map(|old| Some((old, *places.get(&self.rows[old])?)))
			});
			if let Some((old, new)) = kept {
				top = tops[new];
				if old == first {
					top += scrolled.top - self.tops[old];
				} else if !is_heading(&rows[new]) {
					top -= self.heading;
				}
			}
		}
		(self.rows, self.tops) = (rows, tops);
		self.scroll.0.set(Scrolled { content: end + self.room, ..scrolled });
		self.scroll.to(top);
		self.held = if is_at_top { self.scroll.0.get().top } else { 0. };
	}

	pub fn rows(&self) -> &[Row] {
		&self.rows
	}

	/// says where the list is drawn, which can change how far it can be scrolled
	pub fn draw_in(&self, viewport: Bounds<Pixels>) {
		let scrolled = self.scroll.0.get();
		self.scroll.0.set(Scrolled { viewport, ..scrolled });
		self.scroll.to(scrolled.top);
	}

	/// the rows that are in sight, also the ones that are cut off
	pub fn visible(&self) -> Range<usize> {
		self.within(0.)
	}

	/// the rows that are in sight, and as much again above and below
	pub fn near(&self) -> Range<usize> {
		self.within(self.scroll.0.get().height())
	}

	fn within(&self, beyond: f64) -> Range<usize> {
		let scrolled = self.scroll.0.get();
		let bottom = scrolled.top + scrolled.height() + beyond;
		let start = self.tops.partition_point(|top| *top <= scrolled.top - beyond);
		let end = self.tops.partition_point(|top| *top < bottom);
		let end = end.min(self.rows.len());
		start.saturating_sub(1).min(end)..end
	}

	/// how far a row begins below the upper edge of what is in sight, which is less than nothing for one that begins
	/// above it
	pub fn offset(&self, row: usize) -> f64 {
		self.tops[row] - self.scroll.0.get().top
	}

	/// has a place inside of a row at the upper edge
	pub fn scroll_to(&self, row: usize, into: f64) {
		self.scroll.to(self.tops[row] + into);
	}

	pub fn scroll_by(&self, distance: f64) {
		self.scroll.to(self.scroll.0.get().top + distance);
	}

	/// the heading that stays at the upper edge while its own place is above it
	pub fn sticky(&self, is_heading: impl Fn(&Row) -> bool) -> Option<StickyHeading> {
		let top = |row| px(self.offset(row) as f32);
		let height = px(self.heading as f32);
		StickyHeading::find(&self.rows, self.visible(), is_heading, top, height)
	}

	/// goes up or down by what is in sight, but for a little that stays, so that the eye finds its place again
	pub fn turn_page(&self, forward: bool) {
		let page = (self.scroll.0.get().height() - self.heading - 40.).max(20.);
		self.scroll_by(if forward { page } else { -page });
	}

	/// scrolls as little as it takes to have a whole row in sight below the heading at the upper edge
	pub fn reveal(&self, row: usize) {
		let scrolled = self.scroll.0.get();
		let (top, bottom) = (self.tops[row] - self.heading, self.tops[row + 1]);
		self.scroll.to(scrolled.top.max(bottom - scrolled.height()).min(top));
	}
}

#[cfg(test)]
mod tests {
	use {
		super::TallList,
		gpui::{Bounds, point, px, size},
		gpui_component::scroll::ScrollbarHandle,
	};

	impl TallList<u32> {
		/// rows of ten points each in a window of a hundred
		fn of(rows: impl IntoIterator<Item = u32>) -> Self {
			let mut list = Self::new(0., 0.);
			list.draw_in(Bounds::new(point(px(0.), px(0.)), size(px(300.), px(100.))));
			list.put(rows);
			list
		}

		fn put(&mut self, rows: impl IntoIterator<Item = u32>) {
			self.put_held(rows, false);
		}

		fn put_held(&mut self, rows: impl IntoIterator<Item = u32>, is_held: bool) {
			let rows = rows.into_iter().map(|row| (row, 10.));
			self.replace(rows, |row| *row >= 1000, is_held);
		}

		/// the row at the upper edge and how much of it is cut off
		fn first(&self) -> (u32, f64) {
			let first = self.visible().start;
			(self.rows[first], -self.offset(first))
		}
	}

	#[test]
	fn visible_test_every_row_that_shows_a_pixel_and_no_other() {
		let list = TallList::of(0..1000);
		assert_eq!(list.visible(), 0..10);
		list.scroll_by(5.);
		assert_eq!(list.visible(), 0..11);
		list.scroll_by(5.);
		assert_eq!(list.visible(), 1..11);
		// neither end can be scrolled past
		list.scroll_by(1e12);
		assert_eq!(list.visible(), 990..1000);
		list.scroll_by(-1e12);
		assert_eq!(list.visible(), 0..10);
		assert_eq!(TallList::of(0..0).visible(), 0..0);
		let short = TallList::of(0..3);
		short.scroll_by(50.);
		assert_eq!((short.visible(), short.first()), (0..3, (0, 0.)));
	}

	#[test]
	fn scroll_by_test_one_pixel_is_one_pixel_after_twenty_million_lines() {
		let mut list = TallList::of([]);
		list.replace([(1, 20_000_000. * 18.), (2, 18.), (3, 500.)], |_| false, false);
		list.reveal(1);
		let before = list.offset(1);
		assert_eq!(before, 82.);
		for _ in 0..7 {
			list.scroll_by(1.);
		}
		assert_eq!(list.offset(1), before - 7.);
	}

	#[test]
	fn replace_test_what_is_in_sight_stays_there_while_commands_come_in_above() {
		let mut list = TallList::of(10..200);
		list.scroll_by(503.);
		assert_eq!(list.first(), (60, 3.));
		list.put(0..200);
		assert_eq!(list.first(), (60, 3.));
		// rows below it come and go without a trace
		list.put(0..90);
		assert_eq!(list.first(), (60, 3.));
	}

	#[test]
	fn replace_test_what_is_below_a_heading_stays_while_new_rows_come_in_between() {
		let mut list = TallList::of([1000].into_iter().chain(5..100));
		list.scroll_by(4.);
		assert_eq!((list.first(), list.offset(1)), ((1000, 4.), 6.));
		list.put([1000].into_iter().chain(4..100));
		assert_eq!((list.rows()[2], list.offset(2)), (5, 6.));
	}

	#[test]
	fn replace_test_list_at_its_top_shows_what_is_new() {
		let mut list = TallList::of(10..200);
		list.put(0..200);
		assert_eq!(list.first(), (0, 0.));
	}

	#[test]
	fn replace_test_held_list_stands_still_at_its_top_and_is_there_again_once_let_go() {
		let from = |first: u32| [1000].into_iter().chain(first..200);
		let mut list = TallList::of(from(10));
		for first in [9, 5] {
			list.put_held(from(first), true);
			let place = list.rows().iter().position(|row| *row == 10);
			assert_eq!(list.offset(place.expect("the row")), 10., "{first}");
		}
		list.put(from(5));
		assert_eq!(list.first(), (1000, 0.));
		// scrolled to the top while it is held it shows what waited, and is held there again
		list.put_held(from(3), true);
		list.scroll_by(-1e12);
		assert_eq!(list.first(), (1000, 0.));
		list.put_held(from(2), true);
		assert_eq!(list.offset(2), 10.);
		// whoever scrolled away from there is not taken back to the top
		list.scroll_by(500.);
		let before = list.first();
		list.put_held(from(1), true);
		list.put(from(0));
		assert_eq!(list.first(), before);
	}

	#[test]
	fn replace_test_row_that_is_gone_leaves_the_one_above_it_at_the_edge() {
		let mut list = TallList::of(0..200);
		list.scroll_by(805.);
		// as when a command is closed whose output is in sight
		list.put((0..=40).chain(100..200));
		assert_eq!(list.first(), (40, 0.));
		// a list with nothing of the old one ends inside of the new one
		list.put(500..505);
		assert_eq!(list.first(), (500, 0.));
	}

	#[test]
	fn replace_test_row_above_one_that_is_gone_is_not_left_under_the_heading() {
		let mut list = TallList::new(0., 15.);
		list.draw_in(Bounds::new(point(px(0.), px(0.)), size(px(300.), px(100.))));
		list.put(0..200);
		list.scroll_by(805.);
		list.put((0..=40).chain(100..200));
		assert_eq!(list.offset(40), 15.);
		// a heading needs no room above it, as it is what stands there
		list.put((0..=30).chain([1000]).chain(150..200));
		list.scroll_by(200.);
		list.put((0..=30).chain([1000]).chain(180..200));
		assert_eq!(list.first(), (1000, 0.));
	}

	#[test]
	fn reveal_test_scrolls_as_little_as_it_takes() {
		let list = TallList::of(0..100);
		list.reveal(5);
		assert_eq!(list.first(), (0, 0.));
		list.reveal(20);
		assert_eq!(list.visible(), 11..21);
		list.reveal(15);
		assert_eq!(list.visible(), 11..21);
		list.reveal(3);
		assert_eq!(list.visible(), 3..13);
	}

	#[test]
	fn reveal_test_row_is_not_left_under_the_heading_that_stays_at_the_edge() {
		let mut list = TallList::new(0., 15.);
		list.draw_in(Bounds::new(point(px(0.), px(0.)), size(px(300.), px(100.))));
		list.put(0..100);
		list.scroll_by(300.);
		list.reveal(31);
		assert_eq!(list.first(), (29, 5.));
		list.reveal(32);
		assert_eq!(list.first(), (29, 5.));
		list.reveal(1);
		assert_eq!(list.first(), (0, 0.));
		// the last row of a page is still in sight below the heading on the next one
		list.turn_page(true);
		assert_eq!(list.first(), (4, 5.));
	}

	#[test]
	fn scroll_to_test_place_inside_of_a_row_stands_at_the_edge() {
		let list = TallList::of(0..100);
		list.scroll_to(70, 4.);
		assert_eq!(list.first(), (70, 4.));
		list.scroll_to(99, 0.);
		assert_eq!(list.first(), (90, 0.));
	}

	#[test]
	fn set_offset_test_scrollbar_reaches_both_ends() {
		let list = TallList::of(0..100);
		let scroll = list.scroll.clone();
		let room = scroll.content_size().height - scroll.viewport_bounds().size.height;
		scroll.set_offset(point(px(0.), -room));
		assert_eq!(list.visible(), 90..100);
		assert_eq!(scroll.offset(), point(px(0.), -room));
		scroll.set_offset(point(px(0.), px(0.)));
		assert_eq!(list.visible(), 0..10);
	}
}
