use {
	super::{Branch, Commit, Edge, Graph, GraphRow, Head, References, Segment, Stroke, Tool},
	std::{
		cmp::Reverse,
		collections::{HashMap, HashSet},
		ffi::OsStr,
		sync::Arc,
	},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Kind {
	/// a commit that is checked out without a branch
	Detached,
	Tag,
	/// a branch that is only known by the message of its merge, because nothing of this name is left
	Merged,
	Branch,
	/// the branch that is most likely the main one where no remote names a default
	Main,
	/// what a remote names as its default, or a branch of mine that follows it
	Default,
}

/// the branch that a line of the graph belongs to
/// git keeps nowhere on which branch a commit was made, so this is what the names and the messages of merges tell
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BranchLine {
	kind: Kind,
	name: String,
	/// the name without a remote in front, which is the same for a branch here and there
	own: String,
	is_mine: bool,
}

impl BranchLine {
	/// whether this is the branch that everything else comes back to
	pub fn is_main(&self) -> bool {
		self.kind >= Kind::Main
	}

	/// what the line is called in the words of a tool, where jj puts the remote behind a bookmark
	pub fn called(&self, tool: Tool) -> String {
		let remote = self.name.strip_suffix(&self.own).and_then(|remote| remote.strip_suffix('/'));
		let (name, branch) = match (tool, remote) {
			(Tool::Git, _) => (self.name.clone(), "branch"),
			(Tool::Jj, Some(remote)) => (format!("{}@{remote}", self.own), "bookmark"),
			(Tool::Jj, None) => (self.name.clone(), "bookmark"),
		};
		match self.kind {
			Kind::Detached => String::from("Detached HEAD"),
			Kind::Tag => format!("{name}, a tag"),
			Kind::Merged => format!("{name}, merged"),
			Kind::Branch | Kind::Main => name,
			Kind::Default => format!("{name}, the default {branch}"),
		}
	}
}

/// what has a name in a repository, for the lines that begin there
#[derive(Debug, Default, PartialEq, Eq)]
struct Known {
	/// by the commit that they stand at, where the more important ones come first
	tips: HashMap<String, Vec<Arc<BranchLine>>>,
	/// the branches by their name, those of a remote with the remote in front and without it
	branches: HashMap<String, Arc<BranchLine>>,
}

impl Known {
	fn of(references: Option<&References>, head: Option<&Head>) -> Self {
		let mut known = Self::default();
		if let Some(references) = references {
			known.add_branches(references);
			for tag in &references.tags {
				known.add(&tag.commit, Kind::Tag, &tag.name);
			}
		}
		if let Some(Head::Detached { commit }) = head {
			known.add(commit, Kind::Detached, OsStr::new("HEAD"));
		}
		known
	}

	fn add(&mut self, commit: &str, kind: Kind, name: &OsStr) {
		let name = name.to_string_lossy().into_owned();
		self.stand_at(commit, BranchLine { kind, own: name.clone(), name, is_mine: false });
	}

	fn stand_at(&mut self, commit: &str, line: BranchLine) -> Arc<BranchLine> {
		let line = Arc::new(line);
		self.tips.entry(String::from(commit)).or_default().push(Arc::clone(&line));
		line
	}

	fn add_branches(&mut self, references: &References) {
		let is_default = |name: &OsStr| references.defaults.iter().any(|default| default == name);
		let is_there = |name: &str| references.branches.iter().any(|branch| branch.name == name);
		let main = ["main", "master"].into_iter().find(|name| is_there(name));
		// the one that is checked out comes first where several stand at the same commit
		let (checked_out, others) = references.branches.iter().partition::<Vec<_>, _>(|branch| branch.is_head);
		for Branch { name, commit, upstream, follows, .. } in checked_out.into_iter().chain(others) {
			let followed = upstream.as_ref().filter(|_| follows.is_some());
			let kind = match followed.is_some_and(|followed| is_default(&followed.name)) {
				true => Kind::Default,
				false if main.is_some_and(|main| name == main) => Kind::Main,
				false => Kind::Branch,
			};
			let name = name.to_string_lossy().into_owned();
			let line = self.stand_at(commit, BranchLine { kind, name: name.clone(), own: name.clone(), is_mine: true });
			self.branches.insert(name, line);
		}
		for branch in &references.remote_branches {
			let kind = if is_default(&branch.name) { Kind::Default } else { Kind::Branch };
			let name = branch.name.to_string_lossy().into_owned();
			let place = references.place_of(branch);
			let own = place.map(|place| place.branch.to_string_lossy().into_owned());
			let own = own.and_then(|own| own.strip_prefix("refs/heads/").map(String::from));
			let own = own.unwrap_or_else(|| name.clone());
			let line =
				self.stand_at(&branch.commit, BranchLine { kind, name: name.clone(), own: own.clone(), is_mine: false });
			// one of mine has the name before one of a remote, as it does for git
			for name in [name, own] {
				self.branches.entry(name).or_insert_with(|| Arc::clone(&line));
			}
		}
	}

	/// the branch that a merge names in its message, and one that is gone by now where nothing has this name
	fn merged(&self, name: &str) -> Arc<BranchLine> {
		self.branches.get(name).cloned().unwrap_or_else(|| {
			let (name, own) = (String::from(name), String::from(name));
			Arc::new(BranchLine { kind: Kind::Merged, name, own, is_mine: false })
		})
	}
}

/// a row of the graph with the branch of each of its lines
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NamedRow {
	pub row: GraphRow,
	/// one for each segment of the row, and nothing for a merged line whose branch nobody knows anymore
	pub names: Vec<Option<Arc<BranchLine>>>,
}

/// the commit graph with a name for every line, drawn from the newest commit down like the graph itself
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NamedGraph {
	graph: Graph,
	/// whose line is in each lane below the last row
	lanes: Vec<Option<Arc<BranchLine>>>,
	known: Arc<Known>,
	/// the hashes of the commits that no remote has
	unpushed: Arc<HashSet<String>>,
}

impl NamedGraph {
	pub fn of(references: Option<&References>, head: Option<&Head>) -> Self {
		Self { known: Arc::new(Known::of(references, head)), ..Self::default() }
	}

	pub fn set_unpushed(&mut self, unpushed: HashSet<String>) {
		self.unpushed = Arc::new(unpushed);
	}

	pub fn row(&mut self, commit: &Commit) -> NamedRow {
		let row = match self.unpushed.contains(&commit.hash) {
			true => {
				let edges = commit.edges.iter().cloned().map(|edge| match edge {
					Edge::Direct(parent) => Edge::Unpushed(parent),
					edge => edge,
				});
				self.graph.row(&Commit { edges: edges.collect(), ..commit.clone() })
			}
			false => self.graph.row(commit),
		};
		let subject = commit.subject.to_string_lossy();
		let merged = Self::merged_names(&subject);
		// a message that names more or fewer branches than were merged can't say which one is which
		let merged = if merged.len() + 1 == commit.edges.len() { merged } else { Vec::new() };
		let (mut arriving, mut is_tip) = (Vec::new(), true);
		let (mut names, mut parents) = (Vec::with_capacity(row.segments.len()), 0);
		// the lines that arrive come before those that leave, and those stand in the order of the parents
		for (segment, stroke) in row.segments.iter().zip(&row.strokes) {
			names.push(match *segment {
				Segment::Through(lane) => self.lanes.get(lane).cloned().flatten(),
				Segment::Into(lane) => {
					let name = self.lanes.get_mut(lane).and_then(Option::take);
					arriving.extend(name.clone());
					is_tip = false;
					name
				}
				Segment::Out(lane) => {
					let name = match parents {
						0 => self.owner(&commit.hash, &arriving, is_tip),
						parent => merged.get(parent - 1).map(|name| self.known.merged(name)),
					};
					parents += 1;
					// one that ends in this row leaves its lane to the next line
					if *stroke != Stroke::Fading {
						if self.lanes.len() <= lane {
							self.lanes.resize(lane + 1, None);
						}
						// a line that is there already keeps the name that it has
						let in_lane = &mut self.lanes[lane];
						*in_lane = in_lane.take().or_else(|| name.clone());
					}
					name
				}
			});
		}
		NamedRow { row, names }
	}

	/// whose line goes on below a commit, where the lines of several branches can meet
	fn owner(&self, commit: &str, arriving: &[Arc<BranchLine>], is_tip: bool) -> Option<Arc<BranchLine>> {
		let tips = self.known.tips.get(commit).map(Vec::as_slice).unwrap_or_default();
		let ending = tips.iter().filter(|tip| match tip.kind {
			// these stand at any commit of a branch, and only name a line that nothing else does
			Kind::Tag | Kind::Detached => is_tip,
			// what was pushed last is no other branch than the one that goes on above it
			_ => tip.is_mine || !arriving.iter().any(|line| line.own == tip.own),
		});
		// the first of the most important ones, so that a branch that ends here goes before those from further up
		ending.chain(arriving).min_by_key(|line| Reverse(line.kind)).cloned()
	}

	/// the branches that the subject of a merge names, in the words of git and of a pull request on github
	fn merged_names(subject: &str) -> Vec<&str> {
		if let Some(request) = subject.strip_prefix("Merge pull request #") {
			let branch = request.split_once(" from ").and_then(|(_, from)| from.split_once('/'));
			return branch.map(|(_, branch)| branch.trim_end()).into_iter().collect();
		}
		let rest = subject.strip_prefix("Merge remote-tracking ").or_else(|| subject.strip_prefix("Merge "));
		let Some(rest) = rest.filter(|rest| rest.starts_with("branch")) else {
			return Vec::new();
		};
		// what it was merged into can stand in the same signs
		let (names, _) = rest.split_once(" into ").unwrap_or((rest, ""));
		names.split('\'').skip(1).step_by(2).collect()
	}
}

#[cfg(test)]
mod tests {
	use {
		super::NamedGraph,
		crate::vcs::{Branch, Commit, Edge, Head, References, RemoteBranch, Segment, Stroke, Tag, Tool, Upstream},
		std::ffi::OsString,
	};

	impl NamedGraph {
		/// what the line below each commit is called, towards its first parent and then towards the others
		fn below(&mut self, commits: &[(&str, &[&str], &str)]) -> Vec<String> {
			let rows = commits.iter().map(|(hash, parents, subject)| {
				let commit = Commit {
					hash: String::from(*hash),
					edges: parents.iter().map(|parent| Edge::Direct(String::from(*parent))).collect(),
					subject: OsString::from(subject),
					..Commit::default()
				};
				let named = self.row(&commit);
				assert_eq!(named.names.len(), named.row.segments.len());
				let lines = named.row.segments.iter().zip(&named.names);
				let out = lines.filter(|(segment, _)| matches!(segment, Segment::Out(_)));
				let out = out.map(|(_, name)| name.as_ref().map_or(String::from("?"), |name| name.called(Tool::Git)));
				out.collect::<Vec<_>>().join(" + ")
			});
			rows.collect()
		}
	}

	impl References {
		/// branches by their name and commit, where those with a remote in front are on it
		fn standing(branches: &[(&str, &str)]) -> Self {
			let mut references = Self { remotes: vec!["origin".into()], ..Self::default() };
			for (name, commit) in branches {
				let (name, commit) = (OsString::from(name), String::from(*commit));
				match name.to_string_lossy().starts_with("origin/") {
					true => references.remote_branches.push(RemoteBranch { name, commit, immutable: None, is_tracked: false }),
					false => {
						let (upstream, follows, also_at) = (None, None, None);
						let (is_head, immutable, behind, is_below) = (false, None, 0, false);
						let branch = Branch { name, commit, upstream, follows, is_head, immutable, also_at, behind, is_below };
						references.branches.push(branch);
					}
				}
			}
			references
		}

		/// the same, where the remote has main as its default and mine follows it
		fn with_default(branches: &[(&str, &str)]) -> Self {
			let mut references = Self::standing(branches);
			references.defaults = vec!["origin/main".into()];
			if let Some(main) = references.branches.iter_mut().find(|branch| branch.name == "main") {
				main.upstream = Some(Upstream { name: "origin/main".into(), ahead_behind: Some((0, 0)) });
				main.follows = Some(super::super::Place { remote: "origin".into(), branch: "refs/heads/main".into() });
			}
			references
		}
	}

	#[test]
	fn row_test_line_is_unpushed_from_each_commit_that_no_remote_has_down_to_its_parents_and_no_further() {
		let mut graph = NamedGraph::default();
		graph.set_unpushed(["m", "b"].map(String::from).into());
		let commits = [("m", vec!["b", "s"]), ("b", vec!["a"]), ("s", vec!["a"]), ("a", vec!["r"]), ("r", vec![])];
		let strokes = commits.map(|(hash, parents)| {
			let edges = parents.into_iter().map(|parent| Edge::Direct(String::from(parent))).collect();
			graph.row(&Commit { hash: String::from(hash), edges, ..Commit::default() }).row.strokes
		});
		let (pushed, unpushed) = (Stroke::Whole, Stroke::Unpushed);
		let expected = [
			vec![unpushed, unpushed],
			vec![unpushed, unpushed, unpushed],
			// what was merged is on a remote already, and only the merge is not
			vec![unpushed, unpushed, pushed],
			vec![unpushed, pushed, pushed],
			vec![pushed],
		];
		assert_eq!(strokes, expected);
	}

	#[test]
	fn row_test_main_goes_on_where_another_branch_left_it_even_if_that_one_is_further_left() {
		let commits: &[(&str, &[&str], &str)] =
			&[("t", &["f"], "on topic"), ("m", &["f"], "on main"), ("f", &["a"], "shared"), ("a", &["r"], "older")];
		let references = References::with_default(&[("topic", "t"), ("main", "m"), ("origin/main", "m")]);
		let main = "main, the default branch";
		assert_eq!(NamedGraph::of(Some(&references), None).below(commits), ["topic", main, main, main]);
		// without a remote nobody says which one is the default, but it still is the main one
		let references = References::standing(&[("topic", "t"), ("main", "m")]);
		assert_eq!(NamedGraph::of(Some(&references), None).below(commits), ["topic", "main", "main", "main"]);
	}

	#[test]
	fn row_test_gap_is_no_end_of_a_branch_and_a_line_out_of_the_list_leaves_no_name_behind() {
		let references = References::standing(&[("main", "m"), ("side", "s")]);
		let mut graph = NamedGraph::of(Some(&references), None);
		let to = |hash: &str| Edge::Indirect(String::from(hash));
		let mut names = |hash: &str, edges: Vec<Edge>| {
			let named = graph.row(&Commit { hash: String::from(hash), edges, ..Commit::default() });
			let names = named.names.iter().map(|name| name.as_ref().map_or(String::from("?"), |name| name.called(Tool::Git)));
			names.collect::<Vec<_>>()
		};
		assert_eq!(names("m", vec![to("a")]), ["main"]);
		assert_eq!(names("s", vec![Edge::Missing]), ["main", "side"]);
		assert_eq!(names("other", vec![to("a")]), ["main", "?"]);
		assert_eq!(names("a", vec![Edge::Missing]), ["main", "?", "main"]);
	}

	#[test]
	fn row_test_branch_that_others_were_built_on_has_its_line_from_its_own_commit_on() {
		let commits: &[(&str, &[&str], &str)] =
			&[("c", &["b"], ""), ("b", &["a"], ""), ("a", &["m"], ""), ("m", &["r"], ""), ("o", &["r"], "")];
		let references = References::standing(&[("second", "c"), ("first", "b"), ("main", "m"), ("old", "o")]);
		let named = NamedGraph::of(Some(&references), None).below(commits);
		assert_eq!(named, ["second", "first", "first", "main", "old"]);
		// one that stayed behind on main takes nothing from it
		let references = References::standing(&[("main", "c"), ("behind", "a")]);
		assert_eq!(NamedGraph::of(Some(&references), None).below(&commits[..4]), ["main"; 4]);
	}

	#[test]
	fn row_test_branch_and_what_was_pushed_of_it_are_one() {
		let commits: &[(&str, &[&str], &str)] = &[("b", &["a"], ""), ("a", &["r"], "")];
		let named = |branches: &[(&str, &str)]| {
			let references = References::with_default(branches);
			NamedGraph::of(Some(&references), None).below(commits)
		};
		assert_eq!(named(&[("topic", "b"), ("origin/topic", "a")]), ["topic", "topic"]);
		// what was fetched and not pulled yet is only on the remote
		assert_eq!(named(&[("origin/topic", "b"), ("topic", "a")]), ["origin/topic", "topic"]);
		let main = "main, the default branch";
		assert_eq!(named(&[("main", "b"), ("origin/main", "a")]), [main, main]);
		assert_eq!(named(&[("origin/main", "b"), ("main", "a")]), ["origin/main, the default branch", main]);
	}

	#[test]
	fn row_test_merged_line_goes_by_the_message_of_the_merge_and_by_its_branch_where_that_is_still_there() {
		let merge = |subject: &'static str, references: &References| {
			let commits: &[(&str, &[&str], &str)] =
				&[("m", &["a", "s"], subject), ("s", &["r"], "side"), ("a", &["r"], "main"), ("r", &["q"], "fork")];
			NamedGraph::of(Some(references), None).below(commits)
		};
		let main = References::standing(&[("main", "m")]);
		let gone = "a/topic, merged";
		for subject in
			["Merge branch 'a/topic'", "Merge branch 'a/topic' into 'main'", "Merge pull request #7 from me/a/topic"]
		{
			assert_eq!(merge(subject, &main), [format!("main + {gone}").as_str(), gone, "main", "main"], "{subject}");
		}
		let there = References::standing(&[("main", "m"), ("a/topic", "s")]);
		assert_eq!(merge("Merge branch 'a/topic'", &there), ["main + a/topic", "a/topic", "main", "main"]);
		let there = References::standing(&[("main", "m"), ("origin/a/topic", "s")]);
		for subject in ["Merge remote-tracking branch 'origin/a/topic'", "Merge pull request #7 from me/a/topic"] {
			assert_eq!(merge(subject, &there)[..2], ["main + origin/a/topic", "origin/a/topic"], "{subject}");
		}
		// words of my own say nothing about the branch, and neither does a commit or a tag
		for subject in ["All together now", "Merge commit 'abc'", "Merge tag 'v1'", "Merge branches 'a' and 'b'", ""] {
			assert_eq!(merge(subject, &main), ["main + ?", "?", "main", "main"], "{subject}");
		}
	}

	#[test]
	fn row_test_merge_of_several_branches_names_each_of_them() {
		let commits: &[(&str, &[&str], &str)] = &[("m", &["a", "b", "c"], "Merge branches 'one' and 'two'")];
		let references = References::standing(&[("main", "m")]);
		let named = NamedGraph::of(Some(&references), None).below(commits);
		assert_eq!(named, ["main + one, merged + two, merged"]);
	}

	#[test]
	fn row_test_tag_and_checked_out_commit_only_name_a_line_that_has_no_branch() {
		let commits: &[(&str, &[&str], &str)] = &[("b", &["a"], ""), ("a", &["r"], "")];
		let named = |mut references: References, head: &str| {
			let tag = |name: &str, commit: &str| {
				let commit = String::from(commit);
				Tag { name: name.into(), object: commit.clone(), commit, immutable: None, remotes: Vec::new() }
			};
			references.tags = vec![tag("v2", "b"), tag("v1", "a")];
			let head = Head::Detached { commit: String::from(head) };
			NamedGraph::of(Some(&references), Some(&head)).below(commits)
		};
		assert_eq!(named(References::standing(&[("topic", "b")]), "a"), ["topic", "topic"]);
		assert_eq!(named(References::default(), "a"), ["v2, a tag", "v2, a tag"]);
		let head = Head::Detached { commit: String::from("b") };
		assert_eq!(NamedGraph::of(None, Some(&head)).below(commits), ["Detached HEAD"; 2]);
	}

	#[test]
	fn row_test_names_go_on_where_a_part_of_the_list_ended() {
		let commits: &[(&str, &[&str], &str)] =
			&[("m", &["a", "s"], "Merge branch 'side'"), ("s", &["r"], ""), ("a", &["r"], ""), ("r", &["q"], "")];
		let references = References::standing(&[("main", "m")]);
		let whole = NamedGraph::of(Some(&references), None).below(commits);
		for cut in 0..commits.len() {
			let mut above = NamedGraph::of(Some(&references), None);
			let mut named = above.below(&commits[..cut]);
			named.extend(above.clone().below(&commits[cut..]));
			assert_eq!(named, whole, "{cut}");
		}
	}
}
