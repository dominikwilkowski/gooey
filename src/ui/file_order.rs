use {
	super::{file_row::FileRow, working_copy::WorkingCopy},
	crate::vcs::{FileState, FileStatus},
	gpui::{Context, Div, ParentElement, Styled, div, prelude::*, px},
	gpui_component::{ActiveTheme, Icon, Sizable, h_flex},
	gpui_kit_assets::IconName,
	std::{cmp::Ordering, path::Path},
};

/// a column of the changed files
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Column {
	Status,
	Filename,
}

/// how the changed files are ordered once a click on a column asked for it, and until then they come by name
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileOrder {
	column: Column,
	is_reversed: bool,
}

/// one file to put in order, without a status where nothing changed in it
pub type Ordered<'file> = (&'file Path, Option<&'file FileStatus>);

impl FileOrder {
	/// a click on a column sorts by it, the next one turns that around, and the third one takes it back
	fn clicked(now: Option<Self>, column: Column) -> Option<Self> {
		match now.filter(|now| now.column == column) {
			None => Some(Self { column, is_reversed: false }),
			Some(Self { is_reversed: false, .. }) => Some(Self { column, is_reversed: true }),
			Some(Self { is_reversed: true, .. }) => None,
		}
	}

	/// what needs me first comes first, then what is staged, what is staged in part and what isn't, and in each of them
	/// one letter after the other
	fn rank(file: Option<&FileStatus>) -> (u8, u8) {
		match file.map(|file| file.state) {
			Some(FileState::Conflicted(_) | FileState::InChange { is_conflicted: true, .. }) => (0, 0),
			Some(FileState::Changed { staged: Some(change), unstaged: None }) => (1, change as u8),
			Some(FileState::Changed { staged: Some(change), unstaged: Some(_) }) => (2, change as u8),
			Some(FileState::Changed { staged: None, unstaged: Some(change) }) => (3, change as u8),
			Some(FileState::InChange { change: Some(change), .. }) => (1, change as u8),
			Some(FileState::Untracked) => (4, 0),
			Some(FileState::UNCHANGED | FileState::InChange { change: None, .. }) | None => (5, 0),
		}
	}

	fn turned(self, order: Ordering) -> Ordering {
		if self.is_reversed { order.reverse() } else { order }
	}

	/// the order of two files by their whole names
	pub fn in_list(self, one: Ordered, other: Ordered) -> Ordering {
		let by_name = FileStatus::by_name(one.0).cmp(&FileStatus::by_name(other.0));
		match self.column {
			Column::Filename => self.turned(by_name),
			// the names go from a to z either way
			Column::Status => self.turned(Self::rank(one.1).cmp(&Self::rank(other.1))).then(by_name),
		}
	}

	/// the same inside of each folder, as the files of one have to stay together
	pub fn in_tree(self, one: Ordered, other: Ordered) -> Ordering {
		let by_name = FileRow::in_tree(one.0, other.0);
		if self.column == Column::Filename {
			return self.turned(by_name);
		}
		let mut names = [one.0, other.0].map(|path| path.components().peekable());
		let [mine, theirs] = &mut names;
		// the last part is the file, which can have the name of a folder beside it that took its place
		while mine.clone().nth(1).is_some() && theirs.clone().nth(1).is_some() && mine.peek() == theirs.peek() {
			mine.next();
			theirs.next();
		}
		// what is left is the file alone, or else a folder around it, which has no status and comes first
		match names.map(|name| name.count() > 1) {
			[false, false] => self.turned(Self::rank(one.1).cmp(&Self::rank(other.1))).then(by_name),
			[mine, theirs] => theirs.cmp(&mine).then(by_name),
		}
	}
}

impl WorkingCopy {
	/// the heading of a column, which a click sorts by
	fn column(&self, column: Column, cx: &Context<Self>) -> impl IntoElement + use<> {
		let name = match column {
			Column::Status => "Status",
			Column::Filename => "Filename",
		};
		let arrow = self.order.filter(|order| order.column == column).map(|order| {
			let (icon, way) = match order.is_reversed {
				false => (IconName::ChevronUp, "up"),
				true => (IconName::ChevronDown, "down"),
			};
			div().debug_selector(move || format!("sorted {name} {way}")).flex_none().child(Icon::new(icon).xsmall())
		});
		let lit = cx.theme().foreground;
		h_flex()
			.id(name)
			.debug_selector(move || format!("sort {name}"))
			.h_full()
			.gap_0p5()
			.cursor_pointer()
			.hover(move |heading| heading.text_color(lit))
			.on_click(cx.listener(move |this, _, _, cx| {
				this.order = FileOrder::clicked(this.order, column);
				this.lay_out(cx);
			}))
			.child(name)
			.children(arrow)
	}

	pub(super) fn columns(&self, letters: f32, cx: &Context<Self>) -> Div {
		let theme = cx.theme();
		h_flex()
			.flex_none()
			.h(px(22.))
			.px_2()
			.border_b_1()
			.border_color(theme.border)
			.text_xs()
			.text_color(theme.muted_foreground)
			.child(div().h_full().w(px(letters)).pl_2().child(self.column(Column::Status, cx)))
			.child(div().h_full().flex_1().child(self.column(Column::Filename, cx)))
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{Column, FileOrder},
		crate::{
			sandbox::Sandbox,
			settings::FileView,
			ui::{file_row::FileRow, main_window::Shown},
			vcs::{Change, Conflict, FileState, FileStatus},
		},
		gpui::{Modifiers, TestAppContext},
		std::{fs, path::PathBuf},
	};

	impl FileOrder {
		fn names(order: Option<Self>, view: FileView, changed: &[FileStatus], tracked: &[PathBuf]) -> Vec<String> {
			let rows = FileRow::of(view, order, changed, tracked, |_| true);
			let names = rows.iter().map(|row| match row {
				FileRow::Folder { label, .. } => format!("{label}/"),
				FileRow::File { label, .. } | FileRow::LeftOut { label, .. } => label.clone(),
			});
			names.collect()
		}
	}

	#[test]
	fn clicked_test_third_click_takes_the_order_back_and_another_column_begins_anew() {
		let first = FileOrder::clicked(None, Column::Status);
		let second = FileOrder::clicked(first, Column::Status);
		assert_eq!(first, Some(FileOrder { column: Column::Status, is_reversed: false }));
		assert_eq!(second, Some(FileOrder { column: Column::Status, is_reversed: true }));
		assert_eq!(FileOrder::clicked(second, Column::Status), None);
		let other = Some(FileOrder { column: Column::Filename, is_reversed: false });
		assert_eq!(FileOrder::clicked(second, Column::Filename), other);
	}

	#[test]
	fn in_tree_test_files_of_a_folder_stay_together_and_what_is_staged_comes_before_what_is_not() {
		let file = FileRow::file;
		let conflict = FileState::Conflicted(Conflict::BothModified);
		let changed = [
			file("B.rs", None, Some(Change::Modified)),
			file("a.rs", None, Some(Change::Deleted)),
			FileStatus { state: conflict, ..FileRow::modified("src/z.rs") },
			file("src/b.rs", Some(Change::Added), None),
			file("src/inner/new", Some(Change::Modified), None),
			FileRow::untracked("x"),
		];
		let by = |column, is_reversed, view| {
			FileOrder::names(Some(FileOrder { column, is_reversed }), view, &changed, &[PathBuf::from("src/kept")])
		};
		let (status, name, list) = (Column::Status, Column::Filename, FileView::List);
		assert_eq!(by(status, false, list), ["src/z.rs", "src/inner/new", "src/b.rs", "B.rs", "a.rs", "x"]);
		assert_eq!(by(status, true, list), ["x", "a.rs", "B.rs", "src/b.rs", "src/inner/new", "src/z.rs"]);
		assert_eq!(by(name, false, list), ["a.rs", "B.rs", "src/b.rs", "src/inner/new", "src/z.rs", "x"]);
		assert_eq!(by(name, true, list), ["x", "src/z.rs", "src/inner/new", "src/b.rs", "B.rs", "a.rs"]);
		let tree = ["src/", "inner/", "new", "z.rs", "b.rs", "B.rs", "a.rs", "x"];
		assert_eq!(by(status, false, FileView::Tree), tree);
		let tree = ["src/", "inner/", "new", "kept", "b.rs", "z.rs", "x", "a.rs", "B.rs"];
		assert_eq!(by(status, true, FileView::AllFiles), tree);
		let tree = ["x", "src/", "z.rs", "inner/", "new", "b.rs", "B.rs", "a.rs"];
		assert_eq!(by(name, true, FileView::Tree), tree);
		let rank = |staged, unstaged| FileOrder::rank(Some(&file("a", staged, unstaged)));
		let (modified, deleted) = (Some(Change::Modified), Some(Change::Deleted));
		// how far it is staged says more than the letter
		assert!(rank(deleted, None) < rank(modified, modified));
		assert!(rank(deleted, modified) < rank(None, modified));
		assert!(rank(None, deleted) < FileOrder::rank(Some(&FileRow::untracked("a"))));
	}

	#[test]
	fn column_test_click_on_a_heading_sorts_the_rows_in_sight_and_the_third_one_does_not() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("sorted");
		fs::write(folder.join("z"), "1\n").expect("written");
		sandbox.git(&folder, &["add", "z"]);
		sandbox.git(&folder, &["commit", "--message=one"]);
		fs::write(folder.join("z"), "2\n").expect("written");
		fs::write(folder.join("a"), "1\n").expect("written");
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(&sandbox, &folder, &mut app);
		let is_z_first = |shown: &mut Shown| shown.place("file z").y < shown.place("file a").y;
		for (first, arrow) in
			[(false, None), (true, Some("sorted Status up")), (false, Some("sorted Status down")), (false, None)]
		{
			assert_eq!(is_z_first(&mut shown), first, "{arrow:?}");
			for known in ["sorted Status up", "sorted Status down"] {
				assert_eq!(shown.cx.debug_bounds(known).is_some(), arrow == Some(known), "{known}");
			}
			shown.click("sort Status", Modifiers::none());
		}
	}

	#[test]
	fn in_tree_test_file_that_became_a_folder_has_one_place_among_all_the_others() {
		let changed = [
			FileRow::file("m", None, Some(Change::Deleted)),
			FileRow::untracked("m/one"),
			FileRow::modified("b"),
			FileRow::file("m.rs", Some(Change::Added), None),
			FileRow::modified("n/x"),
			FileRow::untracked("z"),
		];
		for is_reversed in [false, true] {
			let order = FileOrder { column: Column::Status, is_reversed };
			let is_first =
				|one: &FileStatus, other: &FileStatus| order.in_tree((&one.path, Some(one)), (&other.path, Some(other)));
			// a sort ends the app where three files go round in a circle, which it only notices in a longer list
			for (one, other) in changed.iter().flat_map(|one| changed.iter().map(move |other| (one, other))) {
				for third in changed.iter().filter(|third| is_first(other, third).is_lt()) {
					assert!(is_first(one, other).is_ge() || is_first(one, third).is_lt(), "{one:?} {other:?} {third:?}");
				}
			}
		}
		let order = Some(FileOrder { column: Column::Status, is_reversed: false });
		let names = FileOrder::names(order, FileView::Tree, &changed, &[]);
		assert_eq!(names, ["m/", "one", "n/", "x", "m.rs", "b", "m", "z"]);
	}
}
