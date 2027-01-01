use {
	super::branches::Line,
	crate::{
		ui::{
			sidebar::{BranchRow, Mark},
			tree::{TreeKind, TreeRow},
		},
		vcs::{Head, References, Tool},
	},
	std::{
		ffi::{OsStr, OsString},
		fmt::{self, Display, Formatter},
		rc::Rc,
	},
};

/// what stands below a heading of the sidebar, with every folder open and nothing left out
/// it is made once for each answer of git, because the sidebar asks for its lines with every picture
pub(super) struct Tree {
	pub title: &'static str,
	lines: Vec<Rc<TreeLine>>,
}

/// a line of the tree below a heading
#[derive(Clone)]
pub(super) struct TreeLine {
	pub title: &'static str,
	pub row: TreeRow,
	/// what the line stands for, which a folder only has where it is a remote
	pub branch: Option<BranchRow>,
	pub marks: Vec<Mark>,
}

/// the link below what is loose in one folder, which shows the rest of it and then only the beginning again
pub(super) struct More {
	/// the folder, by the name that this is remembered by
	pub list: String,
	/// how many more there are, and none where all of them show
	pub hidden: usize,
	pub depth: usize,
}

impl Display for More {
	fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
		match self.hidden {
			0 => formatter.write_str("Show Less"),
			hidden => write!(formatter, "Show More ({hidden})"),
		}
	}
}

impl TreeLine {
	/// whether it counts among what is loose in its folder, as no folder and no remote does
	fn is_loose(&self) -> bool {
		let is_name = matches!(self.row.kind, TreeKind::Name(_));
		is_name && self.branch.as_ref().is_some_and(BranchRow::is_loose)
	}

	/// the name that it is remembered by whether everything loose in the folder around this line shows
	fn list(&self) -> String {
		let around = self.row.path.rsplit_once('/');
		let around = around.map(|(folder, _)| format!("/{folder}"));
		format!("More/{}{}", self.title, around.unwrap_or_default())
	}
}

impl Tree {
	/// how much of what is loose in a folder shows at first
	const FIRST: usize = 4;

	pub fn all(tool: Tool, head: Option<&Head>, references: &References) -> [Self; 3] {
		let tags = references.tags.iter().map(|tag| BranchRow::tag(&tag.name, tag.is_immutable));
		let mine = match tool {
			Tool::Git => "Branches",
			Tool::Jj => "Bookmarks",
		};
		[
			Self::of(mine, BranchRow::local(head, references), &[]),
			Self::of("Tags", tags.collect(), &[]),
			Self::of("Remotes", BranchRow::remote(references), &references.remotes),
		]
	}

	fn of(title: &'static str, mut rows: Vec<BranchRow>, remotes: &[OsString]) -> Self {
		rows.sort_by_cached_key(BranchRow::order);
		let names = rows.iter().map(BranchRow::path).collect::<Vec<_>>();
		let lines = TreeRow::of(&names, |_| true).into_iter().map(|row| {
			let branch = match row.kind {
				TreeKind::Name(place) => Some(rows[place].clone()),
				TreeKind::Folder { .. } => {
					let remotes = remotes.iter();
					let alike = remotes.filter(|remote| remote.to_string_lossy() == row.path);
					References::only(alike).map(|remote| BranchRow::server(remote))
				}
			};
			let marks = branch.as_ref().map(|branch| branch.marks.clone());
			Rc::new(TreeLine { title, row, branch, marks: marks.unwrap_or_default() })
		});
		Self { title, lines: lines.collect() }
	}

	/// the lines without what is in a closed folder, where each folder shows only the beginning of what is loose in it
	/// and what has to stay in sight
	pub fn shown(
		&self,
		is_open: impl Fn(&str) -> bool,
		is_long: impl Fn(&str) -> bool,
		is_kept: impl Fn(&BranchRow) -> bool,
	) -> Vec<Line> {
		let mut lines = self.lines.iter();
		let checked_out = lines.find(|line| line.marks.contains(&Mark::Head));
		let mut shown = Vec::new();
		// how deep the closed folder stands that the next lines can be in
		let mut closed = None;
		// the folders of a folder come first, so what is loose in it stands together
		let levels =
			self.lines.chunk_by(|one, other| one.is_loose() && other.is_loose() && one.row.depth == other.row.depth);
		for level in levels {
			let line = &level[0];
			if closed.is_some_and(|depth| line.row.depth > depth) {
				continue;
			}
			closed = None;
			if line.is_loose() {
				let is_long = is_long(&line.list());
				Self::shorten(level, is_long, &is_kept, &mut shown);
				continue;
			}
			let is_closed = matches!(line.row.kind, TreeKind::Folder { .. }) && !is_open(&line.row.path);
			if !is_closed {
				shown.push(Line::Tree(Rc::clone(line)));
				continue;
			}
			closed = Some(line.row.depth);
			let mut folder = TreeLine::clone(line);
			folder.row.kind = TreeKind::Folder { is_open: false };
			// what is checked out is never out of sight, so a closed folder around it shows its pill
			if let Some(hidden) = checked_out.filter(|hidden| folder.row.hides(&hidden.row.path)) {
				folder.marks.clone_from(&hidden.marks);
				// the folder is not what the remote starts from
				folder.marks.retain(|mark| *mark != Mark::Default);
			}
			shown.push(Line::Tree(Rc::new(folder)));
		}
		shown
	}

	/// adds what is loose in one folder, with the link to the rest of it below
	fn shorten(level: &[Rc<TreeLine>], is_long: bool, is_kept: impl Fn(&BranchRow) -> bool, shown: &mut Vec<Line>) {
		// a link in the place of a single row would save nothing
		let is_cut = level.len() > Self::FIRST + 1;
		let before = shown.len();
		let lines = level.iter().enumerate().filter(|(place, line)| {
			let shows = !is_cut || is_long || *place < Self::FIRST;
			shows || line.branch.as_ref().is_some_and(&is_kept)
		});
		shown.extend(lines.map(|(_, line)| Line::Tree(Rc::clone(line))));
		let hidden = level.len() - (shown.len() - before);
		// a folder that shows all of it always has its way back
		if is_cut && (is_long || hidden > 0) {
			shown.push(Line::More(More { list: level[0].list(), hidden, depth: level[0].row.depth }));
		}
	}

	/// the names in full of what a link shows and hides
	pub fn below(&self, list: &str) -> impl Iterator<Item = &OsStr> {
		let lines = self.lines.iter().filter(move |line| line.list() == list);
		lines.filter_map(|line| Some(line.branch.as_ref()?.reference.as_os_str()))
	}
}

#[cfg(test)]
mod tests {
	use {
		super::Tree,
		crate::{sandbox::Sandbox, ui::sidebar::BranchKind, vcs::Tool},
		std::{ffi::OsStr, fs, os::unix::ffi::OsStrExt},
	};

	#[test]
	fn all_test_folder_of_two_remotes_that_look_alike_stands_for_neither_of_them() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("alike", &[("file", b"1\n")]);
		let mut config = fs::read(folder.join(".git/config")).expect("readable");
		for name in [&b"caf\xe8"[..], b"caf\xe9", b"th\xe9"] {
			config.extend([b"[remote \"", name, b"\"]\n\turl = nowhere\n"].concat());
		}
		fs::write(folder.join(".git/config"), config).expect("written");
		sandbox.look_alikes(&folder, &[("remotes/", "/main")]);
		let references = smol::block_on(sandbox.open(&folder).references()).expect("references");
		let [_, _, remotes] = Tree::all(Tool::Git, None, &references);
		let folders = remotes.lines.iter().filter(|line| line.row.depth == 0);
		let folders = folders.map(|line| {
			let remote = line.branch.as_ref().map(|branch| branch.kind.clone());
			(line.row.path.as_str(), remote)
		});
		let only = BranchKind::Server(OsStr::from_bytes(b"th\xe9").to_os_string());
		assert_eq!(folders.collect::<Vec<_>>(), [("caf\u{fffd}", None), ("th\u{fffd}", Some(only))]);
	}
}
