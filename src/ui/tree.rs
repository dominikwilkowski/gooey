/// what a line of a tree of names is
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TreeKind {
	Folder {
		is_open: bool,
	},
	/// a name itself, with its place in the list that the tree was made of
	Name(usize),
}

/// one line of a list of names that is shown as a tree, where every slash in a name opens a folder
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TreeRow {
	/// how many folders the line is inside of
	pub depth: usize,
	/// the last part of the name, which is all the line shows
	pub label: String,
	/// the whole name down to this line, which is what a folder is remembered by
	pub path: String,
	pub kind: TreeKind,
}

impl TreeRow {
	/// the lines for some names in the order they come in, without the lines inside a folder that is closed
	/// names that belong in one folder must follow each other, as they do in the order git lists them
	pub fn of(names: &[String], is_open: impl Fn(&str) -> bool) -> Vec<Self> {
		let mut rows = Vec::new();
		// the folders that the name before this one is in, each by its whole name
		let mut before = Vec::<&str>::new();
		for (index, name) in names.iter().enumerate() {
			let ends = name.match_indices('/').map(|(end, _)| &name[..end]);
			let folders = ends.collect::<Vec<_>>();
			let shared = before.iter().zip(&folders);
			let shared = shared.take_while(|(one, other)| one == other).count();
			// a line shows when every folder above it is open
			let in_sight = |depth: &usize| folders[..*depth].iter().all(|folder| is_open(folder));
			for depth in (shared..folders.len()).filter(in_sight) {
				rows.push(Self {
					depth,
					label: Self::label(folders[depth]),
					path: String::from(folders[depth]),
					kind: TreeKind::Folder { is_open: is_open(folders[depth]) },
				});
			}
			if in_sight(&folders.len()) {
				rows.push(Self {
					depth: folders.len(),
					label: Self::label(name),
					path: name.clone(),
					kind: TreeKind::Name(index),
				});
			}
			before = folders;
		}
		rows
	}

	/// whether this line is a folder around a name, however many folders are between the two
	pub fn holds(&self, name: &str) -> bool {
		matches!(self.kind, TreeKind::Folder { .. })
			&& name.strip_prefix(&self.path).is_some_and(|rest| rest.starts_with('/'))
	}

	/// whether this line is a closed folder that keeps a name out of sight
	pub fn hides(&self, name: &str) -> bool {
		self.kind == TreeKind::Folder { is_open: false } && self.holds(name)
	}

	fn label(path: &str) -> String {
		String::from(path.rsplit_once('/').map_or(path, |(_, last)| last))
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{TreeKind, TreeRow},
		crate::sandbox::Random,
	};

	impl TreeRow {
		/// the tree as lines of text: two spaces for each folder around a line, and a sign in front of a folder
		fn drawn(names: &[&str], closed: &[&str]) -> Vec<String> {
			let names = names.iter().map(|name| String::from(*name));
			let rows = Self::of(&names.collect::<Vec<_>>(), |folder| !closed.contains(&folder));
			let drawn = rows.iter().map(|row| {
				let sign = match row.kind {
					TreeKind::Folder { is_open: true } => "v ",
					TreeKind::Folder { is_open: false } => "> ",
					TreeKind::Name(_) => "",
				};
				format!("{}{sign}{}", "  ".repeat(row.depth), row.label)
			});
			drawn.collect()
		}
	}

	#[test]
	fn of_test_names_with_slashes_stand_in_folders_and_closed_folders_hide_what_is_in_them() {
		let names = ["feature/login", "feature/search/fast", "feature/search/slow", "main", "release/1"];
		assert_eq!(
			TreeRow::drawn(&names, &[]),
			["v feature", "  login", "  v search", "    fast", "    slow", "main", "v release", "  1"]
		);
		assert_eq!(
			TreeRow::drawn(&names, &["feature/search", "release"]),
			["v feature", "  login", "  > search", "main", "> release"]
		);
		// a folder inside a closed folder stays out of sight, open or not, and comes back as it was
		assert_eq!(TreeRow::drawn(&names, &["feature"]), ["> feature", "main", "v release", "  1"]);
		assert_eq!(TreeRow::drawn(&[], &[]), [""; 0]);
	}

	#[test]
	fn of_test_folder_is_remembered_by_its_whole_name_and_a_name_by_its_place() {
		let names = ["a/x/one", "b/x/two"].map(String::from);
		let rows = TreeRow::of(&names, |folder| folder != "b/x");
		let folders = rows.iter().filter_map(|row| match row.kind {
			TreeKind::Folder { is_open } => Some((row.path.as_str(), is_open)),
			TreeKind::Name(_) => None,
		});
		assert_eq!(folders.collect::<Vec<_>>(), [("a", true), ("a/x", true), ("b", true), ("b/x", false)]);
		let named = rows.iter().filter_map(|row| match row.kind {
			TreeKind::Name(index) => Some((row.path.as_str(), index)),
			TreeKind::Folder { .. } => None,
		});
		assert_eq!(named.collect::<Vec<_>>(), [("a/x/one", 0)]);
	}

	#[test]
	fn hides_test_one_closed_folder_in_sight_stands_for_a_name_that_has_no_line() {
		let names = ["fix/a/one", "fix/b", "fix-2/a", "main"].map(String::from);
		let hiding = |closed: &[&str], name: &str| {
			let rows = TreeRow::of(&names, |folder| !closed.contains(&folder));
			let hiding = rows.into_iter().filter(|row| row.hides(name));
			hiding.map(|row| row.path).collect::<Vec<_>>()
		};
		// a name with a line of its own needs no folder to stand for it
		assert_eq!(hiding(&[], "fix/a/one"), [""; 0]);
		assert_eq!(hiding(&["fix/a"], "fix/b"), [""; 0]);
		assert_eq!(hiding(&["fix", "fix-2"], "main"), [""; 0]);
		// the folder right around it, and the outer one where that is closed too
		assert_eq!(hiding(&["fix/a"], "fix/a/one"), ["fix/a"]);
		assert_eq!(hiding(&["fix/a", "fix"], "fix/a/one"), ["fix"]);
		// a folder whose name only starts alike is not the one
		assert_eq!(hiding(&["fix", "fix-2"], "fix-2/a"), ["fix-2"]);
	}

	#[test]
	fn of_test_names_that_start_alike_are_not_put_in_one_folder() {
		assert_eq!(
			TreeRow::drawn(&["fix", "fix-2/a", "fix-2/b", "fixes/a"], &[]),
			["fix", "v fix-2", "  a", "  b", "v fixes", "  a"]
		);
		// odd names that git would not give still make lines and no panic
		assert_eq!(
			TreeRow::drawn(&["/", "a//b", "caf\u{e9}/x"], &[]),
			["v ", "  ", "v a", "  v ", "    b", "v caf\u{e9}", "  x"]
		);
	}

	#[test]
	fn of_test_every_name_has_one_line_when_all_folders_are_open_whatever_the_names() {
		let mut random = Random(0x7ee);
		for _ in 0..300 {
			let count = random.next() as usize % 12;
			let mut names = (0..count)
				.map(|_| {
					let length = random.next() as usize % 8;
					String::from_utf8_lossy(&random.bytes(b"ab//c", length)).into_owned()
				})
				.collect::<Vec<_>>();
			names.sort();
			let rows = TreeRow::of(&names, |_| true);
			let named = rows.iter().filter_map(|row| match row.kind {
				TreeKind::Name(index) => Some(index),
				TreeKind::Folder { .. } => None,
			});
			assert_eq!(named.collect::<Vec<_>>(), Vec::from_iter(0..count), "{names:?}");
			// and no line stands deeper than one below the line before it
			let mut depths = rows.iter().map(|row| row.depth);
			let mut before = 0;
			assert!(
				depths.all(|depth| {
					let fits = depth <= before + 1;
					before = depth;
					fits
				}),
				"{names:?}"
			);
		}
	}
}
