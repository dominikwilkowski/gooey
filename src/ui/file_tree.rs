use {
	super::{
		CloseFolder, Gooey, OpenFolder, SelectNext, SelectPrevious,
		changeset::Changeset,
		file_row::FileRow,
		history::History,
		open_menu::OpenMenu,
		row_menu::{Outline, RowMenu},
		session::{Loaded, Refreshed, Session},
		tree::{TreeKind, TreeRow},
	},
	crate::{query::Query, vcs::Failure},
	gpui::{
		AnyElement, App, AppContext, Context, Entity, EventEmitter, FocusHandle, Hsla, IntoElement, ParentElement, Render,
		ScrollStrategy, SharedString, Styled, Subscription, Task, UniformListScrollHandle, Window, div, prelude::*, px,
		rgb, uniform_list, white,
	},
	gpui_base::ScrollBounce,
	gpui_component::{
		ActiveTheme, Icon, Sizable, h_flex,
		input::{Input, InputEvent, InputState},
		menu::PopupMenu,
		scroll::ScrollableElement,
		v_flex,
	},
	gpui_kit_assets::IconName,
	smol::channel::{self, Receiver, Sender},
	std::{
		collections::BTreeSet,
		ops::Range,
		path::{Path, PathBuf},
		sync::Arc,
		time::Duration,
	},
};

/// the files that a tree is made of, in the order of the tree, each with its name as text
#[derive(Default)]
struct Listing {
	files: Vec<PathBuf>,
	names: Vec<String>,
}

impl Listing {
	fn of(mut files: Vec<PathBuf>) -> Self {
		files.sort_by(|one, other| FileRow::in_tree(one, other));
		let names = files.iter().map(|file| file.to_string_lossy());
		Self { names: names.map(String::from).collect(), files }
	}

	/// the lines of the tree, or while something is looked for every file that is found, the closest one first
	fn rows(&self, words: &str, open: &BTreeSet<String>) -> Vec<TreeRow> {
		if words.is_empty() {
			return TreeRow::of(&self.names, |folder| open.contains(folder));
		}
		let found = Query::new(words).closest_files(self.names.iter().map(String::as_str));
		found.into_iter().map(|index| self.row(index)).collect()
	}

	/// the line of one file without its folders
	fn row(&self, index: usize) -> TreeRow {
		TreeRow { depth: 0, label: self.names[index].clone(), path: self.names[index].clone(), kind: TreeKind::Name(index) }
	}
}

/// a file was picked, or what stands under the name of the picked one was read anew, which can be nothing
pub struct Picked {
	pub name: String,
	pub file: Option<PathBuf>,
	/// what was looked for and found in the file, where it was picked for that
	pub words: Option<String>,
}

impl EventEmitter<Picked> for FileTree {}

/// the files could not be read, so nobody knows what stands under the name of the picked one
pub struct Unlisted;

impl EventEmitter<Unlisted> for FileTree {}

/// the files of a commit or of the working copy in their folders, with a field that finds one by its letters, and
/// below those the ones that have the words in what they hold
pub struct FileTree {
	session: Entity<Session>,
	/// the commit whose files these are, and nothing for the working copy
	commit: Option<String>,
	/// whether a file has the menu that the changed files of a commit have
	pub has_menu: bool,
	listing: Loaded<Arc<Listing>>,
	words: Entity<InputState>,
	/// the folders that are open, each by its whole name
	open: BTreeSet<String>,
	rows: Vec<TreeRow>,
	/// the files the lines were made of, which are not the newest ones while new lines are worked out
	made_of: Arc<Listing>,
	/// the files that have the words in them, which stand under a heading below the lines, and nothing where there is
	/// too little to look for
	holding: Option<Loaded<Listing>>,
	/// whether the line that the arrow keys go on from is one of those, as a file can stand in both places
	is_below: bool,
	/// the picked file, which stays picked in another commit
	/// not by its name as text, because names that are no text can look alike
	picked: Option<PathBuf>,
	/// the name of the line that the arrow keys go on from, which can be a folder
	at: Option<String>,
	scroll: UniformListScrollHandle,
	focus: FocusHandle,
	reading: Option<Task<()>>,
	laying: Option<Task<()>>,
	/// looks into the files, which ends git too when it is dropped
	searching: Option<Task<()>>,
	/// goes to the first hit after return, which a refresh in the meantime doesn't call off
	returning: Option<Task<()>>,
	/// tells it that the lines or what git found came in
	came_in: (Sender<()>, Receiver<()>),
	/// whether the files were read anew while git looked into them
	is_behind: bool,
	_subscriptions: [Subscription; 2],
}

impl FileTree {
	const ROW: f32 = 26.;
	/// how long nothing is typed before git looks into the files
	const PAUSE: Duration = Duration::from_millis(250);
	/// nearly every file has any one letter
	const LETTERS: usize = 2;

	pub fn new(session: Entity<Session>, window: &mut Window, cx: &mut Context<Self>) -> Self {
		let words = cx.new(|cx| InputState::new(window, cx).placeholder("Search Files"));
		Self {
			_subscriptions: [
				cx.subscribe_in(&words, window, Self::typed),
				// a commit never changes, and the working copy does
				// without a status nothing of the repository is read, as while it waits for my word about its programs
				cx.subscribe(&session, |this, session, _: &Refreshed, cx| {
					if this.commit.is_none() && session.read(cx).status.ready().is_some() {
						// only until the first lines are there, because later somebody may have scrolled away
						this.read(this.rows.is_empty(), cx);
					}
				}),
			],
			session,
			commit: None,
			has_menu: false,
			listing: Loaded::Loading,
			words,
			open: BTreeSet::new(),
			rows: Vec::new(),
			made_of: Arc::default(),
			holding: None,
			is_below: false,
			picked: None,
			at: None,
			scroll: UniformListScrollHandle::new(),
			focus: cx.focus_handle().tab_stop(true),
			reading: None,
			laying: None,
			searching: None,
			returning: None,
			came_in: channel::bounded(1),
			is_behind: false,
		}
	}

	pub fn focus(&self, window: &mut Window, cx: &mut App) {
		self.focus.focus(window, cx);
	}

	/// shows the files of a commit or of the working copy, with one of them picked, or the one that was picked before
	pub fn show(&mut self, commit: Option<String>, file: Option<&Path>, cx: &mut Context<Self>) {
		if self.commit != commit {
			// what another commit has in its files says nothing about this one
			(self.holding, self.searching, self.returning) = (None, None, None);
		}
		self.commit = commit;
		if let Some(file) = file {
			self.reveal(file.to_path_buf());
		}
		self.read(true, cx);
	}

	/// makes a file the picked one and opens every folder around it
	fn reveal(&mut self, file: PathBuf) {
		let name = file.to_string_lossy();
		let folders = name.match_indices('/');
		self.open.extend(folders.map(|(end, _)| String::from(&name[..end])));
		self.at = Some(name.into_owned());
		self.picked = Some(file);
		self.is_below = false;
	}

	/// reads the files, and brings the picked one into sight if the list follows it
	fn read(&mut self, follows: bool, cx: &mut Context<Self>) {
		let repository = self.session.read(cx).repository.clone();
		let commit = self.commit.clone();
		self.reading = Some(cx.spawn(async move |this, cx| {
			let read = async move {
				let files = repository.files_of(commit.as_deref()).await?;
				// a long list takes long enough to sort that it must not happen where the window is drawn
				Ok::<_, Failure>(Arc::new(Listing::of(files)))
			};
			let listing = cx.background_spawn(read).await;
			// the view may be gone by the time git answers
			this
				.update(cx, |this, cx| {
					this.listing = listing.into();
					match (&this.listing, &this.picked) {
						(Loaded::Ready(listing), Some(file)) => {
							let place = listing.files.binary_search_by(|listed| FileRow::in_tree(listed, file));
							cx.emit(Picked {
								name: file.to_string_lossy().into_owned(),
								file: place.is_ok().then(|| file.clone()),
								words: None,
							});
						}
						(Loaded::Failed(_), _) => cx.emit(Unlisted),
						_ => {}
					}
					this.lay_out(follows, cx);
					match this.searching {
						// one that starts over for every change would never end while something keeps writing
						Some(_) => this.is_behind = true,
						None => this.look_into(cx),
					}
				})
				.ok();
		}));
		cx.notify();
	}

	/// has git look for the words in the files once nothing more is typed for a moment
	/// what it found for the same words before stays until then
	fn look_into(&mut self, cx: &mut Context<Self>) {
		self.is_behind = false;
		let words = self.words.read(cx).value();
		if words.trim().chars().count() < Self::LETTERS {
			(self.holding, self.searching) = (None, None);
			return;
		}
		self.holding.get_or_insert(Loaded::Loading);
		let repository = self.session.read(cx).repository.clone();
		let (query, commit) = (Query::new(&words), self.commit.clone());
		self.searching = Some(cx.spawn(async move |this, cx| {
			cx.background_executor().timer(Self::PAUSE).await;
			let found = cx.background_spawn(async move {
				let found = repository.files_holding(&query, commit.as_deref()).await;
				found.map(Listing::of)
			});
			let found = found.await;
			this
				.update(cx, |this, cx| {
					(this.holding, this.searching) = (Some(found.into()), None);
					this.came_in.0.try_send(()).ok();
					if this.is_behind {
						this.look_into(cx);
					}
					cx.notify();
				})
				.ok();
		}));
	}

	/// what stands between the files with the words in their names and the ones with the words in them, and why git
	/// could not look for those
	fn heading(&self) -> Option<(&'static str, Option<String>)> {
		match self.holding.as_ref()? {
			Loaded::Loading => Some(("Searching in files\u{2026}", None)),
			Loaded::Failed(error) => Some(("Couldn't search in files", Some(error.to_string()))),
			Loaded::Ready(found) if found.files.is_empty() => None,
			Loaded::Ready(_) => Some(("In files", None)),
		}
	}

	/// the files that have the words in them
	fn below(&self) -> Option<&Listing> {
		self.holding.as_ref()?.ready()
	}

	/// how many lines there are, with the heading and what is below it
	fn count(&self) -> usize {
		let below = self.below().map_or(0, |below| below.files.len());
		self.rows.len() + usize::from(self.heading().is_some()) + below
	}

	/// a line, with the file that it leads to unless it is a folder, and nothing for the heading
	fn at(&self, index: usize) -> Option<(TreeRow, Option<PathBuf>)> {
		if let Some(row) = self.rows.get(index) {
			let file = match row.kind {
				TreeKind::Name(place) => self.made_of.files.get(place).cloned(),
				TreeKind::Folder { .. } => None,
			};
			return Some((row.clone(), file));
		}
		let place = index.checked_sub(self.rows.len() + 1)?;
		let below = self.below()?;
		let file = below.files.get(place)?.clone();
		Some((below.row(place), Some(file)))
	}

	/// works out the lines away from the window, because a repository can have a hundred thousand files
	fn lay_out(&mut self, follows: bool, cx: &mut Context<Self>) {
		cx.notify();
		let Loaded::Ready(listing) = &self.listing else {
			return;
		};
		let (listing, open) = (Arc::clone(listing), self.open.clone());
		let words = self.words.read(cx).value();
		let rows = cx.background_spawn(async move {
			let rows = listing.rows(words.trim(), &open);
			(listing, rows)
		});
		self.laying = Some(cx.spawn(async move |this, cx| {
			let rows = rows.await;
			this
				.update(cx, |this, cx| {
					(this.made_of, this.rows) = rows;
					this.laying = None;
					this.came_in.0.try_send(()).ok();
					if follows && let Some(place) = this.place() {
						this.scroll.scroll_to_item(place, ScrollStrategy::Nearest);
					}
					cx.notify();
				})
				.ok();
		}));
	}

	fn typed(&mut self, _: &Entity<InputState>, event: &InputEvent, window: &mut Window, cx: &mut Context<Self>) {
		match event {
			InputEvent::Change => {
				self.scroll.scroll_to_item(0, ScrollStrategy::Top);
				(self.holding, self.returning, self.is_below) = (None, None, false);
				self.look_into(cx);
				self.lay_out(self.words.read(cx).value().is_empty(), cx);
			}
			// return goes to what was found, where the arrow keys go on
			InputEvent::PressEnter { .. } => {
				let came_in = self.came_in.1.clone();
				self.returning = Some(cx.spawn_in(window, async move |this, cx| {
					while this.read_with(cx, |this, _| this.is_on_its_way()).unwrap_or_default() {
						came_in.recv().await.ok();
					}
					this
						.update_in(cx, |this, window, cx| {
							if !this.words.read(cx).value().trim().is_empty() {
								// the heading leads nowhere
								this.pick(usize::from(this.rows.is_empty()), cx);
							}
							this.focus(window, cx);
						})
						.ok();
				}));
			}
			_ => {}
		}
	}

	/// whether the first hit isn't known yet
	fn is_on_its_way(&self) -> bool {
		// without a name that fits it is a file that git still looks for
		let is_looked_for = self.rows.is_empty() && matches!(self.holding, Some(Loaded::Loading));
		// the lines of the last letters can still be worked out
		self.laying.is_some() || is_looked_for
	}

	/// where the line that the arrow keys go on from stands, unless it is out of sight
	fn place(&self) -> Option<usize> {
		if self.is_below {
			let mut files = self.below()?.files.iter();
			let place = files.position(|file| Some(file) == self.picked.as_ref())?;
			return Some(self.rows.len() + 1 + place);
		}
		self.rows.iter().position(|row| {
			self.at.as_ref() == Some(&row.path)
				&& match row.kind {
					TreeKind::Folder { .. } => true,
					TreeKind::Name(place) => self.made_of.files.get(place) == self.picked.as_ref(),
				}
		})
	}

	/// goes to a line, and shows the file where it is one
	fn pick(&mut self, index: usize, cx: &mut Context<Self>) {
		// the list can be shorter than when the line was drawn
		let Some((row, file)) = self.at(index) else {
			return;
		};
		self.scroll.scroll_to_item(index, ScrollStrategy::Nearest);
		cx.notify();
		let Some(file) = file else {
			(self.at, self.is_below) = (Some(row.path), false);
			return;
		};
		self.reveal(file.clone());
		self.is_below = index >= self.rows.len();
		let words = self.is_below.then(|| {
			// one place has to have all of it, so of several words the one that says the most
			let query = Query::new(&self.words.read(cx).value());
			let longest = query.words().max_by_key(|word| word.chars().count());
			longest.map(String::from)
		});
		cx.emit(Picked { name: row.path, file: Some(file), words: words.flatten() });
	}

	fn click(&mut self, index: usize, cx: &mut Context<Self>) {
		self.pick(index, cx);
		self.toggle(index, None, cx);
	}

	/// opens or closes the folder of a line, or only the one of the two that is wanted, and says whether it did
	fn toggle(&mut self, index: usize, wanted: Option<bool>, cx: &mut Context<Self>) -> bool {
		let Some(row) = self.rows.get(index) else {
			return false;
		};
		// asked here and not of the line, which a second click finds as the first one did
		let is_open = self.open.contains(&row.path);
		if matches!(row.kind, TreeKind::Name(_)) || wanted == Some(is_open) {
			return false;
		}
		match is_open {
			true => self.open.remove(&row.path),
			false => self.open.insert(row.path.clone()),
		};
		self.lay_out(false, cx);
		true
	}

	fn select_neighbor(&mut self, forward: bool, cx: &mut Context<Self>) {
		let count = self.count();
		let mut next = History::neighbor(self.place(), count, forward);
		if next == Some(self.rows.len()) {
			// over the heading
			next = History::neighbor(next, count, forward);
		}
		if let Some(next) = next {
			self.pick(next, cx);
		}
	}

	/// closes the folder of the line, or goes to the folder around it, as every tree on a mac does
	fn close_folder(&mut self, cx: &mut Context<Self>) {
		let Some(place) = self.place().filter(|place| *place < self.rows.len()) else {
			return;
		};
		if !self.toggle(place, Some(false), cx) {
			let depth = self.rows[place].depth;
			let mut around = self.rows[..place].iter();
			if let Some(around) = around.rposition(|row| row.depth < depth) {
				self.pick(around, cx);
			}
		}
	}

	fn row(&self, index: usize, picked: Option<usize>, cx: &Context<Self>) -> Option<AnyElement> {
		let theme = cx.theme();
		if index == self.rows.len()
			&& let Some((words, hint)) = self.heading()
		{
			let heading = h_flex()
				.debug_selector(|| String::from("tree heading"))
				.id("heading")
				.h(px(Self::ROW))
				.px_2()
				.text_xs()
				.text_color(theme.muted_foreground)
				.when(index > 0, |heading| heading.border_t_1().border_color(theme.border))
				.child(div().truncate().child(words))
				.when_some(hint, |heading, hint| heading.tooltip(OpenMenu::hint(hint)));
			return Some(heading.into_any_element());
		}
		let (row, file) = self.at(index)?;
		let selected = picked == Some(index);
		let quiet = match selected {
			true => white(),
			false => theme.muted_foreground,
		};
		let (arrow, icon) = match row.kind {
			TreeKind::Folder { is_open: true } => (Some(IconName::ChevronDown), IconName::Folder),
			TreeKind::Folder { is_open: false } => (Some(IconName::ChevronRight), IconName::Folder),
			TreeKind::Name(_) => (None, IconName::File),
		};
		let arrow = arrow.map(|arrow| Icon::new(arrow).xsmall().text_color(quiet));
		let meant = file.zip(self.commit.clone()).filter(|_| self.has_menu);
		let line = h_flex()
			.debug_selector(|| format!("tree {index}"))
			.id(index)
			.h(px(Self::ROW))
			.w_full()
			.pl(px(8. + 14. * row.depth as f32))
			.pr_2()
			.gap_1()
			.when(selected, |line| line.bg(rgb(Gooey::SELECTED)).text_color(white()))
			.when(!selected, |line| line.hover(|line| line.bg(Gooey::hovered(cx))))
			.on_click(cx.listener(move |this, _, window, cx| {
				this.focus(window, cx);
				this.click(index, cx);
			}))
			.child(div().flex_none().w(px(12.)).children(arrow))
			.child(Icon::new(icon).small().text_color(quiet))
			.child(div().truncate().child(FileRow::one_line(&row.label)));
		Some(match meant {
			Some((file, commit)) => {
				let session = self.session.clone();
				let about = (SharedString::from(row.path), index);
				let menu = move |menu, _: &mut Window, cx: &mut Context<PopupMenu>| {
					Changeset::menu(menu, Some(file.clone()), commit.clone(), session.clone(), cx)
				};
				RowMenu::new(line, about, Outline::Square, menu).into_any_element()
			}
			None => line.into_any_element(),
		})
	}
}

impl Render for FileTree {
	fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
		let theme = cx.theme();
		let message = |text: String, color: Hsla| div().p_3().text_color(color).child(text).into_any_element();
		let content = match &self.listing {
			Loaded::Loading => message(String::from("Loading files\u{2026}"), theme.muted_foreground),
			Loaded::Failed(error) => message(error.to_string(), theme.danger),
			Loaded::Ready(listing) if self.count() == 0 && Arc::ptr_eq(listing, &self.made_of) => {
				message(String::from("No files"), theme.muted_foreground)
			}
			Loaded::Ready(_) => {
				let rows = cx.processor(|this: &mut Self, range: Range<usize>, _: &mut Window, cx: &mut Context<Self>| {
					let picked = this.place();
					range.filter_map(|index| this.row(index, picked, cx)).collect::<Vec<_>>()
				});
				let rows =
					uniform_list("files", Gooey::with_room(self.count(), Self::ROW), rows).track_scroll(&self.scroll).size_full();
				ScrollBounce::new("bounce", &self.scroll, rows).into_any_element()
			}
		};
		let search = Icon::new(IconName::Search).xsmall().text_color(theme.muted_foreground);
		let search = Input::new(&self.words).small().prefix(search).cleanable(true);
		let list = div()
			.id("file-tree")
			.key_context("Tree")
			.track_focus(&self.focus)
			.on_action(cx.listener(|this, _: &SelectNext, _, cx| this.select_neighbor(true, cx)))
			.on_action(cx.listener(|this, _: &SelectPrevious, _, cx| this.select_neighbor(false, cx)))
			.on_action(cx.listener(|this, _: &OpenFolder, _, cx| {
				if let Some(place) = this.place() {
					this.toggle(place, Some(true), cx);
				}
			}))
			.on_action(cx.listener(|this, _: &CloseFolder, _, cx| this.close_folder(cx)))
			.relative()
			.flex_1()
			.min_h_0()
			.child(content)
			.vertical_scrollbar(&self.scroll);
		v_flex()
			.size_full()
			.border_r_1()
			.border_color(theme.border)
			.child(h_flex().flex_none().h(px(32.)).px_2().border_b_1().border_color(theme.border).child(search))
			.child(list)
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{FileTree, Listing, Loaded, Picked},
		crate::{
			command::{Effect, Invocation},
			sandbox::Sandbox,
			ui::{
				session::{Refreshed, Session},
				tree::TreeKind,
			},
		},
		gpui::{App, AppContext, Entity, ScrollStrategy, TestAppContext, VisualTestContext, Window, px, size},
		gpui_component::{Root, input::InputEvent},
		std::{
			cell::RefCell,
			collections::BTreeSet,
			ffi::OsStr,
			fs,
			os::unix::ffi::OsStrExt,
			path::{Path, PathBuf},
			rc::Rc,
			thread,
			time::{Duration, Instant},
		},
	};

	impl Listing {
		fn named(names: &[&str]) -> Self {
			Self::of(names.iter().map(PathBuf::from).collect())
		}

		fn found(&self, words: &str) -> Vec<String> {
			let rows = self.rows(words, &BTreeSet::new());
			rows.into_iter().map(|row| row.label).collect()
		}
	}

	impl FileTree {
		fn labels(&self) -> Vec<&str> {
			self.rows.iter().map(|row| &row.label[..]).collect()
		}

		/// waits until the lines on screen are what is expected, because git answers in its own time
		fn becomes(view: &Entity<Self>, cx: &mut VisualTestContext, expected: &[&str]) {
			let began = Instant::now();
			loop {
				cx.run_until_parked();
				let is_there = view.read_with(cx, |view, _| view.labels() == expected);
				if is_there {
					return;
				}
				view.read_with(cx, |view, _| {
					let is_late = began.elapsed() > Duration::from_secs(20);
					assert!(!is_late, "{:?} is not {expected:?}", view.labels());
				});
				thread::sleep(Duration::from_millis(5));
			}
		}
	}

	#[test]
	fn rows_test_letters_find_a_file_only_in_their_order_and_the_closest_one_comes_first() {
		let listing = Listing::named(&[
			"docs/maintenance/guide",
			"m/a/i/n",
			"src/domain.rs",
			"src/main.rs",
			"src/Main",
			"nothing",
			"niam",
		]);
		assert_eq!(
			listing.found("main"),
			["src/Main", "src/main.rs", "src/domain.rs", "docs/maintenance/guide", "m/a/i/n",]
		);
		// letters of folders count too, and the case never does
		assert_eq!(listing.found("SRC/MRS"), ["src/main.rs", "src/domain.rs"]);
		assert_eq!(listing.found("xyz"), [""; 0]);
		// letters outside of ascii, and a sign that means something in other searches
		let odd = Listing::named(&["\u{dc}bung.txt", "a.b", "a*b"]);
		assert_eq!(odd.found("\u{fc}b"), ["\u{dc}bung.txt"]);
		assert_eq!(odd.found("a*"), ["a*b"]);
		assert_eq!(odd.found("a."), ["a.b"]);
	}

	#[test]
	fn rows_test_line_leads_to_the_file_whose_name_it_shows() {
		// in the order of git, which is not the one of the tree
		let listing = Listing::named(&["B", "a/x", "a.b", "b/y", "c"]);
		let open = BTreeSet::from([String::from("a"), String::from("b")]);
		for words in ["", "y", "b"] {
			let rows = listing.rows(words, &open);
			let files = rows.iter().filter_map(|row| match row.kind {
				TreeKind::Name(place) => Some((&row.path[..], &listing.files[place])),
				TreeKind::Folder { .. } => None,
			});
			let files = files.collect::<Vec<_>>();
			assert!(!files.is_empty());
			for (shown, file) in files {
				assert_eq!(Path::new(shown), file, "{words}");
			}
		}
		assert_eq!(listing.rows("", &BTreeSet::new()).len(), 5);
	}

	#[test]
	fn rows_test_a_hundred_thousand_files_are_laid_out_and_searched_without_delay() {
		let names = (0..100_000).map(|file| format!("folder {}/sub/file {file}.rs", file % 700));
		let names = names.collect::<Vec<_>>();
		let names = names.iter().map(String::as_str).collect::<Vec<_>>();
		let started = Instant::now();
		let listing = Listing::named(&names);
		assert_eq!(listing.rows("", &BTreeSet::new()).len(), 700);
		let found = listing.found("f99999rs");
		assert_eq!(found[0], "folder 599/sub/file 99999.rs");
		assert_eq!(listing.found("file 99999"), ["folder 599/sub/file 99999.rs"]);
		assert!(started.elapsed().as_secs() < 15, "{:?}", started.elapsed());
	}

	#[test]
	fn show_test_folders_of_the_file_are_open_and_the_keys_walk_and_open_the_others() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("tree");
		for name in ["a/deep", "b"] {
			fs::create_dir_all(folder.join(name)).expect("a folder");
		}
		for name in ["a/deep/one", "a/two", "b/three"] {
			fs::write(folder.join(name), "1\n").expect("written");
		}
		sandbox.commit(&folder, "four", "1\n");
		let commit = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		sandbox.git(&folder, &["rm", "--quiet", "a/deep/one"]);
		let mut cx = TestAppContext::single();
		cx.executor().allow_parking();
		cx.update(gpui_component::init);
		let repository = sandbox.open(&folder);
		let session = cx.update(|cx| cx.new(|cx| Session::new(repository, cx)));
		let cx = cx.add_empty_window();
		let view = cx.update(|window, cx| cx.new(|cx| FileTree::new(session.clone(), window, cx)));
		let picked = Rc::new(RefCell::new(Vec::new()));
		let heard = Rc::clone(&picked);
		let _heard = cx.update(|_, cx| {
			cx.subscribe(&view, move |_, picked: &Picked, _| {
				let place = (picked.name.clone(), picked.file.is_some());
				heard.borrow_mut().push(place);
			})
		});
		let file = Some(Path::new("a/deep/one"));
		view.update(cx, |view, cx| view.show(Some(commit), file, cx));
		FileTree::becomes(&view, cx, &["a", "deep", "one", "two", "b", "four"]);
		// down onto a file shows it, and onto a folder only goes there
		view.update(cx, |view, cx| view.select_neighbor(true, cx));
		view.update(cx, |view, cx| view.select_neighbor(true, cx));
		assert_eq!(picked.take(), [(String::from("a/deep/one"), true), (String::from("a/two"), true)]);
		view.update(cx, |view, cx| view.toggle(4, Some(true), cx));
		FileTree::becomes(&view, cx, &["a", "deep", "one", "two", "b", "three", "four"]);
		// left closes a folder, and where there is nothing to close it goes to the one around
		view.update(cx, |view, cx| view.close_folder(cx));
		FileTree::becomes(&view, cx, &["a", "deep", "one", "two", "b", "four"]);
		view.update(cx, |view, cx| view.pick(2, cx));
		view.update(cx, |view, cx| view.close_folder(cx));
		assert_eq!(view.read_with(cx, |view, _| view.at.clone()), Some(String::from("a/deep")));
		view.update(cx, |view, cx| view.close_folder(cx));
		FileTree::becomes(&view, cx, &["a", "deep", "two", "b", "four"]);
		// a line that is not there any more leads nowhere
		view.update(cx, |view, cx| view.click(99, cx));
		picked.take();
		// the working copy has the file no longer, and what was picked stays picked and says so
		view.update(cx, |view, cx| view.show(None, None, cx));
		FileTree::becomes(&view, cx, &["a", "two", "b", "four"]);
		assert_eq!(picked.take(), [(String::from("a/deep/one"), false)]);
	}

	#[test]
	fn read_test_working_copy_is_read_again_after_a_refresh_and_a_commit_is_not() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("again", &[("one", b"1\n")]);
		let commit = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		let mut cx = TestAppContext::single();
		cx.executor().allow_parking();
		cx.update(gpui_component::init);
		let repository = sandbox.open(&folder);
		let session = cx.update(|cx| cx.new(|cx| Session::new(repository, cx)));
		let cx = cx.add_empty_window();
		let new =
			|cx: &mut VisualTestContext| cx.update(|window, cx| cx.new(|cx| FileTree::new(session.clone(), window, cx)));
		let (copy, old) = (new(cx), new(cx));
		copy.update(cx, |view, cx| view.show(None, None, cx));
		old.update(cx, |view, cx| view.show(Some(commit), None, cx));
		FileTree::becomes(&copy, cx, &["one"]);
		FileTree::becomes(&old, cx, &["one"]);
		sandbox.commit(&folder, "two", "2\n");
		session.update(cx, |session, cx| session.refresh(cx));
		FileTree::becomes(&copy, cx, &["one", "two"]);
		FileTree::becomes(&old, cx, &["one"]);
		// nothing that is no commit is mistaken for an empty one
		old.update(cx, |view, cx| view.show(Some("0".repeat(40)), None, cx));
		let began = Instant::now();
		while !old.read_with(cx, |view, _| matches!(view.listing, Loaded::Failed(_))) {
			assert!(began.elapsed() < Duration::from_secs(20), "never said");
			cx.run_until_parked();
			thread::sleep(Duration::from_millis(5));
		}
	}

	#[test]
	fn read_test_refresh_leaves_the_list_where_it_was_scrolled_to() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("long");
		let names = (0..300).map(|file| format!("file {file:03}"));
		let mut names = names.collect::<Vec<_>>();
		for name in &names {
			fs::write(folder.join(name), "1\n").expect("written");
		}
		sandbox.git(&folder, &["add", "--all"]);
		let mut cx = TestAppContext::single();
		cx.executor().allow_parking();
		cx.update(gpui_component::init);
		let repository = sandbox.open(&folder);
		let session = cx.update(|cx| cx.new(|cx| Session::new(repository, cx)));
		let began = Instant::now();
		while !session.read_with(&cx, |session, _| session.status.ready().is_some()) {
			assert!(began.elapsed() < Duration::from_secs(20), "never there");
			cx.run_until_parked();
			thread::sleep(Duration::from_millis(5));
		}
		let mut tree = None;
		let window = cx.open_window(size(px(300.), px(400.)), |window, cx| {
			let view = cx.new(|cx| FileTree::new(session.clone(), window, cx));
			view.update(cx, |view, cx| {
				view.show(None, Some(Path::new("file 250")), cx);
				// a refresh that comes before the first answer takes nothing away from it
				view.session.update(cx, |_, cx| cx.emit(Refreshed));
			});
			tree = Some(view.clone());
			Root::new(view, window, cx)
		});
		let view = tree.expect("a view");
		let cx = &mut VisualTestContext::from_window(window.into(), &cx);
		let offset = |cx: &mut VisualTestContext| {
			cx.run_until_parked();
			view.read_with(cx, |view, _| view.scroll.0.borrow().base_handle.offset().y)
		};
		let becomes = |cx: &mut VisualTestContext, names: &[String]| {
			let names = names.iter().map(String::as_str).collect::<Vec<_>>();
			FileTree::becomes(&view, cx, &names);
		};
		becomes(cx, &names);
		let at_the_file = offset(cx);
		assert!(at_the_file < px(-200. * FileTree::ROW), "{at_the_file:?}");
		view.update(cx, |view, cx| {
			view.scroll.scroll_to_item(100, ScrollStrategy::Top);
			cx.notify();
		});
		assert_eq!(offset(cx), px(-100. * FileTree::ROW));
		sandbox.commit(&folder, "last", "1\n");
		names.push(String::from("last"));
		session.update(cx, |session, cx| session.refresh(cx));
		becomes(cx, &names);
		assert_eq!(offset(cx), px(-100. * FileTree::ROW));
	}

	#[test]
	fn typed_test_return_opens_what_was_looked_for_and_not_what_is_still_on_screen() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("quick", &[("aaa", b"1\n"), ("two", b"2\n")]);
		let mut cx = TestAppContext::single();
		cx.executor().allow_parking();
		cx.update(gpui_component::init);
		let repository = sandbox.open(&folder);
		let session = cx.update(|cx| cx.new(|cx| Session::new(repository, cx)));
		let cx = cx.add_empty_window();
		let view = cx.update(|window, cx| cx.new(|cx| FileTree::new(session, window, cx)));
		view.update(cx, |view, cx| view.show(None, None, cx));
		FileTree::becomes(&view, cx, &["aaa", "two"]);
		let words = view.read_with(cx, |view, _| view.words.clone());
		// both at once, so nothing in the background has run in between
		cx.update(|window, cx| {
			words.update(cx, |words, cx| {
				words.replace("two", window, cx);
				cx.emit(InputEvent::PressEnter { secondary: false, shift: false });
			});
		});
		cx.run_until_parked();
		let picked = view.read_with(cx, |view, _| view.picked.clone());
		assert_eq!(picked.as_deref(), Some(Path::new("two")));
		assert!(cx.update(|window, cx| view.read(cx).focus.is_focused(window)));
	}

	#[test]
	fn typed_test_return_in_an_empty_field_leaves_the_picked_file() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("quick", &[("aaa", b"1\n"), ("two", b"2\n")]);
		let mut cx = TestAppContext::single();
		cx.executor().allow_parking();
		cx.update(gpui_component::init);
		let repository = sandbox.open(&folder);
		let session = cx.update(|cx| cx.new(|cx| Session::new(repository, cx)));
		let cx = cx.add_empty_window();
		let view = cx.update(|window, cx| cx.new(|cx| FileTree::new(session, window, cx)));
		view.update(cx, |view, cx| view.show(None, Some(Path::new("two")), cx));
		FileTree::becomes(&view, cx, &["aaa", "two"]);
		let words = view.read_with(cx, |view, _| view.words.clone());
		// nothing was looked for, so there is no first hit to go to
		cx.update(|_, cx| {
			words.update(cx, |_, cx| {
				cx.emit(InputEvent::PressEnter { secondary: false, shift: false });
			});
		});
		cx.run_until_parked();
		let picked = view.read_with(cx, |view, _| view.picked.clone());
		assert_eq!(picked.as_deref(), Some(Path::new("two")));
		assert!(cx.update(|window, cx| view.read(cx).focus.is_focused(window)));
	}

	impl FileTree {
		pub fn look_for(&self, words: &'static str, window: &mut Window, cx: &mut App) {
			self.words.update(cx, |field, cx| {
				field.select_all(window, cx);
				field.replace(words, window, cx);
			});
		}

		/// every line from top to bottom, with a dash before the heading
		fn drawn(&self) -> Vec<String> {
			let lines = (0..self.count()).map(|index| match self.at(index) {
				Some((row, _)) => row.label,
				None => format!("- {}", self.heading().map_or("", |(words, _)| words)),
			});
			lines.collect()
		}

		pub fn is_drawn(view: &Entity<Self>, cx: &mut VisualTestContext, expected: &[&str]) {
			let began = Instant::now();
			loop {
				// what waits for the end of the typing
				cx.executor().advance_clock(Self::PAUSE);
				cx.run_until_parked();
				let drawn = view.read_with(cx, |view, _| view.drawn());
				if drawn == expected {
					return;
				}
				let is_late = began.elapsed() > Duration::from_secs(20);
				assert!(!is_late, "{drawn:?} is not {expected:?}");
				thread::sleep(Duration::from_millis(5));
			}
		}

		fn write(view: &Entity<Self>, words: &'static str, cx: &mut VisualTestContext) {
			view.update_in(cx, |view, window, cx| view.look_for(words, window, cx));
		}
	}

	#[test]
	fn look_into_test_files_with_the_words_in_them_stand_below_the_names_and_keys_go_over_the_heading() {
		let sandbox = Sandbox::new();
		let files: [(&'static str, &'static [u8]); 4] = [
			("clock.rs", b"fn time_wall_clock() {}\n"),
			("other", b"calls time_wall_clock here\n"),
			("sub-clock", b"nothing\n"),
			("z", b"zz\n"),
		];
		let folder = sandbox.committed("holding", &files);
		let commit = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		let mut cx = TestAppContext::single();
		cx.executor().allow_parking();
		cx.update(gpui_component::init);
		let repository = sandbox.open(&folder);
		let session = cx.update(|cx| cx.new(|cx| Session::new(repository, cx)));
		// a status that comes while the words are typed has git look for them once more
		let began = Instant::now();
		while !session.read_with(&cx, |session, _| session.status.ready().is_some()) {
			assert!(began.elapsed() < Duration::from_secs(20), "never there");
			cx.run_until_parked();
			thread::sleep(Duration::from_millis(5));
		}
		let cx = cx.add_empty_window();
		let view = cx.update(|window, cx| cx.new(|cx| FileTree::new(session.clone(), window, cx)));
		let picked = Rc::new(RefCell::new(Vec::new()));
		let heard = Rc::clone(&picked);
		let _heard = cx.update(|_, cx| {
			cx.subscribe(&view, move |_, picked: &Picked, _| {
				heard.borrow_mut().push((picked.name.clone(), picked.words.clone()));
			})
		});
		view.update(cx, |view, cx| view.show(None, None, cx));
		FileTree::becomes(&view, cx, &["clock.rs", "other", "sub-clock", "z"]);
		let greps = || {
			let entries = sandbox.entries().into_iter();
			entries.filter(|entry| entry.command.contains(" grep ")).count()
		};
		// one letter is in nearly every file, and nobody waits for the letters before the last one
		FileTree::write(&view, "z", cx);
		FileTree::is_drawn(&view, cx, &["z"]);
		assert_eq!(greps(), 0);
		for words in ["cl", "clo", "clock"] {
			FileTree::write(&view, words, cx);
			cx.executor().advance_clock(FileTree::PAUSE / 2);
			cx.run_until_parked();
			let expected = ["clock.rs", "sub-clock", "- Searching in files\u{2026}"];
			assert_eq!(view.read_with(cx, |view, _| view.drawn()), expected);
		}
		let found = ["clock.rs", "sub-clock", "- In files", "clock.rs", "other"];
		FileTree::is_drawn(&view, cx, &found);
		assert_eq!(greps(), 1);
		// down over the heading and up again, where the same file stands in both places
		for forward in [true, true, true, true, true, false, false] {
			view.update(cx, |view, cx| view.select_neighbor(forward, cx));
		}
		let named = |name: &str| (String::from(name), None);
		let held = |name: &str| (String::from(name), Some(String::from("clock")));
		assert_eq!(
			picked.take(),
			[
				named("clock.rs"),
				named("sub-clock"),
				held("clock.rs"),
				held("other"),
				held("other"),
				held("clock.rs"),
				named("sub-clock"),
			]
		);
		// the heading is no line that could be picked
		view.update(cx, |view, cx| view.click(2, cx));
		assert_eq!(picked.take(), []);
		// of several words the one that says the most is looked for in the file
		FileTree::write(&view, "here time_wall", cx);
		FileTree::is_drawn(&view, cx, &["- In files", "other"]);
		picked.take();
		view.update(cx, |view, cx| view.click(1, cx));
		let longest = (String::from("other"), Some(String::from("time_wall")));
		assert_eq!(picked.take(), [longest]);
		FileTree::write(&view, "nowhere", cx);
		FileTree::is_drawn(&view, cx, &[]);
		// the working copy is looked into again after a refresh, and a commit says what it has itself
		fs::write(folder.join("z"), "now it is nowhere\n").expect("written");
		session.update(cx, |session, cx| session.refresh(cx));
		FileTree::is_drawn(&view, cx, &["- In files", "z"]);
		view.update(cx, |view, cx| view.show(Some(commit), None, cx));
		FileTree::is_drawn(&view, cx, &[]);
		// the tree is back without words
		FileTree::write(&view, "", cx);
		FileTree::is_drawn(&view, cx, &["clock.rs", "other", "sub-clock", "z"]);
	}

	#[test]
	fn look_into_test_failure_is_said_below_the_names_which_stay() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("failing", &[("words", b"words\n")]);
		let commit = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		let blob = sandbox.text(&folder, &["rev-parse", "HEAD:words"]);
		let object = folder.join(".git/objects").join(&blob[..2]).join(&blob[2..]);
		fs::remove_file(object).expect("removed");
		let mut cx = TestAppContext::single();
		cx.executor().allow_parking();
		cx.update(gpui_component::init);
		let repository = sandbox.open(&folder);
		let session = cx.update(|cx| cx.new(|cx| Session::new(repository, cx)));
		let cx = cx.add_empty_window();
		let view = cx.update(|window, cx| cx.new(|cx| FileTree::new(session, window, cx)));
		view.update(cx, |view, cx| view.show(Some(commit), None, cx));
		FileTree::write(&view, "words", cx);
		FileTree::is_drawn(&view, cx, &["words", "- Couldn't search in files"]);
		let hint = view.read_with(cx, |view, _| view.heading().and_then(|(_, hint)| hint));
		assert!(hint.is_some_and(|hint| hint.contains(&blob)));
	}

	#[test]
	fn typed_test_return_waits_for_git_where_no_name_fits() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("return", &[("aaa", b"1\n"), ("two", b"wanted\n")]);
		let mut cx = TestAppContext::single();
		cx.executor().allow_parking();
		cx.update(gpui_component::init);
		let repository = sandbox.open(&folder);
		let session = cx.update(|cx| cx.new(|cx| Session::new(repository, cx)));
		let cx = cx.add_empty_window();
		let view = cx.update(|window, cx| cx.new(|cx| FileTree::new(session, window, cx)));
		view.update(cx, |view, cx| view.show(None, None, cx));
		FileTree::becomes(&view, cx, &["aaa", "two"]);
		FileTree::write(&view, "wanted", cx);
		let words = view.read_with(cx, |view, _| view.words.clone());
		cx.update(|_, cx| {
			words.update(cx, |_, cx| {
				cx.emit(InputEvent::PressEnter { secondary: false, shift: false });
			});
		});
		FileTree::is_drawn(&view, cx, &["- In files", "two"]);
		cx.run_until_parked();
		let picked = view.read_with(cx, |view, _| view.picked.clone());
		assert_eq!(picked.as_deref(), Some(Path::new("two")));
	}

	#[test]
	fn typed_test_return_still_goes_to_the_first_hit_after_a_refresh_right_behind_it() {
		// one that a name has, and one that only git finds
		for typed in ["two", "wanted"] {
			let sandbox = Sandbox::new();
			let folder = sandbox.committed("refreshed", &[("aaa", b"1\n"), ("two", b"wanted\n")]);
			let mut cx = TestAppContext::single();
			cx.executor().allow_parking();
			cx.update(gpui_component::init);
			let repository = sandbox.open(&folder);
			let session = cx.update(|cx| cx.new(|cx| Session::new(repository, cx)));
			let cx = cx.add_empty_window();
			let view = cx.update(|window, cx| cx.new(|cx| FileTree::new(session, window, cx)));
			view.update(cx, |view, cx| view.show(None, None, cx));
			FileTree::becomes(&view, cx, &["aaa", "two"]);
			FileTree::write(&view, typed, cx);
			let words = view.read_with(cx, |view, _| view.words.clone());
			cx.update(|_, cx| {
				words.update(cx, |_, cx| cx.emit(InputEvent::PressEnter { secondary: false, shift: false }));
			});
			// what a refresh does once the files are read, before anything in the background has run
			view.update(cx, |view, cx| view.lay_out(false, cx));
			let began = Instant::now();
			while view.read_with(cx, |view, _| view.picked.is_none()) {
				assert!(began.elapsed() < Duration::from_secs(20), "{typed} picked nothing");
				cx.executor().advance_clock(FileTree::PAUSE);
				cx.run_until_parked();
				thread::sleep(Duration::from_millis(5));
			}
			let picked = view.read_with(cx, |view, _| view.picked.clone());
			assert_eq!(picked.as_deref(), Some(Path::new("two")));
			assert!(cx.update(|window, cx| view.read(cx).focus.is_focused(window)));
		}
	}

	impl Sandbox {
		/// a commit with two files whose names are no text and look alike, and one after them
		/// only a repository from elsewhere has such names, because this disk can not hold them
		fn alike(&self) -> (PathBuf, String) {
			let folder = self.committed("alike", &[("z", b"1\n")]);
			let blob = self.text(&folder, &["rev-parse", ":z"]);
			let line = |name: &[u8]| [format!("100644 {blob}\t").as_bytes(), name, b"\0"].concat();
			let add = &["update-index", "-z", "--index-info"];
			let add = Invocation::git(Effect::Writes, &folder, add).input([line(b"caf\xE8"), line(b"caf\xE9")].concat());
			assert!(self.run(add).succeeded());
			self.git(&folder, &["commit", "--quiet", "--message=alike"]);
			let commit = self.text(&folder, &["rev-parse", "HEAD"]);
			(folder, commit)
		}
	}

	#[test]
	fn show_test_names_that_are_no_text_and_look_alike_are_not_mistaken_for_each_other() {
		let sandbox = Sandbox::new();
		let (folder, commit) = sandbox.alike();
		let mut cx = TestAppContext::single();
		cx.executor().allow_parking();
		cx.update(gpui_component::init);
		let repository = sandbox.open(&folder);
		let session = cx.update(|cx| cx.new(|cx| Session::new(repository, cx)));
		let cx = cx.add_empty_window();
		let view = cx.update(|window, cx| cx.new(|cx| FileTree::new(session, window, cx)));
		let picked = Rc::new(RefCell::new(Vec::new()));
		let heard = Rc::clone(&picked);
		let _heard = cx.update(|_, cx| {
			cx.subscribe(&view, move |_, picked: &Picked, _| {
				heard.borrow_mut().push(picked.file.clone());
			})
		});
		// as blame in the menu of the second file asks for it
		let second = PathBuf::from(OsStr::from_bytes(b"caf\xE9"));
		view.update(cx, |view, cx| view.show(Some(commit), Some(&second), cx));
		FileTree::becomes(&view, cx, &["caf\u{fffd}", "caf\u{fffd}", "z"]);
		assert_eq!(picked.take(), [Some(second)]);
	}

	#[test]
	fn select_neighbor_test_arrow_keys_get_past_names_that_look_alike() {
		let sandbox = Sandbox::new();
		let (folder, commit) = sandbox.alike();
		let mut cx = TestAppContext::single();
		cx.executor().allow_parking();
		cx.update(gpui_component::init);
		let repository = sandbox.open(&folder);
		let session = cx.update(|cx| cx.new(|cx| Session::new(repository, cx)));
		let cx = cx.add_empty_window();
		let view = cx.update(|window, cx| cx.new(|cx| FileTree::new(session, window, cx)));
		view.update(cx, |view, cx| view.show(Some(commit), None, cx));
		FileTree::becomes(&view, cx, &["caf\u{fffd}", "caf\u{fffd}", "z"]);
		for _ in 0..3 {
			view.update(cx, |view, cx| view.select_neighbor(true, cx));
		}
		let at = view.read_with(cx, |view, _| view.at.clone());
		assert_eq!(at.as_deref(), Some("z"));
	}
}
