use {
	super::{
		Gooey, SelectNext, SelectPrevious, ToggleStaged, TrashSelected,
		bar::Bar,
		browser::{BlameWindow, FileHistoryWanted},
		changed_image::{ChangedImage, ImageChange},
		changeset::Changeset,
		commit_area::CommitArea,
		conflicts::{Side as ConflictSide, Waits},
		copied::Copied,
		current_change::CurrentChange,
		describe_area::DescribeArea,
		diff_colors::{ColoredRows, DiffedFile},
		diff_row::{DiffRow, Place},
		file_row::{FileRow, Meant, Shown},
		off::Off,
		open_menu::{DropdownMenu, OpenMenu},
		question::Question,
		resolve_view::ResolveWanted,
		resolving::Resolving,
		row_menu::{Outline, RowMenu},
		row_selection::{SelectableRows, SelectedRows, Spot},
		screen::{ScreenWanted, Topic},
		session::{Finished, Loaded, NowWaits, Refreshed, Session},
		sideways::Sideways,
		stashes::Stashes,
	},
	crate::{
		git::{Action, NewPattern, PatternFile, Resolved, Side},
		jj::{self, HeldBack, Target},
		settings::FileView,
		vcs::{
			self, Body, Change, Conflict, Failure, FileDiff, FileState, FileStatus, Head, LineId, LineKind, Status, Tool,
		},
	},
	gpui::{
		Anchor, AnyElement, App, AppContext, ClickEvent, Context, Div, Entity, EventEmitter, FocusHandle, FontWeight, Hsla,
		IntoElement, Modifiers, MouseButton, MouseDownEvent, ParentElement, Pixels, Point, Render, Role, ScrollStrategy,
		SharedString, Stateful, Styled, Subscription, Task, Text, TextLayout, UniformListScrollHandle, WeakEntity, Window,
		div, prelude::*, px, relative, rgb, uniform_list, white,
	},
	gpui_base::{GlobalState, ScrollBounce},
	gpui_component::{
		ActiveTheme, Icon, ResizableState, Selectable, Sizable,
		button::{Button, ButtonGroup, ButtonVariants},
		checkbox::Checkbox,
		h_flex, h_resizable,
		menu::{PopupMenu, PopupMenuItem},
		resizable_panel,
		scroll::ScrollableElement,
		v_flex,
	},
	gpui_kit_assets::IconName,
	std::{
		borrow::Cow,
		collections::{BTreeMap, BTreeSet},
		ops::Range,
		path::{Path, PathBuf},
	},
};

/// a diff as git gave it, which staging needs, and as rows, which drawing needs
struct ShownDiff {
	/// the side these rows are of, which is not the wanted side while the diff of that one is still being read
	side: Side,
	/// whether these are the lines of a file that git doesn't track, which can only be staged as a whole
	untracked: bool,
	files: Vec<FileDiff>,
	rows: ColoredRows,
	/// counted once, where the rows are made, and not every time the window is drawn
	summary: SharedString,
}

/// the shown file as an image, above the lines of its diff
enum ShownImage {
	/// nobody has looked yet, and the name can say that it is one
	Unread { is_named: bool },
	/// more than one only where a file of another type took its place, and none where the file is no image
	Read { changes: Vec<ImageChange>, images: Vec<ChangedImage> },
}

impl ShownImage {
	/// takes what a new diff says about the file and answers whether its images have to be read, where the ones that
	/// showed stay until that is done
	fn must_read(&mut self, wanted: &[ImageChange]) -> bool {
		match self {
			Self::Unread { is_named } => {
				*is_named = wanted.iter().any(|change| change.is_named);
				true
			}
			Self::Read { changes, images } => {
				changes != wanted
					|| images.iter().any(ChangedImage::has_failed)
					|| !wanted.iter().all(|change| change.versions.are_certain())
			}
		}
	}
}

/// what is picked in a list by clicks: the changed lines of a diff that are staged, unstaged or thrown away on
/// their own, or the files of the file list
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Picked<Key> {
	pub keys: BTreeSet<Key>,
	/// where a range that is picked with shift begins
	anchor: Option<Key>,
}

impl<Key> Default for Picked<Key> {
	fn default() -> Self {
		Self { keys: BTreeSet::new(), anchor: None }
	}
}

impl<Key: Clone + Ord> Picked<Key> {
	/// a click picks one, with shift also everything from the one clicked last, and with command one more or less
	/// a range is counted along the whole list, in the order it is drawn in
	pub fn click(&mut self, listed: impl Iterator<Item = Key>, key: Key, modifiers: Modifiers) {
		let anchor = self.anchor.as_ref().filter(|_| modifiers.shift);
		let range = anchor.and_then(|anchor| {
			let listed = listed.collect::<Vec<_>>();
			let place = |wanted: &Key| listed.iter().position(|one| one == wanted);
			let (from, to) = (place(anchor)?, place(&key)?);
			let range = listed.into_iter().skip(from.min(to));
			Some(range.take(from.abs_diff(to) + 1).collect::<Vec<_>>())
		});
		match (range, modifiers.platform) {
			// what was picked before stays picked
			(Some(range), _) => self.keys.extend(range),
			(None, true) => {
				if !self.keys.remove(&key) {
					self.keys.insert(key.clone());
				}
				self.anchor = Some(key);
			}
			(None, false) => {
				self.keys = BTreeSet::from([key.clone()]);
				self.anchor = Some(key);
			}
		}
	}
}

impl Picked<Place> {
	/// every changed line of some files, in the order of the diff
	fn places(files: &[FileDiff]) -> impl Iterator<Item = Place> {
		files.iter().enumerate().flat_map(|(file, diff)| {
			let hunks = match &diff.body {
				Body::Text(hunks) => hunks.as_slice(),
				Body::Binary | Body::Conflict(_) | Body::TooLarge => Default::default(),
			};
			LineId::changes(hunks).map(move |(line, _)| Place { file, line })
		})
	}

	/// a click on a changed line, where a plain click on the only picked line lets go of it
	fn pick(&mut self, files: &[FileDiff], place: Place, modifiers: Modifiers) {
		let is_plain = !modifiers.platform && !(modifiers.shift && self.anchor.is_some());
		let again = is_plain && self.keys.len() == 1 && self.keys.contains(&place);
		self.click(Self::places(files), place, modifiers);
		if again {
			self.keys.clear();
		}
	}

	fn has_some_in(&self, file: usize, hunk: usize) -> bool {
		self.keys.iter().any(|place| place.file == file && place.line.hunk == hunk)
	}

	/// the picked lines of one chunk, or all of its changes when none of its lines is picked
	fn of_chunk(&self, files: &[FileDiff], file: usize, hunk: usize) -> BTreeSet<LineId> {
		let some_picked = self.has_some_in(file, hunk);
		Self::places(files)
			.filter(|place| place.file == file && place.line.hunk == hunk)
			.filter(|place| !some_picked || self.keys.contains(place))
			.map(|place| place.line)
			.collect()
	}
}

impl Picked<Shown> {
	/// lets go of every file that is no longer in the list, so that no key means a file that is out of sight
	/// a file that git begins or stops to track changes its row, and is still the file i picked
	fn keep(&mut self, listed: impl Iterator<Item = Shown>) {
		let listed = listed.collect::<BTreeSet<_>>();
		let kept = |shown: &Shown| {
			let rows = [shown.untracked, !shown.untracked].map(|untracked| Shown { path: shown.path.clone(), untracked });
			rows.into_iter().find(|row| listed.contains(row))
		};
		self.keys = self.keys.iter().filter_map(kept).collect();
		self.anchor = self.anchor.as_ref().and_then(kept);
	}

	/// the file whose diff shows after a click: the clicked one while it is picked, or else the one that
	/// showed before, or else any that is still picked
	fn shows<'picked>(&'picked self, clicked: &'picked Shown, before: Option<&'picked Shown>) -> Option<&'picked Shown> {
		let wanted = [Some(clicked), before].into_iter().flatten();
		let mut wanted = wanted.filter(|shown| self.keys.contains(shown));
		wanted.next().or(self.keys.first())
	}
}

/// the file whose diff is shown, with everything that belongs to that one choice
struct Selection {
	shown: Shown,
	side: Side,
	diff: Loaded<ShownDiff>,
	image: ShownImage,
	picked: Picked<Place>,
	selectable: SelectableRows,
	scroll: UniformListScrollHandle,
	sideways: Sideways,
	/// goes on while the same diff is read again
	coloring: Option<Task<()>>,
	_reading: Task<()>,
}

impl Selection {
	fn new(shown: Shown, side: Side, reading: Task<()>, cx: &mut Context<WorkingCopy>) -> Self {
		Self {
			shown,
			side,
			diff: Loaded::Loading,
			image: ShownImage::Unread { is_named: false },
			picked: Picked::default(),
			selectable: Self::selectable(cx),
			scroll: UniformListScrollHandle::new(),
			sideways: Sideways::default(),
			coloring: None,
			_reading: reading,
		}
	}

	fn selectable(cx: &mut Context<WorkingCopy>) -> SelectableRows {
		SelectableRows::new(WorkingCopy::spot, WorkingCopy::selected_text, cx)
	}
}

/// what the window remembers of the file list for the next time the repository is opened
pub enum Remember {
	/// a folder of the file tree that was opened or closed, by its whole name
	Folder(String),
	View(FileView),
	/// that lines are thrown away without a question from now on
	LinesUnasked,
}

/// the commit area and the changed files on the left, and the diff of the selected file on the right
pub struct WorkingCopy {
	session: Entity<Session>,
	/// nothing where there is no index to commit from
	commit_area: Option<Entity<CommitArea>>,
	/// what stands in its place where every edit is part of a change already
	current: Option<Entity<CurrentChange>>,
	/// the files that are picked in the list, which a key or a menu acts on
	picked: Picked<Shown>,
	/// the one of them that was clicked last
	selection: Option<Selection>,
	/// what shows of that file while it is in conflict
	resolving: Entity<Resolving>,
	view: FileView,
	/// the folders of the file tree that are closed, each by its whole name
	closed: BTreeSet<String>,
	/// whether the lines of a chunk are thrown away without a question
	pub lines_unasked: bool,
	/// every file that git tracks, in the order of a tree, and none unless all files are listed
	tracked: Vec<PathBuf>,
	/// the files whose conflict was solved so that git lists no change of them, which stay in the list until the
	/// commit, or there would be no way back to the conflict
	unchanged: Vec<FileStatus>,
	/// the lines of the file list, made anew whenever the files, the view or a folder changes
	rows: Vec<FileRow>,
	files_scroll: UniformListScrollHandle,
	split: Entity<ResizableState>,
	/// the keys of the file list only work while it has the focus, so that a space can be typed into a message
	files_focus: FocusHandle,
	/// the button of the bar, which has the keyboard first while the files may be out of date
	bar_focus: FocusHandle,
	/// the tick boxes that each click ticked and what they will show once git has done it, so that a click shows at
	/// once, the last click last, with the numbers of the changes that it began
	clicked: Vec<(Vec<u64>, BTreeMap<PathBuf, bool>)>,
	_listing: Option<Task<()>>,
	_subscriptions: [Subscription; 3],
}

impl EventEmitter<Remember> for WorkingCopy {}

impl WorkingCopy {
	const FILE_ROW: f32 = 28.;
	/// the room of the letter of a file where it has only one
	const ONE_LETTER: Pixels = px(28.);

	pub fn new(
		session: Entity<Session>,
		view: FileView,
		closed: BTreeSet<String>,
		lines_unasked: bool,
		window: &mut Window,
		cx: &mut Context<Self>,
	) -> Self {
		let files_focus = cx.focus_handle();
		// the keys of the working copy work from the start, without a click into it
		files_focus.focus(window, cx);
		// everything drawn here comes from what git said last, so nothing is read or drawn again before that changes
		let refreshed = cx.subscribe_in(&session, window, |this, session, _: &Refreshed, window, cx| {
			// the answer after an earlier change says nothing yet about a box that was clicked since
			if !session.read(cx).is_busy() {
				this.clicked.clear();
			}
			this.lay_out(cx);
			this.list_tracked(cx);
			// a refresh can change the diff of the selected file or remove the file
			let selection = this.selection.as_ref();
			let shown = selection.map(|selection| (selection.shown.clone(), selection.side));
			this.show(shown, cx);
			// the keyboard would be nowhere once the button is gone, and enter does what helps once there is one
			if this.bar_focus.is_focused(window) || this.files_focus.is_focused(window) {
				this.focus_files(window, cx);
			}
		});
		// a change that was called off while it waited is followed by no refresh, and only the boxes of its click go back
		let called_off = cx.subscribe(&session, |this, _, finished: &Finished, cx| {
			if finished.result.is_err() {
				this.clicked.retain(|(tickets, _)| !tickets.contains(&finished.ticket));
				cx.notify();
			}
		});
		// the panel about it stands where the changes of a file do
		let waits = cx.subscribe(&session, |this, _, _: &NowWaits, cx| {
			this.picked = Picked::default();
			this.show(None, cx);
		});
		let (afterwards, repository) = (files_focus.clone(), session.read(cx).repository.git().cloned());
		let focus = files_focus.clone();
		let current = repository.is_none().then(|| cx.new(|cx| CurrentChange::new(session.clone(), focus, window, cx)));
		Self {
			current,
			commit_area: repository.map(|git| cx.new(|cx| CommitArea::new(session.clone(), git, afterwards, window, cx))),
			resolving: cx.new(|cx| Resolving::new(session.clone(), cx)),
			session,
			picked: Picked::default(),
			selection: None,
			view,
			closed,
			lines_unasked,
			tracked: Vec::new(),
			unchanged: Vec::new(),
			rows: Vec::new(),
			files_scroll: UniformListScrollHandle::new(),
			split: cx.new(|_| ResizableState::default()),
			files_focus,
			bar_focus: cx.focus_handle(),
			clicked: Vec::new(),
			_listing: None,
			_subscriptions: [refreshed, called_off, waits],
		}
	}

	/// how much of the bottom edge a card has to leave in sight
	pub fn foot(&self, cx: &App) -> Pixels {
		self.resolving.read(cx).foot()
	}

	pub fn commit_area(&self) -> Option<&Entity<CommitArea>> {
		self.commit_area.as_ref()
	}

	pub fn describe_area(&self, cx: &App) -> Option<Entity<DescribeArea>> {
		self.current.as_ref()?.read(cx).area().cloned()
	}

	/// does what the blue button below the message does
	pub fn commit(&self, window: &mut Window, cx: &mut App) {
		if let Some(area) = &self.commit_area {
			area.update(cx, |area, cx| area.commit(window, cx));
		}
		if let Some(area) = self.describe_area(cx) {
			area.update(cx, |area, cx| area.new_change(window, cx));
		}
	}

	/// puts the cursor into the message
	pub fn focus_message(&self, window: &mut Window, cx: &mut App) {
		if let Some(area) = &self.commit_area {
			area.update(cx, |area, cx| area.focus(window, cx));
		}
		if let Some(area) = self.describe_area(cx) {
			area.update(cx, |area, cx| area.focus(window, cx));
		}
	}

	/// whether the cursor is in the message, where an undo means what was typed
	pub fn is_typing(&self, window: &Window, cx: &App) -> bool {
		self.commit_area.as_ref().is_some_and(|area| area.read(cx).has_focus(window, cx))
			|| self.current.as_ref().is_some_and(|current| current.read(cx).has_focus(window, cx))
	}

	fn files<'list>(&'list self, cx: &'list App) -> impl Iterator<Item = &'list FileStatus> {
		self.session.read(cx).files().iter().chain(&self.unchanged)
	}

	/// makes the lines of the file list anew, and lets go of every file that is not among them anymore
	fn lay_out(&mut self, cx: &mut Context<Self>) {
		let session = self.session.read(cx);
		let mut files = Cow::from(session.files());
		let listed = files.iter().map(|file| &file.path).collect::<BTreeSet<_>>();
		let unchanged = session.solved.iter();
		let unchanged = unchanged.filter(|solved| !listed.contains(&solved.path));
		self.unchanged = unchanged.map(Resolved::unchanged).collect();
		if !self.unchanged.is_empty() {
			let files = files.to_mut();
			files.extend(self.unchanged.iter().cloned());
			files.sort_by_cached_key(|file| FileStatus::by_name(&file.path));
		}
		let closed = &self.closed;
		let is_open = |folder: &str| !closed.contains(folder);
		self.rows = FileRow::of(self.view, &files, &self.tracked, is_open);
		if let Some(Ok(saved)) = &session.saved {
			self.rows.extend(saved.left_out.iter().map(|file| FileRow::LeftOut {
				path: file.path.clone(),
				label: file.path.to_string_lossy().into_owned(),
				reason: file.reason(),
			}));
		}
		self.picked.keep(FileRow::shown(&self.rows));
		let picked = &self.picked.keys;
		self.selection.take_if(|selection| !picked.iter().any(|key| key.path == selection.shown.path));
		cx.notify();
	}

	/// reads the files that git tracks, which stand beside the changed ones while all files are listed
	fn list_tracked(&mut self, cx: &mut Context<Self>) {
		let session = self.session.read(cx);
		// without a status nothing of the repository is read, as while it waits for my word about its programs
		if self.view != FileView::AllFiles || session.status.ready().is_none() {
			(self.tracked, self._listing) = (Vec::new(), None);
			return;
		}
		let repository = session.repository.clone();
		self._listing = Some(cx.spawn(async move |this, cx| {
			let read = async move {
				let mut tracked = repository.files_of(None).await?;
				// a long list takes long enough to sort that it must not happen where the window is drawn
				tracked.sort_by(|one, other| FileRow::in_tree(one, other));
				Ok::<_, Failure>(tracked)
			};
			let tracked = cx.background_spawn(read).await;
			// the view may be gone by the time git answers, and then nobody needs the list
			this
				.update(cx, |this, cx| match tracked {
					// a refresh has laid the same list out already
					Ok(tracked) if this.tracked == tracked => {}
					Ok(tracked) => {
						this.tracked = tracked;
						this.lay_out(cx);
					}
					Err(error) => this.session.update(cx, |session, cx| session.report_failure(error, cx)),
				})
				.ok();
		}));
	}

	pub(super) fn set_view(&mut self, view: FileView, cx: &mut Context<Self>) {
		self.view = view;
		cx.emit(Remember::View(view));
		self.lay_out(cx);
		self.list_tracked(cx);
	}

	fn toggle_folder(&mut self, folder: &str, cx: &mut Context<Self>) {
		if !self.closed.remove(folder) {
			self.closed.insert(String::from(folder));
		}
		cx.emit(Remember::Folder(String::from(folder)));
		self.lay_out(cx);
	}

	/// gives the keyboard back to the file list, when the working copy comes on screen again, or to the button that
	/// brings it up to date
	pub fn focus_files(&self, window: &mut Window, cx: &mut App) {
		let has_button = self.held_back(cx).is_some_and(|reason| !matches!(reason, HeldBack::OtherJj(_)));
		let focus = if has_button { &self.bar_focus } else { &self.files_focus };
		focus.focus(window, cx);
	}

	fn tool(&self, cx: &App) -> Tool {
		self.session.read(cx).repository.tool()
	}

	/// why the files that show may not be the ones on the disk
	/// a repository that can't be read says so itself
	fn held_back<'app>(&self, cx: &'app App) -> Option<&'app HeldBack> {
		let session = self.session.read(cx);
		session.status.ready()?;
		// the app itself is done in a moment, and a bar would only flash
		session.saved.as_ref()?.as_ref().err().filter(|reason| **reason != HeldBack::Busy)
	}

	/// says why they may be out of date, with what helps
	fn bar(&self, reason: &HeldBack, cx: &Context<Self>) -> Bar {
		let refresh = || {
			Button::new("bar-refresh")
				.debug_selector(|| String::from("bar Refresh"))
				.label("Refresh")
				.primary()
				.track_focus(&self.bar_focus)
				.on_click(cx.listener(|this, _, _, cx| this.session.update(cx, Session::refresh_as_asked)))
		};
		let buttons = match reason {
			HeldBack::Setting | HeldBack::Lfs | HeldBack::GitHalfway(_) => vec![refresh()],
			// it is saved by itself as soon as that one is done
			HeldBack::OtherJj(_) | HeldBack::Busy => Vec::new(),
			HeldBack::Stale => vec![
				Button::new("bar-update")
					.debug_selector(|| String::from("bar Update"))
					.label("Update")
					.primary()
					.track_focus(&self.bar_focus)
					.on_click(cx.listener(|this, _, _, cx| this.session.update(cx, Session::update_stale))),
			],
			HeldBack::Failed(error) => {
				let error = error.clone();
				let explain = Button::new("bar-why")
					.debug_selector(|| String::from("bar Show Why"))
					.label("Show Why")
					.on_click(cx.listener(move |this, _, _, cx| {
						this.session.update(cx, |session, cx| session.explain(error.clone(), cx));
					}));
				vec![explain, refresh()]
			}
		};
		Bar::new(reason.to_string(), buttons)
	}

	/// shows the wanted file, or nothing when it is gone or nothing was chosen yet
	fn show(&mut self, wanted: Option<(Shown, Side)>, cx: &mut Context<Self>) {
		let file = wanted.and_then(|(shown, side)| {
			let same_row = self.files(cx).find(|file| Shown::of(file) == shown);
			// a file that git begins or stops to track changes its row, and is still the file i selected
			let file = same_row.or_else(|| self.files(cx).find(|file| file.path == shown.path))?;
			Some((file.clone(), side))
		});
		let in_conflict = file.as_ref().filter(|(file, _)| matches!(file.state, FileState::Conflicted(_)));
		let in_conflict = in_conflict.map(|(file, _)| file.path.clone());
		let is_in_conflict = in_conflict.is_some();
		self.resolving.update(cx, |resolving, cx| resolving.show(in_conflict, cx));
		let Some((file, wanted_side)) = file else {
			self.selection = None;
			cx.notify();
			return;
		};
		if is_in_conflict {
			let shown = Shown::of(&file);
			self.selection = Some(Selection::new(shown, wanted_side, Task::ready(()), cx));
			cx.notify();
			return;
		}
		// the side that was asked for only exists while the file has changes there
		let side = match (file.state.has_staged(), file.state.has_unstaged()) {
			(true, false) => Side::Staged,
			(true, true) => wanted_side,
			(false, _) => Side::Unstaged,
		};
		let images_from = self.session.read(cx).repository.clone();
		let (repository, renderer) = (images_from.clone(), cx.svg_renderer());
		let colors_from = images_from.clone();
		let shown = Shown::of(&file);
		let untracked = shown.untracked;
		let on_disk = (side == Side::Unstaged).then(|| file.path.clone());
		let before = self.selection.as_ref();
		let before = before.filter(|selection| selection.shown.path == shown.path);
		let before = before.and_then(|selection| Some(selection.diff.ready()?.rows.clone()));
		let before = before.unwrap_or_default();
		let reading = cx.spawn(async move |this, cx| {
			let read = async move {
				let files = repository.changes_in(&file, side).await;
				// a large diff takes long enough to turn into rows that it must not happen where the window is drawn
				files.map(|files| ShownDiff {
					side,
					untracked,
					rows: ColoredRows::new(DiffRow::from_files(&files)).colored_like(&before),
					summary: SharedString::from(Self::summary(&files)),
					files,
				})
			};
			let mut diff = cx.background_spawn(read).await;
			let files = diff.iter().flat_map(|diff| &diff.files);
			let changes = files.filter_map(|diff| ImageChange::of(diff, on_disk.as_deref()));
			let changes = changes.collect::<Vec<_>>();
			// the view may be gone by the time git answers, and then nobody needs the diff
			let must_read = this.update(cx, |this, cx| {
				// a refresh runs into the same refusal and brings up the question, where the diff pane would be a dead end
				if matches!(diff, Err(Failure::NamesPrograms(_))) {
					this.session.update(cx, |session, cx| session.refresh(cx));
				}
				let Some(selection) = &mut this.selection else {
					return false;
				};
				match (&selection.diff, &mut diff) {
					// the same lines keep what is picked of them and their colors, also those that are on their way
					(Loaded::Ready(old), Ok(new)) if old.files == new.files => {
						new.rows = old.rows.clone();
					}
					(_, new) => {
						// picked lines and selected words are places in one diff, and mean others in the next one
						selection.picked = Picked::default();
						selection.selectable = Selection::selectable(cx);
						selection.sideways.forget();
						selection.coloring = new.as_ref().ok().and_then(|new| {
							// there are two where a link or a submodule took the place of a file
							let [file] = &new.files[..] else {
								return None;
							};
							let file = DiffedFile::of(file, Some(&selection.shown.path))?;
							Some(file.color(&new.rows, colors_from, cx, |this, batch| {
								let diff = this.selection.as_mut().map(|selection| &mut selection.diff);
								if let Some(Loaded::Ready(diff)) = diff {
									diff.rows.color(batch);
								}
							}))
						});
						if let (None, Ok(new)) = (&selection.coloring, new) {
							new.rows.forget_colors();
						}
					}
				}
				selection.diff = diff.into();
				cx.notify();
				selection.image.must_read(&changes)
			});
			if !must_read.unwrap_or_default() {
				return;
			}
			let read = async move {
				let mut images = Vec::new();
				for change in &changes {
					let pixels = ImageChange::MOST_PIXELS;
					let image = change.read(&images_from, renderer.clone(), pixels);
					images.extend(image.await);
				}
				ShownImage::Read { changes, images }
			};
			let image = cx.background_spawn(read).await;
			this
				.update(cx, |this, cx| {
					if let Some(selection) = &mut this.selection {
						selection.image = image;
						cx.notify();
					}
				})
				.ok();
		});
		match &mut self.selection {
			// the same file keeps its rows and its scroll position until the new diff arrives, also when its last
			// lines were staged and the other side takes over, so that nothing flickers
			Some(selection) if selection.shown.path == shown.path => {
				selection.shown = shown;
				selection.side = side;
				selection._reading = reading;
			}
			_ => self.selection = Some(Selection::new(shown, side, reading, cx)),
		}
		cx.notify();
	}

	/// a click on a file picks it as a click picks anything, and the diff of the file that was clicked last shows
	fn click_file(&mut self, shown: Shown, modifiers: Modifiers, cx: &mut Context<Self>) {
		self.picked.click(FileRow::shown(&self.rows), shown.clone(), modifiers);
		let before = self.selection.as_ref().map(|selection| &selection.shown);
		let shows = self.picked.shows(&shown, before);
		// the diff of another file, which is still picked, stays as it is and on the side it shows
		if shows.is_some_and(|shows| Some(shows) == before && *shows != shown) {
			cx.notify();
			return;
		}
		let shows = shows.cloned();
		self.show(shows.map(|shows| (shows, Side::Unstaged)), cx);
	}

	/// picks every file that has a row, and nothing in a folder that is closed, and gives the keys to the list
	/// the diff stays the one that shows, or is the one of the first file where none does
	pub fn pick_all(&mut self, window: &mut Window, cx: &mut Context<Self>) {
		self.picked.keys = FileRow::shown(&self.rows).collect();
		self.focus_files(window, cx);
		if self.selection.is_none() {
			let first = FileRow::shown(&self.rows).next();
			self.show(first.map(|first| (first, Side::Unstaged)), cx);
		}
		cx.notify();
	}

	/// the file list is walked with the arrow keys, starting at the top when nothing is selected
	fn select_neighbor(&mut self, forward: bool, cx: &mut Context<Self>) {
		let from = self.selection.as_ref().map(|selection| &selection.shown);
		let next = FileRow::neighbor(&self.rows, from, forward);
		// at the end the selected row stays, and comes back into sight
		let next = next.or_else(|| {
			let mut rows = self.rows.iter();
			rows.position(|row| row.change().map(Shown::of).as_ref() == from)
		});
		let file = next.and_then(|index| Some((index, self.rows.get(index)?.change()?)));
		if let Some((index, shown)) = file.map(|(index, file)| (index, Shown::of(file))) {
			self.files_scroll.scroll_to_item(index, ScrollStrategy::Nearest);
			self.picked.click(std::iter::empty(), shown.clone(), Modifiers::none());
			self.show(Some((shown, Side::Unstaged)), cx);
		}
	}

	/// what the box of a file shows that was clicked and that git is not done with
	fn ticked(&self, path: &Path) -> Option<bool> {
		let mut clicked = self.clicked.iter().rev();
		clicked.find_map(|(_, boxes)| boxes.get(path).copied())
	}

	/// stages the files that a tick box or the space bar means, or takes them out again when all of them are
	/// staged whole
	fn toggle_staged(&mut self, on: Option<&Shown>, cx: &mut Context<Self>) {
		let meant = Meant::of(&self.rows, &self.picked.keys, on);
		let Some((ticked, action)) = meant.toggled(|path| self.ticked(path)) else {
			return;
		};
		let boxes = meant.files.iter().map(|file| (file.path.clone(), ticked));
		let boxes = boxes.collect();
		let tickets = Resolving::act(&self.resolving, action, cx);
		self.clicked.push((tickets, boxes));
		cx.notify();
	}

	/// asks, and hands what a yes starts to the session, or says at once why no answer could be acted on
	fn ask(&mut self, question: Result<Option<Question>, Failure>, window: &mut Window, cx: &mut Context<Self>) {
		match question {
			Ok(Some(question)) => {
				let this = cx.weak_entity();
				question.ask(&self.session.downgrade(), window, cx, move |answer, _, cx| {
					// the repository can have been closed behind the question, and then nothing is left to act on
					this
						.update(cx, |this, cx| {
							if answer.never_again {
								this.lines_unasked = true;
								cx.emit(Remember::LinesUnasked);
							}
							this.session.update(cx, |session, cx| session.act(answer.action, cx));
						})
						.ok();
				});
			}
			Ok(None) => {}
			Err(error) => self.session.update(cx, |session, cx| session.report_failure(error, cx)),
		}
	}

	/// asks before the changes of the picked files are thrown away
	pub fn discard_picked(&mut self, window: &mut Window, cx: &mut Context<Self>) {
		let Some(status) = self.session.read(cx).status.ready() else {
			return;
		};
		let meant = Meant::of(&self.rows, &self.picked.keys, None);
		let question = Question::discard(status, &meant);
		self.ask(question, window, cx);
	}

	/// moves the picked files to the trash
	fn trash_picked(&mut self, cx: &mut Context<Self>) {
		if let Some(trash) = Meant::of(&self.rows, &self.picked.keys, None).trashing(self.tool(cx)) {
			self.session.update(cx, |session, cx| session.act(trash, cx));
		}
	}

	/// asks before every change of the working copy is thrown away
	pub fn discard_all(&mut self, window: &mut Window, cx: &mut Context<Self>) {
		let Some(status) = self.session.read(cx).status.ready() else {
			return;
		};
		let question = Question::discard_all(status);
		self.ask(question, window, cx);
	}

	fn pick(&mut self, place: Place, modifiers: Modifiers, cx: &mut Context<Self>) {
		if let Some(selection) = &mut self.selection
			&& let Loaded::Ready(diff) = &selection.diff
		{
			selection.picked.pick(&diff.files, place, modifiers);
			cx.notify();
		}
	}

	/// throws the lines of a chunk away, the picked ones, or all of its changes when none is picked, and asks before
	/// unless i ticked that i don't want to be asked
	fn discard_chunk(&mut self, file: usize, hunk: usize, window: &mut Window, cx: &mut Context<Self>) {
		let Some(selection) = &self.selection else {
			return;
		};
		let Loaded::Ready(diff) = &selection.diff else {
			return;
		};
		let (Some(file_diff), Some(status)) = (diff.files.get(file), self.session.read(cx).status.ready()) else {
			return;
		};
		if self.current.is_some() {
			let question = Question::restore_lines(file_diff, selection.picked.of_chunk(&diff.files, file, hunk));
			match self.lines_unasked {
				true => _ = self.session.update(cx, |session, cx| session.act(question.action, cx)),
				false => self.ask(Ok(Some(question)), window, cx),
			}
			return;
		}
		// what is staged is taken out and not thrown away, and a file that git doesn't track has no lines to it
		if diff.untracked || diff.side != Side::Unstaged {
			return;
		}
		let lines = selection.picked.of_chunk(&diff.files, file, hunk);
		let question = Question::discard_lines(file_diff, lines);
		if self.lines_unasked {
			self.session.update(cx, |session, cx| session.act(question.action, cx));
			return;
		}
		let question = Question::can_save(status).map(|()| Some(question));
		self.ask(question, window, cx);
	}

	/// the names of the buttons of a chunk: one that throws its lines away, where lines can go one by one, and
	/// one that stages them or takes them out again
	fn chunk_buttons(side: Side, untracked: bool, some_picked: bool) -> (Option<&'static str>, &'static str) {
		let (discard, change) = match (side, some_picked) {
			(Side::Unstaged, false) => (Some("Discard Hunk"), "Stage Hunk"),
			(Side::Unstaged, true) => (Some("Discard Lines"), "Stage Lines"),
			(Side::Staged, false) => (None, "Unstage Hunk"),
			(Side::Staged, true) => (None, "Unstage Lines"),
		};
		(discard.filter(|_| !untracked), change)
	}

	/// stages the lines of a chunk, or takes them out of the index when the staged side is shown
	fn change_chunk(&mut self, file: usize, hunk: usize, cx: &mut Context<Self>) {
		let Some(selection) = &self.selection else {
			return;
		};
		let Loaded::Ready(diff) = &selection.diff else {
			return;
		};
		let Some(file_diff) = diff.files.get(file) else {
			return;
		};
		let lines = selection.picked.of_chunk(&diff.files, file, hunk);
		let action = match (diff.untracked, diff.side) {
			// a file that git doesn't track has no content in the index that single lines could go into
			(true, _) => Action::StageUntracked(selection.shown.path.clone(), file_diff.clone()),
			(false, Side::Unstaged) => Action::StageLines(file_diff.clone(), lines),
			(false, Side::Staged) => Action::UnstageLines(file_diff.clone(), lines),
		};
		self.session.update(cx, |session, cx| session.act(action, cx));
	}

	/// the letter of a change in its colored square, or an empty place of the same size
	fn badge(letter: &'static str, color: Hsla, cx: &App) -> impl IntoElement + use<> {
		div()
			.flex_none()
			.size_4()
			.rounded_sm()
			.bg(color)
			.text_color(cx.theme().background)
			.text_xs()
			.font_weight(FontWeight::BOLD)
			.flex()
			.items_center()
			.justify_center()
			.child(letter)
	}

	pub fn change_badge(change: Option<Change>, cx: &App) -> impl IntoElement + use<> {
		let theme = cx.theme();
		let (letter, color) = match change {
			Some(Change::Added) => ("A", theme.green),
			Some(Change::Deleted) => ("D", theme.red),
			Some(Change::Renamed) => ("R", theme.cyan),
			Some(Change::Copied) => ("C", theme.cyan),
			Some(Change::TypeChanged) => ("T", theme.magenta),
			Some(Change::Modified) => ("M", theme.blue),
			None => ("", theme.transparent),
		};
		Self::badge(letter, color, cx)
	}

	/// the letters that git has for what became of a file on the two sides of a conflict
	fn conflict_badges(conflict: Conflict, cx: &App) -> [AnyElement; 2] {
		let sides = match conflict {
			Conflict::BothModified => ["U", "U"],
			Conflict::BothAdded => ["A", "A"],
			Conflict::BothDeleted => ["D", "D"],
			Conflict::AddedByUs => ["A", "U"],
			Conflict::AddedByThem => ["U", "A"],
			Conflict::DeletedByUs => ["D", "U"],
			Conflict::DeletedByThem => ["U", "D"],
		};
		let theme = cx.theme();
		sides.map(|letter| {
			let color = match letter {
				"A" => theme.green,
				_ => theme.red,
			};
			Self::badge(letter, color, cx).into_any_element()
		})
	}

	/// one line of the file list: a folder that opens and closes, a file without a change, or a changed file with
	/// its tick box and its menu
	fn file_row(&self, row: &FileRow, index: usize, cx: &Context<Self>) -> AnyElement {
		let theme = cx.theme();
		let (depth, label, change) = match row {
			FileRow::Folder { depth, label, .. } => (*depth, label, None),
			FileRow::File { depth, label, change } => (*depth, label, change.as_ref()),
			FileRow::LeftOut { path, label, reason } => {
				let (session, track) = (self.session.downgrade(), jj::Action::Track(path.clone()));
				let about = format!("left out {label}");
				let row = Self::left_out_row(label, reason, index, cx);
				let row = RowMenu::new(row, about, Outline::Square, move |menu, _, _| {
					let (session, track) = (session.clone(), track.clone());
					let track = PopupMenuItem::new("Track This File").on_click(move |_, window, cx| {
						Session::begin(&session, track.clone(), window, cx);
					});
					menu.item(track)
				});
				return row.into_any_element();
			}
		};
		let is_git = self.tool(cx) == Tool::Git;
		let shown = change.map(Shown::of);
		let selected = shown.as_ref().is_some_and(|shown| self.picked.keys.contains(shown));
		// a line without a change keeps the room of the tick box and of the letters, so that all names stand in line
		let empty = || Self::change_badge(None, cx).into_any_element();
		// the letter stands on the left for what is staged and on the right for what is not
		let (staged, unstaged) = match change.map(|file| file.state) {
			Some(FileState::UNCHANGED) => (
				match change.is_some_and(|file| file.is_gone) {
					true => Self::change_badge(Some(Change::Deleted), cx).into_any_element(),
					false => empty(),
				},
				empty(),
			),
			Some(FileState::Changed { staged, unstaged }) => {
				(Self::change_badge(staged, cx).into_any_element(), Self::change_badge(unstaged, cx).into_any_element())
			}
			Some(FileState::Untracked) => (empty(), Self::badge("?", theme.muted_foreground, cx).into_any_element()),
			Some(FileState::Conflicted(conflict)) => Self::conflict_badges(conflict, cx).into(),
			Some(FileState::InChange { change, .. }) => (Self::change_badge(change, cx).into_any_element(), empty()),
			None => (empty(), empty()),
		};
		let in_conflict = change.is_some_and(|file| {
			matches!(file.state, FileState::Conflicted(_) | FileState::InChange { is_conflicted: true, .. })
		});
		// git says it with its letters
		let conflict = (in_conflict && !is_git).then(|| {
			div()
				.id("conflict")
				.debug_selector(|| format!("conflict {label}"))
				.flex_none()
				.child(Icon::new(IconName::TriangleAlert).small().text_color(if selected { white() } else { theme.warning }))
				.tooltip(OpenMenu::hint("In conflict"))
		});
		// the box takes the click on the whole height of the row and some room beside it, because a small box
		// alone is easy to miss
		let tick_box = Checkbox::new(("staged", index)).debug_selector(|| format!("box {label}"));
		let tick_box = tick_box.h_full().px_1p5().items_center();
		let tick_box = match (change, &shown) {
			// what the commit holds of it is just what is on the disk, and there is nothing to take out
			(Some(file), _) if file.state == FileState::UNCHANGED => tick_box.checked(true).off(true),
			(Some(file), Some(shown)) => {
				// a box that was just clicked shows what it will be, and not the half state in between
				let ticking = self.ticked(&file.path);
				let all_staged = file.state.is_staged_whole();
				let some_staged = file.state.has_staged() && !all_staged;
				let toggled = shown.clone();
				tick_box
					.checked(ticking.unwrap_or(all_staged))
					.indeterminate(ticking.is_none() && some_staged)
					.on_click(cx.listener(move |this, _: &bool, _, cx| this.toggle_staged(Some(&toggled), cx)))
			}
			_ => tick_box.invisible().off(true),
		};
		// in a tree a name moves in with every folder around it, and a folder has its arrow right in front
		let arrow = match row {
			FileRow::Folder { is_open: true, .. } => Some(IconName::ChevronDown),
			FileRow::Folder { is_open: false, .. } => Some(IconName::ChevronRight),
			FileRow::File { .. } | FileRow::LeftOut { .. } => None,
		};
		let arrow = arrow.map(|arrow| Icon::new(arrow).xsmall().text_color(theme.muted_foreground));
		let moved_in = (self.view != FileView::List)
			.then(|| h_flex().flex_none().justify_end().w(px(12. + 14. * depth as f32)).children(arrow));
		let icon = match row {
			FileRow::Folder { .. } => IconName::Folder,
			FileRow::File { .. } | FileRow::LeftOut { .. } => IconName::File,
		};
		let line = h_flex()
			.id(index)
			.debug_selector(|| format!("file {label}"))
			.role(Role::ListItem)
			.aria_label(FileRow::one_line(label))
			.h(px(Self::FILE_ROW))
			.w_full()
			.pr_2()
			.gap_1()
			.when(in_conflict, |row| row.bg(theme.danger.opacity(0.15)))
			.when(selected, |row| row.bg(rgb(Gooey::SELECTED)).text_color(white()))
			.map(|row| match is_git {
				true => row.child(tick_box).child(staged).child(unstaged),
				// everything is part of the change, so there is nothing to tick and one letter says it all
				false => row.pl_4().child(div().flex_none().w(Self::ONE_LETTER).child(staged)),
			})
			.children(moved_in)
			.child(Icon::new(icon).small().text_color(match selected {
				true => white(),
				false => theme.muted_foreground,
			}))
			.child(div().truncate().child(FileRow::one_line(label)))
			.children(conflict.map(|conflict| div().flex_1().flex().justify_end().child(conflict)));
		match (row, shown) {
			(FileRow::Folder { path, .. }, _) => {
				let folder = path.clone();
				line
					.hover(|row| row.bg(Gooey::hovered(cx)))
					.on_click(cx.listener(move |this, _, _, cx| this.toggle_folder(&folder, cx)))
					.into_any_element()
			}
			// a file without a change is only there to be seen
			(FileRow::File { .. } | FileRow::LeftOut { .. }, None) => {
				line.text_color(theme.muted_foreground).into_any_element()
			}
			(FileRow::File { .. } | FileRow::LeftOut { .. }, Some(shown)) => {
				let (clicked, this) = (shown.clone(), cx.weak_entity());
				let about = format!("{shown:?}");
				line
					.when(!selected, |row| row.hover(|row| row.bg(Gooey::hovered(cx))))
					.on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
						this.files_focus.focus(window, cx);
						this.click_file(clicked.clone(), event.modifiers(), cx);
					}))
					.map(|row| {
						RowMenu::new(row, about, Outline::Square, move |menu, window, cx| {
							Self::file_menu(menu, &this, &shown, window, cx)
						})
					})
					.into_any_element()
			}
		}
	}

	/// a file that is no part of the change, and pointing at it says why
	pub fn left_out_row(label: &str, reason: &str, index: usize, cx: &App) -> Stateful<Div> {
		let theme = cx.theme();
		let name = h_flex()
			.size_full()
			// the margin and the border take five pixels, so that the letter and the name stand in line with the ones above
			.pl(px(9.))
			.pr_1()
			.gap_1()
			.border_1()
			.border_dashed()
			.border_color(theme.muted_foreground.opacity(0.6))
			.rounded(theme.radius)
			.text_color(theme.muted_foreground)
			.child(div().flex_none().w(Self::ONE_LETTER).child(Self::badge("A", theme.muted_foreground, cx)))
			.child(Icon::new(IconName::File).small())
			.child(div().truncate().child(FileRow::one_line(label)));
		div()
			.id(index)
			.debug_selector(|| format!("left out {label}"))
			.role(Role::ListItem)
			.aria_label(FileRow::one_line(label))
			.h(px(Self::FILE_ROW))
			.w_full()
			.px_1()
			.py_px()
			.child(name)
			.tooltip(OpenMenu::hint(format!("{reason}. Right-click to track it anyway")))
	}

	/// the menu of a changed file, which offers for the files that its row means what would change something
	fn file_menu(
		menu: PopupMenu,
		this: &WeakEntity<Self>,
		on: &Shown,
		window: &mut Window,
		cx: &mut Context<PopupMenu>,
	) -> PopupMenu {
		// the view can be gone while its last frame is still on screen
		let Some(working_copy) = this.upgrade() else {
			return menu;
		};
		let working_copy = working_copy.read(cx);
		let meant = Meant::of(&working_copy.rows, &working_copy.picked.keys, Some(on));
		if meant.files.is_empty() {
			let session = working_copy.session.clone();
			let mut solved = session.read(cx).solved.iter();
			let Some(solved) = solved.find(|solved| solved.path == on.path).cloned() else {
				return menu;
			};
			let reopen = Action::Reopen(Box::new(solved));
			return menu.item(PopupMenuItem::new("Reopen Conflict").on_click(move |_, _, cx| {
				session.update(cx, |session, cx| session.act(reopen.clone(), cx));
			}));
		}
		let (session, edited, committed) = (working_copy.session.clone(), meant.there(), meant.committed().cloned());
		// git knows no lines of a file it doesn't track, and a file that is gone has none
		let blamed = match meant.files[..] {
			[file] if file.state != FileState::Untracked && !file.is_gone => Some(file.path.clone()),
			_ => None,
		};
		let can_blame = blamed.is_some();
		let shows_blame = session.clone();
		let show_blame = move |_: &ClickEvent, _: &mut Window, cx: &mut App| {
			if let Some(path) = blamed.clone() {
				BlameWindow::open(&shows_blame, None, path, cx);
			}
		};
		let shows_history = session.clone();
		let has_history = committed.is_some();
		let show_history = move |_: &ClickEvent, _: &mut Window, cx: &mut App| {
			if let Some(path) = committed.clone() {
				shows_history.update(cx, |_, cx| cx.emit(FileHistoryWanted(path)));
			}
		};
		let (can_edit, edits) = (!edited.is_empty(), session.downgrade());
		let edit = move |_: &ClickEvent, _: &mut Window, cx: &mut App| {
			let edited = edited.clone();
			edits.update(cx, |session, cx| session.edit(edited, cx)).ok();
		};
		let tool = working_copy.tool(cx);
		let edit = PopupMenuItem::new("Open in Editor").off(!can_edit).on_click(edit);
		let blame = PopupMenuItem::new(tool.blame()).off(!can_blame).on_click(show_blame);
		let history = PopupMenuItem::new("File History").off(!has_history).on_click(show_history);
		let called = meant.called();
		let (stage, unstage, trash) = (meant.staging(), meant.unstaging(), meant.trashing(tool));
		let (patterns, resolving) = (meant.patterns(), working_copy.resolving.clone());
		let status = session.read(cx).status.ready();
		let discard = status.map_or(Ok(None), |status| Question::discard(status, &meant));
		let acting = session.downgrade();
		let act = |action: Option<vcs::Action>| {
			let (resolving, acting) = (resolving.clone(), acting.clone());
			move |_: &ClickEvent, window: &mut Window, cx: &mut App| match action.clone() {
				Some(vcs::Action::Git(action)) => {
					Resolving::act(&resolving, action, cx);
				}
				Some(action) => Session::begin(&acting, action, window, cx),
				None => {}
			}
		};
		// a discard that would be refused is offered all the same, and says why when it is picked
		let (can_stage, can_unstage, can_trash, can_discard) =
			(stage.is_some(), unstage.is_some(), trash.is_some(), !matches!(discard, Ok(None)));
		let this = this.clone();
		let ask = move |_: &ClickEvent, window: &mut Window, cx: &mut App| {
			this.update(cx, |this, cx| this.ask(discard.clone(), window, cx)).ok();
		};
		let stash = match meant.files.len() {
			1 => String::from("Stash\u{2026}"),
			_ => format!("Stash {called}\u{2026}"),
		};
		let can_stash = Stashes::can_save(session.read(cx));
		let stashing = Question::stash_files(&meant, session.read(cx).files());
		let stashes = session.downgrade();
		let ask_to_stash = move |_: &ClickEvent, window: &mut Window, cx: &mut App| {
			Session::ask(&stashes, stashing.clone(), window, cx);
		};
		// the first one is for everybody who works on this and the second one for me alone
		let [ignore, exclude] =
			[("Ignore", PatternFile::Gitignore), ("Exclude", PatternFile::Exclude)].map(|(label, file)| {
				let choices = PopupMenu::build(window, cx, |menu, _, _| {
					patterns.iter().fold(menu, |menu, pattern| {
						let ignore = act(Some(match tool {
							Tool::Git => Action::Ignore(pattern.clone(), file).into(),
							Tool::Jj => jj::Action::Ignore(pattern.clone(), file).into(),
						}));
						menu.item(PopupMenuItem::new(Self::ignores(pattern)).on_click(ignore))
					})
				});
				PopupMenuItem::submenu(label, choices).off(patterns.is_empty())
			});
		let trash = PopupMenuItem::new("Move to Trash").off(!can_trash).on_click(act(trash));
		if tool == Tool::Jj {
			let restore = PopupMenuItem::new(format!("Restore {called}\u{2026}")).off(!can_discard).on_click(ask);
			let menu = menu.item(edit).separator().item(restore).item(trash).separator().item(blame).item(history);
			return menu.separator().item(ignore).item(exclude);
		}
		menu
			.item(edit)
			.separator()
			.item(PopupMenuItem::new(format!("Stage {called}")).off(!can_stage).on_click(act(stage.map(vcs::Action::from))))
			.item(
				PopupMenuItem::new(format!("Unstage {called}")).off(!can_unstage).on_click(act(unstage.map(vcs::Action::from))),
			)
			.separator()
			.item(PopupMenuItem::new("Discard Local Changes\u{2026}").off(!can_discard).on_click(ask))
			.item(trash)
			.item(PopupMenuItem::new(stash).off(!can_stash).on_click(ask_to_stash))
			.separator()
			.item(blame)
			.item(history)
			.separator()
			.item(ignore)
			.item(exclude)
	}

	/// what the menu calls a pattern
	fn ignores(pattern: &NewPattern) -> SharedString {
		FileRow::one_line(&match pattern {
			NewPattern::File(path) => {
				let name = path.file_name().unwrap_or(path.as_os_str());
				format!("\u{201c}{}\u{201d}", name.display())
			}
			NewPattern::Folder(path) => {
				format!("Everything in \u{201c}{}\u{201d}", path.display())
			}
			NewPattern::Extension(ending) => {
				format!("All \u{201c}.{}\u{201d} Files", ending.display())
			}
		})
	}

	/// what stands behind the branch in the heading: the one it follows, or words that say so where it follows
	/// none or one that is gone, and nothing where no branch is checked out
	fn tracking(status: &Status) -> Option<SharedString> {
		match (&status.head, &status.upstream) {
			(Head::Detached { .. } | Head::Change { .. }, _) => None,
			// git counts nothing against a branch that is gone, nor against any other before the first commit
			(head, Some(upstream)) if upstream.ahead_behind.is_some() || matches!(head, Head::Unborn { .. }) => {
				Some(upstream.name.to_string_lossy().into_owned().into())
			}
			_ => Some("No Tracking".into()),
		}
	}

	/// the branch that is checked out and the one it follows, and the button that says how the files are listed
	fn heading(&self, status: &Status, cx: &Context<Self>) -> impl IntoElement + use<> {
		let theme = cx.theme();
		let tracking = Self::tracking(status).map(|tracking| {
			h_flex()
				// a long name of the branch gives way to it, and it never takes more than half of the room
				.flex_none()
				.max_w(relative(0.5))
				.gap_1()
				.text_color(theme.muted_foreground)
				.child(Icon::new(IconName::ChevronRight).small())
				.child(div().min_w_0().truncate().child(tracking))
		});
		let (view, this) = (self.view, cx.weak_entity());
		// the menu for how the files are shown
		let views = Button::new("file-view")
			.icon(IconName::Menu)
			// a child widens the button, where the arrow that the button brings is cut off beside an icon
			.child(Icon::new(IconName::ChevronDown).xsmall())
			.custom(Gooey::quiet(cx))
			.small()
			.dropdown_menu_with_anchor(Anchor::TopRight, move |menu, _, _| {
				let set = |view: Option<FileView>| {
					let this = this.clone();
					move |_: &ClickEvent, _: &mut Window, cx: &mut App| {
						if let Some(view) = view {
							this.update(cx, |this, cx| this.set_view(view, cx)).ok();
						}
					}
				};
				// only a tree has room for the files that have no change
				let unchanged = view.with_unchanged_toggled();
				menu
					.item(PopupMenuItem::new("View As Tree").checked(view != FileView::List).on_click(set(Some(view.as_tree()))))
					.item(PopupMenuItem::new("View As List").checked(view == FileView::List).on_click(set(Some(FileView::List))))
					.separator()
					.item(
						PopupMenuItem::new("Show Unmodified Files")
							.checked(view == FileView::AllFiles)
							// the others leave room for a tick in front of it, where the cursor changes as well
							.when(unchanged.is_none(), |entry| entry.icon(Icon::empty()))
							.off(unchanged.is_none())
							.on_click(set(unchanged)),
					)
			});
		let heading = h_flex().flex_none().h(px(32.)).px_3().gap_2().border_b_1().border_color(theme.border).child(
			Icon::new(if self.current.is_some() { IconName::GitCommitHorizontal } else { IconName::GitBranch }).small(),
		);
		if let Some(current) = &self.current {
			return heading.children(current.read(cx).heading(cx)).child(div().flex_none().child(views));
		}
		// the menu gives way to the buttons
		if let Some(waits) = Waits::of(&self.session, cx) {
			return heading.child(waits.heading(cx));
		}
		heading
			.child(
				div().min_w_0().truncate().font_weight(FontWeight::MEDIUM).child(SharedString::from(status.head.to_string())),
			)
			.children(tracking)
			.child(div().flex_1())
			.child(div().flex_none().child(views))
	}

	fn file_list(&self, cx: &Context<Self>) -> impl IntoElement + use<> {
		let theme = cx.theme();
		let message = |text: String, color: Hsla| {
			let text = Text::new("message".into(), text.into());
			div().p_3().text_color(color).child(text).into_any_element()
		};
		let session = self.session.read(cx);
		let content = match &session.status {
			Loaded::Loading => message(String::from("Loading status…"), theme.muted_foreground),
			Loaded::Failed(error) => message(error.to_string(), theme.danger),
			Loaded::Ready(_) if self.rows.is_empty() => {
				let words = if self.current.is_some() { "This change is empty" } else { "No changed files" };
				message(String::from(words), theme.muted_foreground)
			}
			Loaded::Ready(_) => {
				let rows = cx.processor(|this: &mut Self, range: Range<usize>, _: &mut Window, cx: &mut Context<Self>| {
					// the list can be shorter than when the rows were asked for
					let rows = this.rows.iter().enumerate();
					let rows = rows.skip(range.start).take(range.len());
					rows.map(|(index, row)| this.file_row(row, index, cx)).collect::<Vec<_>>()
				});
				let count = Gooey::with_room(self.rows.len(), Self::FILE_ROW);
				let rows = uniform_list("files", count, rows).track_scroll(&self.files_scroll).size_full();
				ScrollBounce::new("bounce", &self.files_scroll, rows).into_any_element()
			}
		};
		let columns = h_flex()
			.flex_none()
			.h(px(22.))
			.px_2()
			.border_b_1()
			.border_color(theme.border)
			.text_xs()
			.text_color(theme.muted_foreground)
			.child(div().w(px(if self.current.is_some() { 50. } else { 76. })).pl_2().child("Status"))
			.child("Filename");
		let list = div()
			.id("file-list")
			.key_context("Files")
			.track_focus(&self.files_focus)
			// nothing of jj is staged
			.when(self.current.is_none(), |list| {
				list.on_action(cx.listener(|this, _: &ToggleStaged, _, cx| this.toggle_staged(None, cx)))
			})
			.on_action(cx.listener(|this, _: &TrashSelected, _, cx| this.trash_picked(cx)))
			.on_action(cx.listener(|this, _: &SelectNext, _, cx| this.select_neighbor(true, cx)))
			.on_action(cx.listener(|this, _: &SelectPrevious, _, cx| this.select_neighbor(false, cx)))
			.relative()
			.flex_1()
			.min_h_0()
			.child(content)
			.vertical_scrollbar(&self.files_scroll);
		v_flex()
			.size_full()
			.border_r_1()
			.border_color(theme.border)
			.children(session.status.ready().map(|status| self.heading(status, cx)))
			.map(|pane| match Waits::of(&self.session, cx).and_then(|waits| waits.banner(cx)) {
				Some(banner) => pane.child(banner),
				None => pane.children(self.commit_area.clone()).children(self.current.clone()),
			})
			.child(columns)
			.child(list)
	}

	/// what the diff holds, in words: "2 hunks, 3 insertions, 1 deletion"
	/// nothing where the rows show no lines that could be counted: an image, a conflict, a file that is too large, a
	/// submodule, or a file that only got a new name or mode
	pub fn summary(files: &[FileDiff]) -> String {
		let hunks = files.iter().map(|file| match &file.body {
			Body::Text(hunks) => {
				let hunks = hunks.iter();
				Some(hunks.filter(|hunk| DiffRow::submodule(&file.header, hunk).is_none()))
			}
			Body::Binary | Body::Conflict(_) | Body::TooLarge => None,
		});
		let hunks = hunks.collect::<Option<Vec<_>>>().into_iter().flatten();
		let hunks = hunks.flatten().collect::<Vec<_>>();
		if hunks.is_empty() {
			return String::new();
		}
		let count = |kind: LineKind| {
			let lines = hunks.iter().flat_map(|hunk| &hunk.lines);
			lines.filter(|line| line.kind == kind).count()
		};
		format!(
			"{}, {}, {}",
			Changeset::counted(hunks.len(), "hunk", "hunks"),
			Changeset::counted(count(LineKind::Added), "insertion", "insertions"),
			Changeset::counted(count(LineKind::Removed), "deletion", "deletions")
		)
	}

	/// whether the change of jj does nothing to a file, which is only listed for the conflict that it came with
	fn is_only_in_conflict(&self, path: &Path, cx: &App) -> bool {
		let of_the_parent = FileState::InChange { change: None, is_conflicted: true };
		self.files(cx).any(|file| file.path == path && file.state == of_the_parent)
	}

	/// what brings a file on screen that the current change of jj has in conflict
	fn resolve_wanted(&self, path: &Path, cx: &App) -> Option<ResolveWanted> {
		let status = self.session.read(cx).status.ready()?;
		let Head::Change { change, .. } = &status.head else {
			return None;
		};
		let is_conflicted = |file: &FileStatus| matches!(file.state, FileState::InChange { is_conflicted: true, .. });
		let is_there = status.files.iter().any(|file| file.path == path && is_conflicted(file));
		is_there.then(|| ResolveWanted { target: Target::Change(change.clone()), path: Some(path.to_path_buf()) })
	}

	/// the name of the shown file, and the switch between what is staged of it and what is not
	fn diff_heading(&self, selection: &Selection, cx: &Context<Self>) -> impl IntoElement + use<> {
		let theme = cx.theme();
		let state = self.files(cx).find(|file| Shown::of(file) == selection.shown).map(|file| file.state);
		let side = |label: &'static str, side: Side, exists: bool| {
			let shown = selection.shown.clone();
			Button::new(label)
				.label(label)
				.small()
				.selected(selection.side == side)
				.off(!exists)
				.on_click(cx.listener(move |this, _, _, cx| this.show(Some((shown.clone(), side)), cx)))
		};
		let summary = match &selection.diff {
			Loaded::Ready(diff) => diff.summary.clone(),
			_ => SharedString::default(),
		};
		let name = selection.shown.path.to_string_lossy().into_owned();
		let resolve = self.resolve_wanted(&selection.shown.path, cx).map(|wanted| {
			let session = self.session.downgrade();
			let button = Button::new("resolve-file").debug_selector(|| String::from("resolve in change"));
			button.label("Resolve").primary().small().on_click(move |_, _, cx| {
				session.update(cx, |_, cx| cx.emit(ScreenWanted(Topic::Resolve(wanted.clone())))).ok();
			})
		});
		let sides = ButtonGroup::new("side")
			.child(side("Staged", Side::Staged, state.is_some_and(FileState::has_staged)))
			.child(side("Unstaged", Side::Unstaged, state.is_none_or(|state| !state.has_staged() || state.has_unstaged())));
		v_flex()
			.flex_none()
			.border_b_1()
			.border_color(theme.border)
			.child(
				h_flex()
					.h(px(32.))
					.px_3()
					.gap_2()
					.child(Icon::new(IconName::File).small())
					.child(div().flex_1().truncate().font_weight(FontWeight::MEDIUM).child(FileRow::one_line(&name)))
					.children(resolve)
					.children((self.current.is_none() && state != Some(FileState::UNCHANGED)).then_some(sides)),
			)
			.child(
				div().px_3().pb_1().text_xs().text_color(theme.muted_foreground).child(Text::new("summary".into(), summary)),
			)
	}

	/// the place in the words of the diff that is closest to a place counted from the corner of the first row
	fn spot(&self, pointer: Point<Pixels>) -> Option<Spot> {
		let selection = self.selection.as_ref()?;
		let rows = &selection.diff.ready()?.rows;
		selection.selectable.spot(pointer, |row| Some(rows.get(row)?.words().len()))
	}

	/// what is selected in the diff, as it is in the file
	fn selected_text(&self, cx: &App) -> Option<String> {
		let selection = self.selection.as_ref()?;
		let diff = selection.diff.ready()?;
		let selected = SelectedRows::of(&selection.selectable.selection, cx)?;
		let touched = selected.rows();
		let rows = diff.rows.iter().take(Self::drawn_rows(selection, diff)).enumerate();
		let rows = rows.filter(|(index, _)| touched.contains(index));
		let lines = rows.map(|(index, row)| row.copied(selected.within(index, row.words().len())));
		Some(lines.collect::<Vec<_>>().join("\n"))
	}

	/// a row of the diff with what a click on it does: a changed line is picked, a chunk is staged or unstaged
	/// a drag selects the words instead, wherever it begins
	/// the lines of a file that git doesn't track yet can't be picked, because only the whole file can be staged
	fn diff_row(
		&self,
		selection: &Selection,
		diff: &ShownDiff,
		row: &DiffRow,
		index: usize,
		selected: Option<&SelectedRows>,
		cx: &Context<Self>,
	) -> (TextLayout, AnyElement) {
		let is_git = self.current.is_none();
		// jj has no lines for a link or anything else that only goes as a whole
		let has_lines = |file: usize| is_git || diff.files.get(file).is_some_and(|file| !jj::Parts::hunks(file).is_empty());
		let place = row.place().filter(|place| !diff.untracked && has_lines(place.file));
		let picked = place.map(|place| selection.picked.keys.contains(&place));
		let part = selected.map(|selected| selected.within(index, DiffRow::in_sight(row.words()).len()));
		let words = ColoredRows::words(row.words(), diff.rows.shades(index), part, cx.theme());
		let layout = words.layout().clone();
		let drawn = row.render(index, picked, words, &selection.sideways, cx.theme()).cursor_text();
		let drawn = drawn.debug_selector(|| format!("diff {index}"));
		let drawn = match (row, place) {
			(_, Some(place)) => drawn
				// shift picks all lines from the one clicked last, and would select their words as well
				.on_mouse_down(MouseButton::Left, |event: &MouseDownEvent, _, cx| {
					if event.modifiers.shift {
						GlobalState::suppress_text_selection(cx);
					}
				})
				.on_click(cx.listener(move |this, event: &ClickEvent, _, cx| {
					if !Copied::is_drag(event) {
						this.pick(place, event.modifiers(), cx);
					}
				})),
			(&DiffRow::Hunk { file, hunk, .. }, _) if !is_git && has_lines(file) => {
				let some_picked = selection.picked.has_some_in(file, hunk);
				let restore = Button::new(("restore-hunk", index))
					.debug_selector(move || format!("restore hunk {hunk}"))
					.label(if some_picked { "Restore Lines" } else { "Restore Hunk" })
					.xsmall()
					.outline()
					.h(px(DiffRow::HEIGHT))
					.px_2();
				let restore =
					restore.on_click(cx.listener(move |this, _, window, cx| this.discard_chunk(file, hunk, window, cx)));
				drawn.child(restore)
			}
			(&DiffRow::Hunk { file, hunk, .. }, _) if is_git => {
				let some_picked = selection.picked.has_some_in(file, hunk);
				let (discard, change) = Self::chunk_buttons(diff.side, diff.untracked, some_picked);
				// as tall as its row, which is all the room a line of the diff has
				let button = |id: &'static str, label: &'static str| {
					Button::new((id, index)).label(label).xsmall().outline().h(px(DiffRow::HEIGHT)).px_2()
				};
				let discard = discard.map(|label| {
					button("discard-chunk", label)
						.on_click(cx.listener(move |this, _, window, cx| this.discard_chunk(file, hunk, window, cx)))
				});
				let change =
					button("chunk", change).on_click(cx.listener(move |this, _, _, cx| this.change_chunk(file, hunk, cx)));
				drawn.gap_1().children(discard).child(change)
			}
			_ => drawn,
		};
		(layout, drawn.into_any_element())
	}

	/// how many rows of the diff are drawn, which is one less where only an image can be seen of the file
	fn drawn_rows(selection: &Selection, diff: &ShownDiff) -> usize {
		let shows_image = match &selection.image {
			ShownImage::Unread { is_named } => *is_named,
			ShownImage::Read { images, .. } => !images.is_empty(),
		};
		let is_needless = shows_image && diff.rows.last().is_some_and(DiffRow::has_no_lines);
		diff.rows.len() - usize::from(is_needless)
	}

	/// shows what differs in an image of the shown file, or both of its versions again
	fn toggle_difference(&mut self, index: usize, cx: &mut Context<Self>) {
		let image = self.selection.as_mut().map(|selection| &mut selection.image);
		if let Some(ShownImage::Read { images, .. }) = image
			&& let Some(image) = images.get_mut(index)
		{
			// each image of this view has the pixels of a whole view for itself
			let room = ImageChange::MOST_PIXELS.saturating_sub(image.pixels());
			image.toggle_difference(room, cx);
		}
	}

	/// the file as an image, which takes all the room that the rows below it leave
	fn image(image: &ShownImage, cx: &Context<Self>) -> Option<AnyElement> {
		let place = div().id("image").flex_shrink_1().min_h_0();
		match image {
			ShownImage::Unread { is_named: true } => {
				let reading = div().p_3().text_color(cx.theme().muted_foreground);
				Some(place.child(reading.child("Loading the image\u{2026}")).into_any_element())
			}
			ShownImage::Read { images, .. } if !images.is_empty() => {
				let images = images.iter().enumerate().map(|(index, image)| {
					let toggle = cx.listener(move |this, _, _, cx| this.toggle_difference(index, cx));
					image.render(toggle, cx)
				});
				Some(place.overflow_y_scroll().children(images).into_any_element())
			}
			_ => None,
		}
	}

	/// how the conflict of a file was solved, with the button that brings it back
	fn solved_bar(&self, path: &Path, cx: &Context<Self>) -> Option<Div> {
		let session = self.session.read(cx);
		let solved = session.solved.iter().find(|solved| solved.path == path)?;
		let is_busy = session.is_busy();
		// the index says nothing about lines that only the disk has, such as the ones that i just unstaged
		let is_as_staged = !self.files(cx).any(|file| file.path == path && file.state.has_unstaged());
		let taken = solved.taken.filter(|_| is_as_staged);
		let taken = taken.zip(Waits::of(&self.session, cx));
		let (column, words) = match taken {
			Some((half, waits)) => {
				let words = match solved.is_deleted() {
					true => "used for the whole file, which deletes it",
					false => "used for the whole file",
				};
				let side = &waits.sides[half.place()];
				(Some(half), side.beside(half, words, cx))
			}
			None => {
				let words = match solved.is_deleted() && is_as_staged {
					true => "Resolved by deleting the file",
					false => "Resolved",
				};
				(None, ConflictSide::small("solved", words, cx))
			}
		};
		let reopen = Action::Reopen(Box::new(solved.clone()));
		let change = Button::new("reopen")
			.label("Change")
			.small()
			.flex_none()
			.off(is_busy)
			.debug_selector(|| String::from("reopen"))
			.on_click(cx.listener(move |this, _, _, cx| {
				this.session.update(cx, |session, cx| session.act(reopen.clone(), cx));
			}));
		let bar = ConflictSide::chosen(column, words, change, cx);
		Some(bar.flex_none().debug_selector(|| String::from("solved bar")))
	}

	fn diff(&self, cx: &Context<Self>) -> impl IntoElement + use<> {
		let theme = cx.theme();
		let pane = v_flex().size_full().bg(theme.background);
		let message = |text: String, color: Hsla| {
			let text = Text::new("message".into(), text.into());
			div().p_3().text_color(color).child(text)
		};
		// a file in conflict has no changes to show, and what can be picked of it stands in their place
		let in_conflict = |selection: &Selection| {
			let mut shown = self.files(cx).filter(|file| file.path == selection.shown.path);
			shown.any(|file| matches!(file.state, FileState::Conflicted(_)))
		};
		let selection = self.selection.as_ref();
		let resolves = selection.is_some_and(in_conflict);
		let Some(selection) = selection.filter(|_| !resolves) else {
			if let Loaded::Failed(error) = &self.session.read(cx).in_progress {
				return pane.child(message(error.to_string(), theme.danger));
			}
			return match Waits::of(&self.session, cx) {
				Some(_) if resolves => pane.child(self.resolving.clone()),
				Some(waits) => pane.child(waits.panel(cx)),
				None => pane.child(message(String::from("No file selected"), theme.muted_foreground)),
			};
		};
		let content = match &selection.diff {
			Loaded::Loading => message(String::from("Loading changes…"), theme.muted_foreground).into_any_element(),
			Loaded::Failed(error) => message(error.to_string(), theme.danger).into_any_element(),
			Loaded::Ready(diff) if diff.rows.is_empty() => {
				let words = match self.unchanged.iter().find(|file| file.path == selection.shown.path) {
					Some(file) if file.is_gone => "This file is deleted, and Git lists no change of it.",
					Some(_) => "This file is the same as in the last commit, so Git lists no change.",
					None if self.is_only_in_conflict(&selection.shown.path, cx) => {
						"This file is in conflict, and this change doesn't edit it"
					}
					None => "No content to show",
				};
				message(String::from(words), theme.muted_foreground).into_any_element()
			}
			Loaded::Ready(diff) => {
				let render = cx.processor(|this: &mut Self, range: Range<usize>, _: &mut Window, cx: &mut Context<Self>| {
					let Some(selection) = &this.selection else {
						return Vec::new();
					};
					let Loaded::Ready(diff) = &selection.diff else {
						return Vec::new();
					};
					let rows = diff.rows.iter().enumerate().skip(range.start).take(range.len());
					let selected = SelectedRows::of(&selection.selectable.selection, cx);
					let rows = rows.map(|(index, row)| {
						let (words, row) = this.diff_row(selection, diff, row, index, selected.as_ref(), cx);
						((index, words), row)
					});
					let (drawn, rows) = rows.unzip::<_, _, Vec<_>, Vec<_>>();
					if let Some(selection) = &mut this.selection {
						selection.selectable.drawn = drawn;
					}
					rows
				});
				let count = Self::drawn_rows(selection, diff);
				let image = Self::image(&selection.image, cx);
				let all_rows = px(count as f32 * DiffRow::HEIGHT);
				// beside an image the lines are as tall as they are, and the last one of them can be left out
				let count = match image {
					Some(_) => count,
					None => Gooey::with_room(count, DiffRow::HEIGHT),
				};
				let rows = uniform_list("diff", count, render)
					.track_scroll(&selection.scroll)
					.size_full()
					.font_family(theme.mono_font_family.clone())
					.text_size(px(12.));
				let rows = selection.selectable.pane(
					rows,
					&selection.scroll,
					Self::drawn_rows(selection, diff),
					|this| Some(&mut this.selection.as_mut()?.selectable),
					cx,
				);
				let rows = selection.sideways.pane(div().relative().w_full(), rows).vertical_scrollbar(&selection.scroll);
				let rows = match image {
					// the lines of an svg leave half of the room to it
					Some(_) => rows.flex_none().h(all_rows).max_h(relative(0.5)),
					None => rows.flex_1().min_h_0(),
				};
				v_flex().size_full().children(image).child(rows).into_any_element()
			}
		};
		pane
			.child(self.diff_heading(selection, cx))
			.children(self.solved_bar(&selection.shown.path, cx))
			.child(div().relative().flex_1().min_h_0().child(content))
	}
}

impl Render for WorkingCopy {
	fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
		// the heading of a change says more than the name of a branch
		let width = px(if self.current.is_some() { 420. } else { 360. });
		let panes = h_resizable("working-copy")
			.with_state(&self.split)
			.child(resizable_panel().size(width).size_range(px(240.)..px(700.)).child(self.file_list(cx)))
			.child(resizable_panel().child(self.diff(cx)));
		let held_back = self.held_back(cx);
		v_flex()
			.size_full()
			.children(held_back.map(|reason| {
				// its button has the keyboard, and the arrows still go through the files
				div()
					.key_context("Files")
					.flex_none()
					.on_action(cx.listener(|this, _: &SelectNext, _, cx| this.select_neighbor(true, cx)))
					.on_action(cx.listener(|this, _: &SelectPrevious, _, cx| this.select_neighbor(false, cx)))
					.child(self.bar(reason, cx))
			}))
			// gray and still there to be looked at
			.child(div().flex_1().min_h_0().w_full().when(held_back.is_some(), |panes| panes.opacity(0.5)).child(panes))
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{
			ChangedImage, FileRow, Picked, Resolving, SelectNext, Shown, ShownImage, ToggleStaged, TrashSelected, WorkingCopy,
		},
		crate::{
			command::Effect,
			git::{Action, Done, PushTo, Side},
			sandbox::Sandbox,
			settings::FileView,
			ui::{
				diff_row::Place,
				image_heading::ImageHeading,
				main_window,
				session::{Finished, Loaded, Opened, Refreshed, Session},
				syntax::Shade,
			},
			vcs::{Body, Failure, FileDiff, LineId},
		},
		gpui::{
			AppContext, Entity, KeyDownEvent, KeyUpEvent, Keystroke, Modifiers, MouseButton, Pixels, Point, ScrollDelta,
			ScrollEvent, TestAppContext, TouchPhase, VisualTestContext, point, px,
		},
		gpui_base::TextSelection,
		std::{
			cell::{Cell, RefCell},
			collections::BTreeSet,
			fs,
			fs::Permissions,
			os::unix::fs::{PermissionsExt, symlink},
			path::{Path, PathBuf},
			rc::Rc,
			thread,
			time::{Duration, Instant},
		},
	};

	impl WorkingCopy {
		pub fn resolving(&self) -> &Entity<Resolving> {
			&self.resolving
		}

		/// lets the app work until something is there, as git runs outside of the clock of the test
		#[track_caller]
		fn awaited<Value>(
			cx: &mut VisualTestContext,
			mut found: impl FnMut(&mut VisualTestContext) -> Option<Value>,
		) -> Value {
			let began = Instant::now();
			loop {
				cx.run_until_parked();
				if let Some(value) = found(cx) {
					return value;
				}
				let is_late = began.elapsed() > Duration::from_secs(20);
				assert!(!is_late, "git never answered");
				thread::sleep(Duration::from_millis(5));
			}
		}

		/// the working copy of a repository whose status is known
		fn opened<'app>(
			folder: &Path,
			sandbox: &Sandbox,
			cx: &'app mut TestAppContext,
		) -> (Entity<Self>, Entity<Session>, &'app mut VisualTestContext) {
			cx.update(gpui_component::init);
			let cx = cx.add_empty_window();
			let repository = sandbox.open(folder);
			let session = cx.new(|cx| Session::new(repository, cx));
			let view = cx.update(|window, cx| {
				cx.new(|cx| Self::new(session.clone(), FileView::List, BTreeSet::new(), false, window, cx))
			});
			Self::awaited(cx, |cx| session.read_with(cx, |session, _| session.status.ready().map(drop)));
			(view, session, cx)
		}

		/// the sizes of the images that show, once the diff and they are read
		#[track_caller]
		fn images(view: &Entity<Self>, wanted: &[&str], cx: &mut VisualTestContext) {
			Self::awaited(cx, |cx| {
				view.read_with(cx, |view, _| match &view.selection.as_ref()?.image {
					ShownImage::Read { images, .. } => {
						let words = images.iter().flat_map(ChangedImage::words);
						let sizes = words.map(|words| {
							let size = words.split(" \u{d7}").next();
							size.unwrap_or_default().to_owned()
						});
						(sizes.collect::<Vec<_>>() == wanted).then_some(())
					}
					ShownImage::Unread { .. } => None,
				})
			});
		}

		/// shows a file that git doesn't track, changes the disk behind the back of the app, clicks Stage Hunk and
		/// says how that ended
		fn chunk_staged_after(folder: &Path, sandbox: &Sandbox, change: &dyn Fn()) -> Result<Done, Failure> {
			let mut cx = TestAppContext::single();
			let (view, session, cx) = Self::opened(folder, sandbox, &mut cx);
			let shown = Shown { path: PathBuf::from("new"), untracked: true };
			view.update(cx, |view, cx| view.show(Some((shown, Side::Unstaged)), cx));
			Self::awaited(cx, |cx| {
				view.read_with(cx, |view, _| match &view.selection.as_ref()?.diff {
					Loaded::Ready(_) => Some(()),
					Loaded::Loading => None,
					Loaded::Failed(error) => panic!("the file can be shown: {error}"),
				})
			});
			let ended = Rc::new(RefCell::new(None));
			let heard = Rc::clone(&ended);
			let listening = cx.update(|_, cx| {
				cx.subscribe(&session, move |_, finished: &Finished, _| {
					*heard.borrow_mut() = Some(finished.result.clone());
				})
			});
			change();
			view.update(cx, |view, cx| view.change_chunk(0, 0, cx));
			let result = Self::awaited(cx, |_| ended.borrow_mut().take());
			drop(listening);
			result
		}
	}

	#[test]
	fn toggle_staged_test_box_stays_ticked_while_a_fetch_in_the_background_gives_way() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("ticked", &[("file", b"1\n")]);
		fs::write(folder.join("file"), "2\n").expect("written");
		let (mut opened, _, _server) = Opened::hanging(&sandbox, &folder);
		opened.cx.update(gpui_component::init);
		let session = opened.session.clone();
		let view = opened.cx.add_empty_window().update(|window, cx| {
			cx.new(|cx| {
				let view = FileView::List;
				WorkingCopy::new(session.clone(), view, BTreeSet::new(), false, window, cx)
			})
		});
		opened.until(|session| session.status.ready().is_some());
		let file = Shown { path: PathBuf::from("file"), untracked: false };
		view.update(&mut opened.cx, |view, cx| {
			view.lay_out(cx);
			view.toggle_staged(Some(&file), cx);
		});
		let ticked = |view: &WorkingCopy| view.ticked(&file.path);
		// a refresh from before the click answers while git still waits for the fetch to end
		session.update(&mut opened.cx, |_, cx| cx.emit(Refreshed));
		assert_eq!(view.read_with(&opened.cx, |view, _| ticked(view)), Some(true));
		let mut last = None;
		while last.is_none() {
			opened.until(|_| true);
			last = view.read_with(&opened.cx, |view, cx| match ticked(view) {
				Some(_) => None,
				None => Some(view.session.read(cx).files()[0].state.is_staged_whole()),
			});
		}
		assert_eq!(last, Some(true), "it went back before the file was staged");
	}

	#[test]
	fn toggle_staged_test_box_goes_back_once_its_change_is_stopped_while_it_waits() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("stopped");
		fs::write(folder.join("file"), "2\n").expect("written");
		let goes_on = sandbox.root().join("goes on");
		Sandbox::with_hook(&folder, "pre-push", &Sandbox::waits_for(&goes_on));
		let mut opened = Opened::new(&sandbox, &folder);
		opened.cx.update(gpui_component::init);
		let session = opened.session.clone();
		let view = opened.cx.add_empty_window().update(|window, cx| {
			cx.new(|cx| {
				let view = FileView::List;
				WorkingCopy::new(session.clone(), view, BTreeSet::new(), false, window, cx)
			})
		});
		opened.until(|session| session.status.ready().is_some());
		let push = opened.act(Action::Push(PushTo::main()));
		let file = Shown { path: PathBuf::from("file"), untracked: false };
		let toggle = |opened: &mut Opened| {
			view.update(&mut opened.cx, |view, cx| {
				view.lay_out(cx);
				view.toggle_staged(Some(&file), cx);
				let unfinished = view.session.read(cx).unfinished();
				unfinished.last().expect("a stage").ticket
			})
		};
		let ticked = |opened: &Opened| view.read_with(&opened.cx, |view, _| view.ticked(&file.path));
		let stage = toggle(&mut opened);
		assert_eq!(ticked(&opened), Some(true));
		session.update(&mut opened.cx, |session, cx| session.cancel_activity(stage, cx));
		opened.cx.run_until_parked();
		assert_eq!(ticked(&opened), None);
		let stage = toggle(&mut opened);
		assert_eq!(ticked(&opened), Some(true));
		fs::write(goes_on, "").expect("written");
		opened.result(push).expect("pushed");
		opened.result(stage).expect("staged");
		let staged = sandbox.text(&folder, &["diff", "--cached", "--name-only"]);
		assert_eq!(staged, "file");
	}

	#[test]
	fn toggle_staged_test_box_of_a_stopped_change_goes_back_also_while_the_one_of_another_waits() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("two stopped");
		for name in ["file", "untouched"] {
			fs::write(folder.join(name), "2\n").expect("written");
		}
		let goes_on = sandbox.root().join("goes on");
		Sandbox::with_hook(&folder, "pre-push", &Sandbox::waits_for(&goes_on));
		let mut opened = Opened::new(&sandbox, &folder);
		opened.cx.update(gpui_component::init);
		let session = opened.session.clone();
		let view = opened.cx.add_empty_window().update(|window, cx| {
			cx.new(|cx| {
				let view = FileView::List;
				WorkingCopy::new(session.clone(), view, BTreeSet::new(), false, window, cx)
			})
		});
		opened.until(|session| session.status.ready().is_some());
		let push = opened.act(Action::Push(PushTo::main()));
		let toggle = |opened: &mut Opened, name: &str| {
			let file = Shown { path: PathBuf::from(name), untracked: false };
			view.update(&mut opened.cx, |view, cx| {
				view.lay_out(cx);
				view.toggle_staged(Some(&file), cx);
				let unfinished = view.session.read(cx).unfinished();
				unfinished.last().expect("a stage").ticket
			})
		};
		let stopped = toggle(&mut opened, "file");
		let waits = toggle(&mut opened, "untouched");
		session.update(&mut opened.cx, |session, cx| session.cancel_activity(stopped, cx));
		opened.cx.run_until_parked();
		let boxes = ["file", "untouched"].map(|name| view.read_with(&opened.cx, |view, _| view.ticked(Path::new(name))));
		// the push ends before anything can fail here, so that no program is left behind
		fs::write(goes_on, "").expect("written");
		opened.result(push).expect("pushed");
		opened.result(waits).expect("staged");
		let staged = sandbox.text(&folder, &["diff", "--cached", "--name-only"]);
		assert_eq!(staged, "untouched");
		assert_eq!(boxes, [None, Some(true)]);
	}

	#[test]
	fn tracking_test_heading_names_the_followed_branch_and_says_so_where_there_is_none() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("tracking");
		let tracking = |options: &[&'static str]| {
			sandbox.git(&folder, options);
			let status = smol::block_on(sandbox.open(&folder).status()).expect("a status");
			WorkingCopy::tracking(&status).map(String::from)
		};
		let named = |name: &str| Some(String::from(name));
		assert_eq!(tracking(&["checkout", "--quiet"]), named("origin/main"));
		// a branch on this side can be followed too
		assert_eq!(tracking(&["checkout", "--quiet", "--track", "-b", "local", "main"]), named("main"));
		assert_eq!(tracking(&["checkout", "--quiet", "--no-track", "-b", "topic"]), named("No Tracking"));
		// without a branch there is nothing that could follow one
		assert_eq!(tracking(&["checkout", "--quiet", "--detach"]), None);
		sandbox.git(&folder, &["update-ref", "-d", "refs/remotes/origin/main"]);
		assert_eq!(tracking(&["checkout", "--quiet", "main"]), named("No Tracking"));
	}

	#[test]
	fn tracking_test_new_branch_of_an_empty_clone_names_the_branch_it_follows() {
		let sandbox = Sandbox::new();
		sandbox.repository("empty");
		sandbox.git(sandbox.root(), &["clone", "--quiet", "empty", "clone"]);
		let clone = sandbox.open(&sandbox.root().join("clone"));
		let status = smol::block_on(clone.status()).expect("a status");
		assert_eq!(WorkingCopy::tracking(&status).as_deref(), Some("origin/main"));
	}

	impl Picked<Shown> {
		/// a list whose order is not the one of the names, as a tree with folders has it
		const LISTED: [&'static str; 5] = ["z", "a", "m/x", "b", "m/y"];

		fn file(path: &str) -> Shown {
			Shown { path: PathBuf::from(path), untracked: false }
		}

		fn untracked(path: &str) -> Shown {
			Shown { untracked: true, ..Self::file(path) }
		}

		/// a click on a file of the list, and the names of what is picked after it
		fn clicked_on(&mut self, path: &str, modifiers: Modifiers) -> Vec<String> {
			let listed = Self::LISTED.into_iter().map(Self::file);
			self.click(listed, Self::file(path), modifiers);
			self.names()
		}

		fn names(&self) -> Vec<String> {
			let names = self.keys.iter().map(|shown| shown.path.to_string_lossy().into_owned());
			names.collect()
		}
	}

	#[test]
	fn click_test_files_are_picked_along_the_list_and_a_second_click_keeps_the_file() {
		let (plain, shift, command) = (Modifiers::none(), Modifiers::shift(), Modifiers::command());
		let mut picked = Picked::<Shown>::default();
		// a file stays picked when it is clicked again, where a line would be let go of
		assert_eq!(picked.clicked_on("a", plain), ["a"]);
		assert_eq!(picked.clicked_on("a", plain), ["a"]);
		// a range runs along the list as it is drawn, and not from one name to the other in the alphabet
		assert_eq!(picked.clicked_on("b", shift), ["a", "b", "m/x"]);
		// backwards from the same file, and what was picked stays
		assert_eq!(picked.clicked_on("z", shift), ["a", "b", "m/x", "z"]);
		// command takes one file out and puts one in, and the next range starts there
		assert_eq!(picked.clicked_on("m/x", command), ["a", "b", "z"]);
		assert_eq!(picked.clicked_on("m/y", command), ["a", "b", "m/y", "z"]);
		assert_eq!(picked.clicked_on("b", shift), ["a", "b", "m/y", "z"]);
		assert_eq!(picked.clicked_on("m/x", shift), ["a", "b", "m/x", "m/y", "z"]);
		// a plain click leaves one
		assert_eq!(picked.clicked_on("m/x", plain), ["m/x"]);
		// a range from a file that is not in the list anymore is a click on the one file
		picked.anchor = Some(Picked::file("gone"));
		assert_eq!(picked.clicked_on("z", shift), ["z"]);
		assert_eq!(picked.anchor, Some(Picked::file("z")));
	}

	#[test]
	fn keep_test_file_that_git_begins_to_track_stays_picked_and_what_is_out_of_sight_does_not() {
		let all = [
			Picked::untracked("new"),
			Picked::file("staged since"),
			Picked::file("twice"),
			Picked::untracked("twice"),
			Picked::file("committed"),
			Picked::file("in a closed folder"),
		];
		let mut picked = Picked { keys: BTreeSet::from(all.clone()), anchor: Some(Picked::untracked("new")) };
		// after the space bar the new file is tracked, one file was committed elsewhere and a folder was closed
		let listed = [
			Picked::file("new"),
			Picked::untracked("staged since"),
			Picked::file("twice"),
			Picked::untracked("twice"),
			Picked::file("never picked"),
		];
		picked.keep(listed.into_iter());
		let expected =
			[Picked::file("new"), Picked::untracked("staged since"), Picked::file("twice"), Picked::untracked("twice")];
		assert_eq!(picked.keys, BTreeSet::from(expected));
		// a second press of the space bar still means the file, and a range still starts at it
		assert_eq!(picked.anchor, Some(Picked::file("new")));
		// of a file that is listed twice only the line that was picked stays picked
		picked.keys = BTreeSet::from([Picked::untracked("twice")]);
		picked.keep(all.into_iter());
		assert_eq!(picked.keys, BTreeSet::from([Picked::untracked("twice")]));
		picked.keep(std::iter::empty());
		assert_eq!(picked, Picked::default());
	}

	#[test]
	fn shows_test_diff_is_the_one_of_the_file_clicked_last_for_as_long_as_it_is_picked() {
		let (a, b, c) = (Picked::file("a"), Picked::file("b"), Picked::file("c"));
		let mut picked = Picked { keys: BTreeSet::from([a.clone(), b.clone()]), anchor: None };
		// the clicked file, whatever showed before
		assert_eq!(picked.shows(&b, Some(&a)), Some(&b));
		assert_eq!(picked.shows(&a, None), Some(&a));
		// command took the clicked file out: the diff that showed stays while its file is picked
		assert_eq!(picked.shows(&c, Some(&b)), Some(&b));
		// and when that one is gone too, a file that is still picked shows
		assert_eq!(picked.shows(&c, Some(&c)), Some(&a));
		assert_eq!(picked.shows(&c, None), Some(&a));
		// with nothing picked nothing shows, and never the diff of a file that is not picked
		picked.keys.clear();
		assert_eq!(picked.shows(&a, Some(&b)), None);
	}

	#[test]
	fn chunk_buttons_test_lines_go_one_by_one_only_from_what_is_not_staged_of_a_tracked_file() {
		let buttons = WorkingCopy::chunk_buttons;
		assert_eq!(buttons(Side::Unstaged, false, false), (Some("Discard Hunk"), "Stage Hunk"));
		assert_eq!(buttons(Side::Unstaged, false, true), (Some("Discard Lines"), "Stage Lines"));
		// what is staged is taken out, never thrown away from here
		assert_eq!(buttons(Side::Staged, false, false), (None, "Unstage Hunk"));
		assert_eq!(buttons(Side::Staged, false, true), (None, "Unstage Lines"));
		// a file that git doesn't track has no lines that could go, on whichever side it is asked for
		assert_eq!(buttons(Side::Unstaged, true, false), (None, "Stage Hunk"));
		assert_eq!(buttons(Side::Staged, true, true), (None, "Unstage Lines"));
	}

	impl Picked<Place> {
		/// two files, the first with two chunks, whose changed lines are named below as (file, chunk, line)
		fn sample() -> Vec<FileDiff> {
			let diff = "diff --git a/f b/f\n--- a/f\n+++ b/f\n@@ -1,3 +1,3 @@\n one\n-two\n+2\n three\n@@ -9,2 +9,3 @@\n nine\n+new\n ten\ndiff --git a/g b/g\n--- a/g\n+++ b/g\n@@ -1 +1 @@\n-gone\n+back\n";
			FileDiff::parse(diff.as_bytes()).expect("a readable diff")
		}

		fn place(file: usize, hunk: usize, line: usize) -> Place {
			Place { file, line: LineId { hunk, line } }
		}

		fn clicked(&mut self, place: (usize, usize, usize), modifiers: Modifiers) -> Vec<(usize, usize, usize)> {
			self.pick(&Self::sample(), Self::place(place.0, place.1, place.2), modifiers);
			let lines = self.keys.iter().map(|place| (place.file, place.line.hunk, place.line.line));
			lines.collect()
		}
	}

	#[test]
	fn pick_test_click_shift_and_command_pick_exactly_the_lines_they_say() {
		let (plain, shift, command) = (Modifiers::none(), Modifiers::shift(), Modifiers::command());
		let mut picked = Picked::default();
		// shift without a line clicked before is a plain click
		assert_eq!(picked.clicked((0, 0, 2), shift), [(0, 0, 2)]);
		// a range reaches across chunks and files, and skips the unchanged lines between
		assert_eq!(picked.clicked((1, 0, 0), shift), [(0, 0, 2), (0, 1, 1), (1, 0, 0)]);
		// and backwards from the same line, which keeps the range before
		assert_eq!(picked.clicked((0, 0, 1), shift), [(0, 0, 1), (0, 0, 2), (0, 1, 1), (1, 0, 0)]);
		// command adds one line and takes one away, also one that a range picked
		assert_eq!(picked.clicked((1, 0, 1), command), [(0, 0, 1), (0, 0, 2), (0, 1, 1), (1, 0, 0), (1, 0, 1)]);
		assert_eq!(picked.clicked((0, 1, 1), command), [(0, 0, 1), (0, 0, 2), (1, 0, 0), (1, 0, 1)]);
		// a plain click leaves one line, and a second click on it none
		assert_eq!(picked.clicked((1, 0, 0), plain), [(1, 0, 0)]);
		assert_eq!(picked.clicked((1, 0, 0), plain), []);
		assert_eq!(picked.clicked((0, 0, 1), plain), [(0, 0, 1)]);
		assert_eq!(picked.clicked((0, 0, 2), plain), [(0, 0, 2)]);
	}

	#[test]
	fn pick_test_shift_starts_at_the_line_command_clicked_last_and_keeps_the_lines_picked_before() {
		let (shift, command) = (Modifiers::shift(), Modifiers::command());
		let mut picked = Picked::default();
		// the first lines one by one, then one further down with a line left out between
		assert_eq!(picked.clicked((0, 0, 1), command), [(0, 0, 1)]);
		assert_eq!(picked.clicked((0, 0, 2), command), [(0, 0, 1), (0, 0, 2)]);
		assert_eq!(picked.clicked((1, 0, 0), command), [(0, 0, 1), (0, 0, 2), (1, 0, 0)]);
		// the range runs from that last line, and the line that was left out stays out
		assert_eq!(picked.clicked((1, 0, 1), shift), [(0, 0, 1), (0, 0, 2), (1, 0, 0), (1, 0, 1)]);
		// a line that command let go of is where the next range starts all the same
		assert_eq!(picked.clicked((0, 0, 1), command), [(0, 0, 2), (1, 0, 0), (1, 0, 1)]);
		assert_eq!(picked.clicked((0, 1, 1), shift), [(0, 0, 1), (0, 0, 2), (0, 1, 1), (1, 0, 0), (1, 0, 1)]);
	}

	#[test]
	fn of_chunk_test_lines_picked_elsewhere_never_come_along() {
		let files = Picked::sample();
		let lines =
			|lines: &[usize], hunk: usize| lines.iter().map(|line| LineId { hunk, line: *line }).collect::<BTreeSet<_>>();
		let mut picked = Picked::default();
		// nothing picked: every change of the chunk, and no unchanged line
		assert_eq!(picked.of_chunk(&files, 0, 0), lines(&[1, 2], 0));
		assert_eq!(picked.of_chunk(&files, 1, 0), lines(&[0, 1], 0));
		picked.keys = BTreeSet::from([Picked::place(0, 0, 2), Picked::place(1, 0, 0)]);
		// the picked line of this chunk only, not the one in the other file that has the same chunk number
		assert_eq!(picked.of_chunk(&files, 0, 0), lines(&[2], 0));
		assert_eq!(picked.of_chunk(&files, 1, 0), lines(&[0], 0));
		// a chunk without picked lines is still staged as a whole
		assert_eq!(picked.of_chunk(&files, 0, 1), lines(&[1], 1));
		assert!(picked.has_some_in(0, 0) && !picked.has_some_in(0, 1));
	}

	#[test]
	fn summary_test_counts_and_their_words() {
		assert_eq!(WorkingCopy::summary(&Picked::sample()), "3 hunks, 3 insertions, 2 deletions");
		let one = "diff --git a/f b/f\n--- a/f\n+++ b/f\n@@ -1 +1 @@\n-old\n+new\n";
		let one = FileDiff::parse(one.as_bytes()).expect("a readable diff");
		assert_eq!(WorkingCopy::summary(&one), "1 hunk, 1 insertion, 1 deletion");
		assert_eq!(WorkingCopy::summary(&[FileDiff::too_large()]), "");
	}

	#[test]
	fn summary_test_submodule_counts_no_chunk_and_no_line() {
		let (old, new) = ("a".repeat(40), "b".repeat(40));
		let moved = format!(
			"diff --git a/in b/in\nindex {old}..{new} 160000\n--- a/in\n+++ b/in\n@@ -1 +1 @@\n-Subproject commit {old}\n+Subproject commit {new}\n"
		);
		let summary = |diff: &str| WorkingCopy::summary(&FileDiff::parse(diff.as_bytes()).expect("a readable diff"));
		assert_eq!(summary(&moved), "");
		// the lines of a file that took its place are still counted
		let replaced = format!(
			"diff --git a/in b/in\ndeleted file mode 160000\nindex {old}..{zero}\n--- a/in\n+++ /dev/null\n@@ -1 +0,0 @@\n-Subproject commit {old}\ndiff --git a/in b/in\nnew file mode 100644\nindex {zero}..{new}\n--- /dev/null\n+++ b/in\n@@ -0,0 +1,2 @@\n+one\n+two\n",
			zero = "0".repeat(40)
		);
		assert_eq!(summary(&replaced), "1 hunk, 2 insertions, 0 deletions");
	}

	#[test]
	fn summary_test_image_and_conflict_do_not_count_lines_that_nobody_sees() {
		let image = "diff --git a/i.png b/i.png\nindex 1111111..2222222 100644\nBinary files a/i.png and b/i.png differ\n";
		let image = FileDiff::parse(image.as_bytes()).expect("a readable diff");
		assert_eq!(image[0].body, Body::Binary);
		assert_eq!(WorkingCopy::summary(&image), "");
		let sandbox = Sandbox::new();
		let folder = sandbox.with_two_sides("conflict");
		sandbox.stops(&folder, &["merge", "topic"]);
		let repository = sandbox.open(&folder);
		let file = Path::new("file");
		let conflict = smol::block_on(repository.diff(Side::Unstaged, &[file])).expect("a diff");
		assert!(matches!(conflict[0].body, Body::Conflict(_)));
		assert_eq!(WorkingCopy::summary(&conflict), "");
	}

	#[test]
	fn change_chunk_test_untracked_file_that_changed_after_it_was_shown_is_not_staged() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("unchanged", &[("file", b"1\n")]);
		fs::write(folder.join("new"), "seen\n").expect("written");
		assert_eq!(WorkingCopy::chunk_staged_after(&folder, &sandbox, &|| {}), Ok(Done::Quietly));
		assert_eq!(sandbox.staged(&folder, "new"), b"seen\n");
		for name in ["edited", "linked"] {
			let folder = sandbox.committed(name, &[("file", b"1\n")]);
			let new = folder.join("new");
			fs::write(&new, "seen\n").expect("written");
			let index = sandbox.snapshot(&folder).index;
			let result = WorkingCopy::chunk_staged_after(&folder, &sandbox, &|| match name {
				"edited" => fs::write(&new, "seen\nnever seen\n").expect("written"),
				_ => {
					fs::remove_file(&new).expect("removed");
					symlink("never seen", &new).expect("a link");
				}
			});
			// either exactly what i saw is staged, or nothing is
			assert_eq!(sandbox.snapshot(&folder).index, index, "{name}: {result:?}");
			assert_eq!(result, Err(Failure::ChangedSince), "{name}");
			assert_eq!(sandbox.undoable(&folder), Ok(None), "{name}");
		}
	}

	#[test]
	fn show_test_image_that_was_replaced_shows_anew_and_one_that_did_not_change_is_not_read_again() {
		let sandbox = Sandbox::new();
		let made = |width: &str| ImageHeading::made(&sandbox, "png", "10", width);
		let folder = sandbox.committed("images", &[("a.png", &made("10")), ("text", b"1\n")]);
		fs::write(folder.join("a.png"), made("20")).expect("written");
		fs::write(folder.join("new"), made("30")).expect("written");
		fs::write(folder.join("text"), "2\n").expect("written");
		let mut cx = TestAppContext::single();
		let (view, session, cx) = WorkingCopy::opened(&folder, &sandbox, &mut cx);
		let show = |path: &str, untracked: bool, cx: &mut VisualTestContext| {
			let path = PathBuf::from(path);
			let shown = Shown { path, untracked };
			view.update(cx, |view, cx| view.click_file(shown, Modifiers::none(), cx));
		};
		show("new", true, cx);
		WorkingCopy::images(&view, &["New: 30"], cx);
		// the diff of a binary file that git doesn't track is the same whatever it holds
		fs::write(folder.join("new"), made("40")).expect("written");
		session.update(cx, |session, cx| session.refresh(cx));
		WorkingCopy::images(&view, &["New: 40"], cx);
		show("a.png", false, cx);
		WorkingCopy::images(&view, &["Old: 10", "New: 20"], cx);
		let unpacked = || {
			let entries = sandbox.entries().into_iter();
			entries.filter(|entry| entry.command.contains(" unpack-file ")).count()
		};
		assert_eq!(unpacked(), 1);
		show("a.png", false, cx);
		cx.run_until_parked();
		thread::sleep(Duration::from_millis(500));
		WorkingCopy::images(&view, &["Old: 10", "New: 20"], cx);
		assert_eq!(unpacked(), 1);
		fs::write(folder.join("a.png"), made("50")).expect("written");
		session.update(cx, |session, cx| session.refresh(cx));
		WorkingCopy::images(&view, &["Old: 10", "New: 50"], cx);
		// staged as a whole, the other side takes over with the same image
		sandbox.git(&folder, &["add", "a.png"]);
		session.update(cx, |session, cx| session.refresh(cx));
		WorkingCopy::awaited(cx, |cx| {
			view.read_with(cx, |view, _| {
				let side = view.selection.as_ref()?.side;
				(side == Side::Staged).then_some(())
			})
		});
		WorkingCopy::images(&view, &["Old: 10", "New: 50"], cx);
		// and nothing of it stays for the next file
		show("text", false, cx);
		WorkingCopy::images(&view, &[], cx);
	}

	#[test]
	fn toggle_difference_test_picture_of_what_differs_is_held_until_another_file_shows() {
		let sandbox = Sandbox::new();
		let made = |width: &str| ImageHeading::made(&sandbox, "png", "10", width);
		let old = made("10");
		let folder = sandbox.committed("images", &[("a.png", &old), ("b.png", &old)]);
		fs::write(folder.join("a.png"), made("20")).expect("written");
		fs::write(folder.join("b.png"), made("30")).expect("written");
		fs::write(folder.join("new.png"), made("40")).expect("written");
		let mut cx = TestAppContext::single();
		let (view, _session, cx) = WorkingCopy::opened(&folder, &sandbox, &mut cx);
		let show = |path: &str, sizes: &[&str], cx: &mut VisualTestContext| {
			let shown = Shown { path: PathBuf::from(path), untracked: path == "new.png" };
			view.update(cx, |view, cx| view.click_file(shown, Modifiers::none(), cx));
			WorkingCopy::images(&view, sizes, cx);
		};
		let toggle = |cx: &mut VisualTestContext| {
			view.update(cx, |view, cx| view.toggle_difference(0, cx));
			cx.run_until_parked();
			view.read_with(cx, |view, _| match &view.selection.as_ref()?.image {
				ShownImage::Read { images, .. } => Some(images.first()?.pixels()),
				ShownImage::Unread { .. } => None,
			})
		};
		show("a.png", &["Old: 10", "New: 20"], cx);
		// as wide as the wider one
		assert_eq!(toggle(cx), Some(100 + 200 + 200));
		assert_eq!(toggle(cx), Some(100 + 200));
		assert_eq!(toggle(cx), Some(100 + 200 + 200));
		show("b.png", &["Old: 10", "New: 30"], cx);
		show("a.png", &["Old: 10", "New: 20"], cx);
		// the file starts with both versions again, so this press is the one that asks for the picture
		assert_eq!(toggle(cx), Some(100 + 200 + 200));
		// a new image has nothing to differ from
		show("new.png", &["New: 40"], cx);
		assert_eq!(toggle(cx), Some(400));
	}

	#[test]
	fn diff_test_long_line_scrolls_sideways_until_another_file_shows() {
		let sandbox = Sandbox::new();
		// only blanks that differ have signs, and only where the rest of the line is mostly the same
		let long = "long ".repeat(1_000);
		let folder = sandbox.committed("long", &[("file", format!("    {long}\n").as_bytes()), ("other", b"1\n")]);
		fs::write(folder.join("file"), format!("\t{long}\n")).expect("written");
		fs::write(folder.join("other"), "2\n").expect("written");
		let mut app = TestAppContext::single();
		let mut window = main_window::Shown::new(&sandbox, &folder, &mut app);
		let (file, other) = (window.place("file file"), window.place("file other"));
		let cx = window.cx;
		let signs = |cx: &mut VisualTestContext| {
			let spaces = cx.debug_bounds("signs \u{b7}\u{b7}\u{b7}\u{b7}")?;
			let tab = cx.debug_bounds("signs \u{2192}   ")?;
			assert_eq!(spaces.left(), tab.left());
			Some(tab)
		};
		cx.simulate_click(file, Modifiers::none());
		let place = WorkingCopy::awaited(cx, signs);
		cx.simulate_event(ScrollEvent {
			position: place.center(),
			delta: ScrollDelta::Pixels(point(px(-20.), px(0.))),
			touch_phase: TouchPhase::Started,
			..ScrollEvent::default()
		});
		cx.run_until_parked();
		let moved = signs(cx).map(|signs| place.left() - signs.left());
		assert!(moved.is_some_and(|moved| (moved - px(20.)).abs() <= px(1.)), "{moved:?}");
		cx.simulate_click(other, Modifiers::none());
		WorkingCopy::awaited(cx, |cx| signs(cx).is_none().then_some(()));
		cx.simulate_click(file, Modifiers::none());
		assert_eq!(WorkingCopy::awaited(cx, signs), place);
	}

	impl WorkingCopy {
		/// a window that shows the diff of one file, whose rows are its heading, `one`, `\ttwo` and `three` before and
		/// `\t2` and `3` after, and `four`
		fn of_a_diff<'app>(sandbox: &Sandbox, app: &'app mut TestAppContext) -> main_window::Shown<'app> {
			let folder = sandbox.committed("words", &[("file", b"one\n\ttwo\nthree\nfour\n"), ("other", b"1\n")]);
			fs::write(folder.join("file"), "one\n\t2\n3\nfour\n").expect("written");
			let mut window = main_window::Shown::new(sandbox, &folder, app);
			window.click("file file", Modifiers::none());
			window.place("diff 6");
			window
		}

		/// a place so far from the beginning of the words of a row, behind both of its numbers
		fn in_words(window: &mut main_window::Shown, row: &'static str, across: f32) -> Point<Pixels> {
			window.place(row);
			let row = window.cx.debug_bounds(row).expect("a row");
			point(row.left() + px(101. + across), row.center().y)
		}

		/// what is selected and which lines are picked
		fn selected(window: &mut main_window::Shown) -> (String, Vec<usize>) {
			window.cx.run_until_parked();
			let words = window.cx.update(TextSelection::selected_text);
			let view = window.working_copy();
			let picked = view.read_with(window.cx, |view, _| {
				let picked = &view.selection.as_ref().expect("a file").picked;
				picked.keys.iter().map(|place| place.line.line).collect::<Vec<_>>()
			});
			(words, picked)
		}

		fn drag(window: &mut main_window::Shown, from: Point<Pixels>, to: Point<Pixels>) {
			window.cx.simulate_mouse_down(from, MouseButton::Left, Modifiers::none());
			window.cx.simulate_mouse_move(to, MouseButton::Left, Modifiers::none());
			window.cx.simulate_mouse_up(to, MouseButton::Left, Modifiers::none());
		}
	}

	#[test]
	fn selected_text_test_drag_copies_the_words_as_the_file_has_them_and_picks_no_line() {
		let sandbox = Sandbox::new();
		let mut app = TestAppContext::single();
		let window = &mut WorkingCopy::of_a_diff(&sandbox, &mut app);
		let from = WorkingCopy::in_words(window, "diff 2", 0.);
		let to = WorkingCopy::in_words(window, "diff 4", 300.);
		WorkingCopy::drag(window, from, to);
		assert_eq!(WorkingCopy::selected(window), (String::from("\ttwo\nthree\n\t2"), Vec::new()));
		window.cx.simulate_keystrokes("cmd-c");
		let copied = window.cx.read_from_clipboard().and_then(|item| item.text());
		assert_eq!(copied.as_deref(), Some("\ttwo\nthree\n\t2"));
		// a drag that ends on the line it began on is a click as well for that line
		let from = WorkingCopy::in_words(window, "diff 3", 0.);
		WorkingCopy::drag(window, from, from + point(px(300.), px(0.)));
		assert_eq!(WorkingCopy::selected(window), (String::from("three"), Vec::new()));
	}

	#[test]
	fn selected_text_test_clicks_pick_lines_as_before_and_select_no_words() {
		let sandbox = Sandbox::new();
		let mut app = TestAppContext::single();
		let window = &mut WorkingCopy::of_a_diff(&sandbox, &mut app);
		let [first, last] = ["diff 2", "diff 5"].map(|row| WorkingCopy::in_words(window, row, 10.));
		WorkingCopy::drag(window, first, last);
		assert!(!WorkingCopy::selected(window).0.is_empty());
		for (place, modifiers, picked) in [
			(first, Modifiers::none(), vec![1]),
			(last, Modifiers::shift(), vec![1, 2, 3, 4]),
			(first, Modifiers::command(), vec![2, 3, 4]),
			(last, Modifiers::none(), vec![4]),
		] {
			window.cx.simulate_click(place, modifiers);
			assert_eq!(WorkingCopy::selected(window), (String::new(), picked), "{modifiers:?}");
		}
	}

	#[test]
	fn selected_text_test_refresh_keeps_the_selection_until_the_diff_is_another() {
		let sandbox = Sandbox::new();
		let mut app = TestAppContext::single();
		let window = &mut WorkingCopy::of_a_diff(&sandbox, &mut app);
		let folder = window.session(|session| session.repository.folder().to_path_buf());
		let from = WorkingCopy::in_words(window, "diff 3", 0.);
		WorkingCopy::drag(window, from, from + point(px(300.), px(0.)));
		for (file, words) in [("other", "three"), ("file", "")] {
			fs::write(folder.join(file), "changed\n").expect("written");
			window.settle();
			let view = window.working_copy();
			window.until("the diff", |window| {
				view.read_with(window.cx, |view, _| view.selection.as_ref()?._reading.is_ready().then_some(()))
			});
			assert_eq!(WorkingCopy::selected(window).0, words, "{file}");
		}
	}

	#[test]
	fn diff_row_test_tab_that_took_the_place_of_spaces_is_seen_as_wide_as_they_were() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("signs", &[("file", b"    a b\n")]);
		fs::write(folder.join("file"), "\ta b\n").expect("written");
		let mut app = TestAppContext::single();
		let mut window = main_window::Shown::new(&sandbox, &folder, &mut app);
		let file = window.place("file file");
		window.cx.simulate_click(file, Modifiers::none());
		WorkingCopy::awaited(window.cx, |cx| {
			let spaces = cx.debug_bounds("signs \u{b7}\u{b7}\u{b7}\u{b7}")?;
			let tab = cx.debug_bounds("signs \u{2192}   ")?;
			assert_eq!((spaces.left(), spaces.right()), (tab.left(), tab.right()));
			Some(())
		});
		// the blank between the letters is the same in both
		assert!(window.cx.debug_bounds("signs \u{b7}").is_none());
	}

	#[test]
	fn show_test_refresh_keeps_the_picked_lines_and_the_place_until_the_file_itself_has_changed() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("kept", &[("file", b"1\n"), ("other", b"1\n")]);
		fs::write(folder.join("file"), "2\n").expect("written");
		let mut cx = TestAppContext::single();
		let (view, session, cx) = WorkingCopy::opened(&folder, &sandbox, &mut cx);
		let shown = Shown { path: PathBuf::from("file"), untracked: false };
		view.update(cx, |view, cx| view.click_file(shown.clone(), Modifiers::none(), cx));
		let is_read = |changed: usize, cx: &mut VisualTestContext| {
			WorkingCopy::awaited(cx, |cx| {
				view.read_with(cx, |view, cx| {
					let is_read = view.selection.as_ref()?._reading.is_ready();
					(is_read && view.session.read(cx).files().len() == changed).then_some(())
				})
			});
		};
		is_read(1, cx);
		let (line, place) = (Picked::place(0, 0, 0), point(px(0.), px(-60.)));
		view.update(cx, |view, _| {
			let selection = view.selection.as_mut().expect("a file");
			selection.picked.keys = BTreeSet::from([line]);
			selection.scroll.0.borrow().base_handle.set_offset(place);
		});
		for (written, changed, picked) in [("other", 2, vec![line]), ("file", 2, Vec::new())] {
			fs::write(folder.join(written), "3\n").expect("written");
			let heard = Rc::new(Cell::new(false));
			let hears = Rc::clone(&heard);
			let listening = cx.update(|_, cx| cx.subscribe(&session, move |_, _: &Refreshed, _| hears.set(true)));
			session.update(cx, Session::look_again);
			WorkingCopy::awaited(cx, |_| heard.get().then_some(()));
			drop(listening);
			is_read(changed, cx);
			view.read_with(cx, |view, _| {
				let selection = view.selection.as_ref().expect("a file");
				assert_eq!(selection.shown, shown, "{written}");
				let keys = selection.picked.keys.iter().copied();
				assert_eq!(keys.collect::<Vec<_>>(), picked, "{written}");
				let offset = selection.scroll.0.borrow().base_handle.offset();
				assert_eq!(offset, place, "{written}");
			});
		}
	}

	#[test]
	fn show_test_colors_follow_the_text_and_stay_while_lines_are_staged() {
		let sandbox = Sandbox::new();
		let old = "/*\n1\n2\n3\n4\nif 5\n*/\nlet a = 1;\nlet b = 2;\n";
		let folder = sandbox.committed("colors", &[("a.rs", old.as_bytes())]);
		let new = old.replace("if 5", "if 6").replace("= 2", "= 3");
		fs::write(folder.join("a.rs"), new).expect("written");
		let mut cx = TestAppContext::single();
		let (view, session, cx) = WorkingCopy::opened(&folder, &sandbox, &mut cx);
		let shown = Shown { path: PathBuf::from("a.rs"), untracked: false };
		view.update(cx, |view, cx| view.click_file(shown, Modifiers::none(), cx));
		let colors = |view: &WorkingCopy| {
			let diff = view.selection.as_ref()?.diff.ready()?;
			Some((diff.files.clone(), diff.rows.colored_words()))
		};
		let has = |colors: &[(usize, String, Shade)], words: &str, shade: Shade| {
			colors.iter().any(|(_, colored, is)| colored == words && *is == shade)
		};
		let (before, _) = WorkingCopy::awaited(cx, |cx| {
			let (files, colors) = view.read_with(cx, |view, _| colors(view))?;
			let done = has(&colors, "if 6", Shade::Comment) && has(&colors, "2", Shade::Number);
			done.then_some((files, colors))
		});
		// the first moment that shows the next diff has the colors of the lines that are still there
		let first = Rc::new(RefCell::new(None));
		let seen = Rc::clone(&first);
		let looking = cx.update(|_, cx| {
			cx.observe(&view, move |view, cx| {
				let colors = colors(view.read(cx)).filter(|(files, _)| *files != before);
				let mut seen = seen.borrow_mut();
				if seen.is_none() {
					*seen = colors.map(|(_, colors)| colors);
				}
			})
		});
		let staged = old.replace("if 5", "if 6");
		fs::write(sandbox.root().join("staged"), staged).expect("written");
		let hash = sandbox.text(&folder, &["hash-object", "-w", "../staged"]);
		let entry = String::leak(format!("100644,{hash},a.rs"));
		sandbox.git(&folder, &["update-index", "--cacheinfo", entry]);
		session.update(cx, Session::look_again);
		let colors = WorkingCopy::awaited(cx, |_| first.borrow_mut().take());
		drop(looking);
		assert!(has(&colors, "if 6", Shade::Comment), "{colors:?}");
		assert!(has(&colors, "3", Shade::Number), "{colors:?}");
	}

	#[test]
	fn show_test_file_that_grew_too_large_for_colors_has_none_left_of_the_time_before() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("grown", &[("kept", b"1\n")]);
		let code = "let a = 1;\n";
		fs::write(folder.join("a.rs"), code).expect("written");
		let mut cx = TestAppContext::single();
		let (view, session, cx) = WorkingCopy::opened(&folder, &sandbox, &mut cx);
		let shown = Shown { path: PathBuf::from("a.rs"), untracked: true };
		view.update(cx, |view, cx| view.click_file(shown, Modifiers::none(), cx));
		let rows = |view: &WorkingCopy| {
			let diff = view.selection.as_ref()?.diff.ready()?;
			Some((diff.rows.len(), diff.rows.colored_words()))
		};
		WorkingCopy::awaited(cx, |cx| {
			let (_, colors) = view.read_with(cx, |view, _| rows(view))?;
			(colors.len() == 2).then_some(())
		});
		// by now the line is a part of a comment, and no code any more
		let line = format!("{}\n", "x".repeat(999));
		let large = format!("/*\n{code}{}*/\n", line.repeat(1100));
		fs::write(folder.join("a.rs"), large).expect("written");
		session.update(cx, Session::look_again);
		let colors = WorkingCopy::awaited(cx, |cx| {
			let is_done = view.read_with(cx, |view, _| {
				let coloring = view.selection.as_ref()?.coloring.as_ref()?;
				Some(coloring.is_ready())
			})?;
			let (count, colors) = view.read_with(cx, |view, _| rows(view))?;
			(is_done && count > 1000).then_some(colors)
		});
		assert_eq!(colors, []);
	}

	#[test]
	fn show_test_file_that_became_a_link_has_no_colors_left_of_the_time_before() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("linked", &[("a.rs", b"let a = 1;\n")]);
		fs::write(folder.join("a.rs"), "let a = 2;\n").expect("written");
		let mut cx = TestAppContext::single();
		let (view, session, cx) = WorkingCopy::opened(&folder, &sandbox, &mut cx);
		let shown = Shown { path: PathBuf::from("a.rs"), untracked: false };
		view.update(cx, |view, cx| view.click_file(shown, Modifiers::none(), cx));
		let shown = |view: &WorkingCopy| {
			let diff = view.selection.as_ref()?.diff.ready()?;
			Some((diff.files.len(), diff.rows.colored_words()))
		};
		WorkingCopy::awaited(cx, |cx| {
			let (_, colors) = view.read_with(cx, |view, _| shown(view))?;
			(colors.len() == 4).then_some(())
		});
		fs::remove_file(folder.join("a.rs")).expect("removed");
		symlink("b.rs", folder.join("a.rs")).expect("a link");
		session.update(cx, Session::look_again);
		let colors = WorkingCopy::awaited(cx, |cx| {
			let (files, colors) = view.read_with(cx, |view, _| shown(view))?;
			(files == 2).then_some(colors)
		});
		assert_eq!(colors, []);
	}

	#[test]
	fn show_test_image_that_could_not_be_read_is_read_again_by_a_refresh() {
		let sandbox = Sandbox::new();
		let made = |width: &str| ImageHeading::made(&sandbox, "png", "10", width);
		let old = made("10");
		let folder = sandbox.committed("images", &[("a.png", &old), ("plain", &old)]);
		fs::write(folder.join("a.png"), made("20")).expect("written");
		fs::remove_file(folder.join("plain")).expect("removed");
		let mut cx = TestAppContext::single();
		let (view, session, cx) = WorkingCopy::opened(&folder, &sandbox, &mut cx);
		// nothing that git has can pass through the disk while a file stands in the way
		let blocked = sandbox.root().join("downloads");
		let failed = "Old: Couldn't write to the disk: not a directory ()";
		// only what it holds says that the second one is an image, and nobody could look at that
		for (path, before, after) in
			[("a.png", &[failed, "New: 20"][..], &["Old: 10", "New: 20"][..]), ("plain", &[failed], &["Old: 10"])]
		{
			fs::write(&blocked, "").expect("written");
			let shown = Shown { path: PathBuf::from(path), untracked: false };
			view.update(cx, |view, cx| view.click_file(shown, Modifiers::none(), cx));
			WorkingCopy::images(&view, before, cx);
			fs::remove_file(&blocked).expect("removed");
			session.update(cx, |session, cx| session.refresh(cx));
			WorkingCopy::images(&view, after, cx);
			fs::remove_dir(&blocked).expect("removed");
		}
	}

	#[test]
	fn drawn_rows_test_large_new_image_that_shows_is_not_called_too_large_to_show() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("images", &[("text", b"1\n")]);
		let bmp = ImageHeading::made(&sandbox, "bmp", "1700", "1300");
		fs::write(folder.join("a.bmp"), bmp).expect("written");
		let mut cx = TestAppContext::single();
		let (view, _, cx) = WorkingCopy::opened(&folder, &sandbox, &mut cx);
		let shown = Shown { path: PathBuf::from("a.bmp"), untracked: true };
		view.update(cx, |view, cx| view.click_file(shown, Modifiers::none(), cx));
		WorkingCopy::images(&view, &["New: 1300"], cx);
		let rows = view.read_with(cx, |view, _| {
			let selection = view.selection.as_ref().expect("a file");
			let diff = selection.diff.ready().expect("a diff");
			let rows = &diff.rows[..WorkingCopy::drawn_rows(selection, diff)];
			rows.iter().map(|row| row.words().to_owned()).collect::<Vec<_>>()
		});
		assert!(rows.iter().all(|row| !row.contains("Too large to show")), "{rows:?}");
	}

	#[test]
	fn select_neighbor_test_last_file_comes_back_into_sight_once_it_was_scrolled_away() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("away", &[("file", b"1\n")]);
		for number in 10..70 {
			fs::write(folder.join(format!("new-{number}")), "1\n").expect("written");
		}
		let mut app = TestAppContext::single();
		let mut shown = main_window::Shown::new(&sandbox, &folder, &mut app);
		let first = shown.place("file new-10");
		for _ in 0..60 {
			shown.cx.simulate_keystrokes("down");
		}
		let last = shown.cx.debug_bounds("file new-69").expect("a row");
		shown.cx.simulate_event(ScrollEvent {
			position: first,
			delta: ScrollDelta::Pixels(point(px(0.), px(9000.))),
			..ScrollEvent::default()
		});
		shown.cx.run_until_parked();
		assert_eq!(shown.cx.debug_bounds("file new-69"), None);
		shown.cx.simulate_keystrokes("down");
		assert_eq!(shown.cx.debug_bounds("file new-69"), Some(last));
	}

	#[test]
	fn show_test_file_of_a_change_of_jj_shows_what_changed_and_nothing_commits_from_an_index() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("shown");
		sandbox.jj_commit(&folder, "first");
		fs::write(folder.join("first.txt"), "second").expect("written");
		let mut opened = Opened::with(sandbox.open_jj(&folder));
		opened.cx.update(gpui_component::init);
		let session = opened.session.clone();
		let view = opened.cx.add_empty_window().update(|window, cx| {
			cx.new(|cx| WorkingCopy::new(session, FileView::AllFiles, BTreeSet::new(), false, window, cx))
		});
		let file = Shown { path: PathBuf::from("first.txt"), untracked: false };
		view.update(&mut opened.cx, |view, cx| {
			assert!(view.commit_area().is_none());
			view.picked.keys.insert(file.clone());
			view.show(Some((file, Side::Unstaged)), cx);
			view.list_tracked(cx);
		});
		let cx = opened.cx.clone();
		opened.until(|_| {
			view.read_with(&cx, |view, _| {
				let diff = view.selection.as_ref().and_then(|selection| selection.diff.ready());
				view.tracked == [Path::new("first.txt")] && diff.is_some_and(|diff| diff.files.len() == 1)
			})
		});
	}
	impl main_window::Shown<'_> {
		/// waits until something is there or gone
		#[track_caller]
		fn has(&mut self, selector: &'static str, wanted: bool) {
			self.until(selector, |shown| (shown.cx.debug_bounds(selector).is_some() == wanted).then_some(()));
		}

		/// waits until the files are saved and nothing says any more that they may not be
		#[track_caller]
		fn is_saved(&mut self) {
			self.until("saved", |shown| shown.session(|session| matches!(session.saved, Some(Ok(_)))).then_some(()));
			self.has("bar", false);
		}

		/// presses enter and lets go of it, which is when a button takes it
		fn press_enter(&mut self) {
			let keystroke = Keystroke::parse("enter").expect("a key");
			self.cx.simulate_event(KeyDownEvent {
				keystroke: keystroke.clone(),
				is_held: false,
				prefer_character_input: false,
			});
			self.cx.simulate_event(KeyUpEvent { keystroke });
			self.cx.run_until_parked();
		}

		/// the working copy of a repository of jj
		pub fn of_jj<'app>(sandbox: &Sandbox, folder: &Path, app: &'app mut TestAppContext) -> main_window::Shown<'app> {
			let mut shown = main_window::Shown::with_jj(sandbox, folder, app);
			shown.cx.simulate_keystrokes("cmd-2");
			shown.place("description");
			shown
		}
	}

	#[test]
	fn file_list_test_no_boxes_and_no_staging_in_jj() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.jj_clone();
		sandbox.jj_commit(&folder, "one");
		for name in ["one.txt", "two"] {
			fs::write(folder.join(name), "1\n").expect("written");
		}
		let mut app = TestAppContext::single();
		let mut shown = main_window::Shown::of_jj(&sandbox, &folder, &mut app);
		shown.place("file one.txt");
		shown.cx.simulate_keystrokes("down");
		shown.place("diff 1");
		assert!(shown.cx.debug_bounds("box one.txt").is_none());
		let can = |shown: &mut main_window::Shown, action: &dyn gpui::Action| {
			shown.cx.update(|window, cx| window.is_action_available(action, cx))
		};
		assert!(can(&mut shown, &SelectNext), "the list has the keyboard");
		assert!(!can(&mut shown, &ToggleStaged) && can(&mut shown, &TrashSelected));
		let commands = sandbox.entries().len();
		// where a file has its box in git, and a line that is picked and let go of in turns
		for row in ["file one.txt", "diff 1"] {
			let row = shown.cx.debug_bounds(row).expect("a row");
			for across in 1..20 {
				let place = point(row.left() + row.size.width * (across as f32 / 20.), row.center().y);
				shown.cx.simulate_click(place, Modifiers::none());
			}
		}
		shown.cx.simulate_keystrokes("space");
		shown.cx.run_until_parked();
		assert!(!shown.asks() && folder.join("one.txt").exists());
		assert_eq!(WorkingCopy::selected(&mut shown).1, [0]);
		// the save of a refresh is none of their doing
		let ran = sandbox.entries().split_off(commands).into_iter();
		let wrote = ran.filter(|entry| entry.effect == Effect::Writes && !entry.command.ends_with("util snapshot"));
		assert_eq!(wrote.map(|entry| entry.command).collect::<Vec<_>>(), [""; 0]);
		// the fifth of the things that its menu has
		shown.open_menu("file one.txt");
		shown.cx.simulate_keystrokes("down down down down down enter");
		// the history of the file is another view
		shown.has("description", false);
		// git has all of that
		let beside = sandbox.root().join("beside");
		fs::write(beside.join("one.txt"), "1\n").expect("written");
		shown.open(&beside);
		shown.cx.simulate_keystrokes("cmd-1");
		shown.place("box one.txt");
		assert!(can(&mut shown, &ToggleStaged) && can(&mut shown, &TrashSelected));
	}

	#[test]
	fn file_menu_test_jj_restores_trashes_and_ignores_with_one_undo_for_each() {
		let sandbox = Sandbox::with_trash();
		let (folder, _) = sandbox.jj_clone();
		sandbox.jj_commit(&folder, "one");
		for name in ["one.txt", "new.log"] {
			fs::write(folder.join(name), "1\n").expect("written");
		}
		let mut app = TestAppContext::single();
		let mut shown = main_window::Shown::of_jj(&sandbox, &folder, &mut app);
		let undo = |shown: &mut main_window::Shown, gone: &'static str| {
			shown.has(gone, false);
			shown.click("undo reported", Modifiers::none());
			shown.has(gone, true);
			shown.until("at rest", |shown| shown.session(|session| !session.is_busy()).then_some(()));
		};
		// restore asks first
		shown.open_menu("file one.txt");
		shown.cx.simulate_keystrokes("down down enter");
		assert!(shown.asks());
		shown.cx.simulate_keystrokes("enter");
		undo(&mut shown, "file one.txt");
		assert_eq!(fs::read_to_string(folder.join("one.txt")).expect("there"), "1\n");
		// the trash doesn't, neither by the menu nor by the key
		shown.open_menu("file one.txt");
		shown.cx.simulate_keystrokes("down down down enter");
		shown.until("trashed", |_| (!folder.join("one.txt").exists()).then_some(()));
		shown.until("at rest", |shown| shown.session(|session| !session.is_busy()).then_some(()));
		shown.click("undo reported", Modifiers::none());
		shown.until("back", |_| folder.join("one.txt").exists().then_some(()));
		shown.until("at rest", |shown| shown.session(|session| !session.is_busy()).then_some(()));
		shown.click("file new.log", Modifiers::none());
		shown.cx.simulate_keystrokes("cmd-backspace");
		undo(&mut shown, "file new.log");
		// every file goes back at once from the menu bar
		shown.cx.dispatch_action(crate::ui::DiscardAll);
		shown.cx.run_until_parked();
		assert!(shown.asks());
		shown.cx.simulate_keystrokes("enter");
		undo(&mut shown, "file new.log");
		// the last entry but one opens a menu of its own, whose first entry is about the file alone
		shown.open_menu("file new.log");
		shown.cx.simulate_keystrokes("up up right enter");
		shown.place("file .gitignore");
		undo(&mut shown, "file new.log");
		assert!(!folder.join(".gitignore").exists());
	}

	#[test]
	fn file_list_test_conflict_is_marked_and_one_of_before_says_so() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.jj_clone();
		sandbox.jj_conflict(&folder);
		sandbox.jj(&folder, &["new"]);
		fs::write(folder.join("fine"), "1\n").expect("written");
		let mut app = TestAppContext::single();
		let mut shown = main_window::Shown::of_jj(&sandbox, &folder, &mut app);
		shown.place("conflict both");
		shown.place("file fine");
		assert!(shown.cx.debug_bounds("conflict fine").is_none());
		shown.working_copy().read_with(shown.cx, |view, cx| {
			assert!(view.is_only_in_conflict(Path::new("both"), cx));
			assert!(!view.is_only_in_conflict(Path::new("fine"), cx));
		});
	}

	#[test]
	fn file_list_test_files_left_out_come_last_and_say_why() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.jj_clone();
		sandbox.jj(&folder, &["config", "set", "--repo", "snapshot.max-new-file-size", "10"]);
		fs::create_dir(folder.join("a")).expect("a folder");
		fs::write(folder.join("a/large"), "12345678901").expect("written");
		fs::write(folder.join("small"), "1").expect("written");
		let mut app = TestAppContext::single();
		let mut shown = main_window::Shown::of_jj(&sandbox, &folder, &mut app);
		for view in [FileView::List, FileView::Tree, FileView::AllFiles] {
			shown.working_copy().update(shown.cx, |working_copy, cx| working_copy.set_view(view, cx));
			let (small, large) = (shown.place("file small"), shown.place("left out a/large"));
			assert!(small.y < large.y, "{view:?}");
			let is_last = |view: &WorkingCopy| matches!(view.rows.last(), Some(FileRow::LeftOut { .. }));
			assert!(shown.working_copy().read_with(shown.cx, |view, _| is_last(view)), "{view:?}");
		}
		// neither a click nor the arrows pick it
		shown.click("left out a/large", Modifiers::none());
		shown.cx.simulate_keystrokes("down down down");
		let picked = shown.working_copy().read_with(shown.cx, |view, _| view.picked.keys.clone());
		assert_eq!(picked, BTreeSet::from([Shown { path: PathBuf::from("small"), untracked: false }]));
		let place = shown.place("left out a/large");
		shown.cx.simulate_mouse_move(place, None, Modifiers::none());
		shown.cx.executor().advance_clock(Duration::from_secs(1));
		shown.place("hint Left out because it's larger than 10 bytes. Right-click to track it anyway");
	}

	#[test]
	fn discard_chunk_test_picked_lines_of_the_current_change_go_back_after_a_yes() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.jj_clone();
		fs::write(folder.join("lines"), "1\n2\n3\n").expect("written");
		sandbox.jj(&folder, &["commit", "--message=lines"]);
		fs::write(folder.join("lines"), "one\n2\nthree\n").expect("written");
		let read = || fs::read_to_string(folder.join("lines")).expect("the file");
		let mut app = TestAppContext::single();
		let mut shown = main_window::Shown::of_jj(&sandbox, &folder, &mut app);
		shown.click("file lines", Modifiers::none());
		shown.place("restore hunk 0");
		// the row above the hunk names the file
		let lines = shown.working_copy().read_with(shown.cx, |view, _| {
			let Some(Loaded::Ready(diff)) = view.selection.as_ref().map(|selection| &selection.diff) else {
				panic!("no diff")
			};
			let rows = diff.rows.iter().enumerate().filter(|(_, row)| row.place().is_some()).map(|(index, _)| index);
			rows.collect::<Vec<_>>()
		});
		assert_eq!(lines.len(), 4);
		for index in &lines[..2] {
			let selector = ["diff 0", "diff 1", "diff 2", "diff 3", "diff 4", "diff 5", "diff 6"][*index];
			shown.click(selector, Modifiers::command());
		}
		shown.click("restore hunk 0", Modifiers::none());
		shown.until("asked", |shown| shown.asks().then_some(()));
		assert_eq!(read(), "one\n2\nthree\n");
		shown.cx.simulate_keystrokes("enter");
		shown.until("restored", |_| (read() == "1\n2\nthree\n").then_some(()));
		shown.settle();
		shown.cx.simulate_keystrokes("cmd-z");
		shown.until("undone", |_| (read() == "one\n2\nthree\n").then_some(()));
	}

	#[test]
	fn bar_test_setting_off_and_enter_refreshes() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.jj_clone();
		sandbox.runner().save_when_asked(true);
		fs::write(folder.join("one"), "1\n").expect("written");
		let mut app = TestAppContext::single();
		let mut shown = main_window::Shown::of_jj(&sandbox, &folder, &mut app);
		shown.place("bar Refresh");
		assert!(shown.cx.debug_bounds("file one").is_none());
		shown.press_enter();
		shown.is_saved();
		// the keyboard is back in the list, until the next edit gives it to the button again
		shown.place("file one");
		shown.cx.simulate_keystrokes("down");
		shown.place("diff 1");
		fs::write(folder.join("two"), "2\n").expect("written");
		shown.settle();
		shown.has("bar", true);
		assert!(shown.cx.debug_bounds("file two").is_none());
		shown.cx.simulate_keystrokes("down");
		shown.press_enter();
		shown.is_saved();
		shown.place("file two");
	}

	#[test]
	fn bar_test_git_lfs_is_saved_only_by_a_click() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.jj_clone();
		fs::write(folder.join(".gitattributes"), "*.bin filter=lfs\n").expect("written");
		let mut app = TestAppContext::single();
		let mut shown = main_window::Shown::of_jj(&sandbox, &folder, &mut app);
		shown.place("bar");
		shown.click("bar Refresh", Modifiers::none());
		shown.is_saved();
		shown.place("file .gitattributes");
	}

	#[test]
	fn bar_test_git_halfway_stays_until_git_is_done() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.jj_clone();
		let waits = folder.join(".git/MERGE_HEAD");
		fs::write(&waits, format!("{}\n", sandbox.jj_id(&folder, "@-"))).expect("written");
		let mut app = TestAppContext::single();
		let mut shown = main_window::Shown::of_jj(&sandbox, &folder, &mut app);
		shown.place("bar Refresh");
		shown.press_enter();
		shown.settle();
		shown.place("bar Refresh");
		fs::remove_file(waits).expect("removed");
		shown.press_enter();
		shown.is_saved();
	}

	#[test]
	fn bar_test_another_jj_has_no_button_and_goes_by_itself() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.jj_clone();
		let mut other = sandbox.jj_in_terminal(&folder);
		fs::write(folder.join("one"), "1\n").expect("written");
		let mut app = TestAppContext::single();
		let mut shown = main_window::Shown::of_jj(&sandbox, &folder, &mut app);
		shown.place("bar");
		assert!(shown.cx.debug_bounds("bar Refresh").is_none());
		fs::write(sandbox.root().join("may end"), "").expect("written");
		assert!(other.wait().expect("ended").success());
		shown.is_saved();
		shown.place("file one");
	}

	#[test]
	fn bar_test_stale_working_copy_is_updated_by_its_button() {
		let sandbox = Sandbox::new();
		let first = sandbox.jj_repository("first");
		sandbox.jj_commit(&first, "one");
		sandbox.jj(&first, &["workspace", "add", "../clone"]);
		let folder = sandbox.root().join("clone");
		fs::write(folder.join("edit"), "1\n").expect("written");
		assert!(smol::block_on(sandbox.open_jj(&folder).reading(false)).saved.is_ok());
		sandbox.jj(&first, &["abandon", "clone@"]);
		let mut app = TestAppContext::single();
		let mut shown = main_window::Shown::of_jj(&sandbox, &folder, &mut app);
		shown.place("bar Update");
		assert!(folder.join("edit").exists());
		shown.press_enter();
		shown.is_saved();
		assert!(!folder.join("edit").exists());
	}

	#[test]
	fn bar_test_save_that_failed_shows_why() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.jj_clone();
		let state = folder.join(".jj/working_copy");
		let allow = |mode| fs::set_permissions(&state, Permissions::from_mode(mode)).expect("a mode");
		allow(0o500);
		let mut app = TestAppContext::single();
		let mut shown = main_window::Shown::of_jj(&sandbox, &folder, &mut app);
		shown.click("bar Show Why", Modifiers::none());
		let is_told = shown.asks();
		allow(0o700);
		assert!(is_told);
		shown.cx.simulate_keystrokes("escape");
		shown.click("bar Refresh", Modifiers::none());
		shown.is_saved();
	}
}
