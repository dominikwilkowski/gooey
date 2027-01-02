use super::{Commit, Edge};

/// one piece of line in a row of the commit graph, where lanes are counted from the left
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Segment {
	/// a line that passes the commit by, from the top of the row to its bottom
	Through(usize),
	/// a line from the top of the row into the commit, which is a child of it further up
	Into(usize),
	/// a line from the commit to the bottom of the row, towards a parent further down
	Out(usize),
}

/// how a piece of line is drawn
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stroke {
	Whole,
	/// it comes from a commit that no remote has
	Unpushed,
	/// it leads over commits that the list leaves out
	Dashed,
	/// it leads out of the list and ends in this row
	Fading,
}

impl From<&Edge> for Stroke {
	fn from(edge: &Edge) -> Self {
		match edge {
			Edge::Direct(_) => Self::Whole,
			Edge::Unpushed(_) => Self::Unpushed,
			Edge::Indirect(_) => Self::Dashed,
			Edge::Missing => Self::Fading,
		}
	}
}

/// what is drawn next to one commit of the list
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GraphRow {
	/// the lane the dot of the commit sits in
	pub lane: usize,
	pub segments: Vec<Segment>,
	/// one for each segment
	pub strokes: Vec<Stroke>,
}

/// the lanes of a commit graph while it is drawn from the newest commit down, one row per commit
/// it takes the commits as git lists them, children before parents, and can go on where a page of the list ended
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Graph {
	/// for every lane the line in it, which is on the way to a commit, and nothing where the lane is free
	lanes: Vec<Option<Edge>>,
}

impl Graph {
	pub fn row(&mut self, commit: &Commit) -> GraphRow {
		// a commit sits where the first line arrives that leads to it, or in the first free lane when it is a tip
		let lane = self.lane_to(&commit.hash).unwrap_or_else(|| self.free_lane());
		let (mut segments, mut strokes) = (Vec::new(), Vec::new());
		for (index, line) in self.lanes.iter_mut().enumerate() {
			let Some(edge) = line else {
				continue;
			};
			strokes.push(Stroke::from(&*edge));
			if edge.target() == Some(&commit.hash) {
				segments.push(Segment::Into(index));
				*line = None;
			} else {
				segments.push(Segment::Through(index));
			}
		}
		for (number, edge) in commit.edges.iter().enumerate() {
			let known = edge.target().and_then(|parent| self.lane_to(parent));
			let to = match (number, known) {
				// the first parent goes straight down, which keeps a branch in its lane, also when another line
				// already leads to that parent: the two meet where the parent sits
				(0, _) => lane,
				// a merged branch shares the line that already leads to it
				(_, Some(known)) => known,
				(_, None) => self.free_lane(),
			};
			let line = &mut self.lanes[to];
			// of two that share a line one can leave commits out, and the line is whole for the other one
			if !matches!(line, Some(Edge::Direct(_))) {
				*line = Some(edge.clone());
			}
			segments.push(Segment::Out(to));
			strokes.push(Stroke::from(edge));
		}
		// what leads out of the list takes a lane in this row only
		for line in &mut self.lanes {
			line.take_if(|edge| edge.target().is_none());
		}
		while self.lanes.last().is_some_and(Option::is_none) {
			self.lanes.pop();
		}
		GraphRow { lane, segments, strokes }
	}

	/// the leftmost lane whose line leads to a commit
	fn lane_to(&self, hash: &str) -> Option<usize> {
		self.lanes.iter().position(|lane| lane.as_ref().and_then(Edge::target) == Some(hash))
	}

	/// the leftmost lane that no line is in, which is a new one when all are taken
	fn free_lane(&mut self) -> usize {
		let free = self.lanes.iter().position(Option::is_none);
		free.unwrap_or_else(|| {
			self.lanes.push(None);
			self.lanes.len() - 1
		})
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{Graph, GraphRow, Segment, Stroke},
		crate::{
			sandbox::Random,
			vcs::{Commit, Edge},
		},
		std::collections::BTreeSet,
	};

	impl Commit {
		fn linked(hash: &str, parents: &[&str]) -> Self {
			Self {
				hash: String::from(hash),
				edges: parents.iter().map(|parent| Edge::Direct(String::from(*parent))).collect(),
				..Self::default()
			}
		}
	}

	impl Graph {
		fn rows(commits: &[Commit]) -> Vec<GraphRow> {
			let mut graph = Self::default();
			commits.iter().map(|commit| graph.row(commit)).collect()
		}

		fn with_gaps(commits: &[(&str, &[Edge])]) -> Vec<GraphRow> {
			let commits = commits.iter().map(|(hash, edges)| Commit {
				hash: String::from(*hash),
				edges: edges.to_vec(),
				..Commit::default()
			});
			let mut graph = Graph::default();
			let rows = commits.map(|commit| graph.row(&commit)).collect();
			assert_eq!(graph, Graph::default(), "a line runs out of the end");
			rows
		}
	}

	impl GraphRow {
		/// a row without a gap, which is every one of git
		fn whole(lane: usize, segments: &[Segment]) -> Self {
			Self { lane, segments: segments.to_vec(), strokes: vec![Stroke::Whole; segments.len()] }
		}

		/// the lanes that have a line at the top edge of the row, and those that have one at its bottom edge
		fn edges(&self) -> (BTreeSet<usize>, BTreeSet<usize>) {
			let (mut top, mut bottom) = (BTreeSet::new(), BTreeSet::new());
			for segment in &self.segments {
				match *segment {
					Segment::Through(lane) => {
						top.insert(lane);
						bottom.insert(lane);
					}
					Segment::Into(lane) => drop(top.insert(lane)),
					Segment::Out(lane) => drop(bottom.insert(lane)),
				}
			}
			(top, bottom)
		}
	}

	#[test]
	fn row_test_straight_history_stays_in_one_lane() {
		let commits = [Commit::linked("c", &["b"]), Commit::linked("b", &["a"]), Commit::linked("a", &[])];
		let rows = Graph::rows(&commits);
		assert_eq!(rows[0], GraphRow::whole(0, &[Segment::Out(0)]));
		assert_eq!(rows[1], GraphRow::whole(0, &[Segment::Into(0), Segment::Out(0)]));
		assert_eq!(rows[2], GraphRow::whole(0, &[Segment::Into(0)]));
	}

	#[test]
	fn row_test_merge_opens_a_lane_and_the_fork_point_closes_it() {
		// m merges the side branch s into the main line, both come from f
		let commits = [
			Commit::linked("m", &["b", "s"]),
			Commit::linked("s", &["f"]),
			Commit::linked("b", &["f"]),
			Commit::linked("f", &[]),
		];
		let rows = Graph::rows(&commits);
		assert_eq!(rows[0], GraphRow::whole(0, &[Segment::Out(0), Segment::Out(1)]));
		// the side commit sits in the second lane while the main line passes it by
		assert_eq!(rows[1], GraphRow::whole(1, &[Segment::Through(0), Segment::Into(1), Segment::Out(1)]));
		assert_eq!(rows[2], GraphRow::whole(0, &[Segment::Into(0), Segment::Through(1), Segment::Out(0)]));
		assert_eq!(rows[3], GraphRow::whole(0, &[Segment::Into(0), Segment::Into(1)]));
	}

	#[test]
	fn row_test_two_tips_and_a_parent_that_is_not_in_the_list() {
		// the list ends before the parent of the older tip, as a page of a long history does
		let commits =
			[Commit::linked("tip", &["shared"]), Commit::linked("other", &["missing"]), Commit::linked("shared", &[])];
		let rows = Graph::rows(&commits);
		assert_eq!(rows[1], GraphRow::whole(1, &[Segment::Through(0), Segment::Out(1)]));
		assert_eq!(rows[2], GraphRow::whole(0, &[Segment::Into(0), Segment::Through(1)]));
	}

	#[test]
	fn row_test_line_over_elided_commits_goes_on_to_the_next_listed_one() {
		let to = |hash: &str| Edge::Indirect(String::from(hash));
		let rows = Graph::with_gaps(&[("top", &[to("end")]), ("beside", &[to("end")]), ("end", &[])]);
		let dashed = |lane: usize, segments: &[Segment]| GraphRow {
			strokes: vec![Stroke::Dashed; segments.len()],
			..GraphRow::whole(lane, segments)
		};
		assert_eq!(rows[0], dashed(0, &[Segment::Out(0)]));
		assert_eq!(rows[1], dashed(1, &[Segment::Through(0), Segment::Out(1)]));
		// two lines over the same gap meet at its end
		assert_eq!(rows[2], dashed(0, &[Segment::Into(0), Segment::Into(1)]));
	}

	#[test]
	fn row_test_line_to_nothing_listed_ends_and_frees_its_lane() {
		let direct = |hash: &str| Edge::Direct(String::from(hash));
		let rows = Graph::with_gaps(&[
			("merge", &[direct("a"), Edge::Missing, direct("b")]),
			("other", &[Edge::Missing]),
			("b", &[Edge::Missing]),
			("a", &[]),
		]);
		// the lane is taken in its own row, or the next parent would be drawn into it
		assert_eq!(rows[0].segments, [Segment::Out(0), Segment::Out(1), Segment::Out(2)]);
		assert_eq!(rows[0].strokes, [Stroke::Whole, Stroke::Fading, Stroke::Whole]);
		assert_eq!(rows[1].lane, 1);
		assert_eq!(rows[1].segments, [Segment::Through(0), Segment::Through(2), Segment::Out(1)]);
		assert_eq!(rows[2].strokes, [Stroke::Whole, Stroke::Whole, Stroke::Fading]);
		assert_eq!(rows[3], GraphRow::whole(0, &[Segment::Into(0)]));
	}

	#[test]
	fn row_test_line_that_is_whole_for_one_of_two_is_drawn_whole() {
		let (direct, indirect) = (Edge::Direct(String::from("s")), Edge::Indirect(String::from("s")));
		let main = Edge::Direct(String::from("m"));
		for (first, second) in [(&direct, &indirect), (&indirect, &direct)] {
			let rows = Graph::with_gaps(&[
				("top", &[main.clone(), first.clone()]),
				("m", &[main.clone(), second.clone()][1..]),
				("s", &[]),
			]);
			assert_eq!(rows[0].strokes, [Stroke::Whole, Stroke::from(first)]);
			assert_eq!(rows[2].strokes.len(), 2);
			let merged = Graph::with_gaps(&[
				("top", &[main.clone(), first.clone()]),
				("beside", &[main.clone(), second.clone()]),
				("m", &[]),
				("s", &[]),
			]);
			// the one of the second commit joins the line of the first one
			assert_eq!(merged[1].segments[2..], [Segment::Out(2), Segment::Out(1)]);
			assert_eq!(merged[3], GraphRow::whole(1, &[Segment::Into(1)]));
		}
	}

	#[test]
	fn row_test_lines_of_random_histories_never_break_or_start_from_nothing() {
		let mut random = Random(42);
		for _ in 0..300 {
			// commits are numbered from the newest, and a parent always has a larger number than its child
			let count = 2 + random.next() as usize % 40;
			let commits = (0..count).map(|number| {
				let older = count - number - 1;
				let wanted = if older == 0 { 0 } else { random.next() as usize % 4 };
				let parents = (0..wanted).map(|_| number + 1 + random.next() as usize % older);
				let parents = parents.collect::<BTreeSet<_>>();
				let edges = parents.iter().map(|parent| Edge::Direct(parent.to_string())).collect();
				Commit { hash: number.to_string(), edges, ..Commit::default() }
			});
			let commits = commits.collect::<Vec<_>>();
			let rows = Graph::rows(&commits);
			let mut above = BTreeSet::new();
			for (commit, row) in commits.iter().zip(&rows) {
				let (top, bottom) = row.edges();
				// every line that left the row above arrives in this one, and no line begins in between
				assert_eq!(top, above, "{commits:?}");
				let out = row.segments.iter().filter(|segment| matches!(segment, Segment::Out(_))).count();
				// several parents can never share a line, or one of them would be lost
				assert_eq!(out, commit.edges.len(), "{commits:?}");
				above = bottom;
			}
			assert_eq!(above, BTreeSet::new(), "a line runs out of the end of a complete history: {commits:?}");
		}
	}
}
