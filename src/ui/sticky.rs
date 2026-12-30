use {
	gpui::{App, Div, IntoElement, Pixels, div, prelude::*, px},
	gpui_component::ActiveTheme,
	std::ops::Range,
};

/// the heading that stays at the upper edge of a list while the rows below it go by, until the next one pushes it
/// away: the name of a file in a commit, or a day in the activity log and in the undo history
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct StickyHeading {
	/// the row that it is
	pub row: usize,
	/// how far below the edge it is drawn, less than nothing while the next one pushes
	pub top: Pixels,
}

impl StickyHeading {
	/// nothing for a heading that is in sight in its own place
	/// `own` is where that is and `end` is where the last of its rows ends, both counted from the edge
	pub fn new(row: usize, own: Pixels, end: Pixels, height: Pixels) -> Option<Self> {
		let top = px(0.).min(end - height);
		(top > own).then_some(Self { row, top })
	}

	/// the one that the first row in sight belongs to
	pub fn find<Row>(
		rows: &[Row],
		visible: Range<usize>,
		is_heading: impl Fn(&Row) -> bool,
		top: impl Fn(usize) -> Pixels,
		height: Pixels,
	) -> Option<Self> {
		let row = rows.get(..=visible.start)?.iter().rposition(&is_heading)?;
		// a heading that is further down than what is in sight pushes nothing yet
		let mut below = visible.start + 1..visible.end.min(rows.len());
		let end = below.find(|row| is_heading(&rows[*row]));
		let end = end.unwrap_or(visible.end.min(rows.len()));
		Self::new(row, top(row), top(end), height)
	}

	/// the heading as it lies over the rows, which would shine through it where the pointer is over it, and which a
	/// click on it would also reach
	pub fn over(heading: impl IntoElement, cx: &App) -> Div {
		div().size_full().bg(cx.theme().background).block_mouse_except_scroll().child(heading)
	}
}

#[cfg(test)]
mod tests {
	use {
		super::StickyHeading,
		gpui::{Pixels, px},
	};

	/// what sticks in a list of headings of 30 points and rows of 20, scrolled this far in a window of 100
	fn stuck(rows: &[bool], scrolled: f32) -> Option<(usize, Pixels)> {
		let height = |is_heading: &bool| if *is_heading { 30. } else { 20. };
		let top = |row: usize| rows[..row].iter().map(height).sum::<f32>() - scrolled;
		let is_above = |row: &usize| top(*row) <= 0.;
		let first = (0..rows.len()).rev().find(is_above).unwrap_or(0);
		let end = (0..rows.len()).find(|row| top(*row) >= 100.);
		let visible = first..end.unwrap_or(rows.len());
		let stuck = StickyHeading::find(rows, visible, |row| *row, |row| px(top(row)), px(30.));
		stuck.map(|stuck| (stuck.row, stuck.top))
	}

	#[test]
	fn find_test_heading_stays_at_the_edge_until_the_next_one_pushes_it_away() {
		let mut rows = vec![false; 25];
		rows[0] = true;
		rows[11] = true;
		// the second heading begins 230 points below the first one
		for (scrolled, expected) in [
			(0., None),
			(1., Some((0, 0.))),
			(29., Some((0, 0.))),
			(150., Some((0, 0.))),
			(200., Some((0, 0.))),
			(201., Some((0, -1.))),
			(229., Some((0, -29.))),
			// in its own place it is a row like the others
			(230., None),
			(231., Some((11, 0.))),
			// the last one leaves with the last of its rows
			(500., Some((11, -10.))),
		] {
			let expected = expected.map(|(row, top)| (row, px(top)));
			assert_eq!(stuck(&rows, scrolled), expected, "{scrolled}");
		}
	}

	#[test]
	fn find_test_list_without_rows_or_without_a_heading_above_has_none() {
		let find = |rows: &[bool], visible| StickyHeading::find(rows, visible, |row| *row, |_| px(-50.), px(30.));
		assert_eq!(find(&[], 0..0), None);
		assert_eq!(find(&[false, false, true], 1..3), None);
		// a list can be scrolled over the empty room below its last row
		assert_eq!(find(&[true, false], 5..9), None);
	}
}
