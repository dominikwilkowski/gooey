use {
	super::{
		Gooey, PressMain,
		copied::CopiedLine,
		file_row::{FileRow, Meant},
		history::When,
		off::Off,
		session::Session,
	},
	crate::{
		git::{
			Action, AtStake, FetchFrom, Hooks, Lands, MergeCommit, NewBranch, NewTag, Overwrite, OwnCommits, PullFrom,
			PushTo, Repository, Rewrite, SigningFailure, Stash, StashedFile, Upto,
		},
		jj::{self, Naming, Restored},
		settings::{Hooked, SettingsFile, Ticks},
		vcs::{self, Change, Commit, Failure, FileDiff, FileState, FileStatus, Head, LineId, Place, References, Status},
	},
	gpui::{
		App, AppContext, BorrowAppContext, Div, Entity, FontWeight, IntoElement, ParentElement, SharedString, Styled, Text,
		WeakEntity, Window, div, prelude::*, px, uniform_list,
	},
	gpui_component::{
		ActiveTheme, Icon, IndexPath, Sizable, WindowExt,
		button::{Button, ButtonVariant, ButtonVariants},
		checkbox::Checkbox,
		dialog::DialogFooter,
		h_flex,
		input::{Input, InputEvent, InputState, Textarea, TextareaState},
		searchable_list::{SearchableListItem, SearchableVec},
		select::{Select, SelectEvent, SelectState},
		v_flex,
	},
	gpui_kit_assets::IconName,
	jiff::{Timestamp, tz::TimeZone},
	std::{
		cell::{Cell, RefCell},
		collections::{BTreeSet, HashSet},
		ffi::{OsStr, OsString},
		fmt::{self, Display, Formatter},
		ops::Range,
		os::unix::ffi::OsStrExt,
		path::PathBuf,
		rc::Rc,
	},
};

/// something that a dialog asks me to write
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Field {
	Name,
	StartingPoint,
	/// a branch on a remote, with the name of the remote in front
	RemoteBranch,
	Revision,
	Message,
	/// the branch on a remote that a push goes to
	Destination,
	LocalBranch,
	Remote,
	/// the name that a branch of mine gets on a remote
	BranchName,
	/// one of the stashes, which is meant by its commit and shown with the words that git has for it
	Stash,
	/// a branch of mine or of a remote, and never the one that is checked out
	Branch,
	/// a bookmark of jj, here or on a remote
	Bookmark,
	LocalTag,
	/// the words of a tag, which can be several lines
	TagMessage,
	/// where a remote is
	Address,
	/// where a push to a remote goes, for one that has an address of its own for that
	PushAddress,
}

impl Field {
	/// what an empty field says about itself
	fn placeholder(self) -> &'static str {
		match self {
			Self::Message => "Message (optional)",
			_ => "",
		}
	}
}

impl Display for Field {
	fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
		formatter.write_str(match self {
			Self::Name => "Name:",
			Self::StartingPoint => "Starting Point:",
			Self::RemoteBranch => "Remote Branch:",
			Self::Revision => "Revision:",
			Self::Message | Self::TagMessage => "Message:",
			Self::Destination => "Destination:",
			Self::LocalBranch => "Local Branch:",
			Self::Remote => "Remote:",
			Self::BranchName => "Branch Name:",
			Self::Stash => "Stash:",
			Self::Branch => "Branch:",
			Self::Bookmark => "Bookmark:",
			Self::LocalTag => "Local Tag:",
			Self::Address => "URL:",
			Self::PushAddress => "Push URL:",
		})
	}
}

/// one of the names in a field to choose from, where two that look alike can still mean different things
#[derive(Clone)]
pub(super) struct Choice {
	shown: SharedString,
	means: SharedString,
}

impl Choice {
	/// a name that is shown as it is
	pub fn new(name: impl Into<SharedString>) -> Self {
		let shown = name.into();
		Self { means: shown.clone(), shown }
	}
}

impl SearchableListItem for Choice {
	type Value = SharedString;

	fn title(&self) -> SharedString {
		self.shown.clone()
	}

	fn value(&self) -> &SharedString {
		&self.means
	}
}

/// a field as the dialog holds it
#[derive(Clone)]
enum Filled {
	Written(Entity<InputState>),
	/// several lines, in which return starts the next one
	Lines(Entity<TextareaState>),
	/// one of the names that there are, however many, of which only the ones in sight are drawn
	Chosen(Entity<SelectState<SearchableVec<Choice>>>),
}

impl Filled {
	/// a field of a question with what it holds at first, where the boxes and the button follow every change of it,
	/// except for the words of a tag, which nothing depends on
	fn new(question: &Question, field: Field, holds: &str, window: &mut Window, cx: &mut App) -> Self {
		if let Some(choices) = question.choices(field) {
			let place = Question::chosen_at_first(field, holds, &choices);
			let is_long = choices.len() > Question::ITEMS_IN_SIGHT;
			let choices = choices.into_iter().map(|means| Choice { shown: question.shown(&means), means });
			let choices = choices.collect::<Vec<_>>();
			let select = cx.new(|cx| {
				let place = place.map(IndexPath::new);
				SelectState::new(SearchableVec::new(choices), place, window, cx).searchable(is_long)
			});
			window.subscribe(&select, cx, |_, _: &SelectEvent<_>, window, _| window.refresh()).detach();
			return Self::Chosen(select);
		}
		if field == Field::TagMessage {
			return Self::Lines(cx.new(|cx| TextareaState::new(window, cx).default_value(holds)));
		}
		let input = cx.new(|cx| InputState::new(window, cx).default_value(holds).placeholder(field.placeholder()));
		// a letter that is typed takes the place of what the field starts out with
		input.update(cx, |input, cx| input.select_all(window, cx));
		window.subscribe(&input, cx, |_, _: &InputEvent, window, _| window.refresh()).detach();
		Self::Written(input)
	}

	fn text(&self, cx: &App) -> SharedString {
		match self {
			Self::Written(input) => input.read(cx).value(),
			Self::Lines(lines) => lines.read(cx).value(),
			Self::Chosen(select) => select.read(cx).selected_value().cloned().unwrap_or_default(),
		}
	}
}

/// a yes to a question
pub struct Answer {
	pub action: vcs::Action,
	/// i want no more questions of this kind
	pub never_again: bool,
	/// a push that is to replace what is in its way, which is a wish that no action holds: first i see what is lost
	pub forces: bool,
}

/// something that a dialog lets me tick
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Tick {
	NeverAgain,
	Commits,
	Tracks,
	ChecksOut,
	Reapplies,
	/// every tag goes along with a push
	Tags,
	Forces,
	/// git gets `--no-verify` for a push, which is remembered for each repository by itself
	SkipsHooks(Hooked),
	/// a branch follows the one that a push makes of it
	Follows,
	Rebases,
	Prunes,
	/// files that git doesn't track are put aside too
	Untracked,
	Deletes,
	/// what was staged when it was put aside is staged again
	Restages,
	/// what a merge brings is only staged, for one commit of mine
	Squashes,
	/// a merge makes a commit also where none is needed
	MergeCommit,
	/// a branch goes also where nothing else holds its commits
	ForcesDeletion,
	/// what is deleted here goes from its remotes too
	PushesDeletion,
	/// the files stay as they are when a branch is reset
	KeepsChanges,
}

/// a box to tick in a dialog, with the words beside it and below them what it is for
#[derive(Clone, Debug)]
pub(super) struct TickBox {
	tick: Tick,
	label: String,
	purpose: Option<&'static str>,
	/// a box that can't be ticked for what the fields hold
	is_off: bool,
	/// how a box starts out that the app does not remember
	starts_on: bool,
	/// where the app remembers how i left the box, for a box that it remembers
	kept_in: Option<fn(&mut Ticks) -> &mut bool>,
}

impl TickBox {
	fn new(tick: Tick, label: impl Into<String>, purpose: Option<&'static str>) -> Self {
		Self {
			tick,
			label: label.into(),
			purpose,
			is_off: false,
			starts_on: matches!(tick, Tick::Follows | Tick::KeepsChanges),
			kept_in: None,
		}
	}

	/// the box that has a push leave git's hooks out
	fn skips_hooks(hooked: Hooked) -> Self {
		Self::new(
			Tick::SkipsHooks(hooked),
			"No Verify",
			Some(
				"Pushes with --no-verify, so the pre-push hook doesn't run. Stays on for this repository until you turn it off.",
			),
		)
	}

	/// how a box stands before i touch it: as i left it, for one that is remembered
	fn starts_ticked(&self, kept: &mut Ticks) -> bool {
		match self.kept_in {
			Some(kept_in) => *kept_in(kept),
			None => self.starts_on,
		}
	}

	/// whether one of the boxes is ticked, which one that is off never is, and nothing where it is not among them
	fn is_ticked(boxes: &[Self], ticks: &[bool], tick: Tick) -> Option<bool> {
		let place = boxes.iter().position(|tick_box| tick_box.tick == tick)?;
		Some(boxes[place].is_ticked_at(place, ticks))
	}

	/// the one rule for what a dialog shows and for what a yes to it does
	fn is_ticked_at(&self, place: usize, ticks: &[bool]) -> bool {
		!self.is_off && ticks.get(place).copied().unwrap_or_default()
	}
}

/// something that only happens after i said yes to it, with the words that ask
#[derive(Clone, Debug)]
pub struct Question {
	pub title: &'static str,
	pub text: String,
	/// what the question is about, one by one, such as the commits or the files that a yes takes away
	pub items: Vec<String>,
	/// the places of the items that stand above others as their heading
	pub headings: Vec<usize>,
	/// what is to be written, each with what it holds at first
	pub fields: Vec<(Field, String)>,
	/// the branches that a name in one of the fields can mean
	pub references: References,
	/// the branch that the question was asked of, by its name in full, because its short name can be that of another
	/// one too
	pub about: Option<OsString>,
	/// the stashes to choose from
	pub stashes: Vec<Stash>,
	/// the name of the button that says yes
	pub confirm: &'static str,
	/// what a yes starts, and nothing else does
	pub action: vcs::Action,
	/// whether a yes takes something away that no undo brings back, where the action alone does not tell
	pub is_final: bool,
}

impl Question {
	/// stands in the words for what is checked out, because no name and no path can hold it
	pub(super) const HEAD: char = '\0';
	const ITEM: f32 = 20.;
	const ITEMS_IN_SIGHT: usize = 8;
	/// how wide the names of the fields are, so that the fields stand in line
	const LABEL: f32 = 104.;
	/// what the list of remotes has for a fetch from each of them
	const EVERY_REMOTE: &'static str = "All Remotes";
	/// what the list of bookmarks has for the current change
	const CURRENT: &'static str = "@";

	/// a question that a yes or a no is the whole answer to
	pub(super) fn plain(
		title: &'static str,
		text: impl Into<String>,
		confirm: &'static str,
		action: impl Into<vcs::Action>,
	) -> Self {
		Self {
			title,
			text: text.into(),
			items: Vec::new(),
			headings: Vec::new(),
			fields: Vec::new(),
			references: References::default(),
			about: None,
			stashes: Vec::new(),
			confirm,
			action: action.into(),
			is_final: false,
		}
	}

	/// the words with the name of what is checked out now, which a yes acts on, and which can change in terminal
	/// while the question is open
	pub(super) fn naming(words: &str, session: &WeakEntity<Session>, cx: &App) -> String {
		words.replace(Self::HEAD, &Session::head_in_words(session, cx))
	}

	/// asks before the changes of the files that were meant are thrown away, where there are any that can be
	pub fn discard(status: &Status, meant: &Meant) -> Result<Option<Self>, Failure> {
		if let Head::Change { .. } = status.head {
			return Ok(Self::restore(status, &meant.files, false));
		}
		let going = Self::going(&meant.files);
		let going_back = match going.files.len() {
			1 => going.called(),
			count => format!("{count} files"),
		};
		let text = format!("This takes {going_back} back to the last commit. Undo brings the changes back.");
		Self::throwing_away(status, &going, "Discard Local Changes", text, "Discard Changes")
	}

	/// asks before every change of the working copy is thrown away, where there is any that can be
	pub fn discard_all(status: &Status) -> Result<Option<Self>, Failure> {
		if let Head::Change { .. } = status.head {
			return Ok(Self::restore(status, &Vec::from_iter(&status.files), true));
		}
		let going = Self::going(&Vec::from_iter(&status.files));
		let text = String::from("Takes every tracked file back to the last commit. Undo brings the changes back.");
		Self::throwing_away(status, &going, "Discard All Local Changes", text, "Discard All Changes")
	}

	/// the same in the words of jj, where files go back to what the parents of the current change have of them
	fn restore(status: &Status, files: &[&FileStatus], is_all: bool) -> Option<Self> {
		// the files of a submodule are in a repository of their own
		let is_changed =
			|file: &FileStatus| !file.submodule && matches!(file.state, FileState::InChange { change: Some(_), .. });
		let names = files.iter().filter(|file| is_changed(file)).flat_map(|file| file.staged_names()).collect::<Vec<_>>();
		// a file and a folder of one name can't both be there, so what stands in the place goes back too
		let goes = |file: &&FileStatus| {
			let mut own = file.staged_names();
			is_changed(file) && own.any(|own| names.iter().any(|name| own.starts_with(name) || name.starts_with(own)))
		};
		let going = Meant { files: status.files.iter().filter(goes).collect() };
		let (called, they_were) = match going.files.len() {
			0 => return None,
			1 => (going.called(), "it was"),
			count => (format!("{count} files"), "they were"),
		};
		let is_new = |file: &&&FileStatus| {
			matches!(file.state, FileState::InChange { change: Some(Change::Added | Change::Copied), .. })
		};
		let deleted = match (going.files.iter().filter(is_new).count(), going.files.len()) {
			(0, _) => String::new(),
			(1, 1) => String::from(" It's new, so it's deleted."),
			(1, _) => String::from(" One of them is new, so it's deleted."),
			(count, _) => format!(" {count} of them are new, so they're deleted."),
		};
		let text = format!(
			"Takes {called} back to what {they_were} before the current change.{deleted} Undo brings the changes back."
		);
		let names = going.files.iter().flat_map(|file| file.staged_names()).cloned().collect();
		let (title, names, what) = match is_all {
			true => ("Restore All Files", None, String::from("all files")),
			false => ("Restore Files", Some(names), called),
		};
		Some(Self::plain(title, text, "Restore", jj::Action::Restore(Restored { names, what })))
	}

	/// the refusal that every discard ends in while nothing can be saved first: before the first commit, with a
	/// file in conflict, or with a file that is only announced to git
	/// said in the place of a question, because no answer to it could be acted on
	pub fn can_save(status: &Status) -> Result<(), Failure> {
		let blocks = |file: &FileStatus| match file.state {
			FileState::Conflicted(_) => true,
			// between the index and the folder git shows a file as new, renamed or copied only where it was
			// announced
			FileState::Changed { unstaged, .. } => matches!(unstaged, Some(Change::Added | Change::Renamed | Change::Copied)),
			FileState::Untracked | FileState::InChange { .. } => false,
		};
		match matches!(status.head, Head::Unborn { .. }) || status.files.iter().any(blocks) {
			true => Err(Failure::NothingToSaveIn),
			false => Ok(()),
		}
	}

	/// the files whose changes a discard can throw away: the ones that git tracks, without the submodules, whose
	/// files are in a repository of their own
	fn going<'files>(files: &[&'files FileStatus]) -> Meant<'files> {
		let changed = files.iter().filter(|file| matches!(file.state, FileState::Changed { .. }) && !file.submodule);
		Meant { files: changed.copied().collect() }
	}

	/// the question of a discard of whole files, or the refusal where nothing could be saved first
	/// a file that stands in the way is looked for on the disk by the discard itself, before it writes anything
	fn throwing_away(
		status: &Status,
		going: &Meant,
		title: &'static str,
		text: String,
		confirm: &'static str,
	) -> Result<Option<Self>, Failure> {
		if going.files.is_empty() {
			return Ok(None);
		}
		Self::can_save(status)?;
		// a file goes under every name that a change of it is staged under
		let names = going.files.iter().flat_map(|file| file.staged_names());
		let discard = Action::Discard(names.cloned().collect(), Upto::Commit);
		Ok(Some(Self::plain(title, text, confirm, discard)))
	}

	/// asks before some lines of a diff of what is not staged are thrown away
	pub fn discard_lines(diff: &FileDiff, lines: BTreeSet<LineId>) -> Self {
		Self::plain(
			"Discard These Changes?",
			"This throws away the whole hunk, or only the lines you picked. Undo brings them back.",
			"Discard Changes",
			Action::DiscardLines(diff.clone(), lines),
		)
	}

	/// asks before some lines of the current change go back to what its parents have
	pub fn restore_lines(diff: &FileDiff, lines: BTreeSet<LineId>) -> Self {
		Self::plain(
			"Restore These Lines?",
			"Takes the whole hunk, or only the lines you picked, back to the parent of the current change. Undo brings them back.",
			"Restore",
			jj::Action::RestoreLines(jj::Part { file: diff.clone(), lines }),
		)
	}

	/// asks before a commit that no branch will hold, which is also the case while a rebase waits
	pub fn commit(head: &Head, action: Action) -> Option<Self> {
		matches!(head, Head::Detached { .. }).then(|| {
			Self::plain(
				"Commit to a Detached HEAD?",
				"HEAD is detached, so no branch has this commit yet. If a rebase is in progress, the commit is part of it. If not, create a branch first, or the commit is easy to lose track of.",
				"Commit",
				action,
			)
		})
	}

	/// asks before an amend replaces a commit that others may have, and not for a commit that is mine alone
	pub fn amend(rewrite: &Rewrite, action: Action) -> Option<Self> {
		let differ =
			"Amending only replaces the commit here. After that \0 and the remote have diverged, and Git will reject a push.";
		let (title, text, names, confirm) = match rewrite {
			Rewrite::Local => return None,
			Rewrite::Shared(names) => {
				let have = match names.len() {
					1 => "This remote branch already has",
					_ => "These remote branches already have",
				};
				let text = format!(
					"{have} the last commit, so others may have it too. {differ} Others keep the old commit until someone overwrites the remote branch, and then whatever they built on it no longer fits. Undo brings the old commit back here."
				);
				("Amend a Pushed Commit?", text, names, "Amend Anyway")
			}
			Rewrite::Main(names) => {
				let text = format!(
					"The last commit is already on the remote, on a main branch that others build on. {differ} Overwriting a main branch on the remote takes the commit out from under everyone who has it. Undo brings the old commit back here."
				);
				("Rewrite the History of a Main Branch?", text, names, "Rewrite History")
			}
		};
		Some(Self { items: names.clone(), ..Self::plain(title, text, confirm, action) })
	}

	/// asks how the changes of a commit are taken back
	pub fn revert(commit: &str) -> Self {
		Self::plain(
			"Revert Commit",
			"Reverts the changes of this commit on \0. The commit itself stays in the history.",
			"Revert",
			Action::Revert(OsString::from(commit), Lands::Staged),
		)
	}

	/// asks how the changes of a commit are brought here
	pub fn cherry_pick(commit: &str) -> Self {
		Self::plain(
			"Cherry-Pick Commit",
			"Applies the changes of this commit to \0.",
			"Cherry-Pick",
			Action::CherryPick(vec![OsString::from(commit)], Lands::Staged),
		)
	}

	/// asks for the name of a branch that starts at a branch, a tag or a commit
	pub fn create_branch(start: &str) -> Self {
		Self {
			fields: vec![(Field::Name, String::new()), (Field::StartingPoint, String::from(start))],
			..Self::plain(
				"Create New Branch",
				"Creates a local branch at the revision you enter.",
				"Create Branch",
				Action::CreateBranch(NewBranch {
					name: OsString::new(),
					start: OsString::from(start),
					tracks: false,
					checks_out: true,
				}),
			)
		}
	}

	/// the question with something else in one of its fields than it starts out with
	pub fn with(mut self, field: Field, holds: &str) -> Self {
		let mut fields = self.fields.iter_mut();
		if let Some((_, held)) = fields.find(|(asked, _)| *asked == field) {
			*held = String::from(holds);
		}
		self
	}

	/// the question with the branch in full that one of its fields starts out with
	pub fn about(self, branch: OsString) -> Self {
		let about = Some(branch);
		Self { about, ..self }
	}

	/// what the fields start with
	#[cfg(test)]
	pub fn holds(&self) -> Vec<&str> {
		self.fields.iter().map(|(_, holds)| holds.as_str()).collect()
	}

	/// the question with the names to choose from, which also tell where the name of a remote ends
	pub fn among(mut self, references: References) -> Self {
		// most of the time a rebase in jj goes to the trunk
		if let [(Field::Bookmark, holds)] = &mut self.fields[..]
			&& holds.is_empty()
		{
			let stands = |trunk: &&str| {
				let mut mine = references.branches.iter();
				mine.any(|bookmark| bookmark.name == **trunk && bookmark.also_at.is_none())
			};
			let mine = references.trunk().filter(stands).map(String::from);
			let theirs = || references.shown(&References::full("refs/remotes", references.defaults.first()?));
			*holds = mine.or_else(theirs).unwrap_or_default();
		}
		if let Some(about) = &self.about
			&& let Some(shown) = references.shown(about)
		{
			for field in [Field::Branch, Field::StartingPoint, Field::Revision] {
				self = self.with(field, &shown);
			}
		}
		if let [(Field::RemoteBranch, followed), (Field::Name, name)] = &mut self.fields[..]
			&& let Some(own) = references.own_name(followed)
		{
			*name = own;
		}
		// one that starts at a branch on a remote is mostly mine for it, so it has the name it has there
		if let Some(theirs) = self.starts_at_theirs()
			&& let Some(own) = references.own_name(&theirs)
		{
			self = self.with(Field::Name, &own);
		}
		Self { references, ..self }
	}

	/// the name of the branch on a remote that a new branch of mine starts at, where it is about one
	fn starts_at_theirs(&self) -> Option<String> {
		let theirs = self.about.as_ref()?.to_string_lossy();
		let theirs = theirs.strip_prefix("refs/remotes/")?;
		matches!(self.action.git(), Some(Action::CreateBranch(_))).then(|| String::from(theirs))
	}

	/// what the sheet says while it holds a name from a remote that a branch of mine has already
	fn taken(&self, texts: &[&str]) -> Option<String> {
		self.starts_at_theirs()?;
		let name = self.written(Field::Name, texts)?;
		let mut mine = self.references.branches.iter().map(|branch| &branch.name);
		// the disk of a mac mostly takes two names for one where only the case of a letter differs
		let taken = mine.find(|mine| mine.eq_ignore_ascii_case(name))?;
		let taken = taken.display();
		Some(format!("You already have a branch named \u{201c}{taken}\u{201d}. Choose another name."))
	}

	/// asks for the name of a branch of mine that follows one on a remote, which the new branch has at first
	pub fn track(remote_branch: &str) -> Self {
		// the name of a remote mostly ends at the first slash, and where it does not, the list of remotes says so
		let name = remote_branch.split_once('/');
		let name = name.map_or(remote_branch, |(_, name)| name);
		Self {
			fields: vec![(Field::RemoteBranch, String::from(remote_branch)), (Field::Name, String::from(name))],
			..Self::plain(
				"Track Remote Branch",
				"Creates a local branch that tracks the remote branch you pick.",
				"Create",
				Action::CreateBranch(NewBranch {
					name: OsString::from(name),
					start: OsString::from(remote_branch),
					tracks: true,
					checks_out: false,
				}),
			)
		}
	}

	/// asks which remote to fetch from, which is all of them at first
	pub fn fetch() -> Self {
		Self {
			fields: vec![(Field::Remote, String::from(Self::EVERY_REMOTE))],
			..Self::plain(
				"Fetch",
				"Fetches from the remote you pick. Your local branches don't change.",
				"Fetch",
				Action::Fetch(FetchFrom::default()),
			)
		}
	}

	/// the same in a repository of jj, which has nothing to clear away, because that happens with every fetch
	pub fn fetch_jj() -> Self {
		let text = "Fetches from the remote you pick. Your bookmarks that track it move along.";
		let fields = vec![(Field::Remote, String::from(Self::EVERY_REMOTE))];
		Self { fields, ..Self::plain("Fetch", text, "Fetch", jj::Action::Fetch(Vec::new())) }
	}

	/// asks which remote branch to pull, which is the followed one at first, where there is one
	pub fn pull(references: &References) -> Self {
		let followed = references.followed();
		let followed = followed.map(|followed| followed.to_string_lossy().into_owned());
		Self {
			fields: vec![(Field::RemoteBranch, followed.unwrap_or_default())],
			..Self::plain(
				"Pull",
				"Fetches the remote branch you pick and merges it into \0.",
				"Pull",
				Action::Pull(PullFrom::default()),
			)
		}
	}

	/// asks where the checked-out branch is pushed to, or how it is published where it follows nothing, and has
	/// nothing to ask while no branch with a commit is checked out
	pub fn push(references: &References) -> Option<Self> {
		let head = references.head()?;
		let name = head.name.to_string_lossy();
		let followed = references.followed().map(|name| name.to_string_lossy());
		let place = followed.and_then(|followed| Some((references.place(&followed)?, followed)));
		let Some((place, followed)) = place else {
			return Some(Self::publish(&name));
		};
		Some(Self {
			fields: vec![(Field::Destination, followed.into_owned())],
			..Self::plain(
				"Push HEAD",
				// the push names the branch, so it stays this one whatever is checked out by then
				format!("Pushes \u{201c}{name}\u{201d} to the remote branch you pick."),
				"Push HEAD",
				Action::Push(PushTo {
					branch: References::full("refs/heads", &head.name),
					place,
					fetched_as: None,
					tags: false,
					follows: false,
					hooks: Hooks::Run,
				}),
			)
		})
	}

	/// asks which remote branch gets a commit and what is below it, where no branch of mine has to stand
	pub fn push_to(commit: &str, destination: Option<String>) -> Self {
		Self {
			fields: vec![(Field::Destination, destination.unwrap_or_default())],
			..Self::plain(
				"Push to Here",
				format!("Pushes {} and the commits below it. Newer commits stay here.", Commit::short(commit)),
				"Push",
				Action::Push(PushTo {
					// with a sign behind it that no name can hold, so that no branch of that name goes instead
					branch: OsString::from(format!("{commit}^{{commit}}")),
					// the one that is picked takes its place
					place: Place { remote: OsString::new(), branch: OsString::new() },
					fetched_as: None,
					tags: false,
					follows: false,
					hooks: Hooks::Run,
				}),
			)
		}
	}

	/// asks for the place and the name that a branch of mine gets on a remote
	pub fn publish(branch: &str) -> Self {
		// the usual name of the one remote that most repositories have
		let remote = "origin";
		let full = References::full("refs/heads", OsStr::new(branch));
		Self {
			fields: vec![
				(Field::LocalBranch, String::from(branch)),
				(Field::Remote, String::from(remote)),
				(Field::BranchName, String::from(branch)),
			],
			..Self::plain(
				"Push Branch",
				"Pushes your branch to the remote you pick.",
				"Push Branch",
				Action::Push(PushTo {
					branch: full.clone(),
					place: Place { remote: OsString::from(remote), branch: full },
					fetched_as: None,
					tags: false,
					follows: true,
					hooks: Hooks::Run,
				}),
			)
		}
	}

	/// a commit as a list of a question names it
	pub(super) fn named(commit: &Commit) -> String {
		let subject = commit.subject.to_string_lossy();
		format!("{} {subject}", Commit::short(&commit.hash))
	}

	/// asks before a force push takes commits away from a remote, where it would, and names each of them
	pub fn force_push(overwrite: Overwrite) -> Option<Self> {
		let lost = overwrite.replaces.len();
		let place = &overwrite.push.place;
		let branch = Repository::short(place.branch.as_bytes());
		let branch = String::from_utf8_lossy(branch);
		let named = format!("\u{201c}{}/{branch}\u{201d}", place.remote.display());
		let (commits, them) = match lost {
			0 => return None,
			1 => (String::from("this commit"), "it"),
			_ => (format!("these {lost} commits"), "them"),
		};
		let gone = |from: &str| {
			format!(
				"Force pushing removes {commits} from {from} for good, for everyone who uses this branch. Undo can't bring {them} back."
			)
		};
		let (title, text, confirm) = match overwrite.on_main {
			true => (
				"Overwrite a Main Branch on the Remote?",
				format!("{named} is a main branch that others build on. {}", gone("it")),
				"Overwrite Main Branch",
			),
			false => ("Remove Commits from the Remote?", gone(&named), "Force Push"),
		};
		Some(Self {
			items: overwrite.replaces.iter().map(Self::named).collect(),
			..Self::plain(title, text, confirm, Action::ForcePush(overwrite))
		})
	}

	/// asks what to check out, where the field starts out with the commit that is selected
	pub fn check_out_revision(selected: &str) -> Self {
		Self {
			fields: vec![(Field::Revision, String::from(selected))],
			..Self::plain(
				"Check Out Revision",
				"Checks out the revision you enter in place of \0.",
				"Check Out",
				Action::CheckOutRevision(OsString::from(selected)),
			)
		}
	}

	/// asks whether the changes that are not committed are put aside before something else is done
	pub fn stash(then: Action) -> Self {
		let now = When::exact(Some(Timestamp::now().as_second()), &TimeZone::system());
		Self {
			fields: vec![(Field::Message, String::new())],
			..Self::plain(
				"Stash Your Changes First?",
				"You have uncommitted changes. Gooey can stash them before it goes on.",
				"Stash Changes",
				Action::WithStash { message: format!("Gooey Auto-Stash: {now}"), reapplies: false, then: Box::new(then) },
			)
		}
	}

	/// asks for the words of a stash
	pub fn save_stash() -> Self {
		Self {
			fields: vec![(Field::Message, String::new())],
			..Self::plain(
				"Stash",
				"Stashes your changes and takes your files back to the last commit.",
				"Stash",
				Action::SaveStash { message: String::new(), untracked: false, paths: Vec::new() },
			)
		}
	}

	/// asks for the words of a stash that takes only some files along, and names them
	/// `changed` has every changed file of the repository, because what git does with a picked one can depend on
	/// the ones beside it
	pub fn stash_files(meant: &Meant, changed: &[FileStatus]) -> Self {
		let whose = match meant.files.len() {
			1 => meant.called(),
			count => format!("{count} files"),
		};
		// one more sentence for the picked files that git treats in another way than the sheet says, and none
		// without such a file
		let apart = |is_apart: &dyn Fn(&FileStatus) -> bool, one: &str, many: &str| {
			let files = meant.files.iter().filter(|file| is_apart(file));
			match files.collect::<Vec<_>>()[..] {
				[] => String::new(),
				[file] => {
					let name = FileRow::one_line(&file.path.to_string_lossy());
					format!(" \u{201c}{name}\u{201d} {one}")
				}
				ref files => format!(" {} of these {many}", files.len()),
			}
		};
		let submodules = apart(
			&|file| file.submodule,
			"is a submodule, which Git doesn't stash.",
			"are submodules, which Git doesn't stash.",
		);
		// git can't keep a file and a folder of one name in a stash, so what the folder lost goes along
		// the folders that lost a file are gathered in one walk, because the menu of a long list asks this for
		// every picked file each time it opens
		let gone = changed.iter().flat_map(|file| {
			// a file that was moved away is gone from its folder under its old name
			let names = file.staged_names();
			names.filter(move |name| file.is_gone || **name != file.path)
		});
		let emptied = gone.flat_map(|name| name.ancestors().skip(1)).collect::<HashSet<_>>();
		// git leaves a submodule where it is, and with it what was staged in the folder before it
		let over_folders = apart(
			&|file| !file.submodule && emptied.contains(file.path.as_path()),
			"replaced a folder, so the files you deleted or moved out of that folder are stashed too.",
			"replaced a folder, so the files you deleted or moved out of those folders are stashed too.",
		);
		let names = meant.files.iter().map(|file| file.path.to_string_lossy());
		// a file goes under every name that a change of it is staged under
		let paths = meant.files.iter().flat_map(|file| file.staged_names());
		Self {
			fields: vec![(Field::Message, String::new())],
			items: names.map(String::from).collect(),
			..Self::plain(
				"Stash",
				format!("Stashes the changes in {whose}. Your other files stay as they are.{submodules}{over_folders}"),
				"Stash",
				Action::SaveStash { message: String::new(), untracked: false, paths: paths.cloned().collect() },
			)
		}
	}

	/// asks which stash is brought back, which is the newest one unless another one was picked
	pub fn apply_stash(stashes: Vec<Stash>, picked: Option<String>) -> Self {
		let newest = stashes.first().map(|stash| stash.commit.clone());
		let stash = picked.or(newest).unwrap_or_default();
		Self {
			fields: vec![(Field::Stash, stash.clone())],
			stashes,
			..Self::plain(
				"Apply Stash",
				"Applies the stash to your files.",
				"Apply Stash",
				Action::ApplyStash { stash, staged: false, delete: false },
			)
		}
	}

	/// asks before one file of a stash is brought back
	pub fn apply_stashed_file(stash: String, file: StashedFile) -> Self {
		Self::plain(
			"Apply Stash",
			format!(
				"Applies only the stashed changes in \u{201c}{}\u{201d}. The stash stays in the list.",
				FileRow::one_line(&file.path.to_string_lossy())
			),
			"Apply Stash",
			Action::ApplyStashedFile { stash, file },
		)
	}

	pub fn delete_stash(commit: &str, name: &str) -> Self {
		Self::plain(
			"Drop Stash",
			format!("Drop the stash \u{201c}{name}\u{201d}? Undo brings it back."),
			"Drop Stash",
			Action::DeleteStash(String::from(commit)),
		)
	}

	/// what the sheet about a refusal of git says, and below that every word that git said itself
	/// gooey's own word about it, such as the name of a stash that was made on the way, stands above them
	pub(super) fn refusal(error: &Failure) -> (String, String) {
		// nothing says that it failed about a command that did what it was asked for
		let sentence = "The details are below.";
		let sentence = (!error.went_through()).then(|| String::from(sentence));
		let mut said = Vec::from_iter(sentence);
		let mut error = error;
		while let Some((remark, cause)) = error.remark() {
			said.push(remark);
			error = cause;
		}
		said.extend(SigningFailure::of(error).map(|failure| failure.to_string()));
		(said.join("\n\n"), error.to_string())
	}

	/// the title of the sheet about a refusal
	fn failed(error: &Failure) -> &'static str {
		match error.went_through() {
			true => "Not everything worked",
			false => "That didn't work",
		}
	}

	/// the one sheet for whatever git refuses, with what gooey says about it and below that the words of git, which
	/// can be selected and copied
	/// a command that helps stands between the two
	pub fn show_refusal(error: &Failure, window: &mut Window, cx: &mut App, closed: impl Fn(&mut App) + 'static) {
		let title = Self::failed(error);
		let (text, words) = Self::refusal(error);
		let helps = SigningFailure::of(error).and_then(|failure| failure.command());
		let helps = helps.or_else(|| error.login_failure()?.command());
		let helps = helps.map(SharedString::from);
		// the library calls nothing for a sheet that is closed from here, and one that it closes on return itself
		// gives the keyboard back too late, when the window has it already, so every way out is this one
		let close = Rc::new(move |window: &mut Window, cx: &mut App| {
			window.close_dialog(cx);
			closed(cx);
		});
		let words = cx.new(|cx| {
			// return closes the sheet from here too, because there is nothing to write
			TextareaState::new(window, cx).default_value(words).submit_on_enter(true)
		});
		window.open_alert_dialog(cx, move |alert, _, cx| {
			let theme = cx.theme();
			let words =
				Textarea::new(&words).readonly(true).h(px(160.)).font_family(theme.mono_font_family.clone()).text_xs();
			let (clicked, returned, escaped) = (close.clone(), close.clone(), close.clone());
			let last = Button::new("close")
				.primary()
				.label("Close")
				.debug_selector(|| String::from("close"))
				.on_click(move |_, window, cx| clicked(window, cx));
			alert
				.bg(Gooey::sheet(cx))
				.centered()
				.width(px(520.))
				.icon(Icon::new(IconName::TriangleAlert).text_color(theme.warning))
				.title(title)
				.description(text.clone())
				.children(helps.clone().map(|helps| CopiedLine::new("helps", helps)))
				.child(div().text_sm().child("Details"))
				.child(words)
				.footer(DialogFooter::new().child(last))
				.on_ok(move |_, window, cx| {
					returned(window, cx);
					false
				})
				.on_cancel(move |_, window, cx| {
					escaped(window, cx);
					false
				})
		});
	}

	/// the names to choose from in a field that takes no other, and nothing for one to write in
	fn choices(&self, field: Field) -> Option<Vec<SharedString>> {
		let shown = |name: &OsString| SharedString::from(name.to_string_lossy().into_owned());
		let references = &self.references;
		Some(match field {
			Field::RemoteBranch | Field::Destination => {
				// a pull or a push needs to know the place on the remote, which a name does not always tell
				let needs_a_place = matches!(self.action.git(), Some(Action::Pull(_) | Action::Push(_)));
				let branches = references.remote_branches.iter();
				let branches = branches.filter(|branch| !needs_a_place || references.place_of(branch).is_some());
				branches.map(|branch| shown(&branch.name)).collect()
			}
			Field::LocalBranch => {
				let branches = references.branches.iter();
				branches.map(|branch| shown(&branch.name)).collect()
			}
			Field::Branch => {
				let mine = references.branches.iter().filter(|branch| !branch.is_head);
				let mine = mine.map(|branch| shown(&branch.name));
				let theirs = references.remote_branches.iter();
				let theirs = theirs.map(|branch| References::full("refs/remotes", &branch.name));
				let theirs = theirs.filter_map(|theirs| references.shown(&theirs));
				mine.chain(theirs.map(SharedString::from)).collect()
			}
			Field::Bookmark => {
				// one in conflict stands at two places
				let mine = references.branches.iter().filter(|bookmark| bookmark.also_at.is_none());
				let mine = mine.map(|bookmark| References::full("refs/heads", &bookmark.name));
				let theirs = references.remote_branches.iter();
				let every = mine.chain(theirs.map(|theirs| References::full("refs/remotes", &theirs.name)));
				let every = every.filter_map(|full| references.shown(&full)).map(SharedString::from);
				let copies = matches!(self.action, vcs::Action::Jj(jj::Action::Duplicate { .. }));
				copies.then_some(SharedString::from(Self::CURRENT)).into_iter().chain(every).collect()
			}
			Field::LocalTag => references.tags.iter().map(|tag| shown(&tag.name)).collect(),
			Field::Remote => {
				let every = matches!(&self.action, vcs::Action::Git(Action::Fetch(_)) | vcs::Action::Jj(jj::Action::Fetch(_)));
				let every = every.then_some(SharedString::from(Self::EVERY_REMOTE));
				every.into_iter().chain(references.remotes.iter().map(shown)).collect()
			}
			Field::Stash => {
				let commits = self.stashes.iter().map(|stash| &stash.commit);
				commits.map(SharedString::from).collect()
			}
			_ => return None,
		})
	}

	/// how one of the names to choose from is written in the list, which only a stash is not named by itself in
	fn shown(&self, means: &SharedString) -> SharedString {
		let mut stashes = self.stashes.iter();
		let stash = stashes.find(|stash| stash.commit == *means);
		stash.map_or(means.clone(), |stash| SharedString::from(stash.message.to_string_lossy().into_owned()))
	}

	/// which of the names is chosen at first: the one that the field starts out with, or the first remote where none
	/// has that name, and nothing where a wrong guess would send or bring something else
	fn chosen_at_first(field: Field, holds: &str, choices: &[SharedString]) -> Option<usize> {
		let first = (field == Field::Remote && !choices.is_empty()).then_some(0);
		choices.iter().position(|choice| choice == holds).or(first)
	}

	fn asks_for(&self, wanted: Field) -> bool {
		self.fields.iter().any(|(field, _)| *field == wanted)
	}

	/// whether the boxes stand under a heading that is as i left it, and closed at first
	fn folds_the_boxes(&self) -> bool {
		self.asks_for(Field::Destination)
	}

	/// what stands in one of the fields, and nothing where the question has no such field
	pub(super) fn written<'texts>(&self, field: Field, texts: &'texts [&str]) -> Option<&'texts str> {
		let mut fields = self.fields.iter().zip(texts);
		let ((_, shown), text) = fields.find(|((asked, _), _)| *asked == field)?;
		// what i leave alone stays as it is, such as the address of a folder whose name ends in a space
		Some(if text == shown { text } else { text.trim() })
	}

	/// the boxes of the question, by what its fields hold
	pub(super) fn tick_boxes(&self, texts: &[&str]) -> Vec<TickBox> {
		let only_applied = Some("If this is off, the changes are only staged and you commit them yourself.");
		if let vcs::Action::Jj(jj::Action::Name(Naming::Delete { remotes, .. })) = &self.action
			&& !remotes.is_empty()
			&& !self.is_final
		{
			return vec![TickBox::new(Tick::PushesDeletion, "Push the Deletion", None)];
		}
		let never_again = || vec![TickBox::new(Tick::NeverAgain, "Don't ask again", None)];
		if let vcs::Action::Jj(jj::Action::RestoreLines(_)) = &self.action {
			return never_again();
		}
		let Some(action) = self.action.git() else {
			return Vec::new();
		};
		match action {
			Action::DiscardLines(..) => never_again(),
			Action::Revert(..) => {
				vec![TickBox::new(Tick::Commits, "Commit the revert right away", only_applied)]
			}
			Action::CherryPick(..) => {
				vec![TickBox::new(Tick::Commits, "Commit the cherry-pick right away", only_applied)]
			}
			Action::CreateBranch(_) => {
				let Some(start) = self.written(Field::StartingPoint, texts) else {
					return Vec::new();
				};
				let is_branch = self.references.branch(start).is_some();
				let label = match is_branch {
					true => format!("Track Branch \u{201c}{start}\u{201d}"),
					false => String::from("Track Branch"),
				};
				vec![
					TickBox {
						is_off: !is_branch,
						// as git does by itself
						starts_on: (self.about.as_ref()).is_some_and(|about| self.references.is_fetched(about)),
						..TickBox::new(Tick::Tracks, label, Some("Push and pull use that branch from then on."))
					},
					TickBox {
						kept_in: Some(|ticks| &mut ticks.checks_out),
						..TickBox::new(Tick::ChecksOut, "Check Out Branch", Some("Switches to it right away."))
					},
				]
			}
			Action::Fetch(_) => vec![TickBox {
				kept_in: Some(|ticks| &mut ticks.prunes),
				..TickBox::new(
					Tick::Prunes,
					"Prune Stale Remote Branches",
					Some("Removes the remote branches here that no longer exist on the remote. Undo brings them back."),
				)
			}],
			Action::Pull(_) => vec![TickBox {
				kept_in: Some(|ticks| &mut ticks.rebases),
				..TickBox::new(Tick::Rebases, "Rebase Instead of Merge", Some("Rebases \0 onto the fetched branch."))
			}],
			// a push that stops at a commit neither takes what stands above it along nor replaces anything
			Action::Push(push) if push.branch.as_bytes().ends_with(b"^{commit}") => vec![TickBox::skips_hooks(Hooked::Push)],
			Action::Push(_) if self.folds_the_boxes() => vec![
				TickBox::new(Tick::Tags, "Push All Tags", Some("Pushes your local tags too.")),
				TickBox::new(
					Tick::Forces,
					"Force Push",
					Some(
						"Pushes even if it isn't a fast-forward. Commits that only the remote branch has are gone from it then.",
					),
				),
				TickBox::skips_hooks(Hooked::Push),
			],
			Action::Push(_) if self.asks_for(Field::BranchName) => vec![
				TickBox::new(
					Tick::Follows,
					"Track the Remote Branch",
					Some("Push and pull use the new remote branch from then on."),
				),
				TickBox::skips_hooks(Hooked::Publish),
			],
			Action::Merge(..) => vec![
				TickBox::new(
					Tick::Squashes,
					"Squash Commits",
					Some("Stages the changes without a commit. You commit them yourself."),
				),
				TickBox {
					kept_in: Some(|ticks| &mut ticks.merge_commits),
					..TickBox::new(
						Tick::MergeCommit,
						"Always Create a Merge Commit",
						Some("Even when the merge could be a fast-forward."),
					)
				},
			],
			Action::DeleteBranch(..) => {
				vec![TickBox::new(Tick::ForcesDeletion, "Force Deletion", None)]
			}
			Action::Reset { .. } if self.asks_for(Field::Revision) => vec![TickBox::new(
				Tick::KeepsChanges,
				"Keep Changes",
				Some("The changes of the removed commits stay in your working tree."),
			)],
			// a file that was picked goes along whether git tracks it or not
			Action::SaveStash { paths, .. } if paths.is_empty() => vec![TickBox {
				kept_in: Some(|ticks| &mut ticks.untracked),
				..TickBox::new(
					Tick::Untracked,
					"Include Untracked Files",
					Some("If this is off, untracked files stay where they are."),
				)
			}],
			Action::ApplyStash { .. } => vec![
				TickBox {
					kept_in: Some(|ticks| &mut ticks.deletes),
					..TickBox::new(Tick::Deletes, "Drop the Stash Afterwards", None)
				},
				TickBox {
					kept_in: Some(|ticks| &mut ticks.restages),
					..TickBox::new(Tick::Restages, "Restore Staged Changes", None)
				},
			],
			// what a pull brings and what was put aside for it are not mixed
			Action::WithStash { then, .. } if !matches!(**then, Action::Pull(_)) => vec![TickBox {
				kept_in: Some(|ticks| &mut ticks.reapplies),
				..TickBox::new(Tick::Reapplies, "Apply the Stash Afterwards", None)
			}],
			_ => Vec::new(),
		}
	}

	/// the boxes while some of them are ticked, where one can turn off another that git does not take with it
	fn boxes_beside(&self, ticks: &[bool], texts: &[&str]) -> Vec<TickBox> {
		let mut boxes = self.tick_boxes(texts);
		let is_ticked = |tick| TickBox::is_ticked(&boxes, ticks, tick) == Some(true);
		let (squashes, commits) = (is_ticked(Tick::Squashes), is_ticked(Tick::MergeCommit));
		for tick_box in &mut boxes {
			match tick_box.tick {
				Tick::Squashes => tick_box.is_off = commits,
				Tick::MergeCommit => tick_box.is_off = squashes,
				_ => {}
			}
		}
		boxes
	}

	/// what a yes starts, by the boxes and the fields in the dialog, and nothing while a field that is needed is
	/// empty
	pub(super) fn chosen(&self, ticks: &[bool], texts: &[&str]) -> Option<vcs::Action> {
		match &self.action {
			vcs::Action::Git(_) => self.answered(ticks, texts).map(vcs::Action::from),
			vcs::Action::Jj(jj::Action::Fetch(_)) => {
				let remotes = match self.written(Field::Remote, texts)? {
					Self::EVERY_REMOTE => self.references.remotes.clone(),
					remote => vec![OsString::from(self.references.remote(remote)?)],
				};
				Some(jj::Action::Fetch(remotes).into())
			}
			vcs::Action::Jj(jj::Action::Rebase { moved, .. }) if self.asks_for(Field::Bookmark) => {
				Some(jj::Action::Rebase { moved: moved.clone(), onto: self.destination(texts)? }.into())
			}
			vcs::Action::Jj(jj::Action::Duplicate { target, .. }) => {
				Some(jj::Action::Duplicate { target: target.clone(), onto: self.destination(texts)? }.into())
			}
			vcs::Action::Jj(jj::Action::Name(naming)) => {
				let boxes = self.tick_boxes(texts);
				let pushes = TickBox::is_ticked(&boxes, ticks, Tick::PushesDeletion) != Some(false);
				Some(jj::Action::Name(self.with_names(naming, texts, pushes)?).into())
			}
			vcs::Action::Jj(jj::Action::Remote(remoting)) => {
				Some(jj::Action::Remote(self.with_remotes(remoting, texts)?).into())
			}
			// no other question about jj has a box or a field
			action @ vcs::Action::Jj(_) => Some(action.clone()),
		}
	}

	/// the bookmark that was chosen
	fn destination(&self, texts: &[&str]) -> Option<jj::Target> {
		match self.written(Field::Bookmark, texts)? {
			Self::CURRENT => Some(jj::Target::Current),
			bookmark => jj::Target::named(&self.references.branch(bookmark)?, &self.references),
		}
	}

	/// the same for an action of git, and nothing for one of jj
	pub fn answered(&self, ticks: &[bool], texts: &[&str]) -> Option<Action> {
		let boxes = self.boxes_beside(ticks, texts);
		let is_ticked = |tick: Tick| TickBox::is_ticked(&boxes, ticks, tick);
		let lands = match is_ticked(Tick::Commits) {
			Some(true) => Lands::Committed,
			_ => Lands::Staged,
		};
		// only a box that is there and ticked leaves the hooks out
		let skips = [Hooked::Push, Hooked::Publish].map(|hooked| is_ticked(Tick::SkipsHooks(hooked)));
		let hooks = match skips.contains(&Some(true)) {
			true => Hooks::Skipped,
			false => Hooks::Run,
		};
		// a word that is needed, and nothing while there is none
		let needed = |field: Field| {
			let written = self.written(field, texts);
			written.filter(|written| !written.is_empty())
		};
		let mine = |shown| Some(References::full("refs/heads", self.references.mine(shown)?));
		Some(match self.action.git()?.clone() {
			Action::Revert(commit, _) => Action::Revert(commit, lands),
			Action::CherryPick(commits, _) => Action::CherryPick(commits, lands),
			Action::CreateBranch(asked) => {
				let start = match needed(Field::RemoteBranch) {
					// a branch of mine with the same name is not meant
					Some(theirs) => References::full("refs/remotes", &self.references.theirs(theirs)?.name),
					None => self.references.revision(needed(Field::StartingPoint)?)?,
				};
				Action::CreateBranch(NewBranch {
					name: OsString::from(needed(Field::Name)?),
					tracks: is_ticked(Tick::Tracks).unwrap_or(asked.tracks),
					checks_out: is_ticked(Tick::ChecksOut).unwrap_or(asked.checks_out),
					start,
				})
			}
			Action::Fetch(_) => Action::Fetch(FetchFrom {
				remote: match needed(Field::Remote)? {
					Self::EVERY_REMOTE => None,
					remote => Some(OsString::from(self.references.remote(remote)?)),
				},
				prunes: is_ticked(Tick::Prunes)?,
			}),
			Action::Pull(_) => Action::Pull(PullFrom {
				place: Some(self.references.place(needed(Field::RemoteBranch)?)?),
				rebases: is_ticked(Tick::Rebases)?,
			}),
			Action::Push(asked) if self.folds_the_boxes() => {
				let destination = self.references.theirs(needed(Field::Destination)?)?;
				Action::Push(PushTo {
					place: self.references.place_of(destination)?,
					fetched_as: Some(References::full("refs/remotes", &destination.name)),
					tags: is_ticked(Tick::Tags).unwrap_or_default(),
					hooks,
					..asked
				})
			}
			Action::Push(asked) if self.asks_for(Field::LocalTag) => {
				let tag = self.references.tag(needed(Field::LocalTag)?)?;
				let tag = References::full("refs/tags", tag);
				Action::Push(PushTo {
					branch: tag.clone(),
					place: Place { remote: OsString::from(self.references.remote(needed(Field::Remote)?)?), branch: tag },
					..asked
				})
			}
			Action::Push(asked) if self.asks_for(Field::RemoteBranch) => Action::Push(PushTo {
				branch: mine(needed(Field::LocalBranch)?)?,
				place: self.references.place(needed(Field::RemoteBranch)?)?,
				..asked
			}),
			Action::Push(_) => Action::Push(PushTo {
				branch: mine(needed(Field::LocalBranch)?)?,
				place: Place {
					remote: OsString::from(self.references.remote(needed(Field::Remote)?)?),
					branch: References::full("refs/heads", OsStr::new(needed(Field::BranchName)?)),
				},
				fetched_as: None,
				tags: false,
				follows: is_ticked(Tick::Follows)?,
				hooks,
			}),
			Action::CheckOutRevision(_) => Action::CheckOutRevision(OsString::from(needed(Field::Revision)?)),
			Action::Merge(..) => {
				let commit = match (is_ticked(Tick::Squashes)?, is_ticked(Tick::MergeCommit)?) {
					(true, _) => MergeCommit::Never,
					(false, true) => MergeCommit::Always,
					(false, false) => MergeCommit::WhenNeeded,
				};
				Action::Merge(self.references.branch(needed(Field::Branch)?)?, commit)
			}
			// the question that warns about others has no field
			Action::Rebase(_, risk) if self.asks_for(Field::Branch) => {
				Action::Rebase(self.references.branch(needed(Field::Branch)?)?, risk)
			}
			Action::RenameBranch { from, .. } => {
				let to = OsString::from(needed(Field::Name)?);
				// a name that is no text is only shown as well as it can be, and to leave that alone changes nothing
				(to != *from.to_string_lossy()).then_some(Action::RenameBranch { from, to })?
			}
			Action::RenameRemote { from, .. } => {
				let to = OsString::from(needed(Field::Name)?);
				(to != *from.to_string_lossy()).then_some(Action::RenameRemote { from, to })?
			}
			Action::RenameRemoteBranch(shown, _) => {
				let to = needed(Field::Name)?;
				let is_new = References::full("refs/heads", OsStr::new(to)) != *shown.place.branch.to_string_lossy();
				is_new.then(|| Action::RenameRemoteBranch(shown, OsString::from(to)))?
			}
			Action::AddRemote { .. } => Action::AddRemote {
				name: OsString::from(needed(Field::Name)?),
				address: OsString::from(needed(Field::Address)?),
			},
			Action::EditRemote { shown, fetch: old_fetch, push: old_push } => {
				let fetch = OsString::from(needed(Field::Address)?);
				let push = needed(Field::PushAddress).map(OsString::from);
				let is_new = fetch != old_fetch || push != old_push;
				is_new.then_some(Action::EditRemote { shown, fetch, push })?
			}
			// the question that warns about others has no field
			Action::Reset { asked, .. } if self.asks_for(Field::Revision) => Action::Reset {
				to: self.references.revision(needed(Field::Revision)?)?,
				keeps_changes: is_ticked(Tick::KeepsChanges)?,
				asked,
			},
			Action::DeleteBranch(branch, _) => {
				let own_commits = match is_ticked(Tick::ForcesDeletion)? {
					true => OwnCommits::GiveUp,
					false => OwnCommits::Keep,
				};
				Action::DeleteBranch(branch, own_commits)
			}
			Action::CreateTag(_) => Action::CreateTag(NewTag {
				name: OsString::from(needed(Field::Name)?),
				revision: self.references.revision(needed(Field::Revision)?)?,
				message: needed(Field::TagMessage).map(String::from),
			}),
			Action::WithStash { message, reapplies, then } => Action::WithStash {
				message: needed(Field::Message).map_or(message, String::from),
				reapplies: is_ticked(Tick::Reapplies).unwrap_or(reapplies),
				then,
			},
			Action::SaveStash { paths, .. } => Action::SaveStash {
				message: needed(Field::Message).map(String::from).unwrap_or_default(),
				untracked: is_ticked(Tick::Untracked).unwrap_or_default(),
				paths,
			},
			Action::ApplyStash { .. } => Action::ApplyStash {
				stash: String::from(needed(Field::Stash)?),
				staged: is_ticked(Tick::Restages)?,
				delete: is_ticked(Tick::Deletes)?,
			},
			action => action,
		})
	}

	/// the button that does the thing itself and leaves out what the question offers to do before it
	fn otherwise(&self) -> Option<(&'static str, vcs::Action)> {
		match self.action.git()? {
			Action::WithStash { then, .. } => Some(("Don't Stash", then.as_ref().clone().into())),
			_ => None,
		}
	}

	/// the look of the button that says yes: the pink of a main button, and red for what rewrites history that others
	/// have or can't be undone
	pub(super) fn variant(&self) -> ButtonVariant {
		let action = match self.action.git() {
			_ if self.is_final => return ButtonVariant::Danger,
			None => {
				let forces = matches!(self.action, vcs::Action::Jj(jj::Action::Rebase { moved: jj::Moved::Immutable(_), .. }));
				return if forces { ButtonVariant::Danger } else { ButtonVariant::Primary };
			}
			Some(action) => action,
		};
		match action {
			Action::Commit(..)
			| Action::Revert(..)
			| Action::CherryPick(..)
			| Action::CheckOutRevision(_)
			| Action::WithStash { .. }
			| Action::CreateBranch(_)
			| Action::Fetch(_)
			| Action::Pull(_)
			| Action::Push(_)
			| Action::Merge(..)
			| Action::RenameBranch { .. }
			| Action::DeleteBranch(..)
			| Action::CreateTag(_)
			| Action::DeleteTag(_)
			| Action::Discard(..)
			| Action::DiscardLines(..)
			| Action::SaveStash { .. }
			| Action::ApplyStash { .. }
			| Action::ApplyStashedFile { .. }
			| Action::DeleteStash(_)
			| Action::AddRemote { .. }
			| Action::EditRemote { .. }
			| Action::RenameRemote { .. }
			| Action::RemoveRemote(_) => ButtonVariant::Primary,
			// only one that takes nothing along
			Action::RemoveWorktree(_, stake) if *stake == AtStake::default() => ButtonVariant::Primary,
			// the one that asks for the branch, and not the one that warns about others
			Action::Rebase(..) if self.asks_for(Field::Branch) => ButtonVariant::Primary,
			Action::Reset { .. } if self.asks_for(Field::Revision) => ButtonVariant::Primary,
			_ => ButtonVariant::Danger,
		}
	}

	/// asks in a dialog over the window, and starts what a yes starts only when its button is pressed
	pub fn ask(
		self,
		session: &WeakEntity<Session>,
		window: &mut Window,
		cx: &mut App,
		yes: impl Fn(Answer, &mut Window, &mut App) + 'static,
	) {
		if Session::drops_question(session, window, cx) {
			return;
		}
		let items = self.items.iter().map(SharedString::from);
		let items = items.collect::<Rc<[_]>>();
		let inputs = self.fields.iter();
		let inputs =
			inputs.map(|(field, holds)| (*field, Filled::new(&self, *field, holds, window, cx))).collect::<Rc<[_]>>();
		let filled = |wanted: Field| {
			let found = inputs.iter().find(|(field, _)| *field == wanted);
			found.map(|(_, filled)| filled.clone())
		};
		// another branch to publish brings its own name along
		if let (Some(Filled::Chosen(branch)), Some(Filled::Written(name))) =
			(filled(Field::LocalBranch), filled(Field::BranchName))
		{
			window
				.subscribe(&branch, cx, move |_, event, window, cx| {
					let SelectEvent::Confirm(chosen) = event;
					if let Some(chosen) = chosen {
						name.update(cx, |name, cx| name.set_value(chosen.clone(), window, cx));
					}
				})
				.detach();
		}
		let holds = self.fields.iter().map(|(_, holds)| holds.as_str());
		let boxes = self.tick_boxes(&holds.collect::<Vec<_>>());
		let mut kept = *cx.default_global::<Ticks>();
		let folder = Self::folder(session, cx);
		let ticks = boxes.iter().map(|tick_box| match (tick_box.tick, &folder) {
			(Tick::SkipsHooks(hooked), Some(folder)) => SettingsFile::skips_hooks(folder, hooked, cx),
			_ => tick_box.starts_ticked(&mut kept),
		});
		let ticks = ticks.collect::<Vec<_>>();
		// a box that is ticked before i touched it is never out of sight
		let shows_boxes = !self.folds_the_boxes() || kept.push_options || ticks.contains(&true);
		let shows_boxes = Rc::new(Cell::new(shows_boxes));
		let ticks = Rc::new(RefCell::new(ticks));
		let (question, yes, session) = (Rc::new(self), Rc::new(yes), session.clone());
		// what the dialog holds now, as a yes to it
		let answered = {
			let (question, ticks, inputs) = (question.clone(), ticks.clone(), inputs.clone());
			Rc::new(move |cx: &App| {
				let texts = inputs.iter().map(|(_, filled)| filled.text(cx));
				let texts = texts.collect::<Vec<_>>();
				let texts = texts.iter().map(SharedString::as_str).collect::<Vec<_>>();
				let ticks = ticks.borrow();
				let boxes = question.boxes_beside(&ticks, &texts);
				let taken = question.taken(&texts);
				(question.chosen(&ticks, &texts), boxes, taken)
			})
		};
		// says yes and closes the dialog, which stays open while something that is needed is missing
		let answer = {
			let (answered, ticks, yes) = (answered.clone(), ticks.clone(), yes.clone());
			Rc::new(move |window: &mut Window, cx: &mut App| {
				let (Some(action), boxes, _) = answered(cx) else {
					return;
				};
				let is_ticked = |tick| TickBox::is_ticked(&boxes, &ticks.borrow(), tick).unwrap_or_default();
				let answer = Answer { action, never_again: is_ticked(Tick::NeverAgain), forces: is_ticked(Tick::Forces) };
				// first, because a question that a yes leads to asks nothing while this one is open
				window.close_dialog(cx);
				yes(answer, window, cx);
			})
		};
		window.open_alert_dialog(cx, move |alert, _, cx| {
			let (action, boxes, taken) = answered(cx);
			let fields = inputs.iter().map(|(field, filled)| Self::field_row(*field, filled, &answer));
			let taken = taken.map(|taken| {
				div().mt_3().pl(px(Self::LABEL + 8.)).text_sm().text_color(cx.theme().muted_foreground).child(taken)
			});
			let has_fields = !inputs.is_empty();
			let folds = question.folds_the_boxes();
			let options = folds.then(|| Self::options_row(&shows_boxes, cx));
			let boxes = boxes.into_iter().enumerate();
			let boxes = boxes.filter(|_| shows_boxes.get());
			let boxes = boxes.map(|(place, tick_box)| {
				Self::tick_row(place, tick_box, &ticks, &session, cx)
					// in line with the fields
					.when(has_fields, |row| row.pl(px(Self::LABEL + 8.)))
			});
			let otherwise = question.otherwise();
			let cancel = Button::new("cancel").on_click(|_, window, cx| window.close_dialog(cx));
			let cancel = match otherwise {
				// it stands apart from the two buttons that go on
				Some(_) => cancel.label("Abort").mr_auto(),
				None => cancel.label("Cancel"),
			};
			let otherwise = otherwise.map(|(label, action)| {
				let yes = yes.clone();
				Button::new("otherwise").label(label).on_click(move |_, window, cx| {
					window.close_dialog(cx);
					let answer = Answer { action: action.clone(), never_again: false, forces: false };
					yes(answer, window, cx);
				})
			});
			let variant = question.variant();
			let confirmed = answer.clone();
			let confirm = Button::new("ok")
				.debug_selector(|| String::from("yes"))
				.label(question.confirm)
				.with_variant(variant)
				.off(action.is_none())
				.on_click(move |_, window, cx| confirmed(window, cx));
			let answer = answer.clone();
			alert
				.bg(Gooey::sheet(cx))
				.centered()
				.title(Self::naming(question.title, &session, cx))
				.description(Self::naming(&question.text, &session, cx))
				.children((!items.is_empty()).then(|| question.item_list(&items, cx)))
				.children(fields)
				.children(taken)
				.children(options)
				.children(boxes)
				.footer(DialogFooter::new().child(cancel).children(otherwise).child(confirm))
				// return says yes from wherever the focus is, but a red button wants to be pressed itself
				// a dialog that the library closes at a yes gives the keys back too late, and the window has them
				// by then instead of the list that had them
				.on_ok(move |_, window, cx| {
					if variant == ButtonVariant::Primary {
						answer(window, cx);
					}
					false
				})
		});
	}

	/// the folder of the repository that a question is about, unless that was closed behind it
	fn folder(session: &WeakEntity<Session>, cx: &App) -> Option<PathBuf> {
		let session = session.upgrade()?;
		Some(session.read(cx).repository.folder().to_path_buf())
	}

	/// the heading that the boxes of a dialog stand under, which opens and closes them
	fn options_row(shows_boxes: &Rc<Cell<bool>>, cx: &App) -> Div {
		let shown = shows_boxes.clone();
		let arrow = match shown.get() {
			true => IconName::ChevronDown,
			false => IconName::ChevronRight,
		};
		let options = Button::new("options")
			.debug_selector(|| String::from("options"))
			.accessibility_label("Options")
			.custom(Gooey::quiet(cx))
			.small()
			.child(h_flex().gap_1().child(Icon::new(arrow).xsmall()).child("Options"))
			.on_click(move |_, window, cx| {
				shown.set(!shown.get());
				cx.update_global(|kept: &mut Ticks, _| kept.push_options = shown.get());
				window.refresh();
			});
		h_flex().mt_3().child(options)
	}

	/// a field with its name in front of it
	fn field_row(field: Field, filled: &Filled, answer: &Rc<impl Fn(&mut Window, &mut App) + 'static>) -> Div {
		let answer = answer.clone();
		let is_tall = matches!(filled, Filled::Lines(_));
		let filled = match filled {
			Filled::Written(input) => Input::new(input).aria_label(field.to_string()).into_any_element(),
			Filled::Lines(lines) => Textarea::new(lines).aria_label(field.to_string()).h(px(72.)).into_any_element(),
			Filled::Chosen(select) => Select::new(select).accessibility_label(field.to_string()).into_any_element(),
		};
		let label = div().flex_none().w(px(Self::LABEL)).text_right().child(field.to_string());
		h_flex()
			.mt_3()
			.gap_2()
			.when(is_tall, |row| row.items_start())
			// return in a list that is closed is the return of the dialog
			.on_action(move |_: &PressMain, window, cx| answer(window, cx))
			.child(label)
			.child(div().flex_1().min_w_0().child(filled))
	}

	/// a box with what it is for below it, which notes down in its place among the ticks how i leave it
	fn tick_row(
		place: usize,
		tick_box: TickBox,
		ticks: &Rc<RefCell<Vec<bool>>>,
		session: &WeakEntity<Session>,
		cx: &App,
	) -> Div {
		let (clicked, asked_in) = (ticks.clone(), session.clone());
		let is_ticked = tick_box.is_ticked_at(place, &ticks.borrow());
		let label = tick_box.label.clone();
		let checkbox =
			Checkbox::new(("tick-box", place)).label(tick_box.label).checked(is_ticked).off(tick_box.is_off).on_click(
				move |now: &bool, window, cx| {
					clicked.borrow_mut()[place] = *now;
					if let Some(kept_in) = tick_box.kept_in {
						cx.update_global(|ticks: &mut Ticks, _| *kept_in(ticks) = *now);
					}
					if let Tick::SkipsHooks(hooked) = tick_box.tick
						&& let Some(folder) = Self::folder(&asked_in, cx)
					{
						SettingsFile::skip_hooks(&folder, hooked, *now, cx);
					}
					window.refresh();
				},
			);
		let purpose = tick_box.purpose.map(|purpose| {
			div()
				// in line with the words beside the box
				.pl_6()
				.text_sm()
				.text_color(cx.theme().muted_foreground)
				.child(Self::naming(purpose, session, cx))
		});
		let checkbox = div().debug_selector(|| format!("box {label}")).child(checkbox);
		v_flex().mt_3().gap_1().child(checkbox).children(purpose)
	}

	/// every item, however many there are, of which only the ones in sight are drawn
	fn item_list(&self, items: &Rc<[SharedString]>, cx: &App) -> impl IntoElement + use<> {
		let (listed, headings) = (items.clone(), self.headings.clone());
		// half a line at the end shows that there are more, which can be under another heading
		let items_in_sight = match items.len() {
			count if count > Self::ITEMS_IN_SIGHT => Self::ITEMS_IN_SIGHT as f32 + 0.5,
			count => count as f32,
		};
		let list = uniform_list("asked-about", items.len(), move |range: Range<usize>, _, _| {
			let items = listed.iter().enumerate();
			let items = items.skip(range.start).take(range.len());
			// a name that is too long for its line loses its middle, because the remote stands at its start
			// and what tells the branches apart at its end
			let items = items.map(|(place, item)| {
				let is_below = !headings.is_empty() && !headings.contains(&place);
				let line = div()
					.h(px(Self::ITEM))
					.overflow_hidden()
					.whitespace_nowrap()
					.debug_selector(|| format!("item {item}"))
					.when(headings.contains(&place), |line| line.font_weight(FontWeight::SEMIBOLD))
					.when(is_below, |line| line.pl_3());
				let item = Text::new(("item", place).into(), FileRow::one_line(item));
				line.text_ellipsis_middle().child(item)
			});
			items.collect::<Vec<_>>()
		})
		.h(px(Self::ITEM * items_in_sight));
		div().px_2().py_1().rounded_md().bg(cx.theme().muted).text_sm().child(list)
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{Field, Question, Tick, TickBox},
		crate::{
			command::{Effect, Invocation},
			git::{
				Action, Done, Hooks, Lands, LastCommit, NewBranch, Overwrite, PullFrom, PushTo, Rewrite, Risk, Side, SignOff,
				Stash, StashedFile, Upto,
			},
			jj,
			sandbox::Sandbox,
			settings::{Hooked, Settings, SettingsFile, Ticks},
			ui::{
				file_row::{FileRow, Meant},
				session::Session,
			},
			vcs::{
				self, Change, Conflict, Failure, FileDiff, FileState, FileStatus, Head, LineId, Place, References, Status,
			},
		},
		gpui::{AppContext, Empty, Modifiers, TestAppContext, VisualTestContext, point, px},
		gpui_component::{Root, WindowExt, button::ButtonVariant},
		std::{
			cell::RefCell,
			collections::{BTreeMap, BTreeSet},
			ffi::{OsStr, OsString},
			fs,
			os::unix::ffi::OsStrExt,
			path::{Path, PathBuf},
			rc::Rc,
		},
	};

	impl Question {
		/// what git says about the branches of a folder of the sandbox
		fn references_of(sandbox: &Sandbox, folder: &Path) -> References {
			smol::block_on(sandbox.open(folder).references()).expect("references")
		}

		/// the boxes as they stand at first, each with the words beside it and the ones below
		pub fn boxes_at_first(&self, kept: &mut Ticks) -> Vec<(String, bool, &'static str)> {
			let texts = self.fields.iter().map(|(_, holds)| holds.as_str());
			let boxes = self.tick_boxes(&texts.collect::<Vec<_>>()).into_iter();
			let boxes = boxes.map(|tick_box| {
				let is_ticked = tick_box.starts_ticked(kept);
				(tick_box.label, is_ticked, tick_box.purpose.unwrap_or_default())
			});
			boxes.collect()
		}

		/// the files that a yes throws the changes of away, staged or not
		pub fn discarded(&self) -> Vec<PathBuf> {
			match self.action.git() {
				Some(Action::Discard(paths, Upto::Commit)) => paths.clone(),
				other => panic!("no discard up to the commit: {other:?}"),
			}
		}

		fn lines(lines: &[(usize, usize)]) -> BTreeSet<LineId> {
			let lines = lines.iter().map(|(hunk, line)| LineId { hunk: *hunk, line: *line });
			lines.collect()
		}

		fn conflicted(path: &str) -> FileStatus {
			FileStatus { state: FileState::Conflicted(Conflict::BothModified), ..FileRow::modified(path) }
		}

		/// what git says about a branch with commits where these files changed
		fn status(files: &[FileStatus]) -> Status {
			Status {
				head: Head::Branch { branch: OsString::from("topic"), commit: String::from("abc") },
				upstream: None,
				stashes: 0,
				files: files.to_vec(),
			}
		}

		/// the question before the changes of some files of a status are thrown away, which is not refused
		fn of(files: &[FileStatus], meant: &[usize]) -> Option<Self> {
			let meant = Meant { files: meant.iter().map(|index| &files[*index]).collect() };
			Self::discard(&Self::status(files), &meant).expect("no refusal")
		}

		/// what git says about a folder of the sandbox
		fn read(sandbox: &Sandbox, folder: &Path) -> Status {
			smol::block_on(sandbox.open(folder).status()).expect("a status")
		}
	}

	#[test]
	fn failed_test_title_never_denies_what_the_text_says_went_through() {
		let hook = || Failure::HookFailedAfterwards(Box::new(Failure::NothingToSaveIn));
		let under_a_stash = Failure::StashKept { message: String::from("mine"), cause: Box::new(hook()) };
		for error in [hook(), under_a_stash] {
			assert_eq!(Question::failed(&error), "Not everything worked");
		}
		let refused = Failure::NothingToSaveIn;
		assert_eq!(Question::failed(&refused), "That didn't work");
	}

	#[test]
	fn answered_test_unticked_only_stages_and_ticked_commits_the_one_commit() {
		// a hash of a sha-256 repository stays whole
		let hash = "0123456789abcdef".repeat(4);
		for (question, words) in [
			(Question::revert(&hash), "Commit the revert right away"),
			(Question::cherry_pick(&hash), "Commit the cherry-pick right away"),
		] {
			let [tick_box] = &question.tick_boxes(&[])[..] else {
				panic!("one box");
			};
			assert_eq!(tick_box.label, words);
			assert!(tick_box.purpose.is_some_and(|purpose| purpose.starts_with("If this is off")));
			for (ticked, expected) in [(false, Lands::Staged), (true, Lands::Committed)] {
				let (hashes, lands) = match question.answered(&[ticked], &[]) {
					Some(Action::Revert(hash, lands)) if question.title == "Revert Commit" => (vec![hash], lands),
					Some(Action::CherryPick(hashes, lands)) if question.title == "Cherry-Pick Commit" => (hashes, lands),
					other => panic!("{}: {other:?}", question.title),
				};
				assert_eq!(hashes, [OsString::from(&hash)]);
				assert_eq!(lands, expected, "{}", question.title);
			}
		}
	}

	#[test]
	fn answered_test_no_branch_without_a_name_and_the_name_as_typed_otherwise() {
		let hash = "0123456789abcdef".repeat(4);
		let question = Question::create_branch(&hash);
		assert_eq!(question.text, "Creates a local branch at the revision you enter.");
		assert_eq!(question.fields, [(Field::Name, String::new()), (Field::StartingPoint, hash.clone())]);
		for nameless in ["", " ", "\t\n "] {
			let answered = question.answered(&[false, true], &[nameless, &hash]);
			assert!(answered.is_none(), "{nameless:?}: {answered:?}");
		}
		// a name that git would refuse or read as an option is git's to refuse, and is not changed on the way
		for (typed, name) in [
			("topic", "topic"),
			("  feature/gr\u{f6}\u{df}e ", "feature/gr\u{f6}\u{df}e"),
			("--force", "--force"),
			("two words", "two words"),
			("@{-1}", "@{-1}"),
		] {
			for checks_out in [true, false] {
				let Some(Action::CreateBranch(branch)) = question.answered(&[false, checks_out], &[typed, &hash]) else {
					panic!("no branch for {typed:?}");
				};
				let expected =
					NewBranch { name: OsString::from(name), start: OsString::from(&hash), tracks: false, checks_out };
				assert_eq!(branch, expected, "{typed:?}");
			}
		}
	}

	#[test]
	fn discard_test_one_file_is_named_and_goes_back_to_the_commit() {
		let file = FileRow::file("src/main window.rs", Some(Change::Modified), Some(Change::Modified));
		let question = Question::of(&[file], &[0]).expect("something to discard");
		assert_eq!(question.title, "Discard Local Changes");
		assert_eq!(
			question.text,
			"This takes \u{201c}main window.rs\u{201d} back to the last commit. Undo brings the changes back."
		);
		assert_eq!(question.confirm, "Discard Changes");
		assert_eq!(question.discarded(), [PathBuf::from("src/main window.rs")]);
	}

	#[test]
	fn discard_test_files_are_counted_and_what_can_not_go_is_left_out() {
		let renamed = FileStatus {
			original: Some(PathBuf::from("old name")),
			..FileRow::file("new name", Some(Change::Renamed), Some(Change::Modified))
		};
		let files = [
			FileRow::modified("-dash"),
			FileRow::file("added", Some(Change::Added), None),
			FileRow::file("copied", Some(Change::Copied), Some(Change::Modified)),
			FileRow::file("gone", None, Some(Change::Deleted)),
			FileRow::file("staged gone", Some(Change::Deleted), None),
			renamed,
			FileRow::untracked("not tracked"),
			FileRow::untracked("line\nfeed"),
		];
		let question = Question::of(&files, &[0, 1, 2, 3, 4, 5, 6, 7]).expect("something to discard");
		assert_eq!(question.text, "This takes 6 files back to the last commit. Undo brings the changes back.");
		// a renamed file goes under both of its names, and no file that git doesn't track is named, because git
		// would turn the whole discard down for it
		let expected = ["-dash", "added", "copied", "gone", "staged gone", "old name", "new name"];
		assert_eq!(question.discarded(), expected.map(PathBuf::from));
		// with nothing that can go there is no question
		let one = Question::of(&files, &[0, 6]).expect("something to discard");
		assert_eq!(one.discarded(), [PathBuf::from("-dash")]);
		assert!(Question::of(&files, &[6, 7]).is_none());
		assert!(Question::of(&files, &[]).is_none());
	}

	#[test]
	fn discard_test_file_that_git_stopped_tracking_is_one_file_and_not_two() {
		let moved =
			FileStatus { original: Some(PathBuf::from("src/old")), ..FileRow::file("src/new", Some(Change::Renamed), None) };
		let files = [
			FileRow::file("kept", Some(Change::Deleted), None),
			FileRow::untracked("kept"),
			moved,
			// a new file under the name that the renamed file had
			FileRow::untracked("src/old"),
			FileRow::untracked("other"),
		];
		// whether the lines of the files in the folder were meant too or not, the same names go
		for meant in [&[0, 2][..], &[0, 1, 2, 3]] {
			let question = Question::of(&files, meant).expect("something to discard");
			assert!(question.text.contains(" 2 files "), "{}", question.text);
			let expected = ["kept", "src/old", "src/new"].map(PathBuf::from);
			assert_eq!(question.discarded(), expected, "{meant:?}");
		}
		// the line of the file in the folder alone is nothing that a discard takes
		assert!(Question::of(&files, &[1]).is_none());
	}

	#[test]
	fn discard_test_untracked_file_of_the_same_name_is_overwritten_and_undo_brings_it_back() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("twin", &[("kept", b"old\n"), ("other", b"1\n")]);
		sandbox.git(&folder, &["rm", "--quiet", "--cached", "kept"]);
		fs::write(folder.join("kept"), b"my new work\n").expect("written");
		let start = sandbox.snapshot(&folder);
		let status = Question::read(&sandbox, &folder);
		let question = Question::discard_all(&status);
		let question = question.expect("no refusal").expect("something to discard");
		// the line of the deleted file alone asks the same
		let deleted = status.files.iter();
		let deleted = deleted.filter(|file| file.state != FileState::Untracked);
		let alone = Question::discard(&status, &Meant { files: deleted.collect() });
		let alone = alone.expect("no refusal").expect("something to discard");
		assert_eq!(alone.discarded(), question.discarded());
		let discarded = sandbox.apply(&folder, question.action.clone());
		assert!(matches!(discarded, Ok(Done::Discarded(_))), "{discarded:?}");
		assert_eq!(fs::read(folder.join("kept")).expect("readable"), b"old\n");
		assert!(matches!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(_))));
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn discard_test_new_file_under_the_old_name_of_a_renamed_one_comes_back_with_undo() {
		let sandbox = Sandbox::new();
		let content = &b"long enough\nfor git to see\nthat it is the same file\n"[..];
		let folder = sandbox.committed("renamed twin", &[("old name", content)]);
		sandbox.git(&folder, &["mv", "old name", "new name"]);
		fs::write(folder.join("old name"), b"my new work\n").expect("written");
		let start = sandbox.snapshot(&folder);
		let question = Question::discard_all(&Question::read(&sandbox, &folder));
		let question = question.expect("no refusal").expect("something to discard");
		let discarded = sandbox.apply(&folder, question.action.clone());
		assert!(matches!(discarded, Ok(Done::Discarded(_))), "{discarded:?}");
		assert_eq!(fs::read(folder.join("old name")).expect("readable"), content);
		assert!(matches!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(_))));
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn can_save_test_nothing_is_asked_where_the_discard_would_be_refused_whatever_the_answer() {
		let renamed = FileStatus {
			original: Some(PathBuf::from("moved by hand")),
			..FileRow::file("announced under a new name", None, Some(Change::Renamed))
		};
		let blocking = [
			Question::conflicted("in conflict"),
			FileRow::file("announced", None, Some(Change::Added)),
			FileRow::file("announced copy", None, Some(Change::Copied)),
			renamed,
		];
		let refused = Err(Failure::NothingToSaveIn);
		for blocking in blocking {
			// the file that blocks is one that was not meant, and is still the end of every discard
			let files = [FileRow::modified("changed"), blocking, FileRow::untracked("new")];
			let status = Question::status(&files);
			assert_eq!(Question::can_save(&status), refused.clone().map(|_| ()));
			let one = Meant { files: vec![&files[0]] };
			let asked = Question::discard(&status, &one).map(|question| question.map(|_| ()));
			assert_eq!(asked, refused.clone(), "{files:?}");
			let asked = Question::discard_all(&status).map(|question| question.map(|_| ()));
			assert_eq!(asked, refused.clone(), "{files:?}");
			// where nothing was meant that a discard takes, there is nothing to refuse
			let none = Meant { files: vec![&files[2]] };
			assert!(matches!(Question::discard(&status, &none), Ok(None)));
		}
		// before the first commit
		let unborn = Status {
			head: Head::Unborn { branch: OsString::from("main") },
			..Question::status(&[FileRow::file("added", Some(Change::Added), None)])
		};
		assert_eq!(Question::can_save(&unborn), Err(Failure::NothingToSaveIn));
		assert!(matches!(Question::discard_all(&unborn), Err(Failure::NothingToSaveIn)));
		// every other change is one that can be saved
		let fine = [
			FileRow::modified("changed"),
			FileRow::file("added", Some(Change::Added), Some(Change::Modified)),
			FileRow::file("gone", Some(Change::Deleted), None),
			FileRow::file("kind", None, Some(Change::TypeChanged)),
			FileRow::untracked("new"),
		];
		assert_eq!(Question::can_save(&Question::status(&fine)), Ok(()));
		assert_eq!(Question::can_save(&Question::status(&[])), Ok(()));
	}

	#[test]
	fn can_save_test_refuses_exactly_where_the_discard_itself_refuses() {
		let sandbox = Sandbox::new();
		let discard = |folder: &Path| {
			let all = Action::Discard(vec![PathBuf::from("changed")], Upto::Commit);
			sandbox.apply(folder, all).map(|_| ())
		};
		// a file that was moved by hand and announced under its new name
		let content = &b"long enough\nfor git to see\nthat it is the same file\n"[..];
		let folder = sandbox.committed("announced", &[("changed", b"1\n"), ("old name", content)]);
		fs::write(folder.join("changed"), b"2\n").expect("written");
		assert_eq!(Question::can_save(&Question::read(&sandbox, &folder)), Ok(()));
		fs::rename(folder.join("old name"), folder.join("new name")).expect("moved");
		sandbox.git(&folder, &["add", "--intent-to-add", "new name"]);
		// a file in conflict
		let conflict = sandbox.with_other_branch("conflict");
		sandbox.commit(&conflict, "changed", "1\n");
		sandbox.commit(&conflict, "file", "3\n");
		fs::write(conflict.join("changed"), b"2\n").expect("written");
		let merge = Invocation::git(Effect::Writes, &conflict, &["merge", "other"]);
		assert!(!sandbox.run(merge).succeeded());
		// no commit yet
		let unborn = sandbox.repository("unborn");
		fs::write(unborn.join("changed"), b"1\n").expect("written");
		sandbox.git(&unborn, &["add", "changed"]);
		for folder in [folder, conflict, unborn] {
			let start = sandbox.snapshot(&folder);
			let status = Question::read(&sandbox, &folder);
			assert_eq!(Question::can_save(&status), Err(Failure::NothingToSaveIn), "{status:?}");
			assert!(matches!(Question::discard_all(&status), Err(Failure::NothingToSaveIn)), "{status:?}");
			assert_eq!(discard(&folder), Err(Failure::NothingToSaveIn), "{status:?}");
			assert_eq!(sandbox.snapshot(&folder), start);
		}
	}

	#[test]
	fn discard_all_test_every_changed_file_goes_and_untracked_files_stay() {
		let files = [FileRow::modified("a"), FileRow::untracked("new"), FileRow::file("b", Some(Change::Added), None)];
		let all = |files: &[FileStatus]| Question::discard_all(&Question::status(files)).expect("no refusal");
		let question = all(&files).expect("something to discard");
		assert_eq!(question.title, "Discard All Local Changes");
		assert_eq!(question.text, "Takes every tracked file back to the last commit. Undo brings the changes back.");
		assert_eq!(question.confirm, "Discard All Changes");
		assert_eq!(question.discarded(), ["a", "b"].map(PathBuf::from));
		assert!(all(&files[1..2]).is_none());
		assert!(all(&[]).is_none());
	}

	#[test]
	fn discard_all_test_no_changes_nothing_yes_discards_every_change_and_undo_brings_it_back() {
		let sandbox = Sandbox::new();
		let names = ["-dash", "with space", "\u{fc}ml\u{e4}ut", "line\nfeed", "old name", "gone"];
		let files = names.map(|name| (name, &b"long enough\nfor git to see\nthat it is the same file\n"[..]));
		let folder = sandbox.committed("discard all", &files);
		for name in ["-dash", "with space", "\u{fc}ml\u{e4}ut", "line\nfeed"] {
			fs::write(folder.join(name), b"changed\r\nwithout a line feed").expect("written");
		}
		sandbox.git(&folder, &["add", "--", "with space"]);
		fs::write(folder.join("with space"), b"changed again\n").expect("written");
		sandbox.git(&folder, &["mv", "old name", "new name"]);
		fs::remove_file(folder.join("gone")).expect("removed");
		fs::write(folder.join("staged new"), b"in no commit\n").expect("written");
		sandbox.git(&folder, &["add", "staged new"]);
		fs::write(folder.join("not tracked"), b"nowhere else\n").expect("written");
		let start = sandbox.snapshot(&folder);
		let question = Question::discard_all(&Question::read(&sandbox, &folder));
		let question = question.expect("no refusal").expect("something to discard");
		// the question alone, as after cancel, has changed nothing
		assert_eq!(sandbox.snapshot(&folder), start);
		assert_eq!(sandbox.undoable(&folder), Ok(None));
		let discarded = sandbox.apply(&folder, question.action.clone());
		assert!(matches!(discarded, Ok(Done::Discarded(_))), "{discarded:?}");
		// everything is as the commit has it, and the one file that git doesn't track is still there
		assert_eq!(sandbox.text(&folder, &["status", "--porcelain"]), "?? \"not tracked\"");
		assert_eq!(fs::read(folder.join("not tracked")).expect("readable"), b"nowhere else\n");
		assert!(!folder.join("staged new").exists());
		assert!(matches!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(_))));
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn discard_lines_test_yes_means_exactly_the_lines_that_were_picked() {
		let diff = "diff --git a/f b/f\n--- a/f\n+++ b/f\n@@ -1 +1 @@\n-two\n+2\n";
		let files = FileDiff::parse(diff.as_bytes()).expect("a readable diff");
		let question = Question::discard_lines(&files[0], Question::lines(&[(0, 1)]));
		assert_eq!(question.title, "Discard These Changes?");
		assert_eq!(question.text, "This throws away the whole hunk, or only the lines you picked. Undo brings them back.");
		assert_eq!(question.confirm, "Discard Changes");
		let Some(Action::DiscardLines(diff, lines)) = question.action.git() else { panic!("{:?}", question.action) };
		assert_eq!((diff, lines), (&files[0], &Question::lines(&[(0, 1)])));
	}

	#[test]
	fn commit_test_only_a_commit_that_no_branch_would_hold_is_asked_about() {
		let action = || Action::Commit(String::from("message"), SignOff::Yes, Hooks::Run);
		let commit = String::from("abc");
		let branch = OsString::from("topic");
		let on_branch = Head::Branch { branch: branch.clone(), commit: commit.clone() };
		assert!(Question::commit(&on_branch, action()).is_none());
		assert!(Question::commit(&Head::Unborn { branch }, action()).is_none());
		let question = Question::commit(&Head::Detached { commit }, action()).expect("a question");
		assert_eq!(question.title, "Commit to a Detached HEAD?");
		assert_eq!(
			question.text,
			"HEAD is detached, so no branch has this commit yet. If a rebase is in progress, the commit is part of it. If not, create a branch first, or the commit is easy to lose track of."
		);
		assert_eq!(question.confirm, "Commit");
		assert!(matches!(
			question.action.git(),
			Some(Action::Commit(message, SignOff::Yes, Hooks::Run)) if message == "message"
		));
	}

	#[test]
	fn commit_test_while_a_rebase_waits_the_commit_is_asked_about_too() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("rebasing");
		sandbox.commit(&folder, "file", "mine\n");
		let commit = Action::Commit(String::from("solved"), SignOff::No, Hooks::Run);
		let before = Question::read(&sandbox, &folder);
		assert!(Question::commit(&before.head, commit.clone()).is_none());
		let rebase = Invocation::git(Effect::Writes, &folder, &["rebase", "other"]);
		assert!(!sandbox.run(rebase).succeeded());
		let waiting = Question::read(&sandbox, &folder);
		assert!(Question::commit(&waiting.head, commit).is_some());
	}

	#[test]
	fn discard_lines_test_yes_takes_out_the_picked_lines_and_undo_brings_them_back() {
		let sandbox = Sandbox::new();
		let before = "one\ntwo\nthree\nfour\nfive\nsix\nseven\neight\nnine\nten\neleven\ntwelve\n";
		let folder = sandbox.committed("lines", &[("a file", before.as_bytes())]);
		let after = "one\n2\nthree\nfour\nfive\nsix\nseven\neight\nnine\nten\neleven\ntwelve\nnew\n";
		fs::write(folder.join("a file"), after).expect("written");
		let start = sandbox.snapshot(&folder);
		let repository = sandbox.open(&folder);
		let diff = Sandbox::shown(&repository, Side::Unstaged, "a file");
		// the second chunk as a whole, which is the one new line at the end
		let question = Question::discard_lines(&diff, Question::lines(&[(1, 3)]));
		assert_eq!(sandbox.snapshot(&folder), start);
		let discarded = sandbox.apply(&folder, question.action.clone());
		assert!(matches!(discarded, Ok(Done::Discarded(_))), "{discarded:?}");
		assert_eq!(fs::read_to_string(folder.join("a file")).expect("readable"), after.replace("new\n", ""));
		assert!(matches!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(_))));
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn variant_test_only_what_takes_a_commit_from_others_is_red_and_leaves_return_unheard() {
		let last =
			LastCommit { hash: String::from("abc"), message: String::from("old message\n"), rewrite: Rewrite::Local };
		let amend = Action::Amend(String::from("message"), SignOff::No, Hooks::Run, last);
		for rewrite in [Rewrite::Shared(Vec::new()), Rewrite::Main(Vec::new())] {
			let question = Question::amend(&rewrite, amend.clone()).expect("a question");
			assert_eq!(question.variant(), ButtonVariant::Danger, "{rewrite:?}");
		}
		let status = Question::status(&[FileRow::modified("file")]);
		let discard = Question::discard_all(&status).expect("no refusal");
		for question in [
			discard.expect("something to discard"),
			Question::revert("abc"),
			Question::cherry_pick("abc"),
			Question::create_branch("main"),
			Question::track("origin/main"),
			Question::check_out_revision("abc"),
			Question::stash(Action::Pull(PullFrom::default())),
			Question::merge("main"),
			Question::rebase("main"),
			Question::rename_branch(OsStr::new("main")),
			Question::create_tag("main"),
			Question::delete_tag(OsStr::new("v1")),
			Question::publish_tag("v1"),
		] {
			assert_eq!(question.variant(), ButtonVariant::Primary, "{}", question.title);
		}
		// what reaches others or loses work wants its own click, which return does not give
		let rebase = |risk| Action::Rebase(OsString::from("refs/heads/main"), risk);
		for question in [
			Question::rebase_anyway(Risk::Pushed, rebase(Risk::Pushed)),
			Question::rebase_anyway(Risk::Main, rebase(Risk::Main)),
		] {
			let question = question.expect("a warning");
			assert_eq!(question.variant(), ButtonVariant::Danger, "{}", question.title);
		}
	}

	#[test]
	fn merge_test_squash_and_a_merge_commit_turn_each_other_off_as_git_takes_only_one_of_them() {
		let question = Question::merge("topic");
		assert_eq!(
			question.boxes_at_first(&mut Ticks::default()),
			[
				(String::from("Squash Commits"), false, "Stages the changes without a commit. You commit them yourself."),
				(String::from("Always Create a Merge Commit"), true, "Even when the merge could be a fast-forward."),
			]
		);
		for (ticks, off) in
			[([false, true], [true, false]), ([true, false], [false, true]), ([false, false], [false, false])]
		{
			let boxes = question.boxes_beside(&ticks, &["topic"]).into_iter();
			let is_off = boxes.map(|tick_box| tick_box.is_off);
			assert_eq!(is_off.collect::<Vec<_>>(), off, "{ticks:?}");
		}
	}

	#[test]
	fn merge_test_what_is_checked_out_is_not_offered_and_a_field_can_start_with_something_else() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("offers");
		sandbox.git(&folder, &["branch", "topic"]);
		sandbox.git(&folder, &["tag", "v1"]);
		let question = Question::merge("").among(Question::references_of(&sandbox, &folder));
		let offered = question.choices(Field::Branch).expect("a list");
		assert_eq!(offered, ["topic", "origin/main"]);
		// a wrong guess would merge something that nobody chose
		assert_eq!(Question::chosen_at_first(Field::Branch, "", &offered), None);
		assert_eq!(question.choices(Field::LocalTag).expect("a list"), ["v1"]);
		assert!(question.choices(Field::TagMessage).is_none());
		let publish = Question::publish("topic").with(Field::Remote, "fork");
		assert_eq!(publish.fields[1], (Field::Remote, String::from("fork")));
		assert_eq!(publish.fields[2], (Field::BranchName, String::from("topic")));
	}

	#[test]
	fn amend_test_commit_that_others_may_have_is_never_replaced_without_a_question() {
		let last =
			|| LastCommit { hash: String::from("abc"), message: String::from("old message\n"), rewrite: Rewrite::Local };
		let action = || Action::Amend(String::from("message"), SignOff::No, Hooks::Run, last());
		assert!(Question::amend(&Rewrite::Local, action()).is_none());
		let one = vec![String::from("origin/topic")];
		let shared = Question::amend(&Rewrite::Shared(one.clone()), action()).expect("a question");
		assert_eq!(shared.title, "Amend a Pushed Commit?");
		assert_eq!(
			shared.text,
			"This remote branch already has the last commit, so others may have it too. Amending only replaces the commit here. After that \0 and the remote have diverged, and Git will reject a push. Others keep the old commit until someone overwrites the remote branch, and then whatever they built on it no longer fits. Undo brings the old commit back here."
		);
		assert_eq!((&shared.items, shared.confirm), (&one, "Amend Anyway"));
		let two = vec![String::from("origin/topic"), String::from("fork/topic")];
		let several = Question::amend(&Rewrite::Shared(two.clone()), action()).expect("a question");
		assert!(several.text.starts_with("These remote branches already have the last commit"), "{}", several.text);
		assert_eq!(several.items, two);
		let main = vec![String::from("origin/main")];
		let rewritten = Question::amend(&Rewrite::Main(main.clone()), action()).expect("a question");
		assert_eq!(rewritten.title, "Rewrite the History of a Main Branch?");
		assert_eq!(
			rewritten.text,
			"The last commit is already on the remote, on a main branch that others build on. Amending only replaces the commit here. After that \0 and the remote have diverged, and Git will reject a push. Overwriting a main branch on the remote takes the commit out from under everyone who has it. Undo brings the old commit back here."
		);
		assert_eq!((&rewritten.items, rewritten.confirm), (&main, "Rewrite History"));
		// a yes starts the very amend that was asked about
		assert!(matches!(
			rewritten.action.git(),
			Some(Action::Amend(message, SignOff::No, Hooks::Run, asked)) if message == "message" && *asked == last()
		));
	}

	#[test]
	fn can_save_test_submodule_at_another_commit_does_not_end_every_discard_after_a_yes() {
		let sandbox = Sandbox::new();
		sandbox.with_my_config("[protocol \"file\"]\n\tallow = always\n");
		sandbox.committed("inner", &[("file", b"1\n")]);
		let folder = sandbox.committed("outer", &[("changed", b"1\n")]);
		sandbox.git(&folder, &["submodule", "--quiet", "add", "../inner", "inner"]);
		sandbox.git(&folder, &["commit", "--quiet", "--message=a submodule"]);
		sandbox.commit(&folder.join("inner"), "file", "2\n");
		fs::write(folder.join("changed"), b"2\n").expect("written");
		let question = Question::discard_all(&Question::read(&sandbox, &folder));
		let question = question.expect("no refusal").expect("something to discard");
		let discarded = sandbox.apply(&folder, question.action.clone());
		assert!(
			matches!(discarded, Ok(Done::Discarded(_))),
			"asked about {:?} and then: {discarded:?}",
			question.discarded()
		);
	}

	#[test]
	fn discard_all_test_file_that_this_disk_has_under_other_letters_comes_back_with_undo() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("other letters", &[("File", b"old\n")]);
		// a disk that takes `File` and `file` for one name has one file where the status lists two
		sandbox.git(&folder, &["rm", "--quiet", "--cached", "File"]);
		fs::rename(folder.join("File"), folder.join("file")).expect("moved");
		fs::write(folder.join("file"), b"my new work\n").expect("written");
		let question = Question::discard_all(&Question::read(&sandbox, &folder));
		let question = question.expect("no refusal").expect("something to discard");
		let discarded = sandbox.apply(&folder, question.action.clone());
		assert!(matches!(discarded, Ok(Done::Discarded(_))), "{discarded:?}");
		assert_eq!(fs::read(folder.join("File")).expect("readable"), b"old\n");
		assert!(matches!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(_))));
		assert_eq!(fs::read(folder.join("file")).expect("readable"), b"my new work\n");
	}

	#[test]
	fn discard_all_test_ignored_file_that_was_written_over_comes_back_with_undo() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("ignored and undone", &[(".env", b"KEY=old\n")]);
		sandbox.git(&folder, &["rm", "--quiet", "--cached", ".env"]);
		Sandbox::ignoring(&folder, ".env\n");
		fs::write(folder.join(".env"), b"KEY=my new secret\n").expect("written");
		let start = sandbox.snapshot(&folder);
		let question = Question::discard_all(&Question::read(&sandbox, &folder));
		let question = question.expect("no refusal").expect("something to discard");
		let discarded = sandbox.apply(&folder, question.action.clone());
		assert!(matches!(discarded, Ok(Done::Discarded(_))), "{discarded:?}");
		// how a file with secrets is taken out of a repository, and no line of the status says that it is still
		// there and is written over, so undo has to know
		assert_eq!(fs::read(folder.join(".env")).expect("readable"), b"KEY=old\n");
		assert!(matches!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(_))));
		assert_eq!(fs::read(folder.join(".env")).expect("readable"), b"KEY=my new secret\n");
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn discard_test_submodule_is_left_out() {
		let submodule = |path: &str| FileStatus { submodule: true, ..FileRow::modified(path) };
		let files =
			[FileRow::modified("changed"), submodule("inner"), submodule("vendor/other"), FileRow::untracked("new")];
		let question = Question::of(&files, &[0, 1]).expect("something to discard");
		assert!(question.text.contains("\u{201c}changed\u{201d}"));
		assert_eq!(question.discarded(), [PathBuf::from("changed")]);
		let all = Question::discard_all(&Question::status(&files));
		let all = all.expect("no refusal").expect("something to discard");
		assert_eq!(all.discarded(), [PathBuf::from("changed")]);
		// a discard changes nothing in a submodule, so with nothing else there is nothing to ask
		assert!(Question::of(&files, &[1, 2]).is_none());
	}

	#[test]
	fn discard_all_test_file_in_the_way_is_refused_after_a_yes_and_nothing_is_lost() {
		let sandbox = Sandbox::new();
		let committed = |name: &str| {
			let folder = sandbox.committed(name, &[("clean", b"1\n")]);
			fs::create_dir(folder.join("folder")).expect("a folder");
			sandbox.commit(&folder, "folder/inside", "1\n");
			folder
		};
		// a folder with a file of mine where a file of the repository was
		let folder = committed("folder in the way");
		fs::remove_file(folder.join("clean")).expect("removed");
		fs::create_dir(folder.join("clean")).expect("a folder");
		fs::write(folder.join("clean/mine"), b"nowhere else\n").expect("written");
		// a file of mine where a folder of the repository was
		let file = committed("file in the way");
		fs::remove_dir_all(file.join("folder")).expect("removed");
		fs::write(file.join("folder"), b"nowhere else\n").expect("written");
		// a folder with a file of mine under the name that a deletion or a new name in the index gave up
		let deleted = committed("in the way of a staged deletion");
		sandbox.git(&deleted, &["rm", "--quiet", "clean"]);
		let renamed = committed("in the way of an old name");
		sandbox.git(&renamed, &["mv", "clean", "moved"]);
		for folder in [&deleted, &renamed] {
			fs::create_dir(folder.join("clean")).expect("a folder");
			fs::write(folder.join("clean/mine"), b"nowhere else\n").expect("written");
		}
		// and one that git ignores, which no status lists
		let ignored = committed("ignored in the way");
		Sandbox::ignoring(&ignored, "mine\n");
		fs::remove_file(ignored.join("clean")).expect("removed");
		fs::create_dir(ignored.join("clean")).expect("a folder");
		fs::write(ignored.join("clean/mine"), b"nowhere else\n").expect("written");
		for (folder, in_the_way) in [
			(folder, "clean/mine"),
			(file, "folder"),
			(deleted, "clean/mine"),
			(renamed, "clean/mine"),
			(ignored, "clean/mine"),
		] {
			let start = sandbox.snapshot(&folder);
			let refused = Failure::UntrackedInTheWay(PathBuf::from(in_the_way));
			let question = Question::discard_all(&Question::read(&sandbox, &folder));
			let question = question.expect("no refusal").expect("something to discard");
			let discarded = sandbox.apply(&folder, question.action.clone());
			assert_eq!(discarded.err(), Some(refused));
			assert_eq!(sandbox.snapshot(&folder), start);
			assert_eq!(sandbox.undoable(&folder), Ok(None));
		}
	}

	#[test]
	fn discard_all_test_folder_where_a_new_file_was_is_in_the_way_of_nothing() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("new and gone", &[("file", b"1\n")]);
		fs::write(folder.join("new"), b"staged\n").expect("written");
		sandbox.git(&folder, &["add", "new"]);
		fs::remove_file(folder.join("new")).expect("removed");
		fs::create_dir(folder.join("new")).expect("a folder");
		fs::write(folder.join("new/mine"), b"nowhere else\n").expect("written");
		let question = Question::discard_all(&Question::read(&sandbox, &folder));
		let question = question.expect("no refusal").expect("something to discard");
		let discarded = sandbox.apply(&folder, question.action.clone());
		assert!(matches!(discarded, Ok(Done::Discarded(_))), "{discarded:?}");
		assert_eq!(fs::read(folder.join("new/mine")).expect("readable"), b"nowhere else\n");
	}

	#[test]
	fn discard_all_test_empty_folder_where_a_file_left_the_index_is_in_nobodys_way() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("empty folder", &[("kept", b"old\n")]);
		sandbox.git(&folder, &["rm", "--quiet", "--cached", "kept"]);
		fs::remove_file(folder.join("kept")).expect("removed");
		fs::create_dir(folder.join("kept")).expect("a folder");
		let question = Question::discard_all(&Question::read(&sandbox, &folder));
		let question = question.expect("no refusal").expect("something to discard");
		let discarded = sandbox.apply(&folder, question.action.clone());
		assert!(matches!(discarded, Ok(Done::Discarded(_))), "{discarded:?}");
		assert_eq!(fs::read(folder.join("kept")).expect("readable"), b"old\n");
	}

	#[test]
	fn discard_all_test_file_renamed_in_its_letters_alone_is_renamed_back_and_undone() {
		let sandbox = Sandbox::new();
		let content = &b"long enough\nfor git to see\nthat it is the same file\n"[..];
		let folder = sandbox.committed("other letters of its own", &[("File", content)]);
		// a disk that takes both names for one has the renamed file itself under the old one
		sandbox.git(&folder, &["mv", "File", "file"]);
		let question = Question::discard_all(&Question::read(&sandbox, &folder));
		let question = question.expect("no refusal").expect("something to discard");
		let start = sandbox.snapshot(&folder);
		let discarded = sandbox.apply(&folder, question.action.clone());
		assert!(matches!(discarded, Ok(Done::Discarded(_))), "{discarded:?}");
		assert_eq!(fs::read(folder.join("File")).expect("readable"), content);
		assert_eq!(sandbox.text(&folder, &["status", "--porcelain"]), "");
		assert!(matches!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(_))));
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn create_branch_test_only_a_branch_can_be_followed_and_it_goes_by_its_full_name() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("start");
		sandbox.git(&folder, &["tag", "v1"]);
		let references = smol::block_on(sandbox.open(&folder).references());
		let question = Question { references: references.expect("references"), ..Question::create_branch("main") };
		assert_eq!(question.confirm, "Create Branch");
		for (start, full, label) in [
			("main", "refs/heads/main", "Track Branch \u{201c}main\u{201d}"),
			(" origin/main ", "refs/remotes/origin/main", "Track Branch \u{201c}origin/main\u{201d}"),
			("v1", "v1", "Track Branch"),
			("HEAD~1", "HEAD~1", "Track Branch"),
		] {
			let is_branch = start != "v1" && start != "HEAD~1";
			let boxes = question.tick_boxes(&["topic", start]);
			let labels = boxes.iter().map(|tick_box| (&tick_box.label[..], tick_box.is_off));
			assert_eq!(labels.collect::<Vec<_>>(), [(label, !is_branch), ("Check Out Branch", false)]);
			// a tick from before the start was changed counts for nothing once the box is off
			let answered = question.answered(&[true, false], &["topic", start]);
			let Some(Action::CreateBranch(branch)) = answered else {
				panic!("{start}: {answered:?}");
			};
			let expected =
				NewBranch { name: OsString::from("topic"), start: OsString::from(full), tracks: is_branch, checks_out: false };
			assert_eq!(branch, expected, "{start}");
		}
		let without_a_start = question.answered(&[false, true], &["topic", " "]);
		assert!(without_a_start.is_none(), "{without_a_start:?}");
	}

	#[test]
	fn among_test_branch_that_starts_on_a_remote_has_its_name_and_follows_it_until_i_say_otherwise() {
		let sandbox = Sandbox::new();
		let (folder, elsewhere) = sandbox.with_remote("starts");
		sandbox.git(&elsewhere, &["checkout", "--quiet", "-b", "docs/x"]);
		sandbox.git(&elsewhere, &["push", "--quiet", "origin", "docs/x"]);
		sandbox.git(&folder, &["fetch", "--quiet"]);
		sandbox.git(&folder, &["tag", "v1"]);
		let references = Question::references_of(&sandbox, &folder);
		let about = |start: &str, full: &str| {
			let question = Question::create_branch(start).about(OsString::from(full));
			question.among(references.clone())
		};
		let tracks = |question: &Question| {
			let boxes = question.boxes_at_first(&mut Ticks::default());
			(boxes[0].0.clone(), boxes[0].1)
		};
		let theirs = about("origin/docs/x", "refs/remotes/origin/docs/x");
		assert_eq!(
			theirs.fields,
			[(Field::Name, String::from("docs/x")), (Field::StartingPoint, String::from("origin/docs/x")),]
		);
		let label = String::from("Track Branch \u{201c}origin/docs/x\u{201d}");
		assert_eq!(tracks(&theirs), (label, true));
		assert_eq!(theirs.taken(&["docs/x", "origin/docs/x"]), None);
		let texts = ["docs/x", "origin/docs/x"];
		let answered = theirs.answered(&[true, true], &texts).expect("a yes");
		sandbox.apply(&folder, answered).expect("created");
		let followed = ["rev-parse", "--abbrev-ref", "docs/x@{upstream}"];
		assert_eq!(sandbox.text(&folder, &followed), "origin/docs/x");
		// one that a branch of mine has already is filled in all the same, and the sheet says so until it is another
		let taken = about("origin/main", "refs/remotes/origin/main");
		assert_eq!(taken.fields[0], (Field::Name, String::from("main")));
		assert_eq!(
			taken.taken(&[" main ", "origin/main"]).as_deref(),
			Some("You already have a branch named \u{201c}main\u{201d}. Choose another name.")
		);
		assert_eq!(taken.taken(&["main2", "origin/main"]), None);
		// every other start has no name and follows nothing
		for (start, full) in [("main", "refs/heads/main"), ("v1", "refs/tags/v1")] {
			let question = about(start, full);
			assert_eq!(question.fields[0], (Field::Name, String::new()), "{start}");
			assert!(!tracks(&question).1, "{start}");
			assert_eq!(question.taken(&["main", start]), None, "{start}");
		}
		// and a tag on a remote branch is no branch
		let tag = Question::create_tag("origin/main").about(OsString::from("refs/remotes/origin/main"));
		let tag = tag.among(references.clone());
		assert_eq!(tag.fields[0], (Field::Name, String::new()));
		assert_eq!(tag.taken(&["main", "origin/main", ""]), None);
	}

	#[test]
	fn track_test_new_branch_has_the_name_and_follows_and_what_is_checked_out_stays() {
		let sandbox = Sandbox::new();
		let (folder, elsewhere) = sandbox.with_remote("track");
		sandbox.git(&elsewhere, &["checkout", "--quiet", "-b", "feature/x"]);
		sandbox.git(&elsewhere, &["push", "--quiet", "origin", "feature/x"]);
		sandbox.git(&folder, &["fetch", "--quiet"]);
		// a tag that goes by the same name does not take the place of the remote branch
		sandbox.git(&folder, &["tag", "origin/feature/x"]);
		let start = sandbox.snapshot(&folder);
		let references = smol::block_on(sandbox.open(&folder).references());
		let question = Question { references: references.expect("references"), ..Question::track("origin/feature/x") };
		assert_eq!(
			(question.title, &question.text[..], question.confirm),
			("Track Remote Branch", "Creates a local branch that tracks the remote branch you pick.", "Create")
		);
		assert_eq!(
			question.fields,
			[(Field::RemoteBranch, String::from("origin/feature/x")), (Field::Name, String::from("feature/x"))]
		);
		assert!(question.tick_boxes(&["origin/feature/x", "feature/x"]).is_empty());
		let action = question.answered(&[], &["origin/feature/x", "feature/x"]);
		let made = sandbox.apply(&folder, action.expect("both are filled in"));
		assert_eq!(made, Ok(Done::Quietly));
		assert_eq!(sandbox.snapshot(&folder), start);
		let follows = ["for-each-ref", "--format=%(upstream)", "refs/heads/feature/x"];
		assert_eq!(sandbox.text(&folder, &follows), "refs/remotes/origin/feature/x");
		// a name that is taken away again leaves the sheet without an answer
		assert!(question.answered(&[], &["origin/feature/x", ""]).is_none());
	}

	#[test]
	fn track_test_remote_branch_is_followed_where_one_of_mine_has_the_same_name() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("namesake");
		sandbox.git(&folder, &["branch", "--no-track", "origin/main"]);
		let references = Question::references_of(&sandbox, &folder);
		let question = Question::track("origin/main").among(references);
		let track = question.answered(&[], &["origin/main", "new"]);
		let made = sandbox.apply(&folder, track.expect("both are filled in"));
		assert_eq!(made, Ok(Done::Quietly));
		let follows = ["for-each-ref", "--format=%(upstream)", "refs/heads/new"];
		assert_eq!(sandbox.text(&folder, &follows), "refs/remotes/origin/main");
	}

	#[test]
	fn stash_test_words_and_each_button_starts_what_it_says() {
		let switch = || Action::Switch(OsString::from("topic"));
		let question = Question::stash(switch());
		assert_eq!(question.title, "Stash Your Changes First?");
		assert_eq!(question.text, "You have uncommitted changes. Gooey can stash them before it goes on.");
		assert_eq!(question.confirm, "Stash Changes");
		assert_eq!(question.fields, [(Field::Message, String::new())]);
		let labels = question.tick_boxes(&[""]);
		let labels = labels.iter().map(|tick_box| &tick_box.label[..]);
		assert_eq!(labels.collect::<Vec<_>>(), ["Apply the Stash Afterwards"]);
		let Some((label, vcs::Action::Git(Action::Switch(branch)))) = question.otherwise() else {
			panic!("no other button");
		};
		assert_eq!((label, branch), ("Don't Stash", OsString::from("topic")));
		for (typed, ticked) in [("", true), ("  ", false), (" half an idea ", true)] {
			let answered = question.answered(&[ticked], &[typed]);
			let Some(Action::WithStash { message, reapplies, then }) = answered else {
				panic!("{answered:?}");
			};
			assert_eq!(reapplies, ticked);
			assert!(matches!(*then, Action::Switch(branch) if branch == "topic"));
			match typed.trim() {
				"" => {
					let date = message.strip_prefix("Gooey Auto-Stash: ");
					assert!(date.is_some_and(|date| date.contains(" at ")), "{message}");
				}
				typed => assert_eq!(message, typed),
			}
		}
		// a pull has no box, and no other question has a second button
		assert!(Question::stash(Action::Pull(PullFrom::default())).tick_boxes(&[""]).is_empty());
		assert!(Question::revert("abc").otherwise().is_none());
	}

	#[test]
	fn ask_test_box_that_leaves_the_hooks_out_is_as_i_left_it_for_that_repository_and_that_push() {
		let sandbox = Sandbox::new();
		let mut app = TestAppContext::single();
		let file = sandbox.root().join("settings.json");
		let settings = || SettingsFile::open(sandbox.root().join("settings.json")).expect("settings");
		app.update(|cx| {
			gpui_component::init(cx);
			cx.set_global(settings());
		});
		let sessions = ["one", "two"].map(|name| {
			let (folder, _) = sandbox.with_remote(name);
			let session = Session::of(&sandbox, &folder, &mut app);
			(folder, session)
		});
		// what a sheet says of the box, where the sheet of a push to a branch that is there has it under a heading
		let sent = Rc::new(RefCell::new(None));
		let (_, cx) = app.add_window_view(|window, cx| Root::new(cx.new(|_| Empty), window, cx));
		let asks = |place: usize, publishes: bool, clicks: bool, cx: &mut VisualTestContext| {
			let (folder, session) = &sessions[place];
			let references = Question::references_of(&sandbox, folder);
			let question = match publishes {
				true => Question::publish("main"),
				false => Question::push(&references).expect("a branch is checked out"),
			};
			cx.update(|window, cx| {
				let (question, sent) = (question.among(references), sent.clone());
				question.ask(&session.downgrade(), window, cx, move |answer, _, _| {
					*sent.borrow_mut() = Some(answer.action);
				});
			});
			cx.run_until_parked();
			let shown = cx.debug_bounds("box No Verify");
			if let (true, Some(shown)) = (clicks, shown) {
				let on_it = point(shown.left() + px(8.), shown.center().y);
				cx.simulate_click(on_it, Modifiers::none());
				cx.run_until_parked();
			}
			let yes = cx.debug_bounds("yes").expect("a button").center();
			cx.simulate_click(yes, Modifiers::none());
			cx.run_until_parked();
			let Some(vcs::Action::Git(Action::Push(push))) = sent.borrow_mut().take() else {
				panic!("no push");
			};
			(shown.is_some(), push.hooks)
		};
		// closed under its heading while no hook is left out
		assert_eq!(asks(0, false, false, cx), (false, Hooks::Run));
		assert_eq!(asks(0, true, true, cx), (true, Hooks::Skipped));
		assert_eq!(asks(0, true, false, cx), (true, Hooks::Skipped));
		// neither the other push of this repository nor the same one of another
		assert_eq!(asks(0, false, false, cx), (false, Hooks::Run));
		assert_eq!(asks(1, true, false, cx), (true, Hooks::Run));
		let folder = sessions[0].0.clone();
		cx.update(|_, cx| SettingsFile::skip_hooks(&folder, Hooked::Push, true, cx));
		cx.run_until_parked();
		// the heading is open where a hook is left out by memory, also after a restart
		cx.update(|_, cx| cx.set_global(settings()));
		assert_eq!(asks(0, false, false, cx), (true, Hooks::Skipped));
		assert_eq!(asks(0, false, true, cx), (true, Hooks::Run));
		assert_eq!(asks(0, false, false, cx), (false, Hooks::Run));
		let kept = Settings::load(&file).expect("settings").skipped_hooks;
		let left = BTreeMap::from([(folder, BTreeSet::from([Hooked::Publish]))]);
		assert_eq!(kept, left);
	}

	#[test]
	fn options_row_test_heading_is_as_i_left_it_also_after_cancel_and_never_hides_a_tick() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("folded");
		let mut app = TestAppContext::single();
		app.update(|cx| {
			gpui_component::init(cx);
			cx.set_global(SettingsFile::open(sandbox.root().join("settings.json")).expect("a file"));
		});
		let session = Session::of(&sandbox, &folder, &mut app);
		let references = Question::references_of(&sandbox, &folder);
		let (_, cx) = app.add_window_view(|window, cx| Root::new(cx.new(|_| Empty), window, cx));
		// whether the boxes are in sight when the sheet opens, which is then cancelled after a click on the heading
		let opened = |clicks: bool, cx: &mut VisualTestContext| {
			let question = Question::push(&references).expect("a branch is checked out");
			let question = question.among(references.clone());
			cx.update(|window, cx| {
				question.ask(&session.downgrade(), window, cx, |_, _, _| {});
			});
			cx.run_until_parked();
			let are_shown = |cx: &mut VisualTestContext| cx.debug_bounds("box Force Push").is_some();
			let at_first = are_shown(cx);
			if clicks {
				let heading = cx.debug_bounds("options").expect("a heading").center();
				cx.simulate_click(heading, Modifiers::none());
				cx.run_until_parked();
				assert_eq!(are_shown(cx), !at_first);
			}
			cx.update(|window, cx| window.close_dialog(cx));
			cx.run_until_parked();
			at_first
		};
		assert!(!opened(true, cx));
		assert!(opened(false, cx), "it was left open");
		assert!(opened(true, cx));
		assert!(!opened(false, cx), "it was left closed");
		// a box that is ticked by memory shows, which is no wish of mine to have the heading open
		cx.update(|_, cx| SettingsFile::skip_hooks(&folder, Hooked::Push, true, cx));
		assert!(opened(false, cx));
		cx.update(|_, cx| SettingsFile::skip_hooks(&folder, Hooked::Push, false, cx));
		assert!(!opened(false, cx));
	}

	#[test]
	fn tick_boxes_test_each_box_that_is_remembered_has_a_place_of_its_own() {
		let kept_in = |question: Question| {
			let boxes = question.tick_boxes(&["", ""]);
			let places = boxes.into_iter().map(|tick_box| {
				let mut ticks = Ticks {
					reapplies: false,
					checks_out: false,
					rebases: false,
					prunes: false,
					untracked: false,
					deletes: false,
					restages: false,
					hides_reads: false,
					merge_commits: false,
					push_options: false,
					uses_jj: false,
				};
				if let Some(kept_in) = tick_box.kept_in {
					*kept_in(&mut ticks) = true;
				}
				(ticks.reapplies, ticks.checks_out, ticks.rebases, ticks.prunes, ticks.merge_commits)
			});
			places.collect::<Vec<_>>()
		};
		let switch = Action::Switch(OsString::from("topic"));
		let nowhere = (false, false, false, false, false);
		assert_eq!(kept_in(Question::stash(switch)), [(true, false, false, false, false)]);
		assert_eq!(kept_in(Question::create_branch("main")), [nowhere, (false, true, false, false, false)]);
		assert_eq!(kept_in(Question::revert("abc")), [nowhere]);
		let pull = Question::pull(&References::default());
		assert_eq!(kept_in(pull), [(false, false, true, false, false)]);
		assert_eq!(kept_in(Question::fetch()), [(false, false, false, true, false)]);
		// the box that leaves the hooks out is remembered for each repository and not here
		assert_eq!(kept_in(Question::publish("main")), [nowhere, nowhere]);
		assert_eq!(kept_in(Question::merge("main")), [nowhere, (false, false, false, false, true)]);
		let branches = [OsString::from("main")];
		let delete = Question::delete_branches(&branches).expect("a question");
		assert_eq!(kept_in(delete), [nowhere]);
	}

	#[test]
	fn save_stash_test_words_and_the_message_as_typed() {
		let question = Question::save_stash();
		assert_eq!(question.title, "Stash");
		assert_eq!(question.text, "Stashes your changes and takes your files back to the last commit.");
		assert_eq!(question.confirm, "Stash");
		assert_eq!(question.variant(), ButtonVariant::Primary);
		let boxes = question.boxes_at_first(&mut Ticks::default());
		assert_eq!(
			boxes,
			[(String::from("Include Untracked Files"), false, "If this is off, untracked files stay where they are.")]
		);
		// a stash needs no words
		for (typed, expected) in [("", ""), ("  ", ""), (" half an idea ", "half an idea")] {
			for ticked in [false, true] {
				let answered = question.answered(&[ticked], &[typed]);
				let Some(Action::SaveStash { message, untracked, .. }) = answered else {
					panic!("{answered:?}");
				};
				assert_eq!((&message[..], untracked), (expected, ticked));
			}
		}
	}

	#[test]
	fn stash_files_test_every_file_is_named_and_a_renamed_one_goes_under_both_names() {
		let renamed =
			FileStatus { original: Some(PathBuf::from("a/old")), ..FileRow::file("a/new", Some(Change::Renamed), None) };
		let (edited, unknown) = (FileRow::modified("b"), FileRow::untracked("c"));
		let asked = |files: &[&FileStatus]| {
			let meant = Meant { files: files.to_vec() };
			let changed = files.iter().map(|file| (*file).clone());
			let question = Question::stash_files(&meant, &changed.collect::<Vec<_>>());
			assert_eq!((question.title, question.confirm), ("Stash", "Stash"));
			assert_eq!(question.boxes_at_first(&mut Ticks::default()), []);
			let Some(Action::SaveStash { message, paths, .. }) = question.answered(&[], &[" why "]) else {
				panic!("no stash");
			};
			assert_eq!(message, "why");
			(question.text.to_string(), question.items.clone(), paths)
		};
		let (text, items, paths) = asked(&[&renamed]);
		assert_eq!(text, "Stashes the changes in \u{201c}new\u{201d}. Your other files stay as they are.");
		assert_eq!(items, ["a/new"]);
		assert_eq!(paths, [Path::new("a/old"), Path::new("a/new")]);
		let (text, items, paths) = asked(&[&renamed, &edited, &unknown]);
		assert_eq!(text, "Stashes the changes in 3 files. Your other files stay as they are.");
		assert_eq!(items, ["a/new", "b", "c"]);
		assert_eq!(paths, ["a/old", "a/new", "b", "c"].map(Path::new));
	}

	#[test]
	fn stash_files_test_submodule_and_file_where_a_folder_was_get_a_sentence_about_what_git_does() {
		let plain = "Stashes the changes in 2 files. Your other files stay as they are.";
		let submodule = |path: &str| FileStatus { submodule: true, ..FileRow::modified(path) };
		let (lib, vendor) = (submodule("lib"), submodule("deep/vendor"));
		let (edited, file) = (FileRow::modified("b"), FileRow::untracked("name"));
		let other = FileRow::untracked("deep/other");
		let deleted = |path: &str| FileRow::file(path, None, Some(Change::Deleted));
		// a file whose name only starts like the one that was picked lies in no folder of that name
		let changed = [
			lib.clone(),
			vendor.clone(),
			edited.clone(),
			file.clone(),
			other.clone(),
			deleted("name/inside"),
			deleted("name/deep/inside"),
			deleted("deep/other/inside"),
			deleted("b.rs"),
			FileRow::modified("names"),
			deleted("swapped"),
			FileRow::untracked("swapped/inside"),
		];
		let text = |files: &[&FileStatus]| {
			let meant = Meant { files: files.to_vec() };
			Question::stash_files(&meant, &changed).text
		};
		assert_eq!(text(&[&edited, &changed[9]]), plain);
		// the other way around a folder took the place of a file, and nothing in it was deleted
		assert_eq!(text(&[&edited, &changed[10]]), plain);
		assert_eq!(text(&[&edited, &lib]), format!("{plain} \u{201c}lib\u{201d} is a submodule, which Git doesn't stash."));
		let two_lines = submodule("deep/a\nb");
		assert_eq!(
			text(&[&edited, &two_lines]),
			format!("{plain} \u{201c}deep/a\u{21b5}b\u{201d} is a submodule, which Git doesn't stash.")
		);
		assert_eq!(text(&[&vendor, &lib]), format!("{plain} 2 of these are submodules, which Git doesn't stash."));
		assert_eq!(
			text(&[&edited, &file]),
			format!(
				"{plain} \u{201c}name\u{201d} replaced a folder, so the files you deleted or moved out of that folder are stashed too."
			)
		);
		assert_eq!(
			text(&[&other, &file]),
			format!(
				"{plain} 2 of these replaced a folder, so the files you deleted or moved out of those folders are stashed too."
			)
		);
		assert_eq!(
			text(&[&lib, &file]),
			format!(
				"{plain} \u{201c}lib\u{201d} is a submodule, which Git doesn't stash. \u{201c}name\u{201d} replaced a folder, so the files you deleted or moved out of that folder are stashed too."
			)
		);
	}

	#[test]
	fn stash_files_test_folder_counts_as_left_by_the_old_name_of_a_moved_file_and_not_by_the_new_one() {
		let moved = FileStatus {
			original: Some(PathBuf::from("name/inside")),
			..FileRow::file("target/inside", Some(Change::Renamed), None)
		};
		let (file, other) = (FileRow::untracked("name"), FileRow::untracked("target"));
		let changed = [moved, file.clone(), other.clone()];
		let text = |file: &FileStatus| {
			let meant = Meant { files: vec![file] };
			Question::stash_files(&meant, &changed).text
		};
		assert_eq!(
			text(&file),
			"Stashes the changes in \u{201c}name\u{201d}. Your other files stay as they are. \u{201c}name\u{201d} replaced a folder, so the files you deleted or moved out of that folder are stashed too."
		);
		// the folder that the file moved into lost nothing
		assert_eq!(text(&other), "Stashes the changes in \u{201c}target\u{201d}. Your other files stay as they are.");
	}

	#[test]
	fn apply_stashed_file_test_name_with_a_line_break_stays_in_its_sentence() {
		let file = StashedFile { path: PathBuf::from("sub/one\ntwo"), renamed_from: None, untracked: false };
		assert_eq!(
			Question::apply_stashed_file(String::from("a"), file).text,
			"Applies only the stashed changes in \u{201c}sub/one\u{21b5}two\u{201d}. The stash stays in the list."
		);
	}

	#[test]
	fn apply_stash_test_stashes_with_the_same_words_are_told_apart_and_the_newest_is_the_first_choice() {
		let stash =
			|commit: &str, words: &str| Stash { commit: String::from(commit), message: OsString::from(words), when: None };
		let twice = "WIP on main: 1a2b3c4 start";
		let stashes = [stash("c", twice), stash("b", "On main: mine"), stash("a", twice)];
		let ask = |picked: Option<&str>| Question::apply_stash(stashes.to_vec(), picked.map(String::from));
		let question = ask(None);
		assert_eq!(question.title, "Apply Stash");
		assert_eq!(question.text, "Applies the stash to your files.");
		assert_eq!(question.confirm, "Apply Stash");
		assert_eq!(question.variant(), ButtonVariant::Primary);
		let boxes = question.boxes_at_first(&mut Ticks::default());
		assert_eq!(
			boxes,
			[(String::from("Drop the Stash Afterwards"), true, ""), (String::from("Restore Staged Changes"), false, ""),]
		);
		let choices = question.choices(Field::Stash).expect("a list");
		assert_eq!(choices, ["c", "b", "a"]);
		let shown = choices.iter().map(|choice| question.shown(choice));
		assert_eq!(shown.collect::<Vec<_>>(), [twice, "On main: mine", twice]);
		for (picked, place) in [(None, Some(0)), (Some("a"), Some(2)), (Some("gone"), None)] {
			let question = ask(picked);
			let [(field, holds)] = &question.fields[..] else {
				panic!("one field");
			};
			let chosen = Question::chosen_at_first(*field, holds, &choices);
			assert_eq!(chosen, place, "{picked:?}");
		}
		for (deletes, restages) in [(true, false), (false, true), (true, true), (false, false)] {
			let answered = question.answered(&[deletes, restages], &["a"]);
			let Some(Action::ApplyStash { stash, staged, delete }) = answered else {
				panic!("{answered:?}");
			};
			assert_eq!((&stash[..], staged, delete), ("a", restages, deletes));
		}
		// nothing is chosen where the stash that was meant is gone, and then there is nothing to say yes to
		assert!(question.answered(&[true, false], &[""]).is_none());
	}

	#[test]
	fn tick_boxes_test_boxes_of_a_stash_are_remembered_each_by_itself() {
		let kept_in = |question: Question| {
			let boxes = question.tick_boxes(&[""]).into_iter();
			let places = boxes.map(|tick_box| {
				let mut ticks = Ticks::default();
				let place = tick_box.kept_in.expect("a remembered box")(&mut ticks);
				*place = !*place;
				ticks
			});
			places.collect::<Vec<_>>()
		};
		let ticks = Ticks::default();
		let untracked = Ticks { untracked: true, ..ticks };
		assert_eq!(kept_in(Question::save_stash()), [untracked]);
		let kept = Ticks { deletes: false, ..ticks };
		let restaged = Ticks { restages: true, ..ticks };
		let apply = Question::apply_stash(Vec::new(), None);
		assert_eq!(kept_in(apply), [kept, restaged]);
	}

	#[test]
	fn check_out_revision_test_field_starts_with_the_selected_commit_and_is_needed() {
		let question = Question::check_out_revision("abc");
		assert_eq!(
			(question.title, &question.text[..], question.confirm),
			("Check Out Revision", "Checks out the revision you enter in place of \0.", "Check Out")
		);
		assert_eq!(question.fields, [(Field::Revision, String::from("abc"))]);
		assert!(matches!(
			question.answered(&[], &[" v1\n"]),
			Some(Action::CheckOutRevision(typed)) if typed == "v1"
		));
		assert!(question.answered(&[], &["  "]).is_none());
	}

	#[test]
	fn refusal_test_commit_that_could_not_be_signed_says_why_in_plain_words() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("unsigned", &[("file", b"1\n")]);
		sandbox.set(&folder, "gpg.format", "ssh");
		sandbox.set(&folder, "commit.gpgSign", "true");
		sandbox.set(&folder, "user.signingKey", "/gone/key.pub");
		fs::write(folder.join("file"), b"2\n").expect("written");
		sandbox.git(&folder, &["add", "file"]);
		let commit = Action::Commit(String::from("words\n"), SignOff::No, Hooks::Run);
		let refused = sandbox.apply(&folder, commit).expect_err("a refusal");
		let (text, git) = Question::refusal(&refused);
		assert!(
			text.ends_with("Git couldn't sign because the key \u{201c}/gone/key.pub\u{201d} can't be read. Choose another key in the repository's Settings, or in the Hosts or Signing tab of Preferences."),
			"{text}"
		);
		// and every word of git still stands below
		assert!(git.contains("fatal: failed to write commit object"), "{git}");
	}

	#[test]
	fn refusal_test_words_of_git_stand_alone_and_a_stash_is_named_above_them() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("sheet");
		fs::write(folder.join("file"), b"mine\n").expect("written");
		let switch = Action::Switch(OsString::from("other"));
		let refused = sandbox.apply(&folder, switch).expect_err("a refusal");
		let sentence = "The details are below.";
		let words = "error: Your local changes to the following files would be overwritten by checkout:\n\tfile\nPlease commit your changes or stash them before you switch branches.\nAborting";
		assert_eq!(Question::refusal(&refused), (String::from(sentence), String::from(words)));
		let kept = Failure::StashKept { message: String::from("mine"), cause: Box::new(refused.clone()) };
		let saved = "Your changes are saved as the stash \u{201c}mine\u{201d}.";
		assert_eq!(Question::refusal(&kept), (format!("{sentence}\n\n{saved}"), String::from(words)));
		// a file that git had written over by then is named as well, and the words of git still stand alone
		let wrote_over = Failure::WroteOver { refusal: Box::new(kept), files: vec![PathBuf::from("ignored")] };
		let (text, git) = Question::refusal(&wrote_over);
		assert!(text.contains("Git overwrote \u{201c}ignored\u{201d}"), "{text}");
		assert!(text.ends_with(saved), "{text}");
		assert_eq!(git, words);
		// where the copies of such files are is no word of git either
		let copies_kept = Failure::CopiesKept {
			refusal: Box::new(refused),
			files: vec![PathBuf::from("ignored")],
			copies: vec![PathBuf::from("4")],
			folder: PathBuf::from("7.copies"),
		};
		let (text, git) = Question::refusal(&copies_kept);
		for name in ["\u{201c}ignored\u{201d}", "\u{201c}7.copies\u{201d} as \u{201c}4\u{201d}."] {
			assert!(text.contains(name), "{text}");
		}
		assert_eq!(git, words);
	}

	#[test]
	fn refusal_test_hook_that_failed_after_a_checkout_is_not_called_a_command_that_did_not_run() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("hook");
		Sandbox::with_hook(&folder, "post-checkout", "echo no luck; exit 1");
		let switch = Action::Switch(OsString::from("other"));
		let failed = sandbox.apply(&folder, switch).expect_err("a refusal");
		assert_eq!(
			Question::refusal(&failed),
			(String::from("The checkout went through, but then the post-checkout hook failed."), String::from("no luck"))
		);
	}

	#[test]
	fn push_test_words_and_the_followed_branch_until_another_one_is_chosen() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("sheet");
		sandbox.git(&folder, &["push", "--quiet", "origin", "main:next/one"]);
		let references = Question::references_of(&sandbox, &folder);
		let question =
			Question { references: references.clone(), ..Question::push(&references).expect("a branch is checked out") };
		assert_eq!(
			(question.title, &question.text[..], question.confirm),
			("Push HEAD", "Pushes \u{201c}main\u{201d} to the remote branch you pick.", "Push HEAD")
		);
		assert_eq!(question.fields, [(Field::Destination, String::from("origin/main"))]);
		let choices = question.choices(Field::Destination).expect("a list");
		assert_eq!(choices, ["origin/main", "origin/next/one"]);
		assert!(question.folds_the_boxes());
		// a push remembers no box from one time to the next
		let everything = &mut Ticks {
			reapplies: true,
			checks_out: true,
			rebases: true,
			prunes: true,
			untracked: true,
			deletes: true,
			restages: true,
			hides_reads: true,
			merge_commits: true,
			push_options: true,
			uses_jj: true,
		};
		assert_eq!(
			question.boxes_at_first(everything),
			[
				(String::from("Push All Tags"), false, "Pushes your local tags too."),
				(
					String::from("Force Push"),
					false,
					"Pushes even if it isn't a fast-forward. Commits that only the remote branch has are gone from it then."
				),
				(
					String::from("No Verify"),
					false,
					"Pushes with --no-verify, so the pre-push hook doesn't run. Stays on for this repository until you turn it off."
				),
			]
		);
		// only the third box leaves the hooks out, also for a push that is to force, and no other box does
		let skips = |ticks: &[bool]| match question.answered(ticks, &["origin/main"]) {
			Some(Action::Push(push)) => push.hooks,
			other => panic!("no push: {other:?}"),
		};
		assert_eq!(skips(&[true, true, false]), Hooks::Run);
		assert_eq!(skips(&[false, false, true]), Hooks::Skipped);
		assert_eq!(skips(&[false, true, true]), Hooks::Skipped);
		let push = |destination: &str, tags: bool| {
			// the wish to force is no part of the push, which without the list of what is lost is a plain one
			let answered = question.answered(&[tags, true], &[destination]);
			answered.map(|action| match action {
				Action::Push(push) => push,
				other => panic!("no push: {other:?}"),
			})
		};
		assert_eq!(push("origin/main", false), Some(PushTo::main()));
		assert_eq!(
			push("origin/next/one", true),
			Some(PushTo {
				place: Place { remote: OsString::from("origin"), branch: OsString::from("refs/heads/next/one") },
				fetched_as: Some(OsString::from("refs/remotes/origin/next/one")),
				tags: true,
				..PushTo::main()
			})
		);
		assert_eq!(push("", false), None);
		let boxes = question.tick_boxes(&["origin/main"]);
		assert_eq!(TickBox::is_ticked(&boxes, &[false, true], Tick::Forces), Some(true));
	}

	#[test]
	fn answered_test_name_that_two_have_is_no_answer_and_never_means_the_first_of_them() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("alike");
		let kinds = ["heads/", "remotes/origin/", "tags/"];
		sandbox.look_alikes(&folder, &kinds.map(|kind| (kind, "")));
		let references = Question::references_of(&sandbox, &folder);
		let push = Question::push(&references).expect("a branch is checked out");
		let publish = Question::publish("main");
		for (question, ticks, before, shown, after) in [
			(push, &[false, false][..], &[][..], "origin/", &[][..]),
			(Question::pull(&references), &[false], &[], "origin/", &[]),
			(publish, &[true], &[], "", &["origin", "x"]),
			(Question::publish_tag("x"), &[], &[], "", &["origin"]),
			(Question::track("x"), &[], &[], "origin/", &["x"]),
			(Question::create_tag("x"), &[], &["x"], "", &[""]),
			(Question::create_branch("x"), &[false, false], &["x"], "", &[]),
		] {
			let question = question.among(references.clone());
			let answers = |name: &str| {
				let name = format!("{shown}{name}");
				let texts = [before, &[name.as_str()], after].concat();
				question.answered(ticks, &texts).is_some()
			};
			assert!(answers("th\u{fffd}"), "{}", question.title);
			assert!(!answers("caf\u{fffd}"), "{}", question.title);
		}
	}

	#[test]
	fn answered_test_remote_whose_name_is_no_text_is_reached_by_its_bytes_and_never_a_namesake() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("remotes", &[("file", b"1\n")]);
		sandbox.git(&folder, &["tag", "v1"]);
		// two that look the same, where the second one really has the sign that stands in for the byte of the first
		let mut config = fs::read(folder.join(".git/config")).expect("readable");
		for name in [&b"caf\xe9"[..], "caf\u{fffd}".as_bytes(), b"th\xe9"] {
			config.extend([b"[remote \"", name, b"\"]\n\turl = nowhere\n"].concat());
		}
		fs::write(folder.join(".git/config"), config).expect("written");
		let references = Question::references_of(&sandbox, &folder);
		assert_eq!(references.remotes.len(), 3);
		let mut reached = Vec::new();
		for shown in ["th\u{fffd}", "caf\u{fffd}"] {
			for (question, ticks, texts) in [
				(Question::fetch(), &[false][..], &[shown][..]),
				(Question::publish("main"), &[false, false], &["main", shown, "main"]),
				(Question::publish_tag("v1"), &[], &["v1", shown]),
			] {
				let question = question.among(references.clone());
				let title = question.title;
				let remote = question.answered(ticks, texts).map(|action| match action {
					Action::Fetch(fetch) => fetch.remote.expect("one remote"),
					Action::Push(push) => push.place.remote,
					other => panic!("{other:?}"),
				});
				reached.push((title, shown, remote));
			}
		}
		let only = Some(OsStr::from_bytes(b"th\xe9").to_os_string());
		let titles = ["Fetch", "Push Branch", "Push Tag"];
		let expected = [("th\u{fffd}", only), ("caf\u{fffd}", None)];
		let expected = expected.into_iter().flat_map(|(shown, remote)| titles.map(|title| (title, shown, remote.clone())));
		assert_eq!(reached, expected.collect::<Vec<_>>());
	}

	#[test]
	fn answered_test_followed_branch_is_reached_under_the_name_that_it_has_on_the_remote() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("other names");
		let bare = sandbox.root().join("other names.git");
		sandbox.git(&folder, &["push", "--quiet", "origin", "main:refs/heads/team/work"]);
		let old = sandbox.text(&folder, &["rev-parse", "main"]);
		// what is team/work on the remote is origin/work here
		let fetches = "+refs/heads/team/*:refs/remotes/origin/*";
		sandbox.git(&folder, &["config", "remote.origin.fetch", fetches]);
		sandbox.git(&folder, &["fetch", "--quiet", "origin"]);
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "work", "origin/work"]);
		sandbox.commit(&folder, "file", "mine\n");
		let mine = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		let references = Question::references_of(&sandbox, &folder);
		let question = |asked: Question| Question { references: references.clone(), ..asked };
		let pull = question(Question::pull(&references));
		assert_eq!(pull.fields[0].1, "origin/work");
		let pull = pull.answered(&[false], &["origin/work"]);
		assert_eq!(sandbox.apply(&folder, pull.expect("a pull")), Ok(Done::Quietly));
		let push = question(Question::push(&references).expect("a branch is checked out"));
		assert_eq!(push.fields[0].1, "origin/work");
		let push = push.answered(&[false, false], &["origin/work"]);
		assert_eq!(sandbox.apply(&folder, push.expect("a push")), Ok(Done::Pushed));
		assert_eq!(
			sandbox.text(&bare, &["for-each-ref", "--format=%(refname) %(objectname)"]),
			format!("refs/heads/main {old}\nrefs/heads/team/work {mine}")
		);
	}

	#[test]
	fn push_to_test_commit_goes_with_what_is_below_it_and_the_newer_one_stays() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("here");
		sandbox.commit(&folder, "file", "2\n");
		let here = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		sandbox.commit(&folder, "file", "3\n");
		// a branch with the hash as its name never goes instead
		let named = Invocation::git(Effect::Writes, &folder, &["update-ref"]).operand(format!("refs/heads/{here}"));
		sandbox.run(named.and_then(|named| named.operand("HEAD")).expect("a name"));
		let references = smol::block_on(sandbox.open(&folder).references()).expect("references");
		let question = Question::push_to(&here, None).among(references);
		// neither all tags nor a force push, which would be about the branch and not about this commit
		assert_eq!(question.tick_boxes(&["origin/main"]).len(), 1);
		assert_eq!(question.answered(&[false], &[""]), None);
		let push = question.answered(&[false], &["origin/main"]).expect("a push");
		assert_eq!(sandbox.apply(&folder, push), Ok(Done::Pushed));
		let there = sandbox.root().join("here.git");
		assert_eq!(sandbox.text(&there, &["rev-parse", "main"]), here);
	}

	#[test]
	fn push_test_branch_that_follows_nothing_is_published_and_no_branch_is_no_question() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("published");
		sandbox.git(&folder, &["checkout", "--quiet", "--no-track", "-b", "topic"]);
		let ask = || {
			let references = Question::references_of(&sandbox, &folder);
			Question::push(&references).map(|question| Question { references, ..question })
		};
		let question = ask().expect("a branch is checked out");
		assert_eq!(
			(question.title, &question.text[..], question.confirm),
			("Push Branch", "Pushes your branch to the remote you pick.", "Push Branch")
		);
		assert_eq!(
			question.fields,
			[
				(Field::LocalBranch, String::from("topic")),
				(Field::Remote, String::from("origin")),
				(Field::BranchName, String::from("topic")),
			]
		);
		assert_eq!(question.choices(Field::LocalBranch).expect("a list"), ["main", "topic"]);
		assert_eq!(question.choices(Field::Remote).expect("a list"), ["origin"]);
		assert!(question.choices(Field::BranchName).is_none());
		assert!(!question.folds_the_boxes());
		assert_eq!(
			question.boxes_at_first(&mut Ticks::default()),
			[
				(String::from("Track the Remote Branch"), true, "Push and pull use the new remote branch from then on."),
				(
					String::from("No Verify"),
					false,
					"Pushes with --no-verify, so the pre-push hook doesn't run. Stays on for this repository until you turn it off."
				),
			]
		);
		let skips = |ticks: &[bool]| match question.answered(ticks, &["topic", "origin", "shared/topic"]) {
			Some(Action::Push(push)) => push.hooks,
			other => panic!("no push: {other:?}"),
		};
		assert_eq!(skips(&[true, false]), Hooks::Run);
		assert_eq!(skips(&[true, true]), Hooks::Skipped);
		let action = question.answered(&[true], &["topic", "origin", "shared/topic"]);
		assert_eq!(sandbox.apply(&folder, action.expect("all are filled in")), Ok(Done::Pushed));
		let follows = ["for-each-ref", "--format=%(upstream)", "refs/heads/topic"];
		assert_eq!(sandbox.text(&folder, &follows), "refs/remotes/origin/shared/topic");
		for missing in [["", "origin", "x"], ["topic", "", "x"], ["topic", "origin", " "]] {
			assert!(question.answered(&[true], &missing).is_none(), "{missing:?}");
		}
		// from then on it is a push like any other
		assert_eq!(ask().expect("a question").title, "Push HEAD");
		// a branch that is gone on the remote is made anew there
		sandbox.git(&folder, &["update-ref", "-d", "refs/remotes/origin/shared/topic"]);
		assert_eq!(ask().expect("a question").title, "Push Branch");
		sandbox.git(&folder, &["checkout", "--quiet", "--detach"]);
		assert!(ask().is_none());
	}

	#[test]
	fn chosen_at_first_test_only_a_remote_is_guessed_and_never_a_branch() {
		let choices = ["a", "origin", "z"].map(gpui::SharedString::from);
		let chosen = |field, holds| Question::chosen_at_first(field, holds, &choices);
		assert_eq!(chosen(Field::Remote, "origin"), Some(1));
		assert_eq!(chosen(Field::Remote, "gone"), Some(0));
		assert_eq!(chosen(Field::Destination, "z"), Some(2));
		assert_eq!(chosen(Field::Destination, "gone"), None);
		assert_eq!(chosen(Field::RemoteBranch, ""), None);
		assert_eq!(Question::chosen_at_first(Field::Remote, "origin", &[]), None);
	}

	#[test]
	fn pull_test_words_and_nothing_is_chosen_where_nothing_is_followed() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("pull sheet");
		let references = Question::references_of(&sandbox, &folder);
		let question = Question { references: references.clone(), ..Question::pull(&references) };
		assert_eq!(
			(question.title, &question.text[..], question.confirm),
			("Pull", "Fetches the remote branch you pick and merges it into \0.", "Pull")
		);
		assert_eq!(question.fields, [(Field::RemoteBranch, String::from("origin/main"))]);
		for rebases in [false, true] {
			let mut kept = Ticks { rebases, ..Ticks::default() };
			assert_eq!(
				question.boxes_at_first(&mut kept),
				[(String::from("Rebase Instead of Merge"), rebases, "Rebases \0 onto the fetched branch.")]
			);
			let answered = question.answered(&[rebases], &["origin/main"]);
			let Some(Action::Pull(pull)) = answered else {
				panic!("{answered:?}");
			};
			let place = PushTo::main().place;
			assert_eq!(pull, PullFrom { place: Some(place), rebases });
		}
		assert!(question.answered(&[false], &[""]).is_none());
		sandbox.git(&folder, &["checkout", "--quiet", "--no-track", "-b", "topic"]);
		let references = Question::references_of(&sandbox, &folder);
		assert_eq!(Question::pull(&references).fields, [(Field::RemoteBranch, String::new())]);
	}

	#[test]
	fn fetch_test_every_remote_or_one_of_them_and_the_box_for_pruning_goes_along() {
		let question = Question {
			references: References {
				remotes: vec![OsString::from("fork"), OsString::from("origin")],
				..References::default()
			},
			..Question::fetch()
		};
		assert_eq!(question.fields, [(Field::Remote, String::from("All Remotes"))]);
		assert_eq!(question.choices(Field::Remote).expect("a list"), ["All Remotes", "fork", "origin"]);
		let boxes = question.boxes_at_first(&mut Ticks::default());
		assert_eq!(boxes.len(), 1);
		assert_eq!((&boxes[0].0[..], boxes[0].1), ("Prune Stale Remote Branches", false));
		for (chosen, remote) in [("All Remotes", None), ("fork", Some("fork"))] {
			for prunes in [false, true] {
				let answered = question.answered(&[prunes], &[chosen]);
				let Some(Action::Fetch(fetch)) = answered else {
					panic!("{answered:?}");
				};
				assert_eq!(fetch.remote, remote.map(OsString::from));
				assert_eq!(fetch.prunes, prunes);
			}
		}
	}

	#[test]
	fn chosen_test_fetch_in_jj_names_the_remotes_themselves() {
		let references = References { remotes: ["fork", "origin"].map(OsString::from).to_vec(), ..References::default() };
		let question = Question { references, ..Question::fetch_jj() };
		assert_eq!(question.choices(Field::Remote).expect("a list"), ["All Remotes", "fork", "origin"]);
		assert!(question.tick_boxes(&["All Remotes"]).is_empty());
		for (chosen, remotes) in [("All Remotes", &["fork", "origin"][..]), ("fork", &["fork"]), ("gone", &[])] {
			let expected = jj::Action::Fetch(remotes.iter().map(OsString::from).collect());
			let expected = (!remotes.is_empty()).then(|| vcs::Action::from(expected));
			assert_eq!(question.chosen(&[], &[chosen]), expected, "{chosen}");
		}
	}

	#[test]
	fn among_test_jj_offers_every_bookmark_that_stands_at_one_place_and_starts_with_the_trunk() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.jj_clone();
		sandbox.jj(&folder, &["bookmark", "create", "mine"]);
		let mut references = sandbox.jj_references(&folder);
		let target = |bookmark: &str| jj::Target::Bookmark(OsString::from(bookmark));
		let moved = jj::Moved::Branch(jj::Target::Current);
		let rebase = Question::rebase_jj(moved.clone(), "it").among(references.clone());
		assert_eq!(rebase.holds(), ["main"]);
		let listed = rebase.choices(Field::Bookmark).expect("a list");
		assert!(
			["main", "mine", "origin/topic"].iter().all(|name| listed.iter().any(|listed| listed == name)),
			"{listed:?}"
		);
		assert!(!listed.iter().any(|name| name == "@"));
		let onto = |onto| Some(vcs::Action::from(jj::Action::Rebase { moved: moved.clone(), onto }));
		assert_eq!(rebase.chosen(&[], &["mine"]), onto(target("mine")));
		let topic = jj::Target::RemoteBookmark { remote: OsString::from("origin"), name: OsString::from("topic") };
		assert_eq!(rebase.chosen(&[], &["origin/topic"]), onto(topic));
		assert_eq!(rebase.chosen(&[], &["gone"]), None);
		let copy = |is_below| Question::duplicate(target("mine"), "it", is_below).among(references.clone());
		assert_eq!(copy(false).holds(), ["@"]);
		// what is below the current change would be empty there, so the trunk is the better guess
		assert_eq!(copy(true).holds(), ["main"]);
		let here = jj::Action::Duplicate { target: target("mine"), onto: jj::Target::Current };
		assert_eq!(copy(false).chosen(&[], &["@"]), Some(here.into()));
		let mine = references.branches.iter_mut().find(|bookmark| bookmark.name == "mine").expect("mine");
		mine.also_at = Some(vec![String::from("elsewhere")]);
		let torn = Question::rebase_jj(moved.clone(), "it").among(references.clone());
		assert!(!torn.choices(Field::Bookmark).expect("a list").iter().any(|name| name == "mine"));
		// a trunk in conflict is no place either, but its remote is
		let main = references.branches.iter_mut().find(|bookmark| bookmark.name == "main").expect("main");
		main.also_at = Some(vec![String::from("elsewhere")]);
		assert_eq!(Question::rebase_jj(moved.clone(), "it").among(references).holds(), ["origin/main"]);
	}

	#[test]
	fn force_push_test_names_every_commit_that_is_lost_and_is_louder_for_a_main_branch() {
		let sandbox = Sandbox::new();
		let (folder, elsewhere) = sandbox.with_remote("lost");
		sandbox.pushed_from(&elsewhere, "file", "theirs\n");
		let newest = sandbox.pushed_from(&elsewhere, "file", "theirs again\n");
		sandbox.git(&folder, &["fetch", "--quiet"]);
		sandbox.commit(&folder, "file", "mine\n");
		let (repository, push) = (sandbox.open(&folder), PushTo::main());
		let overwrite = smol::block_on(repository.replaced_by_force_push(&push)).expect("a list");
		assert_eq!(overwrite.replaces.len(), 2);
		let ask = |on_main: bool, count: usize| {
			Question::force_push(Overwrite { on_main, replaces: overwrite.replaces[..count].to_vec(), ..overwrite.clone() })
		};
		let main = ask(true, 2).expect("commits are lost");
		assert_eq!((main.title, main.confirm), ("Overwrite a Main Branch on the Remote?", "Overwrite Main Branch"));
		assert!(main.text.starts_with("\u{201c}origin/main\u{201d} is a main branch that others build on."));
		assert!(main.text.contains("removes these 2 commits from"));
		assert_eq!(main.items[0], format!("{} commit", &newest[..8]));
		assert_eq!(main.items.len(), 2);
		let other = ask(false, 1).expect("a commit is lost");
		assert_eq!((other.title, other.confirm), ("Remove Commits from the Remote?", "Force Push"));
		assert!(!other.text.contains("main branch"));
		assert!(other.text.contains("removes this commit from"));
		// return says yes to neither of them
		assert_eq!(main.variant(), ButtonVariant::Danger);
		assert_eq!(other.variant(), ButtonVariant::Danger);
		// with nothing to lose there is nothing to ask
		assert!(ask(true, 0).is_none());
		assert!(matches!(main.action.git(), Some(Action::ForcePush(shown)) if *shown == overwrite));
	}

	#[test]
	fn answered_test_push_goes_to_the_branch_that_the_list_shows_and_to_no_other() {
		let sandbox = Sandbox::new();
		let (folder, elsewhere) = sandbox.with_remote("requests");
		// a common setting for seeing the pull requests of github among the remote branches
		sandbox.git(&folder, &["config", "--add", "remote.origin.fetch", "+refs/pull/*/head:refs/remotes/origin/pr/*"]);
		sandbox.git(&elsewhere, &["push", "--quiet", "origin", "main:refs/pull/5/head"]);
		sandbox.git(&folder, &["fetch", "--quiet"]);
		sandbox.commit(&folder, "file", "mine\n");
		let references = Question::references_of(&sandbox, &folder);
		let question = Question { references: references.clone(), ..Question::push(&references).expect("a branch") };
		let offered = question.choices(Field::Destination).expect("a list");
		assert_eq!(offered, ["origin/main"]);
		let push = question.answered(&[false, false], &["origin/pr/5"]);
		assert!(push.is_none(), "{push:?}");
	}

	#[test]
	fn among_test_new_branch_leaves_out_the_whole_name_of_the_remote() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("slash");
		sandbox.git(&folder, &["remote", "add", "team/fork", "../slash.git"]);
		sandbox.git(&folder, &["fetch", "--quiet", "team/fork"]);
		let references = Question::references_of(&sandbox, &folder);
		for (remote_branch, name) in [
			("team/fork/main", "main"),
			("origin/main", "main"),
			// it is gone since, and the name is a guess again
			("team/fork/topic", "fork/topic"),
		] {
			assert_eq!(
				Question::track(remote_branch).among(references.clone()).fields,
				[(Field::RemoteBranch, String::from(remote_branch)), (Field::Name, String::from(name)),]
			);
		}
	}

	#[test]
	fn choices_test_name_without_a_place_is_no_choice_for_a_push_or_a_pull_and_one_for_a_new_branch() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("two");
		for name in ["origin/pr/5", "origin/topic"] {
			let name = format!("refs/remotes/{name}");
			let create = Invocation::git(Effect::Writes, &folder, &["update-ref"]);
			let create = create.operand(name).and_then(|create| create.operand("HEAD"));
			assert!(sandbox.run(create.expect("names")).succeeded());
		}
		let requests = "+refs/pull/*/head:refs/remotes/origin/pr/*";
		sandbox.git(&folder, &["config", "--add", "remote.origin.fetch", requests]);
		let references = Question::references_of(&sandbox, &folder);
		let offered = |question: Question, field: Field| question.among(references.clone()).choices(field).expect("a list");
		let push = Question::push(&references).expect("a branch");
		assert_eq!(offered(push, Field::Destination), ["origin/main", "origin/topic"]);
		assert_eq!(offered(Question::pull(&references), Field::RemoteBranch), ["origin/main", "origin/topic"]);
		assert_eq!(
			offered(Question::track("origin/pr/5"), Field::RemoteBranch),
			["origin/main", "origin/pr/5", "origin/topic"]
		);
	}

	#[test]
	fn among_test_branch_that_no_fetch_brings_is_made_with_what_the_sheet_starts_with() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("single");
		// as a clone of one branch has it, where another one was fetched by hand
		let only = "+refs/heads/main:refs/remotes/origin/main";
		sandbox.git(&folder, &["config", "remote.origin.fetch", only]);
		sandbox.git(&folder, &["update-ref", "refs/remotes/origin/topic", "HEAD"]);
		let references = Question::references_of(&sandbox, &folder);
		let question =
			Question::create_branch("origin/topic").about(OsString::from("refs/remotes/origin/topic")).among(references);
		assert_eq!(question.fields[0], (Field::Name, String::from("topic")));
		let boxes = question.boxes_at_first(&mut Ticks::default()).into_iter();
		let ticks = boxes.map(|(_, is_ticked, _)| is_ticked).collect::<Vec<_>>();
		assert_eq!(ticks, [false, true]);
		let answered = question.answered(&ticks, &["topic", "origin/topic"]);
		sandbox.apply(&folder, answered.expect("a yes")).expect("created");
		let head = ["symbolic-ref", "--short", "HEAD"];
		assert_eq!(sandbox.text(&folder, &head), "topic");
	}

	#[test]
	fn track_test_sheet_without_a_box_never_makes_a_branch_that_follows_nothing() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("single");
		let only = "+refs/heads/main:refs/remotes/origin/main";
		sandbox.git(&folder, &["config", "remote.origin.fetch", only]);
		let theirs = "refs/remotes/origin/topic";
		sandbox.git(&folder, &["update-ref", theirs, "HEAD"]);
		// the menu and a drag onto the heading say which branch it is about, and the sheet needs no such word
		for about in [Some(OsString::from(theirs)), None] {
			let question = Question { about, ..Question::track("origin/topic") };
			let question = question.among(Question::references_of(&sandbox, &folder));
			assert_eq!(question.fields[1], (Field::Name, String::from("topic")));
			let before = sandbox.snapshot(&folder);
			let refused = question.answered(&[], &["origin/topic", "topic"]);
			let refused = sandbox.apply(&folder, refused.expect("both are filled in"));
			assert!(matches!(refused, Err(Failure::Refused(_))), "{refused:?}");
			assert_eq!(sandbox.snapshot(&folder), before);
			// another one that is chosen in the sheet is one that a fetch brings
			let track = question.answered(&[], &["origin/main", "new"]);
			let made = sandbox.apply(&folder, track.expect("both are filled in"));
			assert_eq!(made, Ok(Done::Quietly));
			let follows = ["for-each-ref", "--format=%(upstream)", "refs/heads/new"];
			assert_eq!(sandbox.text(&folder, &follows), "refs/remotes/origin/main");
			sandbox.git(&folder, &["branch", "--quiet", "-D", "new"]);
		}
	}

	#[test]
	fn among_test_name_that_is_not_text_is_mine_to_write_and_the_branch_is_followed_all_the_same() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("bytes");
		let commit = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		// this disk takes no file with such a name
		let name = b" refs/remotes/origin/caf\xe9\n";
		let packed = [commit.as_bytes(), name].concat();
		fs::write(folder.join(".git/packed-refs"), packed).expect("written");
		let references = Question::references_of(&sandbox, &folder);
		let (shown, full) = ("origin/caf\u{fffd}", OsStr::from_bytes(b"refs/remotes/origin/caf\xe9"));
		let track = Question::track(shown).among(references.clone());
		assert_eq!(track.fields[1], (Field::Name, String::new()));
		let create = Question::create_branch(shown).about(OsString::from(full));
		let create = create.among(references);
		assert_eq!(create.fields[0], (Field::Name, String::new()));
		assert!(create.boxes_at_first(&mut Ticks::default())[0].1);
		assert!(create.answered(&[true, true], &["", shown]).is_none());
		let answered = create.answered(&[true, true], &["cafe", shown]);
		let Some(Action::CreateBranch(new)) = answered else {
			panic!("{answered:?}");
		};
		assert_eq!((new.start.as_os_str(), new.tracks), (full, true));
	}

	#[test]
	fn taken_test_name_that_differs_only_in_case_names_the_branch_that_is_there() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("case");
		sandbox.git(&folder, &["branch", "Topic"]);
		sandbox.git(&folder, &["update-ref", "refs/remotes/origin/topic", "HEAD"]);
		let question = Question::create_branch("origin/topic")
			.about(OsString::from("refs/remotes/origin/topic"))
			.among(Question::references_of(&sandbox, &folder));
		assert_eq!(
			question.taken(&["topic", "origin/topic"]).as_deref(),
			Some("You already have a branch named \u{201c}Topic\u{201d}. Choose another name.")
		);
		assert_eq!(question.taken(&["topics", "origin/topic"]), None);
	}

	impl Sandbox {
		/// the text of the sheet for some picked files, and which other files the stash then changed on the disk
		/// or in the index, as the status of git has them
		fn stashes_picked(&self, folder: &Path, picked: &[&str]) -> (String, String) {
			let status = smol::block_on(self.open(folder).status()).expect("a status");
			let files = status.files.iter();
			let meant =
				Meant { files: files.filter(|file| picked.iter().any(|name| file.path == Path::new(name))).collect() };
			assert_eq!(meant.files.len(), picked.len());
			let question = Question::stash_files(&meant, &status.files);
			let stash = question.answered(&[], &["why"]).expect("a stash");
			let stashed = self.apply(folder, stash);
			assert!(matches!(stashed, Ok(Done::Stashed(_))), "{stashed:?}");
			let left = self.text(folder, &["status", "--porcelain", "--no-renames"]);
			(question.text.to_string(), left)
		}
	}

	#[test]
	fn stash_files_test_submodule_that_took_the_place_of_a_folder_leaves_the_deleted_files_alone() {
		let sandbox = Sandbox::new();
		sandbox.with_my_config("[protocol \"file\"]\n\tallow = always\n");
		sandbox.committed("source", &[("file", b"1\n")]);
		let folder = sandbox.committed("vendored", &[("file", b"1\n")]);
		fs::create_dir(folder.join("lib")).expect("a folder");
		sandbox.commit(&folder, "lib/code", "1\n");
		sandbox.git(&folder, &["rm", "-r", "--quiet", "lib"]);
		sandbox.git(&folder, &["submodule", "--quiet", "add", "../source", "lib"]);
		fs::write(folder.join("file"), "2\n").expect("written");
		let (text, left) = sandbox.stashes_picked(&folder, &["file", "lib"]);
		// what is staged as deleted in the old folder is still staged, and in no stash
		assert_eq!(left, "A  .gitmodules\nA  lib\nD  lib/code");
		assert_eq!(
			text,
			"Stashes the changes in 2 files. Your other files stay as they are. \u{201c}lib\u{201d} is a submodule, which Git doesn't stash."
		);
	}

	#[test]
	fn stash_files_test_file_with_the_name_of_a_folder_that_was_moved_away_is_told_apart_too() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("moved out", &[("file", b"1\n")]);
		fs::create_dir(folder.join("name")).expect("a folder");
		sandbox.commit(&folder, "name/inside", "1\n");
		sandbox.git(&folder, &["mv", "name/inside", "moved"]);
		fs::remove_dir_all(folder.join("name")).ok();
		fs::write(folder.join("name"), "mine\n").expect("written");
		let (text, _) = sandbox.stashes_picked(&folder, &["name"]);
		// the stash took the old name of the file that i moved along, and its folder is back on the disk
		let taken = sandbox.text(&folder, &["diff", "--name-only", "HEAD", "stash@{0}"]);
		assert_eq!(taken, "name/inside");
		assert!(folder.join("name/inside").exists());
		let plain = "Stashes the changes in \u{201c}name\u{201d}. Your other files stay as they are.";
		assert_ne!(text, plain);
	}
	#[test]
	fn restore_test_files_of_a_change_of_jj_go_by_both_names_and_new_ones_are_said_to_go() {
		let file = |path: &str, change, submodule| FileStatus {
			path: PathBuf::from(path),
			original: (change == Change::Renamed).then(|| PathBuf::from("old")),
			state: FileState::InChange { change: Some(change), is_conflicted: false },
			submodule,
			is_gone: false,
		};
		let inherited = FileStatus {
			state: FileState::InChange { change: None, is_conflicted: true },
			..file("both", Change::Modified, false)
		};
		let files = vec![
			file("edited", Change::Modified, false),
			file("new", Change::Added, false),
			file("renamed", Change::Renamed, false),
			file("sub", Change::Modified, true),
			inherited,
			file("place", Change::Deleted, false),
			file("place/new", Change::Added, false),
			file("placeholder", Change::Added, false),
		];
		let head = Head::Change { commit: String::from("abc"), change: "k".repeat(32), unique: 1 };
		let status = Status { head, ..Question::status(&files) };
		let asked = |places: &[usize]| {
			let meant = Meant { files: places.iter().map(|place| &status.files[*place]).collect() };
			Question::discard(&status, &meant).expect("no refusal")
		};
		let restores = |question: &Question| match question.chosen(&[], &[]) {
			Some(vcs::Action::Jj(jj::Action::Restore(restored))) => restored,
			other => panic!("no restore: {other:?}"),
		};
		let names = |names: &[&str]| Some(names.iter().map(PathBuf::from).collect::<Vec<_>>());
		assert_eq!(restores(&asked(&[2]).expect("a question")).names, names(&["old", "renamed"]));
		let new = asked(&[1]).expect("a question");
		assert!(new.text.contains("\u{201c}new\u{201d}") && new.text.contains("it's deleted"), "{}", new.text);
		let several = asked(&[0, 1, 2, 3, 4]).expect("a question");
		assert!(several.text.contains("3 files") && several.text.contains("One of them is new"), "{}", several.text);
		// a file can't come back where a folder stands, so that goes with it, and is named
		for place in [5, 6] {
			let both = asked(&[place]).expect("a question");
			assert_eq!(restores(&both).names, names(&["place", "place/new"]));
			assert!(both.text.contains("2 files") && both.text.contains("One of them is new"), "{}", both.text);
		}
		// neither a submodule nor a conflict of an older change is anything that this change did
		assert!(asked(&[3, 4]).is_none());
		let all = Question::discard_all(&status).expect("no refusal").expect("a question");
		assert_eq!(restores(&all).names, None);
	}
}
