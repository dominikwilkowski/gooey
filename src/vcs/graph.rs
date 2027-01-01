use super::Commit;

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

/// what is drawn next to one commit of the list
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GraphRow {
	/// the lane the dot of the commit sits in
	pub lane: usize,
	pub segments: Vec<Segment>,
}

/// the lanes of a commit graph while it is drawn from the newest commit down, one row per commit
/// it takes the commits as git lists them, children before parents, and can go on where a page of the list ended
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Graph {
	/// for every lane the commit its line is on the way to, and nothing where the lane is free
	lanes: Vec<Option<String>>,
}

impl Graph {
	pub fn row(&mut self, commit: &Commit) -> GraphRow {
		// a commit sits where the first line arrives that leads to it, or in the first free lane when it is a tip
		let lane = self.lane_to(&commit.hash).unwrap_or_else(|| self.free_lane());
		let mut segments = Vec::new();
		for (index, waits_for) in self.lanes.iter_mut().enumerate() {
			match waits_for {
				Some(hash) if *hash == commit.hash => {
					segments.push(Segment::Into(index));
					*waits_for = None;
				}
				Some(_) => segments.push(Segment::Through(index)),
				None => {}
			}
		}
		for (number, parent) in commit.parents.iter().enumerate() {
			let to = match (number, self.lane_to(parent)) {
				// the first parent goes straight down, which keeps a branch in its lane, also when another line
				// already leads to that parent: the two meet where the parent sits
				(0, _) => lane,
				// a merged branch shares the line that already leads to it
				(_, Some(known)) => known,
				(_, None) => self.free_lane(),
			};
			self.lanes[to] = Some(parent.clone());
			segments.push(Segment::Out(to));
		}
		while self.lanes.last().is_some_and(Option::is_none) {
			self.lanes.pop();
		}
		GraphRow { lane, segments }
	}

	/// the leftmost lane whose line leads to a commit
	fn lane_to(&self, hash: &str) -> Option<usize> {
		self.lanes.iter().position(|lane| lane.as_deref() == Some(hash))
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
		super::{Graph, GraphRow, Segment},
		crate::{git::Commit, sandbox::Random},
		std::collections::BTreeSet,
	};

	impl Commit {
		fn linked(hash: &str, parents: &[&str]) -> Self {
			Self {
				hash: String::from(hash),
				parents: parents.iter().map(|parent| String::from(*parent)).collect(),
				..Self::default()
			}
		}
	}

	impl Graph {
		fn rows(commits: &[Commit]) -> Vec<GraphRow> {
			let mut graph = Self::default();
			commits.iter().map(|commit| graph.row(commit)).collect()
		}
	}

	impl GraphRow {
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
		assert_eq!(rows[0], GraphRow { lane: 0, segments: vec![Segment::Out(0)] });
		assert_eq!(rows[1], GraphRow { lane: 0, segments: vec![Segment::Into(0), Segment::Out(0)] });
		assert_eq!(rows[2], GraphRow { lane: 0, segments: vec![Segment::Into(0)] });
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
		assert_eq!(rows[0], GraphRow { lane: 0, segments: vec![Segment::Out(0), Segment::Out(1)] });
		// the side commit sits in the second lane while the main line passes it by
		assert_eq!(rows[1], GraphRow { lane: 1, segments: vec![Segment::Through(0), Segment::Into(1), Segment::Out(1)] });
		assert_eq!(rows[2], GraphRow { lane: 0, segments: vec![Segment::Into(0), Segment::Through(1), Segment::Out(0)] });
		assert_eq!(rows[3], GraphRow { lane: 0, segments: vec![Segment::Into(0), Segment::Into(1)] });
	}

	#[test]
	fn row_test_two_tips_and_a_parent_that_is_not_in_the_list() {
		// the list ends before the parent of the older tip, as a page of a long history does
		let commits =
			[Commit::linked("tip", &["shared"]), Commit::linked("other", &["missing"]), Commit::linked("shared", &[])];
		let rows = Graph::rows(&commits);
		assert_eq!(rows[1], GraphRow { lane: 1, segments: vec![Segment::Through(0), Segment::Out(1)] });
		assert_eq!(rows[2], GraphRow { lane: 0, segments: vec![Segment::Into(0), Segment::Through(1)] });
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
				let parents = parents.iter().map(|parent| parent.to_string()).collect::<Vec<_>>();
				Commit { hash: number.to_string(), parents, ..Commit::default() }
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
				assert_eq!(out, commit.parents.len(), "{commits:?}");
				above = bottom;
			}
			assert_eq!(above, BTreeSet::new(), "a line runs out of the end of a complete history: {commits:?}");
		}
	}
}
