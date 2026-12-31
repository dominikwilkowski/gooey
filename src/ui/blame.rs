use {
	super::{
		Gooey, SelectNext, SelectPrevious, ShowCommit,
		browser::{BlameWindow, CommitWanted},
		copied::CopiedHash,
		diff_row::DiffRow,
		file_row::FileRow,
		history::{History, When},
		message_images::MessageImages,
		open_menu::{ContextMenu, OpenMenu},
		row_selection::{DrawnRow, SelectedRows, Spot},
		session::{Loaded, Session},
		sideways::Sideways,
		sticky::StickyHeading,
		syntax::{Shades, Shading},
		text_pane::TextPane,
	},
	crate::git::{Blame, BlamedCommit, Body, Commit, Content, FileDiff, GitError, Repository},
	gpui::{
		AnyElement, App, AppContext, Bounds, ClickEvent, ClipboardItem, Context, Div, Entity, FocusHandle, FontWeight,
		HighlightStyle, HitboxBehavior, Hsla, IntoElement, ObjectFit, ParentElement, Pixels, Point, Render, RenderImage,
		ScrollStrategy, SharedString, Stateful, Styled, StyledImage, StyledText, Subscription, SvgRenderer, Task,
		TextLayout, UniformListDecoration, UniformListScrollHandle, Window, black, canvas, combine_highlights, div, img,
		prelude::*, px, relative, rgb, size, uniform_list, white,
	},
	gpui_base::TextSelectionHandle,
	gpui_component::{
		ActiveTheme, ElementExt, Icon, Sizable, h_flex,
		input::{Enter, Input, InputEvent, InputState},
		menu::{PopupMenu, PopupMenuItem},
		scroll::ScrollableElement,
		v_flex,
	},
	gpui_kit_assets::IconName,
	jiff::tz::TimeZone,
	std::{
		ffi::OsString,
		io::ErrorKind,
		mem,
		ops::Range,
		os::unix::ffi::OsStringExt,
		path::{Path, PathBuf},
		sync::Arc,
	},
	unicode_segmentation::GraphemeCursor,
};

/// a commit that lines of the file come from, ready to be drawn beside them
struct Origin {
	commit: BlamedCommit,
	author: SharedString,
	day: SharedString,
	/// what the pointer finds out
	hint: SharedString,
	/// how new the commit is among those of the file, from zero to one
	newness: f32,
}

/// which commit each line of the file comes from
struct Origins {
	commits: Vec<Origin>,
	of_lines: Vec<usize>,
}

impl Origins {
	fn of(blame: Blame, zone: &TimeZone) -> Self {
		let whens = blame.commits.iter().map(|commit| commit.author.when);
		let mut whens = whens.collect::<Vec<_>>();
		whens.sort_unstable();
		whens.dedup();
		let commits = blame.commits.into_iter().map(|commit| {
			// by its place among the others, because one very old commit would make all others look alike
			let place = whens.partition_point(|when| *when < commit.author.when);
			let newness = place as f32 / whens.len().saturating_sub(1).max(1) as f32;
			let author = commit.author.name.to_string_lossy();
			let (author, day, hint) = match commit.is_uncommitted() {
				true => (String::from("Not committed"), String::new(), String::from("This change isn't in any commit yet")),
				false => (
					author.clone().into_owned(),
					When::day(commit.author.when, zone),
					format!("{}\n{author}, {}", commit.summary.to_string_lossy(), When::exact(commit.author.when, zone)),
				),
			};
			Origin { author: author.into(), day: day.into(), hint: hint.into(), newness, commit }
		});
		Self { commits: commits.collect(), of_lines: blame.lines.iter().map(|line| line.commit).collect() }
	}

	fn at(&self, line: usize) -> Option<&Origin> {
		self.commits.get(*self.of_lines.get(line)?)
	}

	/// the lines around one that stand together and come from one commit
	fn together(&self, line: usize) -> Option<Range<usize>> {
		let commit = self.of_lines.get(line)?;
		let is_other = |other: &usize| other != commit;
		let first = self.of_lines[..line].iter().rposition(is_other);
		let end = self.of_lines[line..].iter().position(is_other);
		Some(first.map_or(0, |first| first + 1)..end.map_or(self.of_lines.len(), |end| line + end))
	}

	/// whether a line is the first of those that stand together and come from one commit
	fn begins(&self, line: usize) -> bool {
		line == 0 || self.of_lines.get(line - 1) != self.of_lines.get(line)
	}
}

/// what there is to see of a file
enum Shown {
	Lines {
		texts: Vec<SharedString>,
		/// the lines as the file has them, with the tabs that are drawn as spaces
		sources: Vec<SharedString>,
		/// read after the lines, because git walks through the history for it
		origins: Loaded<Origins>,
		/// the colors of the code from the top, which come after the lines and can end before the last one
		shades: Vec<Shades>,
	},
	Image(Arc<RenderImage>),
	/// what the file is, where it has neither lines nor an image to show
	Words(SharedString),
}

impl Shown {
	fn words(words: impl Into<SharedString>) -> Self {
		Self::Words(words.into())
	}

	/// what a file of the repository looks like, with its lines exactly as in a diff
	async fn of(
		repository: &Repository,
		path: &Path,
		commit: Option<&str>,
		renderer: SvgRenderer,
	) -> Result<Self, GitError> {
		let mut bytes = match repository.file_content(path, commit).await {
			Err(GitError::FileUnreadable(ErrorKind::NotFound)) => {
				return Ok(Self::words("This file is gone"));
			}
			Err(GitError::FileUnreadable(ErrorKind::IsADirectory)) => {
				return Ok(Self::words("This file is gone and there's a folder in its place"));
			}
			content => match content? {
				Content::File(bytes) => bytes,
				Content::Link(target) => {
					let target = String::from_utf8_lossy(&target);
					let words = format!("This is a symlink to \u{201c}{target}\u{201d}");
					return Ok(Self::words(words));
				}
				Content::Submodule(commit) => {
					let commit = Commit::short(&commit);
					return Ok(Self::words(format!("This is a submodule at commit {commit}")));
				}
				Content::TooLarge => return Ok(Self::words("This file is too large to show")),
			},
		};
		if MessageImages::is_image(&bytes) {
			let image = MessageImages::alone(repository, bytes, renderer).await;
			let words = "This image is damaged or too large to show";
			return Ok(image.map_or_else(|| Self::words(words), Self::Image));
		}
		if commit.is_none() && bytes.len() <= FileDiff::DISPLAY_LIMIT {
			bytes = repository.converted(path).await?;
		}
		Ok(match FileDiff::added(&bytes).body {
			Body::Binary => Self::words("This is a binary file"),
			Body::TooLarge => Self::words("This file is too large to show line by line"),
			Body::Text(hunks) if hunks.is_empty() => Self::words("This file is empty"),
			Body::Text(hunks) => {
				let lines = hunks.iter().flat_map(|hunk| &hunk.lines);
				let lines = lines.map(|line| DiffRow::text_and_source(&line.content));
				let (texts, sources) = lines.unzip();
				Self::Lines { texts, sources, origins: Loaded::Loading, shades: Vec::new() }
			}
			// only git says that of a file
			Body::Conflict(_) => Self::words("This file is in conflict"),
		})
	}
}

/// the places of some words in the lines of a file
#[derive(Default)]
struct Hits {
	/// each as its line and the bytes in it, from the top
	places: Vec<(usize, Range<usize>)>,
	/// the one that was gone to last
	at: usize,
}

impl Hits {
	/// every place of some words, whatever their case, where one begins after the end of the one before
	fn of(texts: &[SharedString], words: &str) -> Self {
		let words = words.chars().flat_map(char::to_lowercase);
		let words = words.collect::<Vec<_>>();
		let mut places = Vec::new();
		for (line, text) in texts.iter().enumerate().filter(|_| !words.is_empty()) {
			let mut from = 0;
			for (start, _) in text.char_indices() {
				if start >= from
					&& let Some(length) = Self::matched(&text[start..], &words)
				{
					from = start + length;
					places.push((line, start..from));
				}
			}
		}
		Self { places, at: 0 }
	}

	/// how many bytes of a text the words take up that it begins with, because a letter can have another length
	/// in the other case
	fn matched(text: &str, words: &[char]) -> Option<usize> {
		let mut wanted = words;
		for (end, letter) in text.char_indices() {
			if wanted.is_empty() {
				return Some(end);
			}
			for letter in letter.to_lowercase() {
				wanted = wanted.split_first().filter(|(wanted, _)| **wanted == letter)?.1;
			}
		}
		wanted.is_empty().then_some(text.len())
	}

	/// goes on to the next place or back to the one before, around the end, and gives its line
	fn step(&mut self, forward: bool) -> Option<usize> {
		let count = self.places.len();
		let step = if forward { 1 } else { count.checked_sub(1)? };
		self.at = (self.at + step).checked_rem(count)?;
		self.line()
	}

	fn line(&self) -> Option<usize> {
		self.places.get(self.at).map(|(line, _)| *line)
	}

	/// the places in one line, each with whether it is the one that was gone to
	fn within(&self, line: usize) -> impl Iterator<Item = (Range<usize>, bool)> {
		let first = self.places.partition_point(|(other, _)| *other < line);
		let places = self.places.iter().enumerate().skip(first);
		let places = places.take_while(move |(_, (other, _))| *other == line);
		// a line can be a whole file of a megabyte, and what is past the edge of the window is never seen but
		// would take seconds to draw
		let places = places.take(1_000);
		places.map(|(place, (_, range))| (range.clone(), place == self.at))
	}
}

/// the lines as the selection of the window knows them
struct Selectable {
	/// the part that the lines have in the selection of the window
	selection: TextSelectionHandle,
	/// where all lines are, seen or not
	place: Bounds<Pixels>,
	drawn: Vec<(usize, TextLayout)>,
}

impl Selectable {
	fn new(cx: &mut Context<BlameView>) -> Self {
		Self {
			selection: SelectedRows::handle(BlameView::spot, BlameView::selected_text, cx),
			place: Bounds::default(),
			drawn: Vec::new(),
		}
	}
}

/// one file of a commit or of the working copy, with who last changed each of its lines or only with its content
pub struct BlameView {
	session: Entity<Session>,
	/// whether the lines show with who changed them
	has_authors: bool,
	selectable: Selectable,
	/// the commit whose file this is, and nothing for the working copy
	commit: Option<String>,
	/// nothing until a file was picked
	name: Option<String>,
	/// where the file of this name is, because names that are no text can look alike
	file: Option<PathBuf>,
	shown: Loaded<Shown>,
	/// the file that shows, which is the one before until the picked one is read, so that nothing is empty in between
	of: Option<PathBuf>,
	/// the line that the arrow keys go on from
	at: Option<usize>,
	/// whether that line is marked, which it is while the keys or the search move it and not after a click
	is_marked: bool,
	words: Entity<InputState>,
	hits: Hits,
	/// whether the words of the field are to be gone to in the file that is still read
	goes: bool,
	scroll: UniformListScrollHandle,
	sideways: Sideways,
	focus: FocusHandle,
	reading: Option<Task<()>>,
	/// whether the same file was asked for while it was read, as a refresh does
	asked_again: bool,
	searching: Option<Task<()>>,
	shading: Option<Task<()>>,
	_typed: Subscription,
}

impl BlameView {
	pub fn new(session: Entity<Session>, window: &mut Window, cx: &mut Context<Self>) -> Self {
		let words = cx.new(|cx| InputState::new(window, cx).placeholder("Find in File").clean_on_escape());
		// the rules of the languages take tens of megabytes, and giving them back takes a moment
		cx.on_release(|_, cx| cx.background_spawn(async { Shading::forget_rules() }).detach()).detach();
		Self {
			_typed: cx.subscribe(&words, Self::typed),
			session,
			has_authors: true,
			selectable: Selectable::new(cx),
			commit: None,
			name: None,
			file: None,
			shown: Loaded::Loading,
			of: None,
			at: None,
			is_marked: false,
			words,
			hits: Hits::default(),
			goes: false,
			scroll: UniformListScrollHandle::new(),
			sideways: Sideways::default(),
			focus: cx.focus_handle().tab_stop(true),
			reading: None,
			asked_again: false,
			searching: None,
			shading: None,
		}
	}

	/// shows what is in a file, and not who changed it
	pub fn of_content(session: Entity<Session>, window: &mut Window, cx: &mut Context<Self>) -> Self {
		Self { has_authors: false, ..Self::new(session, window, cx) }
	}

	/// brings the cursor into the field that finds text in the file
	pub fn find(&self, window: &mut Window, cx: &mut App) {
		self.words.update(cx, |words, cx| words.focus(window, cx));
	}

	/// puts words into that field and goes to the first place that has them, once the picked file is there
	pub fn find_words(&mut self, words: String, window: &mut Window, cx: &mut Context<Self>) {
		self.words.update(cx, |field, cx| field.set_value(words, window, cx));
		self.goes = self.of != self.file;
		if !self.goes {
			self.look(true, cx);
		}
	}

	/// shows no file, until one is picked again
	pub fn clear(&mut self, cx: &mut Context<Self>) {
		(self.name, self.file, self.reading) = (None, None, None);
		self.replace(None, Loaded::Loading, cx);
	}

	/// shows a file, or says that there is none of this name
	/// what is on screen stays until the file was read: the same file, so that nothing flickers, and another one,
	/// so that the pane is never empty in between
	pub fn show(&mut self, commit: Option<String>, name: String, file: Option<PathBuf>, cx: &mut Context<Self>) {
		// a refresh asks for the file of the working copy again, and while something keeps writing the next one
		// comes before git has answered, so the answer that is on its way is waited for and asked for once more
		if self.reading.is_some() && file.is_some() && (&self.commit, &self.file) == (&commit, &file) {
			self.asked_again = true;
			return;
		}
		(self.asked_again, self.goes) = (false, false);
		if self.of == file
			&& self.commit != commit
			&& let Loaded::Ready(Shown::Lines { origins, .. }) = &mut self.shown
		{
			// the lines can be the same in both commits, and still come from others
			*origins = Loaded::Loading;
		}
		(self.commit, self.name, self.file) = (commit.clone(), Some(name), file.clone());
		let Some(file) = file else {
			let words = match commit {
				Some(_) => "This commit has no file with this name",
				None => "Git doesn't track a file with this name",
			};
			self.reading = None;
			self.replace(None, Loaded::Ready(Shown::words(words)), cx);
			return;
		};
		let repository = self.session.read(cx).repository.clone();
		let renderer = cx.svg_renderer();
		let has_authors = self.has_authors;
		self.reading = Some(cx.spawn(async move |this, cx| {
			let read = async {
				let (reading, asked, from) = (repository.clone(), file.clone(), commit.clone());
				let shown = cx.background_spawn(async move { Shown::of(&reading, &asked, from.as_deref(), renderer).await });
				let shown = shown.await;
				let has_lines = matches!(shown, Ok(Shown::Lines { .. }));
				// the view may be gone by the time git answers
				let set = this.update(cx, |this, cx| {
					if let Err(error) = &shown {
						this.refused(error, cx);
					}
					if this.of.as_ref() != Some(&file) {
						this.replace(Some(file.clone()), shown.into(), cx);
					} else if !this.has_same_lines(&shown) {
						this.set(shown.into(), cx);
					}
				});
				if set.is_err() || !has_lines || !has_authors {
					return;
				}
				let blamed = cx.background_spawn(async move {
					let commit = commit.map(OsString::from);
					let blame = repository.blame(&file, commit.as_deref()).await?;
					// the lines come with the answer, because a file on the disk can have changed since it was read
					let lines = blame.lines.iter();
					let lines = lines.map(|line| DiffRow::text_and_source(&line.content));
					let (texts, sources) = lines.unzip();
					Ok(Shown::Lines {
						texts,
						sources,
						origins: Loaded::Ready(Origins::of(blame, &TimeZone::system())),
						shades: Vec::new(),
					})
				});
				let blamed = blamed.await;
				this.update(cx, |this, cx| this.blamed(blamed, cx)).ok();
			};
			read.await;
			this
				.update(cx, |this, cx| {
					this.reading = None;
					if this.asked_again
						&& let Some(name) = this.name.clone()
					{
						this.show(this.commit.clone(), name, this.file.clone(), cx);
					}
				})
				.ok();
		}));
		cx.notify();
	}

	fn has_same_lines(&self, read: &Result<Shown, GitError>) -> bool {
		match (&self.shown, read) {
			(Loaded::Ready(Shown::Lines { sources: old, .. }), Ok(Shown::Lines { sources, .. })) => old == sources,
			_ => false,
		}
	}

	fn blamed(&mut self, blamed: Result<Shown, GitError>, cx: &mut Context<Self>) {
		// the lines and what was found in them stay, unless the file has changed since they were read
		let same = self.has_same_lines(&blamed);
		match blamed {
			Ok(Shown::Lines { origins: new, .. }) if same => {
				if let Loaded::Ready(Shown::Lines { origins, .. }) = &mut self.shown {
					*origins = new;
				}
				cx.notify();
			}
			Ok(blamed) => self.set(Loaded::Ready(blamed), cx),
			Err(error) => {
				self.refused(&error, cx);
				if let Loaded::Ready(Shown::Lines { origins, .. }) = &mut self.shown {
					*origins = Loaded::Failed(error);
				}
				cx.notify();
			}
		}
	}

	/// a refresh runs into the same refusal and brings up the question
	fn refused(&self, error: &GitError, cx: &mut Context<Self>) {
		if matches!(error, GitError::NamesPrograms(_)) {
			self.session.update(cx, |session, cx| session.refresh(cx));
		}
	}

	/// shows another file from its top, or none
	fn replace(&mut self, file: Option<PathBuf>, shown: Loaded<Shown>, cx: &mut Context<Self>) {
		(self.of, self.at, self.is_marked) = (file, None, false);
		(self.scroll, self.sideways) = (UniformListScrollHandle::new(), Sideways::default());
		self.set(shown, cx);
	}

	fn set(&mut self, shown: Loaded<Shown>, cx: &mut Context<Self>) {
		self.shown = shown;
		// a place in other lines can end in the middle of a letter, in what was found and in what is selected
		self.hits = Hits::default();
		self.sideways.forget();
		self.selectable = Selectable::new(cx);
		let goes = mem::take(&mut self.goes);
		self.look(goes, cx);
		self.shade(cx);
		cx.notify();
	}

	/// colors the code away from the window, some lines at a time from the top, so that the text never waits
	/// the work for the file before ends here, and nothing is colored that has no language or is too large
	fn shade(&mut self, cx: &mut Context<Self>) {
		let (Some(file), Loaded::Ready(Shown::Lines { sources, .. })) = (&self.of, &self.shown) else {
			self.shading = None;
			return;
		};
		let (file, sources) = (file.clone(), sources.clone());
		let shading = async move { Shading::of(&file, &sources) };
		self.shading = Some(Shading::in_background(shading, cx, |this, batch| {
			if let Loaded::Ready(Shown::Lines { shades, .. }) = &mut this.shown {
				shades.extend(batch);
			}
		}));
	}

	/// looks for the words of the field in the lines, away from the window, and goes to the first place
	fn look(&mut self, goes: bool, cx: &mut Context<Self>) {
		let words = self.words.read(cx).value();
		let texts = match &self.shown {
			Loaded::Ready(Shown::Lines { texts, .. }) if !words.is_empty() => texts.clone(),
			_ => {
				(self.hits, self.searching) = (Hits::default(), None);
				return;
			}
		};
		let hits = cx.background_spawn(async move { Hits::of(&texts, &words) });
		self.searching = Some(cx.spawn(async move |this, cx| {
			let hits = hits.await;
			this
				.update(cx, |this, cx| {
					this.hits = hits;
					if goes {
						this.go_to(this.hits.line(), cx);
					}
					cx.notify();
				})
				.ok();
		}));
	}

	fn typed(&mut self, _: Entity<InputState>, event: &InputEvent, cx: &mut Context<Self>) {
		match event {
			InputEvent::Change => {
				self.look(true, cx);
				cx.notify();
			}
			InputEvent::PressEnter { shift, .. } => {
				let line = self.hits.step(!shift);
				self.go_to(line, cx);
			}
			_ => {}
		}
	}

	/// scrolls to a line, and to the side as well where the place that was gone to last is in it
	fn go_to(&mut self, line: Option<usize>, cx: &mut Context<Self>) {
		if let Some(line) = line {
			let hit = self.hits.places.get(self.hits.at);
			if let Some((_, part)) = hit.filter(|(found, _)| *found == line) {
				self.sideways.reveal(line, part.clone());
			}
			self.scroll.scroll_to_item(line, ScrollStrategy::Center);
			(self.at, self.is_marked) = (Some(line), true);
			cx.notify();
		}
	}

	fn select_neighbor(&mut self, forward: bool, cx: &mut Context<Self>) {
		if let Loaded::Ready(Shown::Lines { texts, .. }) = &self.shown
			&& let Some(line) = History::neighbor(self.at, texts.len(), forward)
		{
			self.scroll.scroll_to_item(line, ScrollStrategy::Nearest);
			(self.at, self.is_marked) = (Some(line), true);
			cx.notify();
		}
	}

	/// the commit that a line comes from, unless the line is in none
	fn commit_of(&self, line: usize) -> Option<&BlamedCommit> {
		let Loaded::Ready(Shown::Lines { origins, .. }) = &self.shown else {
			return None;
		};
		let commit = &origins.ready()?.at(line)?.commit;
		(!commit.is_uncommitted()).then_some(commit)
	}

	fn show_commit(&self, line: usize, cx: &mut Context<Self>) {
		if let Some(commit) = self.commit_of(line) {
			let wanted = CommitWanted(commit.hash.clone());
			self.session.update(cx, |_, cx| cx.emit(wanted));
		}
	}

	/// the place in the text that is closest to a place counted from the corner of the first line
	fn spot(&self, pointer: Point<Pixels>) -> Option<Spot> {
		let Loaded::Ready(Shown::Lines { texts, .. }) = &self.shown else {
			return None;
		};
		let line = (pointer.y / px(DiffRow::HEIGHT)).max(0.) as usize;
		// a drag can be above or below what is seen
		let drawn = self.selectable.drawn.iter();
		let (line, words) = drawn.min_by_key(|(drawn, _)| drawn.abs_diff(line))?;
		let across = self.selectable.place.left() + pointer.x;
		Spot::closest(*line, words, across, texts.get(*line)?.len())
	}

	/// what is selected in the lines, as it is in the file
	fn selected_text(&self, cx: &App) -> Option<String> {
		let Loaded::Ready(Shown::Lines { texts, sources, .. }) = &self.shown else {
			return None;
		};
		let selected = SelectedRows::of(&self.selectable.selection, cx)?;
		let touched = selected.rows();
		let lines = texts.iter().zip(sources).enumerate();
		let lines = lines.filter(|(line, _)| touched.contains(line));
		let lines = lines.map(|(line, (text, source))| DiffRow::from_source(source, selected.within(line, text.len())));
		Some(lines.collect::<Vec<_>>().join("\n"))
	}

	/// tells the selection of the window where the lines are, once they are drawn
	fn selected_lines(selectable: &Selectable, count: usize, cx: &Context<Self>) -> impl IntoElement + use<> {
		let (view, selection) = (cx.entity(), selectable.selection.clone());
		let lines = canvas(
			|pane, window, _| window.insert_hitbox(pane, HitboxBehavior::Normal),
			move |pane, hitbox, window, cx| {
				let (place, drawn) = view.update(cx, |this, _| {
					let scrolled = this.scroll.0.borrow().base_handle.offset().y;
					let selectable = &mut this.selectable;
					let mut place = pane;
					place.origin.y += scrolled;
					place.size.height = px(DiffRow::HEIGHT) * count as f32;
					selectable.place = place;
					let drawn = selectable.drawn.iter().map(|(index, words)| {
						let mut line = Bounds::new(place.origin, size(pane.size.width, px(DiffRow::HEIGHT)));
						line.origin.y += px(DiffRow::HEIGHT) * *index as f32;
						DrawnRow { index: *index, place: line.intersect(&pane), words: words.clone() }
					});
					(place, drawn.collect::<Vec<_>>())
				});
				SelectedRows::register(&selection, place, &drawn, hitbox, window, cx);
			},
		);
		lines.absolute().inset_0()
	}

	/// the menu of a line, which is about the commit that it comes from
	fn menu(menu: PopupMenu, commit: Option<&BlamedCommit>, session: &Entity<Session>) -> PopupMenu {
		let hash = commit.map(|commit| commit.hash.clone());
		let (copied, shown) = (hash.clone(), hash.clone());
		let before = commit.and_then(|commit| commit.previous.clone());
		let (shows, blames) = (session.clone(), session.clone());
		menu
			.item(PopupMenuItem::new("Show Commit in History").disabled(hash.is_none()).on_click(move |_, _, cx| {
				if let Some(hash) = shown.clone() {
					shows.update(cx, |_, cx| cx.emit(CommitWanted(hash)));
				}
			}))
			.item(PopupMenuItem::new("Copy Commit Hash").disabled(hash.is_none()).on_click(move |_, _, cx| {
				if let Some(hash) = copied.clone() {
					cx.write_to_clipboard(ClipboardItem::new_string(hash));
				}
			}))
			.separator()
			.item(PopupMenuItem::new("Blame Before This Change").disabled(before.is_none()).on_click(move |_, _, cx| {
				if let Some((commit, path)) = before.clone() {
					let path = PathBuf::from(OsString::from_vec(path));
					BlameWindow::open(&blames, Some(commit), path, cx);
				}
			}))
	}

	/// the place beside the text for who changed it
	fn column() -> Div {
		div()
			.flex_none()
			// a narrow pane leaves more than half of its room to the text
			.w(relative(0.4))
			.max_w(px(260.))
			.h_full()
	}

	/// who last changed a line and when, said once for lines of one commit that stand together, on a color that is
	/// stronger the newer the commit is
	/// the column is as wide before git has said who that is, so that the text beside it never moves
	fn origin(origins: Option<&Origins>, line: usize, cx: &Context<Self>) -> AnyElement {
		let theme = cx.theme();
		let origin = origins.and_then(|origins| Some((origins.at(line)?, origins.begins(line))));
		let newness = origin.map_or(0., |(origin, _)| origin.newness);
		let column = h_flex()
			.debug_selector(|| format!("origin {line}"))
			.size_full()
			.px_2()
			.gap_2()
			.overflow_hidden()
			.text_xs()
			.bg(theme.blue.opacity(0.04 + 0.26 * newness));
		let Some((origin, begins)) = origin else {
			return column.into_any_element();
		};
		let hint = origin.hint.clone();
		let names =
			h_flex().id("origin").flex_1().min_w_0().h_full().gap_2().tooltip(OpenMenu::hint(hint)).when(begins, |names| {
				names
					.child(div().flex_1().truncate().child(origin.author.clone()))
					.child(div().flex_none().text_color(theme.muted_foreground).child(origin.day.clone()))
			});
		let commit = &origin.commit;
		let hash = (begins && !commit.is_uncommitted()).then(|| {
			div()
				.id("hash")
				.flex_none()
				.font_family(theme.mono_font_family.clone())
				.text_color(theme.muted_foreground)
				// two clicks on the hash copy it twice and lead nowhere
				.on_click(|_, _, cx| cx.stop_propagation())
				.child(CopiedHash::new(Commit::short(&commit.hash), &commit.hash))
		});
		column
			.when(begins && line > 0, |origin| origin.border_t_1().border_color(theme.border))
			.child(names)
			.children(hash)
			.into_any_element()
	}

	/// a part of a line made wider until both of its ends lie between two letters, where a letter can be several
	/// signs that are drawn as one, such as a flag, a family or a letter with its accent
	pub fn whole_letters(text: &str, part: Range<usize>) -> Range<usize> {
		let edge = |place: usize, forward: bool| {
			let mut letters = GraphemeCursor::new(place, text.len(), true);
			let is_inside = text.is_char_boundary(place) && letters.is_boundary(text, 0) == Ok(false);
			let moved = match (is_inside, forward) {
				(false, _) => Ok(None),
				(true, true) => letters.next_boundary(text, 0),
				(true, false) => letters.prev_boundary(text, 0),
			};
			moved.ok().flatten().unwrap_or(place)
		};
		match part.is_empty() {
			// nothing has no letter that could be taken apart
			true => part,
			false => edge(part.start, false)..edge(part.end, true),
		}
	}

	/// how the pieces of a line look that are no plain text: the colors of its code, and behind them the places that
	/// were found and what is selected
	fn marks(
		&self,
		index: usize,
		length: usize,
		selected: Option<&SelectedRows>,
		cx: &App,
	) -> Vec<(Range<usize>, HighlightStyle)> {
		let Loaded::Ready(Shown::Lines { texts, shades, .. }) = &self.shown else {
			return Vec::new();
		};
		let theme = cx.theme();
		let behind = |color: Hsla| HighlightStyle { background_color: Some(color), ..HighlightStyle::default() };
		let without = |range: Range<usize>, hole: &Range<usize>| {
			let before = range.start..range.end.min(hole.start);
			[before, range.start.max(hole.end)..range.end]
		};
		// gpui shapes each piece of one look by itself, so that an edge inside of a letter takes the letter apart
		// and moves the text behind it
		let text = texts.get(index).map_or("", |text| text.get(..length).unwrap_or(text));
		let whole = |part: Range<usize>| Self::whole_letters(text, part);
		let part = selected.map_or(0..0, |selected| selected.within(index, length));
		let part = whole(part);
		let hits = self.hits.within(index);
		let hits = hits.filter(|(range, _)| range.end <= length);
		let hits = hits.map(|(range, is_current)| (whole(range), is_current));
		let hits = hits.collect::<Vec<_>>();
		// the place that was gone to last is too strong for any color but black, so all else is cut out around it:
		// of two colors gpui makes a mix, and of two backgrounds it takes either one
		// a selection of nothing but letters of that place would not be seen then, so there it looks like the others
		let current = hits.iter().find(|(range, is_current)| {
			let is_hidden = range.start <= part.start && part.end <= range.end;
			*is_current && (part.is_empty() || !is_hidden)
		});
		let current = current.map_or(0..0, |(range, _)| range.clone());
		let shades = shades.get(index).into_iter().flatten();
		let shades = shades.flat_map(|(range, shade)| {
			let style = shade.style(theme);
			// a line that is cut for drawing ends before its last color
			let range = whole(range.start..range.end.min(length));
			without(range, &current).map(|piece| (piece, style))
		});
		// what is selected looks selected whatever was found there
		let found = hits.iter().filter(|(range, _)| *range != current);
		let found = found.flat_map(|(range, _)| without(range.clone(), &part));
		let found = found.flat_map(|piece| without(piece, &current));
		let found = found.map(|piece| (piece, behind(theme.yellow.opacity(0.3))));
		let strong = HighlightStyle { color: Some(black()), ..behind(theme.yellow.opacity(0.8)) };
		let selection = without(part.clone(), &current);
		let selection = selection.map(|piece| (piece, behind(theme.selection)));
		let found = found.chain(selection).chain([(current.clone(), strong)]);
		// a piece of nothing is left out there
		combine_highlights(found, shades).collect()
	}

	/// what a click on a line does, and the menu that it has
	fn leads(&self, line: Stateful<Div>, index: usize, cx: &Context<Self>) -> impl IntoElement + use<> {
		let (commit, session) = (self.commit_of(index).cloned(), self.session.clone());
		line
			.on_click(cx.listener(move |this, click: &ClickEvent, window, cx| {
				this.focus.focus(window, cx);
				// the keys go on from here, and nothing is marked, because the mouse shows where it is by itself
				(this.at, this.is_marked) = (Some(index), false);
				cx.notify();
				if click.click_count() == 2 {
					this.show_commit(index, cx);
				}
			}))
			.context_menu(move |menu, _, _| Self::menu(menu, commit.as_ref(), &session))
	}

	/// who changed the lines at the upper edge, while the first of them, which says so, is out of sight
	fn stuck(&self, first: usize, scrolled: Pixels, cx: &Context<Self>) -> Option<impl IntoElement + use<>> {
		let Loaded::Ready(Shown::Lines { origins, .. }) = &self.shown else {
			return None;
		};
		let origins = origins.ready().filter(|_| self.has_authors)?;
		let lines = origins.together(first)?;
		let height = px(DiffRow::HEIGHT);
		let top = |line: usize| scrolled + height * line as f32;
		let stuck = StickyHeading::new(lines.start, top(lines.start), top(lines.end), height)?;
		let origin = div().id("stuck").debug_selector(|| String::from("stuck origin")).size_full().child(Self::origin(
			Some(origins),
			stuck.row,
			cx,
		));
		// for the line that is behind it, so that the keys go on from what is in sight
		let origin = StickyHeading::over(self.leads(origin, first, cx), cx);
		let line = h_flex().w_full().h(height).child(Self::column().child(origin));
		// all of this is drawn as far up as the list is scrolled
		Some(line.absolute().top(stuck.top - scrolled))
	}

	fn line(
		&self,
		index: usize,
		selected: Option<&SelectedRows>,
		cx: &Context<Self>,
	) -> Option<(TextLayout, AnyElement)> {
		let Loaded::Ready(Shown::Lines { texts, origins, .. }) = &self.shown else {
			return None;
		};
		let theme = cx.theme();
		let text = DiffRow::in_sight(texts.get(index)?);
		let marks = self.marks(index, text.len(), selected, cx);
		let text = StyledText::new(text).with_highlights(marks);
		let words = text.layout().clone();
		let picked = self.is_marked && self.at == Some(index);
		// the number and the text stand as in a diff
		let number = div()
			.flex_none()
			.h_full()
			.w(px(54.))
			.mr_2()
			.pr_2()
			.border_r_1()
			.border_color(theme.border)
			.text_right()
			.text_color(theme.muted_foreground)
			.when(picked, |number| number.bg(rgb(Gooey::SELECTED)).text_color(white()))
			.child(format!("{}", index + 1));
		let origin = self.has_authors.then(|| Self::column().child(Self::origin(origins.ready(), index, cx)));
		let line = h_flex()
			.debug_selector(|| format!("text {index}"))
			.id(index)
			.h(px(DiffRow::HEIGHT))
			.w_full()
			.children(origin)
			// not the whole line, because its menu would be written in this font too
			.child(
				h_flex()
					.flex_1()
					.min_w_0()
					.h_full()
					.cursor_text()
					.font_family(theme.mono_font_family.clone())
					.text_size(px(12.))
					.child(number)
					.child(self.sideways.text(index, &words, div().child(text))),
			);
		if !self.has_authors {
			return Some((words, line.into_any_element()));
		}
		let line = self.leads(line, index, cx);
		Some((words, line.into_any_element()))
	}

	/// the name of the file, and the field that finds text in it with the number of places it was found at
	fn heading(&self, name: &str, cx: &Context<Self>) -> impl IntoElement + use<> {
		let theme = cx.theme();
		let has_lines = matches!(self.shown, Loaded::Ready(Shown::Lines { .. }));
		let looks = has_lines && !self.words.read(cx).value().is_empty();
		let found = looks.then(|| {
			let found = match self.hits.places.len() {
				0 => String::from("Not found"),
				count => format!("{} of {count}", self.hits.at + 1),
			};
			div().flex_none().text_xs().text_color(theme.muted_foreground).child(found)
		});
		let search = Icon::new(IconName::Search).xsmall().text_color(theme.muted_foreground);
		let field = Input::new(&self.words).small().prefix(search).cleanable(true);
		// said here and not in a row of its own, which would move every line when it comes and goes
		let is_asking = matches!(self.shown, Loaded::Ready(Shown::Lines { origins: Loaded::Loading, .. }));
		let asking = (self.has_authors && is_asking).then(|| {
			div()
				.debug_selector(|| String::from("asking"))
				.min_w_0()
				.truncate()
				.text_xs()
				.text_color(theme.muted_foreground)
				.child("Loading blame\u{2026}")
		});
		h_flex()
			.flex_none()
			.h(px(32.))
			.px_3()
			.gap_2()
			.border_b_1()
			.border_color(theme.border)
			.child(Icon::new(IconName::File).small())
			.child(div().flex_1().min_w_0().truncate().font_weight(FontWeight::MEDIUM).child(FileRow::one_line(name)))
			.children(asking)
			.children(found)
			.children(has_lines.then(|| {
				div()
					.w(relative(0.35))
					.max_w(px(200.))
					// a return that is held down would else be typed into the field, which begins the search anew
					.on_action(|_: &Enter, _, _| {})
					.child(field)
			}))
	}

	fn content(&self, cx: &Context<Self>) -> AnyElement {
		let theme = cx.theme();
		let message = |text: SharedString, color: Hsla| div().p_3().text_color(color).child(text).into_any_element();
		match &self.shown {
			Loaded::Loading => message("Loading the file\u{2026}".into(), theme.muted_foreground),
			Loaded::Failed(error) => message(error.to_string().into(), theme.danger),
			Loaded::Ready(Shown::Words(words)) => message(words.clone(), theme.muted_foreground),
			Loaded::Ready(Shown::Image(image)) => div()
				.absolute()
				.inset_0()
				.p_4()
				.flex()
				.items_center()
				.justify_center()
				.child(img(Arc::clone(image)).max_w_full().max_h_full().object_fit(ObjectFit::ScaleDown))
				.into_any_element(),
			Loaded::Ready(Shown::Lines { texts, .. }) => {
				let lines = cx.processor(|this: &mut Self, range: Range<usize>, _: &mut Window, cx: &mut Context<Self>| {
					let selected = SelectedRows::of(&this.selectable.selection, cx);
					let lines = range.filter_map(|index| Some((index, this.line(index, selected.as_ref(), cx)?)));
					let lines = lines.map(|(index, (words, line))| ((index, words), line));
					let (drawn, lines) = lines.unzip::<_, _, Vec<_>, Vec<_>>();
					this.selectable.drawn = drawn;
					lines
				});
				let count = Gooey::with_room(texts.len(), DiffRow::HEIGHT);
				let lines = uniform_list("lines", count, lines)
					.track_scroll(&self.scroll)
					.with_decoration(StuckOrigin(cx.entity()))
					.size_full();
				let lines = div()
					// a name of its own for each file, because what is selected is remembered by it
					.id(("text", self.selectable.selection.entity_id()))
					.relative()
					.size_full()
					.child(lines)
					.child(Self::selected_lines(&self.selectable, texts.len(), cx));
				TextPane::new(&self.scroll, lines.contain_text_selection("text")).into_any_element()
			}
		}
	}
}

/// who changed the lines at the upper edge of the list
struct StuckOrigin(Entity<BlameView>);

impl UniformListDecoration for StuckOrigin {
	fn compute(
		&self,
		visible: Range<usize>,
		_: Bounds<Pixels>,
		scrolled: Point<Pixels>,
		_: Pixels,
		_: usize,
		_: &mut Window,
		cx: &mut App,
	) -> AnyElement {
		let stuck = (self.0).update(cx, |view, cx| view.stuck(visible.start, scrolled.y, cx));
		div().size_full().children(stuck).into_any_element()
	}
}

impl Render for BlameView {
	fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
		let theme = cx.theme();
		let pane = v_flex().size_full();
		let Some(name) = &self.name else {
			return pane.child(div().p_3().text_color(theme.muted_foreground).child("No file selected"));
		};
		let note = match &self.shown {
			Loaded::Ready(Shown::Lines { origins: Loaded::Failed(error), .. }) if self.has_authors => Some(
				div()
					.flex_none()
					.px_3()
					.py_1()
					.border_b_1()
					.border_color(theme.border)
					.text_xs()
					.text_color(theme.danger)
					.child(error.to_string()),
			),
			_ => None,
		};
		let content = div()
			.relative()
			.flex_1()
			.min_h_0()
			.id("file-content")
			.key_context("Lines")
			.track_focus(&self.focus)
			.on_action(cx.listener(|this, _: &SelectNext, _, cx| this.select_neighbor(true, cx)))
			.on_action(cx.listener(|this, _: &SelectPrevious, _, cx| this.select_neighbor(false, cx)))
			.on_action(cx.listener(|this, _: &ShowCommit, _, cx| {
				if let Some(line) = this.at.filter(|_| this.is_marked) {
					this.show_commit(line, cx);
				}
			}));
		let content = self.sideways.pane(content, self.content(cx)).vertical_scrollbar(&self.scroll);
		pane.child(self.heading(name, cx)).children(note).child(content)
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{BlameView, Hits, Loaded, Origins, Shown},
		crate::{
			git::{Blame, BlamedCommit, BlamedLine, Commit, GitError, Person, Repository},
			sandbox::{Random, Sandbox},
			ui::{
				Gooey,
				browser::CommitWanted,
				row_selection::SelectedRows,
				session::Session,
				syntax::{Shade, Shades},
			},
		},
		gpui::{
			AppContext, Bounds, Entity, HighlightStyle, Hsla, Modifiers, MouseButton, MouseDownEvent, MouseUpEvent, Pixels,
			Point, SharedString, TestAppContext, VisualTestContext, black, point, px, rgb, size,
		},
		gpui_base::TextSelection,
		gpui_component::{ActiveTheme, Root, Theme, ThemeMode},
		jiff::tz::TimeZone,
		std::{
			cell::RefCell,
			ffi::OsString,
			fs,
			ops::Range,
			os::unix::fs::symlink,
			path::Path,
			rc::Rc,
			thread,
			time::{Duration, Instant},
		},
	};

	impl Hits {
		fn places_in(texts: &[&'static str], words: &str) -> Vec<(usize, Range<usize>)> {
			let texts = texts.iter().map(|text| SharedString::from(*text));
			Self::of(&texts.collect::<Vec<_>>(), words).places
		}
	}

	impl Shown {
		/// what a file shows in one line of text
		fn said(repository: &Repository, name: &str, commit: Option<&str>, cx: &mut TestAppContext) -> String {
			let renderer = cx.update(|cx| cx.svg_renderer());
			match smol::block_on(Self::of(repository, Path::new(name), commit, renderer)).expect("readable") {
				Self::Lines { texts, .. } => format!("lines: {}", texts.join("|")),
				Self::Image(image) => {
					let size = image.size(0);
					format!("image: {} x {}", size.width.0, size.height.0)
				}
				Self::Words(words) => String::from(words),
			}
		}
	}

	impl BlameView {
		fn opened<'a>(
			sandbox: &Sandbox,
			folder: &Path,
			cx: &'a mut TestAppContext,
		) -> (Entity<Session>, Entity<Self>, &'a mut VisualTestContext) {
			cx.executor().allow_parking();
			cx.update(gpui_component::init);
			let repository = sandbox.open(folder);
			let session = cx.update(|cx| cx.new(|cx| Session::new(repository, cx)));
			let cx = cx.add_empty_window();
			let view = cx.update(|window, cx| cx.new(|cx| Self::new(session.clone(), window, cx)));
			(session, view, cx)
		}

		/// a view with the authors as the root of a window, where it is drawn and takes the keys
		fn in_window(
			sandbox: &Sandbox,
			folder: &Path,
			app: &mut TestAppContext,
		) -> (Entity<Session>, Entity<Self>, VisualTestContext) {
			app.executor().allow_parking();
			app.update(|cx| {
				gpui_component::init(cx);
				cx.bind_keys(Gooey::keys());
			});
			let repository = sandbox.open(folder);
			let session = app.update(|cx| cx.new(|cx| Session::new(repository, cx)));
			let (mut view, shown) = (None, session.clone());
			let window = app.open_window(size(px(900.), px(600.)), |window, cx| {
				let blame = view.insert(cx.new(|cx| Self::new(shown, window, cx)));
				Root::new(blame.clone(), window, cx)
			});
			let cx = VisualTestContext::from_window(window.into(), app);
			(session, view.expect("a view"), cx)
		}

		/// where the first line has its authors, its row and the first letter of its text
		fn columns(view: &Entity<Self>, cx: &mut VisualTestContext) -> (Bounds<Pixels>, Bounds<Pixels>, Pixels) {
			cx.update(|window, _| window.refresh());
			cx.run_until_parked();
			let mut place = |selector| cx.debug_bounds(selector).expect("it is drawn");
			let (origin, line) = (place("origin 0"), place("text 0"));
			let text = view.read_with(cx, |view, _| {
				let first = view.selectable.drawn.first().expect("a line");
				assert_eq!(first.0, 0);
				first.1.bounds().left()
			});
			(origin, line, text)
		}

		/// goes on once something is so, which git decides
		fn waits_until(view: &Entity<Self>, cx: &mut VisualTestContext, is_so: impl Fn(&Self) -> bool) {
			let began = Instant::now();
			loop {
				cx.run_until_parked();
				if view.read_with(cx, |view, _| is_so(view)) {
					return;
				}
				assert!(began.elapsed() < Duration::from_secs(20), "never so");
				thread::sleep(Duration::from_millis(5));
			}
		}

		fn texts(&self) -> Vec<&str> {
			match &self.shown {
				Loaded::Ready(Shown::Lines { texts, .. }) => texts.iter().map(|text| &text[..]).collect(),
				_ => Vec::new(),
			}
		}

		pub fn name(&self) -> Option<&str> {
			self.name.as_deref()
		}

		fn shades(&self) -> &[Shades] {
			match &self.shown {
				Loaded::Ready(Shown::Lines { shades, .. }) => shades,
				_ => &[],
			}
		}

		/// shows a file of the working copy, and goes on once it has all the colors that it gets
		fn shaded(view: &Entity<Self>, name: &str, cx: &mut VisualTestContext) {
			view.update(cx, |view, cx| view.show(None, String::from(name), Some(name.into()), cx));
			Self::waits_until(view, cx, |view| view.of.as_deref() == Some(Path::new(name)) && view.reading.is_none());
			// the last step of the work finds nothing more to color
			cx.run_until_parked();
		}

		pub fn is_blamed(&self) -> bool {
			let Loaded::Ready(Shown::Lines { origins, .. }) = &self.shown else {
				return false;
			};
			origins.ready().is_some()
		}

		/// the line that the search went to
		pub fn goes_to(&self) -> Option<usize> {
			self.at.filter(|_| self.is_marked)
		}

		/// which of the places was gone to last, from zero, and how many there are
		pub fn found(&self) -> (usize, usize) {
			(self.hits.at, self.hits.places.len())
		}

		/// each line with the author that it comes from, unless git has not said yet who that is
		fn lines(&self) -> Option<Vec<(&str, &str)>> {
			let Loaded::Ready(Shown::Lines { texts, origins, .. }) = &self.shown else {
				return None;
			};
			let origins = origins.ready()?;
			let lines = texts.iter().enumerate();
			let lines = lines.map(|(line, text)| Some((&text[..], &origins.at(line)?.author[..])));
			lines.collect()
		}

		/// shows a file until its lines and their authors are what is expected
		fn shows(
			view: &Entity<Self>,
			commit: Option<&str>,
			name: &str,
			expected: &[(&str, &str)],
			cx: &mut VisualTestContext,
		) {
			view.update(cx, |view, cx| view.show(commit.map(String::from), String::from(name), Some(name.into()), cx));
			let began = Instant::now();
			loop {
				cx.run_until_parked();
				let is_there = view.read_with(cx, |view, _| {
					let is_late = began.elapsed() > Duration::from_secs(20);
					assert!(!is_late, "{:?} is not {expected:?}", view.lines());
					view.lines().as_deref() == Some(expected)
				});
				if is_there {
					return;
				}
				thread::sleep(Duration::from_millis(5));
			}
		}
	}

	#[test]
	fn stuck_test_who_changed_a_long_part_stays_at_the_edge_and_the_next_part_pushes_it_away() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("long parts");
		let lines = |letter: &str| format!("{letter}\n").repeat(60);
		// parts of 60, 1 and 60 lines, where the first and the last come from the same commit
		let (first, last) = (lines("a"), lines("c"));
		fs::write(folder.join("file"), format!("{first}{last}")).expect("written");
		sandbox.git(&folder, &["add", "--all"]);
		sandbox.written_by_author(&folder, "Ada <ada@example.com>", "long");
		fs::write(folder.join("file"), format!("{first}b\n{last}")).expect("written");
		sandbox.git(&folder, &["add", "--all"]);
		sandbox.written_by_author(&folder, "Bob <bob@example.com>", "short");
		let long = sandbox.text(&folder, &["rev-parse", "HEAD~1"]);
		let mut app = TestAppContext::single();
		let (session, view, mut cx) = BlameView::in_window(&sandbox, &folder, &mut app);
		let cx = &mut cx;
		cx.simulate_resize(size(px(900.), px(400.)));
		view.update(cx, |view, cx| view.show(None, String::from("file"), Some("file".into()), cx));
		BlameView::waits_until(&view, cx, BlameView::is_blamed);
		let scrolled = |lines: f32, cx: &mut VisualTestContext| {
			view.update(cx, |view, cx| {
				let list = view.scroll.0.borrow().base_handle.clone();
				list.set_offset(point(px(0.), px(-18. * lines)));
				cx.notify();
			});
			cx.run_until_parked();
			cx.debug_bounds("stuck origin")
		};
		// in its own place it is a line like the others
		assert_eq!(scrolled(0., cx), None);
		let own = cx.debug_bounds("origin 0").expect("the first line");
		for down in [0.5, 1., 30., 59.] {
			assert_eq!(scrolled(down, cx), Some(own), "{down}");
		}
		// the next part pushes it out and takes its place
		let pushed = scrolled(59.5, cx).expect("the last of it");
		assert_eq!(pushed.top(), own.top() - px(9.));
		assert_eq!(scrolled(60., cx), None);
		assert_eq!(scrolled(61., cx), None);
		assert_eq!(scrolled(62., cx), Some(own));
		// it covers the column alone, and never the text beside it
		let text = cx.debug_bounds("text 62").expect("a line");
		assert_eq!((text.top(), text.left()), (own.top(), own.left()));
		assert!(own.right() < text.right() - px(300.));
		// two clicks lead to the commit, once, and the keys go on from the line in sight
		let wanted = Rc::new(RefCell::new(Vec::new()));
		let heard = Rc::clone(&wanted);
		let _heard = cx.update(|_, cx| {
			cx.subscribe(&session, move |_, wanted: &CommitWanted, _| heard.borrow_mut().push(wanted.0.clone()))
		});
		let position = own.origin + point(px(20.), px(9.));
		for click_count in [1, 2] {
			cx.simulate_event(MouseDownEvent {
				position,
				modifiers: Modifiers::none(),
				button: MouseButton::Left,
				click_count,
				first_mouse: false,
			});
			cx.simulate_event(MouseUpEvent {
				position,
				modifiers: Modifiers::none(),
				button: MouseButton::Left,
				click_count,
			});
		}
		assert_eq!(wanted.take(), [long]);
		assert_eq!(view.read_with(cx, |view, _| view.at), Some(62));
	}

	#[test]
	fn stuck_test_file_without_authors_beside_it_has_none() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("plain", &[("file", &[b'\n'; 200])]);
		let mut app = TestAppContext::single();
		let (_, view, mut cx) = BlameView::in_window(&sandbox, &folder, &mut app);
		let cx = &mut cx;
		view.update(cx, |view, cx| view.show(None, String::from("file"), Some("file".into()), cx));
		BlameView::waits_until(&view, cx, BlameView::is_blamed);
		for (has_authors, is_there) in [(true, true), (false, false)] {
			view.update(cx, |view, cx| {
				view.has_authors = has_authors;
				view.go_to(Some(150), cx);
			});
			cx.run_until_parked();
			assert!(cx.debug_bounds("text 150").is_some());
			assert_eq!(cx.debug_bounds("stuck origin").is_some(), is_there);
		}
	}

	#[test]
	fn of_test_words_are_found_in_every_case_and_at_the_letters_they_stand_on() {
		assert_eq!(Hits::places_in(&["Value value", "", "VALUES"], "value"), [(0, 0..5), (0, 6..11), (2, 0..5)]);
		// one that begins inside of another is none of its own
		assert_eq!(Hits::places_in(&["aaaaa"], "aa"), [(0, 0..2), (0, 2..4)]);
		assert_eq!(Hits::places_in(&["a.b", "a*b"], "a*"), [(1, 0..2)]);
		// letters of more than one byte, whose small form has another length
		assert_eq!(Hits::places_in(&["x\u{dc}ber"], "\u{fc}B"), [(0, 1..4)]);
		assert_eq!(Hits::places_in(&["\u{212a}ey"], "key"), [(0, 0..5)]);
		assert_eq!(Hits::places_in(&["\u{130}x"], "i"), []);
		assert_eq!(Hits::places_in(&["text"], ""), []);
		assert_eq!(Hits::places_in(&["tex"], "text"), []);
	}

	#[test]
	fn of_test_every_place_lies_between_letters_whatever_the_text_and_the_words() {
		let mut random = Random(0xb1a);
		let letters = ["a", "A", "\u{130}", "\u{df}", "\u{1e9e}", "\u{1f980}", " "];
		for _ in 0..2_000 {
			let mut word = |most: u64| {
				let length = random.next() % most;
				let letters = (0..length).map(|_| letters[random.next() as usize % letters.len()]);
				letters.collect::<String>()
			};
			let (text, words) = (word(9), word(4));
			let hits = Hits::of(&[SharedString::from(text.clone())], &words);
			for (_, range) in hits.places {
				let found = text.get(range).expect("whole letters");
				assert_eq!(found.to_lowercase(), words.to_lowercase(), "{text:?}");
			}
		}
	}

	#[test]
	fn step_test_goes_around_both_ends_and_nowhere_without_a_place() {
		let texts = ["a", "b", "a a"].map(SharedString::from);
		let mut hits = Hits::of(&texts, "a");
		assert_eq!(hits.line(), Some(0));
		let lines = [true, true, true, false, false].map(|forward| (hits.step(forward), hits.at));
		assert_eq!(lines, [(Some(2), 1), (Some(2), 2), (Some(0), 0), (Some(2), 2), (Some(2), 1)]);
		let within = hits.within(2).collect::<Vec<_>>();
		assert_eq!(within, [(0..1, true), (2..3, false)]);
		assert_eq!(hits.within(1).count(), 0);
		let mut none = Hits::of(&texts, "z");
		assert_eq!((none.step(true), none.step(false)), (None, None));
	}

	#[test]
	fn within_test_line_as_long_as_a_file_gives_no_more_places_than_a_window_has_room_for() {
		let texts = ["a".repeat(1_000_000), String::from("a")].map(SharedString::from);
		let hits = Hits::of(&texts, "a");
		assert_eq!(hits.places.len(), 1_000_001);
		assert_eq!(hits.within(0).count(), 1_000);
		assert_eq!(hits.within(0).next(), Some((0..1, true)));
		assert_eq!(hits.within(1).collect::<Vec<_>>(), [(0..1, false)]);
	}

	#[test]
	fn of_test_newer_commits_are_stronger_and_lines_that_stand_together_are_said_once() {
		let commit = |hash: &str, when: Option<i64>| BlamedCommit {
			hash: String::from(hash),
			author: Person { name: OsString::from(hash), email: OsString::new(), when },
			summary: OsString::from("subject"),
			path: Vec::new(),
			previous: None,
			is_boundary: false,
		};
		let lines = [0, 0, 1, 2, 2, 0].map(|commit| BlamedLine { commit, original: 1, content: Vec::new() });
		let blame = Blame {
			// one that is far older than all others must not make those look alike
			commits: vec![commit("b", Some(1_700_000_000)), commit("a", Some(0)), commit("c", Some(1_700_000_001))],
			lines: Vec::from(lines),
		};
		let origins = Origins::of(blame, &TimeZone::UTC);
		let strengths = origins.commits.iter().map(|origin| origin.newness);
		assert_eq!(strengths.collect::<Vec<_>>(), [0.5, 0., 1.]);
		let begins = (0..6).map(|line| origins.begins(line));
		assert_eq!(begins.collect::<Vec<_>>(), [true, false, true, true, false, true]);
		assert!(origins.at(6).is_none());
		// the only commit of a file, whose date git could not read
		let alone = Blame { commits: vec![commit("a", None)], lines: Vec::new() };
		let alone = Origins::of(alone, &TimeZone::UTC);
		assert_eq!(alone.commits[0].newness, 0.);
	}

	#[test]
	fn of_test_every_kind_of_file_says_what_it_is() {
		let sandbox = Sandbox::new();
		let folder = sandbox.holding_a_submodule("kinds");
		let icon = include_bytes!("../../assets/icon.png");
		// the size is read from the header of the png, so a new icon can have another one
		let [width, height] = [16, 20].map(|at| u32::from_be_bytes(icon[at..at + 4].try_into().expect("four bytes")));
		let icon_said = format!("image: {width} x {height}");
		let files: [(&str, &[u8]); 8] = [
			("binary", b"a\0b"),
			("empty", b""),
			("text", b"\tone\r\ntwo"),
			("invalid", b"caf\xe9\n"),
			("icon.png", icon),
			("broken.png", &icon[..200]),
			("drawing.svg", b"<svg xmlns='http://www.w3.org/2000/svg'/>\n"),
			("gone", b"1\n"),
		];
		for (name, content) in files {
			fs::write(folder.join(name), content).expect("written");
		}
		symlink("text", folder.join("link")).expect("a link");
		sandbox.git(&folder, &["add", "--all"]);
		sandbox.git(&folder, &["commit", "--quiet", "--message=kinds"]);
		let commit = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		let inner = sandbox.text(&folder, &["rev-parse", "--short=8", "HEAD:inner"]);
		fs::remove_file(folder.join("gone")).expect("removed");
		let repository = sandbox.open(&folder);
		let mut cx = TestAppContext::single();
		let submodule = format!("This is a submodule at commit {inner}");
		for (name, said) in [
			("binary", "This is a binary file"),
			("empty", "This file is empty"),
			("text", "lines:     one|two"),
			("invalid", "lines: caf\u{fffd}"),
			("icon.png", &icon_said),
			("broken.png", "This image is damaged or too large to show"),
			("drawing.svg", "lines: <svg xmlns='http://www.w3.org/2000/svg'/>"),
			("link", "This is a symlink to \u{201c}text\u{201d}"),
			("inner", &submodule),
		] {
			for commit in [Some(&commit[..]), None] {
				let shown = Shown::said(&repository, name, commit, &mut cx);
				assert_eq!(shown, said, "{name} {commit:?}");
			}
		}
		assert_eq!(Shown::said(&repository, "gone", Some(&commit), &mut cx), "lines: 1");
		assert_eq!(Shown::said(&repository, "gone", None, &mut cx), "This file is gone");
		fs::create_dir(folder.join("gone")).expect("a folder");
		assert_eq!(Shown::said(&repository, "gone", None, &mut cx), "This file is gone and there's a folder in its place");
	}

	#[test]
	fn show_test_lines_have_their_authors_and_changes_that_are_not_committed_say_so() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("blamed", &[("file", b"one\ntwo\n")]);
		let commit = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		fs::write(folder.join("file"), "one\nmine\ntwo\n").expect("written");
		let mut cx = TestAppContext::single();
		let (session, view, cx) = BlameView::opened(&sandbox, &folder, &mut cx);
		let wanted = Rc::new(RefCell::new(Vec::new()));
		let heard = Rc::clone(&wanted);
		let _heard = cx.update(|_, cx| {
			cx.subscribe(&session, move |_, wanted: &CommitWanted, _| {
				heard.borrow_mut().push(wanted.clone());
			})
		});
		let lines = [("one", "Test Author"), ("mine", "Not committed"), ("two", "Test Author")];
		BlameView::shows(&view, None, "file", &lines, cx);
		// a line of no commit leads to none
		view.update(cx, |view, cx| view.show_commit(1, cx));
		assert_eq!(wanted.take(), []);
		view.update(cx, |view, cx| view.show_commit(2, cx));
		assert_eq!(wanted.take(), [CommitWanted(commit.clone())]);
		let lines = [("one", "Test Author"), ("two", "Test Author")];
		BlameView::shows(&view, Some(&commit), "file", &lines, cx);
		// a name that the other commit does not have
		view.update(cx, |view, cx| view.show(Some(commit), String::from("file"), None, cx));
		view.read_with(cx, |view, _| {
			let Loaded::Ready(Shown::Words(words)) = &view.shown else {
				panic!("the old lines still show");
			};
			assert_eq!(words.as_ref(), "This commit has no file with this name");
			assert!(view.commit_of(0).is_none());
		});
	}

	#[test]
	fn line_test_hash_has_no_hint_over_the_menu_of_its_line() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("hinted", &[("file", b"one\n")]);
		let commit = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		let hash = format!("hash {}", Commit::short(&commit)).leak();
		let mut cx = TestAppContext::single();
		let (_, view, cx) = BlameView::opened(&sandbox, &folder, &mut cx);
		cx.update(|window, cx| window.replace_root(cx, |window, cx| Root::new(view.clone(), window, cx)));
		BlameView::shows(&view, None, "file", &[("one", "Test Author")], cx);
		let hash = cx.debug_bounds(hash).expect("a hash").center();
		let rest = |cx: &mut VisualTestContext, place: Point<Pixels>| {
			cx.simulate_mouse_move(place, None, Modifiers::none());
			cx.executor().advance_clock(Duration::from_secs(2));
			cx.run_until_parked();
		};
		rest(cx, hash);
		assert!(cx.debug_bounds("hint Click to copy").is_some());
		cx.simulate_mouse_down(hash, MouseButton::Right, Modifiers::none());
		cx.simulate_mouse_up(hash, MouseButton::Right, Modifiers::none());
		rest(cx, hash - point(px(2.), px(0.)));
		assert!(cx.debug_bounds("menu").is_some());
		assert_eq!(cx.debug_bounds("hint Click to copy"), None);
	}

	#[test]
	fn show_test_another_file_fills_the_same_columns_and_the_old_one_stays_until_it_is_read() {
		// git that waits with reading a file, and with its history, while a file named after that is there
		let sandbox = Sandbox::with_program(&format!(
			"for kind in diff blame; do case \" $* \" in *\" $kind \"*)\n\
			{};; esac; done\nexec git \"$@\"",
			Sandbox::waits_while("[ -e \"$HOME/hold-$kind\" ]")
		));
		let folder = sandbox.committed("columns", &[("a", b"one\ntwo\n"), ("b", b"three\n")]);
		let mut app = TestAppContext::single();
		let (_, view, mut cx) = BlameView::in_window(&sandbox, &folder, &mut app);
		let authors = [("one", "Test Author"), ("two", "Test Author")];
		BlameView::shows(&view, None, "a", &authors, &mut cx);
		let columns = BlameView::columns(&view, &mut cx);
		assert_eq!(cx.debug_bounds("asking"), None);
		let home = sandbox.root().join("home");
		for kind in ["diff", "blame"] {
			fs::write(home.join(format!("hold-{kind}")), "").expect("written");
		}
		let is_asked = |kind: &str| {
			let mut entries = sandbox.entries().into_iter();
			entries.any(|entry| entry.end.is_none() && entry.command.contains(kind))
		};
		view.update(&mut cx, |view, cx| view.show(None, String::from("b"), Some("b".into()), cx));
		BlameView::waits_until(&view, &mut cx, |_| is_asked(" diff "));
		// the name is the new one at once, and the lines of the old file fill the pane until those of the new one do
		view.read_with(&cx, |view, _| {
			assert_eq!(view.name(), Some("b"));
			assert_eq!(view.texts(), ["one", "two"]);
		});
		assert_eq!(BlameView::columns(&view, &mut cx), columns);
		fs::remove_file(home.join("hold-diff")).expect("removed");
		BlameView::waits_until(&view, &mut cx, |view| view.texts() == ["three"]);
		BlameView::waits_until(&view, &mut cx, |_| is_asked(" blame "));
		// its text stands where the text stood, beside a column that is still empty, and no row came in above it
		assert!(!view.read_with(&cx, |view, _| view.is_blamed()));
		assert_eq!(BlameView::columns(&view, &mut cx), columns);
		assert!(cx.debug_bounds("asking").is_some());
		fs::remove_file(home.join("hold-blame")).expect("removed");
		BlameView::waits_until(&view, &mut cx, BlameView::is_blamed);
		assert_eq!(BlameView::columns(&view, &mut cx), columns);
		assert_eq!(cx.debug_bounds("asking"), None);
	}

	#[test]
	fn show_test_same_file_asked_for_while_git_answers_keeps_that_answer_and_asks_once_more() {
		let sandbox = Sandbox::with_program(&format!(
			"case \" $* \" in *\" blame \"*) {};; esac\nexec git \"$@\"",
			Sandbox::waits_while("[ -e \"$HOME/hold\" ]")
		));
		let folder = sandbox.committed("again", &[("a", b"one\n")]);
		let mut app = TestAppContext::single();
		let (_, view, mut cx) = BlameView::in_window(&sandbox, &folder, &mut app);
		let hold = sandbox.root().join("home/hold");
		fs::write(&hold, "").expect("written");
		// how many times git was asked who changed the lines, and how many of those it still works on
		let asked = || {
			let entries = sandbox.entries().into_iter();
			let asked = entries.filter(|entry| entry.command.contains(" blame "));
			let asked = asked.map(|entry| entry.end.is_none()).collect::<Vec<_>>();
			(asked.len(), asked.iter().filter(|runs| **runs).count())
		};
		let show =
			|cx: &mut VisualTestContext| view.update(cx, |view, cx| view.show(None, String::from("a"), Some("a".into()), cx));
		show(&mut cx);
		BlameView::waits_until(&view, &mut cx, |_| asked() == (1, 1));
		// as refreshes do while a build writes
		for _ in 0..5 {
			show(&mut cx);
			let began = Instant::now();
			while began.elapsed() < Duration::from_millis(200) {
				cx.run_until_parked();
				thread::sleep(Duration::from_millis(5));
			}
		}
		assert_eq!(asked(), (1, 1));
		fs::remove_file(&hold).expect("removed");
		BlameView::waits_until(&view, &mut cx, BlameView::is_blamed);
		// the file may have changed while git answered, which one more look finds out
		BlameView::waits_until(&view, &mut cx, |view| view.reading.is_none());
		assert_eq!(asked(), (2, 0));
		view.read_with(&cx, |view, _| {
			assert_eq!(view.lines(), Some(vec![("one", "Test Author")]));
		});
	}

	#[test]
	fn line_test_click_marks_no_line_and_the_keys_and_two_clicks_still_find_their_way() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("clicks", &[("file", b"one\ntwo\nthree\n")]);
		let commit = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		let mut app = TestAppContext::single();
		let (session, view, mut cx) = BlameView::in_window(&sandbox, &folder, &mut app);
		let wanted = Rc::new(RefCell::new(Vec::new()));
		let heard = Rc::clone(&wanted);
		let _heard = cx.update(|_, cx| {
			cx.subscribe(&session, move |_, wanted: &CommitWanted, _| {
				heard.borrow_mut().push(wanted.clone());
			})
		});
		let authors = ["one", "two", "three"].map(|text| (text, "Test Author"));
		BlameView::shows(&view, None, "file", &authors, &mut cx);
		let (origin, ..) = BlameView::columns(&view, &mut cx);
		let second = origin.center() + point(px(0.), px(18.));
		let marked = |cx: &mut VisualTestContext| {
			cx.run_until_parked();
			view.read_with(cx, |view, _| view.at.filter(|_| view.is_marked))
		};
		cx.simulate_click(second, Modifiers::none());
		assert_eq!(marked(&mut cx), None);
		// nothing is marked, so return has no line to show the commit of
		cx.simulate_keystrokes("enter");
		assert_eq!(wanted.take(), []);
		// the keys go on from the line that was clicked, and what they reach is marked for as long as they are used
		cx.simulate_keystrokes("down");
		assert_eq!(marked(&mut cx), Some(2));
		cx.simulate_keystrokes("enter");
		assert_eq!(wanted.take(), [CommitWanted(commit.clone())]);
		cx.simulate_click(second, Modifiers::none());
		assert_eq!(marked(&mut cx), None);
		for click_count in [1, 2] {
			cx.simulate_event(MouseDownEvent {
				position: second,
				button: MouseButton::Left,
				click_count,
				..MouseDownEvent::default()
			});
			cx.simulate_event(MouseUpEvent {
				position: second,
				button: MouseButton::Left,
				click_count,
				..MouseUpEvent::default()
			});
		}
		assert_eq!(marked(&mut cx), None);
		assert_eq!(wanted.take(), [CommitWanted(commit)]);
	}

	#[test]
	fn line_test_text_beside_the_authors_is_selected_by_a_drag_and_copied_as_the_file_has_it() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("selected", &[("file", b"\tone\ntwo\r\nend")]);
		let mut app = TestAppContext::single();
		let (_, view, mut cx) = BlameView::in_window(&sandbox, &folder, &mut app);
		view.update(&mut cx, |view, cx| view.show(None, String::from("file"), Some("file".into()), cx));
		BlameView::waits_until(&view, &mut cx, BlameView::is_blamed);
		let (_, line, text) = BlameView::columns(&view, &mut cx);
		let from = point(text, line.center().y);
		let to = point(text + px(300.), line.center().y + px(36.));
		cx.simulate_mouse_down(from, MouseButton::Left, Modifiers::none());
		cx.simulate_mouse_move(to, MouseButton::Left, Modifiers::none());
		cx.simulate_mouse_up(to, MouseButton::Left, Modifiers::none());
		cx.run_until_parked();
		assert_eq!(cx.update(TextSelection::selected_text), "\tone\ntwo\nend");
	}

	#[test]
	fn blamed_test_file_that_cannot_be_blamed_still_shows_its_lines_and_what_git_said() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("unborn");
		fs::write(folder.join("file"), "one\n").expect("written");
		// staged in a repository that has no commit, so git knows the file and nothing to blame
		sandbox.git(&folder, &["add", "file"]);
		let mut cx = TestAppContext::single();
		let (_, view, cx) = BlameView::opened(&sandbox, &folder, &mut cx);
		view.update(cx, |view, cx| view.show(None, String::from("file"), Some("file".into()), cx));
		let began = Instant::now();
		loop {
			cx.run_until_parked();
			let is_said = view.read_with(cx, |view, _| match &view.shown {
				Loaded::Ready(Shown::Lines { texts, origins, .. }) => {
					assert_eq!(texts[..], [SharedString::from("one")]);
					matches!(origins, Loaded::Failed(GitError::Refused(_)))
				}
				_ => false,
			});
			if is_said {
				return;
			}
			assert!(began.elapsed() < Duration::from_secs(20), "never said");
			thread::sleep(Duration::from_millis(5));
		}
	}

	#[test]
	fn look_test_places_follow_the_words_and_the_file_and_the_first_one_is_gone_to() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("found", &[("a", b"x\nfind\nfind find\n"), ("b", b"\xc3\xbc\n")]);
		let mut cx = TestAppContext::single();
		let (_, view, cx) = BlameView::opened(&sandbox, &folder, &mut cx);
		let show = |name: &str, texts: &[&str], cx: &mut VisualTestContext| {
			let lines = texts.iter().map(|text| (*text, "Test Author"));
			let lines = lines.collect::<Vec<_>>();
			BlameView::shows(&view, None, name, &lines, cx);
		};
		show("a", &["x", "find", "find find"], cx);
		let words = view.read_with(cx, |view, _| view.words.clone());
		cx.update(|window, cx| {
			words.update(cx, |words, cx| words.replace("FIND", window, cx));
		});
		cx.run_until_parked();
		let state =
			|cx: &mut VisualTestContext| view.read_with(cx, |view, _| (view.hits.places.len(), view.hits.at, view.at));
		assert_eq!(state(cx), (3, 0, Some(1)));
		view.update(cx, |view, cx| {
			let line = view.hits.step(true);
			view.go_to(line, cx);
		});
		assert_eq!(state(cx), (3, 1, Some(2)));
		// the same file again, as after a refresh, leaves me where i am
		show("a", &["x", "find", "find find"], cx);
		assert_eq!(state(cx), (3, 1, Some(2)));
		show("b", &["\u{fc}"], cx);
		assert_eq!(state(cx), (0, 0, None));
	}

	#[test]
	fn go_to_test_place_far_to_the_right_comes_into_sight_and_another_file_starts_at_the_left() {
		let sandbox = Sandbox::new();
		let long = format!("{}needle", "hay ".repeat(500));
		let content = format!("short\n{long}\nneedle\n");
		let folder = sandbox.committed("far", &[("far", content.as_bytes()), ("other", content.as_bytes())]);
		let mut app = TestAppContext::single();
		let (_, view, mut cx) = BlameView::in_window(&sandbox, &folder, &mut app);
		let show = |name: &str, cx: &mut VisualTestContext| {
			view.update(cx, |view, cx| view.show(None, String::from(name), Some(name.into()), cx));
			BlameView::waits_until(&view, cx, |view| view.of.as_deref() == Some(Path::new(name)) && view.is_blamed());
		};
		show("far", &mut cx);
		let (origin, _, left) = BlameView::columns(&view, &mut cx);
		cx.update(|window, cx| {
			view.update(cx, |view, cx| view.find_words(String::from("needle"), window, cx));
		});
		BlameView::waits_until(&view, &mut cx, |view| view.at == Some(1));
		let (still, _, far) = BlameView::columns(&view, &mut cx);
		assert_eq!(still, origin);
		let (start, end) = view.read_with(&cx, |view, _| {
			let (_, words) = view.selectable.drawn.iter().find(|(line, _)| *line == 1).expect("a line");
			let line = &words.line_layouts()[0].unwrapped_layout;
			let at = |byte| words.bounds().left() + line.x_for_index(byte);
			(at(long.len() - "needle".len()), at(long.len()))
		});
		assert!(far < left && left <= start && end <= px(900.), "{start:?} {end:?}");
		// the next place is at the start of its line
		view.update(&mut cx, |view, cx| {
			let line = view.hits.step(true);
			view.go_to(line, cx);
		});
		assert_eq!(BlameView::columns(&view, &mut cx).2, left);
		view.update(&mut cx, |view, cx| {
			let line = view.hits.step(false);
			view.go_to(line, cx);
		});
		assert_eq!(BlameView::columns(&view, &mut cx).2, far);
		show("other", &mut cx);
		assert_eq!(BlameView::columns(&view, &mut cx).2, left);
	}

	#[test]
	fn show_test_lines_of_another_commit_do_not_keep_authors_that_are_not_theirs() {
		// git that takes its time over the history while a file named hold is there
		let sandbox = Sandbox::with_program(&format!(
			"case \" $* \" in *\" blame \"*)\n\
			if [ -e \"$HOME/hold\" ]; then : > \"$HOME/held\"; fi\n\
			{};; esac\nexec git \"$@\"",
			Sandbox::waits_while("[ -e \"$HOME/hold\" ]")
		));
		let folder = sandbox.committed("back and forth", &[("file", b"x\n")]);
		let first = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		sandbox.commit(&folder, "file", "y\n");
		sandbox.commit(&folder, "file", "x\n");
		let last = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		let mut cx = TestAppContext::single();
		let (_, view, cx) = BlameView::opened(&sandbox, &folder, &mut cx);
		BlameView::shows(&view, Some(&last), "file", &[("x", "Test Author")], cx);
		let home = sandbox.root().join("home");
		fs::write(home.join("hold"), "").expect("written");
		view.update(cx, |view, cx| view.show(Some(first), String::from("file"), Some("file".into()), cx));
		let began = Instant::now();
		while !home.join("held").exists() {
			assert!(began.elapsed() < Duration::from_secs(20), "never asked");
			cx.run_until_parked();
			thread::sleep(Duration::from_millis(5));
		}
		cx.run_until_parked();
		let said = view.read_with(cx, |view, _| view.commit_of(0).map(|commit| commit.hash.clone()));
		fs::remove_file(home.join("hold")).expect("removed");
		// the last commit is younger than the one that was asked for
		assert_ne!(said, Some(last));
	}

	#[test]
	fn show_test_refresh_of_a_file_that_git_converts_leaves_me_where_i_am() {
		let sandbox = Sandbox::new();
		let folder =
			sandbox.committed("converted", &[(".gitattributes", b"file ident\n"), ("file", b"$Id$\nfind\nfind\n")]);
		// what git itself writes at a checkout, and what is no change
		fs::remove_file(folder.join("file")).expect("removed");
		sandbox.git(&folder, &["checkout-index", "file"]);
		assert_eq!(sandbox.text(&folder, &["status", "--porcelain"]), "");
		let mut cx = TestAppContext::single();
		let (_, view, cx) = BlameView::opened(&sandbox, &folder, &mut cx);
		let ask = |cx: &mut VisualTestContext, count: usize| {
			view.update(cx, |view, cx| view.show(None, String::from("file"), Some("file".into()), cx));
			let began = Instant::now();
			loop {
				cx.run_until_parked();
				let entries = sandbox.entries().into_iter();
				let blames =
					entries.filter(|entry| entry.command.contains("--porcelain --encoding")).filter(|entry| entry.end.is_some());
				if blames.count() == count && view.read_with(cx, |view, _| view.is_blamed()) {
					break;
				}
				assert!(began.elapsed() < Duration::from_secs(20), "never blamed");
				thread::sleep(Duration::from_millis(5));
			}
			thread::sleep(Duration::from_millis(300));
			cx.run_until_parked();
		};
		ask(cx, 1);
		let words = view.read_with(cx, |view, _| view.words.clone());
		cx.update(|window, cx| {
			words.update(cx, |words, cx| words.replace("find", window, cx));
		});
		cx.run_until_parked();
		view.update(cx, |view, cx| {
			let line = view.hits.step(true);
			view.go_to(line, cx);
		});
		assert_eq!(view.read_with(cx, |view, _| view.found()), (1, 2));
		ask(cx, 2);
		assert_eq!(view.read_with(cx, |view, _| view.found()), (1, 2));
	}

	#[test]
	fn of_test_text_that_git_stores_in_another_encoding_shows_its_lines_as_the_diff_does() {
		let sandbox = Sandbox::new();
		let wide = |text: &str| text.encode_utf16().flat_map(u16::to_le_bytes).collect::<Vec<_>>();
		let folder = sandbox.committed(
			"wide",
			&[(".gitattributes", b"file text working-tree-encoding=UTF-16LE\n"), ("file", &wide("one\n"))],
		);
		let commit = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		let repository = sandbox.open(&folder);
		let mut cx = TestAppContext::single();
		for commit in [Some(&commit[..]), None] {
			let shown = Shown::said(&repository, "file", commit, &mut cx);
			assert_eq!(shown, "lines: one", "{commit:?}");
		}
	}

	#[test]
	fn shade_test_text_that_waits_for_its_colors_or_gets_them_from_another_place() {
		let line = "\tlet x = \"\u{e9}\"; // why\n";
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("colored", &[("a.rs", line.repeat(2_000).as_bytes())]);
		let mut cx = TestAppContext::single();
		let (_, view, cx) = BlameView::opened(&sandbox, &folder, &mut cx);
		let seen = Rc::new(RefCell::new(Vec::new()));
		let sees = Rc::clone(&seen);
		let _seen = cx.update(|_, cx| {
			cx.observe(&view, move |view, cx| {
				let view = view.read(cx);
				sees.borrow_mut().push((view.texts().len(), view.shades().len()));
			})
		});
		BlameView::shaded(&view, "a.rs", cx);
		BlameView::waits_until(&view, cx, BlameView::is_blamed);
		let seen = seen.take();
		let seen = seen.iter().skip_while(|(lines, _)| *lines == 0);
		let shaded = seen.map(|(_, shaded)| *shaded).collect::<Vec<_>>();
		// the text is there first, and its colors follow from the top in more than one step
		assert_eq!(shaded.first(), Some(&0));
		assert!(shaded.is_sorted(), "{shaded:?}");
		assert!(shaded.iter().any(|shaded| (1..2_000).contains(shaded)));
		// the places are those of the line as it is drawn, with four spaces for its tab
		let expected = vec![(4..7, Shade::Keyword), (12..16, Shade::String), (18..24, Shade::Comment)];
		// they are still there once git has said who changed the lines
		view.read_with(cx, |view, _| {
			assert_eq!(view.shades(), vec![expected; 2_000]);
		});
	}

	#[test]
	fn shade_test_file_after_another_one_has_none_of_its_colors() {
		let sandbox = Sandbox::new();
		let files: [(&str, &[u8]); 4] = [
			("long.rs", &b"fn a() {}\n".repeat(60_000)),
			("short.rs", b"// fn a() {}\n"),
			("notes.txt", b"fn a() {}\n"),
			("a.unheard", b"fn a() {}\n"),
		];
		let folder = sandbox.committed("switched", &files);
		let mut cx = TestAppContext::single();
		let (_, view, cx) = BlameView::opened(&sandbox, &folder, &mut cx);
		// the next file is asked for as soon as the first colors of the long one are there
		let next = view.clone();
		let _switched = cx.update(|_, cx| {
			cx.observe(&view, move |view, cx| {
				let view = view.read(cx);
				if view.name() == Some("long.rs") && !view.shades().is_empty() {
					next.update(cx, |view, cx| view.show(None, String::from("short.rs"), Some("short.rs".into()), cx));
				}
			})
		});
		view.update(cx, |view, cx| view.show(None, String::from("long.rs"), Some("long.rs".into()), cx));
		BlameView::waits_until(&view, cx, |view| view.texts() == ["// fn a() {}"]);
		BlameView::waits_until(&view, cx, |view| view.reading.is_none());
		for _ in 0..20 {
			cx.run_until_parked();
			thread::sleep(Duration::from_millis(5));
		}
		view.read_with(cx, |view, _| {
			assert_eq!(view.shades(), [[(0..12, Shade::Comment)]]);
		});
		// plain text and a language that nobody knows stay as they are
		for name in ["notes.txt", "a.unheard"] {
			BlameView::shaded(&view, name, cx);
			view.read_with(cx, |view, _| {
				assert_eq!(view.texts(), ["fn a() {}"]);
				assert!(view.shades().is_empty(), "{name}");
			});
		}
		BlameView::shaded(&view, "short.rs", cx);
		view.read_with(cx, |view, _| {
			assert_eq!(view.shades(), [[(0..12, Shade::Comment)]]);
		});
	}

	#[test]
	fn marks_test_colors_of_the_code_under_what_was_found_and_what_is_selected() {
		// a mark of the byte order, a tab, a letter of two bytes, and a line that is cut inside of its string
		let long = format!("let long = \"{}\";", "\t".repeat(3_000));
		let many = format!("\"{}\"", ["let"; 8].join(" "));
		let text = format!("\u{feff}let a = \"let\";\n\tlet b = \"\u{e9}\";\n{many}\n{long}\nend\n");
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("marked", &[("a.rs", text.as_bytes())]);
		let mut app = TestAppContext::single();
		let (_, view, mut cx) = BlameView::in_window(&sandbox, &folder, &mut app);
		BlameView::shaded(&view, "a.rs", &mut cx);
		view.read_with(&cx, |view, _| {
			let lengths = view.texts().into_iter().map(str::len);
			assert_eq!(lengths.collect::<Vec<_>>(), [17, 17, 33, 12_014, 3]);
			let first = [(3..6, Shade::Keyword), (11..16, Shade::String)];
			assert_eq!(view.shades()[0], first);
			assert_eq!(view.shades()[2], [(0..33, Shade::String)]);
			let long = [(0..3, Shade::Keyword), (11..12_013, Shade::String)];
			assert_eq!(view.shades()[3], long);
		});
		let words = view.read_with(&cx, |view, _| view.words.clone());
		cx.update(|window, cx| {
			words.update(cx, |words, cx| words.replace("let", window, cx));
		});
		BlameView::waits_until(&view, &mut cx, |view| view.found() == (0, 12));
		// on to the place in the second line
		view.update(&mut cx, |view, cx| {
			view.hits.step(true);
			let line = view.hits.step(true);
			view.go_to(line, cx);
		});
		// all of the three lines in the middle are selected
		let (_, line, text) = BlameView::columns(&view, &mut cx);
		let from = point(text, line.center().y + px(18.));
		let to = point(text + px(8.), line.center().y + px(72.));
		cx.simulate_mouse_down(from, MouseButton::Left, Modifiers::none());
		cx.simulate_mouse_move(to, MouseButton::Left, Modifiers::none());
		cx.simulate_mouse_up(to, MouseButton::Left, Modifiers::none());
		for mode in [ThemeMode::Light, ThemeMode::Dark] {
			cx.update(|window, cx| {
				Theme::change(mode, Some(window), cx);
				window.refresh();
			});
			// drawn too, where a place inside of a letter or behind the end of a line stops the app
			cx.run_until_parked();
			view.read_with(&cx, |view, cx| {
				let theme = cx.theme();
				let color = |shade: Shade| {
					let (light, dark) = shade.colors();
					Some(Hsla::from(rgb(if mode.is_dark() { dark } else { light })))
				};
				let style = |color: Option<Hsla>, behind: Option<Hsla>| HighlightStyle {
					color,
					background_color: behind,
					..HighlightStyle::default()
				};
				let found = Some(theme.yellow.opacity(0.3));
				let selected = Some(theme.selection);
				let selection = SelectedRows::of(&view.selectable.selection, cx);
				let marks = |line, length| view.marks(line, length, selection.as_ref(), cx);
				let (keyword, string) = (color(Shade::Keyword), color(Shade::String));
				assert_eq!(
					marks(0, 17),
					[
						(3..6, style(keyword, found)),
						(11..12, style(string, None)),
						(12..15, style(string, found)),
						(15..16, style(string, None)),
					]
				);
				// the place that was gone to last has black letters on its own yellow and nothing else
				let current = style(Some(black()), Some(theme.yellow.opacity(0.8)));
				assert_eq!(
					marks(1, 17),
					[
						(0..4, style(None, selected)),
						(4..7, current),
						(7..12, style(None, selected)),
						(12..16, style(string, selected)),
						(16..17, style(None, selected)),
					]
				);
				// the string goes on behind the end of what is drawn of the line
				let long = marks(3, 10_000);
				let pieces = long.iter().map(|(range, _)| range.clone());
				assert_eq!(pieces.collect::<Vec<_>>(), [0..3, 3..11, 11..10_000]);
				// what was found and is selected looks selected
				assert_eq!(long[0].1, style(keyword, selected));
				assert_eq!(long[1].1, style(None, selected));
				assert_eq!(long[2].1, style(string, selected));
			});
			// each place in its turn, because the order in which gpui lays styles over each other is not said
			for place in 0..12 {
				view.update(&mut cx, |view, _| view.hits.at = place);
				view.read_with(&cx, |view, cx| {
					let current = HighlightStyle {
						color: Some(black()),
						background_color: Some(cx.theme().yellow.opacity(0.8)),
						..HighlightStyle::default()
					};
					let selection = SelectedRows::of(&view.selectable.selection, cx);
					let (line, range) = view.hits.places[place].clone();
					let length = view.texts()[line].len().min(10_000);
					let marks = view.marks(line, length, selection.as_ref(), cx);
					assert!(marks.contains(&(range, current)), "{place} {marks:?}");
				});
			}
			view.update(&mut cx, |view, _| view.hits.at = 2);
		}
	}

	#[test]
	fn of_test_mark_of_the_byte_order_moves_the_colors_by_a_letter() {
		// macos drops the mark where it draws a line and counts the letters as if it was still there, so the first
		// letter lost its color, the sign behind each word got one, and what was selected began a letter too late
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("order", &[("a.rs", b"\xef\xbb\xbflet x = 1;\n")]);
		let mut cx = TestAppContext::single();
		let (_, view, cx) = BlameView::opened(&sandbox, &folder, &mut cx);
		BlameView::shaded(&view, "a.rs", cx);
		view.read_with(cx, |view, _| {
			let text = view.texts()[0];
			assert!(!text.contains('\u{feff}'), "{text:?}");
			let shades = view.shades()[0].iter();
			let pieces = shades.map(|(range, shade)| (&text[range.clone()], *shade));
			assert_eq!(pieces.collect::<Vec<_>>(), [("let", Shade::Keyword), ("1", Shade::Number)]);
		});
	}

	#[test]
	fn marks_test_color_that_ends_inside_of_a_letter() {
		// letters of several signs that are drawn as one: a keycap, a family and a flag
		// a color that ends inside of one takes it apart, and the text behind it moves
		let text = "## 1\u{fe0f}\u{20e3} first\na \u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467} b\na \u{1f1e9}\u{1f1ea} b\n";
		let sandbox = Sandbox::new();
		let files = [("a.md", "#\u{fe0f}\u{20e3} channels\n".as_bytes()), ("a.txt", text.as_bytes())];
		let folder = sandbox.committed("letters", &files);
		let mut app = TestAppContext::single();
		let (_, view, mut cx) = BlameView::in_window(&sandbox, &folder, &mut app);
		let words = view.read_with(&cx, |view, _| view.words.clone());
		let mut cut = Vec::new();
		for (name, line, word, letter) in [
			("a.md", 0, "", 0..7),
			("a.txt", 0, "1", 3..10),
			("a.txt", 1, "\u{1f469}", 2..20),
			("a.txt", 2, "\u{1f1e9}", 2..10),
		] {
			BlameView::shaded(&view, name, &mut cx);
			cx.update(|window, cx| {
				words.update(cx, |words, cx| words.set_value(word, window, cx));
			});
			view.update(&mut cx, |view, cx| view.look(true, cx));
			let count = usize::from(!word.is_empty());
			BlameView::waits_until(&view, &mut cx, |view| view.found() == (0, count));
			view.read_with(&cx, |view, cx| {
				let marks = view.marks(line, view.texts()[line].len(), None, cx);
				let colored = marks.into_iter().filter(|(_, style)| style.color.is_some());
				cut.extend(colored.map(|(range, _)| range).filter(|range| {
					let is_beside = range.end <= letter.start || letter.end <= range.start;
					!is_beside && !(range.start <= letter.start && letter.end <= range.end)
				}));
			});
		}
		assert!(cut.is_empty(), "{cut:?}");
	}

	#[test]
	fn marks_test_selection_of_the_place_that_was_gone_to_last_can_be_seen() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("chosen", &[("a.rs", b"let word = 1;\n")]);
		let mut app = TestAppContext::single();
		let (_, view, mut cx) = BlameView::in_window(&sandbox, &folder, &mut app);
		BlameView::shaded(&view, "a.rs", &mut cx);
		let words = view.read_with(&cx, |view, _| view.words.clone());
		cx.update(|window, cx| {
			words.update(cx, |words, cx| words.replace("word", window, cx));
		});
		BlameView::waits_until(&view, &mut cx, |view| view.found() == (0, 1));
		// a drag over the letters of the word that was found, and over nothing else
		let (_, line, _) = BlameView::columns(&view, &mut cx);
		let [from, to] = [4, 8].map(|byte| {
			let words = view.read_with(&cx, |view, _| view.selectable.drawn[0].1.clone());
			let across = words.position_for_index(byte).expect("a place").x;
			point(across, line.center().y)
		});
		cx.simulate_mouse_down(from, MouseButton::Left, Modifiers::none());
		cx.simulate_mouse_move(to, MouseButton::Left, Modifiers::none());
		cx.simulate_mouse_up(to, MouseButton::Left, Modifiers::none());
		cx.run_until_parked();
		view.read_with(&cx, |view, cx| {
			assert_eq!(view.selected_text(cx).as_deref(), Some("word"));
			let selection = SelectedRows::of(&view.selectable.selection, cx);
			let selected = view.marks(0, 13, selection.as_ref(), cx);
			assert_ne!(selected, view.marks(0, 13, None, cx));
		});
	}

	#[test]
	fn whole_letters_test_part_that_ends_inside_of_a_letter_of_several_signs() {
		// a keycap from 1, a family from 8, a flag from 26, an accent of its own from 34 and a syllable of three
		// signs from 37
		let text = "a1\u{fe0f}\u{20e3}\u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467}\u{1f1e9}\u{1f1ea}e\u{301}\u{1112}\u{1161}\u{11ab}z";
		let whole = |part| BlameView::whole_letters(text, part);
		for (part, expected) in [
			(1..2, 1..8),
			(15..19, 8..26),
			(26..30, 26..34),
			(30..34, 26..34),
			(35..37, 34..37),
			(40..43, 37..46),
			(0..5, 0..8),
			(5..47, 1..47),
			(19..35, 8..37),
			// between letters it stays as it is
			(0..1, 0..1),
			(1..8, 1..8),
			(8..34, 8..34),
			(46..47, 46..47),
			(0..47, 0..47),
			// nothing stays nothing, and does not become a whole letter
			(5..5, 5..5),
			(16..16, 16..16),
			(Range { start: 9, end: 3 }, Range { start: 9, end: 3 }),
			// an end behind the text or inside of a sign stays where it is, and the other one is still moved
			(40..99, 37..99),
			(3..4, 3..4),
			(3..15, 3..26),
		] {
			assert_eq!(whole(part.clone()), expected, "{part:?}");
		}
		assert_eq!(BlameView::whole_letters("", 0..3), 0..3);
		let signs = [
			"a",
			"1",
			"\u{fe0f}",
			"\u{20e3}",
			"\u{200d}",
			"\u{1f469}",
			"\u{1f1e9}",
			"\u{301}",
			"\u{1112}",
			"\u{1161}",
			"\u{915}",
			"\u{94d}",
			"\u{feff}",
			"\r",
			"\n",
			" ",
		];
		let mut random = Random(0x1e77e5);
		for _ in 0..2_000 {
			let count = random.next() % 12;
			let text = (0..count).map(|_| signs[random.next() as usize % signs.len()]);
			let text = text.collect::<String>();
			let mut place = || random.next() as usize % (text.len() + 3);
			let part = place()..place();
			let whole = BlameView::whole_letters(&text, part.clone());
			if part.is_empty() {
				assert_eq!(whole, part, "{text:?}");
				continue;
			}
			// never less than was asked for, and nothing more to add the second time
			assert!(whole.start <= part.start && part.end <= whole.end, "{text:?} {part:?}");
			let again = BlameView::whole_letters(&text, whole.clone());
			assert_eq!(again, whole, "{text:?} {part:?}");
		}
	}

	#[test]
	fn marks_test_place_that_was_found_and_is_selected_looks_selected() {
		// a place that is not the one gone to last has a color behind it, as the selection has, and gpui shows
		// either one of two, so that some selected words looked as they did before
		// the second line has a letter of several signs, which a color behind a part of it takes apart too
		let text = format!("{}1\n1\u{fe0f}\u{20e3} word\n", "word ".repeat(8));
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("chosen", &[("a.txt", text.as_bytes())]);
		let mut app = TestAppContext::single();
		let (_, view, mut cx) = BlameView::in_window(&sandbox, &folder, &mut app);
		BlameView::shaded(&view, "a.txt", &mut cx);
		let words = view.read_with(&cx, |view, _| view.words.clone());
		cx.update(|window, cx| {
			words.update(cx, |words, cx| words.replace("word", window, cx));
		});
		BlameView::waits_until(&view, &mut cx, |view| view.found() == (0, 9));
		let (_, line, _) = BlameView::columns(&view, &mut cx);
		let place = |word: usize| word * 5..word * 5 + 4;
		for chosen in 1..8 {
			let [from, to] = [place(chosen).start, place(chosen).end].map(|byte| {
				let words = view.read_with(&cx, |view, _| view.selectable.drawn[0].1.clone());
				let across = words.position_for_index(byte).expect("a place").x;
				point(across, line.center().y)
			});
			cx.simulate_mouse_down(from, MouseButton::Left, Modifiers::none());
			cx.simulate_mouse_move(to, MouseButton::Left, Modifiers::none());
			cx.simulate_mouse_up(to, MouseButton::Left, Modifiers::none());
			cx.run_until_parked();
			view.read_with(&cx, |view, cx| {
				assert_eq!(view.selected_text(cx).as_deref(), Some("word"));
				let theme = cx.theme();
				let behind = |color: Hsla| HighlightStyle { background_color: Some(color), ..HighlightStyle::default() };
				let expected = (0..8).map(|word| {
					let style = match word {
						0 => HighlightStyle { color: Some(black()), ..behind(theme.yellow.opacity(0.8)) },
						word if word == chosen => behind(theme.selection),
						_ => behind(theme.yellow.opacity(0.3)),
					};
					(place(word), style)
				});
				let selection = SelectedRows::of(&view.selectable.selection, cx);
				assert_eq!(view.marks(0, 41, selection.as_ref(), cx), expected.collect::<Vec<_>>(), "{chosen}");
			});
		}
		// the keycap is found by its digit after the one above, and is marked as the whole letter that it is drawn as
		cx.update(|window, cx| {
			words.update(cx, |words, cx| words.set_value("1", window, cx));
		});
		view.update(&mut cx, |view, cx| view.look(true, cx));
		BlameView::waits_until(&view, &mut cx, |view| view.found() == (0, 2));
		view.read_with(&cx, |view, cx| {
			let found =
				HighlightStyle { background_color: Some(cx.theme().yellow.opacity(0.3)), ..HighlightStyle::default() };
			assert_eq!(view.marks(1, 12, None, cx), [(0..7, found)]);
		});
	}
}
