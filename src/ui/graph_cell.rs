use {
	super::open_menu::OpenMenu,
	crate::vcs::{Commit, GraphRow, NamedRow, Segment, Stroke, Tool},
	gpui::{
		App, BorderStyle, Bounds, Hsla, IntoElement, PathBuilder, Pixels, Point, Styled, Window, canvas, div,
		linear_color_stop, linear_gradient, point, prelude::*, px, quad, relative, size, white,
	},
	gpui_component::{ActiveTheme, Icon, h_flex},
	gpui_kit_assets::IconName,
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

/// how a commit is drawn where its lines meet, in the signs that jj has for them
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Node {
	/// a ring, which is all that git needs
	Plain,
	/// a disc with an at sign in it, for the change that every edit goes into
	Current,
	/// a diamond
	Immutable,
}

impl Node {
	/// what stands for a commit, by the one that is the current change
	pub fn of(commit: &Commit, current: Option<&str>) -> Self {
		let immutable = commit.revision.as_ref().and_then(|revision| revision.immutable);
		match immutable {
			_ if current == Some(&commit.hash) => Self::Current,
			Some(_) => Self::Immutable,
			None => Self::Plain,
		}
	}
}

/// the lines of the commit graph beside one commit of the list
pub struct GraphCell;

impl GraphCell {
	/// how far the lanes stand apart
	const LANE: f32 = 12.;
	/// the lanes that are drawn side by side, where the lines of every further one share the last
	const MOST: usize = 12;
	const DOT: f32 = 4.;
	/// how far a diamond reaches from its middle, which looks as large as the ring
	const DIAMOND: f32 = 5.;
	/// how wide the disc of the current change is, and the sign in it
	const DISC: f32 = 14.;
	const SIGN: f32 = 10.;
	/// for a line that leads over commits that are not in the list, as jj calls them
	const ELIDED: &str = "Elided revisions";
	const UNPUSHED: &str = "Not pushed yet";

	/// for a line without a name: git knows one for each that wasn't merged under a message without it, and jj needs
	/// none
	fn nameless(tool: Tool) -> &'static str {
		match tool {
			Tool::Git => "Unknown branch",
			Tool::Jj => "No bookmark",
		}
	}

	/// how wide a line is, where jj has the main one thicker
	fn thickness(is_main: bool, tool: Tool) -> Pixels {
		if is_main && tool == Tool::Jj { px(3.) } else { px(1.5) }
	}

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
	/// the selected row is as blue as the first lane in the light look, so all of them are paler there
	fn color(lane: usize, is_selected: bool, cx: &App) -> Hsla {
		let theme = cx.theme();
		let colors = [theme.blue, theme.green, theme.yellow, theme.red, theme.magenta, theme.cyan];
		let color = colors[lane % colors.len()];
		if is_selected { color.blend(white().opacity(0.65)) } else { color }
	}

	/// what the lines are called in the upper half of each lane, or in the lower one
	/// a line that bends also runs through the lanes on its way to the commit, where it has a name of its own only
	/// if no other line is there
	fn half(named: &NamedRow, tool: Tool, is_upper: bool) -> Vec<String> {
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
				(Some(name), Stroke::Dashed) => format!("{}\n{}", name.called(tool), Self::ELIDED),
				(None, Stroke::Dashed) => String::from(Self::ELIDED),
				(Some(name), Stroke::Unpushed) => format!("{}\n{}", name.called(tool), Self::UNPUSHED),
				(None, Stroke::Unpushed) => format!("{}\n{}", Self::nameless(tool), Self::UNPUSHED),
				(Some(name), _) => name.called(tool),
				(None, _) => String::from(Self::nameless(tool)),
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
	fn spots(named: &NamedRow, tool: Tool) -> Vec<Spot> {
		let halves = Self::half(named, tool, true).into_iter().zip(Self::half(named, tool, false));
		let spots = halves.enumerate().flat_map(|(lane, (upper, lower))| match upper == lower {
			true => vec![Spot { lane, from: 0, to: 2, words: upper }],
			false => vec![Spot { lane, from: 0, to: 1, words: upper }, Spot { lane, from: 1, to: 2, words: lower }],
		});
		spots.filter(|spot| !spot.words.is_empty()).collect()
	}

	/// what the pointer finds at the commit itself, which is the line that it is on: the one that arrives from above, or
	/// at the newest commit the one that begins there
	fn at_node(named: &NamedRow, tool: Tool) -> Option<String> {
		let lane = named.row.lane.min(Self::MOST - 1);
		let halves = [true, false].map(|is_upper| Self::half(named, tool, is_upper).swap_remove(lane));
		let names = halves.iter().map(|words| {
			// what a line leads over or where it comes from is no name of the commit that it is at
			let words = words.lines().filter(|line| ![Self::ELIDED, Self::UNPUSHED].contains(line));
			words.collect::<Vec<_>>().join("\n")
		});
		names.into_iter().find(|words| !words.is_empty())
	}

	pub fn render(named: NamedRow, node: Node, is_selected: bool, tool: Tool, cx: &App) -> impl IntoElement + use<> {
		let middle = Self::LANE * (named.row.lane.min(Self::MOST - 1) as f32 + 0.5);
		let at_node = Self::at_node(&named, tool).map(|words| {
			let spot = div().id("node").debug_selector(|| String::from("graph node")).size(px(Self::DISC));
			let place = h_flex().absolute().top_0().bottom_0().left(px(middle - Self::DISC / 2.));
			place.child(spot.tooltip(OpenMenu::hint(words)))
		});
		let spots = Self::spots(&named, tool).into_iter().map(|Spot { lane, from, to, words }| {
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
		let NamedRow { row, names } = named;
		let width = Self::width(&row);
		// an icon, because the middle of a letter isn't the middle of its line
		let sign = (node == Node::Current).then(|| {
			let sign = Icon::new(IconName::AtSign).size(px(Self::SIGN)).text_color(cx.theme().background);
			h_flex().absolute().top_0().bottom_0().left(px(middle - Self::DISC / 2.)).w(px(Self::DISC)).child(
				h_flex()
					.debug_selector(|| String::from("current change"))
					.size(px(Self::DISC))
					.justify_center()
					.rounded_full()
					.bg(Self::color(row.lane, is_selected, cx))
					.child(div().debug_selector(|| String::from("current sign")).size(px(Self::SIGN)).child(sign)),
			)
		});
		let draw = move |bounds: Bounds<Pixels>, (), window: &mut Window, cx: &mut App| {
			let across = |lane: usize| bounds.left() + px(Self::LANE * (lane.min(Self::MOST - 1) as f32 + 0.5));
			let middle = bounds.top() + bounds.size.height / 2.;
			let dot = point(across(row.lane), middle);
			for ((segment, stroke), name) in row.segments.iter().zip(&row.strokes).zip(&names) {
				// a line that changes its lane bends where it leaves the commit
				let (lane, from, to) = match *segment {
					Segment::Through(lane) => (lane, point(across(lane), bounds.top()), point(across(lane), bounds.bottom())),
					Segment::Into(lane) => (lane, point(across(lane), bounds.top()), dot),
					Segment::Out(lane) => (lane, dot, point(across(lane), bounds.bottom())),
				};
				let width = Self::thickness(name.as_ref().is_some_and(|name| name.is_main()), tool);
				Self::line([from, point(across(lane), middle), to], width, Self::color(lane, is_selected, cx), *stroke, window);
			}
			match node {
				Node::Plain => {}
				Node::Immutable => return Self::diamond(dot, Self::color(row.lane, is_selected, cx), window),
				Node::Current => return,
			}
			let circle = Bounds::centered_at(dot, size(px(Self::DOT * 2.), px(Self::DOT * 2.)));
			window.paint_quad(quad(
				circle,
				px(Self::DOT),
				cx.theme().background,
				px(1.5),
				Self::color(row.lane, is_selected, cx),
				BorderStyle::default(),
			));
		};
		div()
			.debug_selector(|| format!("graph {node:?}"))
			.relative()
			.flex_none()
			.h_full()
			.w(width)
			.child(canvas(|_, _, _| (), draw).size_full())
			.children(sign)
			.children(spots)
			.children(at_node)
	}

	fn diamond(middle: Point<Pixels>, color: Hsla, window: &mut Window) {
		let corner = |across: f32, down: f32| middle + point(px(across * Self::DIAMOND), px(down * Self::DIAMOND));
		let mut diamond = PathBuilder::fill();
		diamond.move_to(corner(0., -1.));
		for (across, down) in [(1., 0.), (0., 1.), (-1., 0.)] {
			diamond.line_to(corner(across, down));
		}
		diamond.close();
		if let Ok(diamond) = diamond.build() {
			window.paint_path(diamond, color);
		}
	}

	/// a line from one place to another, which bends towards the one between them
	fn line([from, bend, to]: [Point<Pixels>; 3], width: Pixels, color: Hsla, stroke: Stroke, window: &mut Window) {
		let (mut line, paint) = match stroke {
			Stroke::Whole => (PathBuilder::stroke(width), color.into()),
			Stroke::Dashed | Stroke::Unpushed => (PathBuilder::stroke(width).dash_array(&[px(3.), px(3.)]), color.into()),
			Stroke::Fading => {
				let gone = linear_color_stop(color.opacity(0.), 1.);
				(PathBuilder::stroke(width), linear_gradient(180., linear_color_stop(color, 0.3), gone))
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
		super::{GraphCell, Node},
		crate::vcs::{
			Branch, ChangeId, Commit, Edge, GraphRow, Immutable, NamedGraph, NamedRow, Place, References, Revision, Segment,
			Stroke, Tool, Upstream,
		},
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
			let spots = Self::spots(named, Tool::Git).into_iter();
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
		let unnamed = "Unknown branch";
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
		assert_eq!(drawn, [(11, 0, 2, String::from("Unknown branch"))]);
	}

	#[test]
	fn at_node_test_first_and_last_commit_of_a_line_have_its_name_too() {
		let commit = |hash: &str, parents: &[&str], subject: &str| Commit {
			hash: String::from(hash),
			edges: parents.iter().map(|parent| Edge::Direct(String::from(*parent))).collect(),
			subject: subject.into(),
			..Commit::default()
		};
		let mut graph = NamedGraph::default();
		let mut at = |commit: Commit| GraphCell::at_node(&graph.row(&commit), Tool::Git);
		let (one, unknown) = (Some(String::from("one, merged")), Some(String::from("Unknown branch")));
		// nothing is above this one
		assert_eq!(at(commit("m", &["r", "b"], "Merge branch 'one'")), unknown);
		assert_eq!(at(commit("b", &["a"], "")), one);
		assert_eq!(at(commit("a", &["r"], "")), one);
		// and nothing below this one
		assert_eq!(at(commit("r", &[], "")), unknown);
		// a commit without any line has no name to tell
		assert_eq!(at(commit("alone", &[], "")), None);
		let gap = GraphRow { strokes: vec![Stroke::Dashed], ..GraphCell::whole(0, &[Segment::Out(0)]) };
		assert_eq!(GraphCell::at_node(&NamedRow { row: gap, names: vec![None] }, Tool::Jj), None);
	}

	#[test]
	fn line_test_dashed_line_says_elided_revisions() {
		let gap = GraphRow {
			strokes: vec![Stroke::Dashed, Stroke::Fading],
			..GraphCell::whole(1, &[Segment::Through(0), Segment::Out(1)])
		};
		let named = NamedRow { row: gap, names: vec![None, None] };
		for (tool, nameless) in [(Tool::Git, "Unknown branch"), (Tool::Jj, "No bookmark")] {
			let words = GraphCell::spots(&named, tool).into_iter().map(|spot| (spot.lane, spot.words));
			let expected = [(0, String::from("Elided revisions")), (1, String::from(nameless))];
			assert_eq!(words.collect::<Vec<_>>(), expected);
		}
	}

	#[test]
	fn line_test_main_bookmark_is_thicker_and_says_what_it_is_with_the_remote_behind_it() {
		let branch = |name: &str, commit: &str| Branch {
			name: name.into(),
			commit: commit.into(),
			upstream: Some(Upstream { name: format!("origin/{name}").into(), ahead_behind: Some((0, 0)) }),
			follows: Some(Place { remote: "origin".into(), branch: format!("refs/heads/{name}").into() }),
			is_head: false,
			immutable: None,
			also_at: None,
			behind: 0,
			is_below: false,
		};
		let references = References {
			branches: vec![branch("main", "b"), branch("topic", "a")],
			defaults: vec!["origin/main".into()],
			..References::default()
		};
		let mut graph = NamedGraph::of(Some(&references), None);
		let rows = [("a", "b"), ("b", "c")].map(|(hash, parent)| {
			let edges = vec![Edge::Direct(parent.into())];
			graph.row(&Commit { hash: hash.into(), edges, ..Commit::default() })
		});
		let below = rows.map(|row| row.names.last().cloned().flatten().expect("a name"));
		let [topic, main] = &below;
		assert_eq!((topic.called(Tool::Jj), topic.is_main()), (String::from("topic"), false));
		assert_eq!(main.called(Tool::Jj), "main, the default bookmark");
		assert_eq!(main.called(Tool::Git), "main, the default branch");
		// the history of git looks as it did
		let thickness = |tool| [topic, main].map(|line| GraphCell::thickness(line.is_main(), tool));
		assert_eq!((thickness(Tool::Jj), thickness(Tool::Git)), ([px(1.5), px(3.)], [px(1.5); 2]));
	}

	#[test]
	fn node_test_current_change_an_immutable_one_and_any_other() {
		let commit = |immutable| Commit {
			hash: "a".into(),
			revision: Some(Box::new(Revision {
				change: ChangeId { letters: "k".repeat(32), unique: 1, offset: None },
				immutable,
				is_empty: false,
				is_conflicted: false,
				is_hidden: false,
				is_below: false,
			})),
			..Commit::default()
		};
		assert_eq!(Node::of(&commit(None), Some("a")), Node::Current);
		assert_eq!(Node::of(&commit(Some(Immutable::InTrunk)), Some("b")), Node::Immutable);
		assert_eq!(Node::of(&commit(None), None), Node::Plain);
		assert_eq!(Node::of(&Commit { revision: None, ..commit(None) }, None), Node::Plain);
	}
}
