use {
	crate::git::{GraphRow, Segment},
	gpui::{
		App, BorderStyle, Bounds, Hsla, IntoElement, PathBuilder, Pixels, Point, Styled, Window, canvas, point, px, quad,
		size,
	},
	gpui_component::ActiveTheme,
};

/// the lines of the commit graph beside one commit of the list
pub struct GraphCell;

impl GraphCell {
	/// how far the lanes stand apart
	const LANE: f32 = 12.;
	/// the lanes that are drawn side by side, where the lines of every further one share the last
	const MOST: usize = 12;
	const DOT: f32 = 4.;

	/// how many lanes the drawing of a row needs
	fn lanes(row: &GraphRow) -> usize {
		let lines = row.segments.iter().map(|segment| match segment {
			Segment::Through(lane) | Segment::Into(lane) | Segment::Out(lane) => *lane,
		});
		let rightmost = lines.chain([row.lane]).max().unwrap_or_default();
		rightmost.min(Self::MOST - 1) + 1
	}

	pub fn width(row: &GraphRow) -> Pixels {
		px(Self::LANE * Self::lanes(row) as f32)
	}

	/// one color for each lane, so that a line is told from the ones beside it
	fn color(lane: usize, cx: &App) -> Hsla {
		let theme = cx.theme();
		let colors = [theme.blue, theme.green, theme.yellow, theme.red, theme.magenta, theme.cyan];
		colors[lane % colors.len()]
	}

	pub fn render(row: GraphRow) -> impl IntoElement {
		let width = Self::width(&row);
		let draw = move |bounds: Bounds<Pixels>, (), window: &mut Window, cx: &mut App| {
			let across = |lane: usize| bounds.left() + px(Self::LANE * (lane.min(Self::MOST - 1) as f32 + 0.5));
			let middle = bounds.top() + bounds.size.height / 2.;
			let dot = point(across(row.lane), middle);
			for segment in &row.segments {
				// a line that changes its lane bends where it leaves the commit
				let (lane, from, to) = match *segment {
					Segment::Through(lane) => (lane, point(across(lane), bounds.top()), point(across(lane), bounds.bottom())),
					Segment::Into(lane) => (lane, point(across(lane), bounds.top()), dot),
					Segment::Out(lane) => (lane, dot, point(across(lane), bounds.bottom())),
				};
				Self::line(from, to, point(across(lane), middle), lane, window, cx);
			}
			let circle = Bounds::centered_at(dot, size(px(Self::DOT * 2.), px(Self::DOT * 2.)));
			window.paint_quad(quad(
				circle,
				px(Self::DOT),
				cx.theme().background,
				px(1.5),
				Self::color(row.lane, cx),
				BorderStyle::default(),
			));
		};
		canvas(|_, _, _| (), draw).flex_none().h_full().w(width)
	}

	fn line(from: Point<Pixels>, to: Point<Pixels>, bend: Point<Pixels>, lane: usize, window: &mut Window, cx: &mut App) {
		let mut line = PathBuilder::stroke(px(1.5));
		line.move_to(from);
		line.curve_to(to, bend);
		// a line that can't be drawn is left out, which is better than no list
		if let Ok(line) = line.build() {
			window.paint_path(line, Self::color(lane, cx));
		}
	}
}

#[cfg(test)]
mod tests {
	use {
		super::GraphCell,
		crate::git::{GraphRow, Segment},
		gpui::px,
	};

	#[test]
	fn width_test_room_for_every_lane_of_the_row_and_never_more_than_the_most() {
		let row = |lane: usize, segments: &[Segment]| GraphRow { lane, segments: segments.to_vec() };
		// a commit alone in the first lane
		assert_eq!(GraphCell::width(&row(0, &[])), px(12.));
		// the commit sits right of every line
		assert_eq!(GraphCell::width(&row(3, &[Segment::Through(0)])), px(12. * 4.));
		// a line runs right of the commit
		assert_eq!(GraphCell::width(&row(0, &[Segment::Into(0), Segment::Out(0), Segment::Out(2)])), px(12. * 3.));
		// a history with hundreds of open branches must not push the text out of the list
		assert_eq!(GraphCell::width(&row(700, &[Segment::Through(usize::MAX)])), px(12. * 12.));
	}
}
