use {
	super::open_menu::OpenMenu,
	crate::vcs::{GraphRow, NamedRow, Segment, Stroke},
	gpui::{
		App, BorderStyle, Bounds, Hsla, IntoElement, PathBuilder, Pixels, Point, Styled, Window, canvas, div,
		linear_color_stop, linear_gradient, point, prelude::*, px, quad, relative, size,
	},
	gpui_component::ActiveTheme,
};

/// a part of a lane that has a line in it, and what stands beside the pointer there
#[derive(Debug, PartialEq, Eq)]
struct Spot {
	lane: usize,
	/// where it begins and ends, in halves of the row
	from: usize,
	to: usize,
	words: String,
}

/// the lines of the commit graph beside one commit of the list
pub struct GraphCell;

impl GraphCell {
	/// how far the lanes stand apart
	const LANE: f32 = 12.;
	/// the lanes that are drawn side by side, where the lines of every further one share the last
	const MOST: usize = 12;
	const DOT: f32 = 4.;
	/// for a line that was merged under a message without the name of its branch
	const NAMELESS: &str = "Unknown branch";
	/// for a line that leads over commits that are not in the list, as jj calls them
	const ELIDED: &str = "Elided revisions";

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

	/// what the lines are called in the upper half of each lane, or in the lower one
	/// a line that bends also runs through the lanes on its way to the commit, where it has a name of its own only
	/// if no other line is there
	fn half(named: &NamedRow, is_upper: bool) -> Vec<String> {
		let add = |names: &mut Vec<String>, words: &String| {
			if !names.contains(words) {
				names.push(words.clone());
			}
		};
		let dot = named.row.lane.min(Self::MOST - 1);
		let mut lanes = vec![(Vec::new(), Vec::new()); Self::lanes(&named.row)];
		for ((segment, stroke), name) in named.row.segments.iter().zip(&named.row.strokes).zip(&named.names) {
			let (lane, bends) = match *segment {
				Segment::Through(lane) => (lane, false),
				Segment::Into(lane) if is_upper => (lane, true),
				Segment::Out(lane) if !is_upper => (lane, true),
				Segment::Into(_) | Segment::Out(_) => continue,
			};
			let lane = lane.min(Self::MOST - 1);
			let words = match (name, stroke) {
				(Some(name), Stroke::Dashed) => format!("{name}\n{}", Self::ELIDED),
				(None, Stroke::Dashed) => String::from(Self::ELIDED),
				(Some(name), _) => name.to_string(),
				(None, _) => String::from(Self::NAMELESS),
			};
			add(&mut lanes[lane].0, &words);
			if bends {
				lanes[lane.min(dot)..=lane.max(dot)].iter_mut().for_each(|(_, passing)| add(passing, &words));
			}
		}
		let names = lanes.into_iter().map(|(own, passing)| if own.is_empty() { passing } else { own });
		names.map(|names| names.join("\n")).collect()
	}

	/// where the pointer finds the name of a line, which is one spot as far as the name stays the same
	fn spots(named: &NamedRow) -> Vec<Spot> {
		let halves = Self::half(named, true).into_iter().zip(Self::half(named, false));
		let spots = halves.enumerate().flat_map(|(lane, (upper, lower))| match upper == lower {
			true => vec![Spot { lane, from: 0, to: 2, words: upper }],
			false => vec![Spot { lane, from: 0, to: 1, words: upper }, Spot { lane, from: 1, to: 2, words: lower }],
		});
		spots.filter(|spot| !spot.words.is_empty()).collect()
	}

	pub fn render(named: NamedRow) -> impl IntoElement {
		let spots = Self::spots(&named).into_iter().map(|Spot { lane, from, to, words }| {
			div()
				.id(("line", lane * 2 + from))
				.absolute()
				.left(px(Self::LANE * lane as f32))
				.w(px(Self::LANE))
				.top(relative(from as f32 / 2.))
				.h(relative((to - from) as f32 / 2.))
				.tooltip(OpenMenu::hint(words))
		});
		let spots = spots.collect::<Vec<_>>();
		let row = named.row;
		let width = Self::width(&row);
		let draw = move |bounds: Bounds<Pixels>, (), window: &mut Window, cx: &mut App| {
			let across = |lane: usize| bounds.left() + px(Self::LANE * (lane.min(Self::MOST - 1) as f32 + 0.5));
			let middle = bounds.top() + bounds.size.height / 2.;
			let dot = point(across(row.lane), middle);
			for (segment, stroke) in row.segments.iter().zip(&row.strokes) {
				// a line that changes its lane bends where it leaves the commit
				let (lane, from, to) = match *segment {
					Segment::Through(lane) => (lane, point(across(lane), bounds.top()), point(across(lane), bounds.bottom())),
					Segment::Into(lane) => (lane, point(across(lane), bounds.top()), dot),
					Segment::Out(lane) => (lane, dot, point(across(lane), bounds.bottom())),
				};
				Self::line(from, to, point(across(lane), middle), lane, *stroke, window, cx);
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
		div().relative().flex_none().h_full().w(width).child(canvas(|_, _, _| (), draw).size_full()).children(spots)
	}

	fn line(
		from: Point<Pixels>,
		to: Point<Pixels>,
		bend: Point<Pixels>,
		lane: usize,
		stroke: Stroke,
		window: &mut Window,
		cx: &mut App,
	) {
		let color = Self::color(lane, cx);
		let (mut line, paint) = match stroke {
			Stroke::Whole => (PathBuilder::stroke(px(1.5)), color.into()),
			Stroke::Dashed => (PathBuilder::stroke(px(1.5)).dash_array(&[px(3.), px(3.)]), color.into()),
			Stroke::Fading => {
				let gone = linear_color_stop(color.opacity(0.), 1.);
				(PathBuilder::stroke(px(1.5)), linear_gradient(180., linear_color_stop(color, 0.3), gone))
			}
		};
		line.move_to(from);
		line.curve_to(to, bend);
		// a line that can't be drawn is left out, which is better than no list
		if let Ok(line) = line.build() {
			window.paint_path(line, paint);
		}
	}
}

#[cfg(test)]
mod tests {
	use {
		super::GraphCell,
		crate::vcs::{Commit, Edge, GraphRow, NamedGraph, NamedRow, Segment, Stroke},
		gpui::px,
	};

	#[test]
	fn width_test_room_for_every_lane_of_the_row_and_never_more_than_the_most() {
		let row = GraphCell::whole;
		// a commit alone in the first lane
		assert_eq!(GraphCell::width(&row(0, &[])), px(12.));
		// the commit sits right of every line
		assert_eq!(GraphCell::width(&row(3, &[Segment::Through(0)])), px(12. * 4.));
		// a line runs right of the commit
		assert_eq!(GraphCell::width(&row(0, &[Segment::Into(0), Segment::Out(0), Segment::Out(2)])), px(12. * 3.));
		// a history with hundreds of open branches must not push the text out of the list
		assert_eq!(GraphCell::width(&row(700, &[Segment::Through(usize::MAX)])), px(12. * 12.));
	}

	impl GraphCell {
		fn whole(lane: usize, segments: &[Segment]) -> GraphRow {
			GraphRow { lane, segments: segments.to_vec(), strokes: vec![Stroke::Whole; segments.len()] }
		}

		/// each spot as its lane, where it begins and ends, and its words
		fn drawn(named: &NamedRow) -> Vec<(usize, usize, usize, String)> {
			let spots = Self::spots(named).into_iter();
			spots.map(|spot| (spot.lane, spot.from, spot.to, spot.words)).collect()
		}
	}

	#[test]
	fn spots_test_every_line_has_its_name_where_it_is_drawn_and_nothing_else_has_one() {
		let commit = |hash: &str, parents: &[&str], subject: &str| Commit {
			hash: String::from(hash),
			edges: parents.iter().map(|parent| Edge::Direct(String::from(*parent))).collect(),
			subject: subject.into(),
			..Commit::default()
		};
		let spot = |lane: usize, from: usize, to: usize, words: &str| (lane, from, to, String::from(words));
		let (one, two) = ("one, merged", "two, merged");
		let mut graph = NamedGraph::default();
		// nothing is above the newest commit, and the line to the third lane passes below the second one
		let named = graph.row(&commit("m", &["a", "b", "c"], "Merge branches 'one' and 'two'"));
		let unnamed = GraphCell::NAMELESS;
		assert_eq!(GraphCell::drawn(&named), [spot(0, 1, 2, unnamed), spot(1, 1, 2, one), spot(2, 1, 2, two)]);
		// what passes the commit by is one spot from top to bottom, and so is the line that goes on
		let named = graph.row(&commit("b", &["r"], ""));
		assert_eq!(GraphCell::drawn(&named), [spot(0, 0, 2, unnamed), spot(1, 0, 2, one), spot(2, 0, 2, two)]);
		// the first commit of all has no line below it
		let mut graph = NamedGraph::default();
		graph.row(&commit("m", &["r", "b"], "Merge branch 'one'"));
		graph.row(&commit("b", &["r"], ""));
		assert_eq!(GraphCell::drawn(&graph.row(&commit("r", &[], ""))), [spot(0, 0, 1, unnamed), spot(1, 0, 1, one)]);
	}

	#[test]
	fn spots_test_line_that_bends_has_its_name_all_the_way_to_the_commit() {
		let row = GraphCell::whole(0, &[Segment::Into(0), Segment::Out(3)]);
		let named = NamedRow { row, names: vec![None, None] };
		let lanes = GraphCell::drawn(&named).into_iter().map(|(lane, from, to, _)| (lane, from, to));
		assert_eq!(lanes.collect::<Vec<_>>(), [(0, 0, 2), (1, 1, 2), (2, 1, 2), (3, 1, 2)]);
		// the lanes that share the last place are one spot too
		let row = GraphCell::whole(700, &[Segment::Through(500), Segment::Into(usize::MAX)]);
		let drawn = GraphCell::drawn(&NamedRow { row, names: vec![None, None] });
		assert_eq!(drawn, [(11, 0, 2, String::from(GraphCell::NAMELESS))]);
	}

	#[test]
	fn spots_test_line_over_a_gap_says_so_beside_its_name() {
		let gap = GraphRow {
			strokes: vec![Stroke::Dashed, Stroke::Fading],
			..GraphCell::whole(1, &[Segment::Through(0), Segment::Out(1)])
		};
		let named = NamedRow { row: gap, names: vec![None, None] };
		let words = GraphCell::drawn(&named).into_iter().map(|(lane, _, _, words)| (lane, words));
		let expected = [(0, String::from("Elided revisions")), (1, String::from(GraphCell::NAMELESS))];
		assert_eq!(words.collect::<Vec<_>>(), expected);
	}
}
