use {
	super::{
		MainWindow, Open, Section,
		trees::{More, Tree, TreeLine},
	},
	crate::{
		git::{Action, MergeCommit},
		jj::{self, Named, Revset, Target},
		settings::Ticks,
		ui::{
			AddRemote, CreateNewTag, DeleteBranches, Merge, OpenInTerminal, PublishTag, QuickMerge, QuickRebase, Rebase,
			RenameBranch, ShowInFinder,
			commit_menu::CommitMenu,
			dragged::{Dragged, EdgeScroll},
			history::History,
			name_menu::NameMenu,
			question::Question,
			related::{RelatedMenu, RelatedRow},
			screen::Topic,
			session::{Deleted, Loaded, Made, Renamed, Session},
			sidebar::{BranchKind, BranchRow, Mark},
			working_copy::Picked,
		},
		vcs::{Head, References, Tool},
	},
	gpui::{App, ClickEvent, Context, DragMoveEvent, Entity, FocusHandle, Modifiers, Pixels, ScrollStrategy, Window, px},
	gpui_component::{VirtualListScrollHandle, WindowExt},
	std::{
		collections::BTreeSet,
		ffi::{OsStr, OsString},
		iter,
		path::Path,
		rc::Rc,
	},
};

/// one line of the sidebar, of which only the ones in sight are drawn
pub(super) enum Line {
	Heading(&'static str),
	View(Section),
	/// one of jj, which shows as a history of its own
	Revset(Revset),
	NewRevset,
	Tree(Rc<TreeLine>),
	More(More),
	Related(RelatedRow),
}

impl Line {
	pub fn height(&self) -> Pixels {
		px(match self {
			Self::Heading(_) => 29.,
			_ => 26.,
		})
	}

	/// the branch or the tag that can be picked here, which a remote and a name that is gone can't, because they have no
	/// history of their own
	fn picks(&self) -> Option<&BranchRow> {
		let Self::Tree(line) = self else {
			return None;
		};
		let row = line.branch.as_ref()?;
		(!matches!(row.kind, BranchKind::Server(_) | BranchKind::Gone(_))).then_some(row)
	}
}

/// the list of the branches and tags in the sidebar: whether it has the keyboard, and how far it is scrolled
pub(super) struct BranchList {
	pub focus: FocusHandle,
	pub scroll: VirtualListScrollHandle,
	/// the row that the last click was on, by the name of a branch in full or the folder of a worktree
	pub clicked: Option<OsString>,
	edge: EdgeScroll,
}

impl BranchList {
	pub fn new(focus: FocusHandle) -> Self {
		Self { focus, scroll: VirtualListScrollHandle::new(), clicked: None, edge: EdgeScroll::default() }
	}

	/// notes a click on a row, and says whether it ends a double click that began there
	/// the click before can have been on "Show More" or a folder, which brought this row below the pointer
	pub fn clicked_twice(&mut self, click: &ClickEvent, row: &OsStr) -> bool {
		let before = self.clicked.replace(OsString::from(row));
		click.click_count() == 2 && before.is_some_and(|before| before == row)
	}

	/// a click on a row, where only branches of mine can be picked together
	/// gives back whose history is shown then, which is that of the row unless the click let go of it
	fn click(picked: &mut Picked<OsString>, listed: &[BranchRow], row: &BranchRow, modifiers: Modifiers) -> OsString {
		let mine = listed.iter().filter(|row| matches!(row.kind, BranchKind::Local(_)));
		let mine = mine.map(|row| &row.reference).collect::<BTreeSet<_>>();
		let is_mine = |name: &OsString| mine.contains(name);
		let together = is_mine(&row.reference) && picked.keys.iter().all(is_mine);
		let modifiers = match together {
			true => modifiers,
			false => Modifiers::none(),
		};
		let listed = listed.iter().map(|row| row.reference.clone());
		picked.click(listed.filter(is_mine), row.reference.clone(), modifiers);
		if picked.keys.contains(&row.reference) {
			return row.reference.clone();
		}
		match picked.keys.last() {
			Some(left) => left.clone(),
			// something has to be picked for as long as its history is in sight
			None => {
				picked.keys.insert(row.reference.clone());
				row.reference.clone()
			}
		}
	}

	/// moves the list as far as it goes
	fn scroll_by(&self, step: Pixels) {
		self.scroll.set_offset(EdgeScroll::moved(self.scroll.offset(), self.scroll.max_offset(), step));
	}
}

/// what can be done with the branches and the tags, from the toolbar, the menu bar and the sidebar
impl MainWindow {
	pub(super) fn ready(&self) -> Option<&Open> {
		self.open.as_ref()?.ready()
	}

	/// asks one of the questions about a repository that is open
	pub(super) fn ask(&self, question: Question, window: &mut Window, cx: &mut Context<Self>) {
		if let Some(open) = self.ready() {
			Session::ask(&open.session.downgrade(), question, window, cx);
		}
	}

	/// the branch that is followed, which a merge and a rebase start out with
	fn followed(&self, cx: &Context<Self>) -> Option<OsString> {
		self.ready()?.session.read(cx).references.ready()?.follows()
	}

	/// asks which branch is joined with the one that is checked out, starting with what that follows
	fn ask_to_join(&self, question: Question, window: &mut Window, cx: &mut Context<Self>) {
		let question = match self.followed(cx) {
			Some(followed) => question.about(followed),
			None => question,
		};
		self.ask(question, window, cx);
	}

	/// whether git said what is checked out by now, which the sheets of a push, a merge and a rebase start with
	pub(super) fn knows_head(&self, cx: &Context<Self>) -> bool {
		self.ready().is_some_and(|open| !open.session.read(cx).moves_head())
	}

	/// whether something can be merged or rebased, which has to wait while a rebase does
	pub(super) fn can_join(&self, cx: &Context<Self>) -> bool {
		let rebase_waits = |open: &Open| open.session.read(cx).rebase_waits();
		self.knows_head(cx) && !self.ready().is_some_and(rebase_waits)
	}

	pub(super) fn merge(&mut self, _: &Merge, window: &mut Window, cx: &mut Context<Self>) {
		self.ask_to_join(Question::merge(""), window, cx);
	}

	/// merges what the checked-out branch follows, and asks what to merge where it follows nothing
	pub(super) fn quick_merge(&mut self, _: &QuickMerge, window: &mut Window, cx: &mut Context<Self>) {
		let (Some(open), Some(followed)) = (self.ready(), self.followed(cx)) else {
			return self.merge(&Merge, window, cx);
		};
		let commit = match cx.global::<Ticks>().merge_commits {
			true => MergeCommit::Always,
			false => MergeCommit::WhenNeeded,
		};
		let merge = Action::Merge(followed, commit);
		Session::begin(&open.session.downgrade(), merge, window, cx);
	}

	pub(super) fn rebase(&mut self, _: &Rebase, window: &mut Window, cx: &mut Context<Self>) {
		match self.tool(cx) {
			Tool::Git => self.ask_to_join(Question::rebase(""), window, cx),
			Tool::Jj => {
				// another window or a terminal can have gone elsewhere before there is an answer
				let head = self.ready().and_then(|open| open.session.read(cx).status.ready()).map(|status| &status.head);
				let current = match head {
					Some(Head::Change { change, .. }) => jj::Target::Change(change.clone()),
					_ => jj::Target::Current,
				};
				let moved = jj::Moved::Branch(current);
				self.ask(Question::rebase_jj(moved, "the branch of your current change"), window, cx);
			}
		}
	}

	/// rebases onto what the checked-out branch follows, where a warning about others still comes first
	pub(super) fn quick_rebase(&mut self, _: &QuickRebase, window: &mut Window, cx: &mut Context<Self>) {
		let (Some(open), Some(followed)) = (self.ready(), self.followed(cx)) else {
			return self.rebase(&Rebase, window, cx);
		};
		Session::rebase(&open.session.downgrade(), followed, window, cx);
	}

	/// what is checked out, as a dialog starts out with it
	pub(super) fn checked_out(open: &Open, cx: &Context<Self>) -> String {
		let status = open.session.read(cx).status.ready();
		match status.map(|status| &status.head) {
			Some(Head::Branch { branch, .. } | Head::Unborn { branch }) => branch.to_string_lossy().into_owned(),
			Some(Head::Detached { commit } | Head::Change { commit, .. }) => commit.clone(),
			None => String::new(),
		}
	}

	/// asks for a new tag, at the commit that is selected while the history is in sight
	pub(super) fn create_tag(&mut self, _: &CreateNewTag, window: &mut Window, cx: &mut Context<Self>) {
		if self.tool(cx) == Tool::Jj {
			return self.create_name(Named::Tag(OsString::new()), window, cx);
		}
		if let Some(open) = self.ready() {
			let selected = open.history.read(cx).selected();
			let selected = selected.filter(|_| self.section == Section::History);
			let revision = selected.map_or_else(|| Self::checked_out(open, cx), String::from);
			self.ask(Question::create_tag(&revision), window, cx);
		}
	}

	/// asks for the name of a bookmark or a tag at the change that is selected in the history, or at my latest one
	pub(super) fn create_name(&self, name: Named, window: &mut Window, cx: &mut Context<Self>) {
		let selected = self
			.ready()
			.filter(|_| self.section == Section::History)
			.and_then(|open| open.history.read(cx).selected_commit().map(CommitMenu::of_change));
		let (target, place) = selected.unwrap_or_else(|| (Target::Latest, String::from("your latest change")));
		self.ask(Question::create_name(name, target, &place), window, cx);
	}

	/// asks which tag goes to a remote, starting with the one that is picked
	pub(super) fn publish_tag(&mut self, _: &PublishTag, window: &mut Window, cx: &mut Context<Self>) {
		if let Some(open) = self.ready() {
			let picked = self.picked(open, cx).unwrap_or_default().to_string_lossy();
			let tag = picked.strip_prefix("refs/tags/").unwrap_or_default();
			self.ask(Question::publish_tag(tag), window, cx);
		}
	}

	pub(super) fn add_remote(&mut self, _: &AddRemote, window: &mut Window, cx: &mut Context<Self>) {
		let question = match self.tool(cx) {
			Tool::Git => Question::add_remote(),
			Tool::Jj => Question::add_remote_jj(),
		};
		self.ask(question, window, cx);
	}

	pub(super) fn show_in_finder(&mut self, _: &ShowInFinder, _: &mut Window, cx: &mut Context<Self>) {
		if let Some(open) = self.ready() {
			cx.reveal_path(open.session.read(cx).repository.folder());
		}
	}

	pub(super) fn open_in_terminal(&mut self, _: &OpenInTerminal, window: &mut Window, cx: &mut Context<Self>) {
		if let Some(open) = self.ready() {
			let folder = open.folder(cx);
			self.ask_repositories(window, cx, |view, _, cx| view.open_in_terminal(&folder, cx));
		}
	}

	/// whether a folder of the sidebar shows what is in it
	/// the folders of my own branches start out open, and under a remote only the remote itself does, because
	/// that is where the branches of everybody else are
	fn shows_folder(&self, title: &str, repository: &Path, folder: &str) -> bool {
		let starts_open = title != "Remotes" || !folder.contains('/');
		let toggled = self.settings.is_toggled(repository, &format!("{title}/{folder}"));
		starts_open != toggled
	}

	/// every line of the sidebar, without what is below a heading that is closed
	pub(super) fn lines(&self, open: &Open, cx: &App) -> Vec<Line> {
		let session = open.session.read(cx);
		let repository = session.repository.folder();
		let mut lines = Vec::new();
		let mut add = |title: &'static str, below: Vec<Line>| {
			lines.push(Line::Heading(title));
			if !self.settings.is_toggled(repository, title) {
				lines.extend(below);
			}
		};
		let tool = session.repository.tool();
		let mut views = Vec::new();
		for section in Section::views(tool) {
			views.push(Line::View(*section));
			if let Some(revsets) = session.revsets.as_ref().filter(|_| *section == Section::History) {
				views.extend(revsets.all.iter().cloned().map(Line::Revset));
				views.push(Line::NewRevset);
			}
		}
		add("Workspace", views);
		if let Some(references) = session.references.ready() {
			let head = session.status.ready().map(|status| &status.head);
			for tree in open.trees.get_or_init(|| Tree::all(tool, head, references)) {
				let title = tree.title;
				// what is checked out or picked and a branch that was just made stay in sight, and so does what was
				// picked before, because a row that goes away with a click moves the ones below it, and the second
				// click of a double click then lands on another one
				let below = tree.shown(
					|folder| self.shows_folder(title, repository, folder),
					|list| self.settings.is_toggled(repository, list),
					|row| {
						row.marks.contains(&Mark::Head)
							|| open.made.contains(&row.reference)
							|| open.were_picked.contains(&row.reference)
					},
				);
				add(title, below);
			}
		}
		for (title, rows) in open.related.read(cx).sections() {
			add(title, rows.into_iter().map(Line::Related).collect());
		}
		lines
	}

	/// every branch and tag that has a row, in the order of the rows
	fn listed(&self, open: &Open, cx: &App) -> Vec<BranchRow> {
		let lines = self.lines(open, cx);
		lines.iter().filter_map(Line::picks).cloned().collect()
	}

	/// picks a branch or a tag, shows its history and gives the sidebar the keyboard
	pub(super) fn pick(&mut self, row: &BranchRow, modifiers: Modifiers, window: &mut Window, cx: &mut Context<Self>) {
		let Some(open) = self.ready() else {
			return;
		};
		let listed = self.listed(open, cx);
		let shows = self.picked(open, cx).is_some();
		let Some(Loaded::Ready(open)) = &mut self.open else {
			return;
		};
		// what is picked in a view that is out of sight does not show, so nothing is added to it
		if !shows {
			open.branches = Picked::default();
		}
		let shown = BranchList::click(&mut open.branches, &listed, row, modifiers);
		open.were_picked.extend(open.branches.keys.iter().cloned());
		self.show_branch(&shown, window, cx);
		// one that stands at two places waits for a decision
		if let (false, BranchKind::Local(name), Some(open)) = (modifiers.modified(), &row.kind, self.ready())
			&& let Some(references) = open.session.read(cx).references.ready()
			&& references.branches.iter().any(|mine| mine.name == *name && mine.also_at.is_some())
		{
			let about = jj::About::Bookmark(name.clone());
			self.show_screen(Topic::Repair(about), window, cx);
		}
		// the arrows go on from there
		self.sidebar.focus.focus(window, cx);
	}

	/// has a folder show its beginning again, which also lets go of the rows in it that were picked before
	pub(super) fn show_less(&mut self, list: &str) {
		let Some(Loaded::Ready(open)) = &mut self.open else {
			return;
		};
		let trees = open.trees.get().into_iter().flatten();
		for name in trees.flat_map(|tree| tree.below(list)) {
			if !open.branches.keys.contains(name) {
				open.were_picked.remove(name);
			}
		}
	}

	/// whether a row of the sidebar is picked, which shows only while the history of a branch does
	pub(super) fn is_picked(&self, reference: &OsStr, open: &Open, cx: &App) -> bool {
		self.picked(open, cx).is_some() && open.branches.keys.contains(reference)
	}

	/// goes up or down among the rows, from the one that shows its history
	pub(super) fn pick_neighbor(&mut self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
		let Some(open) = self.ready() else {
			return;
		};
		let lines = self.lines(open, cx);
		let rows = lines.iter().enumerate();
		let rows = rows.filter(|(_, line)| matches!(line, Line::Related(_)) || line.picks().is_some());
		let rows = rows.collect::<Vec<_>>();
		let (picked, beside) = (self.picked(open, cx), &open.related.read(cx).picked);
		let place = rows.iter().position(|(_, line)| match line {
			Line::Related(row) => Some(&row.folder) == beside.as_ref(),
			line => line.picks().map(|row| row.reference.as_os_str()) == picked,
		});
		let next = History::neighbor(place, rows.len(), forward);
		if let Some((line, row)) = next.and_then(|next| rows.get(next)) {
			// no further than it takes to have the whole row in sight
			self.sidebar.scroll.scroll_to_item(*line, ScrollStrategy::Nearest);
			match row {
				Line::Related(row) => self.pick_related(row, window, cx),
				line => {
					if let Some(row) = line.picks() {
						self.pick(row, Modifiers::none(), window, cx);
					}
				}
			}
		}
	}

	/// the picked branches of mine, without the one that is checked out, which git does not delete
	pub(super) fn picked_to_delete(&self, open: &Open, cx: &App) -> Vec<OsString> {
		let listed = self.listed(open, cx).into_iter();
		let picked = listed.filter(|row| self.is_picked(&row.reference, open, cx));
		let picked = picked.filter(|row| !row.marks.contains(&Mark::Head));
		let names = picked.filter_map(|row| match row.kind {
			BranchKind::Local(name) => Some(name),
			_ => None,
		});
		names.collect()
	}

	pub(super) fn delete_branches(&mut self, _: &DeleteBranches, window: &mut Window, cx: &mut Context<Self>) {
		if let Some(row) = self.picked_related(cx) {
			return self.follow_related(RelatedMenu::Remove, &row, window, cx);
		}
		if self.tool(cx) == Tool::Jj {
			return self.choose_for_picked(NameMenu::Delete, window, cx);
		}
		if let Some(open) = self.ready() {
			let branches = self.picked_to_delete(open, cx);
			Session::delete_branches(&open.session.downgrade(), branches, window, cx);
		}
	}

	/// does what an entry of the menu does for the bookmark or the tag whose history is in sight
	fn choose_for_picked(&self, entry: NameMenu, window: &mut Window, cx: &mut Context<Self>) {
		let chosen = self.ready().and_then(|open| {
			let picked = self.picked(open, cx)?;
			let row = self.listed(open, cx).into_iter().find(|row| row.reference == picked)?;
			let references = open.session.read(cx).references.ready()?;
			Some((entry.of_row(&row, references)?, open.session.downgrade()))
		});
		if let Some((chosen, session)) = chosen {
			chosen.follow(&session, window, cx);
		}
	}

	/// asks for another name of the branch of mine whose history is in sight, or opens a worktree or a submodule,
	/// which has no other name to get
	pub(super) fn rename_branch(&mut self, _: &RenameBranch, window: &mut Window, cx: &mut Context<Self>) {
		if let Some(row) = self.picked_related(cx) {
			return self.follow_related(RelatedMenu::Open, &row, window, cx);
		}
		if self.tool(cx) == Tool::Jj {
			return self.choose_for_picked(NameMenu::Rename, window, cx);
		}
		let picked = self.ready().and_then(|open| {
			let picked = self.picked(open, cx)?;
			let listed = self.listed(open, cx).into_iter();
			listed
				.filter_map(|row| match row.kind {
					BranchKind::Local(name) if row.reference == picked => Some(name),
					_ => None,
				})
				.next()
		});
		if let Some(branch) = picked {
			self.ask(Question::rename_branch(&branch), window, cx);
		}
	}

	/// the repository of a session, which can be one that was put aside meanwhile
	pub(super) fn open_of(&mut self, session: &Entity<Session>) -> Option<&mut Open> {
		let shown = match &mut self.open {
			Some(Loaded::Ready(open)) => Some(open),
			_ => None,
		};
		let mut open = shown.into_iter().chain(&mut self.kept);
		open.find(|open| open.session == *session)
	}

	/// a branch that was picked stays picked under its new name, also in a repository that was put aside meanwhile
	pub(super) fn branch_renamed(&mut self, session: &Entity<Session>, renamed: &Renamed, cx: &mut Context<Self>) {
		let names = [&renamed.from, &renamed.to];
		let [from, to] = names.map(|name| References::full("refs/heads", name));
		let Some(open) = self.open_of(session) else {
			return;
		};
		open.history.update(cx, |history, _| history.rename(&from, &to));
		if open.branches.keys.contains(&from) {
			open.branches.click(iter::empty(), to.clone(), Modifiers::none());
		}
		// the new name can stand anywhere in the list
		open.made.insert(to);
	}

	/// a branch or a tag that was deleted is picked no longer, also in a repository that was put aside meanwhile
	/// not left to the next answer of git, which an undo right behind the delete can be faster than, and then
	/// what comes back would be picked or not by which of the two was first
	pub(super) fn branch_deleted(
		&mut self,
		session: &Entity<Session>,
		Deleted(reference): &Deleted,
		cx: &mut Context<Self>,
	) {
		let Some(open) = self.open_of(session) else {
			return;
		};
		open.history.update(cx, |history, cx| history.leave(reference, cx));
		open.branches.keys.remove(reference);
	}

	/// a new branch stays in sight, and one that is checked out is picked as a click on its row picks it, wherever
	/// that row is hidden
	/// only in the repository that shows, because one that was put aside has no row to go to
	pub(super) fn branch_made(
		&mut self,
		session: &Entity<Session>,
		Made(name): &Made,
		window: &mut Window,
		cx: &mut Context<Self>,
	) {
		let reference = References::full("refs/heads", name);
		if let Some(open) = self.open_of(session) {
			open.made.insert(reference.clone());
		}
		// a change that came right after it can have checked out something else again
		let status = session.read(cx).status.ready();
		let is_checked_out =
			status.is_some_and(|status| matches!(&status.head, Head::Branch { branch, .. } if branch == name));
		if self.session() != Some(session) || !is_checked_out {
			return;
		}
		let title = "Branches";
		let repository = session.read(cx).repository.folder().to_path_buf();
		let name = name.to_string_lossy();
		let folders = name.match_indices('/').map(|(end, _)| &name[..end]);
		let closed = folders.filter(|folder| !self.shows_folder(title, &repository, folder));
		let closed = closed.map(|folder| format!("{title}/{folder}"));
		let heading = Some(String::from(title));
		let heading = heading.filter(|title| self.settings.is_toggled(&repository, title));
		let hidden = heading.into_iter().chain(closed).collect::<Vec<_>>();
		if !hidden.is_empty() {
			self.change_settings(
				|settings| {
					for part in &hidden {
						settings.toggle(&repository, part);
					}
				},
				cx,
			);
		}
		let Some(open) = self.ready() else {
			return;
		};
		let lines = self.lines(open, cx);
		let mut rows = lines.iter().enumerate();
		let row = rows.find_map(|(line, row)| {
			let row = row.picks().filter(|row| row.reference == reference)?;
			Some((line, row))
		});
		let Some((line, row)) = row else {
			return;
		};
		// a dialog that was opened meanwhile keeps the keyboard
		let writing = window.focused(cx).filter(|_| window.has_active_dialog(cx));
		self.sidebar.scroll.scroll_to_item(line, ScrollStrategy::Nearest);
		self.pick(row, Modifiers::none(), window, cx);
		if let Some(writing) = writing {
			writing.focus(window, cx);
		}
	}

	/// scrolls the sidebar for as long as something is held at one of its edges
	pub(super) fn scroll_at_edge(&mut self, moved: &DragMoveEvent<Dragged>, _: &mut Window, cx: &mut Context<Self>) {
		EdgeScroll::follow(self, moved, |this| &mut this.sidebar.edge, |this, step| this.sidebar.scroll_by(step), cx);
	}
}

#[cfg(test)]
pub(super) mod tests {
	use {
		super::{BranchList, Line, MainWindow, Picked, Section},
		crate::{
			command::Effect,
			git::{Action, Hooks, InProgress, MergeCommit, NewBranch, NewWorktree, PushTo, Risk, SignOff, TreeBranch},
			sandbox::Sandbox,
			settings::SettingsFile,
			ui::{
				Commit, CreateNewTag, Gooey, Merge, OpenInTerminal, Push, QuickMerge, QuickPush, QuickRebase, Rebase,
				dragged::{DropPlace, EdgeScroll, Target},
				remote_questions::RemoteTask,
				screen::Screen,
				session::{Activity, Loaded, Refreshed, Renamed, Session},
				sidebar::{BranchKind, BranchRow, Mark},
				stashes::Stashes,
				tree::TreeKind,
				working_copy::WorkingCopy,
				worktree_sheet::WorktreeSheet,
			},
			vcs::{self, Failure, Place, References},
		},
		gpui::{
			App, AppContext, Empty, Entity, KeyUpEvent, Keystroke, Modifiers, MouseButton, MouseDownEvent, MouseMoveEvent,
			MouseUpEvent, Pixels, Point, TestAppContext, VisualTestContext, WeakEntity, Window, bounds, point, px, size,
		},
		gpui_component::{Root, WindowExt},
		smol::channel::Sender,
		std::{
			cell::Cell,
			ffi::{OsStr, OsString},
			fs,
			path::{Path, PathBuf},
			rc::Rc,
			thread,
			time::{Duration, Instant},
		},
	};

	/// the main window with a repository of the sandbox in it
	pub struct Shown<'app> {
		pub main: Entity<MainWindow>,
		pub cx: &'app mut VisualTestContext,
	}

	impl<'app> Shown<'app> {
		pub fn new(sandbox: &Sandbox, folder: &Path, app: &'app mut TestAppContext) -> Self {
			app.update(|cx| {
				gpui_component::init(cx);
				cx.set_app_identity("test", "Gooey");
				cx.bind_keys(Gooey::keys());
			});
			let (runner, folder) = (sandbox.runner().clone(), folder.to_path_buf());
			let settings = SettingsFile::open(sandbox.root().join("settings.json"));
			let mut main = None;
			let (_, cx) = app.add_window_view(|window, cx| {
				let view = main.insert(cx.new(|cx| MainWindow::new(Ok(runner), settings, Some(folder), window, cx)));
				Root::new(view.clone(), window, cx)
			});
			cx.simulate_resize(size(px(1200.), px(800.)));
			let main = main.expect("a view");
			Self { main, cx }
		}

		pub fn until<Value>(&mut self, what: &str, found: impl Fn(&mut Self) -> Option<Value>) -> Value {
			let began = Instant::now();
			loop {
				self.cx.run_until_parked();
				if let Some(value) = found(self) {
					return value;
				}
				assert!(began.elapsed() < Duration::from_secs(20), "never {what}");
				thread::sleep(Duration::from_millis(5));
			}
		}

		/// opens a folder in the same window and waits until its references are there
		pub fn open(&mut self, folder: &Path) {
			self.main.update_in(self.cx, |main, window, cx| main.open(folder.to_path_buf(), window, cx));
			self.until("the other one", |shown| {
				shown.main.read_with(shown.cx, |main, cx| {
					let open = main.ready()?;
					let references = open.session.read(cx).references.ready();
					(references.is_some() && open.folder(cx) == folder).then_some(())
				})
			});
		}

		/// a window that goes from a repository of git to one of jj
		pub fn with_jj(sandbox: &Sandbox, folder: &Path, app: &'app mut TestAppContext) -> Self {
			// a test that starts the app once more has it already
			let beside = Some(sandbox.root().join("beside")).filter(|beside| beside.exists());
			let beside = beside.unwrap_or_else(|| sandbox.repository("beside"));
			let mut shown = Self::new(sandbox, &beside, app);
			shown.place("Workspace Stashes");
			shown.main.update_in(shown.cx, |main, window, cx| main.open(folder.to_path_buf(), window, cx));
			shown.place("Workspaces clone");
			shown
		}

		pub fn place(&mut self, selector: &'static str) -> Point<Pixels> {
			self.until(selector, |shown| shown.cx.debug_bounds(selector)).center()
		}

		pub fn session<Value>(&self, read: impl Fn(&Session) -> Value) -> Value {
			self.main.read_with(self.cx, |main, cx| {
				let open = main.open.as_ref().and_then(Loaded::ready).expect("open");
				read(open.session.read(cx))
			})
		}

		pub fn working_copy(&self) -> Entity<WorkingCopy> {
			self.main.read_with(self.cx, |main, _| {
				let open = main.open.as_ref().and_then(Loaded::ready).expect("open");
				open.working_copy.clone()
			})
		}

		/// waits until everything that was asked for is done, whether git was read since or not
		fn finish(&mut self) {
			self.until("still", |shown| {
				shown
					.session(|session| !session.is_busy() && session.activity.iter().all(|activity| activity.result.is_some()))
					.then_some(())
			});
		}

		/// waits until everything that was asked for is done and read anew
		/// the answer is waited for, because a read that was only asked for has shown nothing yet, and what a test
		/// does next would be faster than it on one day and slower on another
		pub fn settle(&mut self) {
			self.finish();
			let read = Rc::new(Cell::new(false));
			let _hearing = self.main.update(self.cx, |main, cx| {
				let session = main.ready().expect("open").session.clone();
				let heard = Rc::clone(&read);
				let hearing = cx.subscribe(&session, move |_, _, _: &Refreshed, _| heard.set(true));
				session.update(cx, Session::refresh);
				hearing
			});
			self.until("read anew", |_| read.get().then_some(()));
		}

		pub fn click(&mut self, selector: &'static str, modifiers: Modifiers) {
			let place = self.place(selector);
			self.cx.simulate_click(place, modifiers);
			self.cx.run_until_parked();
		}

		/// takes hold of a row and carries it to another place
		pub fn carry(&mut self, from: &'static str, to: &'static str, modifiers: Modifiers) {
			let (from, to) = (self.place(from), self.place(to));
			self.cx.simulate_event(MouseDownEvent {
				position: from,
				button: MouseButton::Left,
				click_count: 1,
				modifiers,
				..MouseDownEvent::default()
			});
			for position in [from + point(px(8.), px(0.)), to] {
				self.cx.simulate_event(MouseMoveEvent { position, pressed_button: Some(MouseButton::Left), modifiers });
			}
			self.cx.run_until_parked();
		}

		pub fn drop(&mut self, to: &'static str, modifiers: Modifiers) {
			let position = self.place(to);
			self.cx.simulate_event(MouseUpEvent { position, button: MouseButton::Left, click_count: 1, modifiers });
			self.cx.run_until_parked();
		}

		/// the row of a commit in the history, once the list has it
		pub fn row_of(&mut self, commit: &str) -> &'static str {
			let row = self.until("a row", |shown| {
				shown.main.read_with(shown.cx, |main, cx| main.ready()?.history.read(cx).row_of(commit))
			});
			format!("commit {row}").leak()
		}

		pub fn selected_commit(&self) -> Option<String> {
			let history = |main: &MainWindow, cx: &App| main.ready()?.history.read(cx).selected().map(String::from);
			self.main.read_with(self.cx, history)
		}

		/// the bookmark and the remote of the push screen, once it is there
		pub fn pushes(&mut self) -> [OsString; 2] {
			self.until("a push", |shown| {
				shown.main.read_with(shown.cx, |main, cx| match main.screen()? {
					Screen::Push(view) => view.read(cx).listed(),
					_ => None,
				})
			})
		}

		/// asks for a change that waits until it is told to go on
		pub fn holds_up(&mut self, action: impl Into<vcs::Action>) -> Sender<Result<(), Failure>> {
			self.main.update(self.cx, |main, cx| {
				let session = main.ready().expect("open").session.clone();
				session.update(cx, |session, cx| session.act_once_told(action, cx))
			})
		}

		/// has a long list show all of its rows
		fn show_all(&mut self, folder: &Path, list: &str) {
			self.main.update(self.cx, |main, cx| {
				let list = format!("More/{list}");
				main.change_settings(|settings| settings.toggle(folder, &list), cx);
			});
		}

		pub fn open_menu(&mut self, selector: &'static str) {
			let place = self.place(selector);
			let (button, modifiers) = (MouseButton::Right, Modifiers::none());
			self.cx.simulate_mouse_down(place, button, modifiers);
			self.cx.simulate_mouse_up(place, button, modifiers);
			self.cx.run_until_parked();
		}

		pub fn asks(&mut self) -> bool {
			self.cx.update(|window, cx| window.has_active_dialog(cx))
		}

		/// what stands below a heading, as text: two spaces for each folder around a line, a sign in front of a
		/// folder, and the words of a link
		fn tree(&mut self, title: &str) -> Vec<String> {
			self.cx.run_until_parked();
			self.main.read_with(self.cx, |main, cx| {
				let lines = main.lines(main.ready().expect("open"), cx);
				let is_title = |line: &Line| matches!(line, Line::Heading(other) if *other == title);
				let below = lines.iter().skip_while(|line| !is_title(line)).skip(1);
				let drawn = below.map_while(|line| match line {
					Line::Tree(line) => {
						let sign = match line.row.kind {
							TreeKind::Folder { is_open: true } => "v ",
							TreeKind::Folder { is_open: false } => "> ",
							TreeKind::Name(_) => "",
						};
						let around = "  ".repeat(line.row.depth);
						Some(format!("{around}{sign}{}", line.row.label))
					}
					Line::More(more) => Some(format!("{}{more}", "  ".repeat(more.depth))),
					_ => None,
				});
				drawn.collect()
			})
		}

		/// every place of the sidebar that is blue because what is dragged can be dropped there
		fn lit(&mut self) -> Vec<String> {
			self.cx.run_until_parked();
			self.main.update(self.cx, |main, cx| {
				let open = main.ready().expect("open");
				let lines = main.lines(open, cx);
				let rows = lines.iter().filter_map(|line| match line {
					Line::Tree(line) => line.branch.clone().map(Target::Row),
					_ => None,
				});
				let others = [Target::WorkingCopy, Target::Branches, Target::Tags];
				let lit = rows.chain(others).filter(|target| MainWindow::drop_place(target.clone(), open, cx).is_lit(cx));
				let names = lit.map(|target| match target {
					Target::Row(row) => row.name,
					other => format!("{other:?}"),
				});
				names.collect()
			})
		}

		fn picked(&self) -> Vec<String> {
			self.main.read_with(self.cx, |main, _| {
				let picked = main.ready().expect("open").branches.keys.iter();
				picked.map(|name| name.to_string_lossy().into_owned()).collect()
			})
		}
	}

	impl Sandbox {
		/// makes many branches or tags at once, each one named in full
		fn with_names(&self, folder: &Path, names: impl Iterator<Item = String>) {
			let commit = self.text(folder, &["rev-parse", "HEAD"]);
			let names = names.map(|name| format!("{commit} {name}\n"));
			fs::write(folder.join(".git/packed-refs"), names.collect::<String>()).expect("written");
		}

		/// a branch that changes the same line as the checked-out one, which a rebase onto it stops at
		fn with_a_clash(&self, name: &str) -> PathBuf {
			let folder = self.committed(name, &[("file", b"base\n")]);
			self.git(&folder, &["checkout", "--quiet", "-b", "other"]);
			self.commit(&folder, "file", "theirs\n");
			self.git(&folder, &["checkout", "--quiet", "-b", "topic", "main"]);
			self.commit(&folder, "file", "mine\n");
			folder
		}
	}

	const OPTION: Modifiers = Modifiers { control: false, alt: true, shift: false, platform: false, function: false };

	#[test]
	fn section_test_menu_of_a_heading_creates_and_the_line_around_it_goes_with_the_menu() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("headings");
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(&sandbox, &folder, &mut app);
		for (heading, title) in [
			("heading Branches", "Create New Branch"),
			("heading Remotes", "Add New Remote"),
			("heading Tags", "Create New Tag"),
		] {
			shown.open_menu(heading);
			let line = shown.cx.debug_bounds("menu outline").expect("a line");
			let around = shown.cx.debug_bounds(heading).expect("a heading");
			assert!(around.contains(&line.center()), "{heading}");
			shown.cx.simulate_keystrokes("escape");
			assert_eq!(shown.cx.debug_bounds("menu outline"), None, "{heading}");
			assert!(!shown.asks());
			shown.open_menu(heading);
			shown.cx.simulate_keystrokes("down enter");
			shown.cx.run_until_parked();
			assert!(shown.asks(), "{title}");
			assert_eq!(shown.cx.debug_bounds("menu outline"), None, "{title}");
			shown.cx.simulate_keystrokes("escape");
		}
		// the heading is neither folded nor picked by it
		shown.place("Branches main");
		// a row has the line too, and is not selected by the menu
		shown.open_menu("Branches main");
		let line = shown.cx.debug_bounds("menu outline").expect("a line");
		assert_eq!(shown.cx.debug_bounds("Branches main"), Some(line));
		assert_eq!(shown.picked(), Vec::<String>::new());
	}

	#[test]
	fn with_menu_test_new_branch_of_a_remote_one_has_its_name_until_another_is_typed_and_follows() {
		let sandbox = Sandbox::new();
		let (folder, elsewhere) = sandbox.with_remote("named");
		sandbox.git(&elsewhere, &["checkout", "--quiet", "-b", "topic"]);
		sandbox.git(&elsewhere, &["push", "--quiet", "origin", "topic"]);
		sandbox.git(&folder, &["fetch", "--quiet"]);
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(&sandbox, &folder, &mut app);
		for (typed, followed) in [("", "topic@{upstream}"), ("mine", "mine@{upstream}")] {
			// below pull, merge, rebase and track
			shown.open_menu("Remotes topic");
			shown.cx.simulate_keystrokes("down down down down down enter");
			shown.cx.run_until_parked();
			assert!(shown.asks());
			shown.cx.simulate_input(typed);
			shown.cx.simulate_keystrokes("enter");
			shown.settle();
			assert_eq!(sandbox.text(&folder, &["rev-parse", "--abbrev-ref", followed]), "origin/topic");
		}
	}

	#[test]
	fn with_menu_test_line_stays_while_tracking_is_open_and_goes_with_the_choice_made_there() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("follows");
		sandbox.git(&folder, &["branch", "--no-track", "topic"]);
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(&sandbox, &folder, &mut app);
		shown.open_menu("Branches topic");
		// below check out, publish and push to, and then past no tracking to the one remote branch
		shown.cx.simulate_keystrokes("down down down down right");
		shown.cx.run_until_parked();
		let line = shown.cx.debug_bounds("menu outline").expect("a line");
		assert_eq!(shown.cx.debug_bounds("Branches topic"), Some(line));
		shown.cx.simulate_keystrokes("down enter");
		shown.cx.run_until_parked();
		assert_eq!(shown.cx.debug_bounds("menu outline"), None);
		shown.settle();
		let followed = ["rev-parse", "--abbrev-ref", "topic@{upstream}"];
		assert_eq!(sandbox.text(&folder, &followed), "origin/main");
	}

	#[test]
	fn drop_test_branch_on_the_checked_out_one_asks_and_merges_only_after_a_yes() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("merge");
		let start = sandbox.snapshot(&folder);
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(&sandbox, &folder, &mut app);
		// a place that takes nothing opens nothing
		shown.carry("Branches other", "Workspace History", Modifiers::none());
		shown.drop("Workspace History", Modifiers::none());
		assert!(!shown.asks());
		shown.carry("Branches other", "Branches main", Modifiers::none());
		shown.drop("Branches main", Modifiers::none());
		assert!(shown.asks());
		// a drag is no click, so the history of the branch did not open on the way
		assert_eq!(shown.picked(), Vec::<String>::new());
		shown.cx.simulate_keystrokes("escape");
		shown.settle();
		assert!(!shown.asks());
		assert_eq!(sandbox.snapshot(&folder), start);
		shown.carry("Branches other", "Branches main", Modifiers::none());
		shown.drop("Branches main", Modifiers::none());
		shown.cx.simulate_keystrokes("enter");
		shown.settle();
		// with a commit of its own, which is how the box starts out
		assert_eq!(sandbox.text(&folder, &["log", "-1", "--format=%s"]), "Merge branch 'other'");
		shown.cx.simulate_keystrokes("cmd-z");
		shown.settle();
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn drop_test_branch_on_the_checked_out_one_never_ends_up_in_the_branch_that_a_switch_brings() {
		let sandbox = Sandbox::new();
		let (folder, began, goes_on) = sandbox.with_slow_switch("dropped");
		// without a check out, which would wait in the filter too
		let theirs = ["commit", "--quiet", "--allow-empty", "--message", "theirs"];
		sandbox.git(&folder, &theirs);
		sandbox.git(&folder, &["branch", "other"]);
		sandbox.git(&folder, &["reset", "--quiet", "--soft", "HEAD~1"]);
		let topic = || sandbox.text(&folder, &["rev-parse", "topic"]);
		let before = topic();
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(&sandbox, &folder, &mut app);
		shown.place("Branches topic");
		shown.settle();
		shown.main.update(shown.cx, |main, cx| {
			let session = main.ready().expect("open").session.clone();
			let switch = Action::Switch(OsString::from("topic"));
			session.update(cx, |session, cx| session.act(switch, cx));
		});
		shown.until("a switch", |_| began.exists().then_some(()));
		shown.carry("Branches other", "Branches main", Modifiers::none());
		shown.drop("Branches main", Modifiers::none());
		if shown.asks() {
			shown.cx.simulate_keystrokes("enter");
		}
		fs::write(goes_on, "").expect("written");
		shown.settle();
		assert_eq!(sandbox.text(&folder, &["branch", "--show-current"]), "topic");
		assert_eq!(topic(), before, "what i dropped on main went into topic");
	}

	#[test]
	fn with_menu_test_entry_that_can_be_picked_while_a_switch_runs_is_not_without_effect() {
		let sandbox = Sandbox::new();
		let (folder, began, goes_on) = sandbox.with_slow_switch("lit");
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(&sandbox, &folder, &mut app);
		shown.place("Branches main");
		shown.settle();
		let picks = |shown: &mut Shown| {
			// below pull is push, and publish where push is gray
			shown.open_menu("Branches main");
			shown.cx.simulate_keystrokes("down down enter");
			shown.cx.run_until_parked();
			let asks = shown.asks();
			shown.cx.simulate_keystrokes("escape");
			shown.cx.run_until_parked();
			asks
		};
		assert!(picks(&mut shown) && picks(&mut shown));
		shown.main.update(shown.cx, |main, cx| {
			let session = main.ready().expect("open").session.clone();
			let switch = Action::Switch(OsString::from("topic"));
			session.update(cx, |session, cx| session.act(switch, cx));
		});
		shown.until("a switch", |_| began.exists().then_some(()));
		let asks = picks(&mut shown);
		fs::write(goes_on, "").expect("written");
		shown.settle();
		assert!(asks, "push is offered and does nothing");
	}

	#[test]
	fn with_menu_test_merge_and_reset_rest_while_a_switch_waits_that_would_have_them_hit_its_branch() {
		for waits in [false, true] {
			let sandbox = Sandbox::new();
			let folder = sandbox.with_other_branch("rests");
			sandbox.commit(&folder, "mine", "1\n");
			let goes_on = sandbox.root().join("goes on");
			let mut app = TestAppContext::single();
			let mut shown = Shown::new(&sandbox, &folder, &mut app);
			shown.place("Branches other");
			shown.cx.simulate_keystrokes("cmd-2");
			shown.place("commit 1");
			if waits {
				fs::write(folder.join("mine"), "2\n").expect("written");
				sandbox.git(&folder, &["add", "mine"]);
				let hook = Sandbox::waits_for(&goes_on);
				Sandbox::with_hook(&folder, "pre-commit", &hook);
				shown.main.update(shown.cx, |main, cx| {
					let session = main.ready().expect("open").session.clone();
					session.update(cx, |session, cx| {
						let commit = Action::Commit(String::from("mine"), SignOff::No, Hooks::Run);
						session.act(commit, cx);
						session.act(Action::Switch(OsString::from("other")), cx);
					});
				});
			}
			// rename stands below merge and rebase, and revert below reset
			for (row, keys) in
				[("Branches other", "down down down down down enter"), ("commit 1", "down down down down enter")]
			{
				shown.open_menu(row);
				shown.cx.simulate_keystrokes(keys);
				shown.cx.run_until_parked();
				assert!(shown.asks(), "{row}");
				shown.cx.simulate_keystrokes("enter");
				shown.cx.run_until_parked();
				shown.cx.simulate_keystrokes("escape");
				shown.cx.run_until_parked();
				if !waits {
					shown.settle();
				}
			}
			let lines = shown.session(|session| {
				let lines = session.activity.iter().map(Activity::summary);
				lines.collect::<Vec<_>>()
			});
			let has = |word| lines.iter().any(|line| line.starts_with(word));
			assert_eq!((has("Merg"), has("Revert")), (!waits, waits), "{lines:?}");
			fs::write(goes_on, "").expect("written");
			shown.finish();
		}
	}

	#[test]
	fn drop_test_with_option_the_branch_is_rebased_and_a_main_branch_wants_a_second_yes() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("option");
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "topic"]);
		sandbox.commit(&folder, "mine", "1\n");
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(&sandbox, &folder, &mut app);
		let other = sandbox.text(&folder, &["rev-parse", "other"]);
		let below = || sandbox.text(&folder, &["rev-parse", "HEAD~1"]);
		assert_ne!(below(), other);
		shown.carry("Branches other", "Branches topic", OPTION);
		shown.drop("Branches topic", OPTION);
		shown.cx.simulate_keystrokes("enter");
		// a branch that was never pushed goes without another word
		shown.until("rebased", |_| (below() == other).then_some(()));
		shown.settle();
		assert!(!shown.asks());
		// and a main branch does not
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		sandbox.commit(&folder, "on main", "1\n");
		let start = sandbox.snapshot(&folder);
		shown.settle();
		shown.until("on main", |shown| {
			let is_main = |session: &Session| {
				let status = session.status.ready();
				status.is_some_and(|status| status.head.to_string() == "main")
			};
			shown.session(is_main).then_some(())
		});
		shown.carry("Branches other", "Branches main", OPTION);
		shown.drop("Branches main", OPTION);
		shown.cx.simulate_keystrokes("enter");
		shown.until("a warning", |shown| shown.asks().then_some(()));
		// return says yes to the first dialog alone
		shown.cx.simulate_keystrokes("enter");
		shown.settle();
		assert!(shown.asks());
		assert_eq!(sandbox.snapshot(&folder), start);
		shown.cx.simulate_keystrokes("escape");
		shown.settle();
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn drop_test_commit_from_the_history_onto_the_working_copy_is_picked_and_on_a_heading_named() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("commit");
		let start = sandbox.snapshot(&folder);
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(&sandbox, &folder, &mut app);
		shown.click("Branches other", Modifiers::none());
		let picked = sandbox.text(&folder, &["log", "-1", "--format=%s", "other"]);
		for (target, answer) in
			[("Workspace Working Tree", None), ("heading Tags", Some("v1")), ("heading Branches", Some("new"))]
		{
			shown.carry("commit 0", target, Modifiers::none());
			assert_eq!(sandbox.snapshot(&folder), start);
			shown.drop(target, Modifiers::none());
			assert!(shown.asks(), "{target}");
			let Some(name) = answer else {
				shown.cx.simulate_keystrokes("escape");
				shown.settle();
				continue;
			};
			shown.cx.simulate_input(name);
			shown.cx.simulate_keystrokes("enter");
			shown.settle();
			let made = ["log", "-1", "--format=%s", name];
			assert_eq!(sandbox.text(&folder, &made), picked, "{target}");
			shown.cx.simulate_keystrokes("cmd-z");
			shown.settle();
			assert_eq!(sandbox.snapshot(&folder), start, "{target}");
			shown.click("Branches other", Modifiers::none());
		}
	}

	#[test]
	fn step_test_scrolls_only_near_an_edge_and_not_beside_the_list() {
		let list = bounds(point(px(10.), px(100.)), size(px(200.), px(300.)));
		let step = |x: f32, y: f32| {
			let step = EdgeScroll::step(point(px(x), px(y)), list);
			step.map(|step| step > px(0.))
		};
		assert_eq!(step(50., 250.), None);
		// towards the start of the list, also from above it, where the pointer goes too far
		assert_eq!(step(50., 105.), Some(true));
		assert_eq!(step(50., 20.), Some(true));
		assert_eq!(step(50., 395.), Some(false));
		assert_eq!(step(50., 700.), Some(false));
		assert_eq!(step(500., 395.), None);
		assert_eq!(step(0., 105.), None);
	}

	#[test]
	fn scroll_at_edge_test_list_goes_on_while_the_pointer_rests_and_stops_with_the_drop() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("long", &[("file", b"1\n")]);
		let names = (0..60).map(|number| format!("refs/heads/b{number:02}"));
		sandbox.with_names(&folder, names);
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(&sandbox, &folder, &mut app);
		shown.show_all(&folder, "Branches");
		shown.place("Branches b00");
		let offset = |shown: &Shown| shown.main.read_with(shown.cx, |main, _| main.sidebar.scroll.offset().y);
		let list = shown.cx.debug_bounds("sidebar").expect("a list");
		assert_eq!(offset(&shown), px(0.));
		shown.carry("Branches b00", "Branches b05", Modifiers::none());
		let held = point(list.center().x, list.bottom() - px(4.));
		shown.cx.simulate_event(MouseMoveEvent {
			position: held,
			pressed_button: Some(MouseButton::Left),
			..MouseMoveEvent::default()
		});
		for _ in 0..10 {
			shown.cx.executor().advance_clock(EdgeScroll::PAUSE);
			shown.cx.run_until_parked();
		}
		let moved = offset(&shown);
		assert!(moved <= px(-60.), "{moved}");
		for _ in 0..1000 {
			shown.cx.executor().advance_clock(EdgeScroll::PAUSE);
			shown.cx.run_until_parked();
		}
		// as far as the last row and no further
		let lowest = shown.main.read_with(shown.cx, |main, _| main.sidebar.scroll.max_offset().y);
		assert_eq!(offset(&shown), -lowest);
		shown.cx.simulate_event(MouseUpEvent {
			position: held,
			button: MouseButton::Left,
			click_count: 1,
			..MouseUpEvent::default()
		});
		shown.main.update(shown.cx, |main, _| {
			main.sidebar.scroll.set_offset(point(px(0.), px(-100.)));
		});
		shown.cx.executor().advance_clock(EdgeScroll::PAUSE * 10);
		shown.cx.run_until_parked();
		assert_eq!(offset(&shown), px(-100.));
	}

	#[test]
	fn click_test_only_branches_of_mine_are_picked_together_and_something_always_is() {
		let row = |name: &str, kind: fn(OsString) -> BranchKind| BranchRow {
			name: String::from(name),
			reference: OsString::from(name),
			marks: Vec::<Mark>::new(),
			kind: kind(OsString::from(name)),
		};
		let listed = [
			row("a", BranchKind::Local),
			row("b", BranchKind::Local),
			row("c", BranchKind::Local),
			row("v1", BranchKind::Tag),
		];
		let mut picked = Picked::default();
		let mut click = |place: usize, modifiers: Modifiers| {
			let shows = BranchList::click(&mut picked, &listed, &listed[place], modifiers);
			let names = picked.keys.iter().map(|name| name.display().to_string());
			format!("{} of {}", shows.display(), names.collect::<String>())
		};
		assert_eq!(click(0, Modifiers::none()), "a of a");
		assert_eq!(click(2, Modifiers::shift()), "c of abc");
		// what the click let go of is not what shows
		assert_eq!(click(2, Modifiers::command()), "b of ab");
		assert_eq!(click(3, Modifiers::command()), "v1 of v1");
		assert_eq!(click(1, Modifiers::shift()), "b of b");
		assert_eq!(click(1, Modifiers::command()), "b of b");
	}

	#[test]
	fn delete_branches_test_backspace_deletes_what_is_picked_but_never_the_checked_out_one() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("several", &[("file", b"1\n")]);
		for branch in ["one", "three", "two"] {
			sandbox.git(&folder, &["branch", branch]);
		}
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(&sandbox, &folder, &mut app);
		let branches = || {
			let names = ["for-each-ref", "--format=%(refname:short)", "refs/heads"];
			sandbox.text(&folder, &names).replace('\n', " ")
		};
		shown.click("Branches main", Modifiers::none());
		// nothing is left to delete, so nothing is asked
		shown.cx.simulate_keystrokes("backspace");
		assert!(!shown.asks());
		shown.click("Branches three", Modifiers::shift());
		assert_eq!(shown.picked().len(), 3);
		shown.cx.simulate_keystrokes("backspace");
		assert!(shown.asks());
		assert_eq!(branches(), "main one three two");
		shown.cx.simulate_keystrokes("enter");
		shown.settle();
		assert_eq!(branches(), "main two");
		// each is a step of its own on the way back
		for back in ["main three two", "main one three two"] {
			shown.cx.simulate_keystrokes("cmd-z");
			shown.settle();
			assert_eq!(branches(), back);
		}
		shown.place("Branches one");
		// nothing is picked since, and the sidebar still has the keyboard
		shown.cx.simulate_keystrokes("down");
		assert_eq!(shown.picked(), ["refs/heads/main"]);
	}

	#[test]
	fn branch_deleted_test_undo_before_git_is_read_anew_brings_no_branch_back_picked() {
		// a git whose status waits for as long as a file is there, which holds up every read of the session and
		// neither a delete nor an undo, so that no read can come between the two however long they take
		let sandbox = Sandbox::with_program(&format!(
			"case \" $* \" in *' status '*) {} ;; esac\nexec git \"$@\"",
			Sandbox::waits_while("[ -e \"${0%/*}/held\" ]")
		));
		let held = sandbox.root().join("held");
		let folder = sandbox.committed("fast", &[("file", b"1\n")]);
		for branch in ["one", "three", "two"] {
			sandbox.git(&folder, &["branch", branch]);
		}
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(&sandbox, &folder, &mut app);
		let branches = || {
			let names = ["for-each-ref", "--format=%(refname:short)", "refs/heads"];
			sandbox.text(&folder, &names).replace('\n', " ")
		};
		// what the session was told last, which is what the sidebar lists
		let known = |shown: &Shown| {
			shown.session(|session| {
				let references = session.references.ready().expect("references");
				let names = references.branches.iter();
				let names = names.map(|branch| branch.name.to_string_lossy().into_owned());
				names.collect::<Vec<_>>().join(" ")
			})
		};
		shown.place("Branches one");
		shown.settle();
		fs::write(&held, "").expect("written");
		// the history of what is checked out stays in sight, and the branch beside it goes and comes back
		shown.click("Branches one", Modifiers::none());
		shown.click("Branches main", Modifiers::shift());
		assert_eq!(shown.picked(), ["refs/heads/main", "refs/heads/one"]);
		shown.cx.simulate_keystrokes("backspace");
		shown.cx.simulate_keystrokes("enter");
		shown.finish();
		assert_eq!(branches(), "main three two");
		shown.cx.simulate_keystrokes("cmd-z");
		shown.finish();
		assert_eq!(branches(), "main one three two");
		// nothing was read in between, so the session never heard of a branch that was gone
		assert_eq!(known(&shown), "main one three two");
		assert_eq!(shown.picked(), ["refs/heads/main"]);
		// the branch whose history is in sight goes too, and both come back
		shown.click("Branches three", Modifiers::shift());
		assert_eq!(shown.picked().len(), 3);
		shown.cx.simulate_keystrokes("backspace");
		shown.cx.simulate_keystrokes("enter");
		shown.finish();
		assert_eq!(branches(), "main two");
		for back in ["main three two", "main one three two"] {
			shown.cx.simulate_keystrokes("cmd-z");
			shown.finish();
			assert_eq!(branches(), back);
		}
		assert_eq!(known(&shown), "main one three two");
		// nothing is picked since, so the first row is where the keyboard starts
		shown.cx.simulate_keystrokes("down");
		assert_eq!(shown.picked(), ["refs/heads/main"]);
		// and what git says once it is read changes nothing about that
		fs::remove_file(&held).expect("removed");
		shown.settle();
		assert_eq!(known(&shown), "main one three two");
		assert_eq!(shown.picked(), ["refs/heads/main"]);
	}

	#[test]
	fn with_menu_test_offers_what_is_picked_when_it_opens_and_the_row_alone_where_that_is_not() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("menus", &[("file", b"1\n")]);
		for branch in ["one", "three", "two"] {
			sandbox.git(&folder, &["branch", branch]);
		}
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(&sandbox, &folder, &mut app);
		let menu = |shown: &mut Shown, row: &'static str| {
			let position = shown.place(row);
			shown.cx.simulate_event(MouseDownEvent {
				position,
				button: MouseButton::Right,
				click_count: 1,
				..MouseDownEvent::default()
			});
			shown.cx.simulate_event(MouseUpEvent {
				position,
				button: MouseButton::Right,
				click_count: 1,
				..MouseUpEvent::default()
			});
			shown.cx.run_until_parked();
			shown.cx.simulate_keystrokes("down enter");
			shown.settle();
		};
		shown.click("Branches one", Modifiers::none());
		shown.click("Branches three", Modifiers::shift());
		// check out is the first entry for the one that is not picked
		menu(&mut shown, "Branches two");
		assert!(!shown.asks());
		let head = ["symbolic-ref", "--short", "HEAD"];
		assert_eq!(sandbox.text(&folder, &head), "two");
		// and to delete both is the only one for the ones that are
		menu(&mut shown, "Branches one");
		assert!(shown.asks());
		shown.cx.simulate_keystrokes("enter");
		shown.settle();
		let names = ["for-each-ref", "--format=%(refname:short)", "refs/heads"];
		assert_eq!(sandbox.text(&folder, &names), "main\ntwo");
	}

	#[test]
	fn rename_branch_test_arrows_walk_the_rows_and_return_renames_only_a_branch_of_mine() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("rename");
		sandbox.git(&folder, &["tag", "v1"]);
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(&sandbox, &folder, &mut app);
		shown.click("Branches main", Modifiers::none());
		shown.cx.simulate_keystrokes("down");
		assert_eq!(shown.picked(), ["refs/heads/other"]);
		shown.cx.simulate_keystrokes("down");
		assert_eq!(shown.picked(), ["refs/tags/v1"]);
		// the last row stays picked, and a tag has no other name to get
		shown.cx.simulate_keystrokes("down enter");
		assert_eq!(shown.picked(), ["refs/tags/v1"]);
		assert!(!shown.asks());
		shown.cx.simulate_keystrokes("up enter");
		assert!(shown.asks());
		// the name is picked, so that the first letter takes its place
		shown.cx.simulate_input("new");
		shown.cx.simulate_keystrokes("enter");
		shown.settle();
		let names = ["for-each-ref", "--format=%(refname:short)", "refs/heads"];
		assert_eq!(sandbox.text(&folder, &names), "main\nnew");
		shown.place("Branches new");
		// it stays picked under its new name, and its history and the keyboard stay with it
		let in_sight = |shown: &Shown| {
			shown.main.read_with(shown.cx, |main, cx| {
				let open = main.ready().expect("open");
				main.picked(open, cx).map(OsString::from)
			})
		};
		assert_eq!(shown.picked(), ["refs/heads/new"]);
		assert_eq!(in_sight(&shown), Some(OsString::from("refs/heads/new")));
		shown.cx.simulate_keystrokes("up");
		assert_eq!(shown.picked(), ["refs/heads/main"]);
		shown.cx.simulate_keystrokes("down");
		assert_eq!(shown.picked(), ["refs/heads/new"]);
	}

	#[test]
	fn quick_rebase_test_conflict_opens_the_panel_and_no_sheet_and_abort_asks_for_what_it_gives_up() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_a_clash("clash");
		let start = sandbox.snapshot(&folder);
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(&sandbox, &folder, &mut app);
		shown.place("Branches other");
		let can_merge = |shown: &mut Shown| shown.cx.update(|window, cx| window.is_action_available(&Merge, cx));
		assert!(can_merge(&mut shown));
		assert!(shown.cx.debug_bounds("waits").is_none());
		// the conflict is said in the working copy, wherever i was
		shown.click("Workspace History", Modifiers::none());
		// nothing is followed, so the dialog opens
		shown.cx.dispatch_action(QuickRebase);
		shown.cx.run_until_parked();
		assert!(shown.asks());
		shown.cx.simulate_keystrokes("escape");
		shown.carry("Branches other", "Branches topic", OPTION);
		shown.drop("Branches topic", OPTION);
		shown.cx.simulate_keystrokes("enter");
		for part in ["conflict panel", "unresolved", "waits", "command solve", "command go on"] {
			shown.place(part);
		}
		assert!(!shown.asks());
		assert!(shown.session(|session| session.report.is_none()));
		assert!(!can_merge(&mut shown));
		shown.cx.dispatch_action(QuickMerge);
		shown.cx.run_until_parked();
		assert!(!shown.asks());
		// a solution that i worked on is not thrown away without a word
		fs::write(folder.join("file"), "solved\n").expect("written");
		let stopped = sandbox.snapshot(&folder);
		let abort = |shown: &mut Shown, button: &'static str| {
			shown.click(button, Modifiers::none());
			shown.until("asked", |shown| shown.asks().then_some(()));
		};
		abort(&mut shown, "abort");
		shown.cx.simulate_keystrokes("enter escape");
		shown.settle();
		assert_eq!(sandbox.snapshot(&folder), stopped);
		abort(&mut shown, "abort-below");
		// behind the dialog itself and cancel, and a button is pressed once the key comes up again
		shown.cx.simulate_keystrokes("tab tab tab space");
		shown.cx.simulate_event(KeyUpEvent { keystroke: Keystroke::parse("space").expect("a key") });
		shown.until("back", |shown| {
			shown.settle();
			(sandbox.snapshot(&folder) == start).then_some(())
		});
		shown.until("over", |shown| (!shown.session(Session::rebase_waits)).then_some(()));
		assert!(can_merge(&mut shown));
		assert!(shown.cx.debug_bounds("conflict panel").is_none());
	}

	#[test]
	fn show_refusal_test_line_under_activity_goes_with_the_sheet_whichever_way_that_is_closed() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_a_clash("closed");
		Sandbox::with_hook(&folder, "pre-rebase", "echo no; exit 1");
		let start = sandbox.snapshot(&folder);
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(&sandbox, &folder, &mut app);
		shown.place("Branches other");
		let act = |shown: &mut Shown, action: Action| {
			shown.main.update(shown.cx, |main, cx| {
				let session = main.ready().expect("open").session.clone();
				session.update(cx, |session, cx| session.act(action, cx));
			});
		};
		let has_failed = |session: &Session| session.activity.iter().any(Activity::failed);
		for way in ["enter", "escape", "close"] {
			let onto = OsString::from("refs/heads/other");
			act(&mut shown, Action::Rebase(onto, Risk::NeverPushed));
			shown.until("a sheet", |shown| shown.asks().then_some(()));
			assert!(shown.session(has_failed), "{way}");
			match way {
				"enter" | "escape" => shown.cx.simulate_keystrokes(way),
				button => shown.click(button, Modifiers::none()),
			}
			assert!(!shown.asks(), "{way}");
			assert!(!shown.session(has_failed), "{way}");
			shown.settle();
			assert_eq!(sandbox.snapshot(&folder), start, "{way}");
		}
	}

	/// asks for a rebase behind a commit that hangs in its hook until this file is there
	fn rebases_behind(shown: &mut Shown, onto: &str, goes_on: &Path) {
		let onto = OsString::from(onto);
		shown.main.update_in(shown.cx, |main, window, cx| {
			let session = main.ready().expect("open").session.downgrade();
			Session::rebase(&session, onto, window, cx);
		});
		// nothing has to be asked by what is true at this moment
		shown.until("waiting", |shown| {
			let waits = |activity: &Activity| activity.summary().starts_with("Rebasing");
			shown.session(|session| session.activity.iter().any(waits)).then_some(())
		});
		assert!(!shown.asks());
		fs::write(goes_on, "").expect("written");
		shown.until("refused", |shown| {
			shown.session(|session| matches!(session.report, Some(Err(Failure::RebasesAnother)))).then_some(())
		});
	}

	#[test]
	fn rebase_test_main_branch_that_is_checked_out_by_then_is_not_rebased_without_its_warning() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("switched");
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "topic"]);
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		sandbox.commit(&folder, "on main", "1\n");
		let main = sandbox.text(&folder, &["rev-parse", "main"]);
		sandbox.git(&folder, &["checkout", "--quiet", "topic"]);
		fs::write(folder.join("mine"), "1\n").expect("written");
		sandbox.git(&folder, &["add", "mine"]);
		let goes_on = sandbox.root().join("goes on");
		let waits = Sandbox::waits_for(&goes_on);
		Sandbox::with_hook(&folder, "pre-commit", &waits);
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(&sandbox, &folder, &mut app);
		shown.place("Branches other");
		shown.main.update(shown.cx, |main, cx| {
			let session = main.ready().expect("open").session.clone();
			session.update(cx, |session, cx| {
				session.act(Action::Commit(String::from("mine"), SignOff::No, Hooks::Run), cx);
				session.act(Action::Switch(OsString::from("main")), cx);
			});
		});
		rebases_behind(&mut shown, "refs/heads/other", &goes_on);
		let head = ["symbolic-ref", "--short", "HEAD"];
		assert_eq!(sandbox.text(&folder, &head), "main");
		assert_eq!(sandbox.text(&folder, &["rev-parse", "main"]), main);
	}

	#[test]
	fn rebase_test_commits_that_are_pushed_by_then_are_not_rebased_without_their_warning() {
		let sandbox = Sandbox::new();
		let (folder, elsewhere) = sandbox.with_remote("published");
		sandbox.pushed_from(&elsewhere, "file", "theirs\n");
		sandbox.git(&folder, &["fetch", "--quiet"]);
		sandbox.git(&folder, &["checkout", "--quiet", "--no-track", "-b", "topic"]);
		sandbox.commit(&folder, "mine", "1\n");
		let mine = sandbox.text(&folder, &["rev-parse", "topic"]);
		let goes_on = sandbox.root().join("goes on");
		let waits = Sandbox::waits_for(&goes_on);
		Sandbox::with_hook(&folder, "pre-push", &waits);
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(&sandbox, &folder, &mut app);
		shown.place("Branches topic");
		shown.main.update(shown.cx, |main, cx| {
			let session = main.ready().expect("open").session.clone();
			let branch = OsString::from("refs/heads/topic");
			let push = PushTo {
				branch: branch.clone(),
				place: Place { remote: OsString::from("origin"), branch },
				fetched_as: None,
				follows: true,
				..PushTo::main()
			};
			session.update(cx, |session, cx| session.act(Action::Push(push), cx));
		});
		rebases_behind(&mut shown, "refs/remotes/origin/main", &goes_on);
		assert_eq!(sandbox.text(&folder, &["rev-parse", "topic"]), mine);
		let remote = sandbox.root().join("published.git");
		assert_eq!(sandbox.text(&remote, &["rev-parse", "topic"]), mine);
	}

	#[test]
	fn create_tag_test_starts_with_the_commit_that_is_selected_in_the_history() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("tag");
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(&sandbox, &folder, &mut app);
		shown.click("Branches other", Modifiers::none());
		shown.click("commit 1", Modifiers::none());
		shown.cx.dispatch_action(CreateNewTag);
		shown.cx.run_until_parked();
		shown.cx.simulate_input("v1");
		shown.cx.simulate_keystrokes("enter");
		shown.settle();
		assert_eq!(sandbox.text(&folder, &["rev-parse", "v1"]), sandbox.text(&folder, &["rev-parse", "other~1"]));
	}

	#[test]
	fn open_in_terminal_test_folder_that_looks_like_an_option_is_only_a_folder_and_is_logged() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("-n; x", &[("file", b"1\n")]);
		let open = sandbox.root().join("open");
		fs::write(&open, "#!/bin/sh\necho \"$@\" > .git/asked\n").expect("written");
		Sandbox::make_executable(&open);
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(&sandbox, &folder, &mut app);
		shown.place("Branches main");
		shown.cx.dispatch_action(OpenInTerminal);
		let asked = folder.join(".git/asked");
		let words = shown.until("asked", |_| {
			let words = fs::read_to_string(&asked).ok()?;
			(!words.is_empty()).then_some(words)
		});
		assert_eq!(words, "-a Terminal .\n");
		// and one that could not be opened is said
		fs::remove_file(&open).expect("removed");
		shown.cx.dispatch_action(OpenInTerminal);
		shown.until("said", |shown| {
			shown.main.update(shown.cx, |main, cx| {
				let repositories = main.repositories.as_ref().expect("a list");
				repositories.update(cx, |view, cx| view.cards(cx).map(drop))
			})
		});
	}

	#[test]
	fn ask_to_abort_test_conflict_that_i_solved_and_committed_is_not_given_up_without_a_word() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_a_clash("solved");
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(&sandbox, &folder, &mut app);
		shown.place("Branches other");
		shown.main.update(shown.cx, |main, cx| {
			let session = main.ready().expect("open").session.clone();
			let onto = OsString::from("refs/heads/other");
			session.update(cx, |session, cx| session.act(Action::Rebase(onto, Risk::NeverPushed), cx));
		});
		shown.place("waits");
		// solved, staged and committed, which leaves only git rebase --continue to be done
		sandbox.commit(&folder, "file", "solved with care\n");
		let solved = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		shown.settle();
		shown.click("abort", Modifiers::none());
		let asked = shown.until("asked or done", |shown| {
			let is_over = !folder.join(".git/rebase-merge").exists();
			(shown.asks() || is_over).then(|| shown.asks())
		});
		if !asked {
			shown.settle();
			// without a question an undo would have to bring it back
			shown.cx.simulate_keystrokes("cmd-z");
			shown.settle();
			assert_eq!(
				sandbox.text(&folder, &["rev-parse", "HEAD"]),
				solved,
				"the solved commit is gone, nothing was asked and no undo brings it back"
			);
		}
	}

	#[test]
	fn ask_to_abort_test_program_that_appeared_since_never_runs_before_i_am_asked_about_it() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_a_clash("planted");
		sandbox.stops(&folder, &["merge", "other"]);
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(&sandbox, &folder, &mut app);
		shown.place("abort");
		let ran = sandbox.plants_a_program(&folder);
		shown.click("abort", Modifiers::none());
		shown.until("asked about it", |shown| shown.session(|session| session.asks_for().is_some().then_some(())));
		assert!(!ran.exists(), "the program ran before anybody was asked");
	}

	#[test]
	fn knows_head_test_what_starts_with_the_followed_branch_rests_until_a_switch_was_read_anew() {
		let sandbox = Sandbox::new();
		let (folder, began, goes_on) = sandbox.with_slow_switch("rests");
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(&sandbox, &folder, &mut app);
		shown.place("Branches topic");
		shown.settle();
		let on = |shown: &mut Shown| {
			shown.cx.update(|window, cx| {
				let resting: [&dyn gpui::Action; 5] = [&Push, &Merge, &QuickMerge, &Rebase, &QuickRebase];
				resting.map(|action| window.is_action_available(action, cx))
			})
		};
		let quick_push = |shown: &mut Shown| {
			let shown = &mut shown.cx;
			shown.update(|window, cx| window.is_action_available(&QuickPush, cx))
		};
		assert_eq!((on(&mut shown), quick_push(&mut shown)), ([true; 5], true));
		shown.main.update(shown.cx, |main, cx| {
			let session = main.ready().expect("open").session.clone();
			let switch = Action::Switch(OsString::from("topic"));
			session.update(cx, |session, cx| session.act(switch, cx));
		});
		shown.until("a switch", |_| began.exists().then_some(()));
		assert_eq!((on(&mut shown), quick_push(&mut shown)), ([false; 5], true));
		fs::write(goes_on, "").expect("written");
		// the switch is over before git was read, and what was read last is still about the branch before
		let head = shown.until("available", |shown| {
			let head = shown.session(|session| Some(session.references.ready()?.head()?.name.clone()));
			on(shown).contains(&true).then_some(head)
		});
		assert_eq!(head, Some(OsString::from("topic")));
		assert_eq!(on(&mut shown), [true; 5]);
	}

	#[test]
	fn merge_test_dialog_starts_with_what_the_branch_follows_also_where_that_is_one_of_mine() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("follows");
		sandbox.git(&folder, &["branch", "--set-upstream-to=other"]);
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(&sandbox, &folder, &mut app);
		shown.place("Branches other");
		shown.cx.dispatch_action(Merge);
		shown.cx.run_until_parked();
		assert!(shown.asks());
		shown.cx.simulate_keystrokes("enter");
		shown.settle();
		assert_eq!(sandbox.text(&folder, &["log", "-1", "--format=%s"]), "Merge branch 'other'");
	}

	#[test]
	fn quick_merge_test_branch_of_mine_that_is_followed_is_joined_at_once_as_a_remote_one_is() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("at once");
		sandbox.git(&folder, &["branch", "--set-upstream-to=other"]);
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(&sandbox, &folder, &mut app);
		shown.place("Branches other");
		shown.cx.dispatch_action(QuickMerge);
		shown.settle();
		assert!(!shown.asks());
		let newest = ["log", "-1", "--format=%s"];
		assert_eq!(sandbox.text(&folder, &newest), "Merge branch 'other'");
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "topic", "HEAD~1"]);
		sandbox.commit(&folder, "mine", "1\n");
		sandbox.git(&folder, &["branch", "--set-upstream-to=other"]);
		shown.settle();
		shown.place("Branches topic");
		shown.cx.dispatch_action(QuickRebase);
		let other = sandbox.text(&folder, &["rev-parse", "other"]);
		shown.until("rebased", |_| (sandbox.text(&folder, &["rev-parse", "HEAD~1"]) == other).then_some(()));
		assert!(!shown.asks());
	}

	#[test]
	fn pick_neighbor_test_row_that_the_keyboard_goes_to_comes_into_sight_from_however_far_away() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("far", &[("file", b"1\n")]);
		let names = (0..200).map(|number| format!("refs/heads/b{number:03}"));
		sandbox.with_names(&folder, names);
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(&sandbox, &folder, &mut app);
		shown.show_all(&folder, "Branches");
		shown.click("Branches b000", Modifiers::none());
		shown.main.update(shown.cx, |main, cx| {
			main.sidebar.scroll.set_offset(point(px(0.), px(-3000.)));
			cx.notify();
		});
		shown.cx.run_until_parked();
		assert!(shown.cx.debug_bounds("Branches b001").is_none());
		let list = shown.cx.debug_bounds("sidebar").expect("a list");
		let in_sight = |shown: &mut Shown, row: &'static str| {
			let row = shown.cx.debug_bounds(row).expect("a row");
			row.top() >= list.top() && row.bottom() <= list.bottom()
		};
		shown.cx.simulate_keystrokes("down");
		assert_eq!(shown.picked(), ["refs/heads/b001"]);
		assert!(in_sight(&mut shown, "Branches b001"));
		for _ in 0..40 {
			shown.cx.simulate_keystrokes("down");
		}
		assert_eq!(shown.picked(), ["refs/heads/b041"]);
		assert!(in_sight(&mut shown, "Branches b041"));
	}

	#[test]
	fn pick_test_each_repository_keeps_what_is_picked_there_also_through_a_rename_behind_its_back() {
		let sandbox = Sandbox::new();
		let [left, other] = ["left", "other"].map(|name| {
			let folder = sandbox.committed(name, &[("file", b"1\n")]);
			sandbox.git(&folder, &["branch", "side"]);
			folder
		});
		let names = (0..200).map(|number| format!("refs/tags/t{number:03}"));
		sandbox.with_names(&left, names);
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(&sandbox, &left, &mut app);
		shown.show_all(&left, "Tags");
		shown.click("Branches main", Modifiers::none());
		shown.click("Branches side", Modifiers::shift());
		assert_eq!(shown.picked(), ["refs/heads/main", "refs/heads/side"]);
		let session = shown.main.read_with(shown.cx, |main, _| {
			let open = main.ready().expect("open");
			open.session.clone()
		});
		// far down in the long list, which the short one after it must not start out with
		shown.main.update(shown.cx, |main, _| {
			main.sidebar.scroll.set_offset(point(px(0.), px(-3000.)));
		});
		shown.open(&other);
		shown.cx.simulate_keystrokes("cmd-0");
		shown.cx.run_until_parked();
		assert_eq!(shown.picked(), ["refs/heads/main"]);
		assert!(shown.cx.debug_bounds("Branches main").is_some());
		// a rename that ends in the repository that was left is none of the branch here
		session.update(shown.cx, |_, cx| cx.emit(Renamed { from: OsString::from("main"), to: OsString::from("trunk") }));
		assert_eq!(shown.picked(), ["refs/heads/main"]);
		shown.open(&left);
		assert_eq!(shown.picked(), ["refs/heads/trunk"]);
	}

	#[test]
	fn sidebar_test_remote_that_has_no_branch_yet_is_there_to_publish_to() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("first push", &[("file", b"1\n")]);
		let remote = sandbox.root().join("new.git");
		fs::create_dir(&remote).expect("a folder");
		sandbox.git(&remote, &["init", "--quiet", "--bare"]);
		sandbox.git(&folder, &["remote", "add", "origin", "../new.git"]);
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(&sandbox, &folder, &mut app);
		shown.place("Branches main");
		assert!(
			shown.cx.debug_bounds("Remotes origin").is_some(),
			"a branch can be dragged nowhere, and there is no menu of the remote"
		);
		shown.carry("Branches main", "Remotes origin", Modifiers::none());
		shown.drop("Remotes origin", Modifiers::none());
		shown.cx.simulate_keystrokes("enter");
		shown.settle();
		assert_eq!(sandbox.text(&remote, &["for-each-ref", "--format=%(refname)"]), "refs/heads/main");
	}

	#[test]
	fn sidebar_test_only_rows_in_sight_are_drawn_of_thousands_of_branches() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("many", &[("file", b"1\n")]);
		let names = (0..5000).map(|number| format!("refs/heads/b{number:04}"));
		sandbox.with_names(&folder, names);
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(&sandbox, &folder, &mut app);
		shown.show_all(&folder, "Branches");
		shown.place("Branches b0010");
		assert!(shown.cx.debug_bounds("Branches b4999").is_none(), "a row far below the list was drawn");
	}

	#[test]
	fn come_back_test_rebase_that_i_ended_outside_meanwhile_opens_no_sheet() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_a_clash("left");
		let other = sandbox.committed("other", &[("file", b"1\n")]);
		let goes_on = sandbox.root().join("goes on");
		let waits = Sandbox::waits_for(&goes_on);
		Sandbox::with_hook(&folder, "pre-rebase", &waits);
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(&sandbox, &folder, &mut app);
		shown.place("Branches other");
		let session = shown.main.update(shown.cx, |main, cx| {
			let session = main.ready().expect("open").session.clone();
			let rebase = Action::Rebase(OsString::from("refs/heads/other"), Risk::Main);
			session.update(cx, |session, cx| session.act(rebase, cx));
			session
		});
		shown.open(&other);
		fs::write(&goes_on, "").expect("written");
		let has_failed = |session: &Session| session.activity.iter().any(Activity::failed);
		shown.until("stopped", |shown| session.read_with(shown.cx, |session, _| has_failed(session)).then_some(()));
		sandbox.git(&folder, &["rebase", "--abort"]);
		shown.open(&folder);
		shown.settle();
		assert!(!shown.asks());
		assert!(!shown.session(Session::rebase_waits));
		assert!(shown.cx.debug_bounds("waits").is_none());
	}

	#[test]
	fn show_refusal_test_rebase_that_a_locked_key_stopped_shows_the_command_that_helps() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("locked", &[("file", b"1\n")]);
		sandbox.git(&folder, &["switch", "--quiet", "--create", "side"]);
		sandbox.commit(&folder, "side", "side\n");
		sandbox.git(&folder, &["switch", "--quiet", "main"]);
		sandbox.commit(&folder, "mine", "mine\n");
		sandbox.locked_key("key");
		sandbox.set(&folder, "gpg.format", "ssh");
		sandbox.set(&folder, "commit.gpgSign", "true");
		sandbox.set(&folder, "user.signingKey", sandbox.root().join("key.pub"));
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(&sandbox, &folder, &mut app);
		shown.place("Branches side");
		shown.main.update(shown.cx, |main, cx| {
			let session = main.ready().expect("open").session.clone();
			let rebase = Action::Rebase(OsString::from("refs/heads/side"), Risk::Main);
			session.update(cx, |session, cx| session.act(rebase, cx));
		});
		shown.until("a sheet", |shown| shown.asks().then_some(()));
		shown.place("command helps");
		shown.click("close", Modifiers::none());
		// the working copy behind it says what waits, without a file in conflict
		shown.place("conflict panel");
		assert!(shown.cx.debug_bounds("unresolved").is_none());
	}

	#[test]
	fn commit_test_solved_merge_has_its_message_in_the_commit_area_and_ends_with_a_commit() {
		// also where it is solved to what is here already, which leaves nothing staged
		for solution in ["both\n", "ours\n"] {
			let sandbox = Sandbox::new();
			let folder = sandbox.with_two_sides("solved");
			let mut app = TestAppContext::single();
			let mut shown = Shown::new(&sandbox, &folder, &mut app);
			shown.place("Branches topic");
			let act = |shown: &mut Shown, action: Action| {
				shown.main.update(shown.cx, |main, cx| {
					let session = main.ready().expect("open").session.clone();
					session.update(cx, |session, cx| session.act(action, cx));
				});
			};
			let topic = OsString::from("refs/heads/topic");
			act(&mut shown, Action::Merge(topic, MergeCommit::WhenNeeded));
			shown.place("unresolved");
			let typed = |shown: &Shown| {
				shown.main.read_with(shown.cx, |main, cx| {
					let working_copy = main.ready().expect("open").working_copy.read(cx);
					working_copy.commit_area().expect("an area").read(cx).typed(cx)
				})
			};
			fs::write(folder.join("file"), solution).expect("written");
			act(&mut shown, Action::Stage(vec![PathBuf::from("file")]));
			shown.settle();
			shown.until("back", |shown| shown.cx.debug_bounds("unresolved").is_none().then_some(()));
			assert_eq!(typed(&shown).0, "Merge branch 'topic'", "{solution}");
			shown.place("waits");
			shown.cx.dispatch_action(Commit);
			shown.until("committed", |shown| (!shown.session(|session| session.waits().is_some())).then_some(()));
			assert_eq!(sandbox.text(&folder, &["log", "-1", "--format=%B%P"]).lines().count(), 2, "{solution}");
			assert_eq!(
				sandbox.text(&folder, &["rev-parse", "HEAD^2"]),
				sandbox.text(&folder, &["rev-parse", "topic"]),
				"{solution}"
			);
			assert_eq!(typed(&shown), Default::default(), "{solution}");
		}
	}

	#[test]
	fn prepare_test_what_i_typed_is_never_replaced_and_words_of_an_aborted_merge_go() {
		for typed in ["", "my own words"] {
			let sandbox = Sandbox::new();
			let folder = sandbox.with_two_sides("typed");
			let mut app = TestAppContext::single();
			let mut shown = Shown::new(&sandbox, &folder, &mut app);
			shown.place("Branches topic");
			shown.main.update_in(shown.cx, |main, window, cx| {
				let open = main.ready().expect("open");
				let area = open.working_copy.read(cx).commit_area().expect("an area").clone();
				let typed = (String::from(typed), String::new());
				area.update(cx, |area, cx| area.fill(&typed, window, cx));
			});
			let holds = |shown: &Shown| {
				shown.main.read_with(shown.cx, |main, cx| {
					let working_copy = main.ready().expect("open").working_copy.read(cx);
					working_copy.commit_area().expect("an area").read(cx).typed(cx).0
				})
			};
			sandbox.stops(&folder, &["merge", "topic"]);
			shown.settle();
			shown.place("waits");
			let wanted = match typed {
				"" => "Merge branch 'topic'",
				typed => typed,
			};
			assert_eq!(holds(&shown), wanted);
			sandbox.git(&folder, &["merge", "--abort"]);
			shown.settle();
			shown.until("over", |shown| shown.cx.debug_bounds("waits").is_none().then_some(()));
			assert_eq!(holds(&shown), typed);
		}
	}

	#[test]
	fn prepare_test_solved_rebase_leaves_the_fields_empty_because_continue_takes_no_words_from_them() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_a_clash("no words");
		// words of an earlier merge must not stay either
		sandbox.stops(&folder, &["merge", "other"]);
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(&sandbox, &folder, &mut app);
		let typed = |shown: &Shown| {
			shown.main.read_with(shown.cx, |main, cx| {
				let working_copy = main.ready().expect("open").working_copy.read(cx);
				working_copy.commit_area().expect("an area").read(cx).typed(cx)
			})
		};
		shown.place("waits");
		assert_eq!(typed(&shown).0, "Merge branch 'other' into topic");
		sandbox.git(&folder, &["merge", "--abort"]);
		sandbox.stops(&folder, &["rebase", "other"]);
		for solved in [false, true] {
			if solved {
				sandbox.git(&folder, &["add", "file"]);
			}
			shown.settle();
			shown.until("the rebase", |shown| {
				let found = |session: &Session| {
					let waits = session.waits()?;
					Some(session.rebase_waits() && waits.can_go_on() == solved)
				};
				shown.session(found).filter(|found| *found)
			});
			assert_eq!(typed(&shown), Default::default(), "{solved}");
		}
	}

	#[test]
	fn render_test_command_with_more_files_than_its_line_has_room_for_is_copied_with_all_of_them() {
		let sandbox = Sandbox::new();
		let names = (0..130).map(|number| format!("file-{number:03}"));
		let names = names.collect::<Vec<_>>();
		let folder = sandbox.committed("many", &[("beside", b"1\n")]);
		let write = |content: &str| {
			for name in &names {
				fs::write(folder.join(name), content).expect("written");
			}
			sandbox.git(&folder, &["add", "--all"]);
			sandbox.git(&folder, &["commit", "--quiet", "--message=all"]);
		};
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "topic"]);
		write("theirs\n");
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		write("ours\n");
		sandbox.stops(&folder, &["merge", "topic"]);
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(&sandbox, &folder, &mut app);
		let copied = |shown: &mut Shown, button: &'static str| {
			shown.click(button, Modifiers::none());
			let copied = shown.cx.read_from_clipboard();
			copied.and_then(|copied| copied.text()).expect("a command")
		};
		assert_eq!(copied(&mut shown, "copy solve"), format!("git add --sparse -- {}", names.join(" ")));
		assert_eq!(copied(&mut shown, "copy abort"), "git merge --abort");
	}

	#[test]
	fn heading_test_key_leads_back_to_the_panel_from_the_changes_of_another_file() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_two_sides("keys");
		sandbox.stops(&folder, &["merge", "topic"]);
		sandbox.git(&folder, &["add", "file"]);
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(&sandbox, &folder, &mut app);
		shown.place("conflict panel");
		shown.cx.simulate_keystrokes("down");
		assert!(shown.cx.debug_bounds("conflict panel").is_none());
		// back from the subject over the button that aborts
		shown.cx.simulate_keystrokes("cmd-shift-c shift-tab shift-tab space");
		shown.cx.simulate_event(KeyUpEvent { keystroke: Keystroke::parse("space").expect("a key") });
		shown.place("conflict panel");
		assert!(!shown.asks());
	}

	#[test]
	fn banner_test_stash_in_conflict_keeps_the_commit_area() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_two_sides("stash");
		fs::write(folder.join("file"), "put aside\n").expect("written");
		sandbox.git(&folder, &["stash", "push", "--quiet"]);
		sandbox.commit(&folder, "file", "since\n");
		sandbox.stops(&folder, &["stash", "apply"]);
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(&sandbox, &folder, &mut app);
		shown.place("conflict panel");
		assert!(shown.cx.debug_bounds("unresolved").is_none());
	}

	#[test]
	fn go_on_test_button_waits_for_the_solution_and_finishes_a_rebase_with_an_undo() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_a_clash("continue");
		let start = sandbox.snapshot(&folder);
		sandbox.stops(&folder, &["rebase", "other"]);
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(&sandbox, &folder, &mut app);
		let stopped = sandbox.snapshot(&folder);
		// it does nothing before the file is solved
		shown.click("continue", Modifiers::none());
		shown.settle();
		assert_eq!(sandbox.snapshot(&folder), stopped);
		fs::write(folder.join("file"), "both\n").expect("written");
		sandbox.git(&folder, &["add", "file"]);
		shown.settle();
		shown.until("solved", |shown| {
			let can_go_on = |waits: &InProgress| waits.can_go_on();
			shown.session(|session| session.waits().is_some_and(can_go_on)).then_some(())
		});
		shown.click("continue", Modifiers::none());
		shown.until("done", |shown| (!shown.session(Session::rebase_waits)).then_some(()));
		assert!(!shown.asks());
		assert_eq!(sandbox.text(&folder, &["rev-parse", "topic~1"]), sandbox.text(&folder, &["rev-parse", "other"]));
		shown.cx.simulate_keystrokes("cmd-z");
		shown.settle();
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn ask_to_abort_test_second_click_asks_no_second_time() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_a_clash("twice");
		sandbox.stops(&folder, &["merge", "other"]);
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(&sandbox, &folder, &mut app);
		let place = shown.place("abort");
		shown.cx.simulate_click(place, Modifiers::none());
		shown.cx.simulate_click(place, Modifiers::none());
		shown.until("asked", |shown| shown.asks().then_some(()));
		// as long as git takes for the answer to the second click
		for _ in 0..200 {
			shown.cx.run_until_parked();
			thread::sleep(Duration::from_millis(5));
		}
		shown.cx.simulate_keystrokes("escape");
		shown.cx.run_until_parked();
		assert!(!shown.asks(), "a second question stands below the first");
	}

	#[test]
	fn look_test_question_that_is_asked_for_again_before_it_shows_comes_once() {
		type Asks = fn(&WeakEntity<Session>, &mut Window, &mut App);
		// each of them asks git first
		let cases: [(&str, Asks); 6] = [
			("abort", Session::ask_to_abort),
			("rebase", |session, window, cx| Session::rebase(session, OsString::from("other"), window, cx)),
			("reset", |session, window, cx| Session::reset(session, OsString::from("HEAD~1"), true, window, cx)),
			("remote", |session, window, cx| {
				let (task, name) = (RemoteTask::Delete, OsString::from("origin"));
				Session::ask_about_remote(session, task, name, window, cx)
			}),
			("worktree", |session, window, cx| WorktreeSheet::ask(session, OsString::from("refs/heads/other"), window, cx)),
			("stash", |session, window, cx| Stashes::ask_to_apply(session, None, window, cx)),
		];
		let mut twice = Vec::new();
		for (name, ask) in cases {
			let sandbox = Sandbox::new();
			let folder = sandbox.with_a_clash("twice");
			// a rebase and a reset only ask about commits that others may have
			sandbox.git(&folder, &["init", "--quiet", "--bare", "../remote.git"]);
			sandbox.git(&folder, &["remote", "add", "origin", "../remote.git"]);
			sandbox.git(&folder, &["push", "--quiet", "origin", "topic"]);
			match name {
				"abort" => sandbox.stops(&folder, &["merge", "other"]),
				"stash" => {
					fs::write(folder.join("file"), "put aside\n").expect("written");
					sandbox.git(&folder, &["stash", "push", "--quiet"]);
				}
				_ => {}
			}
			let mut app = TestAppContext::single();
			let mut shown = Shown::new(&sandbox, &folder, &mut app);
			shown.place("Branches topic");
			shown.settle();
			let session = shown.main.read_with(shown.cx, |main, _| main.ready().expect("open").session.downgrade());
			// a click before the answer, and one on a button that the question is not drawn over yet
			for is_open in [false, true] {
				shown.cx.update(|window, cx| ask(&session, window, cx));
				if is_open {
					shown.until("asked", |shown| shown.asks().then_some(()));
				}
				shown.cx.update(|window, cx| ask(&session, window, cx));
				shown.until("asked", |shown| shown.asks().then_some(()));
				// as long as git takes for the answer to the second one
				for _ in 0..60 {
					shown.cx.run_until_parked();
					thread::sleep(Duration::from_millis(5));
				}
				shown.cx.simulate_keystrokes("escape");
				shown.cx.run_until_parked();
				if shown.asks() {
					twice.push((name, is_open));
					shown.cx.simulate_keystrokes("escape");
				}
			}
		}
		assert_eq!(twice, []);
	}

	#[test]
	fn ask_to_abort_test_second_click_where_nothing_is_lost_reports_no_failure() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_steps("twice", |_| String::from("break\n"));
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(&sandbox, &folder, &mut app);
		let place = shown.place("abort");
		shown.cx.simulate_click(place, Modifiers::none());
		shown.cx.simulate_click(place, Modifiers::none());
		shown.until("over", |shown| (!shown.session(|session| session.waits().is_some())).then_some(()));
		for _ in 0..200 {
			shown.cx.run_until_parked();
			thread::sleep(Duration::from_millis(5));
		}
		assert!(!shown.asks());
		let report = shown.session(|session| session.report.clone());
		assert!(!matches!(report, Some(Err(_))), "{report:?}");
	}

	#[test]
	fn show_test_line_of_an_open_menu_stays_at_its_commit_when_another_one_comes_in() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("outlined", &[("file", b"1\n")]);
		for text in ["2\n", "3\n"] {
			sandbox.commit(&folder, "file", text);
		}
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(&sandbox, &folder, &mut app);
		shown.place("Branches main");
		shown.cx.simulate_keystrokes("cmd-2");
		shown.open_menu("commit 1");
		let line = shown.cx.debug_bounds("menu outline").expect("a line");
		let row = shown.cx.debug_bounds("commit 1").expect("a commit");
		assert!(row.contains(&line.center()));
		// a pull in a terminal, or the fetch in the background
		sandbox.commit(&folder, "file", "4\n");
		shown.settle();
		shown.place("commit 3");
		// the menu is still about the same commit, so a line around any other row would name the wrong one
		if let Some(line) = shown.cx.debug_bounds("menu outline") {
			let row = shown.cx.debug_bounds("commit 2").expect("a commit");
			assert!(row.contains(&line.center()), "{line:?} is not at {row:?}");
		}
	}

	#[test]
	fn line_test_line_and_menu_of_the_sidebar_and_the_files_stay_with_what_was_clicked() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("followed", &[("file", b"1\n")]);
		sandbox.git(&folder, &["branch", "topic"]);
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(&sandbox, &folder, &mut app);
		let around = |shown: &mut Shown, row: &'static str| {
			let line = shown.cx.debug_bounds("menu outline").expect("a line");
			let row = shown.cx.debug_bounds(row).expect("a row");
			assert!(row.contains(&line.center()), "{line:?} is not at {row:?}");
		};
		// a branch that a terminal makes moves the rows below it down
		for (row, new, made) in [("Branches topic", "new", "Branches new"), ("heading Tags", "newer", "Branches newer")] {
			shown.open_menu(row);
			around(&mut shown, row);
			sandbox.git(&folder, &["branch", new]);
			shown.settle();
			shown.place(made);
			around(&mut shown, row);
			// the menu still has the keys, and the line goes with it
			shown.cx.simulate_keystrokes("escape");
			shown.cx.run_until_parked();
			assert_eq!(shown.cx.debug_bounds("menu outline"), None, "{row}");
		}
		for name in ["a", "b", "c", "d"] {
			fs::write(folder.join(name), "1\n").expect("written");
		}
		shown.settle();
		shown.open_menu("file b");
		around(&mut shown, "file b");
		fs::remove_file(folder.join("a")).expect("removed");
		shown.settle();
		shown.until("a row less", |shown| shown.cx.debug_bounds("file a").is_none().then_some(()));
		around(&mut shown, "file b");
	}

	#[test]
	fn refuses_test_branches_that_cannot_take_what_is_held_are_pale_until_it_is_let_go() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("pale");
		sandbox.git(&folder, &["branch", "third"]);
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(&sandbox, &folder, &mut app);
		let pale =
			|shown: &mut Shown| ["pale main", "pale other", "pale third"].map(|name| shown.cx.debug_bounds(name).is_some());
		assert_eq!(pale(&mut shown), [false; 3]);
		shown.carry("Branches other", "Branches third", Modifiers::none());
		// what is checked out takes it, also with option
		assert_eq!(pale(&mut shown), [false, true, true]);
		shown.drop("Branches third", Modifiers::none());
		assert_eq!(pale(&mut shown), [false; 3]);
		assert!(!shown.asks());
		shown.carry("Branches main", "Branches third", Modifiers::none());
		assert_eq!(pale(&mut shown), [true; 3]);
	}

	#[test]
	fn drop_test_escape_ends_the_drag_and_letting_go_of_the_button_then_does_nothing() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("escape");
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(&sandbox, &folder, &mut app);
		shown.click("Workspace History", Modifiers::none());
		for (from, to, held) in [("Branches other", "Branches main", "held Merge other"), ("commit 0", "heading Tags", "")]
		{
			for modifiers in [Modifiers::none(), OPTION] {
				shown.carry(from, to, modifiers);
				assert!(shown.cx.update(|_, cx| cx.has_active_drag()), "{from}");
				shown.cx.simulate_keystrokes("escape");
				shown.cx.run_until_parked();
				assert!(!shown.cx.update(|_, cx| cx.has_active_drag()), "{from}");
				assert_eq!(shown.cx.debug_bounds(held.to_string().leak()), None);
				shown.drop(to, modifiers);
				assert!(!shown.asks(), "{from}");
				assert_eq!(shown.picked(), Vec::<String>::new(), "{from}");
			}
		}
		// the next drag is none the worse for it, and without a drag escape still closes a dialog
		shown.carry("Branches other", "Branches main", Modifiers::none());
		shown.drop("Branches main", Modifiers::none());
		assert!(shown.asks());
		shown.cx.simulate_keystrokes("escape");
		shown.cx.run_until_parked();
		assert!(!shown.asks());
	}

	#[test]
	fn drop_test_escape_in_a_field_ends_only_the_drag() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("typing");
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(&sandbox, &folder, &mut app);
		shown.click("Workspace History", Modifiers::none());
		shown.place("commit 0");
		shown.click("search field", Modifiers::none());
		shown.cx.simulate_input("start");
		let words = |shown: &mut Shown| {
			shown.main.read_with(shown.cx, |main, cx| {
				let open = main.ready().expect("open");
				open.history.read(cx).searched(cx)
			})
		};
		assert_eq!(words(&mut shown), "start");
		shown.carry("Branches other", "Branches main", Modifiers::none());
		shown.cx.simulate_keystrokes("escape");
		assert!(!shown.cx.update(|_, cx| cx.has_active_drag()));
		assert_eq!(words(&mut shown), "start");
		shown.drop("Branches main", Modifiers::none());
		assert!(!shown.asks());
	}

	#[test]
	fn drop_test_words_under_the_pointer_say_what_a_drop_does_the_moment_option_goes_down_or_up() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("words");
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "topic"]);
		sandbox.commit(&folder, "mine", "1\n");
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(&sandbox, &folder, &mut app);
		let held = |shown: &mut Shown| {
			let words = ["held other", "held Merge other", "held Rebase other"];
			let words = words.into_iter();
			let words = words.filter(|words| shown.cx.debug_bounds(words).is_some());
			words.collect::<Vec<_>>()
		};
		shown.carry("Branches other", "Workspace History", Modifiers::none());
		assert_eq!(held(&mut shown), ["held other"]);
		shown.drop("Workspace History", Modifiers::none());
		assert_eq!(held(&mut shown), [""; 0]);
		shown.carry("Branches other", "Branches topic", Modifiers::none());
		// the pointer rests from here on
		for (modifiers, words) in [
			(Modifiers::none(), "held Merge other"),
			(OPTION, "held Rebase other"),
			(Modifiers::none(), "held Merge other"),
			(OPTION, "held Rebase other"),
		] {
			shown.cx.simulate_modifiers_change(modifiers);
			shown.cx.run_until_parked();
			assert_eq!(held(&mut shown), [words]);
		}
		shown.drop("Branches topic", OPTION);
		assert_eq!(held(&mut shown), [""; 0]);
		shown.cx.simulate_keystrokes("enter");
		let other = sandbox.text(&folder, &["rev-parse", "other"]);
		let below = || sandbox.text(&folder, &["rev-parse", "HEAD~1"]);
		shown.until("rebased", |_| (below() == other).then_some(()));
		shown.settle();
		// held before the drag began, and let go at the end of it
		shown.carry("Branches other", "Branches topic", OPTION);
		assert_eq!(held(&mut shown), ["held Rebase other"]);
		shown.cx.simulate_modifiers_change(Modifiers::none());
		shown.cx.run_until_parked();
		assert_eq!(held(&mut shown), ["held Merge other"]);
		// out of the window, where nothing takes it
		shown.cx.simulate_event(MouseMoveEvent {
			position: point(px(-50.), px(-50.)),
			pressed_button: Some(MouseButton::Left),
			modifiers: Modifiers::none(),
		});
		shown.cx.run_until_parked();
		assert_eq!(held(&mut shown), ["held other"]);
	}

	#[test]
	fn drop_test_place_stays_lit_while_another_window_is_drawn_that_has_no_such_place() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("windows");
		let mut app = TestAppContext::single();
		let beside = app.add_window(|_, _| Empty);
		let mut shown = Shown::new(&sandbox, &folder, &mut app);
		shown.carry("Branches other", "Branches main", Modifiers::none());
		assert!(shown.cx.update(|_, cx| DropPlace::is_any_lit(cx)));
		// the row of what is held is pale, and only in the window that it is dragged in
		let other = BranchRow {
			name: String::from("other"),
			reference: References::full("refs/heads", OsStr::new("other")),
			marks: Vec::new(),
			kind: BranchKind::Local(OsString::from("other")),
		};
		let (target, session) = (Target::Row(other), WeakEntity::new_invalid());
		let row = DropPlace { target, outline: None, rebase_waits: false, session };
		assert!(shown.cx.update(|window, cx| row.refuses(window, cx)));
		assert!(!beside.update(shown.cx, |_, window, cx| row.refuses(window, cx)).expect("still open"));
		beside.update(shown.cx, |_, window, _| window.refresh()).expect("still open");
		shown.cx.run_until_parked();
		assert!(shown.cx.update(|_, cx| DropPlace::is_any_lit(cx)));
		shown.drop("Branches main", Modifiers::none());
		assert!(shown.asks());
	}

	#[test]
	fn drop_test_option_key_decides_and_no_mouse_event_that_was_told_of_other_keys() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("replayed");
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "topic"]);
		sandbox.commit(&folder, "mine", "1\n");
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(&sandbox, &folder, &mut app);
		let rests_at = shown.place("Branches topic");
		let tip = |name: &'static str| sandbox.text(&folder, &["rev-parse", name]);
		for (before, after, words) in
			[(Modifiers::none(), OPTION, "held Rebase other"), (OPTION, Modifiers::none(), "held Merge other")]
		{
			shown.carry("Branches other", "Branches topic", before);
			shown.cx.simulate_modifiers_change(after);
			// while the pointer rests, gpui sends its last move again and again, with the keys of back then
			for position in [rests_at, rests_at, rests_at + point(px(1.), px(0.))] {
				shown.cx.simulate_event(MouseMoveEvent {
					position,
					pressed_button: Some(MouseButton::Left),
					modifiers: before,
				});
				shown.cx.run_until_parked();
				assert!(shown.cx.debug_bounds(words).is_some(), "not {words}");
			}
			// a merge has two parents, and a rebase puts the commit of the branch on top of the other one
			let expected = match words {
				"held Merge other" => ["topic", "other"].map(tip).join(" "),
				_ => tip("other"),
			};
			shown.drop("Branches topic", before);
			assert!(shown.asks());
			shown.cx.simulate_keystrokes("enter");
			shown.until(words, |_| {
				let parents = sandbox.text(&folder, &["log", "-1", "--format=%P"]);
				(parents == expected).then_some(())
			});
			shown.settle();
			sandbox.git(&folder, &["reset", "--quiet", "--hard", "main"]);
			sandbox.commit(&folder, "mine", "2\n");
			shown.settle();
		}
	}

	#[test]
	fn drop_test_option_key_that_gpui_never_told_of_counts_once_the_pointer_moves() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("untold");
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(&sandbox, &folder, &mut app);
		let rests_at = shown.place("Branches main");
		// gpui leaves out a change of the keys that ends at the last ones it told of, and what happens in another app
		// it never hears of
		// after option with space for a launcher it leaves out the next press of option, and after a click into the
		// window with option held it leaves out that option was let go
		// a move with other keys than the move before is then the only word of it
		for (before, after, words) in
			[(Modifiers::none(), OPTION, "held Rebase other"), (OPTION, Modifiers::none(), "held Merge other")]
		{
			shown.carry("Branches other", "Branches main", before);
			for step in [1., 2.] {
				shown.cx.simulate_event(MouseMoveEvent {
					position: rests_at + point(px(step), px(0.)),
					pressed_button: Some(MouseButton::Left),
					modifiers: after,
				});
			}
			shown.cx.run_until_parked();
			let is_there = shown.cx.debug_bounds(words).is_some();
			shown.cx.simulate_keystrokes("escape");
			shown.drop("Branches main", after);
			assert!(is_there, "not {words}");
		}
	}

	#[test]
	fn drop_test_only_the_place_that_takes_what_is_held_turns_blue() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("blue");
		sandbox.git(&folder, &["tag", "old"]);
		fs::write(folder.join("file"), "aside\n").expect("written");
		sandbox.git(&folder, &["stash", "push", "--quiet"]);
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(&sandbox, &folder, &mut app);
		let (branches, tags, copy) = ("heading Branches", "heading Tags", "Workspace Working Tree");
		for (view, from, to, expected) in [
			("Workspace History", "Branches other", tags, &["Tags"][..]),
			("Workspace History", "Branches other", branches, &["Branches"]),
			("Workspace History", "Branches other", "Branches main", &["main"]),
			("Workspace History", "Branches other", copy, &[]),
			("Workspace History", "Tags old", tags, &[]),
			("Workspace History", "commit 0", copy, &["WorkingCopy"]),
			("Workspace Stashes", "stash 0", copy, &["WorkingCopy"]),
			("Workspace Stashes", "stash 0", tags, &[]),
		] {
			shown.click(view, Modifiers::none());
			// the place of the drag before is not blue when the next one begins
			shown.carry(from, "Workspace Settings", Modifiers::none());
			assert_eq!(shown.lit(), [""; 0], "{from} over nothing");
			shown.drop("Workspace Settings", Modifiers::none());
			shown.carry(from, to, Modifiers::none());
			assert_eq!(shown.lit(), expected, "{from} over {to}");
			shown.cx.simulate_keystrokes("escape");
			assert_eq!(shown.lit(), [""; 0], "{from} let go");
			shown.drop(to, Modifiers::none());
		}
	}

	#[test]
	fn drop_test_blue_place_does_not_come_back_with_a_drag_of_something_else() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("divider");
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(&sandbox, &folder, &mut app);
		shown.carry("Branches other", "heading Tags", Modifiers::none());
		assert_eq!(shown.lit(), ["Tags"]);
		shown.cx.simulate_keystrokes("escape");
		shown.drop("heading Tags", Modifiers::none());
		// the line between the sidebar and the content, which the library drags in its own way
		let line = shown.cx.debug_bounds("sidebar").expect("the sidebar");
		let line = point(line.right(), line.center().y);
		shown.cx.simulate_mouse_down(line, MouseButton::Left, Modifiers::none());
		for step in [10., 20.] {
			let place = line + point(px(step), px(0.));
			shown.cx.simulate_mouse_move(place, MouseButton::Left, Modifiers::none());
		}
		assert!(shown.cx.update(|_, cx| cx.has_active_drag()));
		assert_eq!(shown.lit(), [""; 0]);
	}

	#[test]
	fn drop_test_stage_all_keeps_its_words_while_something_is_dragged() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("distracts");
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(&sandbox, &folder, &mut app);
		shown.cx.update(|window, _| window.activate_window());
		shown.click("Workspace Working Tree", Modifiers::none());
		let words = |shown: &mut Shown| {
			shown.cx.run_until_parked();
			["stage all", "unstage all"].map(|words| shown.cx.debug_bounds(words).is_some())
		};
		let (stage, unstage) = ([true, false], [false, true]);
		assert_eq!(words(&mut shown), stage);
		shown.carry("Branches other", "Branches main", Modifiers::none());
		shown.cx.simulate_modifiers_change(OPTION);
		assert_eq!(words(&mut shown), stage);
		// let go where nothing takes it, with the key still down
		shown.drop("heading Workspace", OPTION);
		assert_eq!(words(&mut shown), unstage);
		// and what it said before the drag began stays as well
		shown.carry("Branches other", "Branches main", OPTION);
		shown.cx.simulate_modifiers_change(Modifiers::none());
		assert_eq!(words(&mut shown), unstage);
		shown.cx.simulate_keystrokes("escape");
		assert_eq!(words(&mut shown), stage);
	}

	#[test]
	fn drop_test_place_that_changes_under_what_is_held_does_what_it_says_by_then() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("changing");
		sandbox.git(&folder, &["branch", "third"]);
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(&sandbox, &folder, &mut app);
		shown.carry("Branches other", "Branches main", Modifiers::none());
		assert!(shown.cx.debug_bounds("held Merge other").is_some());
		// a terminal checks out another branch, so nothing can be merged into this one here
		sandbox.git(&folder, &["checkout", "--quiet", "third"]);
		shown.settle();
		shown.until("only the name", |shown| shown.cx.debug_bounds("held other").map(drop));
		shown.drop("Branches main", Modifiers::none());
		assert!(!shown.asks());
	}

	#[test]
	fn branch_made_test_new_branch_that_is_checked_out_is_picked_and_in_sight_wherever_it_hides() {
		let sandbox = Sandbox::new();
		let (folder, elsewhere) = sandbox.with_remote("made");
		sandbox.git(&elsewhere, &["checkout", "--quiet", "-b", "team/deep/new"]);
		sandbox.git(&elsewhere, &["push", "--quiet", "origin", "team/deep/new"]);
		sandbox.git(&folder, &["fetch", "--quiet"]);
		for number in 10..70 {
			let name = format!("many-{number}").leak();
			sandbox.git(&folder, &["branch", name]);
		}
		sandbox.git(&folder, &["branch", "team/deep/old"]);
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(&sandbox, &folder, &mut app);
		shown.place("Branches main");
		shown.main.update(shown.cx, |main, cx| {
			for part in ["Branches", "Branches/team", "Branches/team/deep"] {
				main.change_settings(|settings| settings.toggle(&folder, part), cx);
			}
		});
		// one that is only made leaves the selection alone
		let new = |name: &str, checks_out| {
			Action::CreateBranch(NewBranch {
				name: OsString::from(name),
				start: OsString::from("origin/team/deep/new"),
				tracks: false,
				checks_out,
			})
		};
		let act = |shown: &mut Shown, action| {
			shown.main.update(shown.cx, |main, cx| main.act(action, cx));
			shown.settle();
		};
		act(&mut shown, new("team/deep/quiet", false));
		assert_eq!(shown.picked(), Vec::<String>::new());
		assert_eq!(shown.cx.debug_bounds("Branches main"), None);
		act(&mut shown, new("team/deep/new", true));
		let row = shown.until("the new row", |shown| shown.cx.debug_bounds("Branches new"));
		let list = shown.cx.debug_bounds("sidebar").expect("the sidebar");
		assert!(list.top() <= row.top() && row.bottom() <= list.bottom());
		assert_eq!(shown.picked(), ["refs/heads/team/deep/new"]);
		let shows = |shown: &mut Shown| {
			shown.main.read_with(shown.cx, |main, cx| {
				let open = main.ready().expect("open");
				let branch = open.history.read(cx).branch().map(OsStr::to_os_string);
				(main.section == Section::History, branch)
			})
		};
		let name = OsString::from("refs/heads/team/deep/new");
		assert_eq!(shows(&mut shown), (true, Some(name)));
		// and once it is taken back, nothing that is gone is picked
		shown.cx.simulate_keystrokes("cmd-z");
		shown.until("gone", |shown| (shown.cx.debug_bounds("Branches new").is_none()).then_some(()));
		shown.settle();
		assert_eq!(shows(&mut shown), (true, None));
		let is_picked = shown.main.read_with(shown.cx, |main, cx| {
			let open = main.ready().expect("open");
			main.picked(open, cx).is_some()
		});
		assert!(!is_picked);
	}

	#[test]
	fn branch_made_test_field_of_a_dialog_that_opened_meanwhile_keeps_the_keyboard() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("meanwhile");
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(&sandbox, &folder, &mut app);
		shown.place("Branches main");
		shown.main.update_in(shown.cx, |main, window, cx| {
			let new =
				NewBranch { name: OsString::from("new"), start: OsString::from("main"), tracks: false, checks_out: true };
			main.act(Action::CreateBranch(new), cx);
			window.dispatch_action(Box::new(CreateNewTag), cx);
		});
		shown.until("picked", |shown| (shown.picked() == ["refs/heads/new"]).then_some(()));
		assert!(shown.asks());
		shown.cx.simulate_input("v1");
		shown.cx.simulate_keystrokes("enter");
		shown.settle();
		assert_eq!(sandbox.text(&folder, &["tag"]), "v1");
	}

	#[test]
	fn drop_test_words_of_a_commit_are_not_those_of_the_place_where_a_stash_was_held_before() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("words of before");
		fs::write(folder.join("file"), "aside\n").expect("written");
		sandbox.git(&folder, &["stash", "push", "--quiet"]);
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(&sandbox, &folder, &mut app);
		shown.click("Workspace Stashes", Modifiers::none());
		shown.carry("stash 0", "Workspace Working Tree", Modifiers::none());
		shown.cx.simulate_keystrokes("escape");
		shown.drop("Workspace Working Tree", Modifiers::none());
		shown.click("Branches other", Modifiers::none());
		let hash = sandbox.text(&folder, &["rev-parse", "other"]);
		let subject = sandbox.text(&folder, &["log", "-1", "--format=%s", "other"]);
		let name = format!("{} {subject}", vcs::Commit::short(&hash));
		// the commit is taken hold of and stays in the list, where nothing takes it
		let place = shown.place("commit 0");
		shown.cx.simulate_event(MouseDownEvent {
			position: place,
			button: MouseButton::Left,
			click_count: 1,
			..MouseDownEvent::default()
		});
		shown.cx.simulate_event(MouseMoveEvent {
			position: place + point(px(8.), px(0.)),
			pressed_button: Some(MouseButton::Left),
			modifiers: Modifiers::none(),
		});
		shown.cx.run_until_parked();
		let picks = format!("held Cherry-Pick Commit {name}").leak();
		assert_eq!(shown.cx.debug_bounds(picks), None);
		assert!(shown.cx.debug_bounds(format!("held {name}").leak()).is_some());
	}

	#[test]
	fn branch_made_test_new_branch_is_picked_where_a_hook_fails_after_the_check_out() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("hooked");
		Sandbox::with_hook(&folder, "post-checkout", "exit 1");
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(&sandbox, &folder, &mut app);
		shown.click("Branches other", Modifiers::none());
		let new = Action::CreateBranch(NewBranch {
			name: OsString::from("new"),
			start: OsString::from("main"),
			tracks: false,
			checks_out: true,
		});
		shown.main.update(shown.cx, |main, cx| main.act(new, cx));
		shown.settle();
		// git tells of the hook only once the branch is made and checked out
		let head = sandbox.text(&folder, &["branch", "--show-current"]);
		assert_eq!(head, "new");
		assert_eq!(shown.picked(), ["refs/heads/new"]);
	}

	#[test]
	fn branch_made_test_name_that_git_refuses_leaves_the_selection_and_the_folders_alone() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("refused");
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "team/on"]);
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(&sandbox, &folder, &mut app);
		shown.click("Branches other", Modifiers::none());
		shown.main.update(shown.cx, |main, cx| {
			main.change_settings(|settings| settings.toggle(&folder, "Branches/team"), cx);
		});
		shown.settle();
		// the one that is checked out already, and one from a commit that is not there
		for (name, start) in [("team/on", "main"), ("team/new", "nowhere")] {
			let new = Action::CreateBranch(NewBranch {
				name: OsString::from(name),
				start: OsString::from(start),
				tracks: false,
				checks_out: true,
			});
			shown.main.update(shown.cx, |main, cx| main.act(new, cx));
			shown.settle();
			assert_eq!(shown.picked(), ["refs/heads/other"], "{name}");
			assert_eq!(shown.cx.debug_bounds("Branches on"), None, "{name}");
		}
		let head = sandbox.text(&folder, &["branch", "--show-current"]);
		assert_eq!(head, "team/on");
	}

	#[test]
	fn branch_made_test_changes_that_come_back_in_conflict_keep_the_working_copy_in_sight() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("back in conflict");
		fs::write(folder.join("file"), "mine\n").expect("written");
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(&sandbox, &folder, &mut app);
		shown.click("Branches main", Modifiers::none());
		let new = Action::WithStash {
			message: String::from("aside"),
			reapplies: true,
			then: Box::new(Action::CreateBranch(NewBranch {
				name: OsString::from("new"),
				start: OsString::from("refs/heads/other"),
				tracks: false,
				checks_out: true,
			})),
		};
		shown.main.update(shown.cx, |main, cx| main.act(new, cx));
		shown.settle();
		let head = sandbox.text(&folder, &["branch", "--show-current"]);
		assert_eq!(head, "new");
		assert!(shown.session(|session| session.waits().is_some()));
		// the files in conflict and what to do about them are there, and a row that is picked would show its history
		let section = shown.main.read_with(shown.cx, |main, _| main.section);
		assert_eq!(section, Section::WorkingCopy);
		assert!(shown.cx.debug_bounds("conflict panel").is_some());
	}

	#[test]
	fn pick_neighbor_test_last_row_comes_back_into_sight_once_it_was_scrolled_away() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("away", &[("file", b"1\n")]);
		let names = (0..200).map(|number| format!("refs/tags/t{number:03}"));
		sandbox.with_names(&folder, names);
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(&sandbox, &folder, &mut app);
		shown.show_all(&folder, "Tags");
		shown.click("Branches main", Modifiers::none());
		for _ in 0..200 {
			shown.cx.simulate_keystrokes("down");
		}
		assert_eq!(shown.picked(), ["refs/tags/t199"]);
		shown.main.update(shown.cx, |main, cx| {
			main.sidebar.scroll.set_offset(point(px(0.), px(0.)));
			cx.notify();
		});
		shown.cx.run_until_parked();
		assert_eq!(shown.cx.debug_bounds("Tags t199"), None);
		shown.cx.simulate_keystrokes("down");
		assert_eq!(shown.picked(), ["refs/tags/t199"]);
		let list = shown.cx.debug_bounds("sidebar").expect("a list");
		let row = shown.cx.debug_bounds("Tags t199").expect("a row");
		assert_eq!(row.intersect(&list), row);
	}

	#[test]
	fn lines_test_tags_stand_in_a_folder_for_each_major_version_and_for_each_slash() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("versions", &[("file", b"1\n")]);
		for tag in ["v1.0", "v1.1", "v10.0", "v2.0", "v2", "release/a", "app/v1.5"] {
			sandbox.git(&folder, &["tag", tag]);
		}
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(&sandbox, &folder, &mut app);
		shown.place("Tags app");
		// the tag v2 stands below every folder, also below the one of its name
		assert_eq!(
			shown.tree("Tags"),
			[
				"v app",
				"  v v1",
				"    v1.5",
				"v release",
				"  a",
				"v v1",
				"  v1.0",
				"  v1.1",
				"v v10",
				"  v10.0",
				"v v2",
				"  v2.0",
				"v2",
			]
		);
		shown.click("Tags v10", Modifiers::none());
		assert_eq!(shown.cx.debug_bounds("Tags v10.0"), None);
		assert!(shown.cx.debug_bounds("Tags v1.0").is_some());
		// the tag is still the one that git knows, for a click and for its menu
		shown.click("Tags v1.1", Modifiers::none());
		assert_eq!(shown.picked(), ["refs/tags/v1.1"]);
		shown.open_menu("Tags v1.1");
		shown.cx.simulate_keystrokes("down enter");
		shown.settle();
		let head = ["rev-parse", "--abbrev-ref", "HEAD"];
		assert_eq!(sandbox.text(&folder, &head), "HEAD");
	}

	#[test]
	fn shown_test_each_folder_of_each_tree_shows_four_until_a_click_that_is_remembered() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("long lists", &[("file", b"1\n")]);
		for remote in ["fork", "origin", "empty"] {
			sandbox.git(&folder, &["remote", "add", remote, "nowhere"]);
		}
		let around = [
			"heads/",
			"heads/team/",
			"heads/team/deep/",
			"tags/",
			"tags/app/",
			"tags/v1.",
			"remotes/fork/",
			"remotes/fork/team/",
			"remotes/origin/",
		];
		let names = around.map(|name| (0..7).map(move |number| format!("refs/{name}{number}")));
		sandbox.with_names(&folder, names.into_iter().flatten());
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(&sandbox, &folder, &mut app);
		shown.cx.simulate_resize(size(px(1200.), px(4000.)));
		shown.place("Branches team");
		let trees = |shown: &mut Shown| ["Branches", "Tags", "Remotes"].map(|title| shown.tree(title));
		let mut expected = [
			vec![
				"v team",
				"  v deep",
				"    0",
				"    1",
				"    2",
				"    3",
				"    Show More (3)",
				"  0",
				"  1",
				"  2",
				"  3",
				"  Show More (3)",
				"0",
				"1",
				"2",
				"3",
				// what is checked out stands behind all of them, and stays in sight
				"main",
				"Show More (3)",
			],
			vec![
				"v app",
				"  0",
				"  1",
				"  2",
				"  3",
				"  Show More (3)",
				"v v1",
				"  v1.0",
				"  v1.1",
				"  v1.2",
				"  v1.3",
				"  Show More (3)",
				"0",
				"1",
				"2",
				"3",
				"Show More (3)",
			],
			vec![
				"empty",
				"v fork",
				"  > team",
				"  0",
				"  1",
				"  2",
				"  3",
				"  Show More (3)",
				"v origin",
				"  0",
				"  1",
				"  2",
				"  3",
				"  Show More (3)",
			],
		];
		assert_eq!(trees(&mut shown), expected);
		// each link shows the rest of its own folder and nothing else
		shown.click("More/Branches/team/deep", Modifiers::none());
		expected[0].splice(6..7, ["    4", "    5", "    6", "    Show Less"]);
		assert_eq!(trees(&mut shown), expected);
		shown.click("More/Tags/v1", Modifiers::none());
		expected[1].splice(11..12, ["  v1.4", "  v1.5", "  v1.6", "  Show Less"]);
		shown.click("More/Remotes/origin", Modifiers::none());
		expected[2].splice(13..14, ["  4", "  5", "  6", "  Show Less"]);
		assert_eq!(trees(&mut shown), expected);
		shown.click("Tags app", Modifiers::none());
		expected[1].splice(0..6, ["> app"]);
		shown.click("Remotes team", Modifiers::none());
		shown.click("More/Remotes/fork/team", Modifiers::none());
		let team = ["  v team", "    0", "    1", "    2", "    3", "    4", "    5", "    6"];
		expected[2].splice(2..3, team.into_iter().chain(["    Show Less"]));
		assert_eq!(trees(&mut shown), expected);
		shown.cx.run_until_parked();
		// also after a restart
		let mut app = TestAppContext::single();
		let mut again = Shown::new(&sandbox, &folder, &mut app);
		again.cx.simulate_resize(size(px(1200.), px(4000.)));
		again.place("Branches team");
		assert_eq!(trees(&mut again), expected);
		again.click("More/Branches/team/deep", Modifiers::none());
		expected[0].splice(6..10, ["    Show More (3)"]);
		assert_eq!(trees(&mut again), expected);
	}

	#[test]
	fn shown_test_link_counts_what_it_hides_and_never_stands_for_a_single_row_or_for_folders() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("counts", &[("file", b"1\n")]);
		let level = |name: &'static str, count: u32| (0..count).map(move |number| format!("refs/tags/{name}/{number}"));
		let folders = (10..22).map(|number| format!("refs/tags/many/f{number}/x"));
		let names = level("a4", 4).chain(level("a5", 5)).chain(level("a6", 6));
		sandbox.with_names(&folder, names.chain(folders));
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(&sandbox, &folder, &mut app);
		shown.cx.simulate_resize(size(px(1200.), px(4000.)));
		shown.place("Tags many");
		let expected = [
			"v a4",
			"  0",
			"  1",
			"  2",
			"  3",
			"v a5",
			"  0",
			"  1",
			"  2",
			"  3",
			"  4",
			"v a6",
			"  0",
			"  1",
			"  2",
			"  3",
			"  Show More (2)",
			"v many",
		];
		let folders = (10..22).flat_map(|number| [format!("  v f{number}"), String::from("    x")]);
		let expected = expected.map(String::from).into_iter().chain(folders);
		assert_eq!(shown.tree("Tags"), expected.collect::<Vec<_>>());
	}

	#[test]
	fn shown_test_names_go_by_their_letters_and_the_case_only_tells_two_apart() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("letters", &[("file", b"1\n")]);
		let names = ["beta", "Alpha", "zoo/b", "zoo/A", "Yak/x", "alpha", "zoo/deep/x"];
		sandbox.with_names(&folder, names.map(|name| format!("refs/tags/{name}")).into_iter());
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(&sandbox, &folder, &mut app);
		shown.place("Tags zoo");
		assert_eq!(
			shown.tree("Tags"),
			["v Yak", "  x", "v zoo", "  v deep", "    x", "  A", "  b", "Alpha", "alpha", "beta"]
		);
	}

	#[test]
	fn shown_test_what_is_picked_or_checked_out_stays_in_sight() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("stays", &[("file", b"1\n")]);
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "team/z"]);
		let names = (0..30).map(|number| format!("refs/heads/b{number:02}"));
		let beside = (0..9).map(|number| format!("refs/heads/team/a{number}"));
		sandbox.with_names(&folder, names.chain(beside));
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(&sandbox, &folder, &mut app);
		shown.cx.simulate_resize(size(px(1200.), px(4000.)));
		for row in ["Branches team", "Branches a3", "Branches z", "Branches b03"] {
			shown.place(row);
		}
		for row in ["Branches a4", "Branches b04", "Branches main"] {
			assert_eq!(shown.cx.debug_bounds(row), None, "{row}");
		}
		// a closed folder around it has its pill, so it is the one that stays
		shown.click("Branches team", Modifiers::none());
		assert_eq!(shown.cx.debug_bounds("Branches z"), None);
		assert!(shown.cx.debug_bounds("Branches team").is_some());
		shown.click("More/Branches", Modifiers::none());
		shown.click("Branches b20", Modifiers::none());
		shown.click("Branches b22", Modifiers::command());
		shown.click("More/Branches", Modifiers::none());
		for (row, is_there) in [
			("Branches b03", true),
			("Branches b04", false),
			("Branches b20", true),
			("Branches b21", false),
			("Branches b22", true),
		] {
			assert_eq!(shown.cx.debug_bounds(row).is_some(), is_there, "{row}");
		}
		// what was picked and stays is none of what the link counts
		assert_eq!(shown.tree("Branches").last().expect("a link"), "Show More (25)");
		// the link is the next stop of the keyboard after the rows
		shown.cx.simulate_keystrokes("tab space");
		let keystroke = Keystroke::parse("space").expect("a key");
		shown.cx.simulate_event(KeyUpEvent { keystroke });
		shown.place("Branches b21");
		shown.click("More/Branches", Modifiers::none());
		assert_eq!(shown.cx.debug_bounds("Branches b21"), None);
		// shift picks what is in sight, and nothing that nobody sees
		shown.click("Branches b03", Modifiers::none());
		shown.click("Branches b00", Modifiers::shift());
		assert_eq!(shown.picked().len(), 4);
		// the keyboard goes from the last of the four to what stayed behind them
		shown.click("Branches b03", Modifiers::none());
		shown.cx.simulate_keystrokes("down");
		assert_eq!(shown.picked(), ["refs/heads/b20"]);
		// what was picked before stays where it is until its own folder is made short again
		shown.click("Branches team", Modifiers::none());
		shown.click("Branches b03", Modifiers::none());
		shown.click("More/Branches/team", Modifiers::none());
		shown.click("Branches a7", Modifiers::none());
		shown.click("Branches b03", Modifiers::none());
		shown.click("More/Branches/team", Modifiers::none());
		assert_eq!(shown.cx.debug_bounds("Branches a7"), None);
		shown.place("Branches b20");
		shown.click("More/Branches", Modifiers::none());
		shown.click("More/Branches", Modifiers::none());
		assert_eq!(shown.cx.debug_bounds("Branches b20"), None);
	}

	#[test]
	fn pick_test_double_click_reaches_the_row_that_it_began_on_while_one_above_was_picked() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("double", &[("file", b"1\n")]);
		let names = (0..30).map(|number| format!("refs/heads/b{number:02}"));
		sandbox.with_names(&folder, names);
		let tree = sandbox.linked_tree(&folder, "tree a", "b00");
		sandbox.linked_tree(&folder, "tree b", "b01");
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(&sandbox, &folder, &mut app);
		shown.cx.simulate_resize(size(px(1200.), px(4000.)));
		shown.place("Branches b00");
		for name in ["m1", "m2"] {
			let action = Action::CreateBranch(NewBranch {
				name: OsString::from(name),
				start: OsString::from("main"),
				tracks: false,
				checks_out: false,
			});
			shown.main.update(shown.cx, |main, cx| main.act(action, cx));
			shown.settle();
		}
		let pick_far_down = |shown: &mut Shown| {
			shown.click("More/Branches", Modifiers::none());
			shown.click("Branches b20", Modifiers::none());
			shown.click("More/Branches", Modifiers::none());
			shown.place("Branches b20");
		};
		pick_far_down(&mut shown);
		shown.double_click("Branches m1");
		shown.settle();
		let head = ["branch", "--show-current"];
		assert_eq!(sandbox.text(&folder, &head), "m1");
		// a worktree stands below the branches too
		pick_far_down(&mut shown);
		shown.double_click("Worktrees tree a");
		shown.arrives(&tree);
	}

	#[test]
	fn more_row_test_double_click_on_the_link_checks_out_no_branch_that_comes_below_the_pointer() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("link", &[("file", b"1\n")]);
		let names = (0..30).map(|number| format!("refs/heads/b{number:02}"));
		sandbox.with_names(&folder, names);
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(&sandbox, &folder, &mut app);
		shown.cx.simulate_resize(size(px(1200.), px(4000.)));
		shown.double_click("More/Branches");
		shown.place("Branches b29");
		shown.settle();
		let head = ["branch", "--show-current"];
		assert_eq!(sandbox.text(&folder, &head), "main");
		// also where that branch is still picked from before
		shown.click("Branches b06", Modifiers::none());
		shown.click("More/Branches", Modifiers::none());
		assert_eq!(shown.cx.debug_bounds("Branches b07"), None);
		shown.double_click("More/Branches");
		shown.place("Branches b07");
		assert_eq!(shown.picked(), ["refs/heads/b06"]);
		shown.settle();
		assert_eq!(sandbox.text(&folder, &head), "main");
	}

	#[test]
	fn more_row_test_double_click_on_the_link_opens_no_worktree_that_comes_below_the_pointer() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("link", &[("file", b"1\n")]);
		let names = (0..9).map(|number| format!("refs/heads/b{number:02}"));
		sandbox.with_names(&folder, names);
		for (name, branch) in [("tree a", "b00"), ("tree b", "b01"), ("tree c", "b02")] {
			sandbox.linked_tree(&folder, name, branch);
		}
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(&sandbox, &folder, &mut app);
		shown.cx.simulate_resize(size(px(1200.), px(4000.)));
		shown.place("Worktrees tree c");
		shown.click("More/Branches", Modifiers::none());
		shown.double_click("More/Branches");
		shown.cx.run_until_parked();
		assert_eq!(shown.cx.debug_bounds("Branches b08"), None);
		shown.main.read_with(shown.cx, |main, cx| {
			assert_eq!(main.ready().map(|open| open.folder(cx)), Some(folder));
			assert!(main.picked_related(cx).is_some(), "no worktree came there");
		});
	}

	#[test]
	fn pick_test_double_click_with_command_checks_out_what_it_lets_go_of() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("command", &[("file", b"1\n")]);
		for branch in ["one", "two"] {
			sandbox.git(&folder, &["branch", branch]);
		}
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(&sandbox, &folder, &mut app);
		shown.click("Branches one", Modifiers::none());
		shown.click("Branches two", Modifiers::command());
		let place = shown.place("Branches two");
		shown.click_twice(place, Modifiers::command());
		shown.settle();
		let head = ["branch", "--show-current"];
		assert_eq!(sandbox.text(&folder, &head), "two");
	}

	#[test]
	fn shown_test_folder_that_i_closed_stays_closed_for_what_was_picked_or_made_in_it() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("closed", &[("file", b"1\n")]);
		let names = (0..9).map(|number| format!("refs/heads/team/blue/b{number}"));
		sandbox.with_names(&folder, names);
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(&sandbox, &folder, &mut app);
		shown.cx.simulate_resize(size(px(1200.), px(4000.)));
		shown.click("More/Branches/team/blue", Modifiers::none());
		shown.click("Branches b7", Modifiers::none());
		shown.click("Branches blue", Modifiers::none());
		assert_eq!(shown.picked(), ["refs/heads/team/blue/b7"]);
		assert_eq!(shown.tree("Branches"), ["v team", "  > blue", "main"]);
		let made = Action::CreateBranch(NewBranch {
			name: OsString::from("team/blue/new"),
			start: OsString::from("main"),
			tracks: false,
			checks_out: false,
		});
		shown.main.update(shown.cx, |main, cx| main.act(made, cx));
		shown.settle();
		assert_eq!(shown.tree("Branches"), ["v team", "  > blue", "main"]);
		// both are there once it is open again, however short it is
		shown.click("Branches blue", Modifiers::none());
		shown.click("More/Branches/team/blue", Modifiers::none());
		assert_eq!(
			shown.tree("Branches"),
			["v team", "  v blue", "    b0", "    b1", "    b2", "    b3", "    b7", "    new", "    Show More (4)", "main"]
		);
	}

	#[test]
	fn branch_made_test_new_or_renamed_branch_behind_the_first_four_is_in_sight_checked_out_or_not() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("just made", &[("file", b"1\n")]);
		let names = (0..30).map(|number| format!("refs/heads/b{number:02}"));
		sandbox.with_names(&folder, names);
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(&sandbox, &folder, &mut app);
		shown.place("Branches b00");
		let act = |shown: &mut Shown, action| {
			shown.main.update(shown.cx, |main, cx| main.act(action, cx));
			shown.settle();
		};
		let new = |name: &str, checks_out| {
			Action::CreateBranch(NewBranch {
				name: OsString::from(name),
				start: OsString::from("main"),
				tracks: false,
				checks_out,
			})
		};
		act(&mut shown, new("y/quiet", false));
		shown.place("Branches y");
		shown.place("Branches quiet");
		assert_eq!(shown.picked(), Vec::<String>::new());
		act(&mut shown, new("z", true));
		shown.place("Branches z");
		assert_eq!(shown.picked(), ["refs/heads/z"]);
		shown.place("Branches quiet");
		let renamed = Action::RenameBranch { from: OsString::from("b00"), to: OsString::from("x") };
		act(&mut shown, renamed);
		shown.place("Branches x");
		let beside = Action::CreateWorktree(NewWorktree {
			folder: sandbox.root().join("beside"),
			branch: TreeBranch::New { name: OsString::from("w"), start: OsString::from("refs/heads/main"), tracks: false },
		});
		act(&mut shown, beside);
		shown.place("Branches w");
		assert_eq!(shown.cx.debug_bounds("Branches b11"), None);
	}

	#[test]
	fn more_row_test_return_on_the_link_shows_the_rest_and_renames_nothing() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("return", &[("file", b"1\n")]);
		let names = (0..30).map(|number| format!("refs/heads/b{number:02}"));
		sandbox.with_names(&folder, names);
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(&sandbox, &folder, &mut app);
		shown.cx.simulate_resize(size(px(1200.), px(4000.)));
		shown.click("Branches b03", Modifiers::none());
		shown.cx.simulate_keystrokes("tab enter");
		let keystroke = Keystroke::parse("enter").expect("a key");
		shown.cx.simulate_event(KeyUpEvent { keystroke });
		shown.cx.run_until_parked();
		assert!(!shown.asks(), "a sheet about the picked branch opened");
		assert!(shown.cx.debug_bounds("Branches b29").is_some());
	}

	#[test]
	fn more_row_test_keyboard_stays_in_the_sidebar_after_the_link_went_out_of_sight() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("focus", &[("file", b"1\n")]);
		let names = (0..500).map(|number| format!("refs/heads/b{number:03}"));
		sandbox.with_names(&folder, names);
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(&sandbox, &folder, &mut app);
		shown.click("Branches b003", Modifiers::none());
		shown.cx.simulate_keystrokes("tab space");
		let keystroke = Keystroke::parse("space").expect("a key");
		shown.cx.simulate_event(KeyUpEvent { keystroke });
		shown.place("Branches b012");
		shown.cx.simulate_keystrokes("down");
		assert_eq!(shown.picked(), ["refs/heads/b004"]);
	}

	#[test]
	fn shown_test_way_back_to_the_short_list_stays_after_a_walk_through_all_of_it() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("walk", &[("file", b"1\n")]);
		let names = (0..14).map(|number| format!("refs/heads/b{number:02}"));
		sandbox.with_names(&folder, names);
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(&sandbox, &folder, &mut app);
		shown.cx.simulate_resize(size(px(1200.), px(4000.)));
		shown.click("More/Branches", Modifiers::none());
		shown.click("Branches b09", Modifiers::none());
		for _ in 10..14 {
			shown.cx.simulate_keystrokes("down");
		}
		assert_eq!(shown.picked(), ["refs/heads/b13"]);
		shown.click("Branches b00", Modifiers::none());
		shown.cx.run_until_parked();
		assert!(shown.cx.debug_bounds("More/Branches").is_some(), "no way back");
		shown.click("More/Branches", Modifiers::none());
		assert_eq!(shown.cx.debug_bounds("Branches b13"), None);
	}

	#[test]
	fn shown_test_picked_tag_stays_beside_the_folder_of_its_name() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("twins", &[("file", b"1\n")]);
		let names = (0..20).map(|number| format!("refs/tags/t{number:02}"));
		let beside = ["v1", "v1.0", "v1.1"].map(|name| format!("refs/tags/{name}"));
		sandbox.with_names(&folder, names.chain(beside));
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(&sandbox, &folder, &mut app);
		shown.cx.simulate_resize(size(px(1200.), px(4000.)));
		shown.click("More/Tags", Modifiers::none());
		// the tag stands right below the last of the others
		shown.click("Tags t19", Modifiers::none());
		shown.cx.simulate_keystrokes("down");
		assert_eq!(shown.picked(), ["refs/tags/v1"]);
		shown.click("More/Tags", Modifiers::none());
		assert_eq!(shown.tree("Tags"), ["v v1", "  v1.0", "  v1.1", "t00", "t01", "t02", "t03", "v1", "Show More (16)"]);
	}

	#[test]
	fn sidebar_test_jj_has_its_own_sections() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.jj_clone();
		sandbox.jj(&folder, &["tag", "set", "v1", "--revision=main"]);
		sandbox.jj(&folder, &["bookmark", "create", "mine", "--revision=@"]);
		let mut app = TestAppContext::single();
		let mut shown = Shown::with_jj(&sandbox, &folder, &mut app);
		let titles = shown.main.read_with(shown.cx, |main, cx| {
			let lines = main.lines(main.ready().expect("open"), cx).into_iter();
			let titles = lines.filter_map(|line| match line {
				Line::Heading(title) => Some(title),
				_ => None,
			});
			titles.collect::<Vec<_>>()
		});
		assert_eq!(titles, ["Workspace", "Bookmarks", "Tags", "Remotes", "Workspaces"]);
		assert_eq!(shown.tree("Bookmarks"), ["main", "mine"]);
		assert_eq!(shown.tree("Tags"), ["v1"]);
		// nothing begins with two clicks, a drag or the keys of git in the rows, and the ones for a name ask first
		let commands = sandbox.entries().len();
		for (row, name) in [("Bookmarks main", "main"), ("Tags v1", "v1")] {
			shown.click(row, Modifiers::none());
			let place = shown.place(row);
			for click_count in 1..=2 {
				let (button, modifiers) = (MouseButton::Left, Modifiers::none());
				shown.cx.simulate_event(MouseDownEvent {
					position: place,
					button,
					click_count,
					modifiers,
					..MouseDownEvent::default()
				});
				shown.cx.simulate_event(MouseUpEvent { position: place, button, click_count, modifiers });
			}
			shown.cx.run_until_parked();
			assert!(shown.picked()[0].ends_with(name));
			// a tag has no other name to get
			for (key, asks) in [("enter", name == "main"), ("backspace", true)] {
				shown.cx.simulate_keystrokes(key);
				shown.cx.run_until_parked();
				assert_eq!(shown.asks(), asks, "{name} {key}");
				shown.cx.simulate_keystrokes("escape");
				shown.cx.run_until_parked();
				shown.click(row, Modifiers::none());
			}
			shown.carry(row, "Workspace Working Copy", Modifiers::none());
			assert_eq!(shown.lit(), Vec::<String>::new());
			shown.drop("Workspace Working Copy", Modifiers::none());
			assert!(!shown.asks(), "{name}");
		}
		assert!(shown.session(|session| !session.is_busy() && session.report.is_none()));
		let wrote = sandbox.entries().split_off(commands).into_iter().filter(|entry| entry.effect == Effect::Writes);
		assert_eq!(wrote.count(), 0);
	}
	#[test]
	fn create_name_test_bookmark_of_jj_is_made_renamed_and_deleted_from_the_keys() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.jj_clone();
		sandbox.jj_commit(&folder, "work");
		let work = sandbox.jj_id(&folder, "@-");
		let mut app = TestAppContext::single();
		let mut shown = Shown::with_jj(&sandbox, &folder, &mut app);
		shown.click("Workspace Working Copy", Modifiers::none());
		shown.cx.simulate_keystrokes("cmd-b");
		assert!(shown.asks());
		shown.cx.simulate_input("fix-#12");
		shown.cx.simulate_keystrokes("enter");
		// the current change has nothing in it yet, so the name is for the one below
		shown.place("Bookmarks fix-#12");
		assert_eq!(sandbox.jj_id(&folder, "bookmarks(exact:\"fix-#12\")"), work);
		shown.click("Bookmarks fix-#12", Modifiers::none());
		shown.cx.simulate_keystrokes("enter");
		shown.cx.simulate_input("topic");
		shown.cx.simulate_keystrokes("enter");
		shown.place("Bookmarks topic");
		// it stays picked under its new name
		assert_eq!(shown.picked(), ["refs/heads/topic"]);
		shown.cx.simulate_keystrokes("backspace");
		assert!(shown.asks());
		shown.cx.simulate_keystrokes("enter");
		shown.until("deleted", |shown| (shown.tree("Bookmarks") == ["main"]).then_some(()));
		shown.click("undo reported", Modifiers::none());
		shown.place("Bookmarks topic");
		assert_eq!(sandbox.jj_id(&folder, "topic"), work);
	}

	#[test]
	fn sidebar_test_bookmark_deleted_in_jj_stays_in_gray_until_its_remote_lost_it_too() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.jj_clone();
		sandbox.jj_commit(&folder, "work");
		sandbox.jj(&folder, &["bookmark", "create", "work", "--revision=@-"]);
		sandbox.jj(&folder, &["git", "push", "--bookmark=work"]);
		sandbox.jj(&folder, &["bookmark", "delete", "work"]);
		let mut app = TestAppContext::single();
		let mut shown = Shown::with_jj(&sandbox, &folder, &mut app);
		assert_eq!(shown.tree("Bookmarks"), ["main", "work"]);
		assert!(!sandbox.on_remote("work").is_empty());
		// it has no history of its own to pick
		shown.click("Bookmarks work", Modifiers::none());
		assert_eq!(shown.picked(), Vec::<String>::new());
		shown.open_menu("Bookmarks work");
		shown.cx.simulate_keystrokes("down enter");
		shown.until("gone", |shown| (shown.tree("Bookmarks") == ["main"]).then_some(()));
		assert_eq!(sandbox.on_remote("work"), "");
	}
}
