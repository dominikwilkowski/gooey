use {
	super::{
		FocusCommit, Gooey,
		avatars::Avatars,
		browser::{BlameWindow, Browser, FileHistoryWanted},
		changed_image::{ChangedImage, ImageChange},
		commit_menu::Chosen,
		copied::{Copied, CopiedHash},
		describe_area::{DescribeArea, Ended},
		diff_colors::{ColoredRows, DiffedFile},
		diff_row::DiffRow,
		file_row::FileRow,
		history::{Badge, BadgeKind, When},
		hosted_signature::HostedSignatures,
		message_editor::MessageEditor,
		message_images::MessageImages,
		message_view::MessageView,
		off::Off,
		resolve_view::{ResolveView, ResolveWanted},
		row_menu::{Outline, RowMenu},
		row_selection::{DrawnRow, SelectedRows, Spot},
		screen::{ScreenWanted, Topic},
		session::{Loaded, Session},
		sideways::Sideways,
		stashes::DraggedStash,
		sticky::StickyHeading,
		syntax::Shades,
		text_pane::TextPane,
		working_copy::WorkingCopy,
	},
	crate::{
		git::StashedFile,
		jj::{self, Conflicts},
		vcs::{
			self, Body, Change, ChangeId, Commit, Details, DraftFile, Failure, FileDiff, Immutable, LineKind, Person,
			Revision, Tool,
		},
	},
	gpui::{
		AnyElement, App, AppContext, AvailableSpace, Bounds, Context, Div, Entity, FocusHandle, FontWeight, HitboxBehavior,
		Hsla, IntoElement, MouseDownEvent, MouseMoveEvent, ParentElement, Pixels, Point, Render, ScrollHandle,
		SharedString, Styled, StyledText, Subscription, Task, TextLayout, Window, canvas, div, linear_color_stop,
		linear_gradient, point, prelude::*, px, relative, size,
	},
	gpui_base::{SelectableText, TextSelectionHandle},
	gpui_component::{
		ActiveTheme, ElementExt, Icon, Selectable, Sizable,
		button::{Button, ButtonGroup, ButtonVariants},
		h_flex,
		menu::{PopupMenu, PopupMenuItem},
		scroll::ScrollableElement,
		v_flex,
	},
	gpui_kit_assets::IconName,
	jiff::tz::TimeZone,
	smol::future,
	std::{
		collections::{BTreeMap, BTreeSet},
		ffi::{OsStr, OsString},
		iter,
		path::PathBuf,
		slice,
	},
};

/// one file that a commit changed, with the rows of its diff ready to be drawn
pub(super) struct ChangedFile {
	/// nothing where the path in the header of the diff could not be read
	pub change: Option<Change>,
	pub name: SharedString,
	/// the name that the file has in the commit, and nothing where the commit deleted it
	path: Option<PathBuf>,
	/// the name before the commit, and nothing where the commit added the file
	old_path: Option<PathBuf>,
	/// the commit that holds the file, where that is another one than the one on screen
	beside: Option<String>,
	pub rows: ColoredRows,
	/// what the colors of the rows are made from, once they are in sight
	pub colors_from: Option<DiffedFile>,
	/// shows in place of the first row, once the file turns out to be an image
	image: Option<ImageChange>,
}

impl ChangedFile {
	pub fn of(diff: &FileDiff) -> Self {
		let lossy = |path: &PathBuf| path.to_string_lossy().into_owned();
		let says = |words: &[u8]| {
			let mut lines = diff.header.split(|byte| *byte == b'\n');
			lines.any(|line| line.starts_with(words))
		};
		let (change, name) = match (&diff.old_path, &diff.new_path) {
			(None, None) => (None, String::from("Unreadable path")),
			(None, Some(new)) => (Some(Change::Added), lossy(new)),
			(Some(old), None) => (Some(Change::Deleted), lossy(old)),
			// only a file of another type, as a link, is deleted and still there under its name
			(Some(old), Some(new)) if old == new && says(b"deleted file mode ") => (Some(Change::TypeChanged), lossy(new)),
			(Some(old), Some(new)) if old == new => (Some(Change::Modified), lossy(new)),
			(Some(old), Some(new)) => {
				let change = match says(b"copy from ") {
					true => Change::Copied,
					false => Change::Renamed,
				};
				(Some(change), format!("{} \u{2192} {}", lossy(old), lossy(new)))
			}
		};
		let mut rows = DiffRow::from_files(slice::from_ref(diff));
		let image = ImageChange::of(diff, None);
		if image.is_some() {
			// an svg has lines too, and shows above them
			let needless = rows.iter().position(DiffRow::has_no_lines);
			let first = needless.map(|row| rows.remove(row));
			rows.insert(0, first.unwrap_or(DiffRow::Note(SharedString::default())));
		}
		Self {
			change,
			name: SharedString::from(name),
			path: diff.new_path.clone(),
			old_path: diff.old_path.clone(),
			beside: None,
			rows: ColoredRows::new(rows),
			colors_from: DiffedFile::of(diff, None),
			image,
		}
	}

	/// what goes back into the working copy when this file is dragged out of a stash, and nothing where no name of
	/// it could be read
	fn in_stash(&self) -> Option<StashedFile> {
		let path = self.path.as_ref().or(self.old_path.as_ref())?;
		// the file that a copy was made from can have a change of its own, which is another row
		let is_renamed = self.change == Some(Change::Renamed);
		Some(StashedFile {
			path: path.clone(),
			renamed_from: self.old_path.clone().filter(|_| is_renamed),
			untracked: self.beside.is_some(),
		})
	}
}

/// a row below the details of a commit: a changed file, or under an open file a row of its diff
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ChangesetRow {
	File(usize),
	Line { file: usize, row: usize },
}

impl ChangesetRow {
	/// the rows for files whose diffs have these many rows, where only an open file shows its diff
	fn of(lengths: &[usize], open: &BTreeSet<usize>) -> Vec<Self> {
		let files = lengths.iter().enumerate().flat_map(|(file, length)| {
			let shown = match open.contains(&file) {
				true => *length,
				false => 0,
			};
			let lines = (0..shown).map(move |row| Self::Line { file, row });
			iter::once(Self::File(file)).chain(lines)
		});
		files.collect()
	}
}

/// what a field of the details says
enum Value {
	Text(SharedString),
	/// ids that a click copies, each in a line of its own with words behind it
	Ids(Vec<(CopiedHash, SharedString)>),
}

impl Value {
	fn is_empty(&self) -> bool {
		match self {
			Self::Text(text) => text.is_empty(),
			Self::Ids(ids) => ids.is_empty(),
		}
	}
}

/// everything that is read about one commit
struct Content {
	/// only jj has it
	change: Option<ChangeId>,
	/// what its description is written from, where jj lets me write one
	describes: Option<Details>,
	/// whether the disk has a text for it that jj doesn't have
	has_draft: bool,
	author: OsString,
	fields: Vec<(&'static str, Value)>,
	message: SharedString,
	files: Vec<ChangedFile>,
	summary: SharedString,
	is_merge: bool,
	/// what is in conflict, where jj says that something is
	conflicts: Option<Conflicts>,
}

impl Content {
	fn of(details: &Details, files: &[FileDiff], zone: &TimeZone) -> Self {
		Self {
			change: details.revision.as_ref().map(|revision| revision.change.clone()),
			describes: details.revision.as_ref().filter(|revision| revision.immutable.is_none()).map(|_| details.clone()),
			has_draft: false,
			author: details.author.email.clone(),
			fields: Self::fields(details, zone),
			// the line feeds that end a message would only be an empty line below it
			message: SharedString::from(MessageView::with_its_lines(String::from_utf8_lossy(&details.message).trim_end())),
			files: files.iter().map(ChangedFile::of).collect(),
			summary: SharedString::from(Self::summary(files)),
			is_merge: details.parents.len() > 1,
			conflicts: None,
		}
	}

	/// where a description waits that jj doesn't have yet
	fn draft(&self, repository: &vcs::Repository) -> Option<DraftFile> {
		let details = self.describes.as_ref()?;
		let target = details.revision.as_ref()?.change.target(&details.hash);
		Some(repository.jj()?.draft(DescribeArea::name(&target)))
	}

	/// who made the commit, when, and under which hashes
	fn fields(details: &Details, zone: &TimeZone) -> Vec<(&'static str, Value)> {
		let person = |person: &Person| {
			let (name, email) = (person.name.to_string_lossy(), person.email.to_string_lossy());
			Value::Text(format!("{name} <{email}>").into())
		};
		let when = |person: &Person| Value::Text(When::exact(person.when, zone).into());
		let hash = |hash: &str| (CopiedHash::new(hash, hash), SharedString::default());
		// a merge has a line for each parent, and the first commit of a history has none
		let parents = details.parents.iter().map(|parent| match &parent.change {
			Some((change, subject)) => (CopiedHash::change(change, true), change.described(subject).into()),
			None => hash(&parent.hash),
		});
		let parents = Value::Ids(parents.collect());
		let commit = Value::Ids(vec![hash(&details.hash)]);
		let fields = match &details.revision {
			Some(revision) => vec![
				("Change", Value::Ids(vec![(CopiedHash::change(&revision.change, false), SharedString::default())])),
				("Commit", commit),
				("Parent", parents),
				// nobody made the first change of all
				(
					"Author",
					if revision.change.is_root() { Value::Text(SharedString::default()) } else { person(&details.author) },
				),
				("Date", when(&details.author)),
			],
			None => vec![
				("Author", person(&details.author)),
				("Author Date", when(&details.author)),
				("Committer", person(&details.committer)),
				("Committer Date", when(&details.committer)),
				("Commit Hash", commit),
				("Parent Hash", parents),
				("Tree Hash", Value::Ids(vec![hash(&details.tree)])),
			],
		};
		fields.into_iter().filter(|(_, value)| !value.is_empty()).collect()
	}

	/// how much the commit changed, in words
	/// only the files where one of them is too large to show, because its lines were not counted
	fn summary(files: &[FileDiff]) -> String {
		let count = |kind: LineKind| {
			let hunks = files.iter().filter_map(|file| match &file.body {
				Body::Text(hunks) => Some(hunks),
				Body::Binary | Body::Conflict(_) | Body::TooLarge => None,
			});
			let lines = hunks.flatten().flat_map(|hunk| &hunk.lines);
			lines.filter(|line| line.kind == kind).count()
		};
		let changed = Changeset::counted(files.len(), "changed file", "changed files");
		if files.iter().any(|file| file.body == Body::TooLarge) {
			return format!("Showing {changed}");
		}
		format!(
			"Showing {changed} with {} and {}",
			Changeset::counted(count(LineKind::Added), "addition", "additions"),
			Changeset::counted(count(LineKind::Removed), "deletion", "deletions")
		)
	}
}

/// the commit that is shown, with everything that belongs to that one choice
struct Shown {
	commit: String,
	/// what the list knew of the change, which can come to be locked or to have other versions with the same hash
	revision: Option<Box<Revision>>,
	/// the branches and tags that stand at the commit
	badges: Vec<Badge>,
	content: Loaded<Content>,
	/// belongs to this one choice too, so another commit stops what still loads and starts without images
	images: Entity<MessageImages>,
	/// whether the message is taller than its part of the pane, and whether all of it shows nevertheless
	is_long: bool,
	shows_all: bool,
	/// whether the mouse was last pressed on the message
	is_message_held: bool,
	/// the question to github about the signature, which is asked once each time the commit shows
	asking_github: Option<Task<()>>,
	/// the files whose diffs are open
	open: BTreeSet<usize>,
	rows: Vec<ChangesetRow>,
	/// the number that each row has where every file is open, which stays the same when files open and close
	numbers: Vec<usize>,
	/// where each row begins below the first one, and where the last one ends
	tops: Vec<Pixels>,
	drawn: DrawnRows,
	/// the images of the files that are in sight, and nothing for a file that was read and is no image
	seen_images: BTreeMap<usize, Option<ChangedImage>>,
	/// the one file that is read to see whether it is an image
	reading_image: Option<(usize, Task<()>)>,
	/// the files that were in sight, whose lines get their colors
	coloring: BTreeMap<usize, Task<()>>,
	/// how tall the images were when they were drawn
	image_heights: BTreeMap<usize, Pixels>,
	/// the part that the rows have in the selection of the window, where the fields and the message have theirs
	selection: TextSelectionHandle,
	scroll: ScrollHandle,
	/// of the lines of all files together
	sideways: Sideways,
	_reading: Task<()>,
}

/// the rows that were drawn last, which are only those that can be seen
#[derive(Default)]
struct DrawnRows {
	/// where all rows are, seen or not
	place: Bounds<Pixels>,
	rows: Vec<DrawnRow>,
}

impl Shown {
	/// the file whose image stands in a row
	fn image_in(&self, row: usize) -> Option<(usize, &ImageChange)> {
		let ChangesetRow::Line { file, row: 0 } = *self.rows.get(row)? else {
			return None;
		};
		let image = self.content.ready()?.files.get(file)?.image.as_ref()?;
		Some((file, image))
	}

	/// works out the rows again after a file was opened or closed or an image was drawn
	fn lay_out(&mut self) {
		let files = self.content.ready().map(|content| content.files.as_slice());
		let lengths = files.unwrap_or_default().iter().map(|file| file.rows.len());
		let lengths = lengths.collect::<Vec<_>>();
		self.rows = ChangesetRow::of(&lengths, &self.open);
		let starts = lengths.iter().scan(0, |next, length| {
			let start = *next;
			*next += length + 1;
			Some(start)
		});
		let starts = starts.collect::<Vec<_>>();
		let numbers = self.rows.iter().map(|row| match *row {
			ChangesetRow::File(file) => starts[file],
			ChangesetRow::Line { file, row } => starts[file] + 1 + row,
		});
		self.numbers = numbers.collect();
		let heights = self.rows.iter().enumerate().map(|(index, row)| match row {
			ChangesetRow::File(_) => px(Changeset::FILE_ROW),
			ChangesetRow::Line { .. } => match self.image_in(index) {
				Some((file, image)) => {
					let known = self.image_heights.get(&file).copied();
					known.unwrap_or(px(match image.is_named {
						true => Changeset::IMAGE_ROW,
						false => DiffRow::HEIGHT,
					}))
				}
				None => px(DiffRow::HEIGHT),
			},
		});
		let ends = heights.scan(px(0.), |end, height| {
			*end += height;
			Some(*end)
		});
		self.tops = iter::once(px(0.)).chain(ends).collect();
	}

	fn height(&self) -> Pixels {
		self.tops.last().copied().unwrap_or_default()
	}

	/// how many pixels are left for the images that come into sight
	fn room(&self) -> u64 {
		let taken = self.seen_images.values().flatten();
		let taken = taken.map(ChangedImage::pixels).sum();
		ImageChange::MOST_PIXELS.saturating_sub(taken)
	}

	/// the row at a height below the first one
	fn row_at(&self, height: Pixels) -> usize {
		let begun = self.tops.partition_point(|top| *top <= height);
		begun.saturating_sub(1).min(self.rows.len().saturating_sub(1))
	}

	/// the words of a row that can be selected, as they are drawn
	fn words(&self, row: usize) -> SharedString {
		let words = || {
			let files = &self.content.ready()?.files;
			Some(match *self.rows.get(row)? {
				ChangesetRow::File(file) => FileRow::one_line(&files.get(file)?.name),
				ChangesetRow::Line { file, row } => files.get(file)?.rows.get(row)?.words().clone(),
			})
		};
		words().unwrap_or_default()
	}

	/// the place in the words that is closest to a place counted from the corner of the first row
	fn spot(&self, pointer: Point<Pixels>) -> Option<Spot> {
		// a word that was clicked is asked for by its upper edge, which can be rounded into the row above
		let row = self.row_at(pointer.y + px(1.));
		// a drag can be above or below what is seen
		let rows = self.drawn.rows.iter();
		let drawn = rows.min_by_key(|drawn| drawn.index.abs_diff(row))?;
		Spot::closest(
			*self.numbers.get(drawn.index)?,
			&drawn.words,
			self.drawn.place.left() + pointer.x,
			self.words(drawn.index).len(),
		)
	}

	/// what is selected in the rows, as it is in the files
	fn selected_text(&self, cx: &App) -> Option<String> {
		let selected = SelectedRows::of(&self.selection, cx)?;
		let files = self.content.ready().map(|content| &content.files);
		let touched = selected.rows();
		let rows = self.numbers.iter().enumerate();
		let rows = rows.filter(|(_, number)| touched.contains(number));
		let lines = rows.filter_map(|(row, number)| {
			let part = selected.within(*number, self.words(row).len());
			Some(match *self.rows.get(row)? {
				ChangesetRow::File(_) => String::from(self.words(row).get(part)?),
				ChangesetRow::Line { file, row } => files?.get(file)?.rows.get(row)?.copied(part),
			})
		});
		Some(lines.collect::<Vec<_>>().join("\n"))
	}

	fn has_all_open(&self) -> bool {
		let files = self.content.ready().map(|content| content.files.len());
		files.is_some_and(|files| files > 0 && self.open.len() == files)
	}

	/// the name of the file that the first row in sight belongs to, while its own place is above the pane
	/// it is found without a look at the rows of the file, which can be a million
	fn stuck(&self, first: usize, place: Bounds<Pixels>, pane: Bounds<Pixels>) -> Option<StickyHeading> {
		let (name, file) = match *self.rows.get(first)? {
			ChangesetRow::File(file) => (first, file),
			ChangesetRow::Line { file, row } => (first.checked_sub(row + 1)?, file),
		};
		let lines = match self.open.contains(&file) {
			true => self.content.ready()?.files.get(file)?.rows.len(),
			false => 0,
		};
		let edge = place.top() - pane.top();
		let own = edge + *self.tops.get(name)?;
		let end = edge + *self.tops.get(name + 1 + lines)?;
		StickyHeading::new(name, own, end, px(Changeset::FILE_ROW))
	}
}

/// one commit as the history shows it beside the list: who made it, its message, and the files it changed,
/// each with a diff that opens on a click and can only be read
pub struct Changeset {
	session: Entity<Session>,
	shown: Option<Shown>,
	/// whether the commits are stashes, which can keep files that git didn't track in a commit behind them
	of_stashes: bool,
	/// whether they are versions of one change, of which each shows what it changed since the one before
	of_versions: bool,
	/// all files of the commit, while they show in the place of what it changed
	tree: Option<Entity<Browser>>,
	/// the description of the change in fields, for as long as i write it
	area: Option<(Entity<DescribeArea>, Subscription)>,
	/// the commit that is to get such fields as soon as it shows
	to_describe: Option<String>,
	/// where the keyboard goes once those fields are gone, which are only there beside a list
	afterwards: Option<FocusHandle>,
}

impl Changeset {
	const FILE_ROW: f32 = 28.;
	/// how tall an image is taken to be until it is drawn once
	const IMAGE_ROW: f32 = 200.;
	/// the part of the pane that a message takes before the rest of it waits for a button
	const MESSAGE_PART: f32 = 0.6;
	const AVATAR: Pixels = px(64.);
	/// how close to an edge a drag makes the library scroll
	const SCROLL_EDGE: Pixels = px(16.);

	/// a number with the word for one or for many
	pub fn counted(count: usize, one: &str, many: &str) -> String {
		match count {
			1 => format!("1 {one}"),
			_ => format!("{count} {many}"),
		}
	}

	pub fn new(session: Entity<Session>) -> Self {
		Self {
			session,
			shown: None,
			of_stashes: false,
			of_versions: false,
			tree: None,
			area: None,
			to_describe: None,
			afterwards: None,
		}
	}

	/// the one beside a list that the keyboard goes back to
	pub fn of_history(session: Entity<Session>, list: FocusHandle) -> Self {
		Self { afterwards: Some(list), ..Self::new(session) }
	}

	pub fn of_stashes(session: Entity<Session>) -> Self {
		Self { of_stashes: true, ..Self::new(session) }
	}

	pub fn of_versions(session: Entity<Session>) -> Self {
		Self { of_versions: true, ..Self::new(session) }
	}

	/// shows a commit, or nothing when none is selected
	/// a commit never changes, so the one that is shown already is only given the names that stand at it now,
	/// unless it could not be read, which a second click tries again
	pub fn show(&mut self, commit: Option<String>, badges: Vec<Badge>, cx: &mut Context<Self>) {
		self.show_revision(commit, None, badges, cx);
	}

	/// the same with what the list knows of the change
	pub fn show_revision(
		&mut self,
		commit: Option<String>,
		revision: Option<Box<Revision>>,
		badges: Vec<Badge>,
		cx: &mut Context<Self>,
	) {
		cx.notify();
		let change = revision.as_ref().map(|revision| &revision.change.letters[..]);
		let is_same = self.shown.as_ref().is_some_and(|shown| Some(&shown.commit) == commit.as_ref());
		// the fields of the same change stay while it is read anew, so that no key gets lost
		if self.area.as_ref().is_some_and(|(area, _)| !is_same && Some(area.read(cx).change()) != change) {
			self.area = None;
		}
		let Some(commit) = commit else {
			self.shown = None;
			return;
		};
		if let Some(shown) = &mut self.shown
			&& shown.commit == commit
			// a list that doesn't hold the change knows nothing new of it
			&& shown.revision.as_deref().zip(revision.as_deref()).is_none_or(|(was, is)| Self::standing(was) == Self::standing(is))
			&& !matches!(shown.content, Loaded::Failed(_))
		{
			shown.badges = badges;
			return;
		}
		if let Some(tree) = &self.tree {
			tree.update(cx, |tree, cx| tree.show(Some(commit.clone()), None, cx));
		}
		Session::ask_again(&self.session, cx);
		let repository = self.session.read(cx).details.clone();
		let details = repository.clone();
		let images = cx.new(|_| MessageImages::new(repository.clone()));
		let (asked, of_stashes, of_versions) = (OsString::from(&commit), self.of_stashes, self.of_versions);
		let reading = cx.spawn(async move |this, cx| {
			let read = async move {
				let files = async {
					match repository.jj().filter(|_| of_versions) {
						Some(jj) => jj.evolved(&asked).await,
						None => repository.changes_of(&asked, &[]).await,
					}
				};
				let (details, files) = future::zip(repository.details(&asked), files).await;
				// a large commit takes long enough to turn into rows that it must not happen where the window is drawn
				let (details, mut files) = (details?, files?);
				let beside = details.parents.get(2).filter(|_| of_stashes).map(|parent| &parent.hash);
				let tracked = files.len();
				if let Some(beside) = beside {
					files.extend(repository.changes_of(OsStr::new(beside), &[]).await?);
				}
				let mut content = Content::of(&details, &files, &TimeZone::system());
				content.conflicts = match (repository.jj(), &details.revision) {
					(Some(jj), Some(revision)) if revision.is_conflicted => {
						// the rest of the change shows also where this can't be told
						jj.counted_conflicts_of(&jj::Target::Commit(details.hash.clone())).await.ok()
					}
					_ => None,
				};
				let kept = content.draft(&repository).map(|draft| draft.read());
				content.has_draft = kept.is_some_and(|kept| {
					kept != Default::default() && kept != MessageEditor::fields(&String::from_utf8_lossy(&details.message))
				});
				for file in &mut content.files[tracked..] {
					file.beside = beside.cloned();
				}
				Ok::<_, Failure>(content)
			};
			let content = cx.background_spawn(details.runner().until_stopped(read)).await.unwrap_or(Err(Failure::Stopped));
			// the view may be gone by the time git answers
			this
				.update(cx, |this, cx| {
					// a refresh runs into the same refusal and brings up the question, where this pane would be a dead end
					if matches!(content, Err(Failure::NamesPrograms(_))) {
						this.session.update(cx, |session, cx| session.refresh(cx));
					}
					if let Some(shown) = &mut this.shown {
						shown.content = content.into();
						// a version is only looked at for these
						let files = shown.content.ready().filter(|_| of_versions).map_or(0, |content| content.files.len());
						shown.open = (0..files).collect();
						shown.lay_out();
						cx.notify();
					}
				})
				.ok();
		});
		self.shown = Some(Shown {
			commit,
			revision,
			badges,
			content: Loaded::Loading,
			images,
			is_long: false,
			shows_all: false,
			is_message_held: false,
			asking_github: None,
			open: BTreeSet::new(),
			rows: Vec::new(),
			numbers: Vec::new(),
			tops: Vec::new(),
			drawn: DrawnRows::default(),
			seen_images: BTreeMap::new(),
			reading_image: None,
			coloring: BTreeMap::new(),
			image_heights: BTreeMap::new(),
			selection: SelectedRows::handle(
				|this: &Self, pointer| this.shown.as_ref()?.spot(pointer),
				|this, cx| this.shown.as_ref()?.selected_text(cx),
				cx,
			),
			scroll: ScrollHandle::new(),
			sideways: Sideways::default(),
			_reading: reading,
		});
	}

	/// lets the description of a commit be written as soon as it shows
	pub fn describe(&mut self, commit: String, cx: &mut Context<Self>) {
		self.tree = None;
		self.to_describe = Some(commit);
		cx.notify();
	}

	pub fn is_typing(&self, window: &Window, cx: &App) -> bool {
		self.area.as_ref().is_some_and(|(area, _)| area.read(cx).has_focus(window, cx))
	}

	/// has fields for the description of the change on screen where they were asked for, or where a text from before
	/// waits for them
	fn settle_area(&mut self, window: &mut Window, cx: &mut Context<Self>) {
		// the fields of a change that is read anew stay until that is done
		let Some((commit, content)) = self.shown.as_ref().and_then(|shown| Some((&shown.commit, shown.content.ready()?)))
		else {
			return;
		};
		let is_wanted = self.to_describe.take_if(|wanted| wanted == commit).is_some();
		let session = self.session.read(cx);
		let Some((details, change)) = content.describes.as_ref().zip(content.change.as_ref()) else {
			self.area = None;
			return;
		};
		// the current one has its fields in the working copy
		let target = change.target(commit);
		if session.is_current(&target) {
			self.area = None;
			if is_wanted {
				window.dispatch_action(Box::new(FocusCommit), cx);
			}
			return;
		}
		if let Some((area, _)) = self.area.as_ref().filter(|(area, _)| area.read(cx).is_for(&target, commit)) {
			area.update(cx, |area, cx| area.take_in(details, window, cx));
		} else {
			let draft = content.draft(&session.repository);
			let waits = draft.is_some_and(|draft| DescribeArea::has_text(&draft, content.has_draft, cx));
			// only beside a list, where there is a place for the keyboard to go back to
			let list = self.afterwards.clone().filter(|_| is_wanted || waits);
			let area = list.and_then(|list| DescribeArea::new(&self.session, details, false, list, window, cx));
			self.area = area.map(|area| {
				let ended = cx.subscribe_in(&area, window, |this, area, _: &Ended, window, cx| {
					area.update(cx, |area, cx| area.leave(window, cx));
					this.area = None;
					cx.notify();
				});
				(area, ended)
			});
		}
		if let Some((area, _)) = self.area.as_ref().filter(|_| is_wanted) {
			area.update(cx, |area, cx| area.focus(window, cx));
		}
	}

	/// what can be another for a commit that is still the same
	fn standing(revision: &Revision) -> (Option<Immutable>, Option<usize>) {
		(revision.immutable, revision.change.offset)
	}

	/// shows what the commit changed again, where all of its files show
	pub fn show_changes(&mut self, cx: &mut Context<Self>) {
		self.tree = None;
		cx.notify();
	}

	pub fn show_tree(&mut self, window: &mut Window, cx: &mut Context<Self>) {
		if let (Some(shown), None) = (&self.shown, &self.tree) {
			let commit = shown.commit.clone();
			let tree = cx.new(|cx| Browser::of_content(self.session.clone(), window, cx));
			tree.update(cx, |tree, cx| {
				tree.show(Some(commit), None, cx);
				tree.focus(window, cx);
			});
			self.tree = Some(tree);
			self.leave_sight(cx);
			cx.notify();
		}
	}

	/// lets go of the images, because the changes are not drawn from now on
	pub fn leave_sight(&mut self, cx: &mut Context<Self>) {
		// what was typed is kept, and the change can get another description before i am back
		self.area = None;
		self.read_images(&BTreeSet::new(), cx);
	}

	/// the switch between what the commit changed and all of its files
	fn ways(&self, cx: &Context<Self>) -> impl IntoElement + use<> {
		let way = |label: &'static str, selected: bool| Button::new(label).label(label).small().selected(selected);
		let changes = way("Changes", self.tree.is_none());
		let tree = way("Tree", self.tree.is_some());
		ButtonGroup::new("ways")
			.child(changes.on_click(cx.listener(|this, _, _, cx| this.show_changes(cx))))
			.child(tree.on_click(cx.listener(|this, _, window, cx| this.show_tree(window, cx))))
	}

	/// opens the diff of a file, or closes it when it is open
	/// a name that stayed at the upper edge while its lines went by is still there once they are gone
	fn toggle(&mut self, file: usize, cx: &mut Context<Self>) {
		if let Some(shown) = &mut self.shown {
			if !shown.open.remove(&file) {
				shown.open.insert(file);
			} else if let Some(name) = shown.rows.iter().position(|row| *row == ChangesetRow::File(file))
				&& let Some(own) = shown.tops.get(name)
			{
				let above = shown.scroll.bounds().top() - shown.drawn.place.top() - *own;
				let offset = shown.scroll.offset();
				let up = (offset.y + above.max(px(0.))).min(px(0.));
				shown.scroll.set_offset(point(offset.x, up));
			}
			shown.sideways.forget();
			shown.lay_out();
			cx.notify();
		}
	}

	/// opens every diff, or closes them all when all are open
	fn toggle_all(&mut self, cx: &mut Context<Self>) {
		if let Some(shown) = &mut self.shown {
			let files = shown.content.ready().map(|content| content.files.len());
			shown.open = match shown.has_all_open() {
				true => BTreeSet::new(),
				false => BTreeSet::from_iter(0..files.unwrap_or_default()),
			};
			shown.sideways.forget();
			shown.lay_out();
			cx.notify();
		}
	}

	fn field(name: &'static str, value: impl IntoElement, cx: &Context<Self>) -> Div {
		h_flex()
			.items_start()
			.gap_3()
			.child(div().flex_none().w(px(110.)).text_right().text_color(cx.theme().muted_foreground).child(name))
			.child(div().debug_selector(|| format!("field {name}")).flex_1().min_w_0().child(value))
	}

	/// who made the commit
	fn fields(
		shown: &Shown,
		content: &Content,
		signature: Option<[SharedString; 2]>,
		hosted: Option<SharedString>,
		cx: &Context<Self>,
	) -> impl IntoElement + use<> {
		let fields = content.fields.iter();
		let fields = fields.map(|(name, value)| match value {
			Value::Ids(ids) => {
				let ids = ids.iter().enumerate().map(|(line, (id, words))| {
					if words.is_empty() {
						return id.clone().into_any_element();
					}
					let words = SelectableText::new((*name, line), words.clone()).in_paint_order();
					let words = div().flex_1().min_w_0().truncate().child(words);
					h_flex().max_w_full().gap_2().child(id.clone()).child(words).into_any_element()
				});
				Self::field(name, v_flex().items_start().children(ids), cx)
			}
			Value::Text(text) => {
				let value = SelectableText::new(*name, text.clone());
				Self::field(name, value.in_paint_order(), cx)
			}
		});
		// the list beside this one has the same badges, and a test that looks for one there must not find it here
		let refs = |name: &'static str, is_one: fn(&Badge) -> bool| {
			let badges = shown.badges.iter().filter(|badge| is_one(badge));
			let badges = badges.map(|badge| badge.render(cx).debug_selector(|| String::from("ref"))).collect::<Vec<_>>();
			(!badges.is_empty()).then(|| Self::field(name, h_flex().flex_wrap().gap_1().children(badges), cx))
		};
		let refs = match content.change {
			None => [refs("Refs", |_| true), None],
			Some(_) => [
				refs("Bookmarks", |badge| !matches!(badge.kind, BadgeKind::Tag | BadgeKind::Workspace)),
				refs("Tags", |badge| badge.kind == BadgeKind::Tag),
			],
		};
		let signature = signature.map(|[words, key]| {
			let words = SelectableText::new("Signature", words).in_paint_order();
			let quiet = |name: &'static str, words: SharedString| {
				div().text_xs().text_color(cx.theme().muted_foreground).child(SelectableText::new(name, words).in_paint_order())
			};
			let hosted = hosted.map(|hosted| quiet("Signature on GitHub", hosted));
			// a signature that could not be checked names no key
			let key = (!key.is_empty()).then(|| quiet("Signing Key", key));
			let words = v_flex().child(words).children(key).children(hosted);
			Self::field("Signature", words, cx)
		});
		v_flex()
			.flex_grow_1()
			.flex_basis(px(280.))
			.min_w_0()
			.gap_1()
			.children(fields)
			.children(signature)
			.children(refs.into_iter().flatten())
	}

	/// what the commit says, as tall as it is, or cut with a soft edge where it would push the files too far down
	fn message(shown: &Shown, content: &Content, cx: &Context<Self>) -> impl IntoElement + use<> {
		let theme = cx.theme();
		let is_cut = shown.is_long && !shown.shows_all;
		let changeset = cx.weak_entity();
		let whole =
			div().pt_3().pb_2().child(MessageView::of(&shown.commit, content.message.clone(), &shown.images)).on_prepaint(
				move |place, _, cx| {
					// the button comes with the next frame, because this one is laid out already
					cx.defer(move |cx| {
						let measured = changeset.update(cx, |this, cx| {
							this.measure_message(place.size.height, cx);
						});
						measured.ok();
					});
				},
			);
		div()
			.id("message")
			.debug_selector(|| String::from("message"))
			.flex_none()
			.relative()
			.mx_3()
			.border_t_1()
			.border_color(theme.border)
			.when(!shown.shows_all, |message| message.max_h(relative(Self::MESSAGE_PART)).overflow_hidden())
			.child(whole)
			.when(is_cut, |message| {
				let edge = linear_gradient(
					180.,
					linear_color_stop(theme.background.opacity(0.), 0.),
					linear_color_stop(theme.background, 1.),
				);
				message.child(div().absolute().bottom_0().w_full().h(px(48.)).bg(edge)).child(Self::opening(cx))
			})
	}

	/// opens a cut message for a drag that begins in it and goes on below the edge, where the library would scroll
	/// the text that is hidden there
	fn opening(cx: &Context<Self>) -> impl IntoElement + use<> {
		let changeset = cx.entity();
		let listeners = canvas(
			|_, _, _| (),
			move |place, _, window, _| {
				let seen = place.intersect(&window.content_mask().bounds);
				let edge = seen.bottom() - Self::SCROLL_EDGE;
				window.on_mouse_event({
					let changeset = changeset.clone();
					move |event: &MouseDownEvent, phase, _, cx| {
						if phase.capture() {
							let is_held = seen.contains(&event.position);
							changeset.update(cx, |this, _| {
								if let Some(shown) = &mut this.shown {
									shown.is_message_held = is_held;
								}
							});
						}
					}
				});
				window.on_mouse_event(move |event: &MouseMoveEvent, phase, _, cx| {
					let shown = changeset.read(cx).shown.as_ref();
					if phase.capture()
						&& event.dragging()
						&& event.position.y > edge
						&& shown.is_some_and(|shown| shown.is_message_held)
					{
						changeset.update(cx, Self::toggle_message);
						cx.stop_propagation();
					}
				});
			},
		);
		listeners.absolute().inset_0()
	}

	fn measure_message(&mut self, height: Pixels, cx: &mut Context<Self>) {
		if let Some(shown) = &mut self.shown {
			let is_long = height > shown.scroll.bounds().size.height * Self::MESSAGE_PART;
			if shown.is_long != is_long {
				shown.is_long = is_long;
				cx.notify();
			}
		}
	}

	fn toggle_message(&mut self, cx: &mut Context<Self>) {
		if let Some(shown) = &mut self.shown {
			shown.shows_all = !shown.shows_all;
			if !shown.shows_all {
				// the button stood at the end of the message, which is far above it now
				shown.scroll.set_offset(Point::default());
			}
			cx.notify();
		}
	}

	/// the line above the files, which says how much the commit changed
	fn summary(shown: &Shown, content: &Content, cx: &Context<Self>) -> impl IntoElement + use<> {
		let theme = cx.theme();
		let all = match shown.has_all_open() {
			true => "Collapse All",
			false => "Expand All",
		};
		h_flex()
			.flex_none()
			.h(px(28.))
			.px_3()
			.gap_2()
			.justify_between()
			.border_y_1()
			.border_color(theme.border)
			.child(
				Button::new("expand-all")
					.label(all)
					.xsmall()
					.custom(Gooey::quiet(cx))
					.on_click(cx.listener(|this, _, _, cx| this.toggle_all(cx))),
			)
			.child(div().truncate().text_xs().text_color(theme.muted_foreground).child(content.summary.clone()))
	}

	/// what stands in the place of the files where there are none
	fn nothing(&self, content: &Content) -> &'static str {
		match (self.of_stashes, content.is_merge) {
			// a stash is a merge to git and to nobody else
			(true, _) => "This stash changes no files",
			(false, true) => "This merge changes no files",
			(false, false) if content.change.is_some() => "This change is empty",
			(false, false) => "This commit changes no files",
		}
	}

	fn no_files(nothing: &'static str, cx: &App) -> impl IntoElement + use<> {
		let theme = cx.theme();
		div()
			.debug_selector(|| String::from("nothing"))
			.flex_none()
			.px_3()
			.py_2()
			.border_t_1()
			.border_color(theme.border)
			.text_color(theme.muted_foreground)
			.child(nothing)
	}

	/// a row of the files: the name of a file with an arrow that opens its diff, or a row of that diff
	fn row(&self, index: usize, selected: Option<&SelectedRows>, cx: &Context<Self>) -> Option<(TextLayout, AnyElement)> {
		let theme = cx.theme();
		let shown = self.shown.as_ref()?;
		let files = &shown.content.ready()?.files;
		let number = *shown.numbers.get(index)?;
		let words = |words: &SharedString, shades: Option<&Shades>| {
			let length = DiffRow::in_sight(words).len();
			let part = selected.map(|selected| selected.within(number, length));
			let words = ColoredRows::words(words, shades, part, theme);
			(words.layout().clone(), words)
		};
		match *shown.rows.get(index)? {
			ChangesetRow::File(number) => {
				let file = files.get(number)?;
				let arrow = match shown.open.contains(&number) {
					true => IconName::ChevronDown,
					false => IconName::ChevronRight,
				};
				let (layout, name) = words(&FileRow::one_line(&file.name), None);
				let row = h_flex()
					.id(index)
					.debug_selector(|| format!("file {number}"))
					.h(px(Self::FILE_ROW))
					.w_full()
					.px_3()
					.gap_2()
					.border_b_1()
					.border_color(theme.border)
					.hover(|row| row.bg(Gooey::hovered(cx)))
					.on_click(cx.listener(move |this, event, _, cx| {
						if !Copied::selects_text(event) {
							this.toggle(number, cx);
						}
					}))
					.child(Icon::new(arrow).xsmall().text_color(theme.muted_foreground))
					.child(WorkingCopy::change_badge(file.change, cx))
					.child(div().truncate().child(name));
				let path = file.path.clone();
				let commit = file.beside.as_ref().unwrap_or(&shown.commit).clone();
				let session = self.session.clone();
				let in_stash = file.in_stash().filter(|_| self.of_stashes);
				let in_stash = in_stash.map(|in_stash| DraggedStash {
					commit: shown.commit.clone(),
					file: Some(in_stash),
					words: FileRow::one_line(&file.name),
					place: Point::default(),
				});
				// one file of a stash goes back into the working copy by itself
				let row = row.when_some(in_stash.clone(), |row, dragged| {
					row.on_drag(dragged, |dragged, place, window, cx| dragged.held_at(place, window, cx))
				});
				let about = (file.name.clone(), number);
				let row = RowMenu::new(row, about, Outline::Square, move |menu, _, cx| {
					let menu = Self::menu(menu, path.clone(), commit.clone(), session.clone(), cx);
					let Some(stashed) = in_stash.clone() else {
						return menu;
					};
					// the same as the drag, for a hand that doesn't want to drag
					let (apply, session) = ("Apply Stash\u{2026}", session.downgrade());
					menu.item(PopupMenuItem::new(apply).on_click(move |_, window, cx| {
						stashed.drop_on(&session, window, cx);
					}))
				});
				Some((layout, row.into_any_element()))
			}
			ChangesetRow::Line { file, row } => {
				// read only: a row of the diff as the working copy draws it, without anything to click
				let rows = &files.get(file)?.rows;
				let line = rows.get(row)?;
				let (layout, words) = words(line.words(), rows.shades(row));
				if let Some((_, image)) = shown.image_in(index) {
					let seen = shown.seen_images.get(&file);
					let reading = || div().p_3().child("Loading the image\u{2026}");
					let drawn = match seen {
						Some(Some(image)) => {
							let toggle = cx.listener(move |this, _, _, cx| this.toggle_difference(file, cx));
							Some(image.render(toggle, cx))
						}
						None if image.is_named => Some(reading().text_color(theme.muted_foreground)),
						_ => None,
					};
					if let Some(drawn) = drawn {
						let row = Self::image_row(file, seen.is_some(), drawn, cx);
						// the words are what a selection copies in place of the image
						let words = div().absolute().invisible().child(words);
						return Some((layout, row.id(index).child(words).into_any_element()));
					}
				}
				let drawn = line
					.render(index, None, words, &shown.sideways, theme)
					.debug_selector(|| format!("line {file}:{row}"))
					.cursor_text()
					.font_family(theme.mono_font_family.clone())
					.text_size(px(12.))
					.line_height(px(DiffRow::HEIGHT));
				Some((layout, drawn.into_any_element()))
			}
		}
	}

	/// the menu of a file of the commit, in which one that the commit deleted has nothing to show
	pub fn menu(menu: PopupMenu, path: Option<PathBuf>, commit: String, session: Entity<Session>, cx: &App) -> PopupMenu {
		let is_gone = path.is_none();
		let (file, shows_history) = (path.clone(), session.clone());
		let blame = PopupMenuItem::new(session.read(cx).repository.tool().blame()).on_click(move |_, _, cx| {
			if let Some(path) = path.clone() {
				BlameWindow::open(&session, Some(commit.clone()), path, cx);
			}
		});
		let history = PopupMenuItem::new("File History").on_click(move |_, _, cx| {
			if let Some(file) = file.clone() {
				shows_history.update(cx, |_, cx| cx.emit(FileHistoryWanted(file)));
			}
		});
		menu.item(blame.off(is_gone)).item(history.off(is_gone))
	}

	/// shows what differs in the image of a file, or both of its versions again
	fn toggle_difference(&mut self, file: usize, cx: &mut Context<Self>) {
		let Some(shown) = &mut self.shown else {
			return;
		};
		// an image that is being read was given the same room, so it is read again with what is left of it
		shown.reading_image = None;
		let room = shown.room();
		if let Some(Some(image)) = shown.seen_images.get_mut(&file) {
			image.toggle_difference(room, cx);
		}
	}

	/// an image in its row, which becomes as tall as the image is
	fn image_row(file: usize, is_read: bool, image: Div, cx: &Context<Self>) -> Div {
		let changeset = cx.weak_entity();
		let image = image.on_prepaint(move |place, _, cx| {
			let changeset = changeset.clone();
			// the row gets its height with the next frame, because this one is laid out already
			cx.defer(move |cx| {
				let measured = changeset.update(cx, |this, cx| {
					if is_read {
						this.measure_image(file, place.size.height, cx);
					}
				});
				measured.ok();
			});
		});
		div().size_full().overflow_hidden().child(image)
	}

	fn measure_image(&mut self, file: usize, height: Pixels, cx: &mut Context<Self>) {
		if let Some(shown) = &mut self.shown {
			let known = shown.image_heights.get(&file).copied().unwrap_or_default();
			// where a row stands decides how its height is rounded
			if (known - height).abs() > px(1.) {
				shown.image_heights.insert(file, height);
				shown.lay_out();
				cx.notify();
			}
		}
	}

	/// reads the images that came into sight, one after the other, and lets go of those that went out of it
	fn read_images(&mut self, in_sight: &BTreeSet<usize>, cx: &mut Context<Self>) {
		let Some(shown) = &mut self.shown else {
			return;
		};
		shown.seen_images.retain(|file, image| image.is_none() || in_sight.contains(file));
		// an image that had no room is read again once those that took it are gone
		let room = shown.room();
		shown.seen_images.retain(|_, image| !image.as_ref().is_some_and(|image| image.would_fit(room)));
		shown.reading_image.take_if(|(file, _)| !in_sight.contains(file));
		let mut unread = in_sight.iter().copied();
		let unread = unread.find(|file| !shown.seen_images.contains_key(file));
		let files = shown.content.ready().map(|content| &content.files);
		let (None, Some(file), Some(files)) = (&shown.reading_image, unread, files) else {
			return;
		};
		let Some(image) = files.get(file).and_then(|file| file.image.as_ref()) else {
			return;
		};
		let left = shown.room();
		let (change, renderer) = (image.clone(), cx.svg_renderer());
		let repository = self.session.read(cx).repository.clone();
		let reading = cx.spawn(async move |this, cx| {
			let read = async move { change.read(&repository, renderer, left).await };
			let image = cx.background_spawn(read).await;
			// the view may be gone by the time an image is there
			this
				.update(cx, |this, cx| {
					if let Some(shown) = &mut this.shown {
						shown.seen_images.insert(file, image);
						shown.reading_image = None;
						cx.notify();
					}
				})
				.ok();
		});
		shown.reading_image = Some((file, reading));
	}

	/// colors the lines of the files that came into sight, each of them once, and lets go of those that went out of
	/// it before they were done, so that a quick scroll leaves no work behind for files that only went by
	fn color(&mut self, in_sight: BTreeSet<usize>, cx: &mut Context<Self>) {
		let Some(shown) = &mut self.shown else {
			return;
		};
		shown.coloring.retain(|file, coloring| coloring.is_ready() || in_sight.contains(file));
		let files = shown.content.ready().map(|content| &content.files);
		for file in in_sight {
			let known = files.and_then(|files| files.get(file));
			let known = known.filter(|_| !shown.coloring.contains_key(&file));
			let Some((rows, Some(colors))) = known.map(|file| (&file.rows, &file.colors_from)) else {
				continue;
			};
			let repository = self.session.read(cx).repository.clone();
			let coloring = colors.clone().color(rows, repository, cx, move |this, batch| {
				let content = this.shown.as_mut().map(|shown| &mut shown.content);
				if let Some(Loaded::Ready(content)) = content
					&& let Some(file) = content.files.get_mut(file)
				{
					file.rows.color(batch);
				}
			});
			shown.coloring.insert(file, coloring);
		}
	}

	/// the rows that are seen, each with its place in the window
	/// the name of the file at the upper edge comes last, so that it lies over the rows that go by below it
	fn seen_rows(
		&mut self,
		place: Bounds<Pixels>,
		pane: Bounds<Pixels>,
		cx: &mut Context<Self>,
	) -> Vec<(Bounds<Pixels>, AnyElement)> {
		let Some(shown) = &self.shown else {
			return Vec::new();
		};
		let seen = pane.intersect(&place);
		let rows = match seen.is_empty() {
			true => 0..0,
			false => {
				let row_at = |height| shown.row_at(height - place.top());
				row_at(seen.top())..row_at(seen.bottom()) + 1
			}
		};
		let in_sight = rows.clone().filter_map(|row| Some(shown.image_in(row)?.0));
		let in_sight = in_sight.collect::<BTreeSet<_>>();
		let to_color = shown.rows.get(rows.clone()).unwrap_or_default().iter();
		let to_color = to_color.filter_map(|row| match row {
			ChangesetRow::File(_) => None,
			ChangesetRow::Line { file, .. } => Some(*file),
		});
		let to_color = to_color.collect::<BTreeSet<_>>();
		let selected = SelectedRows::of(&shown.selection, cx);
		let stuck = (!rows.is_empty()).then(|| shown.stuck(rows.start, place, pane)).flatten();
		// no selection begins on a line that the name hides
		let below = stuck.map_or(px(0.), |stuck| stuck.top + px(Self::FILE_ROW));
		let below = Bounds::from_corners(point(pane.left(), pane.top() + below.max(px(0.))), pane.bottom_right());
		let drawn = rows.filter_map(|index| {
			let (top, end) = (shown.tops.get(index)?, shown.tops.get(index + 1)?);
			let origin = point(place.left(), place.top() + *top);
			let whole = Bounds::new(origin, size(place.size.width, *end - *top));
			let place = whole.intersect(&below);
			if stuck.is_some_and(|stuck| stuck.row == index || place.is_empty()) {
				return None;
			}
			let (words, row) = self.row(index, selected.as_ref(), cx)?;
			let drawn = DrawnRow { index, place, words };
			Some((drawn, (whole, row)))
		});
		let (drawn, mut rows) = drawn.unzip::<_, _, Vec<_>, Vec<_>>();
		if let Some(stuck) = stuck
			&& let Some((_, row)) = self.row(stuck.row, selected.as_ref(), cx)
		{
			let size = size(place.size.width, px(Self::FILE_ROW));
			let origin = point(place.left(), pane.top() + stuck.top);
			let row = StickyHeading::over(row, cx).into_any_element();
			rows.push((Bounds::new(origin, size), row));
		}
		if let Some(shown) = &mut self.shown {
			shown.drawn = DrawnRows { place, rows: drawn };
		}
		self.read_images(&in_sight, cx);
		self.color(to_color, cx);
		rows
	}

	/// the changed files of the commit, of which only the rows that are seen are drawn
	fn files(shown: &Shown, cx: &Context<Self>) -> impl IntoElement + use<> {
		let changeset = cx.entity();
		let selection = shown.selection.clone();
		let rows = canvas(
			{
				let changeset = changeset.clone();
				move |place, window, cx| {
					let hitbox = window.insert_hitbox(place, HitboxBehavior::Normal);
					let pane = window.content_mask().bounds;
					let mut rows = changeset.update(cx, |this, cx| this.seen_rows(place, pane, cx));
					for (place, row) in &mut rows {
						row.layout_as_root(place.size.map(AvailableSpace::Definite), window, cx);
						row.prepaint_at(place.origin, window, cx);
					}
					(hitbox, rows)
				}
			},
			move |place, (hitbox, mut rows), window, cx| {
				for (_, row) in &mut rows {
					row.paint(window, cx);
				}
				let shown = changeset.read(cx).shown.as_ref();
				let drawn = shown.map(|shown| shown.drawn.rows.clone());
				let drawn = drawn.unwrap_or_default();
				SelectedRows::register(&selection, place, &drawn, hitbox, window, cx);
			},
		);
		div().id("changed-files").flex_none().child(rows.w_full().h(shown.height()))
	}
}

impl Changeset {
	/// how many changes on top show before the rest is only a number
	const ABOVE: usize = 8;

	/// what is in conflict in a change, with the way to solve it here and what comes of that further up
	fn conflicts(&self, shown: &Shown, content: &Content, cx: &App) -> Option<impl IntoElement + use<>> {
		let (conflicts, theme) = (content.conflicts.as_ref()?, cx.theme());
		let quiet = |words: String| div().text_sm().text_color(theme.muted_foreground).child(words);
		let strong = |words: String| div().font_weight(FontWeight::MEDIUM).child(words);
		let target = content.change.as_ref()?.target(&shown.commit);
		let is_current = self.session.read(cx).is_current(&target);
		let is_locked = conflicts.change.revision.as_ref().is_some_and(|revision| revision.immutable.is_some());
		let files = conflicts.files.iter().enumerate().map(|(place, file)| {
			let sides = Self::counted(file.sides, "side", "sides");
			let count = file.conflicts.map(|count| format!("{}, ", Self::counted(count, "conflict", "conflicts")));
			let more = count.unwrap_or_default() + &sides;
			let (session, wanted) =
				(self.session.downgrade(), ResolveWanted { target: target.clone(), path: Some(file.path.clone()) });
			ResolveView::row(file, more, place, false, cx).rounded(theme.radius).when(!is_locked, |row| {
				row.cursor_pointer().on_click(move |_, _, cx| {
					session.update(cx, |_, cx| cx.emit(ScreenWanted(Topic::Resolve(wanted.clone())))).ok();
				})
			})
		});
		let files = v_flex().id("conflicts-of-change").gap_0p5().children(files);
		let resolve = (!is_locked).then(|| {
			let (session, wanted) = (self.session.downgrade(), ResolveWanted { target: target.clone(), path: None });
			let button = Button::new("resolve-change").debug_selector(|| String::from("details Resolve"));
			button.label("Resolve").primary().small().flex_none().on_click(move |_, _, cx| {
				session.update(cx, |_, cx| cx.emit(ScreenWanted(Topic::Resolve(wanted.clone())))).ok();
			})
		});
		let words = match (is_locked, is_current) {
			(true, _) => "This change is immutable, so jj doesn't let you change it.",
			(false, true) => "The result is saved in this change.",
			(false, false) => "The result is saved in this change. You stay in your current change.",
		};
		let above = (!conflicts.above.is_empty()).then(|| {
			let count = conflicts.above.len();
			let counted = match count {
				jj::Repository::ABOVE.. => format!("{count} or more changes on top are"),
				1 => String::from("1 change on top is"),
				_ => format!("{count} changes on top are"),
			};
			let rows = conflicts.above.iter().take(Self::ABOVE).map(|above| {
				let change = above.change.short();
				let id = StyledText::new(change.to_string()).with_highlights(change.looks(theme.blue));
				let files = match &above.paths[..] {
					[path] => path.to_string_lossy().into_owned(),
					paths => Self::counted(paths.len(), "file", "files"),
				};
				let subject = FileRow::one_line(&above.change.described(&above.subject));
				h_flex()
					.gap_2()
					.child(Icon::new(IconName::TriangleAlert).xsmall().flex_none().text_color(theme.danger))
					.child(div().flex_none().font_family(theme.mono_font_family.clone()).text_xs().child(id))
					.child(div().flex_1().truncate().child(subject))
					.child(quiet(FileRow::one_line(&files).to_string()).flex_none().max_w(relative(0.4)).truncate())
			});
			let more = (count > Self::ABOVE).then(|| quiet(format!("and {} more", count - Self::ABOVE)));
			v_flex()
				.debug_selector(|| String::from("conflicts on top"))
				.gap_1()
				.child(strong(format!("{counted} in conflict in the same files")))
				.children(rows)
				.children(more)
				.child(quiet(String::from(
					"jj rebases these onto the result. One that changed the same lines can stay in conflict.",
				)))
		});
		let heading = h_flex()
			.gap_2()
			.child(Icon::new(IconName::TriangleAlert).small().flex_none().text_color(theme.warning))
			.child(strong(String::from("This change has a conflict")));
		Some(
			v_flex()
				.debug_selector(|| String::from("conflicts of change"))
				.flex_none()
				.p_3()
				.gap_3()
				.border_t_1()
				.border_color(theme.border)
				.child(heading)
				.child(files)
				.child(h_flex().gap_3().child(quiet(String::from(words)).flex_1().min_w_0()).children(resolve))
				.children(above),
		)
	}
}

impl Render for Changeset {
	fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
		self.settle_area(window, cx);
		let tool = self.session.read(cx).repository.tool();
		let word = match tool {
			Tool::Git => "commit",
			Tool::Jj => "change",
		};
		let content = self.shown.as_ref().map(|shown| &shown.content);
		let content = content.and_then(Loaded::ready);
		let avatar = content.map(|content| Avatars::square(&content.author, Self::AVATAR, &self.session, cx));
		let id = self.shown.as_ref().and_then(|shown| match tool {
			Tool::Git => Some(CopiedHash::new(Commit::short(&shown.commit), &shown.commit)),
			// jj says the change only with everything else
			Tool::Jj => Some(CopiedHash::change(content?.change.as_ref()?, true)),
		});
		let describe = self.shown.as_ref().and_then(|shown| {
			self.afterwards.as_ref().and(content?.change.as_ref())?;
			let (commit, is_off) = (shown.commit.clone(), content?.describes.is_none() || self.area.is_some());
			let button = Button::new("describe-change").debug_selector(|| String::from("details Describe"));
			let button = button.label("Describe").small().off(is_off);
			Some(button.on_click(cx.listener(move |this, _, _, cx| this.describe(commit.clone(), cx))))
		});
		let evolution = self.shown.as_ref().and_then(|shown| {
			let change = self.afterwards.as_ref().and(content?.change.as_ref())?;
			let (target, session) = (change.target(&shown.commit), self.session.downgrade());
			let button = Button::new("evolution-log").debug_selector(|| String::from("details Evolution Log"));
			// nobody made the first change of all
			let button = button.label("Evolution Log").small().off(change.is_root());
			Some(button.on_click(move |_, window, cx| {
				Chosen::Show(Topic::Evolution(target.clone())).follow(&session, window, cx);
			}))
		});
		let shown = self.shown.as_ref().filter(|_| content.is_some());
		let signatures = self.session.read(cx).signatures.clone();
		let signature =
			shown.and_then(|shown| signatures.update(cx, |signatures, cx| signatures.reason(&shown.commit, cx)));
		// only a commit with a signature has a line for what github says about it, which the tree hides
		let hosted = self.shown.as_mut();
		let hosted = hosted.filter(|_| signature.is_some() && self.tree.is_none());
		let hosted = hosted.and_then(|shown| {
			let asking = &mut shown.asking_github;
			HostedSignatures::line(&self.session, &shown.commit, asking, cx)
		});
		let theme = cx.theme();
		let pane = v_flex().size_full().bg(theme.background);
		let message = |text: String, color: Hsla| div().p_3().text_color(color).child(text);
		let Some(shown) = &self.shown else {
			return pane.child(message(format!("No {word} selected"), theme.muted_foreground));
		};
		let heading = h_flex()
			.flex_none()
			.h(px(32.))
			.px_3()
			.gap_2()
			.border_b_1()
			.border_color(theme.border)
			.child(
				div()
					.font_family(theme.mono_font_family.clone())
					.font_weight(FontWeight::MEDIUM)
					.text_color(theme.muted_foreground)
					.children(id),
			)
			.child(div().flex_1())
			.children(describe)
			.children(evolution)
			// the message with its images is out of sight while the files show
			.children(self.tree.is_none().then(|| shown.images.clone()))
			// a stash is spread over several commits, and none of them has all of its files
			.children((!self.of_stashes).then(|| self.ways(cx)));
		let pane = pane.child(heading);
		if let Some(tree) = &self.tree {
			return pane.child(div().flex_1().min_h_0().child(tree.clone()));
		}
		match &shown.content {
			Loaded::Loading => pane
				.children(self.area.as_ref().map(|(area, _)| area.clone()))
				.child(message(format!("Loading the {word}\u{2026}"), theme.muted_foreground)),
			// nothing was changed by reading, so the words for a change that was stopped would be wrong
			Loaded::Failed(Failure::Stopped) => {
				pane.child(message(format!("Stopped. Click the {word} again to load it."), theme.muted_foreground))
			}
			Loaded::Failed(error) => pane.child(message(error.to_string(), theme.danger)),
			Loaded::Ready(content) => {
				let all = match shown.shows_all {
					true => "Show Less",
					false => "Show All",
				};
				let all =
					Button::new("show-all").label(all).xsmall().on_click(cx.listener(|this, _, _, cx| this.toggle_message(cx)));
				let details = v_flex()
					// a name of its own for each commit, because what is selected is remembered by it
					.id(SharedString::from(format!("details-{}", shown.commit)))
					.size_full()
					.overflow_y_scroll()
					.track_scroll(&shown.scroll)
					.child(
						// in a narrow pane the picture goes below the fields instead of over them
						h_flex()
							.flex_none()
							.flex_wrap()
							.items_start()
							.p_3()
							.gap_3()
							.child(Self::fields(shown, content, signature, hosted, cx))
							.children(avatar),
					)
					.map(|details| match &self.area {
						Some((area, _)) => details.child(area.clone()),
						None => details.child(Self::message(shown, content, cx)),
					})
					.when(shown.is_long && self.area.is_none(), |details| {
						details.child(h_flex().flex_none().px_3().py_2().child(all))
					})
					.children(self.conflicts(shown, content, cx))
					.map(|details| match content.files.is_empty() {
						true => details.child(Self::no_files(self.nothing(content), cx)),
						false => details.child(Self::summary(shown, content, cx)).child(Self::files(shown, cx)),
					})
					.child(div().flex_none().h(px(Gooey::ROOM)));
				let details = TextPane::new(&shown.scroll, details.contain_text_selection("details"));
				let details = shown.sideways.pane(div().relative().flex_1().min_h_0(), details);
				pane.child(details.vertical_scrollbar(&shown.scroll))
			}
		}
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{
			BlameWindow, ChangedFile, ChangedImage, Changeset, ChangesetRow, Content, FileHistoryWanted, Gooey, ImageChange,
			Shown, Value,
		},
		crate::{
			command::{Effect, Invocation},
			sandbox::Sandbox,
			ui::{
				describe_area::DescribeArea, diff_row::DiffRow, history::History, image_heading::ImageHeading,
				session::Session, stashes::Stashes,
			},
			vcs::{Body, Change, ChangeId, Details, FileDiff, Parent, Person, Revision},
		},
		gpui::{
			App, AppContext, Bounds, Entity, Modifiers, MouseButton, MouseDownEvent, MouseUpEvent, Pixels, Point,
			ScrollDelta, ScrollEvent, TestAppContext, TouchPhase, VisualTestContext, Window, point, px, size,
		},
		gpui_base::TextSelection,
		gpui_component::Root,
		jiff::tz::TimeZone,
		std::{
			cell::RefCell,
			collections::BTreeSet,
			ffi::{OsStr, OsString},
			fs,
			os::unix::{ffi::OsStringExt, fs::symlink},
			path::{Path, PathBuf},
			rc::Rc,
			thread,
			time::{Duration, Instant},
		},
	};

	impl Changeset {
		pub fn describe_area(&self) -> Option<Entity<DescribeArea>> {
			self.area.as_ref().map(|(area, _)| area.clone())
		}

		pub fn commit_of_tree(&self, cx: &App) -> Option<String> {
			let tree = self.tree.as_ref()?;
			tree.read(cx).commit().map(String::from)
		}

		/// the hash of the commit on screen
		pub fn commit(&self) -> Option<&str> {
			self.shown.as_ref().map(|shown| &shown.commit[..])
		}

		/// shows a commit until its message is drawn: how many images were found, how many are loaded, and
		/// whether they load
		fn drawn(view: &Entity<Self>, commit: &str, cx: &mut VisualTestContext) -> (usize, usize, bool) {
			let commit = String::from(commit);
			view.update(cx, |view, cx| view.show(Some(commit), Vec::new(), cx));
			let began = Instant::now();
			loop {
				cx.run_until_parked();
				let state = view.read_with(cx, |view, cx| {
					let shown = view.shown.as_ref()?;
					shown.content.ready()?;
					Some(shown.images.read(cx).state())
				});
				if let Some(state) = state {
					return state;
				}
				assert!(began.elapsed() < Duration::from_secs(20), "git never answered");
				thread::sleep(Duration::from_millis(5));
			}
		}

		/// the last commit in a window of its own, 700 points wide and tall, where text can be selected
		fn in_window(sandbox: &Sandbox, folder: &Path, app: &mut TestAppContext) -> (Entity<Self>, VisualTestContext) {
			app.update(gpui_component::init);
			let repository = sandbox.open(folder);
			let mut view = None;
			let (_, cx) = app.add_window_view(|window, cx| {
				let session = cx.new(|cx| Session::new(repository, cx));
				let changeset = view.insert(cx.new(|_| Self::new(session)));
				Root::new(changeset.clone(), window, cx)
			});
			let mut cx = cx.clone();
			cx.simulate_resize(size(px(700.), px(700.)));
			let view = view.expect("a view");
			let commit = sandbox.text(folder, &["rev-parse", "HEAD"]);
			Self::drawn(&view, &commit, &mut cx);
			cx.run_until_parked();
			(view, cx)
		}

		/// what stands in the place of the files, where that is not the files
		fn said(view: &Entity<Self>, cx: &VisualTestContext) -> Option<&'static str> {
			view.read_with(cx, |view, _| {
				let content = view.shown.as_ref()?.content.ready()?;
				content.files.is_empty().then(|| view.nothing(content))
			})
		}

		fn read<Value>(view: &Entity<Self>, cx: &VisualTestContext, read: impl FnOnce(&Shown) -> Value) -> Value {
			view.read_with(cx, |view, _| read(view.shown.as_ref().expect("a commit")))
		}

		fn place(selector: String, cx: &mut VisualTestContext) -> Bounds<Pixels> {
			let selector = &*String::leak(selector);
			let place = cx.debug_bounds(selector);
			place.unwrap_or_else(|| panic!("{selector} is not drawn"))
		}

		/// presses the mouse at the first place, moves it over the others and lets go at the last
		fn drag(places: &[Point<Pixels>], cx: &mut VisualTestContext) -> String {
			let (first, others) = places.split_first().expect("a place");
			cx.simulate_mouse_down(*first, MouseButton::Left, Modifiers::none());
			for place in others {
				cx.simulate_mouse_move(*place, MouseButton::Left, Modifiers::none());
			}
			let last = *places.last().expect("a place");
			cx.simulate_mouse_up(last, MouseButton::Left, Modifiers::none());
			Self::selected(cx)
		}

		/// as many clicks at one place as the mouse counts, one after the other
		fn clicks(count: usize, position: Point<Pixels>, cx: &mut VisualTestContext) -> String {
			for click_count in 1..=count {
				cx.simulate_event(MouseDownEvent {
					position,
					button: MouseButton::Left,
					click_count,
					..MouseDownEvent::default()
				});
				cx.simulate_event(MouseUpEvent { position, button: MouseButton::Left, click_count, ..MouseUpEvent::default() });
			}
			Self::selected(cx)
		}

		/// where something is drawn, once git answered
		fn answered(selector: &'static str, cx: &mut VisualTestContext) -> Bounds<Pixels> {
			let began = Instant::now();
			loop {
				cx.run_until_parked();
				if let Some(place) = cx.debug_bounds(selector) {
					return place;
				}
				assert!(began.elapsed() < Duration::from_secs(20), "no {selector}");
				cx.update(|window, _| window.refresh());
				thread::sleep(Duration::from_millis(5));
			}
		}

		fn selected(cx: &mut VisualTestContext) -> String {
			cx.run_until_parked();
			cx.update(TextSelection::selected_text)
		}

		fn scroll(height: f32, cx: &mut VisualTestContext) {
			cx.simulate_event(ScrollEvent {
				position: point(px(350.), px(400.)),
				delta: ScrollDelta::Pixels(point(px(0.), px(height))),
				..ScrollEvent::default()
			});
			cx.run_until_parked();
		}
	}

	#[test]
	fn render_test_picture_of_the_author_is_beside_the_fields_and_never_over_them() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("picture", &[("file", b"1\n")]);
		let mut app = TestAppContext::single();
		let (_, mut cx) = Changeset::in_window(&sandbox, &folder, &mut app);
		for (width, is_beside) in [(700., true), (140., false)] {
			cx.simulate_resize(size(px(width), px(900.)));
			cx.run_until_parked();
			let mut place = |selector: &str| Changeset::place(String::from(selector), &mut cx);
			let picture = place("avatar 64");
			let (author, tree) = (place("field Author"), place("field Tree Hash"));
			assert_eq!(picture.left() >= author.right(), is_beside, "{width}");
			assert_eq!(picture.top() >= tree.bottom(), !is_beside, "{width}");
			assert!(picture.right() <= px(width), "{width}");
		}
	}

	impl Value {
		fn drawn(&self) -> String {
			match self {
				Self::Text(text) => text.to_string(),
				Self::Ids(ids) => {
					let lines = ids.iter().map(|(id, words)| format!("{} {words}", id.shown()));
					lines.map(|line| String::from(line.trim_end())).collect::<Vec<_>>().join("\n")
				}
			}
		}
	}

	impl ChangedFile {
		/// the files of a commit as the list names them, each with the letter of its change
		fn listed(sandbox: &Sandbox, folder: &Path, commit: &str) -> Vec<(Option<Change>, String)> {
			let files =
				smol::block_on(sandbox.open(folder).changes_of(OsStr::new(commit), &[])).expect("the changes are readable");
			let files = files.iter().map(Self::of);
			files.map(|file| (file.change, String::from(file.name.as_ref()))).collect()
		}
	}

	impl ChangesetRow {
		/// the rows as text: a file by its number, a row of a diff by the number of its file and its own
		fn drawn(lengths: &[usize], open: &[usize]) -> Vec<String> {
			let rows = Self::of(lengths, &BTreeSet::from_iter(open.iter().copied()));
			let drawn = rows.iter().map(|row| match row {
				Self::File(file) => format!("file {file}"),
				Self::Line { file, row } => format!("{file}:{row}"),
			});
			drawn.collect()
		}
	}

	#[test]
	fn of_test_only_open_files_show_their_rows_and_every_file_keeps_its_own() {
		// closed at first
		assert_eq!(ChangesetRow::drawn(&[2, 0, 3], &[]), ["file 0", "file 1", "file 2"]);
		assert_eq!(ChangesetRow::drawn(&[2, 0, 3], &[2]), ["file 0", "file 1", "file 2", "2:0", "2:1", "2:2"]);
		// a file without rows, such as an empty new one, opens to nothing
		assert_eq!(ChangesetRow::drawn(&[2, 0, 3], &[0, 1]), ["file 0", "0:0", "0:1", "file 1", "file 2"]);
		assert_eq!(ChangesetRow::drawn(&[1, 1], &[0, 1]), ["file 0", "0:0", "file 1", "1:0"]);
		// a file that is no longer there can't open anything
		assert_eq!(ChangesetRow::drawn(&[1], &[5]), ["file 0"]);
		assert_eq!(ChangesetRow::drawn(&[], &[0]), [""; 0]);
	}

	#[test]
	fn of_test_huge_diff_has_a_row_for_every_line_without_delay() {
		let started = Instant::now();
		let rows = ChangesetRow::of(&[100_000, 5, 100_000], &BTreeSet::from([0, 2]));
		assert_eq!(rows.len(), 200_003);
		assert_eq!(rows[100_001], ChangesetRow::File(1));
		assert_eq!(rows[200_002], ChangesetRow::Line { file: 2, row: 99_999 });
		assert!(started.elapsed().as_secs() < 5, "{:?}", started.elapsed());
	}

	#[test]
	fn of_test_every_kind_of_change_of_a_commit_has_its_letter_and_its_name() {
		let sandbox = Sandbox::new();
		let content = (0..20).map(|line| format!("line {line}\n")).collect::<String>();
		let folder = sandbox.committed(
			"changes",
			&[
				("stays", b"same\n"),
				("gone", b"deleted\n"),
				("old name", content.as_bytes()),
				("mode", b"script\n"),
				("picture", b"\x89PNG\0\0one"),
			],
		);
		// the first commit of a history added every file
		assert_eq!(
			ChangedFile::listed(&sandbox, &folder, "HEAD"),
			[
				(Some(Change::Added), String::from("gone")),
				(Some(Change::Added), String::from("mode")),
				(Some(Change::Added), String::from("old name")),
				(Some(Change::Added), String::from("picture")),
				(Some(Change::Added), String::from("stays")),
			]
		);
		fs::remove_file(folder.join("gone")).expect("removed");
		fs::rename(folder.join("old name"), folder.join("-new\nname")).expect("renamed");
		Sandbox::make_executable(&folder.join("mode"));
		fs::write(folder.join("picture"), b"\x89PNG\0\0two").expect("written");
		fs::write(folder.join("empty"), b"").expect("written");
		sandbox.commit(&folder, "stays", "changed\n");
		assert_eq!(
			ChangedFile::listed(&sandbox, &folder, "HEAD"),
			[
				(Some(Change::Renamed), String::from("old name \u{2192} -new\nname")),
				(Some(Change::Added), String::from("empty")),
				(Some(Change::Deleted), String::from("gone")),
				(Some(Change::Modified), String::from("mode")),
				(Some(Change::Modified), String::from("picture")),
				(Some(Change::Modified), String::from("stays")),
			]
		);
		// a name that is no valid text is still a name
		let blob = sandbox.text(&folder, &["rev-parse", "HEAD:stays"]);
		let line = [format!("100644 {blob}\t").as_bytes(), b"bad\xff name\0"].concat();
		let add = Invocation::git(Effect::Writes, &folder, &["update-index", "-z", "--index-info"]);
		assert!(sandbox.run(add.input(line)).succeeded());
		sandbox.git(&folder, &["commit", "--quiet", "--message=odd"]);
		assert_eq!(
			ChangedFile::listed(&sandbox, &folder, "HEAD"),
			[(Some(Change::Added), String::from("bad\u{FFFD} name"))]
		);
	}

	#[test]
	fn summary_test_counts_files_and_lines_in_words() {
		let parsed = |diff: &str| FileDiff::parse(diff.as_bytes()).expect("a readable diff");
		let one = parsed("diff --git a/f b/f\n--- a/f\n+++ b/f\n@@ -1 +1 @@\n-old\n+new\n");
		assert_eq!(Content::summary(&one), "Showing 1 changed file with 1 addition and 1 deletion");
		let more = parsed(
			"diff --git a/f b/f\n--- a/f\n+++ b/f\n@@ -1,2 +1,4 @@\n one\n+two\n+three\n four\ndiff --git a/b b/b\nindex 12ab..34cd 100644\nBinary files a/b and b/b differ\n",
		);
		assert_eq!(Content::summary(&more), "Showing 2 changed files with 2 additions and 0 deletions");
		// a commit that changed nothing, as git allows
		assert_eq!(Content::summary(&[]), "Showing 0 changed files with 0 additions and 0 deletions");
	}

	#[test]
	fn fields_test_people_dates_and_hashes_of_a_first_commit_a_merge_and_odd_names() {
		let person = |name: &[u8], when: Option<i64>| Person {
			name: OsString::from_vec(name.to_vec()),
			email: OsString::from("a b@example.org"),
			when,
		};
		let mut details = Details {
			hash: "ab".repeat(32),
			tree: "cd".repeat(32),
			parents: Vec::new(),
			author: person(b"caf\xE9 <script>", Some(0)),
			committer: person(b"--committer", None),
			message: Vec::new(),
			revision: None,
		};
		let drawn = |details: &Details| {
			let fields = Content::fields(details, &TimeZone::UTC).into_iter();
			fields.map(|(name, value)| format!("{name}: {}", value.drawn())).collect::<Vec<_>>()
		};
		// no parent in a first commit, and no date where the commit holds none
		assert_eq!(
			drawn(&details),
			[
				"Author: caf\u{FFFD} <script> <a b@example.org>",
				"Author Date: 1 January 1970 at 12:00:00 AM UTC",
				"Committer: --committer <a b@example.org>",
				&format!("Commit Hash: {}", "ab".repeat(32)),
				&format!("Tree Hash: {}", "cd".repeat(32)),
			]
		);
		details.parents = ["1111", "2222"].map(|hash| Parent { hash: String::from(hash), change: None }).to_vec();
		assert_eq!(drawn(&details)[4], "Parent Hash: 1111\n2222");
	}

	#[test]
	fn details_test_change_and_commit_id_both_show() {
		let change = |letter: &str, unique, offset| ChangeId { letters: letter.repeat(32), unique, offset };
		let revision = |change| Revision {
			change,
			immutable: None,
			is_empty: false,
			is_conflicted: false,
			is_hidden: false,
			is_below: false,
		};
		let parent = |change, words: &str| Parent { hash: "cd".repeat(20), change: Some((change, words.into())) };
		let person = |when| Person { name: "Ada".into(), email: "ada@example.org".into(), when };
		let mut details = Details {
			hash: "ab".repeat(20),
			parents: vec![parent(change("l", 9, None), "Above it"), parent(change("m", 1, Some(1)), "")],
			author: person(Some(0)),
			committer: person(Some(1)),
			revision: Some(Box::new(revision(change("k", 2, None)))),
			..Details::default()
		};
		let drawn = |details: &Details| {
			let fields = Content::fields(details, &TimeZone::UTC).into_iter();
			fields.map(|(name, value)| format!("{name}: {}", value.drawn())).collect::<Vec<_>>()
		};
		let expected = [
			format!("Change: {}", "k".repeat(32)),
			format!("Commit: {}", "ab".repeat(20)),
			// never less than what names it, and by its number where there are several
			String::from("Parent: lllllllll Above it\nmmmmmmmm/1 (no description set)"),
			String::from("Author: Ada <ada@example.org>"),
			String::from("Date: 1 January 1970 at 12:00:00 AM UTC"),
		];
		assert_eq!(drawn(&details), expected);
		// the first commit of all, which nobody made
		details =
			Details { hash: "0".repeat(40), revision: Some(Box::new(revision(change("z", 1, None)))), ..Details::default() };
		assert_eq!(drawn(&details), [format!("Change: {}", "z".repeat(32)), format!("Commit: {}", "0".repeat(40))]);
	}

	#[test]
	fn details_test_every_hash_copies_itself_and_the_short_one_copies_the_whole() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("merge", &[("file", b"1\n")]);
		let hash = |name: &'static str| sandbox.text(&folder, &["rev-parse", name]);
		let commit = |message: &'static str| {
			sandbox.git(&folder, &["commit", "--quiet", "--allow-empty", message]);
		};
		sandbox.git(&folder, &["branch", "side"]);
		commit("--message=one");
		sandbox.git(&folder, &["switch", "--quiet", "side"]);
		commit("--message=two");
		sandbox.git(&folder, &["merge", "--quiet", "--no-ff", "--message=m", "@{-1}"]);
		let merge = hash("HEAD");
		let mut cx = TestAppContext::single();
		cx.update(gpui_component::init);
		let repository = sandbox.open(&folder);
		let (view, cx) = cx.add_window_view(|_, cx| {
			let session = cx.new(|cx| Session::new(repository, cx));
			Changeset::new(session)
		});
		Changeset::drawn(&view, &merge, cx);
		cx.run_until_parked();
		for (shown, whole) in [
			(String::from(&merge[..8]), merge.clone()),
			(merge.clone(), merge),
			(hash("HEAD^1"), hash("HEAD^1")),
			(hash("HEAD^2"), hash("HEAD^2")),
			(hash("HEAD^{tree}"), hash("HEAD^{tree}")),
		] {
			let selector = format!("hash {shown}").leak();
			let bounds = cx.debug_bounds(selector).expect("a hash");
			cx.simulate_click(bounds.center(), Modifiers::none());
			let copied = cx.read_from_clipboard().and_then(|item| item.text());
			assert_eq!(copied, Some(whole), "{shown}");
			// the word stands at the hash, which stays where it is
			let word = cx.debug_bounds("copied").expect("the word");
			assert_eq!(word.origin, bounds.bottom_left());
			assert_eq!(cx.debug_bounds(selector), Some(bounds));
			cx.executor().advance_clock(Duration::from_secs(2));
			cx.run_until_parked();
			assert!(cx.debug_bounds("copied").is_none());
		}
		// a pane too narrow for a hash still shows all of it, in more than one line
		let selector = format!("hash {}", hash("HEAD^{tree}")).leak();
		let wide = cx.debug_bounds(selector).expect("a hash");
		cx.simulate_resize(size(px(400.), px(900.)));
		cx.run_until_parked();
		let narrow = cx.debug_bounds(selector).expect("a hash");
		assert!(narrow.right() <= px(400.), "{narrow:?}");
		assert!(narrow.size.height > wide.size.height, "{narrow:?}");
	}

	#[test]
	fn of_test_message_of_a_real_commit_is_shown_whole_with_its_empty_lines() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("message", &[("file", b"1\n")]);
		fs::write(folder.join("file"), "2\n").expect("written");
		sandbox.git(&folder, &["add", "--all"]);
		sandbox.git(
			&folder,
			&["commit", "--quiet", "--message=subject\n\n\tindented body\n\n- a list\n\nSigned-off-by: somebody"],
		);
		let repository = sandbox.open(&folder);
		let details = smol::block_on(repository.details(OsStr::new("HEAD"))).expect("details");
		let files = smol::block_on(repository.changes_of(OsStr::new("HEAD"), &[])).expect("files");
		let content = Content::of(&details, &files, &TimeZone::UTC);
		assert_eq!(
			content.message.as_ref(),
			"subject  \n  \n\tindented body  \n  \n- a list  \n  \nSigned-off-by: somebody  \n"
		);
		assert_eq!(content.summary.as_ref(), "Showing 1 changed file with 1 addition and 1 deletion");
		assert_eq!(content.files.len(), 1);
		assert_eq!(content.files[0].name.as_ref(), "file");
		// the heading of the chunk and the two lines
		assert_eq!(content.files[0].rows.len(), 3);
	}

	#[test]
	fn of_test_file_that_became_a_link_is_one_file_with_the_letter_of_a_changed_type() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("type", &[("file", b"content\n"), ("target", b"1\n")]);
		fs::remove_file(folder.join("file")).expect("removed");
		symlink("target", folder.join("file")).expect("a link");
		sandbox.git(&folder, &["commit", "--quiet", "--all", "--message=link"]);
		// git itself counts one file
		assert_eq!(sandbox.text(&folder, &["show", "--format=", "--name-status", "HEAD"]), "T\tfile");
		assert_eq!(ChangedFile::listed(&sandbox, &folder, "HEAD"), [(Some(Change::TypeChanged), String::from("file"))]);
	}

	#[test]
	fn summary_test_file_too_long_to_show_is_not_counted_as_unchanged() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("long", &[("small", b"1\n")]);
		let long = "x\n".repeat(FileDiff::LINE_LIMIT + 1);
		sandbox.commit(&folder, "long", &long);
		let files =
			smol::block_on(sandbox.open(&folder).changes_of(OsStr::new("HEAD"), &[])).expect("the changes are readable");
		assert_eq!(files.len(), 1);
		// no count is honest, and none at all is wrong for a file with that many new lines
		let summary = Content::summary(&files);
		assert!(!summary.contains(" 0 additions"), "{summary}");
	}

	#[test]
	fn of_test_commit_with_one_huge_file_still_names_every_file_it_changed() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("huge", &[("small", b"1\n")]);
		fs::write(folder.join("small"), "2\n").expect("written");
		let line = format!("{}\n", "x".repeat(1023));
		sandbox.commit(&folder, "huge", &line.repeat(9 * 1024));
		let files = ChangedFile::listed(&sandbox, &folder, "HEAD");
		let names = files.iter().map(|(_, name)| name.as_str());
		assert_eq!(names.collect::<Vec<_>>(), ["huge", "small"]);
	}

	#[test]
	fn of_test_file_that_became_a_link_opens_to_what_git_says_about_both_and_to_the_lines_of_both() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("type", &[("file", b"content\n"), ("target", b"1\n")]);
		fs::remove_file(folder.join("file")).expect("removed");
		symlink("target", folder.join("file")).expect("a link");
		sandbox.git(&folder, &["commit", "--quiet", "--all", "--message=link"]);
		let files =
			smol::block_on(sandbox.open(&folder).changes_of(OsStr::new("HEAD"), &[])).expect("the changes are readable");
		assert_eq!(files.len(), 1);
		let rows = ChangedFile::of(&files[0]).rows;
		let rows = rows.iter();
		let rows = rows.map(|row| match row {
			DiffRow::Hunk { ranges, .. } => String::from(ranges.as_ref()),
			DiffRow::Line { kind, text, .. } => format!("{kind:?} {text}"),
			DiffRow::Note(note) => format!("note: {note}"),
		});
		// the line that names the file a second time is no row
		assert_eq!(
			rows.collect::<Vec<_>>(),
			[
				"note: deleted file mode 100644",
				"note: new file mode 120000",
				"@@ -1,1 +0,0 @@",
				"Removed content",
				"@@ -0,0 +1,1 @@",
				"Added target",
				"note: No newline at end of file",
			]
		);
		assert_eq!(Content::summary(&files), "Showing 1 changed file with 1 addition and 1 deletion");
	}

	#[test]
	fn summary_test_files_are_counted_and_lines_are_not_where_one_file_is_too_large_to_show() {
		let parsed = |diff: &str| FileDiff::parse(diff.as_bytes()).expect("a readable diff");
		let mut files = parsed(
			"diff --git a/f b/f\n--- a/f\n+++ b/f\n@@ -1 +1 @@\n-old\n+new\ndiff --git a/g b/g\n--- a/g\n+++ b/g\n@@ -1 +1 @@\n-old\n+new\n",
		);
		assert_eq!(Content::summary(&files), "Showing 2 changed files with 2 additions and 2 deletions");
		// the lines of the other file alone would be a count of something else
		files[1].body = Body::TooLarge;
		assert_eq!(Content::summary(&files), "Showing 2 changed files");
		assert_eq!(Content::summary(&files[1..]), "Showing 1 changed file");
	}

	#[test]
	fn show_test_another_commit_stops_what_loads_and_every_commit_starts_without_images() {
		let sandbox = Sandbox::new();
		sandbox.set_curl(&Sandbox::beats("\"$(dirname \"$0\")/beat\""));
		let folder = sandbox.repository("images");
		for message in ["--message=![one](https://a.example/one)", "--message=![two](https://a.example/two)"] {
			// nobody whose picture would be fetched too
			let nobody = "--author=a <>";
			sandbox.git(&folder, &["commit", "--quiet", "--allow-empty", nobody, message]);
		}
		let first = sandbox.text(&folder, &["rev-parse", "HEAD~1"]);
		let second = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		let mut cx = TestAppContext::single();
		cx.update(gpui_component::init);
		let repository = sandbox.open(&folder);
		let (view, cx) = cx.add_window_view(|_, cx| {
			let session = cx.new(|cx| Session::new(repository, cx));
			Changeset::new(session)
		});
		assert_eq!(Changeset::drawn(&view, &first, cx), (1, 0, false));
		view.update(cx, |view, cx| {
			let shown = view.shown.as_ref().expect("a commit");
			shown.images.update(cx, |images, cx| images.press(cx));
		});
		// a refresh shows the same commit again, and stops nothing
		assert_eq!(Changeset::drawn(&view, &first, cx), (1, 0, true));
		let heartbeat = sandbox.root().join("beat");
		while !heartbeat.exists() {
			cx.run_until_parked();
			thread::sleep(Duration::from_millis(5));
		}
		assert_eq!(Changeset::drawn(&view, &second, cx), (1, 0, false));
		thread::sleep(Duration::from_millis(200));
		let beats = fs::read(&heartbeat).expect("it ran").len();
		thread::sleep(Duration::from_millis(300));
		assert_eq!(fs::read(&heartbeat).expect("it ran").len(), beats);
		let left = fs::read_dir(sandbox.root().join("downloads")).expect("a folder");
		assert_eq!(left.count(), 0);
		// the press is not remembered when the commit comes back
		assert_eq!(Changeset::drawn(&view, &first, cx), (1, 0, false));
		let entries = sandbox.entries().into_iter();
		let fetches = entries.filter(|entry| entry.command.starts_with("curl "));
		assert_eq!(fetches.count(), 1);
	}

	#[test]
	fn files_test_one_drag_selects_fields_message_names_and_lines_and_copies_plain_text() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("plain", &[("a b.rs", b"fn a() {\n\told();\r\n}\n")]);
		fs::write(folder.join("a b.rs"), "fn a() {\n\tnew(\t);\r\n}\n").expect("written");
		fs::write(folder.join("z"), "last").expect("written");
		sandbox.git(&folder, &["add", "--all"]);
		sandbox.git(&folder, &["commit", "--quiet", "--message=subject\n\nbody"]);
		let mut app = TestAppContext::single();
		let (view, mut cx) = Changeset::in_window(&sandbox, &folder, &mut app);
		view.update(&mut cx, |view, cx| view.toggle_all(cx));
		cx.run_until_parked();
		let fields = Changeset::read(&view, &cx, |shown| {
			let fields = &shown.content.ready().expect("a commit").fields;
			fields.iter().map(|(_, value)| format!("{}\n", value.drawn())).collect::<String>()
		});
		let first = Changeset::place(String::from("field Author"), &mut cx).origin;
		let last = Changeset::place(String::from("line 1:2"), &mut cx).bottom_right();
		// from the empty place left of the first value to the one right of the last line
		let (first, last) = (first + point(px(1.), px(1.)), last - point(px(5.), px(5.)));
		let expected = format!(
			"{fields}subject\nbody\n\na b.rs\n@@ -1,3 +1,3 @@\nfn a() {{\n\told();\n\tnew(\t);\n}}\nz\nnew file mode 100644\n@@ -0,0 +1,1 @@\nlast"
		);
		assert_eq!(Changeset::drag(&[first, last], &mut cx), expected);
		assert_eq!(Changeset::drag(&[last, first], &mut cx), expected);
		// and a click anywhere ends it
		assert_eq!(Changeset::drag(&[last], &mut cx), "");
	}

	#[test]
	fn files_test_long_line_scrolls_sideways_and_what_is_selected_then_is_what_is_seen() {
		let sandbox = Sandbox::new();
		let long = (0..100).map(|number| format!("word{number:03} ")).collect::<String>();
		let folder = sandbox.committed("long", &[("file", format!("short\n{long}\n").as_bytes())]);
		let mut app = TestAppContext::single();
		let (view, mut cx) = Changeset::in_window(&sandbox, &folder, &mut app);
		let swipe = |across: f32, cx: &mut VisualTestContext| {
			cx.simulate_event(ScrollEvent {
				position: point(px(350.), px(400.)),
				delta: ScrollDelta::Pixels(point(px(across), px(0.))),
				..ScrollEvent::default()
			});
			cx.run_until_parked();
		};
		view.update(&mut cx, |view, cx| view.toggle_all(cx));
		cx.run_until_parked();
		let lefts = |cx: &VisualTestContext| {
			Changeset::read(&view, cx, |shown| {
				let rows = shown.drawn.rows.iter();
				rows.map(|row| (row.index, row.words.bounds().left())).collect::<Vec<_>>()
			})
		};
		let before = lefts(&cx);
		swipe(-100_000., &mut cx);
		let after = lefts(&cx);
		// the name of the file and the headings of its lines stay, and both of its lines go to the left together
		let moved = before.iter().zip(&after).map(|((_, before), (_, after))| *before - *after);
		let moved = moved.collect::<Vec<_>>();
		let [.., short, long_line] = moved[..] else {
			panic!("{moved:?}");
		};
		assert!(short > px(100.) && short == long_line, "{moved:?}");
		assert!(moved[..moved.len() - 2].iter().all(|moved| *moved == px(0.)), "{moved:?}");
		// the end of the long line is in sight now
		let line = Changeset::place(String::from("line 0:3"), &mut cx);
		let end = point(line.right() - px(1.), line.center().y);
		let selected = Changeset::drag(&[point(px(400.), line.center().y), end], &mut cx);
		assert!(!selected.is_empty() && long.ends_with(&selected), "{selected}");
		// a closed file leaves nothing to scroll to
		view.update(&mut cx, |view, cx| view.toggle(0, cx));
		cx.run_until_parked();
		view.update(&mut cx, |view, cx| view.toggle(0, cx));
		cx.run_until_parked();
		assert_eq!(lefts(&cx), before);
	}

	#[test]
	fn files_test_selection_goes_on_where_rows_are_not_drawn_in_the_largest_diff() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("large", &[("other", b"1\n")]);
		let lines = (0..FileDiff::LINE_LIMIT).map(|line| format!("line {line}\n"));
		let lines = lines.collect::<String>();
		sandbox.commit(&folder, "large", &lines);
		let mut app = TestAppContext::single();
		let (view, mut cx) = Changeset::in_window(&sandbox, &folder, &mut app);
		view.update(&mut cx, |view, cx| view.toggle(0, cx));
		cx.run_until_parked();
		let drawn = |cx: &VisualTestContext| {
			Changeset::read(&view, cx, |shown| {
				let rows = shown.drawn.rows.iter().map(|row| row.index);
				rows.collect::<Vec<_>>()
			})
		};
		// the second line, because the first two rows say that the file is new and where the lines are
		let from = Changeset::place(String::from("line 0:3"), &mut cx);
		cx.simulate_mouse_down(from.origin, MouseButton::Left, Modifiers::none());
		cx.simulate_mouse_move(from.center(), MouseButton::Left, Modifiers::none());
		let began = Instant::now();
		for _ in 0..100 {
			Changeset::scroll(-20_000., &mut cx);
		}
		assert!(began.elapsed() < Duration::from_secs(10), "{:?}", began.elapsed());
		let rows = drawn(&cx);
		let end = FileDiff::LINE_LIMIT + 2;
		assert_eq!(rows.last(), Some(&end), "the end of the list");
		assert!(rows.len() < 50, "{} rows are drawn", rows.len());
		cx.simulate_mouse_move(point(px(690.), px(695.)), MouseButton::Left, Modifiers::none());
		cx.simulate_mouse_up(point(px(690.), px(695.)), MouseButton::Left, Modifiers::none());
		let expected = lines.strip_prefix("line 0\n").expect("a line").trim_end();
		assert!(Changeset::selected(&mut cx) == expected, "from the second line to the last");
		// it stays what it is wherever the list is
		Changeset::scroll(1_000_000., &mut cx);
		assert!(!drawn(&cx).contains(&end));
		assert!(Changeset::selected(&mut cx) == expected, "out of sight");
	}

	#[test]
	fn files_test_held_at_the_edge_a_drag_scrolls_on_by_itself() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("edge", &[("other", b"1\n")]);
		let lines = (0..200).map(|line| format!("line {line}\n")).collect::<String>();
		sandbox.commit(&folder, "long", &lines);
		let mut app = TestAppContext::single();
		let (view, mut cx) = Changeset::in_window(&sandbox, &folder, &mut app);
		view.update(&mut cx, |view, cx| view.toggle(0, cx));
		cx.run_until_parked();
		let from = Changeset::place(String::from("line 0:2"), &mut cx).origin;
		cx.simulate_mouse_down(from, MouseButton::Left, Modifiers::none());
		cx.simulate_mouse_move(point(px(690.), px(699.)), MouseButton::Left, Modifiers::none());
		for _ in 0..400 {
			cx.executor().advance_clock(Duration::from_millis(16));
			cx.run_until_parked();
		}
		assert_eq!(Changeset::selected(&mut cx), lines.trim_end());
	}

	#[test]
	fn message_test_held_at_the_edge_a_drag_goes_on_to_the_end_of_a_message_that_is_all_there_is() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("edge", &[("file", b"1\n")]);
		let lines = (0..200).map(|line| format!("word{line}\n"));
		let words = format!("subject\n\n{}", lines.collect::<String>());
		fs::write(folder.join(".git/words"), &words).expect("written");
		let empty = ["commit", "--quiet", "--allow-empty", "--file=.git/words"];
		sandbox.git(&folder, &empty);
		let mut app = TestAppContext::single();
		let (view, mut cx) = Changeset::in_window(&sandbox, &folder, &mut app);
		view.update(&mut cx, |view, cx| view.toggle_message(cx));
		cx.run_until_parked();
		let from = Changeset::place(String::from("message"), &mut cx).origin + point(px(1.), px(20.));
		cx.simulate_mouse_down(from, MouseButton::Left, Modifiers::none());
		cx.simulate_mouse_move(point(px(690.), px(699.)), MouseButton::Left, Modifiers::none());
		for _ in 0..400 {
			cx.executor().advance_clock(Duration::from_millis(16));
			cx.run_until_parked();
		}
		let selected = Changeset::selected(&mut cx);
		assert!(selected.contains("word199"), "{selected}");
	}

	#[test]
	fn menu_test_file_leads_to_its_blame_and_its_history_and_a_deleted_one_to_neither() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("menu", &[("deleted", b"1\n")]);
		fs::remove_file(folder.join("deleted")).expect("removed");
		sandbox.commit(&folder, "line\nfeed", "another\n");
		let mut app = TestAppContext::single();
		let (view, mut cx) = Changeset::in_window(&sandbox, &folder, &mut app);
		let wanted = Rc::new(RefCell::new(Vec::new()));
		let heard = Rc::clone(&wanted);
		let session = view.read_with(&cx, |view, _| view.session.clone());
		let _heard = cx.update(|_, cx| {
			cx.subscribe(&session, move |_, wanted: &FileHistoryWanted, _| {
				heard.borrow_mut().push(wanted.0.clone());
			})
		});
		let mut picks = |file: usize, keys: &str| {
			let place = Changeset::place(format!("file {file}"), &mut cx).center();
			cx.simulate_mouse_down(place, MouseButton::Right, Modifiers::none());
			cx.simulate_mouse_up(place, MouseButton::Right, Modifiers::none());
			cx.simulate_keystrokes(keys);
			cx.run_until_parked();
			cx.simulate_keystrokes("escape");
			cx.run_until_parked();
			(cx.update(|_, cx| cx.windows().len()), wanted.take())
		};
		assert_eq!(picks(0, "down enter"), (1, Vec::new()));
		assert_eq!(picks(0, "up enter"), (1, Vec::new()));
		let name = PathBuf::from("line\nfeed");
		assert_eq!(picks(1, "up enter"), (1, vec![name]));
		assert_eq!(picks(1, "down enter"), (2, Vec::new()));
	}

	#[test]
	fn nothing_test_commit_without_files_says_so_in_their_place_and_a_merge_of_its_own() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("empty", &[("file", b"1\n")]);
		let mut app = TestAppContext::single();
		let (view, mut cx) = Changeset::in_window(&sandbox, &folder, &mut app);
		assert_eq!(cx.debug_bounds("nothing"), None);
		sandbox.git(&folder, &["switch", "--quiet", "--create", "side"]);
		for branch in ["side", "main"] {
			sandbox.git(&folder, &["switch", "--quiet", branch]);
			// with the same words both could be one commit, and then there is nothing to merge
			let empty = ["commit", "--quiet", "--allow-empty", "--message", branch];
			sandbox.git(&folder, &empty);
		}
		let empty = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		sandbox.git(&folder, &["merge", "--quiet", "--no-ff", "--no-edit", "side"]);
		let merge = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		for (commit, is_stash, words) in [
			(&empty, false, "This commit changes no files"),
			(&merge, false, "This merge changes no files"),
			(&merge, true, "This stash changes no files"),
		] {
			view.update(&mut cx, |view, _| view.of_stashes = is_stash);
			Changeset::drawn(&view, commit, &mut cx);
			assert_eq!(Changeset::said(&view, &cx), Some(words));
			let place = Changeset::place(String::from("nothing"), &mut cx);
			let above = Changeset::place(String::from("field Tree Hash"), &mut cx);
			assert!(place.top() >= above.bottom(), "{place:?}");
		}
	}

	#[test]
	fn show_tree_test_file_shows_its_content_at_that_commit_which_is_copied_with_its_tabs() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("content", &[("a", b"1\n"), ("b", b"\tone\ntwo\r\nend")]);
		sandbox.commit(&folder, "a", "2\n");
		let mut app = TestAppContext::single();
		let (view, mut cx) = Changeset::in_window(&sandbox, &folder, &mut app);
		fs::write(folder.join("b"), "of the working copy\n").expect("written");
		view.update_in(&mut cx, |view, window, cx| view.show_tree(window, cx));
		// the commit left this file alone
		let file = Changeset::answered("tree 1", &mut cx).center();
		cx.simulate_click(file, Modifiers::none());
		let last = Changeset::answered("text 2", &mut cx);
		let first = Changeset::answered("text 0", &mut cx);
		let from = point(first.left() + px(63.), first.center().y);
		let to = point(last.left() + px(400.), last.center().y);
		assert_eq!(Changeset::drag(&[from, to], &mut cx), "\tone\ntwo\nend");
		assert_eq!(Changeset::clicks(3, from, &mut cx), "\tone");
		// nobody was asked who wrote the lines
		let entries = sandbox.entries();
		assert!(!entries.iter().any(|entry| entry.command.contains("blame")));
		let wanted = Rc::new(RefCell::new(Vec::new()));
		let heard = Rc::clone(&wanted);
		let session = view.read_with(&cx, |view, _| view.session.clone());
		let _heard = cx.update(|_, cx| {
			cx.subscribe(&session, move |_, wanted: &FileHistoryWanted, _| {
				heard.borrow_mut().push(wanted.0.clone());
			})
		});
		for (keys, windows, histories) in [("up enter", 1, vec![PathBuf::from("b")]), ("down enter", 2, Vec::new())] {
			cx.simulate_mouse_down(file, MouseButton::Right, Modifiers::none());
			cx.simulate_mouse_up(file, MouseButton::Right, Modifiers::none());
			cx.simulate_keystrokes(keys);
			cx.run_until_parked();
			assert_eq!(cx.update(|_, cx| cx.windows().len()), windows);
			assert_eq!(wanted.take(), histories);
		}
		// the blame is the one of this file in this commit, though the commit did not change it
		let blame = cx.update(|_, cx| cx.windows()[1]);
		let blame = cx.update(|_, cx| Gooey::view::<BlameWindow>(blame, cx).expect("a blame"));
		let began = Instant::now();
		while !blame.read_with(&cx, |blame, cx| blame.is_blamed(cx)) {
			assert!(began.elapsed() < Duration::from_secs(20), "never blamed");
			cx.run_until_parked();
			thread::sleep(Duration::from_millis(5));
		}
		let commit = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		assert_eq!(blame.read_with(&cx, |blame, cx| blame.shows(cx)), (Some(commit), Some(String::from("b"))));
	}

	#[test]
	fn show_tree_test_held_at_the_edge_a_drag_scrolls_the_content_on_by_itself() {
		let sandbox = Sandbox::new();
		let lines = (0..200).map(|line| format!("line {line}\n"));
		let lines = lines.collect::<String>();
		let folder = sandbox.committed("edge", &[("long", lines.as_bytes())]);
		let mut app = TestAppContext::single();
		let (view, mut cx) = Changeset::in_window(&sandbox, &folder, &mut app);
		view.update_in(&mut cx, |view, window, cx| view.show_tree(window, cx));
		let file = Changeset::answered("tree 0", &mut cx).center();
		cx.simulate_click(file, Modifiers::none());
		let first = Changeset::answered("text 0", &mut cx);
		let from = point(first.left() + px(63.), first.center().y);
		cx.simulate_mouse_down(from, MouseButton::Left, Modifiers::none());
		cx.simulate_mouse_move(point(px(690.), px(699.)), MouseButton::Left, Modifiers::none());
		for _ in 0..400 {
			cx.executor().advance_clock(Duration::from_millis(16));
			cx.run_until_parked();
		}
		assert_eq!(Changeset::selected(&mut cx), lines.trim_end());
	}

	#[test]
	fn render_test_end_of_the_changes_can_be_scrolled_away_from_the_edge() {
		let sandbox = Sandbox::new();
		let lines = "line\n".repeat(500);
		let folder = sandbox.committed("room", &[("file", lines.as_bytes())]);
		let mut app = TestAppContext::single();
		let (view, mut cx) = Changeset::in_window(&sandbox, &folder, &mut app);
		view.update(&mut cx, |view, cx| view.toggle(0, cx));
		cx.run_until_parked();
		for _ in 0..3 {
			Changeset::scroll(-100_000., &mut cx);
		}
		// what went too far has come back by then
		for _ in 0..200 {
			cx.executor().advance_clock(Duration::from_millis(16));
			cx.update(|window, _| window.refresh());
			cx.run_until_parked();
		}
		let last = Changeset::place(String::from("line 0:501"), &mut cx);
		let below = px(700.) - last.bottom();
		assert!(below >= px(Gooey::ROOM) - px(1.) && below <= px(Gooey::ROOM) + px(12.), "{below:?}");
	}

	#[test]
	fn render_test_end_of_the_changes_gives_way_to_a_pull_and_comes_back_to_where_it_was() {
		let sandbox = Sandbox::new();
		let lines = "line\n".repeat(500);
		let folder = sandbox.committed("bounce", &[("file", lines.as_bytes())]);
		let mut app = TestAppContext::single();
		let (view, mut cx) = Changeset::in_window(&sandbox, &folder, &mut app);
		view.update(&mut cx, |view, cx| view.toggle(0, cx));
		cx.run_until_parked();
		let fingers = |phase: TouchPhase, height: f32, cx: &mut VisualTestContext| {
			cx.simulate_event(ScrollEvent {
				position: point(px(350.), px(400.)),
				delta: ScrollDelta::Pixels(point(px(0.), px(height))),
				touch_phase: phase,
				..ScrollEvent::default()
			});
			cx.run_until_parked();
			cx.update(|window, _| window.refresh());
			cx.run_until_parked();
		};
		let rest = |cx: &mut VisualTestContext| {
			for _ in 0..200 {
				cx.executor().advance_clock(Duration::from_millis(16));
				cx.update(|window, _| window.refresh());
				cx.run_until_parked();
			}
		};
		let last = |cx: &mut VisualTestContext| Changeset::place(String::from("line 0:501"), cx).bottom();
		fingers(TouchPhase::Started, 0., &mut cx);
		fingers(TouchPhase::Moved, -100_000., &mut cx);
		fingers(TouchPhase::Ended, 0., &mut cx);
		rest(&mut cx);
		let end = last(&mut cx);
		fingers(TouchPhase::Started, 0., &mut cx);
		for _ in 0..5 {
			fingers(TouchPhase::Moved, -80., &mut cx);
		}
		let pulled = last(&mut cx);
		assert!(pulled < end - px(5.), "{pulled:?} is no pull from {end:?}");
		fingers(TouchPhase::Ended, 0., &mut cx);
		rest(&mut cx);
		assert_eq!(last(&mut cx), end);
	}

	#[test]
	fn color_test_only_an_open_file_in_sight_gets_its_colors_and_the_text_is_there_before_them() {
		let sandbox = Sandbox::new();
		let long = "let a = 1;\n".repeat(100);
		let files = [("a.rs", long.as_bytes()), ("b.rs", long.as_bytes()), ("c.rs", b"let c = 3;\n")];
		let folder = sandbox.committed("colors", &files);
		let mut app = TestAppContext::single();
		let (view, mut cx) = Changeset::in_window(&sandbox, &folder, &mut app);
		view.update(&mut cx, |view, cx| {
			view.toggle(0, cx);
			view.toggle(1, cx);
		});
		let colored = |cx: &VisualTestContext| {
			Changeset::read(&view, cx, |shown| {
				let files = shown.content.ready().map(|content| content.files.iter());
				let files = files.expect("files").map(|file| file.rows.colored_words().len());
				files.collect::<Vec<_>>()
			})
		};
		assert_eq!(colored(&cx), [0, 0, 0]);
		let began = Instant::now();
		// a word and a number in each line
		while colored(&cx) != [200, 0, 0] {
			assert!(began.elapsed() < Duration::from_secs(20), "{:?}", colored(&cx));
			cx.run_until_parked();
			thread::sleep(Duration::from_millis(5));
		}
	}

	#[test]
	fn color_test_files_that_only_went_by_are_let_go_and_one_that_comes_back_gets_its_colors() {
		let sandbox = Sandbox::new();
		let code = "let a = 1;\n".repeat(60);
		let names = (0..40).map(|file| format!("{file:02}.rs"));
		let names = names.collect::<Vec<_>>();
		let files = names.iter().map(|name| (&name[..], code.as_bytes()));
		let folder = sandbox.committed("gone by", &files.collect::<Vec<_>>());
		let mut app = TestAppContext::single();
		let (view, mut cx) = Changeset::in_window(&sandbox, &folder, &mut app);
		view.update(&mut cx, |view, cx| view.toggle_all(cx));
		let mut started = BTreeSet::new();
		// nothing that began in a frame gets the time to end before the next one
		for frame in 0..40 {
			Changeset::read(&view, &cx, |shown| {
				let height = 1200. * frame as f32;
				shown.scroll.set_offset(point(px(0.), px(-height)));
			});
			cx.update(|window, _| window.refresh());
			let unfinished = Changeset::read(&view, &cx, |shown| {
				let coloring = shown.coloring.iter();
				let unfinished = coloring.filter(|(_, coloring)| !coloring.is_ready());
				unfinished.map(|(file, _)| *file).collect::<Vec<_>>()
			});
			// a file is taller than the pane, so no more than two are in sight
			assert!(unfinished.len() <= 2, "{frame}: {unfinished:?}");
			started.extend(unfinished);
		}
		assert!(started.len() > 30, "{started:?}");
		Changeset::read(&view, &cx, |shown| shown.scroll.set_offset(Point::default()));
		let began = Instant::now();
		let colored = |cx: &VisualTestContext| {
			Changeset::read(&view, cx, |shown| {
				let content = shown.content.ready().expect("files");
				content.files[0].rows.colored_words().len()
			})
		};
		while colored(&cx) != 120 {
			assert!(began.elapsed() < Duration::from_secs(20));
			cx.update(|window, _| window.refresh());
			cx.run_until_parked();
			thread::sleep(Duration::from_millis(5));
		}
	}

	impl Changeset {
		/// three files of which the first and the last have a hundred lines and are open, and how far the upper
		/// edge of the pane is below the one of the window
		fn with_long_files(sandbox: &Sandbox, app: &mut TestAppContext) -> (Entity<Self>, VisualTestContext, Pixels) {
			let lines = "line\n".repeat(100);
			let files = [("a", lines.as_bytes()), ("b", &b"1\n"[..]), ("c", lines.as_bytes())];
			let folder = sandbox.committed("stuck", &files);
			let (view, mut cx) = Self::in_window(sandbox, &folder, app);
			view.update(&mut cx, |view, cx| {
				view.toggle(0, cx);
				view.toggle(2, cx);
			});
			cx.run_until_parked();
			let edge = Self::read(&view, &cx, |shown| shown.scroll.bounds().top());
			(view, cx, edge)
		}

		/// has the place of the first name so far above the upper edge of the pane, and says how many points
		/// below that edge each name is drawn then
		fn names_where(view: &Entity<Self>, above: f32, edge: Pixels, cx: &mut VisualTestContext) -> [Option<i32>; 3] {
			let own = Self::read(view, cx, |shown| shown.drawn.place.top() - shown.scroll.offset().y - edge);
			Self::read(view, cx, |shown| {
				shown.scroll.set_offset(point(px(0.), -own - px(above)));
			});
			cx.update(|window, _| window.refresh());
			cx.run_until_parked();
			[0, 1, 2].map(|file| {
				let place = cx.debug_bounds(String::leak(format!("file {file}")))?;
				Some(f32::from(place.top() - edge).round() as i32)
			})
		}
	}

	#[test]
	fn seen_rows_test_name_of_a_file_stays_at_the_edge_until_the_next_name_pushes_it_away() {
		let sandbox = Sandbox::new();
		let mut app = TestAppContext::single();
		let (view, mut cx, edge) = Changeset::with_long_files(&sandbox, &mut app);
		let mut names = |above: f32| Changeset::names_where(&view, above, edge, &mut cx);
		// a name and the two rows that git writes above the hundred lines
		let (name, lines) = (Changeset::FILE_ROW, 102. * DiffRow::HEIGHT);
		assert_eq!(names(0.), [Some(0), None, None]);
		assert_eq!(names(1.), [Some(0), None, None]);
		assert_eq!(names(name + lines / 2.), [Some(0), None, None]);
		// the next name is one point below the edge, so all but one point of this one are gone
		assert_eq!(names(name + lines - 1.), [Some(-27), Some(1), Some(29)]);
		assert_eq!(names(name + lines), [None, Some(0), Some(28)]);
		// a closed file has nothing to stay for
		assert_eq!(names(name + lines + 10.), [None, Some(-10), Some(18)]);
		assert_eq!(names(name + lines + name), [None, None, Some(0)]);
		assert_eq!(names(name + lines + name + 500.), [None, None, Some(0)]);
		// and back up, where everything is in its own place again
		assert_eq!(names(-10.), [Some(10), None, None]);
	}

	#[test]
	fn stuck_test_name_of_the_last_file_leaves_with_its_last_line() {
		let sandbox = Sandbox::new();
		let mut app = TestAppContext::single();
		let (view, cx, _) = Changeset::with_long_files(&sandbox, &mut app);
		let stuck = |end: f32| {
			Changeset::read(&view, &cx, |shown| {
				let pane = Bounds::new(point(px(0.), px(100.)), size(px(700.), px(500.)));
				let top = px(100. + end) - shown.height();
				let place = Bounds::new(point(px(0.), top), size(px(700.), shown.height()));
				let stuck = shown.stuck(shown.row_at(pane.top() - top), place, pane);
				stuck.map(|stuck| (stuck.row, stuck.top))
			})
		};
		// the third name is the row behind the first one, its 102 rows and the second name
		assert_eq!(stuck(500.), Some((104, px(0.))));
		assert_eq!(stuck(28.), Some((104, px(0.))));
		assert_eq!(stuck(5.), Some((104, px(-23.))));
	}

	#[test]
	fn toggle_test_file_closed_by_its_name_at_the_edge_leaves_the_name_there_with_the_next_one_below() {
		let sandbox = Sandbox::new();
		let mut app = TestAppContext::single();
		let (view, mut cx, edge) = Changeset::with_long_files(&sandbox, &mut app);
		// 22 of the 102 rows of the first file are left below its name
		let deep = Changeset::FILE_ROW + 80. * DiffRow::HEIGHT;
		assert_eq!(Changeset::names_where(&view, deep, edge, &mut cx), [Some(0), Some(396), Some(424)]);
		let name = Changeset::place(String::from("file 0"), &mut cx).center();
		// the menu is the one of the file, and the click that follows reaches nothing but the name
		cx.simulate_mouse_down(name, MouseButton::Right, Modifiers::none());
		cx.simulate_mouse_up(name, MouseButton::Right, Modifiers::none());
		cx.simulate_keystrokes("down enter");
		cx.run_until_parked();
		assert_eq!(cx.update(|_, cx| cx.windows().len()), 2, "a blame");
		cx.simulate_click(name, Modifiers::none());
		assert_eq!(Changeset::selected(&mut cx), "");
		let open = Changeset::read(&view, &cx, |shown| shown.open.clone());
		assert_eq!(open, BTreeSet::from([2]));
		let below_the_edge = |selectors: [&str; 2], cx: &mut VisualTestContext| {
			selectors.map(|selector| Changeset::place(String::from(selector), cx).top() - edge)
		};
		let (here, below) = (px(0.), px(Changeset::FILE_ROW));
		assert_eq!(below_the_edge(["file 0", "file 1"], &mut cx), [here, below]);
		// opened again it stays where it is, with its lines below it
		cx.simulate_click(name, Modifiers::none());
		cx.run_until_parked();
		assert_eq!(below_the_edge(["file 0", "line 0:0"], &mut cx), [here, below]);
	}

	#[test]
	fn files_test_line_that_is_too_long_to_be_drawn_whole_is_copied_whole() {
		let sandbox = Sandbox::new();
		let long = "abc ".repeat(20_000) + "end";
		let folder = sandbox.committed("long", &[("file", format!("{long}\nnext\n").as_bytes())]);
		let mut app = TestAppContext::single();
		let (view, mut cx) = Changeset::in_window(&sandbox, &folder, &mut app);
		view.update(&mut cx, |view, cx| view.toggle(0, cx));
		cx.run_until_parked();
		let drawn = Changeset::read(&view, &cx, |shown| shown.drawn.rows[3].words.text().len());
		assert!(drawn < long.len(), "{drawn}");
		let line = Changeset::place(String::from("line 0:2"), &mut cx).center();
		let next = Changeset::place(String::from("line 0:3"), &mut cx).bottom_right();
		assert_eq!(Changeset::clicks(3, line, &mut cx), long);
		let first = Changeset::place(String::from("line 0:2"), &mut cx).origin + point(px(1.), px(1.));
		let last = next - point(px(5.), px(5.));
		assert_eq!(Changeset::drag(&[first, last], &mut cx), format!("{long}\nnext"));
	}

	#[test]
	fn files_test_signs_of_the_blanks_lie_over_them_and_are_never_copied() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("signs", &[("file", b"    a = b\n")]);
		sandbox.commit(&folder, "file", "\ta =  b\n");
		let mut app = TestAppContext::single();
		let (view, mut cx) = Changeset::in_window(&sandbox, &folder, &mut app);
		view.update(&mut cx, |view, cx| view.toggle(0, cx));
		cx.run_until_parked();
		let place = |row: usize, letter: usize, cx: &VisualTestContext| {
			Changeset::read(&view, cx, |shown| {
				let words = shown.drawn.rows[row].words.clone();
				words.position_for_index(letter).expect("a letter")
			})
		};
		let signs =
			[("\u{b7}\u{b7}\u{b7}\u{b7}", 2, 0..4), ("\u{b7}", 2, 7..8), ("\u{2192}   ", 3, 0..4), ("\u{b7}\u{b7}", 3, 7..9)];
		for (sign, row, covered) in signs {
			let sign = Changeset::place(format!("signs {sign}"), &mut cx);
			let [first, end] = [covered.start, covered.end].map(|letter| place(row, letter, &cx));
			assert_eq!(sign.top(), first.y, "{row}");
			// an element begins and ends at whole points, or halves of them
			for (edge, place) in [(sign.left(), first.x), (sign.right(), end.x)] {
				assert!((edge - place).abs() <= px(1.), "{row}: {edge} {place}");
			}
		}
		let words = Changeset::read(&view, &cx, |shown| [2, 3].map(|row| shown.drawn.rows[row].words.text()));
		assert_eq!(words, ["    a = b", "    a =  b"]);
		let from = place(2, 0, &cx) + point(px(1.), px(5.));
		let to = place(3, 10, &cx) + point(px(20.), px(5.));
		assert_eq!(Changeset::drag(&[from, to], &mut cx), "    a = b\n\ta =  b");
	}

	#[test]
	fn files_test_two_clicks_select_a_word_and_three_the_line_with_its_tabs() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("words", &[("some file.rs", b"\tlet caf\xc3\xa9_1 = a.b;\n")]);
		let mut app = TestAppContext::single();
		let (view, mut cx) = Changeset::in_window(&sandbox, &folder, &mut app);
		view.update(&mut cx, |view, cx| view.toggle(0, cx));
		cx.run_until_parked();
		let (left, height) = Changeset::read(&view, &cx, |shown| {
			let words = shown.drawn.rows[3].words.clone();
			// the ninth of the letters as they are drawn, which is the first of the name
			let place = words.position_for_index(8).expect("a letter");
			(place.x + px(1.), place.y + px(1.))
		});
		let word = point(left, height);
		assert_eq!(Changeset::clicks(2, word, &mut cx), "caf\u{e9}_1");
		assert_eq!(Changeset::clicks(3, word, &mut cx), "\tlet caf\u{e9}_1 = a.b;");
		// the name of a file is as it was after the second click
		let name = Changeset::read(&view, &cx, |shown| shown.drawn.rows[0].words.bounds().origin);
		assert_eq!(Changeset::clicks(2, name + point(px(1.), px(1.)), &mut cx), "some");
		assert_eq!(Changeset::read(&view, &cx, |shown| shown.open.len()), 1);
	}

	#[test]
	fn row_test_a_click_opens_a_file_or_copies_a_hash_and_a_drag_over_them_only_selects() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("click", &[("file", b"1\n")]);
		let commit = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		let mut app = TestAppContext::single();
		let (view, mut cx) = Changeset::in_window(&sandbox, &folder, &mut app);
		let open = |cx: &VisualTestContext| Changeset::read(&view, cx, |shown| shown.open.len());
		let words = Changeset::read(&view, &cx, |shown| shown.drawn.rows[0].words.bounds());
		let (start, end) = (words.origin + point(px(0.), px(5.)), words.bottom_right());
		assert_eq!(Changeset::drag(&[start, end - point(px(0.), px(5.))], &mut cx), "file");
		assert_eq!(open(&cx), 0);
		// a hand is not quite still in a click
		Changeset::drag(&[start, start + point(px(1.), px(1.))], &mut cx);
		assert_eq!(open(&cx), 1);
		let hash = Changeset::place(format!("hash {commit}"), &mut cx);
		let (start, end) = (hash.origin + point(px(0.), px(5.)), hash.bottom_right());
		let dragged = Changeset::drag(&[start, end - point(px(0.), px(5.))], &mut cx);
		assert_eq!(dragged, commit);
		assert!(cx.read_from_clipboard().is_none());
		Changeset::drag(&[start], &mut cx);
		let copied = cx.read_from_clipboard().and_then(|item| item.text());
		assert_eq!(copied, Some(commit));
	}

	#[test]
	fn lay_out_test_a_selection_keeps_its_letters_when_files_above_it_open_and_close() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("letters", &[("0", b"1\n")]);
		fs::write(folder.join("a"), "\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\n").expect("written");
		sandbox.commit(&folder, "b", "x\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\n");
		let mut app = TestAppContext::single();
		let (view, mut cx) = Changeset::in_window(&sandbox, &folder, &mut app);
		view.update(&mut cx, |view, cx| view.toggle(1, cx));
		cx.run_until_parked();
		let (from, to) = Changeset::read(&view, &cx, |shown| {
			let words = &shown.drawn.rows.last().expect("a line").words;
			let place = |byte| words.position_for_index(byte).expect("a letter");
			(place(3) + point(px(0.), px(5.)), place(7) + point(px(0.), px(5.)))
		});
		assert_eq!(Changeset::drag(&[from, to], &mut cx), "\u{e9}\u{e9}");
		// open all, close all, and open the two one after the other
		for (toggle, expected) in
			[(None, "\u{e9}\u{e9}"), (None, ""), (Some(0), ""), (Some(1), "\u{e9}\u{e9}"), (Some(0), "\u{e9}\u{e9}")]
		{
			view.update(&mut cx, |view, cx| match toggle {
				Some(file) => view.toggle(file, cx),
				None => view.toggle_all(cx),
			});
			assert_eq!(Changeset::selected(&mut cx), expected, "{toggle:?}");
		}
	}

	#[test]
	fn show_test_stash_has_the_files_that_git_did_not_track_too_and_a_merge_of_three_has_not() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("stash", &[("file", b"1\n")]);
		fs::write(folder.join("file"), "2\n").expect("written");
		fs::write(folder.join("new"), "untracked\n").expect("written");
		sandbox.git(&folder, &["stash", "push", "--quiet", "--include-untracked"]);
		let stash = sandbox.text(&folder, &["rev-parse", "stash@{0}"]);
		let mut cx = TestAppContext::single();
		cx.update(gpui_component::init);
		for (of_stashes, files, summary) in [
			(true, &["file", "new"][..], "Showing 2 changed files with 2 additions and 1 deletion"),
			(false, &["file"], "Showing 1 changed file with 1 addition and 1 deletion"),
		] {
			let repository = sandbox.open(&folder);
			let (view, cx) = cx.add_window_view(|_, cx| {
				let session = cx.new(|cx| Session::new(repository, cx));
				match of_stashes {
					true => Changeset::of_stashes(session),
					false => Changeset::new(session),
				}
			});
			Changeset::drawn(&view, &stash, cx);
			view.read_with(cx, |view, _| {
				let shown = view.shown.as_ref().expect("a stash");
				let content = shown.content.ready().expect("read");
				let names = content.files.iter().map(|file| file.name.as_ref());
				assert_eq!(names.collect::<Vec<_>>(), files);
				assert_eq!(content.summary.as_ref(), summary);
			});
		}
	}

	#[test]
	fn menu_test_file_of_a_stash_that_git_did_not_track_is_blamed_where_the_stash_keeps_it() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("stashed", &[("file", b"1\n")]);
		fs::write(folder.join("file"), "2\n").expect("written");
		fs::write(folder.join("new"), "untracked\n").expect("written");
		let save = ["stash", "push", "--quiet", "--include-untracked"];
		sandbox.git(&folder, &save);
		let stash = sandbox.text(&folder, &["rev-parse", "stash@{0}"]);
		let mut app = TestAppContext::single();
		let (view, mut cx) = Changeset::in_window(&sandbox, &folder, &mut app);
		view.update(&mut cx, |view, _| view.of_stashes = true);
		Changeset::drawn(&view, &stash, &mut cx);
		for file in 0..2 {
			let place = Changeset::place(format!("file {file}"), &mut cx).center();
			cx.simulate_mouse_down(place, MouseButton::Right, Modifiers::none());
			cx.simulate_mouse_up(place, MouseButton::Right, Modifiers::none());
			cx.simulate_keystrokes("down enter");
			cx.run_until_parked();
			let blame = cx.update(|_, cx| cx.windows()[file + 1]);
			let began = Instant::now();
			while !cx.update(|_, cx| {
				let blame = Gooey::view::<BlameWindow>(blame, cx).expect("a blame");
				blame.read(cx).is_blamed(cx)
			}) {
				assert!(began.elapsed() < Duration::from_secs(20), "never blamed");
				cx.run_until_parked();
				thread::sleep(Duration::from_millis(5));
			}
		}
	}

	#[test]
	fn selects_text_test_shift_extends_the_selection_and_neither_opens_a_file_nor_copies_a_hash() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("shift", &[("0", b"1\n")]);
		fs::write(folder.join("a"), "\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\n").expect("written");
		sandbox.commit(&folder, "b", "x\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\n");
		let commit = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		let mut app = TestAppContext::single();
		let (view, mut cx) = Changeset::in_window(&sandbox, &folder, &mut app);
		view.update(&mut cx, |view, cx| view.toggle(1, cx));
		cx.run_until_parked();
		let (name, letter) = Changeset::read(&view, &cx, |shown| {
			let rows = &shown.drawn.rows;
			let words = &rows.last().expect("a line").words;
			let letter = words.position_for_index(3).expect("a letter");
			(rows[0].words.bounds().origin, letter)
		});
		let inside = point(px(0.), px(5.));
		let hash = Changeset::place(format!("hash {commit}"), &mut cx).origin;
		let diff = "a\nb\nnew file mode 100644\n@@ -0,0 +1,1 @@\nx\u{e9}";
		// the key can come up before the button does
		for released in [Modifiers::shift(), Modifiers::none()] {
			Changeset::drag(&[letter + inside], &mut cx);
			cx.simulate_mouse_down(name + inside, MouseButton::Left, Modifiers::shift());
			cx.simulate_mouse_up(name + inside, MouseButton::Left, released);
			assert_eq!(Changeset::selected(&mut cx), diff);
			assert_eq!(Changeset::read(&view, &cx, |shown| shown.open.clone()), BTreeSet::from([1]));
			cx.simulate_mouse_down(hash + inside, MouseButton::Left, Modifiers::shift());
			cx.simulate_mouse_up(hash + inside, MouseButton::Left, released);
			let selected = Changeset::selected(&mut cx);
			assert!(selected.starts_with(&commit), "{selected}");
			assert!(selected.ends_with(diff), "{selected}");
			assert!(cx.read_from_clipboard().is_none());
		}
	}

	#[test]
	fn message_test_as_tall_as_it_is_until_it_is_too_long_and_then_a_button_shows_all_of_it() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("tall");
		let long = (0..80).map(|line| format!("line {line}\n")).collect::<String>();
		for message in ["--message=short", format!("--message={long}").leak()] {
			sandbox.git(&folder, &["commit", "--quiet", "--allow-empty", message]);
		}
		let mut app = TestAppContext::single();
		let (view, mut cx) = Changeset::in_window(&sandbox, &folder, &mut app);
		let height = |cx: &mut VisualTestContext| f32::from(Changeset::place(String::from("message"), cx).size.height);
		// the heading takes 32 points of the window
		let part = (700. - 32.) * Changeset::MESSAGE_PART;
		assert!((height(&mut cx) - part).abs() <= 1., "{}", height(&mut cx));
		// the button is at the end of the message, which can be below what is seen
		let press = |cx: &mut VisualTestContext| {
			Changeset::scroll(-10_000., cx);
			let message = Changeset::place(String::from("message"), cx);
			cx.simulate_click(message.bottom_left() + point(px(20.), px(16.)), Modifiers::none());
			cx.run_until_parked();
		};
		press(&mut cx);
		assert!(height(&mut cx) > 80. * 15., "{}", height(&mut cx));
		press(&mut cx);
		assert!((height(&mut cx) - part).abs() <= 1., "{}", height(&mut cx));
		assert_eq!(Changeset::read(&view, &cx, |shown| shown.scroll.offset().y), px(0.));
		press(&mut cx);
		Changeset::scroll(-300., &mut cx);
		// another commit starts at the top, and one line takes the room of one line
		let short = sandbox.text(&folder, &["rev-parse", "HEAD^"]);
		Changeset::drawn(&view, &short, &mut cx);
		cx.run_until_parked();
		assert_eq!(Changeset::read(&view, &cx, |shown| shown.scroll.offset().y), px(0.));
		assert!(height(&mut cx) < 60., "{}", height(&mut cx));
		assert!(!Changeset::read(&view, &cx, |shown| shown.is_long));
		// and the long one is cut again when it comes back
		let long = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		Changeset::drawn(&view, &long, &mut cx);
		cx.run_until_parked();
		assert!((height(&mut cx) - part).abs() <= 1., "{}", height(&mut cx));
	}

	#[test]
	fn opening_test_a_drag_over_the_edge_of_a_cut_message_shows_what_it_selects() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("cut");
		let long = (0..80).map(|line| format!("line {line}\n")).collect::<String>();
		let message = format!("--message={long}").leak();
		sandbox.git(&folder, &["commit", "--quiet", "--allow-empty", message]);
		let mut app = TestAppContext::single();
		let (view, mut cx) = Changeset::in_window(&sandbox, &folder, &mut app);
		let shows_all = |cx: &VisualTestContext| Changeset::read(&view, cx, |shown| shown.shows_all);
		let message = Changeset::place(String::from("message"), &mut cx);
		let inside = message.origin + point(px(1.), px(20.));
		let below = message.bottom_left() + point(px(200.), px(1.));
		// one that begins above it passes the edge and leaves it cut
		let field = Changeset::place(String::from("field Author"), &mut cx).origin;
		Changeset::drag(&[field + point(px(1.), px(1.)), below, below], &mut cx);
		assert!(!shows_all(&cx));
		Changeset::drag(&[inside, message.center()], &mut cx);
		assert!(!shows_all(&cx));
		let selected = Changeset::drag(&[inside, below, below], &mut cx);
		assert!(shows_all(&cx));
		assert!(selected.starts_with("line 0\nline 1\n"), "{selected}");
	}

	impl Changeset {
		/// waits until every file in sight was read, and says which images are held in memory
		fn images(view: &Entity<Self>, cx: &mut VisualTestContext) -> Vec<usize> {
			let began = Instant::now();
			loop {
				cx.run_until_parked();
				let held = Self::read(view, cx, |shown| {
					let seen = shown.drawn.rows.iter();
					let mut seen = seen.filter_map(|row| shown.image_in(row.index));
					let is_read = seen.all(|(file, _)| shown.seen_images.contains_key(&file));
					let held = shown.seen_images.iter().filter(|(_, image)| image.is_some());
					(is_read && shown.reading_image.is_none()).then(|| held.map(|(file, _)| *file).collect())
				});
				if let Some(held) = held {
					return held;
				}
				assert!(began.elapsed() < Duration::from_secs(20), "no image was read");
				thread::sleep(Duration::from_millis(5));
			}
		}
	}

	#[test]
	fn read_images_test_of_many_only_those_in_sight_are_read_and_the_others_let_go() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("images", &[("start", b"1\n")]);
		for number in 10..50 {
			let png = ImageHeading::made(&sandbox, "png", "100", &number.to_string());
			fs::write(folder.join(format!("{number}.png")), png).expect("written");
		}
		sandbox.git(&folder, &["add", "--all"]);
		sandbox.git(&folder, &["commit", "--quiet", "--message=images"]);
		let mut app = TestAppContext::single();
		let (view, mut cx) = Changeset::in_window(&sandbox, &folder, &mut app);
		let unpacked = || {
			let entries = sandbox.entries().into_iter();
			let unpacked = entries.filter(|entry| entry.command.contains(" unpack-file "));
			unpacked.count()
		};
		assert!(Changeset::images(&view, &mut cx).is_empty());
		// nothing is read for a file that is closed
		assert_eq!(unpacked(), 0);
		view.update(&mut cx, |view, cx| view.toggle_all(cx));
		let first = Changeset::images(&view, &mut cx);
		assert_eq!(first[0], 0);
		assert!(first.len() < 7, "{first:?}");
		assert_eq!(unpacked(), first.len());
		Changeset::scroll(-3000., &mut cx);
		let later = Changeset::images(&view, &mut cx);
		assert!(!later.is_empty() && later.len() < 7, "{later:?}");
		assert!(later[0] > first.len(), "{later:?}");
		assert!(unpacked() < 20, "{}", unpacked());
	}

	#[test]
	fn show_tree_test_images_are_let_go_while_the_tree_hides_them_and_come_back_with_the_changes() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("images", &[("start", b"1\n")]);
		let png = ImageHeading::made(&sandbox, "png", "100", "50");
		fs::write(folder.join("a.png"), png).expect("written");
		sandbox.git(&folder, &["add", "--all"]);
		sandbox.git(&folder, &["commit", "--quiet", "--message=image"]);
		let mut app = TestAppContext::single();
		let (view, mut cx) = Changeset::in_window(&sandbox, &folder, &mut app);
		view.update(&mut cx, |view, cx| view.toggle_all(cx));
		assert_eq!(Changeset::images(&view, &mut cx), [0]);
		view.update_in(&mut cx, |view, window, cx| view.show_tree(window, cx));
		cx.run_until_parked();
		let held = Changeset::read(&view, &cx, |shown| shown.seen_images.len());
		assert_eq!(held, 0);
		view.update(&mut cx, |view, cx| view.show_changes(cx));
		assert_eq!(Changeset::images(&view, &mut cx), [0]);
	}

	#[test]
	fn image_row_test_row_is_as_tall_as_what_shows_in_it_and_the_next_one_begins_below() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("images", &[("0.bin", b"\0old"), ("9", b"1\n")]);
		let png = ImageHeading::made(&sandbox, "png", "100", "50");
		let svg = "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"30\" height=\"60\"/>\n";
		for (name, content) in [("0.bin", &b"\0new"[..]), ("1", &png), ("2.svg", svg.as_bytes()), ("9", b"2\n")] {
			fs::write(folder.join(name), content).expect("written");
		}
		sandbox.git(&folder, &["add", "--all"]);
		sandbox.git(&folder, &["commit", "--quiet", "--message=images"]);
		let mut app = TestAppContext::single();
		let (view, mut cx) = Changeset::in_window(&sandbox, &folder, &mut app);
		cx.simulate_resize(size(px(700.), px(1400.)));
		view.update(&mut cx, |view, cx| view.toggle_all(cx));
		assert_eq!(Changeset::images(&view, &mut cx), [1, 2]);
		cx.run_until_parked();
		let rows = Changeset::read(&view, &cx, |shown| {
			let rows = shown.tops.windows(2).enumerate();
			let rows = rows.map(|(row, tops)| {
				let height = f32::from(tops[1] - tops[0]).round();
				(shown.words(row).to_owned(), height)
			});
			rows.collect::<Vec<_>>()
		});
		let height = |words: &str| {
			let found = rows.iter().filter(|(row, _)| row == words);
			found.map(|(_, height)| *height).collect::<Vec<_>>()
		};
		// a file that is no image keeps its row, and one without the name of an image is known by what it holds
		let binary = height("Binary file");
		assert_eq!(binary.len(), 2, "{rows:?}");
		assert_eq!(binary[0], DiffRow::HEIGHT);
		assert!((140. ..180.).contains(&binary[1]), "{rows:?}");
		// 40 pixels lower, as the image in it is
		assert_eq!(height(""), [binary[1] - 40.]);
		let svg = format!("line {}:{}", 2, 1);
		let below = Changeset::place(svg, &mut cx);
		let image = cx.debug_bounds("image New").expect("an image");
		assert!(image.bottom() < below.top(), "{image:?} {below:?}");
		// what is copied names the image by the words that git has for it
		let first = Changeset::place(String::from("file 1"), &mut cx).center();
		let selected = Changeset::drag(&[first, below.bottom_right()], &mut cx);
		assert!(selected.contains("Binary file\nnew file mode 100644\n2.svg\n"), "{selected}");
	}

	#[test]
	fn toggle_difference_test_picture_takes_its_pixels_from_the_room_and_the_next_row_stays_below_it() {
		let sandbox = Sandbox::new();
		let png = |width: &str| ImageHeading::made(&sandbox, "png", "100", width);
		let folder = sandbox.committed("images", &[("a.png", &png("50")), ("z", b"1\n")]);
		fs::write(folder.join("a.png"), png("80")).expect("written");
		fs::write(folder.join("z"), "2\n").expect("written");
		sandbox.git(&folder, &["commit", "--quiet", "--all", "--message=images"]);
		let mut app = TestAppContext::single();
		let (view, mut cx) = Changeset::in_window(&sandbox, &folder, &mut app);
		view.update(&mut cx, |view, cx| view.toggle_all(cx));
		assert_eq!(Changeset::images(&view, &mut cx), [0]);
		cx.run_until_parked();
		let free = Changeset::read(&view, &cx, Shown::room);
		let press = |cx: &mut VisualTestContext| {
			let button = Changeset::place(String::from("difference"), cx);
			cx.simulate_click(button.center(), Modifiers::none());
			cx.run_until_parked();
			let drawn = ["image Old", "image New", "image Difference"];
			let drawn = drawn.map(|name| cx.debug_bounds(name).is_some());
			(drawn, Changeset::read(&view, cx, Shown::room))
		};
		assert_eq!(press(&mut cx), ([false, false, true], free - 8000));
		let picture = Changeset::place(String::from("image Difference"), &mut cx);
		let below = Changeset::place(String::from("file 1"), &mut cx);
		assert!(picture.bottom() < below.top(), "{picture:?} {below:?}");
		assert_eq!(press(&mut cx), ([true, true, false], free));
		assert_eq!(press(&mut cx), ([false, false, true], free - 8000));
		// the picture goes with the image when the tree hides it
		view.update_in(&mut cx, |view, window, cx| view.show_tree(window, cx));
		view.update(&mut cx, |view, cx| view.show_changes(cx));
		assert_eq!(Changeset::images(&view, &mut cx), [0]);
		cx.run_until_parked();
		assert!(cx.debug_bounds("image Old").is_some());
		assert_eq!(Changeset::read(&view, &cx, Shown::room), free);
	}

	#[test]
	fn toggle_difference_test_file_that_is_closed_lets_go_of_the_picture_and_opened_again_shows_both_versions() {
		let sandbox = Sandbox::new();
		let png = |width: &str| ImageHeading::made(&sandbox, "png", "100", width);
		let folder = sandbox.committed("images", &[("a.png", &png("50")), ("z", b"1\n")]);
		fs::write(folder.join("a.png"), png("80")).expect("written");
		fs::write(folder.join("z"), "2\n").expect("written");
		sandbox.git(&folder, &["commit", "--quiet", "--all", "--message=images"]);
		let mut app = TestAppContext::single();
		let (view, mut cx) = Changeset::in_window(&sandbox, &folder, &mut app);
		let click = |selector: &str, cx: &mut VisualTestContext| {
			let place = Changeset::place(String::from(selector), cx);
			cx.simulate_click(place.center(), Modifiers::none());
			Changeset::images(&view, cx)
		};
		let shows = |cx: &mut VisualTestContext| {
			cx.run_until_parked();
			let drawn = ["image Old", "image New", "image Difference", "difference"];
			let drawn = drawn.map(|name| cx.debug_bounds(name).is_some());
			(drawn, Changeset::read(&view, cx, Shown::room))
		};
		assert_eq!(click("file 0", &mut cx), [0]);
		let (both, free) = shows(&mut cx);
		assert_eq!(both, [true, true, false, true]);
		assert_eq!(click("difference", &mut cx), [0]);
		let one = ([false, false, true, true], free - 8000);
		assert_eq!(shows(&mut cx), one);
		// closed by its name, nothing of the image is held, and the next name is right below this one
		assert!(click("file 0", &mut cx).is_empty());
		assert_eq!(shows(&mut cx), ([false; 4], ImageChange::MOST_PIXELS));
		let name = Changeset::place(String::from("file 0"), &mut cx);
		let next = Changeset::place(String::from("file 1"), &mut cx);
		assert_eq!(next.top(), name.bottom());
		// the image is read anew, so the button is off and the next press asks for the picture again
		assert_eq!(click("file 0", &mut cx), [0]);
		assert_eq!(shows(&mut cx), (both, free));
		assert_eq!(click("difference", &mut cx), [0]);
		assert_eq!(shows(&mut cx), one);
		let picture = Changeset::place(String::from("image Difference"), &mut cx);
		let next = Changeset::place(String::from("file 1"), &mut cx);
		assert!(picture.bottom() < next.top(), "{picture:?} {next:?}");
	}

	#[test]
	fn toggle_difference_test_button_is_pressed_below_the_name_that_stays_at_the_edge() {
		let sandbox = Sandbox::new();
		let png = |width: &str| ImageHeading::made(&sandbox, "png", "100", width);
		let folder = sandbox.committed("images", &[("a.png", &png("50")), ("z", b"1\n")]);
		fs::write(folder.join("a.png"), png("80")).expect("written");
		// enough lines below the image for the pane to scroll
		fs::write(folder.join("z"), "line\n".repeat(100)).expect("written");
		sandbox.git(&folder, &["commit", "--quiet", "--all", "--message=images"]);
		let mut app = TestAppContext::single();
		let (view, mut cx) = Changeset::in_window(&sandbox, &folder, &mut app);
		view.update(&mut cx, |view, cx| view.toggle_all(cx));
		assert_eq!(Changeset::images(&view, &mut cx), [0]);
		cx.run_until_parked();
		let edge = Changeset::read(&view, &cx, |shown| shown.scroll.bounds().top());
		let free = Changeset::read(&view, &cx, Shown::room);
		// ten points of the image are behind its name, and the button is not
		let names = Changeset::names_where(&view, 10., edge, &mut cx);
		assert_eq!(names[0], Some(0));
		let press = |cx: &mut VisualTestContext| {
			let button = Changeset::place(String::from("difference"), cx);
			assert!(button.top() >= edge + px(Changeset::FILE_ROW), "{button:?}");
			cx.simulate_click(button.center(), Modifiers::none());
			cx.run_until_parked();
			let drawn = ["image Old", "image New", "image Difference"];
			let drawn = drawn.map(|name| cx.debug_bounds(name).is_some());
			let open = Changeset::read(&view, cx, |shown| shown.open.len());
			(drawn, Changeset::read(&view, cx, Shown::room), open)
		};
		assert_eq!(press(&mut cx), ([false, false, true], free - 8000, 2));
		assert_eq!(press(&mut cx), ([true, true, false], free, 2));
		// the name did not move with either press
		let name = Changeset::place(String::from("file 0"), &mut cx);
		assert_eq!(name.top(), edge);
	}

	#[test]
	fn read_images_test_image_alone_in_sight_shows_though_one_before_it_left_no_room() {
		let sandbox = Sandbox::new();
		// 67 million pixels, of which two are more than all that are held at once
		let side = 8200u16.to_le_bytes();
		let gif = |last: &[u8]| {
			let colors = b"\x80\0\0\0\0\0\xff\xff\xff";
			let frame = b",\0\0\0\0\x01\0\x01\0\0\x02\x02\x44\x01\0";
			[&b"GIF89a"[..], &side, &side, colors, frame, last].concat()
		};
		let folder = sandbox.committed("images", &[("start", b"1\n")]);
		fs::write(folder.join("1.gif"), gif(b";")).expect("written");
		fs::write(folder.join("2.gif"), gif(b"!\xfe\x01a\0;")).expect("written");
		fs::write(folder.join("3"), "1\n".repeat(100)).expect("written");
		sandbox.git(&folder, &["add", "--all"]);
		sandbox.git(&folder, &["commit", "--quiet", "--message=images"]);
		let mut app = TestAppContext::single();
		let (view, mut cx) = Changeset::in_window(&sandbox, &folder, &mut app);
		cx.simulate_resize(size(px(700.), px(450.)));
		view.update(&mut cx, |view, cx| view.toggle_all(cx));
		Changeset::images(&view, &mut cx);
		let seen = |cx: &VisualTestContext| {
			Changeset::read(&view, cx, |shown| {
				let seen = shown.seen_images.iter();
				let seen = seen.map(|(file, image)| {
					let words = image.as_ref().map(ChangedImage::words);
					(*file, words.unwrap_or_default().concat())
				});
				seen.collect::<Vec<_>>()
			})
		};
		while seen(&cx)[0].0 == 0 {
			Changeset::scroll(-30., &mut cx);
			Changeset::images(&view, &mut cx);
		}
		// the first one was let go, and this one is as large as that was
		let shown = seen(&cx);
		assert_eq!((shown.len(), shown[0].0), (1, 1), "{shown:?}");
		assert!(shown[0].1.contains("8200 \u{d7} 8200 pixels"), "{shown:?}");
	}

	#[test]
	fn read_images_test_image_that_had_no_room_is_read_again_without_leaving_the_sight() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("images", &[("start", b"1\n")]);
		let png = ImageHeading::made(&sandbox, "png", "10", "20");
		fs::write(folder.join("a.png"), png).expect("written");
		sandbox.git(&folder, &["add", "--all"]);
		sandbox.git(&folder, &["commit", "--quiet", "--message=images"]);
		let mut app = TestAppContext::single();
		let (view, mut cx) = Changeset::in_window(&sandbox, &folder, &mut app);
		view.update(&mut cx, |view, cx| view.toggle_all(cx));
		Changeset::images(&view, &mut cx);
		// as it is read while others hold all of the room
		let repository = sandbox.open(&folder).into();
		view.update(&mut cx, |view, cx| {
			let shown = view.shown.as_mut().expect("a commit");
			let files = &shown.content.ready().expect("its files").files;
			let change = files[0].image.clone().expect("an image");
			let image = smol::block_on(change.read(&repository, cx.svg_renderer(), 0));
			let image = image.expect("an image");
			assert!(image.words()[0].contains("no room"), "{:?}", image.words());
			shown.seen_images.insert(0, Some(image));
			cx.notify();
		});
		Changeset::images(&view, &mut cx);
		let words = Changeset::read(&view, &cx, |shown| {
			let image = shown.seen_images[&0].as_ref();
			image.expect("an image").words().concat()
		});
		assert!(words.starts_with("New: 20 \u{d7} 10 pixels"), "{words}");
	}

	impl Changeset {
		/// whether git said everything about the commit that shows
		pub fn is_read(&self) -> bool {
			self.shown.as_ref().is_some_and(|shown| shown.content.ready().is_some())
		}

		/// waits until something with an image is selected, and tries whether the image is let go with the view
		fn lets_go_of_images(view: &Entity<Self>, cx: &mut VisualTestContext, hide: impl FnOnce(&mut Window, &mut App)) {
			let began = Instant::now();
			while !view.read_with(cx, |view, _| view.is_read()) {
				assert!(began.elapsed() < Duration::from_secs(20), "no commit was read");
				cx.run_until_parked();
				thread::sleep(Duration::from_millis(5));
			}
			view.update(cx, |view, cx| view.toggle_all(cx));
			assert_eq!(Self::images(view, cx), [0]);
			// as it is where another view takes its place, so that nothing draws it
			cx.update(|window, cx| {
				hide(window, cx);
				let shown = view.read(cx).shown.as_ref();
				assert_eq!(shown.map(|shown| shown.seen_images.len()), Some(0));
			});
		}
	}

	#[test]
	fn read_images_test_none_are_held_while_the_history_is_out_of_sight() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("images", &[("start", b"1\n")]);
		let png = ImageHeading::made(&sandbox, "png", "100", "50");
		fs::write(folder.join("a.png"), png).expect("written");
		sandbox.git(&folder, &["add", "--all"]);
		sandbox.git(&folder, &["commit", "--quiet", "--message=image"]);
		let mut app = TestAppContext::single();
		let (history, mut cx) = History::in_window(&sandbox, &folder, &mut app);
		let view = history.read_with(&cx, |history, _| history.changeset().clone());
		Changeset::lets_go_of_images(&view, &mut cx, |window, cx| {
			history.update(cx, |history, cx| history.set_visible(false, window, cx))
		});
	}

	#[test]
	fn read_images_test_image_that_git_did_not_track_shows_in_a_stash_and_goes_with_the_stashes() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("images", &[("start", b"1\n")]);
		let png = ImageHeading::made(&sandbox, "png", "100", "50");
		fs::write(folder.join("a.png"), png).expect("written");
		let save = ["stash", "push", "--quiet", "--include-untracked"];
		sandbox.git(&folder, &save);
		let mut app = TestAppContext::single();
		let (stashes, mut cx) = Stashes::in_window(&sandbox, &folder, &mut app);
		let view = stashes.read_with(&cx, |stashes, _| stashes.changeset().clone());
		Changeset::lets_go_of_images(&view, &mut cx, |window, cx| {
			stashes.update(cx, |stashes, cx| stashes.set_visible(false, window, cx))
		});
	}

	#[test]
	fn toggle_difference_test_changed_image_of_a_stash_has_the_button_and_its_picture_goes_with_the_stashes() {
		let sandbox = Sandbox::new();
		let png = |width: &str| ImageHeading::made(&sandbox, "png", "100", width);
		let folder = sandbox.committed("images", &[("a.png", &png("50"))]);
		fs::write(folder.join("a.png"), png("80")).expect("written");
		sandbox.git(&folder, &["stash", "push", "--quiet"]);
		let mut app = TestAppContext::single();
		let (stashes, mut cx) = Stashes::in_window(&sandbox, &folder, &mut app);
		let view = stashes.read_with(&cx, |stashes, _| stashes.changeset().clone());
		let name = Changeset::answered("file 0", &mut cx).center();
		cx.simulate_click(name, Modifiers::none());
		assert_eq!(Changeset::images(&view, &mut cx), [0]);
		cx.run_until_parked();
		let free = Changeset::read(&view, &cx, Shown::room);
		let button = Changeset::place(String::from("difference"), &mut cx);
		cx.simulate_click(button.center(), Modifiers::none());
		cx.run_until_parked();
		let drawn = ["image Old", "image New", "image Difference"];
		let drawn = drawn.map(|name| cx.debug_bounds(name).is_some());
		assert_eq!(drawn, [false, false, true]);
		assert_eq!(Changeset::read(&view, &cx, Shown::room), free - 8000);
		cx.update(|window, cx| {
			stashes.update(cx, |stashes, cx| stashes.set_visible(false, window, cx));
		});
		let room = Changeset::read(&view, &cx, Shown::room);
		assert_eq!(room, ImageChange::MOST_PIXELS);
	}

	#[test]
	fn toggle_difference_test_image_that_is_being_read_does_not_get_the_pixels_of_the_picture_too() {
		let sandbox = Sandbox::new();
		// a still image of which only one pixel is drawn, so a large one is a small file
		let gif = |width: u16, height: u16| {
			let ([low, high], [low_height, high_height]) = (width.to_le_bytes(), height.to_le_bytes());
			let heading = [b"GIF89a", &[low, high, low_height, high_height][..]].concat();
			let colors = b"\x80\0\0\0\0\0\xff\xff\xff";
			let frame = b",\0\0\0\0\x01\0\x01\0\0\x02\x02\x44\x01\0;";
			[&heading[..], colors, frame].concat()
		};
		let still = |last: &[u8]| {
			let mut file = gif(8200, 8200);
			file.pop();
			file.extend(last);
			file
		};
		let old = [("a.gif", &gif(16384, 1)[..]), ("b.gif", &still(b";"))];
		let folder = sandbox.committed("images", &old);
		fs::write(folder.join("a.gif"), gif(1, 8192)).expect("written");
		fs::write(folder.join("b.gif"), still(b"!\xfe\x01a\0;")).expect("written");
		sandbox.git(&folder, &["commit", "--quiet", "--all", "--message=images"]);
		let mut app = TestAppContext::single();
		let (view, mut cx) = Changeset::in_window(&sandbox, &folder, &mut app);
		cx.simulate_resize(size(px(700.), px(1400.)));
		view.update(&mut cx, |view, cx| view.toggle_all(cx));
		let began = Instant::now();
		while !Changeset::read(&view, &cx, |shown| shown.seen_images.contains_key(&0) && shown.reading_image.is_some()) {
			assert!(began.elapsed() < Duration::from_secs(20), "never read");
			cx.run_until_parked();
			thread::sleep(Duration::from_millis(1));
		}
		view.update(&mut cx, |view, cx| view.toggle_difference(0, cx));
		assert_eq!(Changeset::images(&view, &mut cx), [0, 1]);
		let held = Changeset::read(&view, &cx, |shown| {
			let seen = shown.seen_images.values().flatten();
			seen.map(ChangedImage::pixels).sum::<u64>()
		});
		assert!(held <= ImageChange::MOST_PIXELS, "{held}");
	}
}
