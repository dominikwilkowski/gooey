use {
	super::{
		Gooey, SelectNext, SelectPrevious,
		avatars::Avatars,
		changeset::Changeset,
		commit_menu::CommitMenu,
		describe_area::DescribeWanted,
		dragged::{Dragged, DropPlace, EdgeScroll, Target},
		dropping::{Carried, Spot},
		graph_cell::{GraphCell, Node},
		open_menu::{DropdownMenu, OpenMenu},
		row_menu::{Outline, RowMenu},
		screen::{ScreenWanted, Topic},
		session::{Refreshed, Session},
	},
	crate::{
		jj::{self, Revset, Revsets},
		query::Query,
		vcs::{Commit, Failure, Head, Immutable, NamedGraph, NamedRow, References, Repository, Search, Tool, Waiting},
	},
	gpui::{
		App, AppContext, ClipboardItem, Context, Div, DragMoveEvent, Empty, Entity, EventEmitter, FocusHandle, FontWeight,
		HighlightStyle, Hsla, IntoElement, ParentElement, Pixels, Render, Role, ScrollStrategy, SharedString, Styled,
		StyledText, Subscription, Task, Text, UniformListScrollHandle, Window, canvas, div, prelude::*, px, rgb,
		uniform_list, white,
	},
	gpui_base::{ScrollBounce, TextSelection},
	gpui_component::{
		ActiveTheme, Icon, ResizableState, Sizable,
		button::{Button, ButtonVariants},
		h_flex, h_resizable,
		input::{Copy, Input, InputEvent, InputState},
		menu::PopupMenuItem,
		resizable_panel,
		scroll::ScrollableElement,
		v_flex,
	},
	gpui_kit_assets::IconName,
	jiff::{Timestamp, tz::TimeZone},
	smol::future,
	std::{
		cell::Cell,
		collections::{BTreeSet, HashMap},
		ffi::{OsStr, OsString},
		ops::Range,
		os::unix::ffi::OsStrExt,
		path::PathBuf,
		rc::Rc,
	},
};

/// a moment of a commit as text
pub struct When;

impl When {
	/// the day alone, as the list has room for
	pub fn day(seconds: Option<i64>, zone: &TimeZone) -> String {
		Self::written(seconds, zone, "%-d/%-m/%Y")
	}

	/// the day and the time, as the details of a commit give it
	pub fn exact(seconds: Option<i64>, zone: &TimeZone) -> String {
		Self::written(seconds, zone, "%-d %B %Y at %-I:%M:%S %p %Z")
	}

	/// the day and the minute, where a sentence says when something was
	pub fn said(seconds: Option<i64>, zone: &TimeZone) -> String {
		Self::written(seconds, zone, "%-d %B %Y at %-I:%M %p")
	}

	/// nothing for a commit without a date, and for a moment that no calendar has
	fn written(seconds: Option<i64>, zone: &TimeZone, form: &str) -> String {
		let moment = seconds.and_then(|seconds| Timestamp::from_second(seconds).ok());
		let written = moment.map(|moment| moment.to_zoned_datetime(zone.clone()).strftime(form).to_string());
		written.unwrap_or_default()
	}
}

/// what the search field looks for
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
	Message,
	Author,
	Committer,
	Hash,
	File,
}

impl Kind {
	const ALL: [Self; 5] = [Self::Message, Self::Author, Self::Committer, Self::Hash, Self::File];

	fn label(self, tool: Tool) -> &'static str {
		match (self, tool) {
			(Self::Message, Tool::Git) => "Message",
			(Self::Message, Tool::Jj) => "Description",
			(Self::Author, _) => "Author",
			(Self::Committer, _) => "Committer",
			(Self::Hash, Tool::Git) => "Commit Hash",
			(Self::Hash, Tool::Jj) => "Change or Commit ID",
			(Self::File, _) => "File",
		}
	}

	/// the label for the search field, which is narrow, and the menu and the heading have the whole one
	fn short_label(self, tool: Tool) -> &'static str {
		match (self, tool) {
			(Self::Hash, Tool::Git) => "Hash",
			(Self::Hash, Tool::Jj) => "ID",
			_ => self.label(tool),
		}
	}
}

/// which commits the list holds
#[derive(Clone, Debug, PartialEq, Eq)]
enum Scope {
	/// every branch, remote branch and tag, which is what the history starts out with
	Everything,
	/// what leads to one branch or tag, which is named in full, and to the branch that it follows
	Branch {
		name: OsString,
		follows: Option<OsString>,
	},
	/// what one of my revsets finds, or the default log without a name
	/// the text is what is read, so that what jj says about it is about what i typed
	Revset {
		name: Option<String>,
		text: String,
	},
	Found(Search),
	/// the commits whose hash begins with these digits, or the change id of jj with these letters
	Commit(String),
}

impl Scope {
	/// what the search field asks for, where a field without words asks for the whole history again
	fn of(kind: Kind, words: &str) -> Self {
		if words.trim().is_empty() {
			return Self::Everything;
		}
		match kind {
			Kind::Message => Self::Found(Search::Message(String::from(words))),
			Kind::Author => Self::Found(Search::Author(String::from(words))),
			Kind::Committer => Self::Found(Search::Committer(String::from(words))),
			// both write a hash in small letters, whatever it was pasted in
			Kind::Hash => Self::Commit(words.trim().to_ascii_lowercase()),
			Kind::File => Self::Found(Search::Path(String::from(words.trim()))),
		}
	}

	/// whether the list is an answer to the search field or the history of a file
	/// the commits of any other list follow each other as children and parents, so that lines between them mean
	/// something
	fn is_search(&self) -> bool {
		matches!(self, Self::Found(_) | Self::Commit(_))
	}

	/// a part of the list, newest first
	async fn part(&self, repository: &Repository, skip: usize, count: usize) -> Result<Vec<Commit>, Failure> {
		match self {
			Self::Everything => repository.history(skip, count).await,
			Self::Branch { name, follows } => {
				let names = [Some(name), follows.as_ref()].into_iter().flatten();
				let names = names.map(OsString::as_os_str).collect::<Vec<_>>();
				repository.history_of(&names, skip, count).await
			}
			Self::Revset { text, .. } => repository.jj().ok_or(Failure::OnlyIn(Tool::Jj))?.graph(text, skip, count).await,
			Self::Found(search) => repository.search(search, skip, count).await,
			Self::Commit(digits) => repository.beginning_with(digits, skip, count).await,
		}
	}

	/// a part of the list, and whether it only comes near what was looked for, which it does where nothing has it
	/// the first part decides that for the whole list, and the others are told, or they could belong to another one
	async fn nearest_part(
		&self,
		repository: &Repository,
		skip: usize,
		count: usize,
		is_similar: bool,
	) -> Result<(Vec<Commit>, bool), Failure> {
		if !is_similar {
			let commits = self.part(repository, skip, count).await?;
			if skip > 0 || !commits.is_empty() {
				return Ok((commits, false));
			}
		}
		let Self::Found(search) = self else {
			return Ok((Vec::new(), false));
		};
		let commits = repository.similar(search, skip, count).await?;
		let is_similar = skip > 0 || !commits.is_empty();
		Ok((commits, is_similar))
	}
}

impl Scope {
	/// the list in words, and how many bytes of them are the name of what it was picked by
	fn title(&self, tool: Tool) -> (String, usize) {
		let title = match self {
			Self::Everything => String::from(match tool {
				Tool::Git => "All Branches and Tags",
				Tool::Jj => Revset::DEFAULT_LOG,
			}),
			Self::Branch { name, follows } => {
				let name = tool.short_name(name);
				let follows = follows.as_ref().map(|follows| format!(" \u{203a} {}", tool.short_name(follows)));
				return (format!("{name}{}", follows.unwrap_or_default()), name.len());
			}
			Self::Revset { name, .. } => name.clone().unwrap_or_else(|| String::from(Revset::DEFAULT_LOG)),
			Self::Found(Search::File(path)) => format!("History of {}", path.display()),
			Self::Found(Search::Message(words)) => format!("{}: {words}", Kind::Message.label(tool)),
			Self::Found(Search::Author(words)) => format!("{}: {words}", Kind::Author.label(tool)),
			Self::Found(Search::Committer(words)) => format!("{}: {words}", Kind::Committer.label(tool)),
			Self::Found(Search::Path(words)) => format!("{}: {words}", Kind::File.label(tool)),
			Self::Commit(digits) => format!("{}: {digits}", Kind::Hash.label(tool)),
		};
		let length = title.len();
		(title, length)
	}
}

/// how much of a list is read, and which part of it is asked for next
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Pages {
	read: usize,
	/// whether a part is being read, because the next one starts where that one ends
	asked: bool,
	ended: bool,
	/// how many commits the next part holds
	size: usize,
}

impl Pages {
	/// how many commits the first part holds, which is few, so that the first rows are there soon
	const FIRST: usize = 500;
	/// how many commits any other part holds, which is many, because git walks the whole history for a part of
	/// any size
	const SIZE: usize = 5_000;
	/// how many rows before the end of what is read the next part is asked for, so that it is there in time
	const AHEAD: usize = 1_000;

	/// a list that starts over, whose first part is as long as the list on screen, so that a list that is read
	/// again loses no row that is scrolled to or selected
	fn after(shown: usize) -> Self {
		Self { read: 0, asked: false, ended: false, size: shown.max(Self::FIRST) }
	}

	/// how many commits to skip for the part that is needed now that the rows up to this one are drawn, and
	/// nothing where no part is needed, where one is on its way, and where the list has ended
	fn wanted(&mut self, drawn: usize) -> Option<usize> {
		let near_the_end = drawn.saturating_add(Self::AHEAD) >= self.read;
		if self.asked || self.ended || !near_the_end {
			return None;
		}
		self.asked = true;
		Some(self.read)
	}

	/// a part with this many commits was read, and git gives fewer than asked for only where the list ends
	fn arrived(&mut self, count: usize) {
		self.read += count;
		self.asked = false;
		self.ended = count < self.size;
		self.size = Self::SIZE;
	}

	/// a part could not be read, and asking again with every row that is drawn would never end
	fn failed(&mut self) {
		self.asked = false;
		self.ended = true;
	}
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BadgeKind {
	Head,
	Branch,
	Remote,
	Tag,
	/// the current change of another workspace
	Workspace,
}

/// a name that stands at a commit
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Badge {
	pub kind: BadgeKind,
	pub name: SharedString,
}

impl Badge {
	/// the padding and the border at both sides of a name
	const AROUND: Pixels = px(10.);
	const GAP: Pixels = px(4.);

	/// the names at a commit in the room that its row has left, where a hint has all of them if that is too little
	fn line(badges: &[Self], cx: &App) -> impl IntoElement + use<> {
		let names = badges.iter().map(|badge| badge.name.clone());
		let names = names.collect::<Vec<_>>();
		let hint = OpenMenu::hint(names.join("\n"));
		let is_cut_off = Rc::new(Cell::new(false));
		let measured = Rc::clone(&is_cut_off);
		let measure = canvas(
			move |room, window, _| {
				let style = window.text_style();
				let size = style.font_size.to_pixels(window.rem_size());
				let widths = names.into_iter().map(|name| {
					let run = style.to_run(name.len());
					let text = window.text_system().shape_line(name, size, &[run], None);
					text.width + Self::AROUND + Self::GAP
				});
				let wanted = widths.sum::<Pixels>() - Self::GAP;
				// a rounded width is no name that is cut off
				measured.set(wanted > room.size.width + px(1.));
			},
			|_, (), _, _| {},
		);
		let badges = badges.iter().enumerate().map(|(place, badge)| {
			let mut badge = badge.render(cx);
			// where there is no room for all of them, the last one gives way first
			badge.style().flex_shrink = Some(100_f32.powi(place.min(8) as i32));
			badge
		});
		h_flex()
			.id("badges")
			.relative()
			.flex_1()
			.min_w_0()
			.gap(Self::GAP)
			.overflow_hidden()
			.text_xs()
			.children(badges)
			.child(measure.absolute().inset_0())
			.tooltip(move |window, cx| match is_cut_off.get() {
				true => hint(window, cx),
				false => cx.new(|_| Empty).into(),
			})
	}

	/// the colors: blue for what is mine, gray for a remote, yellow for a tag
	pub fn render(&self, cx: &App) -> Div {
		let theme = cx.theme();
		let color = match self.kind {
			BadgeKind::Head | BadgeKind::Branch | BadgeKind::Workspace => theme.blue,
			BadgeKind::Remote => theme.muted_foreground,
			BadgeKind::Tag => theme.yellow,
		};
		// the tint lies on the color of the window, so that it reads the same on a selected row
		let badge = div().debug_selector(|| format!("badge {}", self.name));
		// a name that is too long for its row ends in dots
		badge.min_w_0().overflow_hidden().rounded_sm().bg(theme.background).child(
			div()
				.px_1()
				.rounded_sm()
				.border_1()
				.border_color(color.opacity(0.5))
				.bg(color.opacity(0.2))
				.text_color(theme.foreground)
				.text_xs()
				.truncate()
				.child(self.name.clone()),
		)
	}
}

/// what the list depends on: where every branch and tag stands, and what is checked out
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Seen {
	references: Option<References>,
	head: Option<Head>,
	/// the state of a repository of jj, where a change can be written anew while no name moves
	operation: Option<String>,
	revsets: Option<Revsets>,
}

impl Seen {
	fn of(session: &Session) -> Self {
		Self {
			references: session.references.ready().cloned(),
			head: session.status.ready().map(|status| status.head.clone()),
			operation: session.operation.clone(),
			revsets: session.revsets.clone(),
		}
	}

	/// the history of what a row of the sidebar stands for, and nothing where that is gone
	fn branch(&self, name: &OsStr) -> Option<Scope> {
		let references = self.references.as_ref()?;
		let is = |kind: &str, short: &OsStr| {
			let start = name.as_bytes().strip_prefix(kind.as_bytes());
			start == Some(short.as_bytes())
		};
		let is_checked_out = matches!(&self.head, Some(Head::Detached { commit }) if name == commit.as_str());
		let mut branches = references.branches.iter();
		let branch = branches.find(|branch| is("refs/heads/", &branch.name));
		let is_there = is_checked_out
			|| branch.is_some()
			|| (references.remote_branches.iter()).any(|branch| is("refs/remotes/", &branch.name))
			|| references.tags.iter().any(|tag| is("refs/tags/", &tag.name));
		// nothing can be counted against a followed branch that is gone
		let follows = branch.and_then(|branch| {
			let upstream = branch.upstream.as_ref()?;
			upstream.ahead_behind?;
			let kind = match branch.follows {
				Some(_) => "refs/remotes",
				None => "refs/heads",
			};
			Some(References::full(kind, &upstream.name))
		});
		is_there.then(|| Scope::Branch { name: name.to_os_string(), follows })
	}

	/// the commit of the current change, which only jj has
	fn current(&self) -> Option<&str> {
		match &self.head {
			Some(Head::Change { commit, .. }) => Some(commit),
			_ => None,
		}
	}

	/// whether the branch that is checked out has commits to push or to pull, by the counts that are known already
	/// jj has none checked out, and asks about every bookmark at once where there is a remote to push to
	fn has_waiting(&self) -> bool {
		if self.operation.is_some() {
			return self.references.as_ref().is_some_and(|references| !references.remotes.is_empty());
		}
		let head = self.references.as_ref().and_then(References::head);
		let upstream = head.and_then(|branch| branch.upstream.as_ref());
		upstream.and_then(|upstream| upstream.ahead_behind).is_some_and(|counts| counts != (0, 0))
	}
}

/// the names that stand at each commit
#[derive(Debug, Default, PartialEq, Eq)]
struct Badges(HashMap<String, Vec<Badge>>);

impl Badges {
	/// what is checked out comes first, then my branches, the ones of the remotes and the tags
	/// as in the log of jj, a bookmark of a remote is left out there where the one that follows it stands, and one in
	/// conflict stands at all of its places with two question marks
	fn of(seen: &Seen, tool: Tool) -> Self {
		let mut badges = Self::default();
		let mut add = |commit: &str, kind: BadgeKind, name: &OsStr| {
			let name = SharedString::from(name.to_string_lossy().into_owned());
			let at = badges.0.entry(String::from(commit)).or_default();
			at.push(Badge { kind, name });
		};
		if let Some(Head::Branch { commit, .. } | Head::Detached { commit }) = &seen.head {
			add(commit, BadgeKind::Head, OsStr::new("HEAD"));
		}
		if let Some(references) = &seen.references {
			for workspace in references.workspaces.iter().filter(|workspace| !workspace.is_current) {
				let mut name = workspace.name.clone();
				name.push("@");
				add(&workspace.commit, BadgeKind::Workspace, &name);
			}
			for branch in &references.branches {
				let mut name = branch.name.clone();
				if branch.also_at.is_some() {
					name.push("??");
				}
				let places = [&branch.commit].into_iter().chain(branch.also_at.iter().flatten());
				places.for_each(|commit| add(commit, BadgeKind::Branch, &name));
			}
			for branch in &references.remote_branches {
				let is_same = references.branches.iter().any(|mine| {
					let followed = mine.upstream.as_ref().is_some_and(|followed| followed.name == branch.name);
					followed && mine.commit == branch.commit && mine.also_at.is_none()
				});
				match tool {
					Tool::Git => add(&branch.commit, BadgeKind::Remote, &branch.name),
					Tool::Jj if is_same => {}
					Tool::Jj => {
						let name = tool.short_name(&References::full("refs/remotes", &branch.name));
						add(&branch.commit, BadgeKind::Remote, OsStr::new(&name));
					}
				}
			}
			for tag in &references.tags {
				add(&tag.commit, BadgeKind::Tag, &tag.name);
			}
		}
		badges
	}

	fn at(&self, commit: &str) -> &[Badge] {
		self.0.get(commit).map(Vec::as_slice).unwrap_or_default()
	}
}

/// one commit of the list, with the lines of the graph beside it where the list has a graph
struct Listed {
	commit: Commit,
	graph: Option<NamedRow>,
}

/// what is read at once: some commits of the list, and with the first ones what else holds for the whole list
struct Part {
	listed: Vec<Listed>,
	/// the lanes of the graph below these commits
	lanes: NamedGraph,
	/// only the first part brings them
	waiting: Option<HashMap<String, Waiting>>,
	is_similar: bool,
}

/// a revset that is to be edited, or the default log without a name
pub struct RevsetWanted(pub Option<String>);

impl EventEmitter<RevsetWanted> for History {}

/// the list of commits on the left, and the commit that is selected in it on the right
pub struct History {
	session: Entity<Session>,
	changeset: Entity<Changeset>,
	scope: Scope,
	/// whether nothing has the words that are looked for, and the list has what comes near them
	is_similar: bool,
	commits: Vec<Listed>,
	/// the lanes of the graph below the last commit that is read, where the next part goes on
	lanes: NamedGraph,
	pages: Pages,
	failure: Option<Failure>,
	/// what the list was read from, and nothing before it was read at all
	seen: Option<Seen>,
	badges: Badges,
	/// the commits that wait to be pushed or pulled, which have an arrow in the list
	waiting: HashMap<String, Waiting>,
	/// the hash of the selected commit, which stays the same commit when the list is read anew
	selected: Option<String>,
	kind: Kind,
	words: Entity<InputState>,
	scroll: UniformListScrollHandle,
	/// the rows that were drawn last
	in_sight: Range<usize>,
	edge: EdgeScroll,
	split: Entity<ResizableState>,
	/// the arrow keys only walk the list while it has the focus, so that they still move the cursor in the search field
	focus: FocusHandle,
	/// whether the history is on screen, because nothing is read for a list that nobody looks at
	visible: bool,
	reading: Option<Task<()>>,
	_subscriptions: [Subscription; 5],
}

impl History {
	/// two lines of text
	pub const ROW: f32 = 44.;
	const AVATAR: Pixels = px(36.);

	pub fn new(session: Entity<Session>, window: &mut Window, cx: &mut Context<Self>) -> Self {
		let tool = session.read(cx).repository.tool();
		let words = cx.new(|cx| InputState::new(window, cx).placeholder(Self::placeholder(Kind::Message, tool)));
		let focus = cx.focus_handle();
		Self {
			_subscriptions: [
				cx.subscribe(&session, |this, _, _: &Refreshed, cx| {
					if this.visible {
						this.catch_up(cx);
					}
				}),
				cx.subscribe_in(&session, window, |this, _, DescribeWanted(hash): &DescribeWanted, window, cx| {
					this.show_commit(hash, window, cx);
					this.changeset.update(cx, |changeset, cx| changeset.describe(hash.clone(), cx));
				}),
				cx.subscribe(&words, Self::typed),
				cx.observe_global::<Avatars>(|_, cx| cx.notify()),
				cx.observe(&session.read(cx).signatures.clone(), |_, _, cx| cx.notify()),
			],
			changeset: cx.new(|_| Changeset::of_history(session.clone(), focus.clone())),
			session,
			scope: Scope::Everything,
			is_similar: false,
			commits: Vec::new(),
			lanes: NamedGraph::default(),
			pages: Pages::after(0),
			failure: None,
			seen: None,
			badges: Badges::default(),
			waiting: HashMap::new(),
			selected: None,
			kind: Kind::Message,
			words,
			scroll: UniformListScrollHandle::new(),
			in_sight: 0..0,
			edge: EdgeScroll::default(),
			split: cx.new(|_| ResizableState::default()),
			focus,
			visible: false,
			reading: None,
		}
	}

	/// whether the cursor is in a description, where an undo means what was typed
	pub fn is_typing(&self, window: &Window, cx: &App) -> bool {
		self.changeset.read(cx).is_typing(window, cx)
	}

	/// a badge in the field says what any other kind looks for
	fn placeholder(kind: Kind, tool: Tool) -> &'static str {
		match (kind, tool) {
			(Kind::Message, Tool::Git) => "Search Messages",
			(Kind::Message, Tool::Jj) => "Search Descriptions",
			_ => "Search",
		}
	}

	fn tool(&self, cx: &App) -> Tool {
		self.session.read(cx).repository.tool()
	}

	/// the history comes on screen or leaves it, and on screen the list takes the keyboard
	pub fn set_visible(&mut self, visible: bool, window: &mut Window, cx: &mut Context<Self>) {
		self.visible = visible;
		if visible {
			self.focus.focus(window, cx);
			self.catch_up(cx);
		} else {
			self.changeset.update(cx, |changeset, cx| changeset.leave_sight(cx));
		}
	}

	/// shows the commits that changed one file, under every name it had
	pub fn show_file(&mut self, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
		self.show_unsearched(Scope::Found(Search::File(path)), window, cx);
	}

	/// selects a commit, in the list on screen where that holds it, and else in a list of its own
	pub fn show_commit(&mut self, hash: &str, window: &mut Window, cx: &mut Context<Self>) {
		self.changeset.update(cx, |changeset, cx| changeset.show_changes(cx));
		let mut commits = self.commits.iter();
		match commits.position(|listed| listed.commit.hash == hash) {
			Some(row) => {
				self.scroll.scroll_to_item(row, ScrollStrategy::Center);
				self.select(row, cx);
			}
			None => self.show_unsearched(Scope::Commit(String::from(hash)), window, cx),
		}
	}

	/// shows the history of a branch or a tag, which is named in full, or with no name the one of everything
	pub fn show_branch(&mut self, name: Option<&OsStr>, window: &mut Window, cx: &mut Context<Self>) {
		let branch = name.and_then(|name| Seen::of(self.session.read(cx)).branch(name));
		let scope = branch.unwrap_or(Scope::Everything);
		// a second click on the same row reads nothing again
		if scope != self.scope {
			// the newest commit of what was picked is what shows first
			self.selected = None;
			self.show_unsearched(scope, window, cx);
		}
	}

	/// shows what one of the revsets finds
	pub fn show_revset(&mut self, revset: &Revset, window: &mut Window, cx: &mut Context<Self>) {
		let scope = Scope::Revset { name: revset.name.clone(), text: revset.text.clone() };
		if scope != self.scope {
			self.selected = None;
			self.show_unsearched(scope, window, cx);
		}
	}

	/// the name of the revset that is shown, where the default log has none, also where it shows as what the log shows
	/// by itself
	pub fn revset<'app>(&'app self, cx: &'app App) -> Option<Option<&'app str>> {
		match &self.scope {
			Scope::Revset { name, .. } => Some(name.as_deref()),
			Scope::Everything => {
				let revset = self.session.read(cx).revsets.as_ref()?.default()?;
				Some(revset.name.as_deref())
			}
			_ => None,
		}
	}

	/// whether it is the history of a branch or of a revset, from where the sidebar leads back to the whole one
	pub fn is_of_one(&self) -> bool {
		matches!(self.scope, Scope::Branch { .. } | Scope::Revset { .. })
	}

	/// the words of what is listed, and the error above it
	#[cfg(test)]
	pub fn told(&self) -> (Vec<String>, Option<String>) {
		let words = self.commits.iter().map(|listed| listed.commit.words()).collect();
		(words, self.failure.as_ref().map(ToString::to_string))
	}

	/// the names and the addresses of everybody whose commits are in the list, each once
	pub fn authors(&self) -> BTreeSet<String> {
		let texts = self.commits.iter().flat_map(|listed| [&listed.commit.author, &listed.commit.email]);
		texts.map(|text| text.to_string_lossy().into_owned()).filter(|text| !text.is_empty()).collect()
	}

	/// a branch whose history is shown has another name from here on, both in full
	pub fn rename(&mut self, from: &OsStr, to: &OsStr) {
		if let Scope::Branch { name, .. } = &mut self.scope
			&& name == from
		{
			*name = OsString::from(to);
		}
	}

	/// a branch or tag whose history is shown was deleted, which leaves the whole history
	/// the list is read again and not started as another one, so that it keeps its place and the selected commit,
	/// as it does where a refresh finds the branch gone
	pub fn leave(&mut self, name: &OsStr, cx: &mut Context<Self>) {
		if self.branch() == Some(name) {
			self.scope = Scope::Everything;
			if self.visible {
				self.read_anew(self.commits.len(), cx);
			}
			// the session still knows the branch, and after an undo right behind the delete what it reads next is
			// what it knew all along, so this list counts as read from nothing and is read again with the next answer
			// last, because the read above takes from it whether there are arrows to look for
			self.seen = None;
		}
	}

	#[cfg(test)]
	pub fn row_of(&self, commit: &str) -> Option<usize> {
		self.commits.iter().position(|listed| listed.commit.hash == commit)
	}

	#[cfg(test)]
	pub fn searched(&self, cx: &App) -> SharedString {
		self.words.read(cx).value()
	}

	/// the branch or tag whose history is shown, named in full
	pub fn branch(&self) -> Option<&OsStr> {
		match &self.scope {
			Scope::Branch { name, .. } => Some(name),
			_ => None,
		}
	}

	/// shows a list that the search field did not ask for, so the words in it go
	/// a field that the app empties announces no change, which would ask for the whole history
	fn show_unsearched(&mut self, scope: Scope, window: &mut Window, cx: &mut Context<Self>) {
		self.words.update(cx, |words, cx| words.set_value("", window, cx));
		self.look_for(scope, cx);
	}

	/// whether a refresh reads the list again: where a branch, a tag or what is checked out has moved since it
	/// was read, and after a read that failed, for which a refresh is the way out
	/// a refusal to run programs is left out, because the list asks for a refresh over it, and the two would
	/// go on asking for each other
	fn is_outdated(moved: bool, failure: Option<&Failure>) -> bool {
		moved || failure.is_some_and(|error| !matches!(error, Failure::NamesPrograms(_)))
	}

	fn catch_up(&mut self, cx: &mut Context<Self>) {
		let now = Seen::of(self.session.read(cx));
		let moved = self.seen.as_ref() != Some(&now);
		if Self::is_outdated(moved, self.failure.as_ref()) {
			// a branch that is gone leaves the whole history, and while nothing is known about the branches the
			// list stays what it is
			if let Scope::Branch { name, .. } = &self.scope
				&& now.references.is_some()
			{
				self.scope = now.branch(name).unwrap_or(Scope::Everything);
			}
			// one that was edited shows what it is now, and so does the log after one that was removed
			if let Scope::Revset { name, text } = &mut self.scope
				&& let Some(revsets) = &now.revsets
			{
				match revsets.find(name.as_deref()) {
					Some(revset) => text.clone_from(&revset.text),
					None => self.scope = Scope::Everything,
				}
			}
			self.badges = Badges::of(&now, self.tool(cx));
			self.seen = Some(now);
			self.read_anew(self.commits.len(), cx);
			self.show_selected(cx);
		}
	}

	/// another list than the one on screen starts at its top, and is read once somebody looks at it
	fn look_for(&mut self, scope: Scope, cx: &mut Context<Self>) {
		(self.scope, self.is_similar) = (scope, false);
		self.scroll.scroll_to_item(0, ScrollStrategy::Top);
		match self.visible {
			true => self.read_anew(0, cx),
			false => (self.seen, self.commits) = (None, Vec::new()),
		}
	}

	/// starts the list over, while the rows of the old one stay where they are until the first part of the new
	/// one is there, so that nothing flickers, and a list that is only read again keeps its place, because its
	/// first part is as long as what is shown of it
	fn read_anew(&mut self, shown: usize, cx: &mut Context<Self>) {
		self.pages = Pages::after(shown);
		// the lines are named by what the list is read from
		let seen = self.seen.as_ref();
		self.lanes =
			NamedGraph::of(seen.and_then(|seen| seen.references.as_ref()), seen.and_then(|seen| seen.head.as_ref()));
		self.failure = None;
		self.read_on(0, cx);
		cx.notify();
	}

	/// reads the next part of the list if the rows that are drawn come near the end of what is read
	fn read_on(&mut self, drawn: usize, cx: &mut Context<Self>) {
		let Some(skip) = self.pages.wanted(drawn) else {
			return;
		};
		let size = self.pages.size;
		let repository = self.session.read(cx).repository.clone();
		let scope = self.scope.clone();
		// a list that is read anew can have what is looked for by now
		let is_similar = self.is_similar && skip > 0;
		let mut lanes = self.lanes.clone();
		// asked once for a list, and only where the counts say that there is something to find
		let has_waiting = self.seen.as_ref().is_some_and(Seen::has_waiting);
		// without a branch of a remote nothing was ever pushed, and there is nothing to tell apart
		let references = self.seen.as_ref().and_then(|seen| seen.references.as_ref());
		let has_remote = references.is_some_and(|references| !references.remote_branches.is_empty());
		// a part that is still on its way belongs to a list that was given up, and goes with it
		self.reading = Some(cx.spawn(async move |this, cx| {
			let read = async move {
				let waiting = async {
					match (skip, has_waiting) {
						// whatever fails here, such as a followed branch that is gone by now, only costs the arrows
						(0, true) => Some(repository.waiting().await.unwrap_or_default()),
						(0, false) => Some(HashMap::new()),
						_ => None,
					}
				};
				let unpushed = async {
					let git = repository.git().filter(|_| skip == 0 && has_remote)?;
					// whatever fails here only leaves the lines whole
					git.unpushed().await.ok()
				};
				let part = scope.nearest_part(&repository, skip, size, is_similar);
				let ((part, waiting), unpushed) = future::zip(future::zip(part, waiting), unpushed).await;
				if let Some(unpushed) = unpushed {
					lanes.set_unpushed(unpushed);
				}
				let (commits, is_similar) = part?;
				// the lines of the graph are worked out here too, away from where the window is drawn
				let listed =
					commits.into_iter().map(|commit| Listed { graph: (!scope.is_search()).then(|| lanes.row(&commit)), commit });
				Ok(Part { listed: listed.collect(), lanes, waiting, is_similar })
			};
			let part = cx.background_spawn(read).await;
			// the window may have closed while git was reading
			this.update(cx, |this, cx| this.arrived(skip, part, cx)).ok();
		}));
	}

	fn arrived(&mut self, skip: usize, part: Result<Part, Failure>, cx: &mut Context<Self>) {
		// every edit writes the current change of jj anew, and it is still the one that was selected
		let change = self.selected_row().filter(|_| skip == 0);
		let change = change.and_then(|row| self.commits[row].commit.change()).map(String::from);
		if skip == 0 {
			self.commits.clear();
		}
		match part {
			Ok(Part { listed, lanes, waiting, is_similar }) => {
				self.is_similar = is_similar;
				if let Some(waiting) = waiting {
					self.waiting = waiting;
				}
				self.pages.arrived(listed.len());
				self.commits.extend(listed);
				self.lanes = lanes;
				// the newest commit shows until another one is chosen, and again where the list
				// no longer holds the chosen one, as after an amend or in the history of a file
				if skip == 0
					&& let Some(row) = self.selected_row()
				{
					// a push or a fetch can have locked the change, or given it another version, with the same hash
					if self.commits[row].commit.revision.is_some() {
						self.show_selected(cx);
					}
				} else if skip == 0 {
					self.selected = None;
					let mut commits = self.commits.iter();
					let same = change.and_then(|change| commits.position(|listed| listed.commit.change() == Some(&change)));
					self.select(same.unwrap_or(0), cx);
				}
			}
			Err(error) => {
				// a refresh runs into the same refusal and brings up the question, where the list would be a dead end
				if matches!(error, Failure::NamesPrograms(_)) {
					self.session.update(cx, |session, cx| session.refresh(cx));
				}
				self.pages.failed();
				self.failure = Some(error);
			}
		}
		// a list without a commit, as of a tag on a file or of a search without a hit, leaves nothing of the one
		// before it on the right
		if self.selected.is_none() {
			self.show_selected(cx);
		}
		cx.notify();
	}

	fn typed(&mut self, words: Entity<InputState>, event: &InputEvent, cx: &mut Context<Self>) {
		let words = words.read(cx).value();
		let scope = Scope::of(self.kind, &words);
		// a field that was emptied shows the whole history again, without a key for it, and an empty one leaves
		// the history of a branch alone
		let has_ended = self.scope.is_search() && scope == Scope::Everything;
		match event {
			InputEvent::PressEnter { .. } if scope.is_search() || has_ended => self.look_for(scope, cx),
			InputEvent::Change if words.is_empty() && has_ended => self.look_for(scope, cx),
			_ => {}
		}
	}

	/// whether a badge in the search field says what it looks for, as messages are what it looks for by itself
	pub fn has_badge(&self) -> bool {
		self.kind != Kind::Message
	}

	/// takes the badge out of the search field, for a backspace that finds nothing before it to delete
	pub fn search_messages(&mut self, window: &mut Window, cx: &mut Context<Self>) {
		if self.has_badge() {
			self.search_by(Kind::Message, window, cx);
		}
	}

	/// looks for the words of the field in another place, where typing goes on
	fn search_by(&mut self, kind: Kind, window: &mut Window, cx: &mut Context<Self>) {
		let tool = self.tool(cx);
		self.kind = kind;
		let words = self.words.update(cx, |words, cx| {
			words.set_placeholder(Self::placeholder(kind, tool), window, cx);
			words.focus(window, cx);
			words.value()
		});
		if !words.trim().is_empty() {
			self.look_for(Scope::of(kind, &words), cx);
		}
		cx.notify();
	}

	/// the row that the arrow keys go to, starting at the top when nothing is selected, and none in an empty list
	pub fn neighbor(selected: Option<usize>, count: usize, forward: bool) -> Option<usize> {
		let next = match (selected, forward) {
			(None, _) => 0,
			(Some(index), true) => index.saturating_add(1),
			(Some(index), false) => index.saturating_sub(1),
		};
		count.checked_sub(1).map(|last| next.min(last))
	}

	/// the hash of the selected commit
	pub fn selected(&self) -> Option<&str> {
		self.selected.as_deref()
	}

	/// the selected commit itself, and nothing when the list does not hold it
	pub fn selected_commit(&self) -> Option<&Commit> {
		Some(&self.commits.get(self.selected_row()?)?.commit)
	}

	/// where the selected commit stands in the list, and nothing when the list does not hold it
	fn selected_row(&self) -> Option<usize> {
		let selected = self.selected.as_ref()?;
		let mut commits = self.commits.iter();
		commits.position(|listed| listed.commit.hash == *selected)
	}

	fn select_neighbor(&mut self, forward: bool, cx: &mut Context<Self>) {
		if let Some(next) = Self::neighbor(self.selected_row(), self.commits.len(), forward) {
			self.scroll.scroll_to_item(next, ScrollStrategy::Nearest);
			self.select(next, cx);
		}
	}

	fn select(&mut self, index: usize, cx: &mut Context<Self>) {
		// the list can be shorter than when the row was drawn
		if let Some(listed) = self.commits.get(index) {
			self.selected = Some(listed.commit.hash.clone());
			self.show_selected(cx);
			cx.notify();
		}
	}

	/// tells the right side which commit to show, with the names that stand at it now
	fn show_selected(&mut self, cx: &mut Context<Self>) {
		let selected = self.selected.clone();
		let badges = selected.as_deref().map(|commit| self.badges.at(commit));
		let badges = badges.unwrap_or_default().to_vec();
		let revision = self.selected_row().and_then(|row| self.commits[row].commit.revision.clone());
		self.changeset.update(cx, |changeset, cx| changeset.show_revision(selected, revision, badges, cx));
	}

	fn commit_row(
		&self,
		listed: &Listed,
		index: usize,
		window: &Window,
		cx: &mut Context<Self>,
	) -> impl IntoElement + use<> {
		let commit = &listed.commit;
		let avatar = Avatars::square(&commit.email, Self::AVATAR, &self.session, cx);
		let tool = self.tool(cx);
		let theme = cx.theme();
		let references = self.seen.as_ref().and_then(|seen| seen.references.as_ref());
		let spot = Spot::of_commit(commit, references);
		// what is held looks switched off where it was, with words that can still be read
		let is_held = spot.as_ref().is_some_and(|spot| DropPlace::holds(spot, window, cx));
		let selected = self.selected.as_ref() == Some(&commit.hash) && !is_held;
		let signatures = self.session.read(cx).signatures.read(cx);
		let sign = signatures.sign(&commit.hash, selected.then(white), cx);
		let quiet = match selected {
			true => white(),
			false => theme.muted_foreground,
		};
		let lossy = |text: &OsStr| SharedString::from(text.to_string_lossy().into_owned());
		let waiting = self.waiting.get(&commit.hash);
		let waiting = waiting.map(|waiting| Icon::new(waiting.icon()).xsmall().text_color(quiet));
		let names = h_flex()
			// as tall as a badge, which is the tallest thing in it, so that all of it shares one middle
			.h(px(18.))
			.gap_1p5()
			.child(
				div()
					.debug_selector(|| format!("author {index}"))
					.flex_none()
					.max_w(px(160.))
					.truncate()
					.text_size(px(12.))
					.text_color(quiet)
					.child(lossy(&commit.author)),
			)
			.child(Badge::line(self.badges.at(&commit.hash), cx))
			.children(self.marks(commit, index, selected, cx))
			// the room stays the same without a sign, so that the names end in line
			.child(div().flex_none().size_4().children(sign))
			.child(
				div()
					.debug_selector(|| format!("date {index}"))
					.flex_none()
					.text_xs()
					.text_color(quiet)
					.child(When::day(commit.authored, &TimeZone::system())),
			)
			// the room stays the same without an arrow, so that the dates stand in line
			.child(div().flex_none().size_3().children(waiting));
		let subject = h_flex()
			.gap_2()
			.child(
				div()
					.flex_none()
					.font_family(theme.mono_font_family.clone())
					.text_xs()
					.text_color(quiet)
					.debug_selector(|| format!("id {index}"))
					.child(match &commit.revision {
						Some(revision) => {
							let change = revision.change.short();
							let looks = change.looks(if selected { white() } else { theme.blue });
							StyledText::new(change.to_string()).with_highlights(looks)
						}
						None => StyledText::new(String::from(Commit::short(&commit.hash))),
					}),
			)
			.child(div().debug_selector(|| format!("subject {index}")).flex_1().truncate().child(commit.words()));
		let node = Node::of(commit, self.seen.as_ref().and_then(Seen::current));
		let graph = listed.graph.clone().map(|graph| GraphCell::render(graph, node, selected, tool, cx));
		let (in_menu, session) = (commit.clone(), self.session.clone());
		let (dragged, takes) = match spot {
			None => (Dragged::Commit(commit.clone()), None),
			Some(spot) => {
				let session = self.session.downgrade();
				let (target, outline) = (Target::Spot(spot.clone()), Some(Outline::Square));
				let takes = DropPlace { target, outline, rebase_waits: false, session: session.clone() };
				(Dragged::InJj(Carried { spot, session }), Some(takes))
			}
		};
		h_flex()
			.id(index)
			.on_drag(dragged, |dragged, place, window, cx| cx.new(|cx| dragged.held_at(place, window, cx)))
			.debug_selector(|| format!("commit {index}"))
			.role(Role::ListItem)
			.aria_label(SharedString::from(commit.words()))
			.h(px(Self::ROW))
			.w_full()
			// the graph brings room of its own, and text alone stands in line with the heading
			.map(|row| match graph {
				Some(_) => row.pl_1(),
				None => row.pl_3(),
			})
			.pr_2()
			.gap_1()
			.border_b_1()
			.when(selected, |row| row.bg(rgb(Gooey::SELECTED)).text_color(white()))
			.when(!selected, |row| {
				let is_conflicted = commit.revision.as_ref().is_some_and(|revision| revision.is_conflicted);
				let row = row.border_color(theme.border).when(is_conflicted, |row| row.bg(theme.danger.opacity(0.15)));
				row.hover(|row| row.bg(Gooey::hovered(cx)))
			})
			.when(is_held, |row| row.bg(theme.muted).text_color(theme.muted_foreground))
			.on_click(cx.listener(move |this, _, window, cx| {
				this.focus.focus(window, cx);
				this.select(index, cx);
			}))
			.children(graph)
			.child(div().flex_none().when(is_held, |avatar| avatar.opacity(0.5)).child(avatar))
			// what stands above the name comes from below it, so that the second line stays where it is
			.child(v_flex().flex_1().min_w_0().pl_1().pt(px(5.)).child(names).child(subject))
			.map(|row| match takes {
				Some(takes) => takes.on(row, cx),
				None => row,
			})
			.map(|row| {
				RowMenu::new(row, in_menu.hash.clone(), Outline::Square, move |menu, _, cx| {
					CommitMenu::filled(menu, &in_menu, &session, cx)
				})
			})
	}

	fn scroll_by(&self, step: Pixels) {
		let list = self.scroll.0.borrow().base_handle.clone();
		list.set_offset(EdgeScroll::moved(list.offset(), list.max_offset(), step));
	}

	/// what jj says of a change beside its words: that it can't be changed, has a conflict or several versions
	fn marks(&self, commit: &Commit, index: usize, selected: bool, cx: &App) -> Option<impl IntoElement + use<>> {
		let revision = commit.revision.as_ref()?;
		let theme = cx.theme();
		let (quiet, loud) = match selected {
			true => (white(), white()),
			false => (theme.muted_foreground, theme.danger),
		};
		let sign = |name: &'static str, icon: IconName, color: Hsla, words: String| {
			div()
				.id(name)
				.debug_selector(|| format!("{name} {index}"))
				.flex_none()
				.tooltip(OpenMenu::hint(words))
				.child(Icon::new(icon).xsmall().text_color(color))
		};
		let trunk = self.seen.as_ref().and_then(|seen| seen.references.as_ref()?.trunk());
		let lock =
			revision.immutable.map(|immutable: Immutable| sign("lock", IconName::Lock, quiet, immutable.reason(trunk)));
		let warns = [
			(revision.is_divergent(), "divergent", "This change has more than one version"),
			(revision.is_conflicted, "conflict", "This change has a conflict"),
		];
		let warns = warns.into_iter().filter(|(is_so, ..)| *is_so);
		let warns = warns.map(|(_, name, words)| sign(name, IconName::TriangleAlert, loud, String::from(words)));
		let word = match (revision.is_hidden, revision.is_divergent()) {
			(true, _) => Some(("Hidden", quiet)),
			(_, true) => Some(("Divergent", loud)),
			_ => None,
		};
		let word = word.map(|(word, color)| div().flex_none().text_xs().text_color(color).child(word));
		Some(h_flex().flex_none().gap_1().children(word).children(warns).children(lock))
	}

	/// which commits the list holds, in words, and how many bytes of them are the name of what it was picked by
	fn title_and_name(&self, cx: &App) -> (String, usize) {
		match &self.scope {
			Scope::Found(search) if self.is_similar => {
				let title = Query::new(search.words().unwrap_or_default()).similar();
				let length = title.len();
				(title, length)
			}
			// my settings can have a text of their own for the log, which is none of the revsets
			Scope::Everything if let Some(revsets) = &self.session.read(cx).revsets => {
				let title = match revsets.default() {
					Some(revset) => String::from(revset.label()),
					None => String::from("Log from Your jj Settings"),
				};
				let length = title.len();
				(title, length)
			}
			scope => scope.title(self.tool(cx)),
		}
	}

	#[cfg(test)]
	pub fn title(&self, cx: &App) -> String {
		self.title_and_name(cx).0
	}

	/// how many of the changes that are listed so far have a conflict
	fn in_conflict(&self) -> usize {
		let revisions = self.commits.iter().filter_map(|listed| listed.commit.revision.as_ref());
		revisions.filter(|revision| revision.is_conflicted).count()
	}

	/// which commits the list holds, with the way back to all of them
	fn heading(&self, cx: &Context<Self>) -> impl IntoElement + use<> {
		let theme = cx.theme();
		let (title, name) = self.title_and_name(cx);
		let icon = match (&self.scope, self.tool(cx)) {
			(Scope::Branch { name, .. }, _) if name.as_bytes().starts_with(b"refs/tags/") => IconName::Tag,
			(Scope::Branch { .. }, Tool::Git) => IconName::GitBranch,
			(Scope::Branch { .. }, Tool::Jj) => IconName::Bookmark,
			(Scope::Revset { .. }, _) => IconName::List,
			_ => IconName::GitCommitHorizontal,
		};
		let quiet = HighlightStyle {
			color: Some(theme.muted_foreground),
			font_weight: Some(FontWeight::NORMAL),
			..HighlightStyle::default()
		};
		// what the branch follows is said more quietly than its own name
		let quiet = (name < title.len()).then_some((name..title.len(), quiet));
		let reading =
			self.pages.asked.then(|| div().flex_none().text_xs().text_color(theme.muted_foreground).child("Loading\u{2026}"));
		let in_conflict = (self.in_conflict() > 0).then(|| {
			let words = Changeset::counted(self.in_conflict(), "change in conflict", "changes in conflict");
			h_flex()
				.debug_selector(|| String::from("changes in conflict"))
				.flex_none()
				.gap_1()
				.text_sm()
				.text_color(theme.danger)
				.child(Icon::new(IconName::TriangleAlert).xsmall())
				.child(Text::new("in-conflict".into(), words.into()))
		});
		// the way back from a branch is the history in the sidebar
		let show_all = self.scope.is_search().then(|| {
			Button::new("show-all")
				.label("Show All")
				.small()
				.on_click(cx.listener(|this, _, window, cx| this.show_unsearched(Scope::Everything, window, cx)))
		});
		h_flex()
			.flex_none()
			.h(px(32.))
			.px_3()
			.gap_2()
			.border_b_1()
			.border_color(theme.border)
			.child(Icon::new(icon).small())
			.child(
				div()
					.debug_selector(|| String::from("history heading"))
					.flex_1()
					.truncate()
					.font_weight(FontWeight::MEDIUM)
					.child(StyledText::new(title).with_highlights(quiet)),
			)
			.children(in_conflict)
			.children(reading)
			.children(self.waiting(cx))
			.children(show_all)
	}

	/// what waits for a decision, with the way to its screen
	fn waiting(&self, cx: &Context<Self>) -> Vec<Button> {
		let about = self.commits.iter().filter_map(|listed| {
			let revision = listed.commit.revision.as_ref().filter(|revision| revision.is_divergent())?;
			Some(&revision.change.letters)
		});
		let changes = about.collect::<BTreeSet<_>>();
		let references = self.seen.as_ref().and_then(|seen| seen.references.as_ref());
		let bookmarks = references.iter().flat_map(|references| &references.branches);
		let bookmarks = bookmarks.filter(|bookmark| bookmark.also_at.is_some()).collect::<Vec<_>>();
		let changes = changes.first().map(|letters| {
			let words = match changes.len() {
				1 => String::from("1 divergent change"),
				count => format!("{count} divergent changes"),
			};
			(words, jj::About::Divergent(String::from(*letters)))
		});
		let bookmarks = bookmarks.first().map(|first| {
			let words = match bookmarks.len() {
				1 => String::from("1 bookmark in conflict"),
				count => format!("{count} bookmarks in conflict"),
			};
			(words, jj::About::Bookmark(first.name.clone()))
		});
		let mut left_behind = self.session.read(cx).left_behind().iter().filter_map(|about| {
			let words = match about {
				jj::About::Stranded(stranded) => {
					let name = stranded.name.to_string_lossy();
					match stranded.cause {
						jj::Cause::Rewritten => format!("{name} was rewritten"),
						jj::Cause::Merged => format!("{name} was merged"),
						jj::Cause::LeftBehind => match stranded.changes.len() {
							1 => String::from("1 change stayed behind"),
							count => format!("{count} changes stayed behind"),
						},
					}
				}
				jj::About::Twice { .. } => String::from("The same edits twice"),
				jj::About::Divergent(_) | jj::About::Bookmark(_) => return None,
			};
			Some((words, about.clone()))
		});
		// the newest one, which is enough for a narrow heading, and the next one comes once that is decided
		let waiting = changes.into_iter().chain(bookmarks).chain(left_behind.next_back()).enumerate();
		let buttons = waiting.map(|(place, (words, about))| {
			Button::new(("waiting", place))
				.debug_selector(|| words.clone())
				.icon(Icon::new(IconName::TriangleAlert).text_color(cx.theme().danger))
				.label(words)
				.ghost()
				.xsmall()
				.text_color(cx.theme().danger)
				.on_click(cx.listener(move |this, _, _, cx| {
					this.session.update(cx, |_, cx| cx.emit(ScreenWanted(Topic::Repair(about.clone()))));
				}))
		});
		buttons.collect()
	}

	/// the search field for the toolbar, where the magnifier, or the badge in its place, opens the
	/// choice of what its words are looked for in
	pub fn search_field(this: &Entity<Self>, cx: &App) -> Input {
		let (view, history) = (this.downgrade(), this.read(cx));
		let (chosen, tool) = (history.kind, history.tool(cx));
		let badge = history.has_badge().then(|| {
			let (kind, name) = (BadgeKind::Remote, chosen.short_label(tool).into());
			Badge { kind, name }.render(cx).flex_none()
		});
		let kinds = Button::new("search-kind")
			.map(|button| match badge {
				Some(badge) => button.child(badge),
				None => button
					.icon(IconName::Search)
					// a child widens the button, where the arrow that the button brings is cut off beside an icon
					.child(Icon::new(IconName::ChevronDown).xsmall()),
			})
			.custom(Gooey::quiet(cx))
			.xsmall()
			.dropdown_menu(move |menu, _, _| {
				Kind::ALL.into_iter().fold(menu, |menu, kind| {
					let view = view.clone();
					let item = PopupMenuItem::new(kind.label(tool)).checked(kind == chosen);
					menu.item(item.on_click(move |_, window, cx| {
						// the history may be gone by the time the menu is clicked
						view.update(cx, |this, cx| this.search_by(kind, window, cx)).ok();
					}))
				})
			});
		// the lines of a field are taller, and so would the badge be
		let prefix = div().line_height(px(16.)).child(kinds);
		Input::new(&history.words).small().prefix(prefix).cleanable(true)
	}

	fn list(&self, cx: &Context<Self>) -> impl IntoElement + use<> {
		let theme = cx.theme();
		let message = |text: String, color: Hsla| {
			let text = Text::new("message".into(), text.into());
			div().p_3().text_color(color).child(text)
		};
		let failure = self.failure.as_ref().map(|error| {
			let revset = self.revset(cx).and_then(|name| self.session.read(cx).revsets.as_ref()?.find(name));
			// what the settings of a repository say is not the app's to write
			let edit = revset.filter(|revset| revset.is_mine || revset.name.is_none()).map(|revset| {
				let name = revset.name.clone();
				let edit = Button::new("edit-revset").debug_selector(|| String::from("edit revset")).label("Edit\u{2026}");
				let edit = edit.small().on_click(cx.listener(move |_, _, _, cx| cx.emit(RevsetWanted(name.clone()))));
				h_flex().px_3().pb_3().child(edit)
			});
			let failed = message(error.to_string(), theme.danger).when(revset.is_some(), |message| {
				// jj points at a place in the text by signs that stand below it
				message.font_family(theme.mono_font_family.clone()).text_sm()
			});
			v_flex().flex_none().child(failed).children(edit)
		});
		let content = if !self.commits.is_empty() {
			let rows = cx.processor(|this: &mut Self, range: Range<usize>, window: &mut Window, cx: &mut Context<Self>| {
				this.read_on(range.end, cx);
				// the list can be shorter than when the rows were asked for
				let commits = this.commits.iter().enumerate();
				let commits = commits.skip(range.start).take(range.len());
				// a list draws its first row alone to measure it, also where that one is out of sight
				if range.len() > 1 || this.commits.len() == 1 {
					// what i called off comes back once i scroll, and not with whatever else draws the rows again
					if this.in_sight != range {
						this.in_sight = range.clone();
						Session::ask_again(&this.session, cx);
					}
					let in_sight = commits.clone().map(|(_, listed)| &listed.commit.hash);
					let signatures = this.session.read(cx).signatures.clone();
					signatures.update(cx, |signatures, cx| signatures.look_at(in_sight, cx));
				}
				commits.map(|(index, listed)| this.commit_row(listed, index, window, cx)).collect::<Vec<_>>()
			});
			let count = Gooey::with_room(self.commits.len(), Self::ROW);
			let rows = uniform_list("commits", count, rows).track_scroll(&self.scroll).size_full();
			ScrollBounce::new("bounce", &self.scroll, rows).into_any_element()
		} else if self.failure.is_some() {
			div().into_any_element()
		} else if !self.pages.ended {
			message(String::from("Loading history\u{2026}"), theme.muted_foreground).into_any_element()
		} else if self.scope == Scope::Everything && self.tool(cx) == Tool::Git {
			message(String::from("No commits yet"), theme.muted_foreground).into_any_element()
		} else {
			let nothing = match self.tool(cx) {
				Tool::Git => "No commits found",
				Tool::Jj => "No changes found",
			};
			message(String::from(nothing), theme.muted_foreground).into_any_element()
		};
		let list = div()
			.id("commit-list")
			.key_context("History")
			.track_focus(&self.focus)
			.on_action(cx.listener(|this, _: &SelectNext, _, cx| this.select_neighbor(true, cx)))
			.on_action(cx.listener(|this, _: &SelectPrevious, _, cx| this.select_neighbor(false, cx)))
			.on_action(cx.listener(|this, _: &Copy, window, cx| {
				let marked = TextSelection::selected_text(window, cx);
				let listed = this.selected_row().and_then(|row| this.commits.get(row));
				let change = listed.and_then(|listed| listed.commit.revision.as_ref()).map(|revision| &revision.change);
				match change.map(ToString::to_string).or(this.selected.clone()) {
					Some(id) if marked.trim_matches('\n').is_empty() => cx.write_to_clipboard(ClipboardItem::new_string(id)),
					// marked text is meant before the commit, and the window is what copies it
					_ => cx.propagate(),
				}
			}))
			// only a change of jj can be dropped in the list itself
			.when(self.tool(cx) == Tool::Jj, |list| {
				let scrolls = cx.listener(|this, moved: &DragMoveEvent<Dragged>, _, cx| {
					EdgeScroll::follow(this, moved, |this| &mut this.edge, Self::scroll_by, cx);
				});
				list.on_drag_move(scrolls).on_drag_move(DropPlace::moved)
			})
			.relative()
			.flex_1()
			.min_h_0()
			.child(content)
			.vertical_scrollbar(&self.scroll);
		v_flex().size_full().border_r_1().border_color(theme.border).child(self.heading(cx)).children(failure).child(list)
	}
}

impl Render for History {
	fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
		h_resizable("history")
			.with_state(&self.split)
			.child(resizable_panel().size(px(460.)).size_range(Gooey::LIST).child(self.list(cx)))
			.child(resizable_panel().size_range(Gooey::DETAILS).child(self.changeset.clone()))
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{
			Badge, BadgeKind, Badges, Changeset, Copy, Gooey, History, Kind, Pages, Refreshed, Repository, Scope, Seen,
			Session, When,
		},
		crate::{
			command::{Effect, Invocation},
			git::Allowed,
			sandbox::{Random, Sandbox},
			ui::{describe_area::DescribeArea, signatures::Signatures},
			vcs::{ChangeId, Commit, Failure, Head, References, Search, Tool, Workspace},
		},
		gpui::{
			App, AppContext, Context, Entity, FontWeight, Modifiers, TestAppContext, VisualTestContext, Window, point, px,
			size, white,
		},
		gpui_component::{Root, input::InputEvent},
		jiff::tz::TimeZone,
		std::{
			cell::Cell,
			ffi::{OsStr, OsString},
			fs,
			path::{Path, PathBuf},
			rc::Rc,
			slice, thread,
			time::{Duration, Instant},
		},
	};

	impl History {
		pub fn describe_area(&self, cx: &App) -> Option<Entity<DescribeArea>> {
			self.changeset.read(cx).describe_area()
		}

		pub fn search_committers(&mut self, window: &mut Window, cx: &mut Context<Self>) {
			self.search_by(Kind::Committer, window, cx);
		}

		/// the commit that is selected in the list, once the list holds it, and the one whose tree shows
		pub fn on_screen(&self, cx: &App) -> (Option<&str>, Option<String>) {
			let row = self.selected_row().map(|row| &self.commits[row].commit.hash[..]);
			(row, self.changeset.read(cx).commit_of_tree(cx))
		}

		pub fn changeset(&self) -> &Entity<Changeset> {
			&self.changeset
		}

		pub fn show_tree(&self, window: &mut Window, cx: &mut App) {
			self.changeset.update(cx, |changeset, cx| changeset.show_tree(window, cx));
		}
	}

	impl Scope {
		/// the first part of what a scope lists in a repository of a sandbox
		fn first(&self, sandbox: &Sandbox, folder: &Path) -> Vec<Commit> {
			smol::block_on(self.part(&sandbox.open(folder).into(), 0, Pages::SIZE)).expect("the list is readable")
		}
	}

	impl History {
		pub fn signatures(this: &Entity<Self>, cx: &VisualTestContext) -> Entity<Signatures> {
			this.read_with(cx, |this, cx| this.session.read(cx).signatures.clone())
		}

		/// the history of a repository in a window of its own, with what the app sets up for its looks
		pub fn in_window(sandbox: &Sandbox, folder: &Path, app: &mut TestAppContext) -> (Entity<Self>, VisualTestContext) {
			Self::in_window_of(sandbox.open(folder).into(), app)
		}

		fn in_window_of(repository: Repository, app: &mut TestAppContext) -> (Entity<Self>, VisualTestContext) {
			app.update(|cx| {
				gpui_component::init(cx);
				Gooey::apply_theme(cx);
			});
			let mut view = None;
			let (_, cx) = app.add_window_view(|window, cx| {
				let session = cx.new(|cx| Session::new(repository, cx));
				let history = view.insert(cx.new(|cx| Self::new(session, window, cx)));
				Root::new(history.clone(), window, cx)
			});
			let (view, mut cx) = (view.expect("a view"), cx.clone());
			cx.simulate_resize(size(px(1000.), px(700.)));
			Self::until(&view, &mut cx, |history, cx| history.session.read(cx).references.ready().is_some());
			cx.update(|window, cx| {
				view.update(cx, |history, cx| history.set_visible(true, window, cx));
			});
			Self::read(&view, &mut cx);
			(view, cx)
		}

		fn until(view: &Entity<Self>, cx: &mut VisualTestContext, is_done: impl Fn(&Self, &App) -> bool) {
			let began = Instant::now();
			while !{
				cx.run_until_parked();
				view.read_with(cx, |history, cx| is_done(history, cx))
			} {
				assert!(began.elapsed() < Duration::from_secs(20), "it never ended");
				thread::sleep(Duration::from_millis(5));
			}
		}

		/// the heading and the commits once nothing is on its way anymore
		fn read(view: &Entity<Self>, cx: &mut VisualTestContext) -> (String, Vec<String>) {
			Self::until(view, cx, |history, _| !history.pages.asked);
			view.read_with(cx, |history, cx| {
				let commits = history.commits.iter();
				let commits = commits.map(|listed| listed.commit.hash.clone());
				(history.title(cx), commits.collect())
			})
		}

		fn picked(view: &Entity<Self>, name: Option<&str>, cx: &mut VisualTestContext) -> (String, Vec<String>) {
			cx.update(|window, cx| {
				let name = name.map(OsStr::new);
				view.update(cx, |history, cx| history.show_branch(name, window, cx));
			});
			Self::read(view, cx)
		}

		/// reads the repository again, as after every change
		fn refreshed(view: &Entity<Self>, cx: &mut VisualTestContext) -> (String, Vec<String>) {
			let refreshed = Rc::new(Cell::new(false));
			let session = view.read_with(cx, |history, _| history.session.clone());
			let heard = refreshed.clone();
			let _listening = cx.update(|_, cx| cx.subscribe(&session, move |_, _: &Refreshed, _| heard.set(true)));
			session.update(cx, |session, cx| session.refresh(cx));
			Self::until(view, cx, |_, _| refreshed.get());
			Self::read(view, cx)
		}
	}

	impl Sandbox {
		/// the commits that lead to some names, in the order of the list
		fn leading_to(&self, folder: &Path, names: &[&'static str]) -> Vec<String> {
			let list = [&["rev-list", "--topo-order"], names].concat();
			let list = self.text(folder, &list);
			list.lines().map(String::from).collect()
		}
	}

	#[test]
	fn seen_test_change_without_a_name_rewritten_in_terminal_shows() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("beside");
		sandbox.jj_commit(&folder, "one");
		sandbox.jj(&folder, &["new", "--no-edit", "--message=beside", "@-"]);
		let old = sandbox.jj_id(&folder, "subject(beside)");
		let current = sandbox.jj_id(&folder, "@");
		let mut app = TestAppContext::single();
		let (view, mut cx) = History::in_window_of(sandbox.open_jj(&folder).into(), &mut app);
		let (heading, commits) = History::read(&view, &mut cx);
		assert_eq!(heading, "Default Log");
		assert!(commits.contains(&old) && commits.contains(&current));
		sandbox.jj(&folder, &["describe", "subject(beside)", "--message=other"]);
		let new = sandbox.jj_id(&folder, "subject(other)");
		let (_, commits) = History::refreshed(&view, &mut cx);
		assert!(commits.contains(&new) && !commits.contains(&old), "{commits:?}");
		// nothing else has moved
		assert_eq!(sandbox.jj_id(&folder, "@"), current);
	}

	#[test]
	fn arrived_test_selected_change_stays_when_it_gets_another_commit() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("stays");
		for message in ["one", "two", "three"] {
			sandbox.jj_commit(&folder, message);
		}
		let mut app = TestAppContext::single();
		let (view, mut cx) = History::in_window_of(sandbox.open_jj(&folder).into(), &mut app);
		let old = sandbox.jj_id(&folder, "subject(two)");
		let row = History::read(&view, &mut cx).1.iter().position(|hash| *hash == old).expect("a row");
		view.update(&mut cx, |history, cx| history.select(row, cx));
		let change = sandbox.jj_change(&folder, "subject(two)");
		sandbox.jj(&folder, &["describe", "subject(two)", "--message=2"]);
		History::refreshed(&view, &mut cx);
		let new = sandbox.jj_id(&folder, "subject(2)");
		assert_ne!(old, new);
		view.read_with(&cx, |history, cx| assert_eq!(history.on_screen(cx).0, Some(&*new)));
		// its keys copy the id that stays the same too
		cx.dispatch_action(Copy);
		let copied = cx.read_from_clipboard().and_then(|copied| copied.text());
		assert_eq!(copied, Some(change));
		// one that is gone leaves the newest
		sandbox.jj(&folder, &["abandon", "subject(2)"]);
		let (_, commits) = History::refreshed(&view, &mut cx);
		view.read_with(&cx, |history, _| assert_eq!(history.selected(), Some(&*commits[0])));
	}

	#[test]
	fn commit_row_test_change_id_comes_first_with_its_unique_letters_bold() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("ids");
		sandbox.jj_commit(&folder, "one");
		let mut app = TestAppContext::single();
		let (_view, cx) = History::in_window_of(sandbox.open_jj(&folder).into(), &mut app);
		let mut bounds = {
			let mut cx = cx.clone();
			move |selector: &'static str| cx.debug_bounds(selector).expect(selector)
		};
		assert!(bounds("id 1").right() < bounds("subject 1").left());
		let change = ChangeId { letters: String::from("kxqzmpvrnwlytosu"), unique: 2, offset: Some(1) };
		let looks = change.short().looks(white());
		assert_eq!(change.short().to_string(), "kxqzmpvr/1");
		assert!(matches!(&looks, [(range, look)] if *range == (0..2) && look.font_weight == Some(FontWeight::BOLD)));
	}

	#[test]
	fn line_test_current_change_has_its_sign_in_the_middle() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("sign");
		sandbox.jj_commit(&folder, "one");
		let mut app = TestAppContext::single();
		let (_view, mut cx) = History::in_window_of(sandbox.open_jj(&folder).into(), &mut app);
		let mut bounds = |selector: &'static str| cx.debug_bounds(selector).expect(selector);
		let (row, disc, sign) = (bounds("commit 0"), bounds("current change"), bounds("current sign"));
		assert_eq!(disc.center(), sign.center());
		assert_eq!((disc.size, sign.size), (size(px(14.), px(14.)), size(px(10.), px(10.))));
		// the first lane is twelve wide, and its line runs through the middle
		assert_eq!(disc.center().x, bounds("graph Current").left() + px(6.));
		// the line below the row takes one pixel
		assert!((disc.center().y - row.center().y).abs() <= px(0.5), "{disc:?} in {row:?}");
	}

	#[test]
	fn marks_test_lock_conflict_and_divergent_stand_in_the_rows_they_belong_to() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("marks");
		let merge = sandbox.jj_conflict(&folder);
		let mut app = TestAppContext::single();
		let (view, mut cx) = History::in_window_of(sandbox.open_jj(&folder).into(), &mut app);
		let commits = History::read(&view, &mut cx).1;
		let mut rows = |name: &str| {
			let rows = (0..commits.len()).filter(|row| cx.debug_bounds(format!("{name} {row}").leak()).is_some());
			rows.map(|row| commits[row].clone()).collect::<Vec<_>>()
		};
		assert_eq!(rows("conflict"), [merge]);
		assert_eq!(rows("lock"), ["0".repeat(40)]);
		assert_eq!(rows("divergent"), [""; 0]);
		sandbox.jj_divergent(&folder);
		let commits = History::refreshed(&view, &mut cx).1;
		cx.run_until_parked();
		let divergent = (0..commits.len()).filter(|row| cx.debug_bounds(format!("divergent {row}").leak()).is_some());
		assert_eq!(divergent.count(), 2);
	}

	#[test]
	fn badges_test_bookmark_of_a_remote_shows_where_it_differs_and_a_conflict_at_every_place() {
		let sandbox = Sandbox::new();
		let (folder, elsewhere) = sandbox.jj_clone();
		let mut app = TestAppContext::single();
		let (view, mut cx) = History::in_window_of(sandbox.open_jj(&folder).into(), &mut app);
		let drawn = |commit: &str, cx: &VisualTestContext| view.read_with(cx, |history, _| history.badges.drawn(commit));
		let main = sandbox.jj_id(&folder, "main");
		// the three others are not followed here, so they stand for themselves
		assert_eq!(drawn(&main, &cx), ["B main", "R alike@origin", "R theirs@origin", "R topic@origin"]);
		view.read_with(&cx, |history, _| assert!(history.waiting.is_empty()));
		sandbox.jj_commit(&folder, "here");
		sandbox.jj(&folder, &["bookmark", "move", "main", "--to=@-"]);
		let here = sandbox.jj_id(&folder, "main");
		History::refreshed(&view, &mut cx);
		assert_eq!(drawn(&here, &cx), ["B main"]);
		assert!(drawn(&main, &cx).contains(&String::from("R main@origin")));
		// what no remote has yet waits to be pushed
		view.read_with(&cx, |history, _| assert_eq!(history.waiting.keys().collect::<Vec<_>>(), [&here]));
		let (heading, commits) = History::picked(&view, Some("refs/heads/main"), &mut cx);
		assert_eq!((heading.as_str(), &commits[0]), ("main \u{203a} main@origin", &here));
		assert_eq!(History::picked(&view, Some("refs/remotes/origin/theirs"), &mut cx).0, "theirs@origin");
		History::picked(&view, None, &mut cx);
		sandbox.commit(&elsewhere, "there", "1\n");
		sandbox.git(&elsewhere, &["push", "--quiet", "origin", "main"]);
		sandbox.jj(&folder, &["git", "fetch"]);
		History::refreshed(&view, &mut cx);
		let there = sandbox.jj_id(&folder, "main@origin");
		assert_eq!(drawn(&here, &cx), ["B main??"]);
		assert_eq!(drawn(&there, &cx), ["B main??", "R main@origin"]);
	}

	#[test]
	fn title_test_every_list_in_the_words_of_jj() {
		for (scope, heading) in [
			(Scope::Everything, "Default Log"),
			(Scope::of(Kind::Message, "fix"), "Description: fix"),
			(Scope::of(Kind::Author, "ada"), "Author: ada"),
			(Scope::of(Kind::Committer, "ada"), "Committer: ada"),
			(Scope::of(Kind::Hash, "KXQZ/0"), "Change or Commit ID: kxqz/0"),
			(Scope::of(Kind::File, "a/b c"), "File: a/b c"),
		] {
			assert_eq!(scope.title(Tool::Jj), (String::from(heading), heading.len()));
		}
		let menu = Kind::ALL.map(|kind| kind.label(Tool::Jj));
		assert_eq!(menu, ["Description", "Author", "Committer", "Change or Commit ID", "File"]);
	}

	#[test]
	fn show_branch_test_only_what_leads_to_it_and_to_what_it_follows_until_it_is_gone() {
		let sandbox = Sandbox::new();
		let (folder, elsewhere) = sandbox.with_remote("picked");
		sandbox.git(&folder, &["tag", "v1"]);
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "topic/side"]);
		sandbox.commit(&folder, "side", "1\n");
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		sandbox.commit(&folder, "mine", "1\n");
		sandbox.pushed_from(&elsewhere, "theirs", "1\n");
		sandbox.git(&folder, &["fetch", "--quiet"]);
		let everything = sandbox.leading_to(&folder, &["--all"]);
		assert_eq!(everything.len(), 4);
		let mut app = TestAppContext::single();
		let (view, mut cx) = History::in_window(&sandbox, &folder, &mut app);
		let all = String::from("All Branches and Tags");
		assert_eq!(History::read(&view, &mut cx).1.len(), 4);
		for (name, heading, names) in [
			// the oldest commit is in every list after this one, and stays selected in none of them
			("refs/tags/v1", "v1", &["v1"][..]),
			("refs/heads/main", "main \u{203a} origin/main", &["main", "origin/main"]),
			("refs/heads/topic/side", "topic/side", &["topic/side"]),
			("refs/remotes/origin/main", "origin/main", &["origin/main"]),
		] {
			let (heading, commits) = (String::from(heading), sandbox.leading_to(&folder, names));
			let newest = commits.first().cloned();
			let expected = (heading, commits);
			assert_eq!(History::picked(&view, Some(name), &mut cx), expected);
			view.read_with(&cx, |history, _| {
				assert_eq!(history.branch(), Some(OsStr::new(name)));
				assert_eq!(history.selected, newest, "{name}");
				assert!(history.commits.iter().all(|listed| listed.graph.is_some()));
			});
			// a refresh keeps the choice
			assert_eq!(History::refreshed(&view, &mut cx), expected, "{name}");
		}
		// a commit on another branch is none of its business, and one of its own shows
		History::picked(&view, Some("refs/heads/topic/side"), &mut cx);
		sandbox.commit(&folder, "mine", "2\n");
		let side = sandbox.leading_to(&folder, &["topic/side"]);
		assert_eq!(History::refreshed(&view, &mut cx).1, side);
		sandbox.git(&folder, &["checkout", "--quiet", "topic/side"]);
		sandbox.commit(&folder, "side", "2\n");
		let side = sandbox.leading_to(&folder, &["topic/side"]);
		assert_eq!(side.len(), 3);
		assert_eq!(History::refreshed(&view, &mut cx).1, side);
		// gone, and then everything shows, without the commits that nothing leads to anymore
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		sandbox.git(&folder, &["branch", "--quiet", "-D", "topic/side"]);
		let (heading, commits) = History::refreshed(&view, &mut cx);
		assert_eq!((heading, commits.len()), (all.clone(), 4));
		// what is followed is gone, and the branch stays
		History::picked(&view, Some("refs/heads/main"), &mut cx);
		sandbox.git(&folder, &["update-ref", "-d", "refs/remotes/origin/main"]);
		let main = (String::from("main"), sandbox.leading_to(&folder, &["main"]));
		assert_eq!(History::refreshed(&view, &mut cx), main);
		assert_eq!(History::picked(&view, None, &mut cx).0, all);
		// a commit that is checked out by itself has a row too, for as long as it is
		sandbox.git(&folder, &["checkout", "--quiet", "--detach", "v1"]);
		History::refreshed(&view, &mut cx);
		let commit = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		let detached = (String::from(&commit[..8]), vec![commit.clone()]);
		let picked = History::picked(&view, Some(&commit), &mut cx);
		assert_eq!(picked, detached);
		assert_eq!(History::refreshed(&view, &mut cx), detached);
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		assert_eq!(History::refreshed(&view, &mut cx).0, all);
	}

	#[test]
	fn leave_test_branch_that_is_back_before_git_was_read_anew_is_in_the_whole_history_again() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("left");
		let everything = sandbox.leading_to(&folder, &["--all"]);
		let newest = sandbox.text(&folder, &["rev-parse", "other"]);
		// a name that no list shows keeps the commit, as what the app keeps for an undo does
		sandbox.git(&folder, &["update-ref", "refs/kept/other", "other"]);
		let mut app = TestAppContext::single();
		let (view, mut cx) = History::in_window(&sandbox, &folder, &mut app);
		let all = String::from("All Branches and Tags");
		let leave = |name: &str, cx: &mut VisualTestContext| {
			view.update(cx, |history, cx| history.leave(OsStr::new(name), cx));
			History::read(&view, cx)
		};
		let of_other = History::picked(&view, Some("refs/heads/other"), &mut cx);
		assert_eq!(of_other, (String::from("other"), everything.clone()));
		// another branch that goes is none of the business of this one
		assert_eq!(leave("refs/heads/main", &mut cx), of_other);
		assert_eq!(leave("refs/tags/other", &mut cx), of_other);
		sandbox.git(&folder, &["branch", "--quiet", "-D", "other"]);
		let (heading, commits) = leave("refs/heads/other", &mut cx);
		assert_eq!(heading, all);
		assert_eq!(commits, everything[1..], "nothing leads to {newest} now");
		// back before git was read anew, so what it says then is what the session knew all along
		sandbox.git(&folder, &["branch", "--quiet", "other", "refs/kept/other"]);
		assert_eq!(History::refreshed(&view, &mut cx), (all, everything));
	}

	#[test]
	fn leave_test_commit_selected_far_down_the_list_stays_selected_in_sight_and_out_of_it() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("far down");
		// more commits than a first part holds, so that a list which starts over has lost the row
		let far = Pages::FIRST + 100;
		let commits = (0..far + 100)
			.map(|number| format!("commit refs/heads/main\ncommitter A <a@example.org> {number} +0000\ndata 1\nx\n"))
			.collect::<String>();
		let import = Invocation::git(Effect::Writes, &folder, &["fast-import", "--quiet"]);
		assert!(sandbox.run(import.input(commits.into_bytes())).succeeded());
		let everything = sandbox.leading_to(&folder, &["main"]);
		let mut app = TestAppContext::single();
		let (view, mut cx) = History::in_window(&sandbox, &folder, &mut app);
		let all = String::from("All Branches and Tags");
		for in_sight in [true, false] {
			// a branch that main leads to as well, as one that was merged, so every commit of it stays
			sandbox.git(&folder, &["branch", "other"]);
			History::refreshed(&view, &mut cx);
			let of_other = History::picked(&view, Some("refs/heads/other"), &mut cx);
			assert_eq!(of_other, (String::from("other"), everything.clone()));
			view.update(&mut cx, |history, cx| history.select(far, cx));
			sandbox.git(&folder, &["branch", "--quiet", "-D", "other"]);
			cx.update(|window, cx| {
				view.update(cx, |history, cx| {
					if !in_sight {
						history.set_visible(false, window, cx);
					}
					history.leave(OsStr::new("refs/heads/other"), cx);
					if !in_sight {
						history.set_visible(true, window, cx);
					}
				});
			});
			// git is not read anew here, as where an undo or a slow status keeps the answer away
			let read = History::read(&view, &mut cx);
			assert_eq!(read, (all.clone(), everything.clone()), "{in_sight}");
			view.read_with(&cx, |history, _| {
				assert_eq!(history.selected(), Some(&everything[far][..]), "{in_sight}");
				assert_eq!(history.selected_row(), Some(far), "{in_sight}");
			});
		}
	}

	#[test]
	fn show_branch_test_tree_shows_the_files_of_the_newest_commit_of_whatever_is_picked() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("trees");
		sandbox.git(&folder, &["tag", "v1"]);
		sandbox.commit(&folder, "file", "3\n");
		let mut app = TestAppContext::single();
		let (view, mut cx) = History::in_window(&sandbox, &folder, &mut app);
		History::picked(&view, Some("refs/heads/other"), &mut cx);
		cx.update(|window, cx| view.update(cx, |history, cx| history.show_tree(window, cx)));
		for name in ["refs/heads/other", "refs/tags/v1", "refs/heads/main"] {
			History::picked(&view, Some(name), &mut cx);
			let newest = sandbox.leading_to(&folder, &["--max-count=1", name]).remove(0);
			let on_screen = view.read_with(&cx, |history, cx| {
				let (row, tree) = history.on_screen(cx);
				(row.map(String::from), tree)
			});
			assert_eq!(on_screen, (Some(newest.clone()), Some(newest)), "{name}");
		}
	}

	#[test]
	fn show_branch_test_tag_that_leads_to_no_commit_leaves_none_on_the_right() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("keys", &[("file", b"1\n")]);
		sandbox.git(&folder, &["tag", "key", "HEAD:file"]);
		sandbox.git(&folder, &["tag", "files", "HEAD^{tree}"]);
		let mut app = TestAppContext::single();
		let (view, mut cx) = History::in_window(&sandbox, &folder, &mut app);
		for tag in ["refs/tags/key", "refs/tags/files"] {
			History::picked(&view, None, &mut cx);
			let shown = |cx: &VisualTestContext| {
				view.read_with(cx, |history, cx| {
					let shown = history.changeset.read(cx).commit();
					shown.map(String::from)
				})
			};
			let head = sandbox.text(&folder, &["rev-parse", "HEAD"]);
			assert_eq!(shown(&cx), Some(head));
			assert_eq!(History::picked(&view, Some(tag), &mut cx).1, [""; 0]);
			assert_eq!(shown(&cx), None, "{tag}");
		}
	}

	#[test]
	fn arrived_test_search_that_finds_nothing_leaves_no_commit_on_the_right_until_it_ends() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("no hit", &[("file", b"1\n")]);
		let head = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		let mut app = TestAppContext::single();
		let (view, mut cx) = History::in_window(&sandbox, &folder, &mut app);
		let mut shown_by = |scope: Scope| {
			view.update(&mut cx, |history, cx| history.look_for(scope, cx));
			History::read(&view, &mut cx);
			view.read_with(&cx, |history, cx| {
				let shown = history.changeset.read(cx).commit();
				shown.map(String::from)
			})
		};
		assert_eq!(shown_by(Scope::Everything), Some(head.clone()));
		assert_eq!(shown_by(Scope::of(Kind::Message, "nowhere")), None);
		assert_eq!(shown_by(Scope::Everything), Some(head));
	}

	#[test]
	fn typed_test_search_from_a_branch_looks_everywhere_and_an_empty_field_leaves_the_branch() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("search");
		let mut app = TestAppContext::single();
		let (view, mut cx) = History::in_window(&sandbox, &folder, &mut app);
		let main = History::picked(&view, Some("refs/heads/main"), &mut cx);
		assert_eq!((&main.0[..], main.1.len()), ("main", 1));
		let words = view.read_with(&cx, |history, _| history.words.clone());
		let mut type_in = |text: &'static str, event: InputEvent| {
			cx.update(|window, cx| {
				words.update(cx, |words, cx| {
					words.set_value(text, window, cx);
					cx.emit(event);
				});
			});
			History::read(&view, &mut cx)
		};
		let enter = || InputEvent::PressEnter { secondary: false, shift: false };
		// return in an empty field, and a word that was typed and taken back
		assert_eq!(type_in("", enter()), main);
		assert_eq!(type_in("", InputEvent::Change), main);
		let (heading, commits) = type_in("commit", enter());
		assert_eq!((&heading[..], commits.len()), ("Message: commit", 1));
		assert_ne!(commits, main.1);
		let (heading, commits) = type_in("", InputEvent::Change);
		assert_eq!((&heading[..], commits.len()), ("All Branches and Tags", 2));
	}

	#[test]
	fn commit_row_test_name_has_room_above_and_one_middle_with_badges_and_date() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("row", &[("file", b"1\n")]);
		let mut app = TestAppContext::single();
		let (_, mut cx) = History::in_window(&sandbox, &folder, &mut app);
		let mut place = |selector: &'static str| {
			let place = cx.debug_bounds(selector);
			place.unwrap_or_else(|| panic!("no {selector}"))
		};
		let row = place("commit 0");
		assert_eq!(row.size.height, px(44.));
		// 13.5 points below the top, where it was 10
		for part in ["author 0", "badge HEAD", "badge main", "date 0"] {
			let middle = place(part).center().y - row.top();
			assert!((middle - px(13.5)).abs() <= px(0.5), "{part} {middle}");
		}
		assert!(place("badge HEAD").top() - row.top() >= px(4.));
		// the second line stands where it always was
		let subject = place("subject 0");
		let below = subject.top() - row.top();
		assert!((below - px(22.5)).abs() <= px(0.5), "{below}");
		assert_eq!(subject.size.height, px(21.));
	}

	#[test]
	fn commit_row_test_badge_that_is_too_long_ends_before_the_date_and_head_stays_whole() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("long", &[("file", b"1\n")]);
		let mut app = TestAppContext::single();
		let (_, mut cx) = History::in_window(&sandbox, &folder, &mut app);
		let whole = cx.debug_bounds("badge HEAD").expect("a badge").size.width;
		let selector = "badge a-branch-with-a-name-that-is-much-longer-than-every-list-of-commits-is-wide-and-that-goes-on-and-on-and-on-until-nobody-reads-it-anymore";
		let name = selector.trim_start_matches("badge ");
		sandbox.git(&folder, &["branch", name]);
		let mut app = TestAppContext::single();
		let (_, mut cx) = History::in_window(&sandbox, &folder, &mut app);
		let badge = cx.debug_bounds(selector).expect("the long one");
		let date = cx.debug_bounds("date 0").expect("a date");
		assert!(badge.right() < date.left(), "{badge:?} {date:?}");
		let head = cx.debug_bounds("badge HEAD").expect("a badge");
		assert!((head.size.width - whole).abs() <= px(1.), "{head:?}");
	}

	impl Badges {
		/// the names at a commit, each with a letter for its kind
		fn drawn(&self, commit: &str) -> Vec<String> {
			let badges = self.at(commit).iter().map(|badge| {
				let kind = match badge.kind {
					BadgeKind::Head => 'H',
					BadgeKind::Branch => 'B',
					BadgeKind::Remote => 'R',
					BadgeKind::Tag => 'T',
					BadgeKind::Workspace => 'W',
				};
				format!("{kind} {}", badge.name)
			});
			badges.collect()
		}

		fn in_repository(sandbox: &Sandbox, folder: &Path) -> Self {
			let repository = sandbox.open(folder);
			let references = smol::block_on(repository.references()).expect("references");
			let status = smol::block_on(repository.status()).expect("status");
			Self::of(&Seen { references: Some(references), head: Some(status.head), ..Seen::default() }, Tool::Git)
		}
	}

	#[test]
	fn written_test_days_and_times_in_the_zone_asked_for_and_nothing_for_a_broken_date() {
		let berlin = TimeZone::get("Europe/Berlin").expect("the zone is known");
		// the first second of 2027 in utc, which is an hour later on the clock in berlin
		let moment = Some(1_798_761_600);
		assert_eq!(When::day(moment, &TimeZone::UTC), "1/1/2027");
		assert_eq!(When::exact(moment, &TimeZone::UTC), "1 January 2027 at 12:00:00 AM UTC");
		assert_eq!(When::exact(moment, &berlin), "1 January 2027 at 1:00:00 AM CET");
		// the day is the one of the zone, not the one of utc
		assert_eq!(When::day(Some(1_798_761_600 - 3600), &berlin), "1/1/2027");
		assert_eq!(When::day(Some(1_798_761_600 - 3600), &TimeZone::UTC), "31/12/2026");
		assert_eq!(When::exact(Some(1_790_000_000), &berlin), "21 September 2026 at 4:13:20 PM CEST");
		// no date, and dates that no calendar has
		for broken in [None, Some(i64::MAX), Some(i64::MIN), Some(253_402_300_800)] {
			assert_eq!(When::day(broken, &TimeZone::UTC), "", "{broken:?}");
			assert_eq!(When::exact(broken, &berlin), "", "{broken:?}");
		}
	}

	#[test]
	fn of_test_search_field_without_words_asks_for_everything_and_words_stay_as_typed() {
		for kind in Kind::ALL {
			for empty in ["", " ", "\t \n"] {
				assert_eq!(Scope::of(kind, empty), Scope::Everything, "{kind:?} {empty:?}");
			}
		}
		// the words for a message or an author are looked for with their spaces and their case
		assert_eq!(Scope::of(Kind::Message, " Fix the -x "), Scope::Found(Search::Message(String::from(" Fix the -x "))));
		assert_eq!(Scope::of(Kind::Author, "--all"), Scope::Found(Search::Author(String::from("--all"))));
		assert_eq!(Scope::of(Kind::Committer, " Ada"), Scope::Found(Search::Committer(String::from(" Ada"))));
		// a pasted hash comes with spaces around it and in capitals
		assert_eq!(Scope::of(Kind::Hash, " 8BD8fd65\n"), Scope::Commit(String::from("8bd8fd65")));
		// what is typed for a file is a part of a path, and only a menu asks for one file by its whole name
		assert_eq!(
			Scope::of(Kind::File, " src/with space.rs "),
			Scope::Found(Search::Path(String::from("src/with space.rs")))
		);
	}

	impl History {
		/// types words of a kind into the field and presses return
		fn searched_for(view: &Entity<Self>, kind: Kind, typed: &str, cx: &mut VisualTestContext) -> (String, Vec<String>) {
			let typed = String::from(typed);
			cx.update(|window, cx| {
				view.update(cx, |history, cx| {
					history.kind = kind;
					history.words.update(cx, |words, cx| {
						words.set_value(typed, window, cx);
						cx.emit(InputEvent::PressEnter { secondary: false, shift: false });
					});
				});
			});
			cx.run_until_parked();
			Self::read(view, cx)
		}
	}

	#[test]
	fn read_on_test_list_of_what_comes_near_says_so_and_all_its_parts_belong_to_it() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("near");
		// more than the first part holds
		let count = Pages::FIRST + 20;
		let stream = (0..count).map(|number| {
			let message = format!("merge {number}");
			let person = "A <a@example.com> 1700000000 +0000";
			let length = message.len();
			format!("commit refs/heads/main\ncommitter {person}\ndata {length}\n{message}\n")
		});
		let import = Invocation::git(Effect::Writes, &folder, &["fast-import", "--quiet"]);
		let import = import.input(stream.collect::<String>().into_bytes());
		assert!(sandbox.run(import).succeeded());
		let mut app = TestAppContext::single();
		let (view, mut cx) = History::in_window(&sandbox, &folder, &mut app);
		let cx = &mut cx;
		let near = "Nothing for \u{201c}mrege\u{201d}, showing similar";
		let (heading, first) = History::searched_for(&view, Kind::Message, "mrege", cx);
		assert_eq!(heading, near);
		assert!(first.len() >= Pages::FIRST);
		// the end of the list comes into sight
		view.update(cx, |history, cx| history.read_on(first.len(), cx));
		let (heading, all) = History::read(&view, cx);
		assert_eq!((&heading[..], all.len()), (near, count));
		assert_eq!(all, sandbox.leading_to(&folder, &["main"]));
		// what is really there takes the place of the similar ones with the next refresh
		sandbox.committed_as(&folder, "a mrege");
		let (heading, now) = History::refreshed(&view, cx);
		assert_eq!((&heading[..], now.len()), ("Message: mrege", 1));
		let (heading, none) = History::searched_for(&view, Kind::Message, "nowhere", cx);
		assert_eq!((&heading[..], none.len()), ("Message: nowhere", 0));
		// a hash is right or it is not
		let wrong = format!("{}0", &all[0][..5]);
		let (heading, none) = History::searched_for(&view, Kind::Hash, &wrong, cx);
		assert_eq!((heading, none.len()), (format!("Commit Hash: {wrong}"), 0));
	}

	#[test]
	fn fmt_test_heading_names_what_the_list_holds() {
		let headings = [
			(Scope::Everything, "All Branches and Tags"),
			(Scope::of(Kind::Message, "fix"), "Message: fix"),
			(Scope::of(Kind::Author, "ada"), "Author: ada"),
			(Scope::of(Kind::Committer, "ada"), "Committer: ada"),
			(Scope::of(Kind::Hash, "ABC123"), "Commit Hash: abc123"),
			(Scope::of(Kind::File, "a/b c"), "File: a/b c"),
			(Scope::Found(Search::File(PathBuf::from("a/b c"))), "History of a/b c"),
		];
		for (scope, heading) in headings {
			assert_eq!(scope.title(Tool::Git).0, heading);
		}
		// the answers to a search don't follow each other, so only they have no graph
		assert!(!Scope::Everything.is_search());
		let branch = Scope::Branch { name: OsString::from("refs/heads/main"), follows: None };
		assert!(!branch.is_search());
		assert!(Scope::of(Kind::Message, "fix").is_search());
		assert!(Scope::of(Kind::File, "file").is_search());
		assert!(Scope::of(Kind::Hash, "abc1").is_search());
	}

	#[test]
	fn wanted_test_parts_fit_together_and_no_part_is_asked_for_twice() {
		let mut pages = Pages::after(0);
		// the first part is asked for before any row is drawn, and only once
		assert_eq!(pages.wanted(0), Some(0));
		assert_eq!(pages.wanted(0), None);
		assert_eq!(pages.wanted(usize::MAX), None);
		// it is a small one, whose first rows ask for the large one behind it as soon as they are drawn
		pages.arrived(500);
		assert_eq!(pages.wanted(20), Some(500));
		assert_eq!(pages.wanted(usize::MAX), None);
		pages.arrived(Pages::SIZE);
		let read = 500 + Pages::SIZE;
		// rows far from the end need nothing
		assert_eq!(pages.wanted(40), None);
		assert_eq!(pages.wanted(read - Pages::AHEAD - 1), None);
		// the next part starts exactly where the one before it ended
		assert_eq!(pages.wanted(read - Pages::AHEAD), Some(read));
		assert_eq!(pages.wanted(read), None);
		// a part that is not full is the last one
		pages.arrived(Pages::SIZE - 1);
		assert_eq!(pages.read, read + Pages::SIZE - 1);
		assert_eq!(pages.wanted(usize::MAX), None);
	}

	#[test]
	fn wanted_test_empty_list_full_last_part_and_failure_all_end_the_asking() {
		// a repository without a commit
		let mut pages = Pages::after(0);
		assert_eq!(pages.wanted(0), Some(0));
		pages.arrived(0);
		assert_eq!(pages.wanted(0), None);
		// a history of exactly one part: the next part is asked for once, is empty, and that is the end
		let mut pages = Pages::after(0);
		assert_eq!(pages.wanted(0), Some(0));
		pages.arrived(500);
		assert_eq!(pages.wanted(500), Some(500));
		pages.arrived(0);
		assert_eq!(pages.read, 500);
		assert_eq!(pages.wanted(500), None);
		// a part that can't be read is not asked for again with every row that is drawn
		let mut pages = Pages::after(0);
		assert_eq!(pages.wanted(0), Some(0));
		pages.failed();
		assert_eq!(pages.wanted(0), None);
	}

	#[test]
	fn wanted_test_hundred_thousand_commits_are_read_in_order_whatever_is_drawn() {
		let mut random = Random(0x61757);
		let (total, mut pages, mut asked) = (100_000, Pages::after(0), Vec::new());
		while !pages.ended {
			// rows anywhere in what is read, also the last ones
			let drawn = random.next() as usize % (pages.read + 1);
			if let Some(skip) = pages.wanted(drawn) {
				// while a part is on its way, nothing else is asked for
				assert_eq!(pages.wanted(pages.read), None);
				asked.push(skip);
				pages.arrived(pages.size.min(total - skip));
			}
		}
		let expected = [0].into_iter().chain((500..total).step_by(Pages::SIZE));
		assert_eq!(asked, expected.collect::<Vec<_>>());
		assert_eq!(pages.read, total);
	}

	#[test]
	fn after_test_list_read_again_past_the_first_part_keeps_every_row_it_showed() {
		// a list that starts, and one that shows less than a first part, begin with one of the usual size
		for (shown, size) in [(0, 500), (1, 500), (500, 500), (501, 501)] {
			assert_eq!(Pages::after(shown).size, size, "{shown}");
		}
		// 12,000 rows are on screen: all of them are asked for at once, from the top
		let mut pages = Pages::after(12_000);
		assert_eq!(pages.wanted(11_000), Some(0));
		assert_eq!(pages.size, 12_000);
		// an answer as long as a usual part, or one row short of what was asked for, is the end of the list
		for short in [Pages::SIZE, 11_999] {
			let mut shorter = pages;
			shorter.arrived(short);
			assert_eq!((shorter.read, shorter.ended), (short, true), "{short}");
		}
		// a full answer is not the end, and the list goes on behind it in parts of the usual size
		pages.arrived(12_000);
		assert_eq!((pages.read, pages.ended), (12_000, false));
		assert_eq!(pages.wanted(11_000), Some(12_000));
		assert_eq!(pages.size, Pages::SIZE);
		pages.arrived(Pages::SIZE);
		assert!(!pages.ended);
		assert_eq!(pages.wanted(usize::MAX), Some(12_000 + Pages::SIZE));
		pages.arrived(Pages::SIZE - 1);
		assert_eq!((pages.read, pages.ended), (12_000 + 2 * Pages::SIZE - 1, true));
	}

	#[test]
	fn is_outdated_test_failed_read_is_tried_again_except_the_one_that_asks_for_a_refresh_itself() {
		// a refresh after which nothing moved leaves the list alone, and my place in it
		assert!(!History::is_outdated(false, None));
		assert!(History::is_outdated(true, None));
		// a read that failed is tried again, or its error would stand until the repository is opened anew
		for failure in [Failure::Stopped, Failure::NoSuchCommit, Failure::TooLargeToShow] {
			assert!(History::is_outdated(false, Some(&failure)), "{failure:?}");
		}
		// this refusal brings a refresh of its own, and reading again for it would never end
		let asks = Failure::NamesPrograms(Allowed { folder: PathBuf::from("repository"), programs: Vec::new() });
		assert!(!History::is_outdated(false, Some(&asks)));
		// the permission that was given since shows as something that moved
		assert!(History::is_outdated(true, Some(&asks)));
	}

	#[test]
	fn neighbor_test_arrow_keys_stop_at_both_ends_and_start_at_the_top() {
		// nothing to select in an empty list, whatever was selected before
		for selected in [None, Some(0), Some(7)] {
			assert_eq!(History::neighbor(selected, 0, true), None);
			assert_eq!(History::neighbor(selected, 0, false), None);
		}
		assert_eq!(History::neighbor(None, 3, true), Some(0));
		assert_eq!(History::neighbor(None, 3, false), Some(0));
		assert_eq!(History::neighbor(Some(0), 3, true), Some(1));
		assert_eq!(History::neighbor(Some(1), 3, false), Some(0));
		assert_eq!(History::neighbor(Some(0), 3, false), Some(0));
		assert_eq!(History::neighbor(Some(2), 3, true), Some(2));
		// a list that got shorter since the commit was selected
		assert_eq!(History::neighbor(Some(usize::MAX), 3, true), Some(2));
		assert_eq!(History::neighbor(Some(9), 3, false), Some(2));
	}

	#[test]
	fn of_test_names_of_every_kind_stand_at_their_commit_in_their_order() {
		let sandbox = Sandbox::new();
		let (clone, _) = sandbox.with_remote("badges");
		let first = sandbox.text(&clone, &["rev-parse", "HEAD"]);
		sandbox.git(&clone, &["tag", "--", "\u{fc}n\u{ef}/tag"]);
		sandbox.git(&clone, &["tag", "--annotate", "--message=words", "v1.0"]);
		sandbox.git(&clone, &["branch", "--", "feature/gr\u{f6}\u{df}e"]);
		sandbox.commit(&clone, "file", "second\n");
		let second = sandbox.text(&clone, &["rev-parse", "HEAD"]);
		let badges = Badges::in_repository(&sandbox, &clone);
		assert_eq!(badges.drawn(&second), ["H HEAD", "B main"]);
		// the tag with words of its own stands at its commit and not at the object that holds the words, and
		// the names of one kind come in the order git lists them
		assert_eq!(badges.drawn(&first), ["B feature/gr\u{f6}\u{df}e", "R origin/main", "T v1.0", "T \u{fc}n\u{ef}/tag"]);
		assert_eq!(badges.drawn("0000"), [""; 0]);
		// without a branch, what is checked out still shows where it is
		sandbox.git(&clone, &["checkout", "--quiet", "--detach", "v1.0"]);
		let badges = Badges::in_repository(&sandbox, &clone);
		assert_eq!(badges.drawn(&first)[0], "H HEAD");
		assert_eq!(badges.drawn(&second), ["B main"]);
	}

	#[test]
	fn has_waiting_test_only_what_is_checked_out_and_what_it_follows_count() {
		let sandbox = Sandbox::new();
		let (folder, elsewhere) = sandbox.with_remote("arrows");
		let has_waiting = |options: &[&'static str]| {
			sandbox.git(&folder, options);
			let references = smol::block_on(sandbox.open(&folder).references());
			let seen = Seen { references: Some(references.expect("references")), ..Seen::default() };
			seen.has_waiting()
		};
		// nothing is known yet, as right after a repository was opened
		assert!(!Seen::default().has_waiting());
		assert!(!has_waiting(&["checkout", "--quiet"]));
		sandbox.commit(&folder, "mine", "1\n");
		assert!(has_waiting(&["checkout", "--quiet"]));
		// the branch that has something to push is not the one that is checked out
		assert!(!has_waiting(&["checkout", "--quiet", "--no-track", "-b", "plain"]));
		assert!(!has_waiting(&["checkout", "--quiet", "--detach"]));
		// something to pull is enough
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		sandbox.git(&folder, &["reset", "--quiet", "--hard", "origin/main"]);
		sandbox.pushed_from(&elsewhere, "theirs", "1\n");
		assert!(has_waiting(&["fetch", "--quiet"]));
		// git would refuse to compare with a branch that is gone
		assert!(!has_waiting(&["update-ref", "-d", "refs/remotes/origin/main"]));
	}

	#[test]
	fn of_test_other_workspaces_stand_at_their_change_and_this_one_does_not() {
		let workspace = |name: &str, commit: &str, is_current| Workspace {
			name: name.into(),
			folder: None,
			commit: commit.into(),
			is_current,
		};
		let workspaces = vec![workspace("default", "abc", true), workspace("second", "def", false)];
		let references = Some(References { workspaces, ..References::default() });
		let badges = Badges::of(&Seen { references, ..Seen::default() }, Tool::Jj);
		assert_eq!(badges.drawn("def"), ["W second@"]);
		assert!(badges.at("abc").is_empty());
	}

	#[test]
	fn of_test_repository_without_a_commit_and_a_name_that_is_no_valid_text() {
		let sandbox = Sandbox::new();
		let empty = sandbox.repository("empty");
		assert_eq!(Badges::in_repository(&sandbox, &empty), Badges::default());
		// nothing is known yet, as right after a repository was opened
		assert_eq!(Badges::of(&Seen::default(), Tool::Git), Badges::default());
		let detached = Seen { head: Some(Head::Detached { commit: String::from("abc") }), ..Seen::default() };
		assert_eq!(Badges::of(&detached, Tool::Git).drawn("abc"), ["H HEAD"]);
		let unborn = Seen { head: Some(Head::Unborn { branch: OsString::from("main") }), ..Seen::default() };
		assert_eq!(Badges::of(&unborn, Tool::Git), Badges::default());
		// a branch whose name is no valid text still has a badge
		let odd = sandbox.repository("odd");
		sandbox.commit(&odd, "file", "one\n");
		let commit = sandbox.text(&odd, &["rev-parse", "HEAD"]);
		// written where git keeps names in one file, because this disk takes no file of such a name
		let packed = [commit.as_bytes(), b" refs/heads/caf\xE9\n"].concat();
		fs::write(odd.join(".git/packed-refs"), packed).expect("the branch is written");
		let badges = Badges::in_repository(&sandbox, &odd);
		assert_eq!(
			badges.at(&commit)[1..],
			[
				Badge { kind: BadgeKind::Branch, name: "caf\u{FFFD}".into() },
				Badge { kind: BadgeKind::Branch, name: "main".into() }
			]
		);
	}

	#[test]
	fn part_test_commit_is_found_by_the_start_of_its_hash_and_by_nothing_else() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("by hash");
		sandbox.commit(&folder, "file", "one\n");
		fs::write(folder.join("file"), "two\n").expect("written");
		sandbox.git(&folder, &["add", "--all"]);
		sandbox.git(&folder, &["commit", "--quiet", "--message=a subject\non two lines\n\nand a body"]);
		let listed = Scope::Everything.first(&sandbox, &folder);
		let (newest, oldest) = (&listed[0], &listed[1]);
		// what the search finds is the very row that the list has for the commit
		for length in [4, 7, 12, newest.hash.len()] {
			let found = Scope::of(Kind::Hash, &newest.hash[..length]).first(&sandbox, &folder);
			assert_eq!(found, slice::from_ref(newest), "{length}");
		}
		let capitals = newest.hash[..10].to_ascii_uppercase();
		assert_eq!(Scope::of(Kind::Hash, &capitals).first(&sandbox, &folder), slice::from_ref(newest));
		// there is no second part
		let again = smol::block_on(Scope::Commit(newest.hash.clone()).part(&sandbox.open(&folder).into(), 1, Pages::SIZE));
		assert_eq!(again.expect("readable"), []);
		// a branch that is named like digits of the other commit is not that commit
		let digits = String::from(&oldest.hash[..6]);
		sandbox.git(&folder, &["branch", "--", "abcdef12"]);
		let words = ["main", "HEAD", "HEAD~1", "abcdef12", "-x", "--all", "@", "ffffffffffff", "a", "zz"];
		for word in words {
			let found = Scope::Commit(String::from(word)).first(&sandbox, &folder);
			assert_eq!(found, [], "{word:?}");
		}
		assert_eq!(Scope::Commit(digits).first(&sandbox, &folder), slice::from_ref(oldest));
	}

	#[test]
	fn part_test_repository_without_a_commit_has_an_empty_list_in_every_scope() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("empty");
		for scope in [
			Scope::Everything,
			Scope::of(Kind::Message, "anything"),
			Scope::of(Kind::Author, "anybody"),
			Scope::of(Kind::Hash, "abcd1234"),
			Scope::of(Kind::File, "file"),
		] {
			assert_eq!(scope.first(&sandbox, &folder), [], "{scope:?}");
		}
	}

	#[test]
	fn part_test_sha_256_repository_and_a_commit_checked_out_without_a_branch() {
		let sandbox = Sandbox::new();
		let folder = sandbox.root().join("sha256");
		fs::create_dir(&folder).expect("a new folder");
		sandbox.git(&folder, &["init", "--quiet", "--initial-branch=main", "--object-format=sha256"]);
		sandbox.commit(&folder, "file", "one\n");
		sandbox.commit(&folder, "file", "two\n");
		sandbox.git(&folder, &["checkout", "--quiet", "--detach", "HEAD~1"]);
		let listed = Scope::Everything.first(&sandbox, &folder);
		assert_eq!(listed.len(), 2);
		let older = &listed[1];
		assert_eq!(older.hash.len(), 64);
		// found by more digits than a sha-1 hash has
		assert_eq!(Scope::of(Kind::Hash, &older.hash[..50]).first(&sandbox, &folder), slice::from_ref(older));
		let badges = Badges::in_repository(&sandbox, &folder);
		assert_eq!(badges.drawn(&older.hash), ["H HEAD"]);
		assert_eq!(badges.drawn(&listed[0].hash), ["B main"]);
	}

	#[test]
	fn part_test_digits_that_several_commits_begin_with_list_all_of_them() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("shared digits");
		let commits = (0..2000)
			.map(|number| format!("commit refs/heads/main\ncommitter A <a@example.org> {number} +0000\ndata 1\nx\n"))
			.collect::<String>();
		let import = Invocation::git(Effect::Writes, &folder, &["fast-import", "--quiet"]);
		assert!(sandbox.run(import.input(commits.into_bytes())).succeeded());
		let listed = Scope::Everything.first(&sandbox, &folder);
		assert_eq!(listed.len(), 2000);
		// among so many commits some begin with the same four digits, as in any repository of that size
		let sharing = listed.iter().map(|commit| {
			let same = listed.iter().filter(|other| other.hash[..4] == commit.hash[..4]);
			same.cloned().collect::<Vec<_>>()
		});
		let expected = sharing.into_iter().find(|same| same.len() > 1).expect("two commits with the same first digits");
		let digits = &expected[0].hash[..4];
		assert_eq!(Scope::of(Kind::Hash, digits).first(&sandbox, &folder), expected, "{digits}");
	}

	#[test]
	fn part_test_commit_is_found_by_its_digits_also_when_a_branch_is_named_like_them() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("named like digits");
		sandbox.commit(&folder, "file", "one\n");
		sandbox.commit(&folder, "file", "two\n");
		let listed = Scope::Everything.first(&sandbox, &folder);
		let digits = &listed[1].hash[..8];
		// a branch that somebody named after the older commit has moved on to the newer one
		let branch = Invocation::git(Effect::Writes, &folder, &["branch"]).operand(digits);
		assert!(sandbox.run(branch.expect("a name")).succeeded());
		assert_eq!(Scope::of(Kind::Hash, digits).first(&sandbox, &folder), slice::from_ref(&listed[1]));
	}

	#[test]
	fn listed_test_subject_is_the_one_of_the_list_whatever_space_the_message_holds() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("subjects");
		for message in [
			"\n\nafter empty lines\n\nbody",
			"space at the end  \nof a line\t\n\nbody",
			"  space in front\n  of both lines\n",
			"windows\r\n\r\nbody\r\n",
			"\u{a0}wide space\u{a0}\n",
			"",
		] {
			let commit = Invocation::git(
				Effect::Writes,
				&folder,
				&["commit", "--quiet", "--allow-empty", "--allow-empty-message", "--cleanup=verbatim"],
			);
			assert!(sandbox.run(commit.option("--message", message)).succeeded());
			let newest = &Scope::Everything.first(&sandbox, &folder)[0];
			assert_eq!(Scope::of(Kind::Hash, &newest.hash).first(&sandbox, &folder), slice::from_ref(newest), "{message:?}");
		}
	}

	#[test]
	fn part_test_commit_made_between_two_parts_does_not_put_a_row_in_the_list_twice() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("moving");
		for content in ["1\n", "2\n", "3\n", "4\n"] {
			sandbox.commit(&folder, "file", content);
		}
		let repository = sandbox.open(&folder).into();
		let part = |skip: usize| {
			let part = smol::block_on(Scope::Everything.part(&repository, skip, 2));
			let commits = part.expect("readable").into_iter();
			commits.map(|commit| commit.hash).collect::<Vec<_>>()
		};
		let mut hashes = part(0);
		// a commit from a terminal, which nothing tells the app about while the list is scrolled on
		sandbox.commit(&folder, "file", "5\n");
		hashes.extend(part(hashes.len()));
		let mut once = hashes.clone();
		once.dedup();
		assert_eq!(hashes, once);
	}

	#[test]
	fn of_test_tag_that_points_at_another_tag_stands_at_the_commit() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("nested tag");
		sandbox.commit(&folder, "file", "one\n");
		let commit = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		sandbox.git(&folder, &["tag", "--annotate", "--message=in", "inner"]);
		sandbox.git(&folder, &["tag", "--annotate", "--message=out", "outer", "inner"]);
		assert_eq!(Badges::in_repository(&sandbox, &folder).drawn(&commit), ["H HEAD", "B main", "T inner", "T outer"]);
	}

	#[test]
	fn select_neighbor_test_arrow_keys_move_the_list_only_as_far_as_the_next_row_needs() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("arrows", &[("file", b"1\n")]);
		for _ in 0..59 {
			sandbox.git(&folder, &["commit", "--quiet", "--allow-empty", "--message=one"]);
		}
		let mut app = TestAppContext::single();
		app.update(|cx| cx.bind_keys(Gooey::keys()));
		let (view, mut cx) = History::in_window(&sandbox, &folder, &mut app);
		cx.update(|window, cx| view.update(cx, |history, cx| history.focus.focus(window, cx)));
		let list = view.read_with(&cx, |history, _| history.scroll.0.borrow().base_handle.bounds());
		let down = (1..60).map(|row| ("down", row, row - 1));
		let up = (0..59).rev().map(|row| ("up", row, row + 1));
		for (key, row, before) in down.chain(up) {
			cx.simulate_keystrokes(key);
			cx.run_until_parked();
			// the row that was left is still there, so the list did not jump
			for row in [row, before] {
				let place = cx.debug_bounds(format!("commit {row}").leak());
				let place = place.unwrap_or_else(|| panic!("{key}: no {row}"));
				let is_whole = list.top() <= place.top() && place.bottom() <= list.bottom();
				assert!(is_whole, "{key} {row}: {place:?} {list:?}");
			}
		}
		// on and on at both ends stays there
		cx.simulate_keystrokes("up up");
		assert!(cx.debug_bounds("commit 0").is_some());
	}

	#[test]
	fn line_test_only_names_that_are_cut_off_have_a_hint_with_all_of_them() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("hints", &[("file", b"1\n")]);
		sandbox.git(&folder, &["checkout", "--quiet", "--detach"]);
		sandbox.git(&folder, &["branch", "--delete", "--force", "main"]);
		let hint = |hint: &'static str| {
			let mut app = TestAppContext::single();
			let (_, mut cx) = History::in_window(&sandbox, &folder, &mut app);
			let place = cx.debug_bounds("badge HEAD").expect("a badge").center();
			cx.simulate_mouse_move(place, None, Modifiers::none());
			cx.executor().advance_clock(Duration::from_secs(1));
			cx.run_until_parked();
			cx.debug_bounds(hint).is_some()
		};
		assert!(!hint("hint HEAD"));
		let long = "a-branch-with-a-name-that-is-longer-than-the-list-of-commits-is-wide-by-far";
		sandbox.git(&folder, &["branch", long]);
		sandbox.git(&folder, &["tag", "v1"]);
		assert!(hint(format!("hint HEAD\n{long}\nv1").leak()));
	}

	#[test]
	fn commit_row_test_lines_of_the_graph_say_their_branch_and_a_click_on_one_still_picks_the_commit() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("lines", &[("file", b"1\n")]);
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "topic"]);
		sandbox.commit(&folder, "topic", "1\n");
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		sandbox.commit(&folder, "main", "1\n");
		sandbox.git(&folder, &["merge", "--quiet", "--no-ff", "--no-edit", "topic"]);
		sandbox.git(&folder, &["branch", "--quiet", "--delete", "topic"]);
		let first = sandbox.text(&folder, &["rev-list", "--max-parents=0", "HEAD"]);
		// each place is tried in a window of its own, because a hint stays for a moment
		let hint_at = |lane: f32, hint: &'static str| {
			let mut app = TestAppContext::single();
			let (view, mut cx) = History::in_window(&sandbox, &folder, &mut app);
			// the lower end of the newest row, which is the merge
			let row = cx.debug_bounds("commit 0").expect("a row");
			let place = point(row.left() + px(4. + 12. * (lane + 0.5)), row.bottom() - px(5.));
			cx.simulate_mouse_move(place, None, Modifiers::none());
			cx.executor().advance_clock(Duration::from_secs(1));
			cx.run_until_parked();
			let is_shown = cx.debug_bounds(hint).is_some();
			let last = cx.debug_bounds("commit 3").expect("four commits");
			let place = point(last.left() + px(4. + 12. * 0.5), last.top() + px(5.));
			cx.simulate_click(place, Modifiers::none());
			cx.run_until_parked();
			assert_eq!(view.read_with(&cx, |history, _| history.selected.clone()).as_ref(), Some(&first));
			is_shown
		};
		assert!(hint_at(0., "hint main"));
		assert!(hint_at(1., "hint topic, merged"));
	}

	#[test]
	fn line_test_hint_with_a_name_as_long_as_a_path_is_wholly_in_the_window() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("far", &[("file", b"1\n")]);
		sandbox.git(&folder, &["checkout", "--quiet", "--detach"]);
		sandbox.git(&folder, &["branch", "--delete", "--force", "main"]);
		// 207 letters, where git takes a name for as long as a path can be
		let long: &'static str = ["a-folder-with-a-long-name"; 8].join("/").leak();
		sandbox.git(&folder, &["branch", long]);
		let mut app = TestAppContext::single();
		let (_, mut cx) = History::in_window(&sandbox, &folder, &mut app);
		let place = cx.debug_bounds("badge HEAD").expect("a badge").center();
		cx.simulate_mouse_move(place, None, Modifiers::none());
		cx.executor().advance_clock(Duration::from_secs(1));
		cx.run_until_parked();
		let hint = format!("hint HEAD\n{long}").leak();
		let hint = cx.debug_bounds(hint).expect("a hint");
		assert!(hint.left() >= px(0.) && hint.right() <= px(1000.), "{hint:?}");
	}

	#[test]
	fn line_test_hint_with_more_names_than_fit_is_wholly_in_the_smallest_window() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("many", &[("file", b"1\n")]);
		let mut names = vec!["HEAD", "main"];
		for number in 10..70 {
			let name = format!("a-tag-with-a-number-at-its-end-{number}").leak();
			sandbox.git(&folder, &["tag", name]);
			names.push(name);
		}
		let mut app = TestAppContext::single();
		let (_, mut cx) = History::in_window(&sandbox, &folder, &mut app);
		cx.simulate_resize(size(px(800.), px(500.)));
		cx.run_until_parked();
		let place = cx.debug_bounds("badge HEAD").expect("a badge").center();
		cx.simulate_mouse_move(place, None, Modifiers::none());
		cx.executor().advance_clock(Duration::from_secs(1));
		cx.run_until_parked();
		let hint = format!("hint {}", names.join("\n")).leak();
		let hint = cx.debug_bounds(hint).expect("a hint");
		assert!(hint.top() >= px(0.) && hint.bottom() <= px(500.), "{hint:?}");
	}
}
