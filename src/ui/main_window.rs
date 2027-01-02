mod branches;
mod jj_hint;
#[cfg(feature = "debug-screen")]
pub mod pretend;
mod related;
mod revsets;
mod trees;

#[cfg(test)]
pub use branches::tests::Shown;

use {
	super::{
		AddRemote, ApplyStash, CheckOutRevision, ChooseJj, Commit, CreateNewBranch, CreateNewTag, CreateNewWorktree,
		DiscardAll, DiscardSelected, Fetch, FocusCommit, Gooey, Merge, OpenInTerminal, OpenRepository, PickAll, Pull, Push,
		QuickFetch, QuickMerge, QuickPull, QuickPush, QuickRebase, Rebase, Refresh, RenameBranch, SaveStash, SelectNext,
		SelectPrevious, ShowActivity, ShowHeadBranch, ShowInFinder, ShowUndoList, ShowView, StageAll, Undo, UnstageAll,
		activity_panel::ActivityPanel,
		announcement::Announcement,
		background_fetch::BackgroundFetch,
		branch_menu::BranchMenu,
		browser::{CommitWanted, FileHistoryWanted},
		changeset::Changeset,
		commit_area::Unsent,
		commit_menu::{Chosen, CommitMenu},
		copied::CopiedLine,
		dragged::{Dragged, DropPlace, Target},
		dropping::{Carried, Spot},
		gh_warning::GhWarning,
		git_notice::GitNotice,
		history::{History, RevsetWanted},
		open_menu::OpenMenu,
		question::Question,
		quitting::Quitting,
		related::Related,
		repositories::{
			CloneRepository, CreateRepository, FolderPicker, OpenQuickly, RepositoriesView, ShowRepositories, Wanted,
		},
		repository_settings::RepositorySettings,
		rewrite_view::Way,
		row_menu::{Outline, RowMenu},
		screen::{Screen, ScreenWanted, Topic},
		session::{Deleted, Loaded, NowWaits, Refreshed, Refused, Renamed, Session},
		sidebar::{BranchKind, BranchRow, Mark},
		signatures::Signatures,
		stashes::Stashes,
		tree::TreeKind,
		undo_list::Front,
		updates::Updates,
		working_copy::{Picked, Remember, WorkingCopy},
	},
	crate::{
		command::{BinaryError, LogError, Runner},
		git::{Action, Allowed, FetchFrom, PullFrom},
		jj::{self, Named},
		repository::Folder,
		settings::{Settings, SettingsError, SettingsFile, Ticks},
		vcs::{self, Failure, References, Status, Tool},
	},
	branches::{BranchList, Line},
	gpui::{
		AnyElement, App, AppContext, ClickEvent, ClipboardItem, Context, Div, Entity, EntityId, FocusHandle, FontWeight,
		Hsla, IntoElement, ListSizingBehavior, Modifiers, ModifiersChangedEvent, MouseButton, ParentElement, Pixels,
		Render, RenderOnce, Role, SharedString, Stateful, Styled, Subscription, Task, Text, Window, div, prelude::*, px,
		rgb, size, transparent_black, white,
	},
	gpui_base::{ScrollBounce, TextSelection},
	gpui_component::{
		ActiveTheme, Icon, ResizableState, Sizable, TitleBar, WindowExt,
		button::{Button, ButtonCustomVariant, ButtonVariants},
		h_flex, h_resizable,
		input::{Backspace, Copy, Input},
		menu::PopupMenuItem,
		progress::Progress,
		resizable_panel,
		scroll::ScrollableElement,
		v_flex, v_virtual_list,
	},
	gpui_kit_assets::IconName,
	std::{
		cell::OnceCell,
		collections::{BTreeMap, BTreeSet},
		ffi::{OsStr, OsString},
		iter, mem,
		path::{Path, PathBuf},
		rc::Rc,
		sync::Arc,
	},
	trees::{More, Tree, TreeLine},
};

/// what a button or a row does when it is clicked
type OnClick = Box<dyn Fn(&ClickEvent, &mut Window, &mut App)>;

/// a toolbar button: an icon with its name below
#[derive(IntoElement)]
struct ToolbarButton {
	label: &'static str,
	icon: IconName,
	on_click: Option<OnClick>,
	tooltip: Option<SharedString>,
}

impl ToolbarButton {
	fn new(label: &'static str, icon: IconName, on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static) -> Self {
		Self { label, icon, on_click: Some(Box::new(on_click)), tooltip: None }
	}

	/// a button that does the same as an entry of the menu bar or a key
	fn sends(label: &'static str, icon: IconName, action: Box<dyn gpui::Action>) -> Self {
		Self::new(label, icon, move |_, window, cx| window.dispatch_action(action.boxed_clone(), cx))
	}

	/// a button that is dimmed while it has nothing to do
	fn enabled(self, enabled: bool) -> Self {
		Self { on_click: self.on_click.filter(|_| enabled), ..self }
	}

	/// a button that does something else while option is held, which for most is the same without a question
	fn with_option(
		label: &'static str,
		icon: IconName,
		plain: Box<dyn gpui::Action>,
		option: Box<dyn gpui::Action>,
	) -> Self {
		Self::new(label, icon, move |click, window, cx| {
			let action = match click.modifiers().alt {
				true => &option,
				false => &plain,
			};
			window.dispatch_action(action.boxed_clone(), cx)
		})
	}
}

impl RenderOnce for ToolbarButton {
	fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
		let focus = window.use_keyed_state(self.label, cx, |_, cx| cx.focus_handle()).read(cx).clone();
		// undo rests while it works, and a button that let go of the focus then would send the keyboard back to the
		// start of the bar
		let takes_focus = self.on_click.is_some() || focus.is_focused(window);
		let button = v_flex()
			.id(self.label)
			.debug_selector(|| format!("toolbar {}", self.label))
			.role(Role::Button)
			.aria_label(self.label)
			// tab goes from button to button, and return or space clicks
			// they come after everything else, or all of them would be on the way to the files
			.when(takes_focus, |button| button.track_focus(&focus.tab_index(1).tab_stop(self.on_click.is_some())))
			.border_1()
			.border_color(transparent_black())
			.focus_visible(|button| button.border_color(cx.theme().ring))
			.items_center()
			.justify_center()
			.gap_0p5()
			// as wide as its name, so that the names stand evenly, and never less than that
			.flex_none()
			.px(px(2.))
			.h(px(40.))
			.rounded_md()
			.text_xs()
			.whitespace_nowrap()
			.child(Icon::new(self.icon).small())
			.child(self.label)
			.when_some(self.tooltip, |button, words| button.tooltip(OpenMenu::hint(words)));
		match self.on_click {
			Some(on_click) => button
				.hover(|button| button.bg(Gooey::hovered(cx)))
				// the bar around it moves the window with a press that nobody took, and the window that moves
				// keeps the release, so that a hand that moves a little would click nothing
				.on_mouse_down(MouseButton::Left, |_, window, _| window.prevent_default())
				// the bar would zoom or minimize the window with the second of two quick clicks
				.on_click(move |click, window, cx| {
					cx.stop_propagation();
					on_click(click, window, cx);
				}),
			// a button that the first of two quick clicks dimmed still gets the second one
			None => button.opacity(0.35).cursor_not_allowed().on_click(|_, _, cx| cx.stop_propagation()),
		}
	}
}

/// one line of the sidebar
#[derive(IntoElement)]
struct SidebarRow {
	/// the heading the row stands under, which keeps a branch and a view with the same name apart
	group: &'static str,
	index: usize,
	/// how many folders the row is inside of, for a row of a tree of names
	depth: Option<usize>,
	/// whether the row is a folder that is open, or one that is closed
	open: Option<bool>,
	label: SharedString,
	icon: IconName,
	marks: Vec<Mark>,
	/// what a row has to say for itself, with the words for a hint where the row has none of its own
	sign: Option<(IconName, Option<String>)>,
	/// whether a wheel turns in place of the pill, because the branch is on its way to being checked out
	arrives: bool,
	selected: bool,
	on_click: Option<OnClick>,
	/// the branch, the bookmark or the tag that can be dragged from here
	drags: Option<Dragged>,
	/// what becomes of something that is dropped here
	takes: Option<DropPlace>,
}

impl RenderOnce for SidebarRow {
	fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
		let theme = cx.theme();
		let is_lit = self.takes.as_ref().is_some_and(|takes| takes.outline.is_none() && takes.is_lit(cx));
		let (quiet, around) = match is_lit {
			true => (white(), Hsla::from(rgb(Gooey::SELECTED))),
			false => (theme.muted_foreground, theme.sidebar),
		};
		let is_off = self.takes.as_ref().is_some_and(|takes| takes.refuses(window, cx));
		// a folder has an arrow in front, and a name beside a folder stands in line with it
		let arrow = self.depth.map(|_| {
			let arrow = self.open.map(|is_open| match is_open {
				true => IconName::ChevronDown,
				false => IconName::ChevronRight,
			});
			let arrow = arrow.map(|arrow| Icon::new(arrow).xsmall().text_color(quiet));
			div().flex_none().w(px(12.)).children(arrow)
		});
		h_flex()
			.id((self.group, self.index))
			.debug_selector(|| format!("{} {}", self.group, self.label))
			.role(Role::ListItem)
			.aria_label(self.label.clone())
			.h(px(26.))
			.mx_2()
			.pr_2()
			.pl(px(8. + 14. * self.depth.unwrap_or_default() as f32))
			.gap_1p5()
			.rounded_md()
			.when(self.selected, |row| row.bg(theme.sidebar_foreground.opacity(0.15)))
			.when(!self.selected && self.on_click.is_some(), |row| row.hover(|row| row.bg(Gooey::hovered(cx))))
			.children(arrow)
			.child(Icon::new(self.icon).small().text_color(quiet.opacity(if is_off { 0.5 } else { 1. })))
			.child({
				let label = div().flex_auto().truncate().child(self.label.clone());
				let label = label.when(self.marks.contains(&Mark::Gone) || is_off, |label| label.text_color(quiet));
				label.when(is_off, |label| label.debug_selector(|| format!("pale {}", self.label)))
			})
			.children(Mark::behind(&self.marks, quiet))
			.children(Mark::pill(&self.marks, around).filter(|_| !self.arrives))
			.children(Mark::label(&self.marks, quiet).filter(|_| !self.arrives))
			.children(self.sign.map(|(sign, words)| {
				let sign = div().id("sign").flex_none().child(Icon::new(sign).small().text_color(quiet));
				sign.when_some(words, |sign, words| sign.tooltip(OpenMenu::hint(words)))
			}))
			.when(self.arrives, |row| {
				let wheel = Gooey::wheel().small().color(quiet);
				let name = format!("arrives {}", self.label);
				row.child(div().flex_none().debug_selector(|| name).child(wheel))
			})
			.when_some(self.on_click, |row, on_click| row.on_click(on_click))
			.when_some(self.drags, |row, dragged| {
				row.on_drag(dragged, |dragged, place, window, cx| cx.new(|cx| dragged.held_at(place, window, cx)))
			})
			.map(|row| match self.takes {
				Some(takes) => takes.on(row, cx),
				None => row,
			})
	}
}

/// the views of a repository that the workspace part of the sidebar switches between
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Section {
	WorkingCopy,
	History,
	Stashes,
	Settings,
}

impl Section {
	/// the views that a repository has with a tool, of which the first one shows when it opens, and each has command
	/// and the number of its place as its shortcut
	pub fn views(tool: Tool) -> &'static [Self] {
		match tool {
			Tool::Git => &[Self::WorkingCopy, Self::History, Self::Stashes, Self::Settings],
			Tool::Jj => &[Self::History, Self::WorkingCopy, Self::Settings],
		}
	}

	/// the name in the words of a tool
	pub fn label(self, tool: Tool) -> &'static str {
		match (self, tool) {
			(Self::WorkingCopy, Tool::Git) => "Working Tree",
			(Self::WorkingCopy, Tool::Jj) => "Working Copy",
			(Self::History, _) => "History",
			(Self::Stashes, _) => "Stashes",
			(Self::Settings, _) => "Settings",
		}
	}

	fn icon(self) -> IconName {
		match self {
			Self::WorkingCopy => IconName::Monitor,
			Self::History => IconName::GitCommitHorizontal,
			Self::Stashes => IconName::Archive,
			Self::Settings => IconName::Settings,
		}
	}
}

/// a repository that is open in the window
struct Open {
	session: Entity<Session>,
	working_copy: Entity<WorkingCopy>,
	history: Entity<History>,
	stashes: Entity<Stashes>,
	related: Entity<Related>,
	/// what is picked among the branches and tags of the sidebar, each by its name in full, of which more than one
	/// can only be branches of mine
	branches: Picked<OsString>,
	/// the branches that were made or renamed here, by their names in full, which stay in sight in a long list
	made: BTreeSet<OsString>,
	/// what was picked since its folder was last made short, which stays in sight there too
	were_picked: BTreeSet<OsString>,
	/// what the sidebar lists, made once for each answer of git
	trees: OnceCell<[Tree; 3]>,
	settings: Entity<RepositorySettings>,
	/// whether to ask if jj should be used here
	hints_at_jj: bool,
	/// what shows in place of the view until it is done, which only jj has
	screen: Option<(Screen, Subscription)>,
	/// the ones that i left with my words in them, which are there again when i ask for the same
	left: Vec<(Screen, Subscription)>,
	/// the view that it was left in, where it is put aside
	section: Section,
}

impl Open {
	fn folder(&self, cx: &App) -> PathBuf {
		self.session.read(cx).repository.folder().to_path_buf()
	}
}

/// the main window: toolbar, navigation bar, sidebar and the selected view
pub struct MainWindow {
	runner: Result<Arc<Runner>, LogError>,
	/// missing while the list of repositories is on screen
	open: Option<Loaded<Open>>,
	/// the repositories that were open before, the last one at the end, so that nothing i typed there is lost
	kept: Vec<Open>,
	/// the repository that each submodule was opened from, by their folders
	outer: BTreeMap<PathBuf, PathBuf>,
	/// what was typed for a commit in a repository that has to be opened anew, by the folder it is in now
	drafts: BTreeMap<PathBuf, Unsent>,
	/// missing where the app may run no command at all
	repositories: Option<Entity<RepositoriesView>>,
	section: Section,
	focus: FocusHandle,
	sidebar: BranchList,
	split: Entity<ResizableState>,
	opening: Option<Task<()>>,
	/// the folder that was asked for last, which can be asked for again
	asked: PathBuf,
	/// the tool of what was open before that one
	tool_before: Tool,
	settings: Settings,
	/// shared by the whole app, because a window can be closed and opened again before a slow disk is done
	settings_file: Result<SettingsFile, SettingsError>,
	/// something about the app itself that i should know, such as settings that could not be read or saved
	notice: Option<SettingsError>,
	/// says so while there is no git to run
	git: Entity<GitNotice>,
	/// the title that the window has, which is only set anew when it changes
	title: String,
	/// the name that the undo has in the menu bar and the tool whose views are there, which is only set anew when one
	/// of them changes
	in_menu: Option<(String, Tool)>,
	_escape: Subscription,
}

impl MainWindow {
	pub fn new(
		runner: Result<Arc<Runner>, LogError>,
		settings_file: Result<SettingsFile, SettingsError>,
		folder: Option<PathBuf>,
		window: &mut Window,
		cx: &mut Context<Self>,
	) -> Self {
		let focus = cx.focus_handle();
		focus.focus(window, cx);
		// a view that goes away takes the focus with it, and without any focus no shortcut arrives here
		cx.on_focus_lost(window, |this, window, cx| this.focus.focus(window, cx)).detach();
		let split = cx.new(|_| ResizableState::default());
		// each window has an undo of its own, and the menu names the one of the window in front
		cx.observe_window_activation(window, |this, window, cx| {
			this.in_menu = None;
			DropPlace::set_keys(window.modifiers(), cx);
			// the files, the settings and the folders can have changed while another app was in front
			if window.is_window_active() {
				this.look_again(cx);
			}
			cx.notify();
		})
		.detach();
		// whatever has the keyboard, escape ends what is dragged and does nothing else then
		let escape = cx.intercept_keystrokes(|event, window, cx| {
			if event.keystroke.key == "escape" && cx.stop_active_drag(window) {
				cx.stop_propagation();
			}
		});
		// nothing is left to take back once the window is gone, unless the menu names the undo of another one
		cx.on_release(|_, cx| {
			let front = cx.active_window();
			if front.is_none_or(|front| Gooey::view::<Self>(front, cx).is_none()) {
				cx.set_menus(Gooey::menus("Undo", Tool::default()));
			}
		})
		.detach();
		// with settings that can't be used the app still opens, with fresh ones and a word about it
		let (settings, notice) = match &settings_file {
			Ok(file) => (file.newest(), file.take_damage()),
			Err(error) => (Settings::default(), Some(*error)),
		};
		// the dialogs change a tick the moment it is clicked, and it is written down right then
		cx.set_global(settings.ticks);
		cx.observe_global::<Ticks>(|this, cx| {
			let ticks = *cx.global::<Ticks>();
			if this.settings.ticks != ticks {
				this.change_settings(|settings| settings.ticks = ticks, cx);
			}
		})
		.detach();
		// the preferences and every other window change the same settings
		cx.observe_global::<SettingsFile>(Self::take_settings).detach();
		// settings that can't be read are left alone, and the list then starts empty and is never written
		let listed_in = settings_file.clone().unwrap_or_else(|_| SettingsFile::nowhere());
		let repositories = runner.as_ref().ok().map(|runner| {
			let runner = Arc::clone(runner);
			let repositories = cx.new(|cx| RepositoriesView::new(runner, listed_in, window, cx));
			cx.observe(&repositories, |_, _, cx| cx.notify()).detach();
			cx.subscribe_in(&repositories, window, Self::follow).detach();
			repositories
		});
		let git = runner.as_ref().ok().cloned();
		let git = cx.new(|cx| GitNotice::new(git, window, cx));
		let mut main_window = Self {
			runner,
			open: None,
			kept: Vec::new(),
			outer: BTreeMap::new(),
			drafts: BTreeMap::new(),
			repositories,
			section: Section::WorkingCopy,
			focus,
			sidebar: BranchList::new(cx.focus_handle()),
			split,
			opening: None,
			asked: PathBuf::new(),
			tool_before: Tool::default(),
			settings,
			settings_file,
			notice,
			git,
			title: String::new(),
			in_menu: None,
			_escape: escape,
		};
		// a window that closed can leave settings behind that are not on the disk, and nobody else would say so
		if main_window.notice.is_none() {
			main_window.save_settings(cx);
		}
		match folder {
			Some(folder) => main_window.open(folder, window, cx),
			None => main_window.show_repositories(window, cx),
		}
		main_window
	}

	/// goes on with the settings as they were just changed, here or in another window
	fn take_settings(&mut self, cx: &mut Context<Self>) {
		self.settings = Settings::current(cx);
		let lines_unasked = self.settings.lines_unasked;
		let open = self.ready();
		// one that is put aside comes back as it is, and must not go on without the question
		for open in open.into_iter().chain(&self.kept) {
			open.working_copy.update(cx, |working_copy, _| working_copy.lines_unasked = lines_unasked);
		}
		cx.notify();
	}

	/// makes a change on top of what the settings are by now, shows it in every window at once and writes it down
	/// a change that can't be saved holds until the app quits, and the notice above the content says why
	fn change_settings(&mut self, change: impl FnOnce(&mut Settings), cx: &mut Context<Self>) {
		cx.notify();
		let Ok(file) = &self.settings_file else {
			return change(&mut self.settings);
		};
		let saving = file.edit_everywhere(change, cx);
		self.settings = file.newest();
		cx.spawn(async move |this, cx| {
			let saved = saving.await;
			// the window may be closed by now, and the settings are saved all the same
			this
				.update(cx, |this, cx| {
					// a list that was lost with a damaged file stays said, however much is saved since
					let damaged = this.notice.filter(|notice| matches!(notice, SettingsError::Broken(_)));
					this.notice = saved.err().or(damaged);
					cx.notify();
				})
				.ok();
		})
		.detach();
	}

	/// writes down what is not on the disk yet, and tells every window about it
	fn save_settings(&mut self, cx: &mut Context<Self>) {
		self.change_settings(|_| {}, cx);
	}

	pub fn open(&mut self, folder: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
		let Ok(runner) = &self.runner else {
			return;
		};
		let runner = Arc::clone(runner);
		let allowed = self.settings.allowed.clone();
		let asked = folder.clone();
		self.tool_before = self.tool(cx);
		self.asked.clone_from(&folder);
		self.put_aside(window, cx);
		self.open = Some(Loaded::Loading);
		self.opening = Some(cx.spawn_in(window, async move |this, cx| {
			let repository = cx.background_spawn(async move { vcs::Repository::open(&folder, runner, &allowed).await }).await;
			// the window may have closed while the repository was looked for
			this.update_in(cx, |this, window, cx| this.arrive(repository, &asked, window, cx)).ok();
		}));
		cx.notify();
	}

	/// shows a repository that was asked for by some folder in it, or why there is none to show
	fn arrive(
		&mut self,
		repository: Result<vcs::Repository, Failure>,
		asked: &Path,
		window: &mut Window,
		cx: &mut Context<Self>,
	) {
		let open = repository.map(|repository| {
			let folder = repository.folder().to_path_buf();
			if let Some(repositories) = &self.repositories {
				repositories.update(cx, |view, cx| view.opened(asked, &folder, cx));
			}
			// one that was open before comes back with everything that i left in it
			let mut kept = self.kept.iter();
			let kept = kept.position(|open| open.folder(cx) == folder);
			if let Some(kept) = kept {
				let open = self.kept.remove(kept);
				if open.session.read(cx).repository.tool() == repository.tool() {
					open.session.update(cx, Session::come_back);
					return open;
				}
				// it was made one of the other tool meanwhile, so only what i wrote is left of it
				self.keep_draft(&open, folder.clone(), cx);
			}
			// the file list comes back as it was left: its view, and the folders that were closed
			let view = self.settings.view(&folder);
			let toggled = self.settings.folders.get(&folder).into_iter().flatten();
			let closed = toggled.filter_map(|toggled| toggled.strip_prefix(Self::FILES)).map(String::from).collect();
			// a yes can have been taken back in another window while git was looking
			repository.allow(self.settings.allowed.clone());
			let (section, has_index) = (Section::views(repository.tool())[0], repository.git().is_some());
			let session = cx.new(|cx| Session::new(repository, cx));
			// the sidebar and the navigation bar show what the session knows
			cx.observe(&session, |_, _, cx| cx.notify()).detach();
			cx.subscribe_in(&session, window, |this, session, refused: &Refused, window, cx| {
				// a push goes on after another repository was opened here, whose window this is now
				if this.session() == Some(session) {
					let read = session.downgrade();
					let closed = move |cx: &mut App| {
						read.update(cx, Session::refusal_was_read).ok();
					};
					Question::show_refusal(&refused.0, window, cx, closed)
				}
			})
			.detach();
			cx.subscribe_in(&session, window, |this, session, _: &NowWaits, window, cx| {
				if this.session() == Some(session) {
					// what i write in a sheet or a field is never meant for the files
					let is_writing = window.has_active_dialog(cx) || window.has_focused_input(cx);
					let writing = window.focused(cx).filter(|_| is_writing);
					this.show(Section::WorkingCopy, window, cx);
					if let Some(writing) = writing {
						writing.focus(window, cx);
					}
					return;
				}
				// one that i left shows it when i come back
				let mut kept = this.kept.iter_mut();
				if let Some(open) = kept.find(|open| open.session == *session) {
					open.section = Section::WorkingCopy;
				}
			})
			.detach();
			cx.subscribe(&session, |this, session, _: &Refreshed, _| {
				if let Some(open) = this.open_of(&session) {
					open.trees.take();
				}
			})
			.detach();
			cx.subscribe(&session, |this, session, renamed: &Renamed, cx| this.branch_renamed(&session, renamed, cx))
				.detach();
			cx.subscribe(&session, |this, session, deleted: &Deleted, cx| this.branch_deleted(&session, deleted, cx))
				.detach();
			cx.subscribe_in(&session, window, Self::branch_made).detach();
			session.update(cx, Session::watch);
			self.look_for_jj(&session, cx);
			cx.subscribe_in(&session, window, Self::related_ended).detach();
			let related = cx.new(|cx| Related::new(session.clone(), cx));
			cx.observe(&related, |_, _, cx| cx.notify()).detach();
			Announcement::follow(&session, cx);
			Quitting::follow(&session, cx);
			BackgroundFetch::begin(&session, cx);
			// asked for wherever files or lines show, and shown in the history
			cx.subscribe_in(&session, window, Self::show_wanted).detach();
			cx.subscribe_in(&session, window, Self::show_file_history).detach();
			cx.subscribe_in(&session, window, Self::screen_wanted).detach();
			let lines_unasked = self.settings.lines_unasked;
			// one of jj has no place for it, so it waits until this is one of git again
			let draft = has_index.then(|| self.drafts.remove(&folder)).flatten();
			let working_copy = cx.new(|cx| WorkingCopy::new(session.clone(), view, closed, lines_unasked, window, cx));
			if let Some(draft) = draft {
				let commit_area = working_copy.read(cx).commit_area().cloned();
				if let Some(commit_area) = commit_area {
					commit_area.update(cx, |area, cx| area.take_over(draft, window, cx));
				}
			}
			cx.subscribe(&working_copy, move |this, _, remember: &Remember, cx| this.remember(&folder, remember, cx))
				.detach();
			let history = cx.new(|cx| History::new(session.clone(), window, cx));
			cx.subscribe_in(&history, window, |this, _, wanted: &RevsetWanted, window, cx| {
				this.revset_wanted(wanted, window, cx)
			})
			.detach();
			let stashes = cx.new(|cx| Stashes::new(session.clone(), window, cx));
			let settings = cx.new(|cx| RepositorySettings::new(session.clone(), cx));
			cx.subscribe_in(&settings, window, |this, _, allowed: &Allowed, window, cx| {
				this.allow(allowed.clone(), window, cx)
			})
			.detach();
			Open {
				settings,
				session,
				working_copy,
				history,
				stashes,
				related,
				branches: Picked::default(),
				made: BTreeSet::new(),
				were_picked: BTreeSet::new(),
				trees: OnceCell::new(),
				hints_at_jj: false,
				screen: None,
				left: Vec::new(),
				section,
			}
		});
		let section = open.as_ref().map_or(Section::WorkingCopy, |open| open.section);
		self.open = Some(open.into());
		// the list of repositories had the keyboard, and one that was put aside does not ask for it
		self.bring(section, window, cx);
	}

	/// the heading that the folders of the file list are remembered under, beside the ones of the sidebar
	const FILES: &'static str = "Files/";

	/// writes down how the file list of a repository was left, and that no question about lines is wanted anymore
	fn remember(&mut self, repository: &Path, remember: &Remember, cx: &mut Context<Self>) {
		let change = |settings: &mut Settings| match remember {
			Remember::Folder(folder) => {
				let folder = format!("{}{folder}", Self::FILES);
				settings.toggle(repository, &folder);
			}
			Remember::View(view) => settings.set_view(repository, *view),
			Remember::LinesUnasked => settings.lines_unasked = true,
		};
		self.change_settings(change, cx);
	}

	/// remembers which programs a repository may name from now on, and opens it
	/// without any it is asked about them again
	fn allow(&mut self, asked: Allowed, window: &mut Window, cx: &mut Context<Self>) {
		let folder = asked.folder.clone();
		let change = |settings: &mut Settings| {
			let allowed = &mut settings.allowed;
			allowed.retain(|allowed| allowed.folder != asked.folder);
			if !asked.programs.is_empty() {
				allowed.push(asked);
			}
		};
		self.change_settings(change, cx);
		self.put_aside(window, cx);
		for open in mem::take(&mut self.kept) {
			// git can still be looking into one that goes, which hears of no change anymore once it is gone
			let repository = &open.session.read(cx).repository;
			repository.allow(self.settings.allowed.clone());
			match open.folder(cx) == folder {
				true => self.keep_draft(&open, folder.clone(), cx),
				false => self.kept.push(open),
			}
		}
		self.open(folder, window, cx);
	}

	/// remembers what was typed for a commit until the repository is opened anew
	fn keep_draft(&mut self, open: &Open, folder: PathBuf, cx: &App) {
		if let Some(commit_area) = open.working_copy.read(cx).commit_area() {
			self.drafts.insert(folder, commit_area.read(cx).unsent(cx));
		}
	}

	/// brings a view of the repository on screen and gives it the keyboard
	/// the history is the one of everything again when a branch or a revset was picked before
	fn show(&mut self, section: Section, window: &mut Window, cx: &mut Context<Self>) {
		if let Some(open) = self.ready()
			&& section == Section::History
		{
			open.history.update(cx, |history, cx| {
				if history.is_of_one() {
					history.show_branch(None, window, cx);
				}
			});
		}
		self.bring(section, window, cx);
	}

	/// shows the view that stands at a place in the sidebar, where a tool can have fewer than there are shortcuts
	fn show_view(&mut self, &ShowView(place): &ShowView, window: &mut Window, cx: &mut Context<Self>) {
		if let Some(section) = Section::views(self.tool(cx)).get(place) {
			self.show(*section, window, cx);
		}
	}

	/// brings a view on screen as it was left, and has the others stop reading
	fn bring(&mut self, section: Section, window: &mut Window, cx: &mut Context<Self>) {
		self.section = section;
		if let Some(Loaded::Ready(open)) = &mut self.open {
			open.left.extend(open.screen.take().filter(|(screen, _)| screen.leave(cx)));
		}
		if let Some(open) = self.ready() {
			open.related.update(cx, |related, _| related.picked = None);
			open.history.update(cx, |history, cx| history.set_visible(section == Section::History, window, cx));
			open.stashes.update(cx, |stashes, cx| stashes.set_visible(section == Section::Stashes, window, cx));
			if section == Section::WorkingCopy {
				open.working_copy.update(cx, |working_copy, cx| working_copy.focus_files(window, cx));
			}
		}
		cx.notify();
	}

	/// brings the history of a branch or a tag on screen, which is named in full
	fn show_branch(&mut self, name: &OsStr, window: &mut Window, cx: &mut Context<Self>) {
		if let Some(open) = self.ready() {
			open.history.update(cx, |history, cx| history.show_branch(Some(name), window, cx));
			self.bring(Section::History, window, cx);
		}
	}

	/// brings the history of what is checked out on screen, as a click on the row with the pill does
	fn show_head_branch(&mut self, _: &ShowHeadBranch, window: &mut Window, cx: &mut Context<Self>) {
		if let Some(open) = self.ready() {
			let session = open.session.read(cx);
			let head = session.status.ready().map(|status| &status.head);
			let references = session.references.ready();
			let branches = references.map(|references| BranchRow::local(head, references));
			let mut branches = branches.into_iter().flatten();
			let head = branches.find(|branch| branch.marks.contains(&Mark::Head));
			if let Some(head) = head {
				self.pick(&head, Modifiers::none(), window, cx);
			}
		}
	}

	/// the branch or tag that is selected in the sidebar, which is the one whose history is in sight
	fn picked<'app>(&self, open: &Open, cx: &'app App) -> Option<&'app OsStr> {
		let picked = open.history.read(cx).branch();
		let is_beside = open.related.read(cx).picked.is_some();
		picked.filter(|_| self.section == Section::History && !is_beside)
	}

	/// a commit that was asked for in a blame shows in the history here
	fn show_wanted(
		&mut self,
		session: &Entity<Session>,
		CommitWanted(hash): &CommitWanted,
		window: &mut Window,
		cx: &mut Context<Self>,
	) {
		// the blame can be of a repository that this window has left since
		if let Some(open) = self.ready()
			&& open.session == *session
		{
			// not the way that leaves the history of a branch, because its list can be the one with the commit
			open.history.update(cx, |history, cx| history.show_commit(hash, window, cx));
			self.bring(Section::History, window, cx);
			window.activate_window();
		}
	}

	fn show_file_history(
		&mut self,
		session: &Entity<Session>,
		wanted: &FileHistoryWanted,
		window: &mut Window,
		cx: &mut Context<Self>,
	) {
		// the blame can be of a repository that this window has left since
		if let Some(open) = self.ready()
			&& open.session == *session
		{
			let path = wanted.0.clone();
			open.history.update(cx, |history, cx| history.show_file(path, window, cx));
			self.show(Section::History, window, cx);
		}
	}

	/// keeps the open repository for when i come back to it, and gives up on one that is still being opened
	fn put_aside(&mut self, window: &mut Window, cx: &mut Context<Self>) {
		self.opening = None;
		if let Some(Loaded::Ready(mut open)) = self.open.take() {
			open.section = self.section;
			open.session.update(cx, |session, _| session.leave());
			open.history.update(cx, |history, cx| history.set_visible(false, window, cx));
			open.stashes.update(cx, |stashes, cx| stashes.set_visible(false, window, cx));
			self.kept.push(open);
		}
	}

	/// brings the list of repositories on screen, where the open one is put aside until it is opened again
	fn show_repositories(&mut self, window: &mut Window, cx: &mut Context<Self>) {
		self.put_aside(window, cx);
		if let Some(repositories) = &self.repositories {
			repositories.update(cx, |view, cx| view.show(window, cx));
		}
		cx.notify();
	}

	/// adds folders to the list of repositories, which comes on screen for them unless a question is open, because
	/// that one is about the repository behind it
	pub fn add_folders(&mut self, folders: Vec<PathBuf>, window: &mut Window, cx: &mut Context<Self>) {
		if !window.has_active_dialog(cx) {
			self.show_repositories(window, cx);
		}
		self.ask_repositories(window, cx, |view, _, cx| {
			for folder in folders {
				view.add(folder, cx);
			}
		});
	}

	/// does what the list of repositories asks the window for
	fn follow(&mut self, _: &Entity<RepositoriesView>, wanted: &Wanted, window: &mut Window, cx: &mut Context<Self>) {
		match wanted {
			Wanted::Open(folder) => self.open(folder.clone(), window, cx),
			Wanted::OpenInNewWindow(folder) => {
				let gooey = Gooey { runner: self.runner.clone(), settings_file: self.settings_file.clone() };
				gooey.open_main_window(Some(folder.clone()), cx).detach();
			}
			Wanted::Save => self.save_settings(cx),
		}
	}

	/// has every window go on with what stood in a folder at the place that it was moved to, both as the disk
	/// spells them
	pub fn follow_everywhere(from: &Path, to: &Path, cx: &mut App) {
		for window in cx.windows() {
			if let Some(view) = Gooey::view::<Self>(window, cx) {
				let follows =
					window.update(cx, |_, window, cx| view.update(cx, |this, cx| this.follow_move(from, to, window, cx)));
				// a window that closed in this very moment has nothing to follow
				follows.ok();
			}
		}
	}

	/// opens what stood in a folder that was moved anew at its new place, and what is linked to it where it stands,
	/// with what was typed for the next commit
	fn follow_move(&mut self, from: &Path, to: &Path, window: &mut Window, cx: &mut Context<Self>) {
		// what is kept for it went along, such as the programs that it may run
		if let Ok(file) = &self.settings_file {
			self.settings = file.newest();
		}
		let arrived = |folder: &Path| Folder::carried(folder, from, to);
		// a second move, such as the undo of the first, can come before the repository was opened again
		let place = |folder: PathBuf| arrived(&folder).unwrap_or(folder);
		let drafts = mem::take(&mut self.drafts).into_iter();
		let drafts = drafts.map(|(folder, draft)| (place(folder), draft));
		self.drafts = drafts.collect();
		let outer = mem::take(&mut self.outer).into_iter();
		let outer = outer.map(|(inner, outer)| (place(inner), place(outer)));
		self.outer = outer.collect();
		// a linked worktree beside the folder stays where it is, but what git keeps of it went along
		let reopens = |open: &Open, cx: &App| {
			let folder = open.folder(cx);
			let repository = &open.session.read(cx).repository;
			let is_linked = repository.is_kept_in(from);
			arrived(&folder).or(is_linked.then_some(folder))
		};
		let open = self.ready();
		let reopened = open.and_then(|open| reopens(open, cx));
		if reopened.is_some() {
			self.put_aside(window, cx);
		}
		for open in mem::take(&mut self.kept) {
			match reopens(&open, cx) {
				Some(folder) => self.keep_draft(&open, folder, cx),
				None => self.kept.push(open),
			}
		}
		if let Some(folder) = reopened {
			self.open(folder, window, cx);
		}
	}

	/// asks before git may run the programs that a repository's own config names
	fn permission(&self, asked: &Allowed, cx: &Context<Self>) -> impl IntoElement + use<> {
		let programs = RepositorySettings::named(&asked.programs, cx);
		let allowed = asked.clone();
		let programs = v_flex()
			.id("named-programs")
			.max_h(px(240.))
			.overflow_y_scrollbar()
			.rounded_md()
			.bg(cx.theme().muted)
			.child(programs.p_3().text_sm());
		let allow = Button::new("allow")
			.label("Allow and Open")
			.on_click(cx.listener(move |this, _, window, cx| this.allow(allowed.clone(), window, cx)));
		let words = "This repository's Git settings name programs that Git runs on its own, for example when it compares \
			files. Only allow them if you trust this repository. Gooey won't read anything from it until you decide.";
		Self::instead("Let Git Run These Programs?", words.into(), &asked.folder, Some(programs), [allow], cx)
	}

	/// what stands in the place of a repository that can't be opened yet, with what helps
	/// the last button is the main one
	fn instead(
		title: &'static str,
		words: SharedString,
		folder: &Path,
		beside: Option<impl IntoElement>,
		buttons: impl IntoIterator<Item = Button>,
		cx: &Context<Self>,
	) -> Div {
		let leave = Button::new("refuse")
			.label("Don't Open")
			.on_click(cx.listener(|this, _, window, cx| this.show_repositories(window, cx)));
		let mut buttons = iter::once(leave).chain(buttons).collect::<Vec<_>>();
		let main = buttons.pop().map(Button::primary);
		let question = v_flex()
			.w(px(560.))
			.gap_3()
			.child(div().debug_selector(|| String::from(title)).font_weight(FontWeight::SEMIBOLD).child(title))
			.child(div().debug_selector(|| words.to_string()).child(words.clone()))
			.child(div().text_color(cx.theme().muted_foreground).child(folder.to_string_lossy().into_owned()))
			.children(beside)
			.child(h_flex().gap_2().justify_end().children(buttons).children(main));
		div().size_full().flex().items_center().justify_center().child(question)
	}

	/// what is missing for a repository of jj and how to get it, and nothing for any other reason
	fn lacks(&self, error: &Failure, cx: &Context<Self>) -> Option<AnyElement> {
		if let Failure::NotColocated(root) = error {
			let folder = root.clone();
			let enable = Button::new("colocate")
				.debug_selector(|| String::from("Enable Colocation"))
				.label("Enable Colocation")
				.on_click(cx.listener(move |this, _, window, cx| this.colocate(folder.clone(), window, cx)));
			let words = "This repository has no .git folder, and Gooey needs one. jj can add it. It saves your edits into \
				the current change first.";
			let command = CopiedLine::new("colocate-command", "jj git colocation enable".into());
			let title = "This Repository Isn't Colocated with Git";
			return Some(Self::instead(title, words.into(), root, Some(command), [enable], cx).into_any_element());
		}
		let (words, command) = match error {
			Failure::NoJj(_) => (String::from("Install jj to open it, then click Check Again."), Some("brew install jj")),
			Failure::Jj(error @ BinaryError::TooOld(..)) => {
				(format!("{error}. Update it, then click Check Again."), Some("brew upgrade jj"))
			}
			Failure::Jj(error) => (format!("{error}. Choose another jj, or click Check Again once this one works."), None),
			_ => return None,
		};
		let choose = Button::new("choose-jj")
			.debug_selector(|| String::from("Choose jj"))
			.label("Choose jj\u{2026}")
			.on_click(|_, window, cx| window.dispatch_action(Box::new(ChooseJj), cx));
		let again = Button::new("check-again")
			.debug_selector(|| String::from("Check Again"))
			.label("Check Again")
			.on_click(cx.listener(|this, _, window, cx| this.open(this.asked.clone(), window, cx)));
		let command = command.map(|command| CopiedLine::new("get-jj", command.into()));
		let title = "This Repository Uses Jujutsu";
		Some(Self::instead(title, words.into(), &self.asked, command, [choose, again], cx).into_any_element())
	}

	/// gives a repository of jj the folder of git that the app reads beside it, and opens it then
	fn colocate(&mut self, root: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
		let Ok(runner) = &self.runner else {
			return;
		};
		let (runner, asked, folder) = (Arc::clone(runner), self.asked.clone(), root.clone());
		self.tool_before = self.tool(cx);
		self.open = Some(Loaded::Loading);
		self.opening = Some(cx.spawn_in(window, async move |this, cx| {
			let done = cx.background_spawn(async move { jj::Repository::colocate(&folder, &runner).await }).await;
			this
				.update_in(cx, |this, window, cx| match done {
					Ok(()) => this.open(asked, window, cx),
					Err(error) => {
						this.open = Some(Loaded::Failed(Failure::NotColocated(root)));
						Question::show_refusal(&error, window, cx, |_| {});
						cx.notify();
					}
				})
				.ok();
		}));
		cx.notify();
	}

	fn choose_repository(&mut self, _: &OpenRepository, window: &mut Window, cx: &mut Context<Self>) {
		let view = cx.entity().downgrade();
		FolderPicker::ask("Open", window, cx, move |folder, window, cx| {
			view.update(cx, |this, cx| this.open(folder, window, cx)).ok();
		});
	}

	/// asks the open repository for a change, and does nothing while none is open
	fn act(&self, action: impl Into<vcs::Action>, cx: &mut Context<Self>) {
		if let Some(open) = self.ready() {
			open.session.update(cx, |session, cx| {
				session.act(action, cx);
			});
		}
	}

	fn fetch(&mut self, _: &Fetch, window: &mut Window, cx: &mut Context<Self>) {
		match self.tool(cx) {
			Tool::Git => self.ask(Question::fetch(), window, cx),
			// with one remote there is nothing to ask
			Tool::Jj if self.remotes(cx).len() > 1 => self.ask(Question::fetch_jj(), window, cx),
			Tool::Jj => self.quick_fetch(&QuickFetch, window, cx),
		}
	}

	/// fetches from every remote without a question
	fn quick_fetch(&mut self, _: &QuickFetch, _: &mut Window, cx: &mut Context<Self>) {
		let prunes = cx.global::<Ticks>().prunes;
		match (self.tool(cx), self.remotes(cx).to_vec()) {
			(Tool::Git, _) => self.act(Action::Fetch(FetchFrom { remote: None, prunes }), cx),
			(Tool::Jj, remotes) if remotes.is_empty() => {}
			(Tool::Jj, remotes) => self.act(jj::Action::Fetch(remotes), cx),
		}
	}

	/// git says itself what there is without a remote
	fn can_fetch(&self, cx: &App) -> bool {
		self.ready().is_some() && (self.tool(cx) == Tool::Git || !self.remotes(cx).is_empty())
	}

	/// the remotes of the repository that is open, and none before they are read
	fn remotes<'app>(&self, cx: &'app App) -> &'app [OsString] {
		let references = self.session().and_then(|session| session.read(cx).references.ready());
		references.map(|references| &references.remotes[..]).unwrap_or_default()
	}

	fn pull(&mut self, _: &Pull, window: &mut Window, cx: &mut Context<Self>) {
		if let Some(open) = self.ready()
			&& let Some(references) = open.session.read(cx).references.ready()
		{
			self.ask(Question::pull(references), window, cx);
		}
	}

	/// pulls what the checked-out branch follows, and asks what to pull where it follows nothing
	fn quick_pull(&mut self, _: &QuickPull, window: &mut Window, cx: &mut Context<Self>) {
		if let Some(open) = self.ready()
			&& let Some(references) = open.session.read(cx).references.ready()
			&& references.followed().is_some()
		{
			let pull = Action::Pull(PullFrom { place: None, rebases: cx.global::<Ticks>().rebases });
			Session::begin(&open.session.downgrade(), pull, window, cx);
		} else {
			self.pull(&Pull, window, cx);
		}
	}

	/// git says itself what there is without a remote
	fn can_push(&self, cx: &Context<Self>) -> bool {
		match self.tool(cx) {
			Tool::Git => self.knows_head(cx),
			Tool::Jj => !self.remotes(cx).is_empty(),
		}
	}

	fn push(&mut self, _: &Push, window: &mut Window, cx: &mut Context<Self>) {
		match self.tool(cx) {
			Tool::Git => {
				if let Some(open) = self.ready() {
					Session::ask_to_push(&open.session.downgrade(), window, cx);
				}
			}
			Tool::Jj => self.show_screen(Topic::Push(None), window, cx),
		}
	}

	#[cfg(test)]
	pub fn screen(&self) -> Option<Screen> {
		self.ready()?.screen.as_ref().map(|(screen, _)| screen.clone())
	}

	fn screen_wanted(
		&mut self,
		session: &Entity<Session>,
		ScreenWanted(topic): &ScreenWanted,
		window: &mut Window,
		cx: &mut Context<Self>,
	) {
		// the menu can be of a repository that this window has left since
		if self.session() == Some(session) {
			self.show_screen(topic.clone(), window, cx);
		}
	}

	/// shows what is about to be done in place of the view until that is over
	fn show_screen(&mut self, topic: Topic, window: &mut Window, cx: &mut Context<Self>) {
		let Some(Loaded::Ready(open)) = &mut self.open else {
			return;
		};
		if open.screen.as_ref().is_some_and(|(screen, _)| screen.is_for(&topic, cx)) {
			return;
		}
		open.history.update(cx, |history, cx| history.set_visible(false, window, cx));
		open.left.extend(open.screen.take().filter(|(screen, _)| screen.leave(cx)));
		let session = open.session.clone();
		let left = open.left.iter().position(|(screen, _)| screen.is_for(&topic, cx)).map(|place| open.left.remove(place));
		open.screen = Some(left.unwrap_or_else(|| {
			let screen = Screen::new(topic.clone(), session.clone(), window, cx);
			let closed = screen.on_closed(window, cx, Self::screen_closed);
			(screen, closed)
		}));
		open.related.update(cx, |related, _| related.picked = None);
		if let Some((screen, _)) = &open.screen {
			screen.resume(&topic, window, cx);
		}
		// a file can have been edited since the last look
		session.update(cx, Session::refresh);
		cx.notify();
	}

	/// goes back to the view that was there, while a screen that i left is only let go of
	fn screen_closed(&mut self, closed: EntityId, window: &mut Window, cx: &mut Context<Self>) {
		let all = self.open.iter_mut().filter_map(|open| match open {
			Loaded::Ready(open) => Some(open),
			_ => None,
		});
		// another repository can be in sight by now, with a screen of its own
		for open in all.chain(&mut self.kept) {
			open.left.retain(|(screen, _)| screen.id() != closed);
		}
		for open in &mut self.kept {
			let over = open.screen.take_if(|(screen, _)| screen.id() == closed);
			open.left.extend(over.filter(|(screen, _)| matches!(screen, Screen::Resolve(_)) && screen.leave(cx)));
		}
		// a dialog that is open by now keeps the keyboard
		let asked = window.focused(cx).filter(|_| window.has_active_dialog(cx));
		if let Some(Loaded::Ready(open)) = &mut self.open
			&& let Some((screen, closed_by)) = open.screen.take_if(|(screen, _)| screen.id() == closed)
		{
			// the way back from picks that aren't used yet is no end of them
			if matches!(screen, Screen::Resolve(_)) && screen.leave(cx) {
				open.left.push((screen, closed_by));
				self.bring(self.section, window, cx);
			} else {
				// what was written there is shown right away
				match screen.written(cx) {
					Some(revset) => self.show_revset(&revset, window, cx),
					None => self.bring(self.section, window, cx),
				}
			}
			if let Some(asked) = asked {
				asked.focus(window, cx);
			}
		}
	}

	/// the change that a button of the toolbar is about, which is the one that is selected in the history or else the
	/// current one, and nothing where jj would refuse to rewrite it
	fn rewritten(&self, cx: &App) -> Option<jj::Target> {
		let open = self.ready()?;
		let selected = (self.section == Section::History).then(|| open.history.read(cx).selected_commit()).flatten();
		match selected {
			Some(commit) => {
				let is_mutable = commit.revision.as_ref().is_some_and(|revision| revision.immutable.is_none());
				is_mutable.then(|| CommitMenu::of_change(commit).0)
			}
			None => Some(jj::Target::Current),
		}
	}

	fn quick_push(&mut self, _: &QuickPush, window: &mut Window, cx: &mut Context<Self>) {
		if let Some(open) = self.ready() {
			Session::quick_push(&open.session.downgrade(), window, cx);
		}
	}

	/// asks for a new branch, which starts at what is checked out unless i write something else
	fn create_branch(&mut self, _: &CreateNewBranch, window: &mut Window, cx: &mut Context<Self>) {
		if self.tool(cx) == Tool::Jj {
			return self.create_name(Named::Bookmark(OsString::new()), window, cx);
		}
		if let Some(open) = self.ready() {
			let question = Question::create_branch(&Self::checked_out(open, cx));
			self.ask(question, window, cx);
		}
	}

	/// asks what to check out, starting with the commit that is selected while the history is in sight
	fn check_out_revision(&mut self, _: &CheckOutRevision, window: &mut Window, cx: &mut Context<Self>) {
		if let Some(open) = self.ready() {
			let selected = open.history.read(cx).selected();
			let selected = selected.filter(|_| self.section == Section::History);
			let question = Question::check_out_revision(selected.unwrap_or_default());
			self.ask(question, window, cx);
		}
	}

	fn save_stash(&mut self, _: &SaveStash, window: &mut Window, cx: &mut Context<Self>) {
		if let Some(open) = self.ready()
			&& Stashes::can_save(open.session.read(cx))
		{
			self.ask(Question::save_stash(), window, cx);
		}
	}

	/// asks which stash is brought back, starting with the one that is selected while the stashes are in sight
	fn apply_stash(&mut self, _: &ApplyStash, window: &mut Window, cx: &mut Context<Self>) {
		if let Some(open) = self.ready()
			&& Stashes::can_apply(open.session.read(cx))
		{
			let selected = open.stashes.read(cx).selected();
			let selected = selected.filter(|_| self.section == Section::Stashes);
			let picked = selected.map(String::from);
			Stashes::ask_to_apply(&open.session.downgrade(), picked, window, cx);
		}
	}

	/// whether the files of the working copy are in sight, and not behind a screen that is there for now
	fn shows_files(&self) -> bool {
		self.section == Section::WorkingCopy && self.ready().is_some_and(|open| open.screen.is_none())
	}

	/// commits what is typed and staged, while both are in sight
	fn commit(&mut self, _: &Commit, window: &mut Window, cx: &mut Context<Self>) {
		if let Some(open) = self.ready()
			&& self.shows_files()
		{
			let working_copy = open.working_copy.clone();
			working_copy.update(cx, |working_copy, cx| working_copy.commit(window, cx));
		}
	}

	/// asks before the changes of the picked files are thrown away, while they are the files in sight
	fn discard_selected(&mut self, _: &DiscardSelected, window: &mut Window, cx: &mut Context<Self>) {
		if let Some(open) = self.ready()
			&& self.shows_files()
		{
			let working_copy = open.working_copy.clone();
			working_copy.update(cx, |working_copy, cx| working_copy.discard_picked(window, cx));
		}
	}

	/// picks every file of the working copy, while it is in sight
	fn pick_all(&mut self, _: &PickAll, window: &mut Window, cx: &mut Context<Self>) {
		match self.ready() {
			Some(open) if self.shows_files() => {
				let working_copy = open.working_copy.clone();
				working_copy.update(cx, |working_copy, cx| working_copy.pick_all(window, cx));
			}
			_ => cx.propagate(),
		}
	}

	fn discard_all(&mut self, _: &DiscardAll, window: &mut Window, cx: &mut Context<Self>) {
		if let Some(open) = self.ready() {
			let working_copy = open.working_copy.clone();
			working_copy.update(cx, |working_copy, cx| working_copy.discard_all(window, cx));
		}
	}

	fn focus_commit(&mut self, _: &FocusCommit, window: &mut Window, cx: &mut Context<Self>) {
		if let Some(open) = self.ready() {
			let working_copy = open.working_copy.clone();
			self.show(Section::WorkingCopy, window, cx);
			working_copy.update(cx, |working_copy, cx| working_copy.focus_message(window, cx));
		}
	}

	/// a card for how the last change went, with a way to take it back
	fn report(&self, cx: &Context<Self>) -> Option<impl IntoElement + use<>> {
		let open = self.ready()?;
		let theme = cx.theme();
		let session = open.session.read(cx);
		// a check out that takes long has the whole content area to itself
		if session.covering().is_some() {
			return None;
		}
		let line = |text: String, color: Hsla| {
			// what a hook printed can be long, so the text scrolls inside a line that stays small
			let text = div()
				.id("report-text")
				.min_w_0()
				.max_h(px(120.))
				.overflow_y_scroll()
				.text_color(color)
				.child(Text::new("report".into(), text.into()));
			h_flex()
				.debug_selector(|| String::from("report"))
				// a click on the line must not reach the row below it
				.occlude()
				.min_w_0()
				.max_w(px(640.))
				.px_3()
				.py_1p5()
				.gap_2()
				.rounded_lg()
				.border_1()
				.border_color(theme.border)
				.bg(theme.popover)
				.shadow_md()
				.child(text)
		};
		let report = session.report.as_ref()?;
		let (text, color) = match report {
			Ok(report) => (report.words.clone(), theme.foreground),
			Err(error) => (error.to_string(), theme.danger),
		};
		// the button means the action of this line, and says so when something else was done since
		let undo = report.as_ref().ok().and_then(|report| report.undo.clone());
		let undo = undo.map(|undo| {
			let session = open.session.clone();
			Button::new("undo-reported").debug_selector(|| String::from("undo reported")).label("Undo").small().on_click(
				move |click, window, cx| {
					if click.modifiers().alt {
						return window.dispatch_action(Box::new(ShowUndoList), cx);
					}
					session.update(cx, |session, cx| {
						session.act(undo.clone(), cx);
					});
				},
			)
		});
		let session = open.session.clone();
		let dismiss = Button::new("dismiss-report")
			.label("Dismiss")
			.custom(Gooey::quiet(cx))
			.small()
			.on_click(move |_, _, cx| session.update(cx, Session::dismiss_report));
		Some(line(text, color).children(undo).child(dismiss))
	}

	/// covers the content while a switch or a check out takes long, because the files in it are on the move
	fn checking_out(&self, cx: &Context<Self>) -> Option<impl IntoElement + use<>> {
		let open = self.ready()?;
		let covered = open.session.read(cx).covering()?;
		let (ticket, name) = (covered.ticket, &covered.what);
		let session = open.session.clone();
		let stop = Button::new("stop-check-out")
			.icon(IconName::CircleX)
			.accessibility_label("Stop")
			.custom(Gooey::quiet(cx))
			.small()
			.on_click(move |_, _, cx| session.update(cx, |session, cx| session.cancel_activity(ticket, cx)));
		let bar = Progress::new("checking-out").loading(true).value(100.);
		let theme = cx.theme();
		let named = format!("Checking Out \u{201c}{name}\u{201d}\u{2026}");
		Some(
			v_flex()
				.absolute()
				.inset_0()
				.occlude()
				.items_center()
				.justify_center()
				.gap_2()
				.px_4()
				.bg(theme.background)
				.child(
					div()
						.max_w_full()
						.truncate()
						.text_color(theme.muted_foreground)
						.child(Text::new("checking-out-what".into(), named.into())),
				)
				.child(h_flex().w(px(320.)).max_w_full().gap_2().child(div().flex_1().child(bar)).child(stop)),
		)
	}

	/// what is on screen with the report floating over its bottom edge, so that no row moves when a report comes
	/// or goes
	fn with_report(&self, content: AnyElement, cx: &mut Context<Self>) -> impl IntoElement + use<> {
		let repositories = self.repositories.as_ref();
		// the list of github says in its own place what the warning would say again
		let said = repositories.is_some_and(|view| view.read(cx).says_gh_is_shut(cx));
		let warning = GhWarning::card(cx).filter(|_| self.open.is_some() || !said);
		let cards = repositories.and_then(|view| view.update(cx, |view, cx| view.cards(cx)));
		let report = self.report(cx).map(IntoElement::into_any_element);
		// what stays until i put it away is on top, so that what comes and goes keeps its place
		let reports = warning.into_iter().chain(Updates::card(cx)).chain(cards).chain(report);
		let reports = reports.collect::<Vec<_>>();
		let foot = match (&self.open, self.section) {
			(Some(Loaded::Ready(Open { screen: Some((Screen::Resolve(view), _)), .. })), _) => view.read(cx).foot(cx),
			(Some(Loaded::Ready(open)), Section::WorkingCopy) => open.working_copy.read(cx).foot(cx),
			_ => Pixels::ZERO,
		};
		let report = (!reports.is_empty()).then(|| {
			v_flex().absolute().bottom(foot + px(12.)).left_0().right_0().px_3().gap_2().items_center().children(reports)
		});
		div().relative().size_full().child(content).children(self.checking_out(cx)).children(report)
	}

	/// whether there is anything to read again that does not come by itself, as the list of repositories does
	fn can_refresh(&self, cx: &App) -> bool {
		match (&self.open, &self.repositories) {
			(Some(open), _) => open.ready().is_some(),
			(None, Some(repositories)) => repositories.read(cx).is_github(),
			(None, None) => false,
		}
	}

	/// shows what may have changed while i was in another window
	fn look_again(&self, cx: &mut Context<Self>) {
		match (&self.open, &self.repositories) {
			(Some(Loaded::Ready(open)), _) => open.session.update(cx, |session, cx| {
				session.watch(cx);
				session.look_again(cx);
			}),
			(None, Some(repositories)) => repositories.update(cx, RepositoriesView::refresh),
			_ => {}
		}
	}

	fn refresh(&mut self, _: &Refresh, _: &mut Window, cx: &mut Context<Self>) {
		match (&self.open, &self.repositories) {
			(Some(Loaded::Ready(open)), _) => open.session.update(cx, |session, cx| {
				// the list of allowed signers can have been changed in a terminal
				session.signatures.update(cx, Signatures::forget);
				session.refresh_as_asked(cx);
				session.ask_for_defaults(cx)
			}),
			(None, Some(repositories)) => repositories.update(cx, RepositoriesView::reload),
			_ => {}
		}
	}

	/// lets the list of repositories ask something, whatever is on screen
	fn ask_repositories(
		&self,
		window: &mut Window,
		cx: &mut Context<Self>,
		ask: impl FnOnce(&mut RepositoriesView, &mut Window, &mut Context<RepositoriesView>),
	) {
		if let Some(repositories) = &self.repositories {
			repositories.update(cx, |view, cx| ask(view, window, cx));
		}
	}

	/// how much sooner than the distances between the buttons the search field gives way in a narrow window
	const GIVES_WAY: f32 = 1000.;

	fn toolbar(&self, cx: &Context<Self>) -> impl IntoElement + use<> {
		let open = ToolbarButton::sends("Open", IconName::FolderOpen, Box::new(OpenRepository));
		let refresh = ToolbarButton::sends("Refresh", IconName::RefreshCw, Box::new(Refresh));
		let refresh = refresh.enabled(self.can_refresh(cx));
		let apply_stash = ToolbarButton::sends("Apply Stash", IconName::ArchiveRestore, Box::new(ApplyStash));
		let save_stash = ToolbarButton::sends("Stash", IconName::Archive, Box::new(SaveStash));
		let activity = ToolbarButton::sends("Activity", IconName::ScrollText, Box::new(ShowActivity));
		let undoing = self.undo_button(cx);
		let whole = self.focus.clone();
		let undo = ToolbarButton::new("Undo", IconName::Undo2, move |click, window, cx| {
			match click.modifiers().alt {
				true => window.dispatch_action(Box::new(ShowUndoList), cx),
				// a press leaves the cursor where it is, and from the message of a commit an undo would mean
				// what was typed there, so this one starts at the window
				false => whole.dispatch_action(&Undo, window, cx),
			}
		});
		let undo = ToolbarButton { tooltip: undoing.clone(), ..undo.enabled(undoing.is_some()) };
		let current = self.session().map(Entity::downgrade);
		let new = ToolbarButton::new("New", IconName::Plus, move |click, window, cx| {
			// each press would begin a change, and the second one of a double click is never meant that way
			if let Some(session) = current.as_ref().filter(|_| click.click_count() < 2) {
				Session::begin(session, jj::Action::New(jj::Target::Current), window, cx);
			}
		});
		let (rewritten, current) = (self.rewritten(cx), self.session().map(Entity::downgrade));
		let rewrites = |label, icon, way| {
			let (rewritten, current) = (rewritten.clone(), current.clone());
			let button = ToolbarButton::new(label, icon, move |_, window, cx| {
				if let (Some(change), Some(session)) = (&rewritten, &current) {
					Chosen::Show(Topic::Rewrite(way, change.clone())).follow(session, window, cx);
				}
			});
			button.enabled(self.rewritten(cx).is_some())
		};
		let session = self.ready();
		let session = session.map(|open| open.session.read(cx));
		let has_badge =
			self.section == Section::History && (self.ready()).is_some_and(|open| open.history.read(cx).has_badge());
		// the field searches the history or the stashes, and the other views have nothing yet that it could look
		// through
		let search = match &self.open {
			// behind a screen nobody would see what it finds
			Some(Loaded::Ready(open)) if self.section == Section::History && open.screen.is_none() => {
				let history = open.history.clone();
				let field = Self::in_the_bar(History::search_field(&history, cx), cx);
				// the badge must leave room for what is typed
				let field = field.when(has_badge, |field| field.min_w(px(140.)));
				// the field hands on the key where there is nothing left to delete
				Some(field.on_action(move |_: &Backspace, window, cx| {
					history.update(cx, |history, cx| history.search_messages(window, cx))
				}))
			}
			Some(Loaded::Ready(open)) if self.section == Section::Stashes => {
				Some(Self::in_the_bar(open.stashes.read(cx).search_field(), cx))
			}
			_ => None,
		};
		let joining =
			|label, icon, asks, acts| ToolbarButton::with_option(label, icon, asks, acts).enabled(self.can_join(cx));
		let remote =
			|label, icon, asks, acts| ToolbarButton::with_option(label, icon, asks, acts).enabled(self.ready().is_some());
		let going = |label, icon, action| ToolbarButton::sends(label, icon, action).enabled(self.ready().is_some());
		let finder = going("Finder", IconName::Folder, Box::new(ShowInFinder));
		let terminal = going("Terminal", IconName::SquareTerminal, Box::new(OpenInTerminal));
		let fetch = remote("Fetch", IconName::CloudDownload, Box::new(Fetch), Box::new(QuickFetch));
		let groups = match self.tool(cx) {
			Tool::Git => vec![
				vec![open],
				vec![
					fetch,
					remote("Pull", IconName::ArrowDownToLine, Box::new(Pull), Box::new(QuickPull)),
					remote("Push", IconName::ArrowUpFromLine, Box::new(Push), Box::new(QuickPush)).enabled(self.knows_head(cx)),
				],
				vec![
					apply_stash.enabled(session.is_some_and(Stashes::can_apply)),
					save_stash.enabled(session.is_some_and(Stashes::can_save)),
				],
				vec![
					joining("Merge", IconName::GitMerge, Box::new(Merge), Box::new(QuickMerge)),
					joining("Rebase", IconName::Layers, Box::new(Rebase), Box::new(QuickRebase)),
				],
				vec![finder, terminal, activity, undo],
			],
			Tool::Jj => vec![
				vec![open],
				vec![
					fetch.enabled(self.can_fetch(cx)),
					going("Push", IconName::ArrowUpFromLine, Box::new(Push)).enabled(self.can_push(cx)),
				],
				vec![
					// what goes into the change that it ends is only in sight there
					new.enabled(self.shows_files()),
					rewrites("Split", IconName::Scissors, Way::Split),
					rewrites("Squash", IconName::Combine, Way::Squash),
					going("Rebase", IconName::Layers, Box::new(Rebase)).enabled(self.can_join(cx)),
				],
				vec![finder, terminal, activity, undo],
			],
		};
		let apart = |width| div().w(px(width)).into_any_element();
		let buttons = groups.into_iter().flat_map(|group| {
			let buttons = group.into_iter();
			let buttons = buttons.flat_map(|button| [button.into_any_element(), apart(8.)]);
			iter::once(apart(12.)).chain(buttons)
		});
		TitleBar::new().h(px(52.)).border_b_1().border_color(cx.theme().title_bar_border).child(
			h_flex()
				// the title bar is as wide as what is in it asks for, and with no width of its own the row asks
				// for nothing and takes what the window has
				.w_0()
				.flex_grow_1()
				.pr_2()
				.children(buttons)
				.child(div().flex_1())
				.child(refresh)
				.child(apart(8.))
				.children(search),
		)
	}

	/// the search field at its place in the bar, which gets none of the presses in it
	fn in_the_bar(search: Input, cx: &App) -> Div {
		div()
			.debug_selector(|| String::from("search field"))
			.w(px(300.))
			.min_w(px(120.))
			.flex_shrink(Self::GIVES_WAY)
			// a press in the field is about words, and the bar would move the window with it, or zoom it at the
			// second of two
			.on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
			// taller than any other field, with its words as large as the names in the sidebar
			.child(search.min_h(px(25.5)).text_size(cx.theme().font_size))
	}

	/// what the open repository is worked on with, and git for the list of repositories, as for the app itself
	pub fn tool(&self, cx: &App) -> Tool {
		// the color and the menus stay until the next repository is there, instead of going through the ones of git
		if matches!(self.open, Some(Loaded::Loading)) {
			return self.tool_before;
		}
		self.session().map_or_else(Tool::default, |session| session.read(cx).repository.tool())
	}

	/// the repository that is open here
	pub fn session(&self) -> Option<&Entity<Session>> {
		Some(&self.ready()?.session)
	}

	/// the folder of a repository without the path to it
	pub fn name(session: &Session) -> String {
		let name = session.repository.folder().file_name().unwrap_or_default();
		name.to_string_lossy().into_owned()
	}

	/// what the list of repositories calls it, for where it isn't the one on screen
	pub fn listed_name(session: &Session, cx: &App) -> String {
		Self::name_of(session.repository.folder(), cx)
	}

	/// the same for one that is known by its folder alone, which is all that the list needs of it
	pub fn name_of(folder: &Path, cx: &App) -> String {
		let settings = Settings::current(cx);
		let mut listed = settings.repositories.listed().iter();
		let listed = listed.find(|listed| listed.folder.as_ref() == folder);
		let name = || folder.file_name().unwrap_or_default().to_string_lossy().into_owned();
		listed.map_or_else(name, |listed| listed.name.clone())
	}

	/// what is open, in words, without one for a single file
	fn title(repository: &str, section: Section, tool: Tool, status: Option<&Status>) -> String {
		let view = section.label(tool);
		let details = match (section, status) {
			(Section::WorkingCopy, Some(status)) => {
				let files = Changeset::counted(status.files.len(), "Changed File", "Changed Files");
				format!(" ({} \u{2013} {files})", status.head)
			}
			(Section::Stashes, Some(status)) => {
				format!(" ({})", Changeset::counted(status.stashes, "Stash", "Stashes"))
			}
			_ => String::new(),
		};
		format!("{repository} \u{2013} {view}{details}")
	}

	/// the window has its title in the window menu, in mission control and in the dock
	fn set_title(&mut self, window: &mut Window, cx: &Context<Self>) {
		let title = match &self.open {
			Some(Loaded::Ready(open)) => {
				let session = open.session.read(cx);
				Self::title(&Self::name(session), self.section, session.repository.tool(), session.status.ready())
			}
			Some(_) => String::from("Gooey"),
			None => String::from("Repositories"),
		};
		if self.title != title {
			window.set_window_title(&title);
			self.title = title;
		}
	}

	/// the newest action in the words of the undo menu, and nothing while there is none to take back
	fn undoable<'app>(&self, cx: &'app App) -> Option<&'app str> {
		self.ready()?.session.read(cx).undoing()
	}

	/// what the button for it says that it takes back, and nothing while it can't be clicked
	/// what an undo would take back is not known yet while a change runs, and an action that can't be read has no name
	fn undo_button(&self, cx: &App) -> Option<SharedString> {
		let session = self.ready()?.session.read(cx);
		let title = session.undoing().filter(|_| !session.is_busy())?;
		Some(String::from(format!("Undo {title}").trim_end()).into())
	}

	/// the edit menu names what an undo takes back, unless that is what was typed into the message of a commit
	fn set_undo(&mut self, window: &Window, cx: &mut Context<Self>) {
		Front::follow(self.session(), window, cx);
		if (cx.active_window()).is_some_and(|front| front != window.window_handle()) {
			return;
		}
		let open = self.ready();
		let is_typing = open.is_some_and(|open| {
			open.working_copy.read(cx).is_typing(window, cx)
				|| open.history.read(cx).is_typing(window, cx)
				|| open.screen.as_ref().is_some_and(|(screen, _)| screen.is_typing(window, cx))
		});
		let undoable = self.undoable(cx).filter(|_| !is_typing);
		let in_menu = (format!("Undo {}", undoable.unwrap_or_default()), self.tool(cx));
		if self.in_menu.as_ref() != Some(&in_menu) {
			cx.set_menus(Gooey::menus(in_menu.0.trim_end(), in_menu.1));
			self.in_menu = Some(in_menu);
		}
	}

	fn navigation(&self, cx: &Context<Self>) -> impl IntoElement + use<> {
		let theme = cx.theme();
		// the list of repositories is the top, so nothing stands behind it while it shows
		let open = self.ready();
		let around = open.map(|open| self.around(&open.folder(cx)));
		let around = around.unwrap_or_default().into_iter().map(|outer| {
			let name = outer.file_name().unwrap_or_default().to_string_lossy();
			let id = SharedString::from(outer.to_string_lossy().into_owned());
			Self::step(id, name.into_owned().into(), cx)
				.on_click(cx.listener(move |this, _, window, cx| this.open(outer.clone(), window, cx)))
		});
		let repository = open.map(|open| {
			let session = open.session.read(cx);
			let name = Self::name(session);
			SharedString::from(match session.status.ready() {
				Some(status) => format!("{name} ({})", status.head),
				None => name,
			})
		});
		h_flex()
			.h(px(26.))
			.px_3()
			.gap_2()
			.border_b_1()
			.border_color(theme.border)
			.bg(theme.title_bar)
			.text_sm()
			.child(
				h_flex()
					.id("show-repositories")
					.debug_selector(|| String::from("step repositories"))
					.role(Role::Button)
					.aria_label("Repositories")
					.gap_2()
					.child(Icon::new(IconName::HardDrive).small().text_color(theme.muted_foreground))
					.child("Repositories")
					.on_click(cx.listener(|this, _, window, cx| this.show_repositories(window, cx))),
			)
			.children(around)
			.children(repository.map(|repository| Self::step("repository".into(), repository, cx)))
	}

	/// one repository in the navigation bar, behind an arrow
	fn step(id: SharedString, name: SharedString, cx: &App) -> Stateful<Div> {
		let icon = |icon| Icon::new(icon).small().text_color(cx.theme().muted_foreground);
		h_flex()
			.id(id.clone())
			.debug_selector(|| format!("step {id}"))
			.role(Role::Button)
			.aria_label(name.clone())
			.gap_2()
			.child(icon(IconName::ChevronRight))
			.child(icon(IconName::Folder))
			.child(name)
	}

	pub fn heading(title: &'static str, cx: &App) -> Div {
		let theme = cx.theme();
		// pale, because the names below it are what is read, and in the dark as strong as it takes
		let strength = if theme.is_dark() { 1. } else { 0.6 };
		div()
			.px_4()
			.pt_3()
			.pb_1()
			.text_xs()
			.font_weight(FontWeight::SEMIBOLD)
			.text_color(theme.muted_foreground.opacity(strength))
			.child(title)
	}

	/// one heading of the sidebar, where a click hides the rows below it and brings them back
	fn section(&self, index: usize, title: &'static str, open: &Open, cx: &Context<Self>) -> AnyElement {
		let repository = open.session.read(cx).repository.folder();
		// remembered like a folder, by the heading alone
		let is_open = !self.settings.is_toggled(repository, title);
		let arrow = match is_open {
			true => IconName::ChevronDown,
			false => IconName::ChevronRight,
		};
		let folder = repository.to_path_buf();
		let heading = Self::heading(title, cx)
			.id(index)
			.group(title)
			.flex()
			.items_center()
			.justify_between()
			// the arrow only shows while the pointer is over the heading
			.child(div().invisible().group_hover(title, |arrow| arrow.visible()).child(Icon::new(arrow).xsmall()))
			.on_click(cx.listener(move |this, _, _, cx| this.toggle_folder(&folder, title, cx)))
			.debug_selector(|| format!("heading {title}"));
		let (target, creates, action): (_, _, Box<dyn gpui::Action>) = match title {
			"Branches" => (Some(Target::Branches), "Create New Branch\u{2026}", Box::new(CreateNewBranch)),
			"Bookmarks" => (None, "Create New Bookmark\u{2026}", Box::new(CreateNewBranch)),
			"Tags" => (Some(Target::Tags), "Create New Tag\u{2026}", Box::new(CreateNewTag)),
			Related::WORKTREES => (None, "Add New Worktree\u{2026}", Box::new(CreateNewWorktree)),
			Related::WORKSPACES => (None, "Add New Workspace\u{2026}", Box::new(CreateNewWorktree)),
			"Remotes" => (None, "Add New Remote\u{2026}", Box::new(AddRemote)),
			_ => return heading.into_any_element(),
		};
		// what is dragged in jj goes onto a change, a bookmark or a remote
		let heading = match target.filter(|_| self.tool(cx) == Tool::Git) {
			Some(target) => Self::drop_place(target, open, cx).on(heading, cx),
			None => heading,
		};
		RowMenu::new(heading, title, Outline::Heading, move |menu, _, _| {
			// an entry made with `menu` has its shortcut beside it, which is too much here
			let action = action.boxed_clone();
			let item = PopupMenuItem::new(creates);
			menu.item(item.on_click(move |_, window, cx| window.dispatch_action(action.boxed_clone(), cx)))
		})
		.into_any_element()
	}

	/// a place of the sidebar that something can be dropped on
	fn drop_place(target: Target, open: &Open, cx: &Context<Self>) -> DropPlace {
		let session = open.session.read(cx);
		let outline = (session.repository.tool() == Tool::Jj).then_some(Outline::Round);
		DropPlace { target, outline, rebase_waits: session.rebase_waits(), session: open.session.downgrade() }
	}

	/// one line of the sidebar, as it is drawn
	fn line(&self, index: usize, line: &Line, open: &Open, cx: &Context<Self>) -> AnyElement {
		match line {
			Line::Heading(title) => self.section(index, title, open, cx),
			Line::View(section) => self.view_row(index, *section, open, cx),
			Line::Revset(revset) => self.revset_row(index, revset, open, cx),
			Line::NewRevset => self.new_revset_row(index, open, cx),
			Line::Tree(line) => self.tree_row(index, line, open, cx),
			Line::More(more) => Self::more_row(more, open, cx),
			Line::Related(row) => self.related_row(index, row, open, cx),
		}
	}

	/// the small link below a long list, in line with the names above it
	fn more_row(more: &More, open: &Open, cx: &Context<Self>) -> AnyElement {
		let theme = cx.theme();
		let repository = open.session.read(cx).repository.folder().to_path_buf();
		let (list, is_long) = (more.list.clone(), more.hidden == 0);
		let name = list.clone();
		let toggle = move |this: &mut Self, window: &mut Window, cx: &mut Context<Self>| {
			if is_long {
				this.show_less(&list);
			}
			this.toggle_folder(&repository, &list, cx);
			// the link can go out of sight with the keyboard on it
			this.sidebar.focus.focus(window, cx);
		};
		let pressed = toggle.clone();
		let look =
			ButtonCustomVariant::new(cx).foreground(theme.muted_foreground).hover_foreground(theme.sidebar_foreground);
		let link = Button::new(SharedString::from(name.clone()))
			.debug_selector(|| name)
			.label(more.to_string())
			.custom(look)
			.xsmall()
			.on_click(cx.listener(move |this, _, window, cx| toggle(this, window, cx)));
		h_flex()
			// return belongs to the picked branch everywhere else in the sidebar
			.on_action(cx.listener(move |this, _: &RenameBranch, window, cx| pressed(this, window, cx)))
			.h(px(26.))
			.pl(px(45. + 14. * more.depth as f32))
			.child(link)
			.into_any_element()
	}

	/// a branch, a tag, a remote or a folder of them, by the slashes in the names
	fn tree_row(&self, index: usize, line: &TreeLine, open: &Open, cx: &Context<Self>) -> AnyElement {
		let (title, row, branch) = (line.title, &line.row, &line.branch);
		let session = open.session.read(cx);
		let is_git = session.repository.tool() == Tool::Git;
		let path = format!("{title}/{}", row.path);
		let (icon, is_open, on_click) = match (row.kind, branch) {
			(TreeKind::Folder { is_open }, _) => {
				let repository = session.repository.folder().to_path_buf();
				let folder = path.clone();
				let toggle: OnClick = Box::new(cx.listener(move |this, _, _, cx| this.toggle_folder(&repository, &folder, cx)));
				let icon = match title == "Remotes" && row.depth == 0 {
					true => IconName::Server,
					false => IconName::Folder,
				};
				(icon, Some(is_open), Some(toggle))
			}
			(TreeKind::Name(_), Some(branch)) if let BranchKind::Gone(gone) = &branch.kind => {
				let icon = match gone.name {
					Named::Bookmark(_) => IconName::Bookmark,
					Named::Tag(_) => IconName::Tag,
				};
				(icon, None, None)
			}
			(TreeKind::Name(_), Some(branch)) if !matches!(branch.kind, BranchKind::Server(_)) => {
				// a click shows the history of the branch, and a double click checks one of mine out
				let is_tag = matches!(branch.kind, BranchKind::Tag(_));
				let check_out = branch.checks_out().filter(|_| is_git && !is_tag);
				let picked = branch.clone();
				let session = open.session.downgrade();
				let click: OnClick = Box::new(cx.listener(move |this, click: &ClickEvent, window, cx| {
					let is_double = this.sidebar.clicked_twice(click, &picked.reference);
					this.pick(&picked, click.modifiers(), window, cx);
					if let Some(check_out) = check_out.clone()
						&& is_double
					{
						Session::begin(&session, check_out, window, cx);
					}
				}));
				let icon = match is_tag {
					true => IconName::Tag,
					false if is_git => IconName::GitBranch,
					false => IconName::Bookmark,
				};
				(icon, None, Some(click))
			}
			// a remote that nothing was fetched from has nothing to open and no history to show
			(TreeKind::Name(_), _) => (IconName::Server, None, None),
		};
		let arrives = branch.as_ref().is_some_and(|branch| match &branch.kind {
			BranchKind::Local(name) => session.is_switching_to(name),
			_ => false,
		});
		let spot = branch.as_ref().filter(|_| !is_git);
		let spot = spot.and_then(|branch| Spot::of_row(branch, session.references.ready()?));
		let is_remote = branch.as_ref().is_some_and(|branch| matches!(branch.kind, BranchKind::Server(_)));
		let (drags, takes) = match (is_git, branch.clone(), spot) {
			(true, Some(branch), _) => {
				let drags = !matches!(branch.kind, BranchKind::Server(_) | BranchKind::Commit);
				// by the time of its turn, what is dropped on the checked-out branch would go into another one
				let takes = !session.moves_head() || !branch.marks.contains(&Mark::Head);
				(drags.then(|| Dragged::Row(branch.clone())), takes.then_some(Target::Row(branch)))
			}
			(false, _, Some(spot)) => {
				let session = open.session.downgrade();
				(Some(Dragged::InJj(Carried { spot: spot.clone(), session })), Some(Target::Spot(spot)))
			}
			(false, Some(remote), None) if is_remote => (None, Some(Target::Row(remote))),
			_ => (None, None),
		};
		let sidebar_row = SidebarRow {
			group: title,
			index,
			depth: Some(row.depth),
			open: is_open,
			label: row.label.clone().into(),
			icon,
			marks: line.marks.clone(),
			sign: Mark::sign(&line.marks, session.references.ready().and_then(References::trunk))
				.map(|(sign, words)| (sign, Some(words))),
			arrives,
			selected: (branch.as_ref()).is_some_and(|branch| self.is_picked(&branch.reference, open, cx)),
			on_click,
			drags,
			takes: takes.map(|target| Self::drop_place(target, open, cx)),
		};
		match branch.clone() {
			None => sidebar_row.into_any_element(),
			Some(branch) => self.with_menu(path, sidebar_row, branch, open, cx),
		}
	}

	/// a row with the menu of what it stands for, or of everything that is picked where the row is one of several
	fn with_menu(&self, path: String, drawn: SidebarRow, row: BranchRow, open: &Open, cx: &Context<Self>) -> AnyElement {
		let session = open.session.downgrade();
		let (main, is_picked, is_jj) = (cx.weak_entity(), drawn.selected, self.tool(cx) == Tool::Jj);
		let drawn = div().id(drawn.index).child(drawn);
		// what goes with the row is looked for only now, because the rows are drawn far more often
		RowMenu::new(drawn, path, Outline::Sidebar, move |menu, window, cx| {
			if is_jj {
				return BranchMenu::filled_for_jj(menu, &row, &session, window, cx);
			}
			let several = main.read_with(cx, |main, cx| {
				let open = main.ready().filter(|_| is_picked);
				open.map(|open| main.picked_to_delete(open, cx))
			});
			match several {
				Ok(Some(several)) if several.len() > 1 => BranchMenu::of_several(menu, &several, &session),
				_ => BranchMenu::filled(menu, &row, &session, window, cx),
			}
		})
		.into_any_element()
	}

	/// opens or closes a folder or a whole heading of the sidebar and remembers it for this repository
	fn toggle_folder(&mut self, repository: &Path, folder: &str, cx: &mut Context<Self>) {
		self.sidebar.clicked = None;
		self.change_settings(|settings| settings.toggle(repository, folder), cx);
	}

	/// one of the views of the repository
	fn view_row(&self, index: usize, section: Section, open: &Open, cx: &Context<Self>) -> AnyElement {
		let session = open.session.read(cx);
		let tool = session.repository.tool();
		let takes_changes = section == Section::WorkingCopy && tool == Tool::Git;
		let mark = session.status.ready().and_then(|status| match section {
			// the sign takes the place of the number
			Section::WorkingCopy if session.waits().is_some() || status.has_conflict_in_change() => Some(Mark::Waits),
			Section::WorkingCopy => Some(Mark::Files(status.files.len())),
			Section::Stashes => Some(Mark::Stashes(status.stashes)),
			Section::History | Section::Settings => None,
		});
		let mark = mark.filter(|mark| !matches!(mark, Mark::Files(0) | Mark::Stashes(0)));
		let row = SidebarRow {
			group: "Workspace",
			index,
			depth: None,
			open: None,
			label: section.label(tool).into(),
			icon: section.icon(),
			marks: Vec::from_iter(mark),
			sign: None,
			arrives: false,
			selected: self.section == section
				&& open.screen.is_none()
				&& !self.is_any_revset_lit(open, cx)
				&& self.picked(open, cx).is_none()
				&& open.related.read(cx).picked.is_none(),
			on_click: Some(Box::new(cx.listener(move |this, _, window, cx| this.show(section, window, cx)))),
			drags: None,
			takes: takes_changes.then(|| Self::drop_place(Target::WorkingCopy, open, cx)),
		};
		// the menu for the working copy
		match section == Section::WorkingCopy {
			true => div()
				.id(index)
				.debug_selector(|| String::from("working copy"))
				.child(row)
				.map(|row| {
					RowMenu::new(row, "working-copy-menu", Outline::Sidebar, move |menu, _, _| {
						menu.menu(tool.discards_all(), Box::new(DiscardAll))
					})
				})
				.into_any_element(),
			false => row.into_any_element(),
		}
	}

	fn sidebar(&self, open: &Open, cx: &Context<Self>) -> impl IntoElement + use<> {
		let theme = cx.theme();
		let session = open.session.read(cx);
		// an error must not look like a repository without branches
		let failure = match &session.references {
			Loaded::Failed(error) => Some(error),
			Loaded::Loading | Loaded::Ready(_) => open.related.read(cx).failure.as_ref(),
		};
		let failure = failure.map(|error| div().px_4().pt_3().text_color(theme.danger).child(error.to_string()));
		let lines = self.lines(open, cx);
		let sizes = lines.iter().map(|line| size(px(0.), line.height()));
		let sizes = Rc::new(sizes.collect::<Vec<_>>());
		let lines = v_virtual_list(cx.entity(), "lines", sizes, move |this, shown, _, cx| {
			let Some(open) = this.ready() else {
				return Vec::new();
			};
			let lines = lines.iter().enumerate();
			let lines = lines.skip(shown.start).take(shown.len());
			let lines = lines.map(|(index, line)| this.line(index, line, open, cx));
			lines.map(|line| div().w_full().child(line)).collect()
		});
		let refreshing = self.repositories.as_ref().and_then(|view| view.read(cx).refreshing(cx));
		// what goes on stays in sight at the bottom, whatever the list above is scrolled to
		v_flex()
			.size_full()
			.bg(theme.sidebar)
			.text_color(theme.sidebar_foreground)
			.border_r_1()
			.border_color(theme.sidebar_border)
			.child(
				v_flex()
					.id("sidebar")
					.debug_selector(|| String::from("sidebar"))
					.key_context("Sidebar")
					.track_focus(&self.sidebar.focus)
					.on_action(cx.listener(|this, _: &SelectNext, window, cx| this.pick_neighbor(true, window, cx)))
					.on_action(cx.listener(|this, _: &SelectPrevious, window, cx| this.pick_neighbor(false, window, cx)))
					.on_action(cx.listener(Self::rename_branch))
					.on_action(cx.listener(Self::delete_branches))
					.flex_1()
					.min_h_0()
					.on_drag_move(cx.listener(Self::scroll_at_edge))
					.on_drag_move(DropPlace::moved)
					.child(
						// as tall as its lines, or as the room that there is for them
						ScrollBounce::new(
							"bounce",
							&self.sidebar.scroll,
							lines
								.with_sizing_behavior(ListSizingBehavior::Infer)
								.h_auto()
								.min_h_0()
								.pb_3()
								.track_scroll(&self.sidebar.scroll),
						),
					)
					.children(failure)
					// last, because it lies on top of the rows
					.vertical_scrollbar(&self.sidebar.scroll),
			)
			.child(ActivityPanel::new(Some(open.session.clone()), refreshing))
	}

	fn content(&self, open: &Open) -> AnyElement {
		if let Some((screen, _)) = &open.screen {
			return screen.element();
		}
		match self.section {
			Section::WorkingCopy => open.working_copy.clone().into_any_element(),
			Section::History => open.history.clone().into_any_element(),
			Section::Stashes => open.stashes.clone().into_any_element(),
			Section::Settings => open.settings.clone().into_any_element(),
		}
	}

	fn message(text: String, cx: &Context<Self>) -> impl IntoElement + use<> {
		div()
			.size_full()
			.flex()
			.items_center()
			.justify_center()
			.text_color(cx.theme().muted_foreground)
			.child(Text::new("message".into(), text.into()))
	}
}

impl Render for MainWindow {
	fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
		self.set_title(window, cx);
		self.set_undo(window, cx);
		let is_undoable = self.undoable(cx).is_some();
		let is_git = self.tool(cx) == Tool::Git;
		let can_fetch = self.can_fetch(cx);
		let body = match (&self.runner, &self.open) {
			(Err(error), _) => {
				Self::message(format!("{error}. Gooey doesn't run Git without its activity log"), cx).into_any_element()
			}
			(Ok(_), None) => {
				let repositories = self.repositories.clone().map(Entity::into_any_element);
				self.with_report(repositories.unwrap_or_else(|| div().into_any_element()), cx).into_any_element()
			}
			(Ok(_), Some(Loaded::Loading)) => Self::message(String::from("Opening…"), cx).into_any_element(),
			(Ok(_), Some(Loaded::Failed(Failure::NamesPrograms(asked)))) => {
				self.with_report(self.permission(asked, cx).into_any_element(), cx).into_any_element()
			}
			(Ok(_), Some(Loaded::Failed(error))) => {
				let content = self
					.lacks(error, cx)
					.unwrap_or_else(|| Self::message(format!("Couldn't open this folder: {error}"), cx).into_any_element());
				self.with_report(content, cx).into_any_element()
			}
			(Ok(_), Some(Loaded::Ready(open))) if let Some(asked) = open.session.read(cx).asks_for() => {
				self.with_report(self.permission(asked, cx).into_any_element(), cx).into_any_element()
			}
			(Ok(_), Some(Loaded::Ready(open))) => h_resizable("main")
				.with_state(&self.split)
				.child(resizable_panel().size(px(220.)).size_range(px(160.)..px(420.)).child(self.sidebar(open, cx)))
				.child(resizable_panel().child(self.with_report(self.below_the_hint(open, cx), cx)))
				.into_any_element(),
		};
		let theme = cx.theme();
		v_flex()
			.size_full()
			.track_focus(&self.focus)
			// a key that is held changes the button that stages everything and what a drop does, with the words under
			// the pointer, also while it rests, and the window hears of it only on the way to what has the focus, which
			// always leads through here but for a dialog, which covers them
			.on_modifiers_changed(cx.listener(|_, event: &ModifiersChangedEvent, _, cx| {
				DropPlace::set_keys(event.modifiers, cx);
				cx.notify();
			}))
			// the library cuts the spaces at both ends, too, and those of a line of code belong to it
			.on_action(|_: &Copy, window, cx| {
				let text = TextSelection::selected_text(window, cx);
				let text = text.trim_matches('\n');
				match text.is_empty() {
					true => cx.propagate(),
					false => cx.write_to_clipboard(ClipboardItem::new_string(String::from(text))),
				}
			})
			.on_action(cx.listener(Self::choose_repository))
			.on_action(cx.listener(|this, _: &ShowRepositories, window, cx| this.show_repositories(window, cx)))
			.on_action(cx.listener(|this, _: &OpenQuickly, window, cx| {
				this.ask_repositories(window, cx, RepositoriesView::open_quickly)
			}))
			.on_action(cx.listener(|this, _: &CloneRepository, window, cx| {
				this.ask_repositories(window, cx, |view, window, cx| view.ask_to_clone("", window, cx))
			}))
			.on_action(cx.listener(|this, _: &CreateRepository, window, cx| {
				this.ask_repositories(window, cx, RepositoriesView::ask_to_create)
			}))
			.when(self.can_refresh(cx), |window| window.on_action(cx.listener(Self::refresh)))
			// the shortcuts and menu items of a repository arrive here, wherever in the window the keyboard is
			// without it the item of the menu is gray
			.when(is_undoable, |window| {
				window.on_action(cx.listener(|this, _: &Undo, _, cx| {
					if let Some(session) = this.session().cloned() {
						session.update(cx, Session::undo);
					}
				}))
			})
			.when(self.ready().is_some(), |window| {
				window.on_action(cx.listener(Self::show_in_finder)).on_action(cx.listener(Self::open_in_terminal))
			})
			// what only git has, whose menu items are gray in a repository of jj, where its shortcuts do nothing
			.when(is_git && self.can_join(cx), |window| {
				window
					.on_action(cx.listener(Self::merge))
					.on_action(cx.listener(Self::quick_merge))
					.on_action(cx.listener(Self::quick_rebase))
			})
			.when(self.can_join(cx), |window| window.on_action(cx.listener(Self::rebase)))
			.when(self.can_push(cx), |window| window.on_action(cx.listener(Self::push)))
			.when(is_git && self.ready().is_some(), |window| {
				window
					.on_action(cx.listener(Self::pull))
					.on_action(cx.listener(Self::quick_pull))
					.on_action(cx.listener(Self::quick_push))
					.on_action(cx.listener(Self::publish_tag))
			})
			.when(self.ready().is_some(), |window| {
				window
					.on_action(cx.listener(Self::create_worktree))
					.on_action(cx.listener(Self::create_tag))
					.on_action(cx.listener(Self::add_remote))
					.on_action(cx.listener(Self::discard_selected))
					.on_action(cx.listener(Self::discard_all))
			})
			.when(is_git, |window| {
				window
					.on_action(cx.listener(|this, _: &StageAll, _, cx| this.act(Action::StageAll, cx)))
					.on_action(cx.listener(|this, _: &UnstageAll, _, cx| this.act(Action::UnstageAll, cx)))
					.on_action(cx.listener(Self::check_out_revision))
					.on_action(cx.listener(Self::save_stash))
					.on_action(cx.listener(Self::apply_stash))
					.on_action(cx.listener(Self::show_head_branch))
			})
			.on_action(cx.listener(Self::create_branch))
			.when(can_fetch, |window| window.on_action(cx.listener(Self::fetch)).on_action(cx.listener(Self::quick_fetch)))
			.on_action(cx.listener(Self::commit))
			.on_action(cx.listener(Self::focus_commit))
			.on_action(cx.listener(Self::pick_all))
			.on_action(cx.listener(Self::show_view))
			.bg(theme.background)
			.text_color(theme.foreground)
			.child(self.toolbar(cx))
			.child(self.navigation(cx))
			.children(self.notice.map(|notice| {
				div().px_3().py_1().border_b_1().border_color(theme.border).text_color(theme.danger).child(notice.to_string())
			}))
			.children(Quitting::notice(cx))
			.child(self.git.clone())
			.child(div().flex_1().min_h_0().child(body))
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{CommitWanted, CreateNewBranch, Loaded, MainWindow, Open, Section, Session, Signatures, ToolbarButton},
		crate::{
			command::{Effect, Standing},
			git::{
				Action, Allowed, Done, Hooks, MergeCommit, NamedProgram, NewBranch, PullFrom, PushTo, Repository, SignOff,
			},
			repository::{Folder, Move, Repositories},
			sandbox::Sandbox,
			settings::{FileView, Settings, SettingsError, SettingsFile, Ticks, UndoKept},
			ui::{
				CreateNewTag, Fetch, FocusCommit, Gooey, OpenRepository, Pull, Push, Refresh, ShowPreferences, Undo,
				UndoWindow,
				activity_panel::ActivityPanel,
				announcement::Announcement,
				browser::{BlameWindow, FileHistoryWanted},
				commit_area::CommitArea,
				history::History,
				main_window::Shown,
				preferences::Preferences,
				question::Question,
				repositories::Wanted,
				session::{Finished, Refreshed},
			},
			vcs::{Failure, Head, Signature, Status, Tool},
		},
		gpui::{
			AnyWindowHandle, App, AppContext, Bounds, ClipboardItem, Context, Entity, FocusHandle, InteractiveElement,
			IntoElement, KeyUpEvent, Keystroke, MenuItem, Modifiers, MouseButton, MouseDownEvent, MouseUpEvent,
			OperatingSystem, OwnedMenuItem, ParentElement, Pixels, Point, Render, StatefulInteractiveElement, Styled,
			SystemNotificationResponse, TestAppContext, TestDispatcher, VisualTestContext, WeakEntity, Window, div, point,
			px, size,
		},
		gpui_base::TextSelection,
		gpui_component::{
			Root, WindowExt,
			input::{Input, InputState},
		},
		gpui_kit_assets::IconName,
		smol::channel,
		std::{
			any::TypeId,
			cell::{Cell, RefCell},
			collections::BTreeSet,
			ffi::{OsStr, OsString},
			fs::{self, OpenOptions, Permissions},
			io::ErrorKind,
			net::TcpListener,
			os::unix::fs::{PermissionsExt, symlink},
			path::{Path, PathBuf},
			process::Command,
			rc::Rc,
			sync::Arc,
			thread,
			time::{Duration, Instant},
		},
	};

	impl MainWindow {
		const REPOSITORY: &'static str = "/repository";

		/// the app as it starts, where the seed decides which of the things that wait in the background runs first
		fn started(sandbox: &Sandbox, file: &Path, seed: u64) -> (Gooey, TestAppContext) {
			let cx = TestAppContext::build(TestDispatcher::new(seed), None);
			let gooey =
				Gooey { runner: Ok(Arc::clone(sandbox.runner())), settings_file: SettingsFile::open(file.to_path_buf()) };
			cx.update(|cx| {
				gpui_component::init(cx);
				gooey.save_when_quitting(cx);
			});
			(gooey, cx)
		}

		fn shown(gooey: &Gooey, cx: &mut VisualTestContext) -> Entity<Self> {
			let Gooey { runner, settings_file } = gooey.clone();
			cx.update(|window, cx| cx.new(|cx| Self::new(runner, settings_file, None, window, cx)))
		}

		/// the app with a repository open, once git has said what is in it
		fn opened(sandbox: &Sandbox, folder: &Path, app: &mut TestAppContext) -> (Entity<Self>, VisualTestContext) {
			app.update(|cx| {
				gpui_component::init(cx);
				// without a name nothing is shown to the system
				cx.set_app_identity("test", "Gooey");
				cx.bind_keys(Gooey::keys());
			});
			let runner = Ok(Arc::clone(sandbox.runner()));
			let settings = SettingsFile::open(sandbox.root().join("settings.json"));
			let folder = folder.to_path_buf();
			let mut opened = None;
			let (_, cx) = app.add_window_view(|window, cx| {
				let main = cx.new(|cx| Self::new(runner, settings, Some(folder), window, cx));
				opened = Some(main.clone());
				Root::new(main, window, cx)
			});
			let opened = opened.expect("the view is made with the window");
			let mut cx = cx.clone();
			Self::until_status(&opened, &mut cx, |_| true);
			(opened, cx)
		}

		/// lets the app work until something is so in the status that it shows and no change is running
		fn until_status(window: &Entity<Self>, cx: &mut VisualTestContext, is_so: impl Fn(&Status) -> bool) {
			Self::waits_until(window, cx, |open, cx| {
				let session = open.session.read(cx);
				!session.is_busy() && session.status.ready().is_some_and(&is_so)
			});
		}

		/// lets the app work until a dialog is open
		fn until_asked(window: &Entity<Self>, cx: &mut VisualTestContext) {
			let began = Instant::now();
			while !window.update_in(cx, |_, window, cx| window.has_active_dialog(cx)) {
				assert!(began.elapsed() < Duration::from_secs(20), "nothing was asked");
				cx.run_until_parked();
				thread::sleep(Duration::from_millis(5));
			}
			cx.run_until_parked();
		}

		/// where a row is in the view of the stashes, once it is drawn
		fn row_of_stashes(row: &'static str, cx: &mut VisualTestContext) -> Point<Pixels> {
			cx.simulate_keystrokes("cmd-3");
			let began = Instant::now();
			loop {
				cx.run_until_parked();
				if let Some(row) = cx.debug_bounds(row) {
					return row.center();
				}
				assert!(began.elapsed() < Duration::from_secs(20), "no {row}");
				thread::sleep(Duration::from_millis(5));
			}
		}

		/// takes hold of a row in the view of the stashes and holds it over the working copy, at the place it returns
		fn hold_over_working_copy(row: &'static str, cx: &mut VisualTestContext) -> Point<Pixels> {
			let held = Self::row_of_stashes(row, cx);
			let target = cx.debug_bounds("working copy").expect("a row").center();
			cx.simulate_mouse_down(held, MouseButton::Left, Modifiers::none());
			cx.simulate_mouse_move(target, MouseButton::Left, Modifiers::none());
			cx.simulate_mouse_move(target, MouseButton::Left, Modifiers::none());
			target
		}

		/// presses the keys for an undo as soon as there is one, and lets the app work until it says that this was
		/// taken back
		fn undo(window: &Entity<Self>, cx: &mut VisualTestContext, title: &str) {
			let began = Instant::now();
			while !cx.update(|window, cx| window.is_action_available(&Undo, cx)) {
				assert!(began.elapsed() < Duration::from_secs(20), "no undo");
				cx.run_until_parked();
				thread::sleep(Duration::from_millis(5));
			}
			cx.simulate_keystrokes("cmd-z");
			let undone = format!("Undone: {title}");
			Self::until_status(window, cx, |_| true);
			while window.read_with(cx, Self::card).0 != undone {
				let card = window.read_with(cx, Self::card);
				assert!(began.elapsed() < Duration::from_secs(20), "{card:?}");
				Self::until_status(window, cx, |_| true);
			}
		}

		/// leaves a repository while git is asked something for a question about it, with what lets git answer
		fn left_with_a_question(
			main: &Entity<Self>,
			shown: &Path,
			refusal: Option<Failure>,
			cx: &mut VisualTestContext,
		) -> (WeakEntity<Session>, channel::Sender<()>) {
			let session = main.read_with(cx, |main, _| main.session().map(Entity::downgrade));
			let session = session.expect("open");
			let (goes_on, waits) = channel::unbounded::<()>();
			let look = move |_: Repository| async move {
				waits.recv().await.ok();
				refusal.map_or(Ok(()), Err)
			};
			let asked = session.clone();
			let then = move |(), window: &mut Window, cx: &mut App| Session::ask(&asked, Question::fetch(), window, cx);
			cx.update(|window, cx| Session::look(&session, "Fetch", window, cx, look, then));
			main.update_in(cx, |main, window, cx| main.open(shown.to_path_buf(), window, cx));
			Self::until(main, cx, |main, cx| main.is_open(shown, cx));
			(session, goes_on)
		}

		/// a repository where a reset, a rebase, a pull or a push of what is checked out has a question
		fn with_a_question(sandbox: &Sandbox, asked: &str) -> PathBuf {
			let (left, _) = sandbox.with_remote("left");
			sandbox.git(&left, &["branch", "other"]);
			sandbox.git(&left, &["checkout", "--quiet", "-b", "topic"]);
			sandbox.commit(&left, "mine", "nobody else has this\n");
			sandbox.git(&left, &["checkout", "--quiet", "other"]);
			sandbox.commit(&left, "beside", "1\n");
			sandbox.git(&left, &["checkout", "--quiet", "main"]);
			sandbox.commit(&left, "shared", "1\n");
			sandbox.git(&left, &["push", "--quiet", "origin", "main"]);
			match asked {
				"Pull" => fs::write(left.join("untouched"), "changed\n").expect("written"),
				"Push" => {
					sandbox.git(&left, &["checkout", "--quiet", "--no-track", "-b", "fresh"]);
				}
				_ => {}
			}
			left
		}

		fn begin_with_a_question(&self, asked: &str, window: &mut Window, cx: &mut App) {
			let session = self.session().expect("open").downgrade();
			match asked {
				"Reset" => {
					Session::reset(&session, OsString::from("HEAD~1"), true, window, cx);
				}
				"Rebase" => {
					let onto = OsString::from("refs/heads/other");
					Session::rebase(&session, onto, window, cx);
				}
				"Pull" => {
					let pull = PullFrom { place: Some(PushTo::main().place), rebases: true };
					Session::begin(&session, Action::Pull(pull), window, cx);
				}
				_ => Session::quick_push(&session, window, cx),
			}
		}

		/// what git says to a commit that a hook turns down
		fn refused(sandbox: &Sandbox, folder: &Path) -> Failure {
			Sandbox::with_hook(folder, "pre-commit", "exit 1");
			fs::write(folder.join("file"), "2\n").expect("written");
			sandbox.git(folder, &["add", "file"]);
			let commit = Action::Commit(String::from("no"), SignOff::No, Hooks::Run);
			let refused = sandbox.apply(folder, commit);
			let refused = refused.expect_err("the hook says no");
			assert!(refused.is_from_tool(), "{refused:?}");
			refused
		}

		/// lets everything go on that is still on its way, for longer than git takes for an answer
		pub fn waits_a_moment(cx: &mut VisualTestContext) {
			for _ in 0..30 {
				thread::sleep(Duration::from_millis(20));
				cx.run_until_parked();
			}
		}

		/// what the card says about the last change, and whether it has an undo button
		fn card(&self, cx: &App) -> (String, bool) {
			let open = self.open.as_ref().and_then(Loaded::ready).expect("open");
			match &open.session.read(cx).report {
				Some(Ok(report)) => (report.words.clone(), report.undo.is_some()),
				Some(Err(error)) => (error.to_string(), false),
				None => (String::new(), false),
			}
		}

		/// waits for what git answers in its own time about the repository that is open
		fn waits_until(window: &Entity<Self>, cx: &mut VisualTestContext, is_there: impl Fn(&Open, &App) -> bool) {
			Self::until(window, cx, |window, cx| {
				let open = window.open.as_ref().and_then(Loaded::ready);
				open.is_some_and(|open| is_there(open, cx))
			});
		}

		/// the first window of the app, once git has said what is in its repository
		fn first_window(gooey: &Gooey, folder: &Path, cx: &mut TestAppContext) -> AnyWindowHandle {
			cx.update(|cx| gooey.show_window(Some(folder.to_path_buf()), cx));
			let began = Instant::now();
			loop {
				cx.run_until_parked();
				let window = cx.windows()[0];
				let is_open = cx.update(|cx| {
					let view = Gooey::view::<Self>(window, cx).expect("a window to work in");
					view.read(cx).session().is_some()
				});
				if is_open {
					return window;
				}
				assert!(began.elapsed() < Duration::from_secs(60), "never open");
				thread::sleep(Duration::from_millis(5));
			}
		}

		fn click(&mut self, folder: &str, cx: &mut Context<Self>) {
			self.toggle_folder(Path::new(Self::REPOSITORY), folder, cx);
		}
	}

	impl Settings {
		/// what a fresh start of the app finds on the disk
		fn toggled_in(file: &Path) -> Vec<String> {
			let settings = Self::load(file).expect("readable settings");
			let toggled = settings.folders.get(Path::new(MainWindow::REPOSITORY));
			toggled.into_iter().flatten().cloned().collect()
		}
	}

	#[test]
	fn take_settings_test_change_in_one_window_holds_in_every_other_and_neither_loses_one() {
		let sandbox = Sandbox::new();
		let file = sandbox.root().join("settings.json");
		let (gooey, mut cx) = MainWindow::started(&sandbox, &file, 0);
		let cx = cx.add_empty_window();
		let windows = [(); 2].map(|()| MainWindow::shown(&gooey, cx));
		let preferences = cx.update(|window, cx| Preferences::new(gooey.clone(), window, cx));
		for (window, folder) in windows.iter().zip(["one", "two"]) {
			window.update(cx, |window, cx| window.click(folder, cx));
			cx.run_until_parked();
		}
		assert_eq!(Settings::toggled_in(&file), ["one", "two"]);
		preferences.update(cx, |preferences, cx| preferences.change(|settings| settings.lines_unasked = true, cx));
		cx.run_until_parked();
		for window in &windows {
			window.read_with(cx, |window, _| assert!(window.settings.lines_unasked));
		}
		assert_eq!(Settings::toggled_in(&file), ["one", "two"]);
		let saved = Settings::load(&file).expect("readable settings");
		assert!(saved.lines_unasked);
	}

	#[test]
	fn take_settings_test_working_copy_that_is_open_asks_again_once_the_preferences_say_so() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("asks", &[("file", b"1\n")]);
		let (gooey, mut cx) = MainWindow::started(&sandbox, &sandbox.root().join("file"), 0);
		let file = gooey.settings_file.clone().expect("settings");
		file.edit(|settings| settings.lines_unasked = true);
		let window = MainWindow::first_window(&gooey, &folder, &mut cx);
		let unasked = |cx: &mut TestAppContext| {
			cx.update(|cx| {
				let view = Gooey::view::<MainWindow>(window, cx).expect("a window to work in");
				let open = view.read(cx).open.as_ref().and_then(Loaded::ready);
				open.map(|open| open.working_copy.read(cx).lines_unasked)
			})
		};
		assert_eq!(unasked(&mut cx), Some(true));
		file.edit(|settings| settings.lines_unasked = false);
		cx.update(|cx| cx.set_global(file));
		cx.run_until_parked();
		assert_eq!(unasked(&mut cx), Some(false));
	}

	#[test]
	fn view_test_preferences_are_no_window_to_work_in() {
		let sandbox = Sandbox::new();
		let (gooey, mut cx) = MainWindow::started(&sandbox, &sandbox.root().join("file"), 0);
		cx.update(|cx| Preferences::open(&gooey, cx));
		cx.run_until_parked();
		let is_main = |cx: &mut TestAppContext| {
			let windows = cx.windows().into_iter();
			let windows = windows.map(|window| cx.update(|cx| Gooey::view::<MainWindow>(window, cx).is_some()));
			windows.collect::<Vec<_>>()
		};
		assert_eq!(is_main(&mut cx), [false]);
		cx.update(|cx| gooey.show_window(None, cx));
		cx.run_until_parked();
		assert_eq!(is_main(&mut cx), [false, true]);
	}

	#[test]
	fn open_windows_when_asked_test_key_in_the_window_that_it_looks_for_opens_no_second_one() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("pressed", &[("file", b"1\n")]);
		let (gooey, mut cx) = MainWindow::started(&sandbox, &sandbox.root().join("file"), 0);
		cx.update(|cx| gooey.open_windows_when_asked(cx));
		let main_window = MainWindow::first_window(&gooey, &folder, &mut cx);
		// the main window answers the key itself, but not while a question is open in it
		main_window
			.update(&mut cx, |_, window, cx| Question::fetch().ask(&WeakEntity::new_invalid(), window, cx, |_, _, _| {}))
			.expect("an open window");
		cx.run_until_parked();
		cx.dispatch_action(main_window, OpenRepository);
		assert_eq!(cx.windows(), [main_window]);
		cx.dispatch_action(main_window, ShowPreferences);
		let windows = cx.windows();
		assert_eq!(windows.len(), 2);
		cx.dispatch_action(windows[1], ShowPreferences);
		assert_eq!(cx.windows(), windows);
	}

	#[test]
	fn when_clicked_test_word_about_an_open_repository_brings_its_window_to_the_front() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("clicked", &[("file", b"1\n")]);
		let (gooey, mut cx) = MainWindow::started(&sandbox, &sandbox.root().join("file"), 0);
		cx.update(|cx| {
			Announcement::when_clicked(cx, |folder, _| panic!("opened again: {folder:?}"));
		});
		let main_window = MainWindow::first_window(&gooey, &folder, &mut cx);
		cx.update(|cx| Preferences::open(&gooey, cx));
		cx.run_until_parked();
		let preferences = cx.windows()[1];
		let front = |cx: &mut TestAppContext| cx.update(|cx| cx.active_window());
		preferences.update(&mut cx, |_, window, _| window.activate_window()).expect("an open window");
		cx.run_until_parked();
		assert_eq!(front(&mut cx), Some(preferences));
		cx.simulate_system_notification_response(SystemNotificationResponse {
			tag: folder.to_string_lossy().into_owned().into(),
			action_id: None,
		});
		cx.run_until_parked();
		assert_eq!(front(&mut cx), Some(main_window));
	}

	#[test]
	fn show_window_test_word_about_a_repository_that_i_left_shows_that_one_again() {
		let sandbox = Sandbox::new();
		let [left, other] = ["left", "other"].map(|name| sandbox.committed(name, &[("file", b"1\n")]));
		let (gooey, mut cx) = MainWindow::started(&sandbox, &sandbox.root().join("file"), 0);
		let clicked = gooey.clone();
		cx.update(|cx| {
			Announcement::when_clicked(cx, move |folder, cx| clicked.show_window(Some(folder), cx));
		});
		let window = MainWindow::first_window(&gooey, &left, &mut cx);
		let main = cx.update(|cx| Gooey::view::<MainWindow>(window, cx).expect("a window"));
		let mut cx = VisualTestContext::from_window(window, &cx);
		let was = main.read_with(&cx, |main, _| main.session().cloned());
		MainWindow::open_and_wait(&main, &other, &mut cx);
		cx.simulate_system_notification_response(SystemNotificationResponse {
			tag: left.to_string_lossy().into_owned().into(),
			action_id: None,
		});
		MainWindow::until(&main, &mut cx, |main, cx| main.is_open(&left, cx));
		// the very one that was put aside, with all that was typed there, and in the window that is there
		assert_eq!(main.read_with(&cx, |main, _| main.session().cloned()), was);
		assert_eq!(cx.windows(), [window]);
	}

	#[test]
	fn add_dropped_test_folder_on_the_dock_icon_is_in_the_list_by_its_real_name() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("mein Übungs 100%", &[("file", b"1\n")]);
		let other = sandbox.committed("other", &[("file", b"1\n")]);
		// as macos writes the address of a folder
		let address = folder.to_string_lossy().replace('%', "%25");
		let address = address.replace(' ', "%20").replace('Ü', "%C3%9C");
		let dropped = vec![format!("file://{address}/"), String::from("https://example.com/no/folder")];
		// the drop that starts the app comes before there is a window, and a later one goes to the one that is open
		for has_window in [false, true] {
			let file = sandbox.root().join(format!("settings {has_window}.json"));
			let (gooey, mut cx) = MainWindow::started(&sandbox, &file, 0);
			if has_window {
				MainWindow::first_window(&gooey, &other, &mut cx);
			}
			let (sender, drops) = channel::unbounded();
			sender.try_send(dropped.clone()).expect("sent");
			cx.update(|cx| gooey.add_dropped(drops, cx));
			let settings = gooey.settings_file.clone().expect("settings");
			let listed = || {
				let repositories = settings.newest().repositories;
				let mut listed = repositories.listed().iter();
				listed.any(|listed| listed.folder == Folder::of(&folder))
			};
			let began = Instant::now();
			while !listed() {
				assert!(began.elapsed() < Duration::from_secs(60), "never listed");
				cx.run_until_parked();
				thread::sleep(Duration::from_millis(5));
			}
			let window = cx.windows()[0];
			assert_eq!(cx.windows().len(), 1, "{has_window}");
			// the list is on screen, so that what came of the drop can be seen
			let main = cx.update(|cx| Gooey::view::<MainWindow>(window, cx).expect("a window"));
			main.read_with(&cx, |main, _| assert!(main.open.is_none()));
		}
	}

	#[test]
	fn show_window_test_question_stays_over_its_repository_whatever_is_clicked_or_dropped() {
		let sandbox = Sandbox::new();
		let [left, shown] = ["left", "shown"].map(|name| sandbox.committed(name, &[("file", b"1\n")]));
		let (gooey, mut app) = MainWindow::started(&sandbox, &sandbox.root().join("file"), 0);
		let window = MainWindow::first_window(&gooey, &shown, &mut app);
		let main = app.update(|cx| Gooey::view::<MainWindow>(window, cx).expect("a window"));
		let mut cx = VisualTestContext::from_window(window, &app);
		main.update_in(&mut cx, |main, window, cx| {
			let session = main.session().expect("open").downgrade();
			Session::ask(&session, Question::fetch(), window, cx)
		});
		MainWindow::until_asked(&main, &mut cx);
		let is_as_it_was = |cx: &mut VisualTestContext| {
			assert!(main.read_with(cx, |main, cx| main.is_open(&shown, cx)));
			assert!(cx.update(|window, cx| window.has_active_dialog(cx)));
		};
		app.update(|cx| gooey.show_window(Some(left.clone()), cx));
		is_as_it_was(&mut cx);
		let (sender, drops) = channel::unbounded();
		let dropped = vec![format!("file://{}/", left.display())];
		sender.try_send(dropped).expect("sent");
		app.update(|cx| gooey.add_dropped(drops, cx));
		// the folder is in the list all the same
		let settings = gooey.settings_file.clone().expect("settings");
		MainWindow::until(&main, &mut cx, |_, _| {
			let repositories = settings.newest().repositories;
			let mut listed = repositories.listed().iter();
			listed.any(|listed| listed.folder == Folder::of(&left))
		});
		is_as_it_was(&mut cx);
		assert_eq!(cx.windows(), [window]);
	}

	#[test]
	fn open_test_question_that_lost_its_place_does_nothing_is_said_once_and_never_comes_back() {
		for (asked, goes_to) in ["Reset", "Rebase", "Pull", "Push"]
			.into_iter()
			.flat_map(|asked| ["list", "shown", "sheet"].map(|goes_to| (asked, goes_to)))
		{
			let sandbox = Sandbox::new();
			let left = MainWindow::with_a_question(&sandbox, asked);
			let shown = sandbox.committed("shown", &[("file", b"1\n")]);
			let branches = || {
				let bare = sandbox.root().join("left.git");
				[&left, &bare].map(|folder| sandbox.text(folder, &["for-each-ref"]))
			};
			let before = branches();
			let mut app = TestAppContext::single();
			let (main, mut cx) = MainWindow::opened(&sandbox, &left, &mut app);
			let cx = &mut cx;
			let session = main.read_with(cx, |main, _| main.session().cloned());
			let session = session.expect("open");
			main.update_in(cx, |main, window, cx| {
				main.begin_with_a_question(asked, window, cx);
				match goes_to {
					"list" => main.show_repositories(window, cx),
					"shown" => main.open(shown.clone(), window, cx),
					_ => Session::ask(&session.downgrade(), Question::fetch(), window, cx),
				}
			});
			MainWindow::until(&main, cx, |_, cx| session.read(cx).report.is_some());
			let said = Failure::NotAsked(asked).to_string();
			let is_asked = |cx: &mut VisualTestContext| cx.update(|window, cx| window.has_active_dialog(cx));
			let told = match goes_to {
				"sheet" => {
					cx.simulate_keystrokes("escape");
					Vec::new()
				}
				_ => vec![format!("left: {said}")],
			};
			assert!(!is_asked(cx), "{asked}, {goes_to}");
			// what a terminal does meanwhile must not get what was meant for the branch before it
			sandbox.git(&left, &["checkout", "--quiet", "--force", "topic"]);
			main.update_in(cx, |main, window, cx| main.open(left.clone(), window, cx));
			MainWindow::until(&main, cx, |main, cx| main.is_open(&left, cx));
			MainWindow::waits_a_moment(cx);
			assert!(!is_asked(cx), "{asked}, {goes_to}");
			assert_eq!(branches(), before, "{asked}, {goes_to}");
			assert_eq!(Announcement::told(cx), told, "{asked}, {goes_to}");
			assert_eq!(main.read_with(cx, MainWindow::card), (said, false));
		}
	}

	#[test]
	fn open_test_question_of_a_window_that_closed_while_a_commit_hangs_does_nothing_and_is_said_once() {
		let had = |asked| format!("left: {}", Failure::NotAsked(asked));
		for (asked, is_stopped, told) in [
			("Reset", false, vec![had("Reset")]),
			("Rebase", false, vec![had("Rebase")]),
			("Push", false, vec![had("Push")]),
			// it has its place behind the commit, so it is a change that failed
			("Pull", false, vec![String::from("left: Couldn't pull main from origin")]),
			("Pull", true, Vec::new()),
		] {
			let sandbox = Sandbox::new();
			let left = MainWindow::with_a_question(&sandbox, asked);
			let [hangs, goes_on] = ["hangs", "goes on"].map(|name| sandbox.root().join(name));
			let hook = format!(": > '{}'; {}", hangs.display(), Sandbox::waits_for(&goes_on));
			Sandbox::with_hook(&left, "pre-commit", &hook);
			fs::write(left.join("file"), "2\n").expect("written");
			sandbox.git(&left, &["add", "file"]);
			let bare = sandbox.root().join("left.git");
			let before = sandbox.text(&left, &["rev-parse", "HEAD"]);
			let sent = sandbox.text(&bare, &["for-each-ref"]);
			let mut app = TestAppContext::single();
			let (main, mut cx) = MainWindow::opened(&sandbox, &left, &mut app);
			let session = main.read_with(&cx, |main, _| main.session().map(Entity::downgrade));
			let session = session.expect("open");
			let commit = Action::Commit(String::from("mine"), SignOff::No, Hooks::Run);
			session.update(&mut cx, |session, cx| session.act(commit, cx)).expect("open");
			MainWindow::until(&main, &mut cx, |_, _| hangs.exists());
			main.update_in(&mut cx, |main, window, cx| {
				main.begin_with_a_question(asked, window, cx);
				if is_stopped {
					let stop = |session: &mut Session, cx: &mut Context<Session>| {
						let pull = session.unfinished().last().expect("a pull").ticket;
						session.cancel_activity(pull, cx);
					};
					session.update(cx, stop).expect("open");
				}
				window.remove_window();
			});
			drop(main);
			MainWindow::waits_a_moment(&mut cx);
			fs::write(&goes_on, "").expect("written");
			let began = Instant::now();
			while session.upgrade().is_some() {
				assert!(began.elapsed() < Duration::from_secs(20), "never over");
				MainWindow::waits_a_moment(&mut cx);
			}
			assert_eq!(Announcement::told(&cx), told, "{asked}");
			// the commit is made, and nothing on top of it or in place of it
			let made = sandbox.text(&left, &["rev-parse", "HEAD~1"]);
			assert_eq!(made, before, "{asked}");
			assert_eq!(sandbox.text(&bare, &["for-each-ref"]), sent, "{asked}");
		}
	}

	#[test]
	fn open_test_question_of_a_window_that_closed_is_told_while_another_one_shows_its_repository() {
		for asked in ["Reset", "Pull"] {
			let sandbox = Sandbox::new();
			let left = MainWindow::with_a_question(&sandbox, asked);
			let before = sandbox.text(&left, &["for-each-ref"]);
			let (gooey, mut app) = MainWindow::started(&sandbox, &sandbox.root().join("file"), 0);
			app.update(|cx| cx.set_app_identity("test", "Gooey"));
			let closes = MainWindow::first_window(&gooey, &left, &mut app);
			let main = app.update(|cx| Gooey::view::<MainWindow>(closes, cx).expect("a window"));
			let mut cx = VisualTestContext::from_window(closes, &app);
			// as open in new window in the list does
			app.update(|cx| gooey.open_main_window(Some(left.clone()), cx).detach());
			app.run_until_parked();
			let stays = app.windows()[1];
			let other = app.update(|cx| Gooey::view::<MainWindow>(stays, cx).expect("a window"));
			MainWindow::until(&other, &mut cx, |other, cx| other.is_open(&left, cx));
			main.update_in(&mut cx, |main, window, cx| {
				main.begin_with_a_question(asked, window, cx);
				window.remove_window();
			});
			drop(main);
			stays.update(&mut app, |_, window, _| window.activate_window()).expect("an open window");
			MainWindow::waits_a_moment(&mut cx);
			assert_eq!(app.windows(), [stays]);
			assert_eq!(sandbox.text(&left, &["for-each-ref"]), before);
			let card = other.read_with(&app, MainWindow::card).0;
			let told = Announcement::told(&app);
			assert!(!told.is_empty() || !card.is_empty(), "{asked} is gone without a word");
		}
	}

	#[test]
	fn open_test_switch_that_has_no_question_goes_on_after_i_left_its_repository() {
		let sandbox = Sandbox::new();
		let left = sandbox.with_other_branch("left");
		let shown = sandbox.committed("shown", &[("file", b"1\n")]);
		let mut app = TestAppContext::single();
		let (main, mut cx) = MainWindow::opened(&sandbox, &left, &mut app);
		let cx = &mut cx;
		main.update_in(cx, |main, window, cx| {
			let session = main.session().expect("open").downgrade();
			let switch = Action::Switch(OsString::from("other"));
			Session::begin(&session, switch, window, cx);
			main.open(shown.clone(), window, cx);
		});
		let branch = || sandbox.text(&left, &["branch", "--show-current"]);
		MainWindow::until(&main, cx, |main, cx| main.is_open(&shown, cx) && branch() == "other");
		MainWindow::waits_a_moment(cx);
		assert_eq!(Announcement::told(cx), [""; 0]);
	}

	#[test]
	fn open_test_pull_that_i_stopped_while_git_was_asked_has_no_question_and_says_nothing() {
		let sandbox = Sandbox::new();
		let left = MainWindow::with_a_question(&sandbox, "Pull");
		let shown = sandbox.committed("shown", &[("file", b"1\n")]);
		let mut app = TestAppContext::single();
		let (main, mut cx) = MainWindow::opened(&sandbox, &left, &mut app);
		let cx = &mut cx;
		main.update_in(cx, |main, window, cx| {
			main.begin_with_a_question("Pull", window, cx);
			let session = main.session().expect("open").clone();
			session.update(cx, |session, cx| {
				let pull = session.unfinished().last().expect("a pull").ticket;
				session.cancel_activity(pull, cx);
			});
			main.open(shown.clone(), window, cx);
		});
		MainWindow::waits_a_moment(cx);
		main.update_in(cx, |main, window, cx| main.open(left.clone(), window, cx));
		MainWindow::until(&main, cx, |main, cx| main.is_open(&left, cx));
		assert_eq!(Announcement::told(cx), [""; 0]);
		assert_eq!(main.read_with(cx, MainWindow::card).0, "");
		assert!(!cx.update(|window, cx| window.has_active_dialog(cx)));
	}

	#[test]
	fn ask_test_question_that_needed_no_look_opens_no_second_sheet_and_leaves_the_card_alone() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("covered", &[("file", b"1\n")]);
		let mut app = TestAppContext::single();
		let (main, mut cx) = MainWindow::opened(&sandbox, &folder, &mut app);
		let cx = &mut cx;
		main.update_in(cx, |main, window, cx| {
			let session = main.session().expect("open").downgrade();
			for question in [Question::fetch(), Question::save_stash()] {
				Session::ask(&session, question, window, cx);
			}
		});
		cx.run_until_parked();
		cx.simulate_keystrokes("escape");
		assert!(!cx.update(|window, cx| window.has_active_dialog(cx)));
		assert_eq!(main.read_with(cx, MainWindow::card).0, "");
	}

	#[test]
	fn open_test_look_that_git_refused_out_of_sight_is_said_once_and_shown_when_i_come_back() {
		let sandbox = Sandbox::new();
		let [left, shown] = ["left", "shown"].map(|name| sandbox.committed(name, &[("file", b"1\n")]));
		let refused = MainWindow::refused(&sandbox, &left);
		let mut app = TestAppContext::single();
		let (main, mut cx) = MainWindow::opened(&sandbox, &left, &mut app);
		let cx = &mut cx;
		let told = [format!("left: {refused}")];
		let (_, goes_on) = MainWindow::left_with_a_question(&main, &shown, Some(refused), cx);
		goes_on.try_send(()).expect("sent");
		cx.run_until_parked();
		assert!(!cx.update(|window, cx| window.has_active_dialog(cx)));
		assert_eq!(Announcement::told(cx), told);
		main.update_in(cx, |main, window, cx| main.open(left.clone(), window, cx));
		MainWindow::until_asked(&main, cx);
		cx.simulate_keystrokes("enter");
		assert!(!cx.update(|window, cx| window.has_active_dialog(cx)));
		for folder in [&shown, &left] {
			main.update_in(cx, |main, window, cx| main.open(folder.clone(), window, cx));
			MainWindow::until(&main, cx, |main, cx| main.is_open(folder, cx));
			cx.run_until_parked();
			assert!(!cx.update(|window, cx| window.has_active_dialog(cx)));
		}
		assert_eq!(Announcement::told(cx), told);
	}

	#[test]
	fn follow_move_test_look_at_a_repository_that_was_moved_first_is_said_and_never_opens() {
		for is_refused in [false, true] {
			let sandbox = Sandbox::new();
			let [left, shown] = ["left", "shown"].map(|name| sandbox.committed(name, &[("file", b"1\n")]));
			let refused = is_refused.then(|| MainWindow::refused(&sandbox, &left));
			let mut app = TestAppContext::single();
			let (main, mut cx) = MainWindow::opened(&sandbox, &left, &mut app);
			let cx = &mut cx;
			let told = refused.clone().unwrap_or(Failure::NotAsked("Fetch"));
			let (session, goes_on) = MainWindow::left_with_a_question(&main, &shown, refused, cx);
			let to = sandbox.root().join("moved");
			fs::rename(&left, &to).expect("moved");
			main.update_in(cx, |main, window, cx| main.follow_move(&left, &to, window, cx));
			cx.run_until_parked();
			assert!(session.upgrade().is_none());
			goes_on.try_send(()).expect("sent");
			MainWindow::waits_a_moment(cx);
			assert_eq!(Announcement::told(cx), [format!("left: {told}")]);
			assert!(!cx.update(|window, cx| window.has_active_dialog(cx)));
		}
	}

	#[test]
	fn commit_test_keys_make_no_commit_while_its_message_and_files_are_out_of_sight() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("unseen", &[("file", b"1\n")]);
		fs::write(folder.join("file"), "2\n").expect("written");
		sandbox.git(&folder, &["add", "file"]);
		let mut app = TestAppContext::single();
		let (window, mut cx) = MainWindow::opened(&sandbox, &folder, &mut app);
		let cx = &mut cx;
		cx.dispatch_action(FocusCommit);
		cx.simulate_input("wip");
		let count = || sandbox.text(&folder, &["rev-list", "--count", "HEAD"]);
		for section in ["cmd-2", "cmd-3"] {
			cx.simulate_keystrokes(section);
			cx.simulate_keystrokes("cmd-enter");
			let session = window.read_with(cx, |main, _| main.session().cloned());
			let is_busy = session.expect("open").read_with(cx, |this, _| this.is_busy());
			assert!(!is_busy, "{section}");
			assert_eq!(count(), "1", "{section}");
		}
		cx.simulate_keystrokes("cmd-1 cmd-enter");
		MainWindow::until_status(&window, cx, |_| count() == "2");
	}

	#[test]
	fn open_test_push_that_fails_after_another_repository_was_opened_opens_no_sheet_over_that_one() {
		let sandbox = Sandbox::new();
		let (left, _) = sandbox.with_remote("left");
		let other = sandbox.committed("other", &[("file", b"1\n")]);
		let (gooey, mut cx) = MainWindow::started(&sandbox, &sandbox.root().join("file"), 0);
		let window = MainWindow::first_window(&gooey, &left, &mut cx);
		let server = TcpListener::bind("127.0.0.1:0").expect("a free local port");
		let address = server.local_addr().expect("the address of the port");
		sandbox.set(&left, "remote.origin.url", format!("git://{address}/x"));
		let view = cx.update(|cx| Gooey::view::<MainWindow>(window, cx).expect("a window to work in"));
		let ended = Rc::new(Cell::new(false));
		cx.update(|cx| {
			let session = view.read(cx).session().cloned().expect("an open repository");
			let has_ended = Rc::clone(&ended);
			cx.subscribe(&session, move |_, _: &Finished, _| has_ended.set(true)).detach();
			session.update(cx, |session, cx| session.act(Action::Push(PushTo::main()), cx));
		});
		let until = |cx: &mut TestAppContext, done: &dyn Fn(&App) -> bool| {
			let began = Instant::now();
			while !cx.update(|cx| done(cx)) {
				assert!(began.elapsed() < Duration::from_secs(60), "never done");
				cx.run_until_parked();
				thread::sleep(Duration::from_millis(5));
			}
		};
		server.set_nonblocking(true).expect("a port that is asked");
		let connected = RefCell::new(None);
		until(&mut cx, &|_| {
			let connection = server.accept().ok();
			let is_there = connection.is_some();
			*connected.borrow_mut() = connection;
			is_there
		});
		window
			.update(&mut cx, |_, window, cx| view.update(cx, |view, cx| view.open(other.clone(), window, cx)))
			.expect("an open window");
		until(&mut cx, &|cx| {
			let session = view.read(cx).session();
			session.is_some_and(|session| session.read(cx).repository.folder() == other)
		});
		drop((server, connected));
		until(&mut cx, &|_| ended.get());
		let has_sheet = window.update(&mut cx, |_, window, cx| window.has_active_dialog(cx));
		assert!(!has_sheet.expect("an open window"));
	}

	#[test]
	fn toggle_folder_test_last_of_many_fast_clicks_wins_and_is_there_after_a_restart() {
		for seed in 0..20 {
			let sandbox = Sandbox::new();
			let file = sandbox.root().join("settings.json");
			let (gooey, mut cx) = MainWindow::started(&sandbox, &file, seed);
			let cx = cx.add_empty_window();
			let window = MainWindow::shown(&gooey, cx);
			for clicks in [&["one", "two", "one"][..], &["three", "two", "one", "two"]] {
				for folder in clicks {
					window.update(cx, |window, cx| window.click(folder, cx));
				}
				cx.run_until_parked();
			}
			assert_eq!(Settings::toggled_in(&file), ["one", "three", "two"], "{seed}");
			let (gooey, mut cx) = MainWindow::started(&sandbox, &file, seed);
			let cx = cx.add_empty_window();
			let window = MainWindow::shown(&gooey, cx);
			window.read_with(cx, |window, _| {
				let repository = Path::new(MainWindow::REPOSITORY);
				assert!(window.settings.is_toggled(repository, "two"), "{seed}");
			});
		}
	}

	#[test]
	fn toggle_folder_test_app_that_quits_right_after_a_click_has_written_it_down() {
		let sandbox = Sandbox::new();
		let file = sandbox.root().join("settings.json");
		let (gooey, mut app) = MainWindow::started(&sandbox, &file, 0);
		let cx = app.add_empty_window();
		let window = MainWindow::shown(&gooey, cx);
		window.update(cx, |window, cx| window.click("one", cx));
		window.update(cx, |window, cx| window.click("two", cx));
		assert!(!file.exists(), "nothing was written while the window waited");
		app.quit();
		assert_eq!(Settings::toggled_in(&file), ["one", "two"]);
	}

	#[test]
	fn toggle_folder_test_window_that_closes_right_after_a_click_and_opens_again_forgets_nothing() {
		for seed in 0..20 {
			let sandbox = Sandbox::new();
			let file = sandbox.root().join("settings.json");
			let (gooey, mut cx) = MainWindow::started(&sandbox, &file, seed);
			let cx = cx.add_empty_window();
			let closing = MainWindow::shown(&gooey, cx);
			closing.update(cx, |window, cx| window.click("one", cx));
			drop(closing);
			assert!(!file.exists(), "the disk is still behind");
			let window = MainWindow::shown(&gooey, cx);
			window.update(cx, |window, cx| window.click("two", cx));
			cx.run_until_parked();
			assert_eq!(Settings::toggled_in(&file), ["one", "two"], "{seed}");
			// and without another window that could save it
			window.update(cx, |window, cx| window.click("three", cx));
			cx.update(|window, _| window.remove_window());
			drop(window);
			cx.run_until_parked();
			assert_eq!(Settings::toggled_in(&file), ["one", "three", "two"], "{seed}");
		}
	}

	#[test]
	fn toggle_folder_test_failed_save_is_said_until_a_later_one_succeeds() {
		let sandbox = Sandbox::new();
		let folder = sandbox.root().join("support");
		fs::create_dir(&folder).expect("a folder");
		let file = folder.join("settings.json");
		let (gooey, mut cx) = MainWindow::started(&sandbox, &file, 0);
		let cx = cx.add_empty_window();
		let window = MainWindow::shown(&gooey, cx);
		fs::set_permissions(&folder, Permissions::from_mode(0o500)).expect("read-only folder");
		window.update(cx, |window, cx| window.click("one", cx));
		window.update(cx, |window, cx| window.click("two", cx));
		cx.run_until_parked();
		let notice = window.read_with(cx, |window, _| window.notice);
		fs::set_permissions(&folder, Permissions::from_mode(0o700)).expect("writable again");
		assert_eq!(notice, Some(SettingsError::Write(ErrorKind::PermissionDenied)));
		window.update(cx, |window, cx| window.click("three", cx));
		cx.run_until_parked();
		assert_eq!(window.read_with(cx, |window, _| window.notice), None);
		assert_eq!(Settings::toggled_in(&file), ["one", "three", "two"]);
	}

	#[test]
	fn toggle_folder_test_failed_save_is_also_said_by_the_window_that_is_opened_after_it() {
		for closes_first in [false, true] {
			let sandbox = Sandbox::new();
			let folder = sandbox.root().join("support");
			fs::create_dir(&folder).expect("a folder");
			let file = folder.join("settings.json");
			let (gooey, mut cx) = MainWindow::started(&sandbox, &file, 0);
			let cx = cx.add_empty_window();
			let closing = MainWindow::shown(&gooey, cx);
			fs::set_permissions(&folder, Permissions::from_mode(0o500)).expect("read-only folder");
			closing.update(cx, |window, cx| window.click("one", cx));
			if !closes_first {
				cx.run_until_parked();
			}
			drop(closing);
			cx.run_until_parked();
			let window = MainWindow::shown(&gooey, cx);
			cx.run_until_parked();
			let (notice, is_toggled) = window.read_with(cx, |window, _| {
				let repository = Path::new(MainWindow::REPOSITORY);
				let is_toggled = window.settings.is_toggled(repository, "one");
				(window.notice, is_toggled)
			});
			fs::set_permissions(&folder, Permissions::from_mode(0o700)).expect("writable again");
			assert!(!file.exists(), "nothing could be saved");
			// what the window shows is gone after a restart, which it has to say
			assert!(is_toggled);
			assert_eq!(notice, Some(SettingsError::Write(ErrorKind::PermissionDenied)), "{closes_first}");
		}
	}

	#[test]
	fn new_test_window_opened_while_a_save_still_fails_says_so_and_the_next_one_saves_it() {
		for seed in 0..20 {
			let sandbox = Sandbox::new();
			let folder = sandbox.root().join("support");
			fs::create_dir(&folder).expect("a folder");
			let file = folder.join("settings.json");
			let (gooey, mut cx) = MainWindow::started(&sandbox, &file, seed);
			let cx = cx.add_empty_window();
			let closing = MainWindow::shown(&gooey, cx);
			fs::set_permissions(&folder, Permissions::from_mode(0o500)).expect("read-only folder");
			closing.update(cx, |window, cx| window.click("one", cx));
			drop(closing);
			let window = MainWindow::shown(&gooey, cx);
			cx.run_until_parked();
			let notice = window.read_with(cx, |window, _| window.notice);
			fs::set_permissions(&folder, Permissions::from_mode(0o700)).expect("writable again");
			assert_eq!(notice, Some(SettingsError::Write(ErrorKind::PermissionDenied)), "{seed}");
			drop(window);
			let window = MainWindow::shown(&gooey, cx);
			cx.run_until_parked();
			assert_eq!(window.read_with(cx, |window, _| window.notice), None);
			assert_eq!(Settings::toggled_in(&file), ["one"], "{seed}");
		}
	}

	#[test]
	fn new_test_damaged_settings_are_still_said_after_the_window_opened() {
		let sandbox = Sandbox::new();
		let file = sandbox.root().join("settings.json");
		fs::write(&file, b"{").expect("written");
		let (gooey, mut cx) = MainWindow::started(&sandbox, &file, 0);
		let cx = cx.add_empty_window();
		let window = MainWindow::shown(&gooey, cx);
		cx.run_until_parked();
		assert_eq!(window.read_with(cx, |window, _| window.notice), Some(SettingsError::Broken(1)));
	}

	#[test]
	fn new_test_damaged_settings_do_not_hide_from_the_next_window_that_a_save_failed() {
		let sandbox = Sandbox::new();
		let folder = sandbox.root().join("support");
		fs::create_dir(&folder).expect("a folder");
		let file = folder.join("settings.json");
		fs::write(&file, b"{").expect("written");
		let (gooey, mut cx) = MainWindow::started(&sandbox, &file, 0);
		let cx = cx.add_empty_window();
		let closing = MainWindow::shown(&gooey, cx);
		fs::set_permissions(&folder, Permissions::from_mode(0o500)).expect("read-only folder");
		closing.update(cx, |window, cx| window.click("one", cx));
		drop(closing);
		let window = MainWindow::shown(&gooey, cx);
		cx.run_until_parked();
		let notice = window.read_with(cx, |window, _| window.notice);
		fs::set_permissions(&folder, Permissions::from_mode(0o700)).expect("writable again");
		assert_eq!(notice, Some(SettingsError::Write(ErrorKind::PermissionDenied)));
	}

	#[test]
	fn show_wanted_test_blame_opens_in_a_window_of_its_own_and_a_commit_shows_in_the_history_here() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("wanted", &[("file", b"1\n")]);
		sandbox.commit(&folder, "file", "2\n");
		let newest = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		let oldest = sandbox.text(&folder, &["rev-parse", "HEAD~1"]);
		// a commit that no branch leads to stands in no list
		let lost = ["commit-tree", "HEAD^{tree}", "-m", "lost"];
		let lost = sandbox.text(&folder, &lost);
		let file = sandbox.root().join("settings.json");
		let (gooey, mut app) = MainWindow::started(&sandbox, &file, 0);
		app.executor().allow_parking();
		let mut main = None;
		let (runner, settings_file) = (gooey.runner.clone(), gooey.settings_file.clone());
		let opened = app.open_window(size(px(1200.), px(800.)), |window, cx| {
			let view = cx.new(|cx| MainWindow::new(runner, settings_file, Some(folder), window, cx));
			main = Some(view.clone());
			Root::new(view, window, cx)
		});
		let main = main.expect("a view");
		let cx = &mut VisualTestContext::from_window(opened.into(), &app);
		MainWindow::waits_until(&main, cx, |open, cx| open.session.read(cx).status.ready().is_some());
		let (session, history) = main.read_with(cx, |main, _| match &main.open {
			Some(Loaded::Ready(open)) => (open.session.clone(), open.history.clone()),
			_ => panic!("closed"),
		});
		cx.update(|window, cx| {
			main.update(cx, |main, cx| main.show(Section::History, window, cx));
		});
		let selected = |open: &Open, cx: &App| {
			let (row, tree) = open.history.read(cx).on_screen(cx);
			(row.map(String::from), tree)
		};
		MainWindow::waits_until(&main, cx, |open, cx| selected(open, cx).0.as_ref() == Some(&newest));
		// all files of the commit show, until a line asks for the changes of another one
		cx.update(|window, cx| history.update(cx, |history, cx| history.show_tree(window, cx)));
		MainWindow::waits_until(&main, cx, |open, cx| selected(open, cx).1.as_ref() == Some(&newest));
		// the list of a branch stays where it holds the commit
		cx.update(|window, cx| {
			let branch = OsStr::new("refs/heads/main");
			main.update(cx, |main, cx| main.show_branch(branch, window, cx));
		});
		MainWindow::waits_until(&main, cx, |open, cx| selected(open, cx).0.as_ref() == Some(&newest));
		cx.update(|_, cx| session.update(cx, |_, cx| cx.emit(CommitWanted(oldest.clone()))));
		MainWindow::waits_until(&main, cx, |open, cx| selected(open, cx) == (Some(oldest.clone()), None));
		assert!(history.read_with(cx, |history, _| history.branch().is_some()));
		for commit in [&oldest, &lost, &newest] {
			let wanted = CommitWanted(commit.clone());
			cx.update(|_, cx| session.update(cx, |_, cx| cx.emit(wanted)));
			MainWindow::waits_until(&main, cx, |open, cx| selected(open, cx) == (Some(commit.clone()), None));
		}
		let blames = |cx: &mut VisualTestContext| {
			cx.update(|_, cx| {
				let windows = cx.windows().into_iter();
				let windows = windows.filter_map(|window| window.downcast::<Root>());
				let is_blame = |root: &Root| root.view().entity_type() == TypeId::of::<BlameWindow>();
				// the window that is asking can not be read, and is none of them
				let blames = windows.filter(|window| window.read(cx).is_ok_and(is_blame));
				blames.count()
			})
		};
		assert_eq!(blames(cx), 0);
		for (count, commit) in [None, Some(oldest)].into_iter().enumerate() {
			cx.update(|_, cx| BlameWindow::open(&session, commit, "file".into(), cx));
			cx.run_until_parked();
			assert_eq!(blames(cx), count + 1);
		}
		cx.update(|window, _| window.remove_window());
		cx.run_until_parked();
		// a blame leads to the one before it also without a main window
		let blame = app.windows()[0];
		let cx = &mut VisualTestContext::from_window(blame, &app);
		let view = cx.update(|window, cx| Root::read(window, cx).view().clone());
		let view = view.downcast::<BlameWindow>().expect("a blame");
		let began = Instant::now();
		while !view.read_with(cx, |view, cx| view.is_blamed(cx)) {
			assert!(began.elapsed() < Duration::from_secs(20), "never blamed");
			thread::sleep(Duration::from_millis(5));
			cx.run_until_parked();
		}
		let line = point(px(700.), px(42.));
		cx.simulate_mouse_down(line, MouseButton::Right, Modifiers::none());
		cx.simulate_mouse_up(line, MouseButton::Right, Modifiers::none());
		cx.simulate_keystrokes("up enter");
		cx.run_until_parked();
		assert_eq!(app.windows().len(), 3);
		// the windows that are left are none to work in, so the app opens one again
		app.update(|cx| gooey.show_window(None, cx));
		app.run_until_parked();
		assert_eq!(app.windows().len(), 4);
	}

	#[test]
	fn open_windows_when_asked_test_dialog_opens_no_second_window_and_a_blame_alone_opens_one() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("covered", &[("file", b"1\n")]);
		let file = sandbox.root().join("settings.json");
		for has_main in [true, false] {
			let (gooey, app) = MainWindow::started(&sandbox, &file, 0);
			app.executor().allow_parking();
			app.update(|cx| {
				cx.bind_keys(Gooey::keys());
				gooey.open_windows_when_asked(cx);
			});
			if has_main {
				let folder = Some(folder.clone());
				app.update(|cx| gooey.show_window(folder, cx));
			} else {
				let repository = sandbox.open(&folder);
				let session = app.update(|cx| cx.new(|cx| Session::new(repository, cx)));
				app.update(|cx| BlameWindow::open(&session, None, "file".into(), cx));
			}
			app.run_until_parked();
			let front = app.windows()[0];
			let cx = &mut VisualTestContext::from_window(front, &app);
			if has_main {
				let main = cx.update(|window, cx| {
					let root = Root::read(window, cx);
					root.view().clone().downcast::<MainWindow>()
				});
				let main = main.expect("a main window");
				MainWindow::waits_until(&main, cx, |open, cx| open.session.read(cx).status.ready().is_some());
				cx.update(|window, cx| {
					main.update(cx, |main, cx| main.create_branch(&CreateNewBranch, window, cx));
				});
				cx.run_until_parked();
				assert!(cx.update(|window, cx| window.has_active_dialog(cx)));
			}
			cx.simulate_keystrokes("cmd-o");
			cx.run_until_parked();
			let expected = if has_main { 1 } else { 2 };
			assert_eq!(app.windows().len(), expected, "{has_main}");
			// the activity log is no window to work in either, and beside it the one there is comes to the front
			cx.simulate_keystrokes("cmd-alt-a");
			cx.run_until_parked();
			cx.simulate_keystrokes("cmd-o");
			cx.run_until_parked();
			assert_eq!(app.windows().len(), expected + 1, "{has_main}");
		}
	}

	#[test]
	fn new_test_settings_that_can_not_be_read_are_said_by_every_window_and_never_replaced() {
		let sandbox = Sandbox::new();
		let file = sandbox.root().join("settings.json");
		fs::write(&file, b"{}").expect("written");
		fs::set_permissions(&file, Permissions::from_mode(0o000)).expect("unreadable");
		let (gooey, mut app) = MainWindow::started(&sandbox, &file, 0);
		let cx = app.add_empty_window();
		for _ in 0..2 {
			let window = MainWindow::shown(&gooey, cx);
			window.update(cx, |window, cx| window.click("one", cx));
			cx.run_until_parked();
			assert_eq!(
				window.read_with(cx, |window, _| window.notice),
				Some(SettingsError::Read(ErrorKind::PermissionDenied))
			);
		}
		app.quit();
		fs::set_permissions(&file, Permissions::from_mode(0o600)).expect("readable again");
		assert_eq!(fs::read(&file).expect("still there"), b"{}");
	}

	#[test]
	fn allow_test_permission_is_written_away_from_the_window_and_no_click_after_it_undoes_it() {
		for seed in 0..20 {
			let sandbox = Sandbox::new();
			let file = sandbox.root().join("settings.json");
			let (gooey, mut cx) = MainWindow::started(&sandbox, &file, seed);
			let cx = cx.add_empty_window();
			let window = MainWindow::shown(&gooey, cx);
			let program =
				NamedProgram { setting: String::from("filter.crypt.clean"), program: String::from("git-crypt clean") };
			let asked = Allowed { folder: sandbox.root().join("not there"), programs: vec![program] };
			let allowed = asked.clone();
			cx.update(|shown, cx| {
				window.update(cx, |window, cx| window.allow(allowed, shown, cx));
			});
			assert!(!file.exists(), "nothing was written while the window waited");
			window.update(cx, |window, cx| window.click("one", cx));
			cx.run_until_parked();
			assert_eq!(Settings::toggled_in(&file), ["one"], "{seed}");
			let settings = Settings::load(&file).expect("readable settings");
			assert_eq!(settings.allowed, [asked], "{seed}");
		}
	}

	#[test]
	fn toggle_folder_test_slow_disk_never_holds_up_the_window() {
		let sandbox = Sandbox::new();
		let file = sandbox.root().join("settings.json");
		// a pipe in the place of the file that is written first holds a write up until somebody reads, as a slow
		// disk would
		let unfinished = file.with_extension("json.unfinished");
		let made = Command::new("mkfifo").arg(&unfinished).status();
		assert!(made.expect("mkfifo runs").success());
		let (gooey, mut cx) = MainWindow::started(&sandbox, &file, 0);
		let cx = cx.add_empty_window();
		let window = MainWindow::shown(&gooey, cx);
		let slow = Duration::from_secs(2);
		let disk = thread::spawn(move || {
			thread::sleep(slow);
			let both_ends = OpenOptions::new().read(true).write(true).open(unfinished);
			// kept open for a moment, so that whoever waits for a reader finds one
			thread::sleep(Duration::from_millis(200));
			drop(both_ends);
		});
		let clicked = Instant::now();
		window.update(cx, |window, cx| window.click("Branches/feature", cx));
		let held_up = clicked.elapsed();
		disk.join().expect("no panic");
		assert!(held_up < slow / 4, "the window stood still for {held_up:?}");
	}

	#[test]
	fn render_test_command_c_in_the_history_copies_the_whole_hash_until_text_is_marked() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("hash", &[("code", b"one\n")]);
		sandbox.commit(&folder, "code", "two\n");
		let hash = sandbox.text(&folder, &["rev-parse", "HEAD~1"]);
		let mut app = TestAppContext::single();
		let (window, mut cx) = MainWindow::opened(&sandbox, &folder, &mut app);
		let cx = &mut cx;
		cx.simulate_resize(size(px(1200.), px(800.)));
		let copied = |cx: &mut VisualTestContext| {
			cx.write_to_clipboard(ClipboardItem::new_string(String::from("before")));
			cx.simulate_keystrokes("cmd-c");
			cx.read_from_clipboard().and_then(|item| item.text())
		};
		cx.simulate_keystrokes("cmd-2");
		MainWindow::waits_until(&window, cx, |open, cx| open.history.read(cx).selected().is_some());
		cx.simulate_keystrokes("down");
		assert_eq!(copied(cx).as_deref(), Some(&hash[..]));
		// what is marked in the details is meant before the commit, and the list still has the keyboard
		let mut place = None;
		let began = Instant::now();
		while place.is_none() {
			assert!(began.elapsed() < Duration::from_secs(20), "no details");
			cx.run_until_parked();
			if let Some(file) = cx.debug_bounds("file 0") {
				cx.simulate_click(file.center(), Modifiers::none());
				cx.run_until_parked();
			}
			place = cx.debug_bounds("line 0:2");
			thread::sleep(Duration::from_millis(5));
		}
		let position = place.expect("a line").center();
		cx.simulate_event(MouseDownEvent {
			position,
			button: MouseButton::Left,
			click_count: 3,
			..MouseDownEvent::default()
		});
		cx.simulate_event(MouseUpEvent { position, button: MouseButton::Left, click_count: 3, ..MouseUpEvent::default() });
		assert_eq!(copied(cx).as_deref(), Some("one"));
	}

	#[test]
	fn render_test_command_c_copies_a_line_of_code_with_the_tabs_it_begins_with() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("copy", &[("code", b"{\n\t\tdeep(); \n}\n")]);
		let mut app = TestAppContext::single();
		app.update(gpui_component::init);
		let runner = sandbox.runner().clone();
		let settings = SettingsFile::open(sandbox.root().join("settings.json"));
		let mut main = None;
		let (_, cx) = app.add_window_view(|window, cx| {
			let view = main.insert(cx.new(|cx| MainWindow::new(Ok(runner), settings, Some(folder), window, cx)));
			Root::new(view.clone(), window, cx)
		});
		let main = main.expect("a view");
		cx.simulate_resize(size(px(1200.), px(800.)));
		let mut place = |selector: &'static str| {
			let began = Instant::now();
			loop {
				cx.run_until_parked();
				cx.update(|window, cx| {
					main.update(cx, |main, cx| main.show(Section::History, window, cx));
				});
				if let Some(place) = cx.debug_bounds(selector) {
					return place;
				}
				assert!(began.elapsed() < Duration::from_secs(20), "no {selector}");
				thread::sleep(Duration::from_millis(5));
			}
		};
		let file = place("file 0").center();
		cx.simulate_click(file, Modifiers::none());
		cx.run_until_parked();
		let line = cx.debug_bounds("line 0:3").expect("a line");
		cx.simulate_event(MouseDownEvent {
			position: line.center(),
			button: MouseButton::Left,
			click_count: 3,
			..MouseDownEvent::default()
		});
		cx.simulate_event(MouseUpEvent {
			position: line.center(),
			button: MouseButton::Left,
			click_count: 3,
			..MouseUpEvent::default()
		});
		cx.simulate_keystrokes("cmd-c");
		let copied = cx.read_from_clipboard().and_then(|item| item.text());
		assert_eq!(copied.as_deref(), Some("\t\tdeep(); "));
		// what is selected in a field is meant before the line that still is, and an empty field has nothing to copy
		cx.simulate_keystrokes("tab tab");
		cx.simulate_input("typed");
		cx.simulate_keystrokes("cmd-a cmd-c");
		let copied = cx.read_from_clipboard().and_then(|item| item.text());
		assert_eq!(copied.as_deref(), Some("typed"));
		cx.simulate_keystrokes("backspace cmd-c");
		let copied = cx.read_from_clipboard().and_then(|item| item.text());
		assert_eq!(copied.as_deref(), Some("\t\tdeep(); "));
	}

	#[test]
	fn show_branch_test_click_in_the_sidebar_shows_a_branch_and_a_double_click_switches_to_it() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("clicks");
		sandbox.git(&folder, &["tag", "v1"]);
		let mut app = TestAppContext::single();
		app.update(gpui_component::init);
		let runner = sandbox.runner().clone();
		let settings = SettingsFile::open(sandbox.root().join("settings.json"));
		let mut main = None;
		let (_, cx) = app.add_window_view(|window, cx| {
			let view = main.insert(cx.new(|cx| MainWindow::new(Ok(runner), settings, Some(folder.clone()), window, cx)));
			Root::new(view.clone(), window, cx)
		});
		let main = main.expect("a view");
		cx.simulate_resize(size(px(1200.), px(800.)));
		let mut click = |selector: &'static str, count: usize| {
			let began = Instant::now();
			let place = loop {
				cx.run_until_parked();
				if let Some(place) = cx.debug_bounds(selector) {
					break place.center();
				}
				assert!(began.elapsed() < Duration::from_secs(20), "no {selector}");
				thread::sleep(Duration::from_millis(5));
			};
			for click_count in 1..=count {
				cx.simulate_event(MouseDownEvent {
					position: place,
					button: MouseButton::Left,
					click_count,
					..MouseDownEvent::default()
				});
				cx.simulate_event(MouseUpEvent {
					position: place,
					button: MouseButton::Left,
					click_count,
					..MouseUpEvent::default()
				});
			}
			cx.run_until_parked();
			main.read_with(cx, |main, cx| {
				let open = main.open.as_ref().and_then(Loaded::ready).expect("open");
				let branch = main.picked(open, cx).map(OsString::from);
				(main.section, branch)
			})
		};
		let shown = |name: &str| (Section::History, Some(OsString::from(name)));
		// from the working copy, which is what shows first
		assert_eq!(click("Branches other", 1), shown("refs/heads/other"));
		assert_eq!(click("Tags v1", 1), shown("refs/tags/v1"));
		assert_eq!(click("Workspace History", 1), (Section::History, None));
		click("Branches other", 1);
		assert_eq!(click("Workspace Working Tree", 1), (Section::WorkingCopy, None));
		let head = || sandbox.text(&folder, &["branch", "--show-current"]);
		assert_eq!(head(), "main");
		assert_eq!(click("Branches other", 2), shown("refs/heads/other"));
		let began = Instant::now();
		while head() != "other" {
			assert!(began.elapsed() < Duration::from_secs(20), "never switched");
			click("Branches other", 0);
		}
	}

	#[test]
	fn set_undo_test_switch_turns_a_wheel_until_it_is_done_and_command_z_takes_back_what_the_menu_names() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("undo");
		let goes_on = sandbox.root().join("goes on");
		let waits = Sandbox::waits_for(&goes_on);
		Sandbox::with_hook(&folder, "post-checkout", &waits);
		let mut app = TestAppContext::single();
		app.update(gpui_component::init);
		app.update(|cx| cx.bind_keys(Gooey::keys()));
		let runner = sandbox.runner().clone();
		let settings = SettingsFile::open(sandbox.root().join("settings.json"));
		let mut main = None;
		let (_, cx) = app.add_window_view(|window, cx| {
			let view = main.insert(cx.new(|cx| MainWindow::new(Ok(runner), settings, Some(folder.clone()), window, cx)));
			Root::new(view.clone(), window, cx)
		});
		let main = main.expect("a view");
		cx.simulate_resize(size(px(1200.), px(800.)));
		let until = |cx: &mut VisualTestContext, selector: &'static str, is_there: bool| {
			let began = Instant::now();
			loop {
				cx.run_until_parked();
				let place = cx.debug_bounds(selector);
				if place.is_some() == is_there {
					return place;
				}
				assert!(began.elapsed() < Duration::from_secs(20), "{selector}: {is_there}");
				thread::sleep(Duration::from_millis(5));
			}
		};
		let card = |cx: &VisualTestContext| {
			main.read_with(cx, |main, cx| {
				let open = main.open.as_ref().and_then(Loaded::ready).expect("open");
				let report = open.session.read(cx).report.clone();
				report.map(|report| report.expect("a success").words)
			})
		};
		// the name of the undo in the menu, and whether it can be chosen
		let menu = |cx: &mut VisualTestContext| {
			cx.update(|window, cx| {
				let menus = cx.get_menus().expect("a menu bar");
				let edit = menus.iter().find(|menu| menu.name == "Edit");
				let Some(OwnedMenuItem::Action { name, .. }) = edit.expect("a menu").items.first() else {
					panic!("no undo");
				};
				(name.clone(), window.is_action_available(&Undo, cx))
			})
		};
		let other = until(cx, "Branches other", true).expect("a row").center();
		assert_eq!(menu(cx), (String::from("Undo"), false));
		for click_count in 1..=2 {
			cx.simulate_event(MouseDownEvent {
				position: other,
				button: MouseButton::Left,
				click_count,
				..MouseDownEvent::default()
			});
			cx.simulate_event(MouseUpEvent {
				position: other,
				button: MouseButton::Left,
				click_count,
				..MouseUpEvent::default()
			});
		}
		until(cx, "arrives other", true);
		assert_eq!(card(cx), None);
		assert!(cx.debug_bounds("arrives main").is_none());
		fs::write(&goes_on, "").expect("written");
		until(cx, "arrives other", false);
		assert_eq!(card(cx).as_deref(), Some("Checked out other"));
		let switched = (String::from("Undo Check out other"), true);
		assert_eq!(menu(cx), switched);
		// with the cursor in the message the item takes back what was typed and leaves the switch alone
		let focus = |cx: &mut VisualTestContext, section: Section| {
			cx.update(|window, cx| {
				main.update(cx, |main, cx| match section {
					Section::WorkingCopy => main.focus_commit(&FocusCommit, window, cx),
					section => main.show(section, window, cx),
				});
			});
			cx.run_until_parked();
		};
		focus(cx, Section::WorkingCopy);
		cx.simulate_input("typed");
		assert_eq!(menu(cx), (String::from("Undo"), true));
		cx.dispatch_action(Undo);
		assert_eq!(card(cx).as_deref(), Some("Checked out other"));
		focus(cx, Section::History);
		assert_eq!(menu(cx), switched);
		cx.simulate_keystrokes("cmd-z");
		let began = Instant::now();
		while card(cx).as_deref() != Some("Undone: Check out other") {
			assert!(began.elapsed() < Duration::from_secs(20), "never undone");
			cx.run_until_parked();
			thread::sleep(Duration::from_millis(5));
		}
		assert_eq!(sandbox.text(&folder, &["branch", "--show-current"]), "main");
		assert_eq!(menu(cx), (String::from("Undo"), false));
	}

	#[test]
	fn sidebar_test_many_changes_behind_a_slow_one_leave_the_branches_their_room() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("many");
		let goes_on = sandbox.root().join("goes on");
		let waits = Sandbox::waits_for(&goes_on);
		Sandbox::with_hook(&folder, "post-checkout", &waits);
		let mut app = TestAppContext::single();
		app.update(gpui_component::init);
		let runner = sandbox.runner().clone();
		let settings = SettingsFile::open(sandbox.root().join("settings.json"));
		let mut main = None;
		let (_, cx) = app.add_window_view(|window, cx| {
			let view = main.insert(cx.new(|cx| MainWindow::new(Ok(runner), settings, Some(folder), window, cx)));
			Root::new(view.clone(), window, cx)
		});
		let main = main.expect("a view");
		cx.simulate_resize(size(px(1200.), px(800.)));
		let began = Instant::now();
		while cx.debug_bounds("Branches other").is_none() {
			assert!(began.elapsed() < Duration::from_secs(20), "never open");
			cx.run_until_parked();
			thread::sleep(Duration::from_millis(5));
		}
		main.update(cx, |main, cx| {
			main.act(Action::Switch(OsString::from("other")), cx);
			for _ in 0..30 {
				main.act(Action::StageAll, cx);
			}
		});
		cx.executor().advance_clock(Duration::from_millis(150));
		cx.run_until_parked();
		ActivityPanel::settle(cx);
		let lines = cx.debug_bounds("activity").expect("lines");
		fs::write(&goes_on, "").expect("written");
		// every line is there to scroll to, and what is seen of them ends above the margin at the bottom
		assert!(lines.size.height > px(800.), "{lines:?}");
		assert_eq!(lines.top(), px(800. - 12.) - ActivityPanel::tallest());
	}

	#[test]
	fn look_again_test_window_shows_what_changed_elsewhere_each_time_it_comes_to_the_front() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("front", &[("file", b"1\n")]);
		let mut app = TestAppContext::single();
		let (window, mut cx) = MainWindow::opened(&sandbox, &folder, &mut app);
		let cx = &mut cx;
		// what the window does by itself is found without the one that listens to the disk
		window.update(cx, |this, cx| {
			if let Some(session) = this.session().cloned() {
				session.update(cx, |session, _| session.stop_watching());
			}
		});
		for count in 1..=3 {
			cx.deactivate_window();
			cx.run_until_parked();
			fs::write(folder.join(format!("new {count}")), "x").expect("written");
			cx.update(|window, _| window.activate_window());
			MainWindow::until_status(&window, cx, |status| status.files.len() == count);
		}
	}

	#[test]
	fn look_again_test_file_that_is_deleted_outside_in_a_linked_tree_shows_without_a_click() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("shared", &[("file", b"1\n"), ("stays", b"1\n")]);
		sandbox.git(&folder, &["branch", "other"]);
		let tree = sandbox.linked_tree(&folder, "tree", "other");
		let mut app = TestAppContext::single();
		let (window, mut cx) = MainWindow::opened(&sandbox, &tree, &mut app);
		let cx = &mut cx;
		let is_shown_as_gone = |cx: &mut VisualTestContext| {
			cx.run_until_parked();
			window.read_with(cx, |this, cx| {
				let session = this.session().expect("open").read(cx);
				let mut files = session.files().iter();
				files.any(|file| file.path == Path::new("file") && file.is_gone)
			})
		};
		// the window stays in front the whole time, and nobody clicks refresh
		// the one that listens to the disk starts beside everything else, so the file goes until that was heard
		let began = Instant::now();
		loop {
			fs::remove_file(tree.join("file")).expect("removed");
			let gone = Instant::now();
			while !is_shown_as_gone(cx) && gone.elapsed() < Duration::from_secs(3) {
				thread::sleep(Duration::from_millis(50));
			}
			if is_shown_as_gone(cx) {
				break;
			}
			// macos tells late of what is written while many builds run
			assert!(began.elapsed() < Duration::from_secs(300), "never shown");
			fs::write(tree.join("file"), "1\n").expect("written");
		}
		// and nothing of it shows in the folder that the tree shares its repository with
		assert_eq!(sandbox.text(&folder, &["status", "--porcelain"]), "");
	}

	#[test]
	fn look_again_test_undo_names_nothing_that_a_shorter_length_let_go_of_once_the_window_is_back() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("kept", &[("file", b"1\n")]);
		sandbox.runner().keep_undo_for(UndoKept::Year.duration());
		let branch = Action::CreateBranch(NewBranch {
			name: OsString::from("one"),
			start: OsString::from("main"),
			tracks: false,
			checks_out: false,
		});
		sandbox.apply(&folder, branch).expect("a branch");
		// the branch was made twenty days ago
		let undo = folder.join(".git/gooey/undo");
		let entries = fs::read_dir(&undo).expect("the journal");
		let entries = entries.map(|entry| entry.expect("readable").path());
		let mut entries = entries.filter(|entry| entry.extension().is_some_and(|kind| kind == "json"));
		let entry = entries.next().expect("an entry");
		let mut json = serde_json::from_slice::<serde_json::Value>(&fs::read(&entry).expect("readable")).expect("json");
		let old = json["id"].as_u64().expect("a number") - 20 * 24 * 60 * 60 * 1_000_000;
		json["id"] = old.into();
		let json = serde_json::to_vec(&json).expect("json");
		fs::write(undo.join(format!("{old:020}.json")), json).expect("written");
		fs::remove_file(entry).expect("removed");
		let mut app = TestAppContext::single();
		let (window, mut cx) = MainWindow::opened(&sandbox, &folder, &mut app);
		let cx = &mut cx;
		// what the window does by itself is found without the one that listens to the disk
		window.update(cx, |this, cx| {
			if let Some(session) = this.session().cloned() {
				session.update(cx, |session, _| session.stop_watching());
			}
		});
		let names = |cx: &mut VisualTestContext| {
			cx.run_until_parked();
			window.read_with(cx, |this, cx| this.undo_button(cx))
		};
		assert_eq!(names(cx).as_deref(), Some("Undo Create branch one"));
		// the preferences are a window of their own, and this is what a choice there does
		cx.deactivate_window();
		cx.run_until_parked();
		sandbox.runner().keep_undo_for(UndoKept::TwoWeeks.duration());
		assert_eq!(names(cx).as_deref(), Some("Undo Create branch one"));
		cx.update(|window, _| window.activate_window());
		let began = Instant::now();
		while names(cx).is_some() {
			assert!(began.elapsed() < Duration::from_secs(20), "still named");
			thread::sleep(Duration::from_millis(5));
		}
	}

	#[test]
	fn stash_files_test_menu_of_picked_files_asks_for_words_and_takes_those_files_alone() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("some", &[("a", b"1\n"), ("b", b"1\n"), ("c", b"1\n")]);
		for file in ["a", "b", "c", "d"] {
			fs::write(folder.join(file), "2\n").expect("written");
		}
		sandbox.git(&folder, &["add", "b", "c"]);
		let start = sandbox.snapshot(&folder);
		let status = || sandbox.text(&folder, &["status", "--porcelain"]);
		let mut app = TestAppContext::single();
		let (window, mut cx) = MainWindow::opened(&sandbox, &folder, &mut app);
		let cx = &mut cx;
		cx.run_until_parked();
		let row = |file: &'static str, cx: &mut VisualTestContext| {
			let place = cx.debug_bounds(String::leak(format!("file {file}")));
			place.expect("it is drawn").center()
		};
		let place = row("a", cx);
		cx.simulate_click(place, Modifiers::none());
		for file in ["b", "d"] {
			let place = row(file, cx);
			cx.simulate_click(place, Modifiers::command());
		}
		let place = row("b", cx);
		cx.simulate_mouse_down(place, MouseButton::Right, Modifiers::none());
		cx.simulate_mouse_up(place, MouseButton::Right, Modifiers::none());
		// open in editor, stage, discard and move to trash are above it, and nothing can be left out by the keys that
		// can be picked
		cx.simulate_keystrokes("down down down down down down enter");
		MainWindow::until_asked(&window, cx);
		cx.simulate_input("three of them");
		cx.simulate_keystrokes("enter");
		MainWindow::until_status(&window, cx, |status| status.stashes == 1);
		assert_eq!(status(), "M  c");
		assert_eq!(sandbox.text(&folder, &["stash", "list", "--format=%gs"]), "On main: three of them");
		MainWindow::undo(&window, cx, "Stash");
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn save_stash_test_keys_put_changes_aside_and_bring_them_back_and_undo_goes_the_whole_way() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("keys", &[("file", b"1\n")]);
		let start = sandbox.snapshot(&folder);
		fs::write(folder.join("file"), "2\n").expect("written");
		let changed = sandbox.snapshot(&folder);
		let stashes = || sandbox.text(&folder, &["stash", "list", "--format=%gs"]);
		let mut app = TestAppContext::single();
		let (window, mut cx) = MainWindow::opened(&sandbox, &folder, &mut app);
		let cx = &mut cx;
		cx.simulate_keystrokes("cmd-shift-s");
		cx.simulate_input("half an idea");
		cx.simulate_keystrokes("enter");
		MainWindow::until_status(&window, cx, |status| status.stashes == 1);
		assert_eq!(stashes(), "On main: half an idea");
		assert_eq!(sandbox.snapshot(&folder), start);
		// there is nothing left to put aside, so the key asks nothing, and return says yes to nothing
		cx.simulate_keystrokes("cmd-shift-s enter");
		// the box for deleting the stash is ticked at first
		cx.simulate_keystrokes("cmd-3 cmd-alt-shift-s");
		MainWindow::until_asked(&window, cx);
		cx.simulate_keystrokes("enter");
		MainWindow::until_status(&window, cx, |status| status.stashes == 0);
		assert_eq!(sandbox.snapshot(&folder), changed);
		for (title, stashed, files) in [("Apply stash", "On main: half an idea", &start), ("Stash", "", &changed)] {
			MainWindow::undo(&window, cx, title);
			assert_eq!((&stashes()[..], &sandbox.snapshot(&folder)), (stashed, files));
		}
	}

	#[test]
	fn undo_test_save_with_untracked_files_then_apply_goes_back_to_the_start_step_by_step() {
		for (restages, deletes) in [(false, false), (true, false), (false, true), (true, true)] {
			let sandbox = Sandbox::new();
			let folder = sandbox.committed("untracked", &[("file", b"1\n"), ("other", b"1\n")]);
			let clean = sandbox.snapshot(&folder);
			fs::write(folder.join("file"), "staged\n").expect("written");
			sandbox.git(&folder, &["add", "file"]);
			fs::write(folder.join("other"), "changed\n").expect("written");
			fs::write(folder.join("new"), "untracked\n").expect("written");
			let start = sandbox.snapshot(&folder);
			let stashes = || sandbox.text(&folder, &["stash", "list", "--format=%H"]);
			let mut app = TestAppContext::single();
			let (window, mut cx) = MainWindow::opened(&sandbox, &folder, &mut app);
			let cx = &mut cx;
			cx.update(|_, cx| cx.set_global(Ticks { untracked: true, deletes, restages, ..Ticks::default() }));
			cx.simulate_keystrokes("cmd-shift-s enter");
			MainWindow::until_status(&window, cx, |status| status.stashes == 1);
			assert_eq!(sandbox.snapshot(&folder), clean);
			let saved = stashes();
			cx.simulate_keystrokes("cmd-alt-shift-s");
			MainWindow::until_asked(&window, cx);
			cx.simulate_keystrokes("enter");
			MainWindow::until_status(&window, cx, |status| status.files.len() == 3);
			let applied = sandbox.snapshot(&folder);
			assert_eq!(applied.files, start.files);
			assert_eq!(applied.index == start.index, restages);
			assert_eq!(stashes().is_empty(), deletes);
			// one step for the apply, also where it deleted the stash, and one for the save
			MainWindow::undo(&window, cx, "Apply stash");
			assert_eq!((sandbox.snapshot(&folder), stashes()), (clean, saved));
			MainWindow::undo(&window, cx, "Stash");
			assert_eq!(sandbox.snapshot(&folder), start, "{restages} {deletes}");
			assert_eq!(stashes(), "");
			let is_undoable = cx.update(|window, cx| window.is_action_available(&Undo, cx));
			assert!(!is_undoable, "something else was left to undo");
		}
	}

	#[test]
	fn report_test_option_on_the_undo_of_the_card_or_the_toolbar_lists_what_can_be_undone_and_undoes_nothing() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("listed", &[("file", b"1\n")]);
		let mut app = TestAppContext::single();
		let (window, mut cx) = MainWindow::opened(&sandbox, &folder, &mut app);
		let cx = &mut cx;
		let gooey = Gooey {
			runner: Ok(Arc::clone(sandbox.runner())),
			settings_file: SettingsFile::open(sandbox.root().join("settings.json")),
		};
		cx.update(|_, cx| gooey.open_windows_when_asked(cx));
		let lists = |cx: &mut VisualTestContext| {
			cx.run_until_parked();
			cx.update(|_, cx| {
				let mut windows = cx.windows().into_iter();
				windows.find(|window| Gooey::view::<UndoWindow>(*window, cx).is_some())
			})
		};
		assert!(lists(cx).is_none());
		window.update(cx, |window, cx| {
			window.act(
				Action::CreateBranch(NewBranch {
					name: OsString::from("topic"),
					start: OsString::from("main"),
					tracks: false,
					checks_out: false,
				}),
				cx,
			)
		});
		MainWindow::until_status(&window, cx, |_| true);
		let button = cx.debug_bounds("undo reported").expect("a button").center();
		let option = Modifiers { alt: true, ..Modifiers::none() };
		let branches = || sandbox.text(&folder, &["branch", "--format=%(refname:short)"]);
		let in_toolbar = cx.debug_bounds("toolbar Undo").expect("a button").center();
		for button in [button, in_toolbar] {
			cx.simulate_click(button, option);
			let list = lists(cx).expect("the list");
			assert_eq!(branches(), "main\ntopic");
			list.update(cx, |_, window, _| window.remove_window()).expect("closed");
			assert!(lists(cx).is_none());
		}
		// the shortcut opens the same one, and never a second
		cx.simulate_keystrokes("cmd-alt-z");
		assert!(lists(cx).is_some());
		cx.simulate_click(button, Modifiers::none());
		MainWindow::until_status(&window, cx, |_| true);
		assert_eq!(branches(), "main");
	}

	#[test]
	fn render_test_option_turns_stage_all_around_at_once_wherever_the_focus_is() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("option", &[("file", b"1\n")]);
		let mut app = TestAppContext::single();
		let (main, mut cx) = MainWindow::opened(&sandbox, &folder, &mut app);
		let cx = &mut cx;
		cx.update(|window, _| window.activate_window());
		let shows = |cx: &mut VisualTestContext, words: &'static str| {
			cx.run_until_parked();
			let shown = ["stage all", "unstage all"].map(|words| cx.debug_bounds(words).is_some());
			assert_eq!(shown, [words == "stage all", words == "unstage all"]);
		};
		for focus in ["files", "commit fields", "sidebar", "nothing"] {
			main.update_in(cx, |main, window, cx| match focus {
				"files" => main.show(Section::WorkingCopy, window, cx),
				"commit fields" => window.dispatch_action(Box::new(FocusCommit), cx),
				"sidebar" => main.sidebar.focus.focus(window, cx),
				_ => window.blur(cx),
			});
			shows(cx, "stage all");
			cx.simulate_modifiers_change(Modifiers::alt());
			shows(cx, "unstage all");
			cx.simulate_modifiers_change(Modifiers::none());
			shows(cx, "stage all");
		}
		// the key is let go in another app, which this one never hears of
		cx.simulate_modifiers_change(Modifiers::alt());
		shows(cx, "unstage all");
		cx.deactivate_window();
		shows(cx, "stage all");
	}

	#[test]
	fn render_test_button_takes_everything_out_again_only_while_every_file_is_staged_whole() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("toggle", &[("old", b"1\n")]);
		fs::write(folder.join("old"), "2\n").expect("written");
		fs::write(folder.join("new"), "1\n").expect("written");
		let mut app = TestAppContext::single();
		let (main, mut cx) = MainWindow::opened(&sandbox, &folder, &mut app);
		let cx = &mut cx;
		main.update_in(cx, |main, window, cx| main.show(Section::WorkingCopy, window, cx));
		// what the button says once git lists so many files, so many of them staged whole
		let button = |cx: &mut VisualTestContext, files: usize, whole: usize| {
			let session = main.read_with(cx, |main, _| main.session().cloned());
			session.expect("open").update(cx, Session::refresh);
			MainWindow::until_status(&main, cx, |status| {
				let staged = status.files.iter();
				let staged = staged.filter(|file| file.state.is_staged_whole());
				(status.files.len(), staged.count()) == (files, whole)
			});
			cx.run_until_parked();
			let mut place = |words| Some((words, cx.debug_bounds(words)?.center()));
			match [place("stage all"), place("unstage all")] {
				[Some(button), None] | [None, Some(button)] => button,
				both => panic!("{both:?}"),
			}
		};
		let (words, place) = button(cx, 2, 0);
		assert_eq!(words, "stage all");
		cx.simulate_click(place, Modifiers::none());
		let (words, place) = button(cx, 2, 2);
		assert_eq!(words, "unstage all");
		cx.simulate_click(place, Modifiers::none());
		assert_eq!(button(cx, 2, 0).0, "stage all");
		sandbox.git(&folder, &["add", "--all"]);
		fs::write(folder.join("old"), "3\n").expect("written");
		assert_eq!(button(cx, 2, 1).0, "stage all", "a part of one is left");
		sandbox.git(&folder, &["add", "--all"]);
		sandbox.git(&folder, &["commit", "--quiet", "--message=done"]);
		assert_eq!(button(cx, 0, 0).0, "stage all", "there is nothing");
	}

	#[test]
	fn refresh_test_click_asks_for_the_default_branch_and_a_remote_that_is_gone_says_nothing() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("asked");
		sandbox.git(&folder, &["push", "--quiet", "origin", "main:next"]);
		sandbox.git(&folder, &["remote", "set-head", "origin", "main"]);
		let remote = sandbox.root().join("asked.git");
		let mut app = TestAppContext::single();
		let (window, mut cx) = MainWindow::opened(&sandbox, &folder, &mut app);
		let cx = &mut cx;
		let defaults = |open: &Open, cx: &App| {
			let references = open.session.read(cx).references.ready();
			references.map(|references| references.defaults.clone())
		};
		assert!(cx.debug_bounds("default").is_some());
		sandbox.git(&remote, &["symbolic-ref", "HEAD", "refs/heads/next"]);
		cx.simulate_keystrokes("cmd-r");
		MainWindow::waits_until(&window, cx, |open, cx| defaults(open, cx) == Some(vec![OsString::from("origin/next")]));
		fs::rename(&remote, sandbox.root().join("away")).expect("moved");
		let asked = || {
			let mut asked = sandbox.entries();
			asked.retain(|entry| entry.command.contains("set-head --auto"));
			let mut each = asked.iter();
			let ended = each.all(|entry| entry.standing() != Standing::Running);
			(asked.len(), ended)
		};
		cx.simulate_keystrokes("cmd-r");
		MainWindow::waits_until(&window, cx, |_, _| asked() == (2, true));
		MainWindow::until_status(&window, cx, |_| true);
		assert_eq!(window.read_with(cx, MainWindow::card), (String::new(), false));
		let shown = window.read_with(cx, |window, cx| {
			let open = window.ready().expect("open");
			(defaults(open, cx), open.session.read(cx).activity.len())
		});
		assert_eq!(shown, (Some(vec![OsString::from("origin/next")]), 0));
	}

	/// a view that counts the clicks on a button of the toolbar and the ones on the bar around it
	struct Bar {
		button: Rc<Cell<usize>>,
		around: Rc<Cell<usize>>,
	}

	impl Render for Bar {
		fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
			let (button, around) = (Rc::clone(&self.button), Rc::clone(&self.around));
			let count = |clicks: &Cell<usize>| clicks.set(clicks.get() + 1);
			div().id("bar").size_full().on_click(move |_, _, _| count(&around)).child(ToolbarButton::new(
				"Refresh",
				IconName::RefreshCw,
				move |_, _, _| count(&button),
			))
		}
	}

	#[test]
	fn toolbar_button_test_double_click_does_not_reach_the_bar_around_it() {
		let [button, around] = [0, 0].map(|clicks| Rc::new(Cell::new(clicks)));
		let bar = Bar { button: Rc::clone(&button), around: Rc::clone(&around) };
		let mut app = TestAppContext::single();
		app.update(gpui_component::init);
		let (_, cx) = app.add_window_view(|_, _| bar);
		let double_click = |place, cx: &mut VisualTestContext| {
			for click_count in [1, 2] {
				cx.simulate_event(MouseDownEvent {
					position: place,
					button: MouseButton::Left,
					modifiers: Modifiers::none(),
					click_count,
					first_mouse: false,
				});
				cx.simulate_event(MouseUpEvent {
					position: place,
					button: MouseButton::Left,
					modifiers: Modifiers::none(),
					click_count,
				});
			}
		};
		let on_it = cx.debug_bounds("toolbar Refresh").expect("drawn").center();
		double_click(on_it, cx);
		assert_eq!((button.get(), around.get()), (2, 0));
		// and the bar does hear the clicks beside the button, so the look above can fail
		let beside = cx.update(|window, _| window.viewport_size());
		double_click(point(beside.width - px(5.), beside.height - px(5.)), cx);
		assert_eq!((button.get(), around.get()), (2, 2));
	}

	/// a bar of three buttons that say when they are clicked, of which the second has nothing to do, and the third
	/// has nothing to do anymore after one click
	struct BarOfThree {
		focus: FocusHandle,
		clicked: Rc<RefCell<Vec<&'static str>>>,
	}

	impl BarOfThree {
		/// a key that goes down and comes up again
		fn press(key: &'static str, cx: &mut VisualTestContext) {
			cx.simulate_keystrokes(key);
			cx.simulate_event(KeyUpEvent { keystroke: Keystroke::parse(key).expect("a key") });
			cx.run_until_parked();
		}
	}

	impl Render for BarOfThree {
		fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
			let buttons = ["Open", "Push", "Undo"].map(|label| {
				let clicked = Rc::clone(&self.clicked);
				let button = ToolbarButton::new(label, IconName::Undo2, move |_, window, _| {
					clicked.borrow_mut().push(label);
					window.refresh();
				});
				button.enabled(label == "Open" || label == "Undo" && !self.clicked.borrow().contains(&label))
			});
			div().size_full().track_focus(&self.focus).children(buttons)
		}
	}

	#[test]
	fn toolbar_button_test_tab_goes_past_a_dimmed_one_and_one_that_its_click_dimmed_keeps_its_place() {
		let clicked = Rc::new(RefCell::new(Vec::new()));
		let mut app = TestAppContext::single();
		app.update(gpui_component::init);
		let (_, cx) = app.add_window_view(|window, cx| {
			let focus = cx.focus_handle();
			focus.focus(window, cx);
			let bar = BarOfThree { focus, clicked: Rc::clone(&clicked) };
			Root::new(cx.new(|_| bar), window, cx)
		});
		cx.run_until_parked();
		// the last key but one is for a button that has nothing to do anymore
		for key in ["tab", "space", "tab", "enter", "enter", "shift-tab", "enter"] {
			BarOfThree::press(key, cx);
		}
		assert_eq!(clicked.take(), ["Open", "Undo", "Open"]);
	}

	#[test]
	fn toolbar_test_keyboard_reaches_undo_and_takes_back_one_action_after_the_other_from_there() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("by keyboard", &[("file", b"1\n")]);
		for name in ["one", "two"] {
			let branch = Action::CreateBranch(NewBranch {
				name: OsString::from(name),
				start: OsString::from("main"),
				tracks: false,
				checks_out: false,
			});
			sandbox.apply(&folder, branch).expect("a branch");
		}
		let mut app = TestAppContext::single();
		let (window, mut cx) = MainWindow::opened(&sandbox, &folder, &mut app);
		let cx = &mut cx;
		MainWindow::until(&window, cx, |this, cx| this.undo_button(cx).is_some());
		window.update_in(cx, |this, window, cx| this.focus.focus(window, cx));
		cx.run_until_parked();
		// the bar comes last, so the way back from the start leads over refresh to undo
		for _ in ["Refresh", "Undo"] {
			BarOfThree::press("shift-tab", cx);
		}
		let branches = ["branch", "--format=%(refname:short)"];
		for left in ["main\none", "main"] {
			BarOfThree::press("space", cx);
			MainWindow::until(&window, cx, |this, cx| {
				let is_done = left == "main" || this.undo_button(cx).is_some();
				is_done && sandbox.text(&folder, &branches) == left
			});
		}
		// and a shortcut still arrives, though the button has nothing left to take back
		cx.simulate_keystrokes("cmd-2");
		window.read_with(cx, |this, _| assert_eq!(this.section, Section::History));
	}

	/// a bar with a search field in it, which counts the double clicks that are its own
	struct BarWithSearch {
		search: Entity<InputState>,
		around: Rc<Cell<usize>>,
	}

	impl Render for BarWithSearch {
		fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
			let around = Rc::clone(&self.around);
			div()
				.id("bar")
				.size_full()
				.on_click(move |click, _, _| {
					if click.click_count() == 2 {
						around.set(around.get() + 1);
					}
				})
				.child(MainWindow::in_the_bar(Input::new(&self.search), cx))
		}
	}

	#[test]
	fn in_the_bar_test_double_click_on_a_word_selects_it_and_is_none_on_the_bar() {
		let around = Rc::new(Cell::new(0));
		let mut app = TestAppContext::single();
		app.update(gpui_component::init);
		let (bar, cx) = app.add_window_view(|window, cx| BarWithSearch {
			search: cx.new(|cx| InputState::new(window, cx).default_value("wordofmine")),
			around: Rc::clone(&around),
		});
		let field = cx.debug_bounds("search field").expect("drawn");
		let on_the_word = point(field.left() + px(30.), field.center().y);
		let on_the_bar = point(field.left() + px(30.), field.bottom() + px(40.));
		let double_click = |down, up, cx: &mut VisualTestContext| {
			for click_count in [1, 2] {
				cx.simulate_event(MouseDownEvent {
					position: down,
					button: MouseButton::Left,
					modifiers: Modifiers::none(),
					click_count,
					first_mouse: false,
				});
				cx.simulate_event(MouseUpEvent {
					position: up,
					button: MouseButton::Left,
					modifiers: Modifiers::none(),
					click_count,
				});
			}
		};
		double_click(on_the_word, on_the_word, cx);
		assert_eq!(around.get(), 0);
		let selected = bar.update(cx, |bar, cx| bar.search.read(cx).selected_value().to_string());
		assert_eq!(selected, "wordofmine");
		// a hand that lets go beside the field after it has marked a few words
		double_click(on_the_word, on_the_bar, cx);
		assert_eq!(around.get(), 0);
		double_click(on_the_bar, on_the_bar, cx);
		assert_eq!(around.get(), 1);
	}

	/// a bar whose button has nothing to do anymore after one click, as undo once the only change is taken back
	struct BarOnce {
		button: Rc<Cell<usize>>,
		around: Rc<Cell<usize>>,
	}

	impl Render for BarOnce {
		fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
			let (button, around) = (Rc::clone(&self.button), Rc::clone(&self.around));
			let is_first = button.get() == 0;
			let undo = ToolbarButton::new("Undo", IconName::Undo2, move |_, window, _| {
				button.set(button.get() + 1);
				window.refresh();
			});
			div()
				.id("bar")
				.size_full()
				// as the title bar listens, which zooms or minimizes the window then
				.on_click(move |click, _, _| {
					if click.click_count() == 2 {
						around.set(around.get() + 1);
					}
				})
				.child(undo.enabled(is_first))
		}
	}

	#[test]
	fn toolbar_button_test_second_click_on_a_button_that_the_first_one_dimmed_stays_out_of_the_bar() {
		let [button, around] = [0, 0].map(|clicks| Rc::new(Cell::new(clicks)));
		let bar = BarOnce { button: Rc::clone(&button), around: Rc::clone(&around) };
		let mut app = TestAppContext::single();
		app.update(gpui_component::init);
		let (_, cx) = app.add_window_view(|_, _| bar);
		let place = cx.debug_bounds("toolbar Undo").expect("drawn").center();
		for click_count in [1, 2] {
			cx.simulate_event(MouseDownEvent {
				position: place,
				button: MouseButton::Left,
				modifiers: Modifiers::none(),
				click_count,
				first_mouse: false,
			});
			cx.simulate_event(MouseUpEvent {
				position: place,
				button: MouseButton::Left,
				modifiers: Modifiers::none(),
				click_count,
			});
		}
		assert_eq!((button.get(), around.get()), (1, 0));
	}

	impl MainWindow {
		/// clicks a row of the file list
		fn click_row(file: &'static str, button: MouseButton, keys: Modifiers, cx: &mut VisualTestContext) {
			cx.run_until_parked();
			let place = cx.debug_bounds(file).expect("a row").center();
			cx.simulate_mouse_down(place, button, keys);
			cx.simulate_mouse_up(place, button, keys);
			cx.run_until_parked();
		}
	}

	#[test]
	fn file_menu_test_ignore_and_exclude_add_the_line_and_undo_takes_it_back() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("ignores", &[("file", b"1\n")]);
		fs::create_dir(folder.join("sub")).expect("a new folder");
		for name in ["sub/notes [1].txt", "sub/other", "top.txt"] {
			fs::write(folder.join(name), "mine\n").expect("written");
		}
		let exclude = folder.join(".git/info/exclude");
		let excluded = fs::read_to_string(&exclude).expect("readable");
		let start = sandbox.snapshot(&folder);
		let mut app = TestAppContext::single();
		let (window, mut cx) = MainWindow::opened(&sandbox, &folder, &mut app);
		let cx = &mut cx;
		let row = "file sub/notes [1].txt";
		// from the end of the menu, where exclude is the last one: the file, its folder, and all with its ending
		let ways = [
			("up up right enter", "/sub/notes \\[1].txt\n", vec!["sub/other", "top.txt"]),
			("up up right down enter", "/sub/\n", vec!["top.txt"]),
			("up up right down down enter", "*.txt\n", vec!["sub/other"]),
			("up right enter", "/sub/notes \\[1].txt\n", vec!["sub/other", "top.txt"]),
			("up right down enter", "/sub/\n", vec!["top.txt"]),
			("up right down down enter", "*.txt\n", vec!["sub/other"]),
		];
		for (place, (keys, line, stay)) in ways.into_iter().enumerate() {
			let is_exclude = place >= 3;
			MainWindow::click_row(row, MouseButton::Right, Modifiers::none(), cx);
			cx.simulate_keystrokes(keys);
			MainWindow::until_status(&window, cx, |status| {
				let files = status.files.iter().map(|file| file.path.clone());
				let ignore = (!is_exclude).then(|| PathBuf::from(".gitignore"));
				let stay = ignore.into_iter().chain(stay.iter().map(PathBuf::from));
				files.collect::<BTreeSet<_>>() == stay.collect()
			});
			let written = match is_exclude {
				true => fs::read_to_string(&exclude).expect("readable"),
				false => fs::read_to_string(folder.join(".gitignore")).expect("a new file"),
			};
			let kept = if is_exclude { &excluded[..] } else { "" };
			assert_eq!(written, format!("{kept}{line}"), "{keys}");
			assert!(window.read_with(cx, MainWindow::card).1, "{keys}: no undo");
			cx.simulate_keystrokes("cmd-z");
			MainWindow::until_status(&window, cx, |status| {
				let mut files = status.files.iter();
				files.any(|file| file.path == Path::new("sub/notes [1].txt"))
			});
			assert_eq!(fs::read_to_string(&exclude).expect("readable"), excluded);
			assert_eq!(sandbox.snapshot(&folder), start, "{keys}");
		}
		// no one line can say several files, so the end of the menu is the last item above those two
		MainWindow::click_row(row, MouseButton::Left, Modifiers::none(), cx);
		MainWindow::click_row("file top.txt", MouseButton::Left, Modifiers::command(), cx);
		MainWindow::click_row(row, MouseButton::Right, Modifiers::none(), cx);
		cx.simulate_keystrokes("up enter");
		MainWindow::until_asked(&window, cx);
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn file_menu_test_editor_gets_the_whole_path_of_every_picked_file_that_is_there_and_runs_none() {
		let sandbox = Sandbox::new();
		let odd = "-n; x.command";
		let folder = sandbox.committed("edits", &[("gone", b"1\n"), ("other", b"1\n")]);
		for name in [odd, "other"] {
			fs::write(folder.join(name), "mine\n").expect("written");
		}
		fs::remove_file(folder.join("gone")).expect("removed");
		let asked = sandbox.root().join("asked");
		sandbox.set_open(&format!("for word in \"$@\"; do echo \"$word\"; done >> '{}'", asked.display()));
		let mut app = TestAppContext::single();
		let (_, mut cx) = MainWindow::opened(&sandbox, &folder, &mut app);
		let cx = &mut cx;
		let row = "file -n; x.command";
		let whole = |name: &str| folder.join(name).display().to_string();
		let mut expected = Vec::new();
		let opens = |keys, expected: &[String], cx: &mut VisualTestContext| {
			MainWindow::click_row(row, MouseButton::Right, Modifiers::none(), cx);
			cx.simulate_keystrokes(keys);
			let began = Instant::now();
			loop {
				cx.run_until_parked();
				let words = fs::read_to_string(&asked).unwrap_or_default();
				if words.lines().count() >= expected.len() {
					break assert_eq!(words.lines().collect::<Vec<_>>(), expected);
				}
				assert!(began.elapsed() < Duration::from_secs(20), "never asked");
				thread::sleep(Duration::from_millis(5));
			}
		};
		expected.extend([String::from("-t"), whole(odd)]);
		opens("down enter", &expected, cx);
		MainWindow::click_row("file gone", MouseButton::Left, Modifiers::none(), cx);
		for file in [row, "file other"] {
			MainWindow::click_row(file, MouseButton::Left, Modifiers::command(), cx);
		}
		// in the order of the list
		expected.extend([String::from("-t"), whole(odd), whole("other")]);
		opens("down enter", &expected, cx);
	}

	#[test]
	fn trash_picked_test_menu_and_key_move_every_picked_file_and_undo_brings_them_back() {
		let sandbox = Sandbox::with_trash();
		let folder = sandbox.committed("picked", &[("a", b"1\n"), ("b", b"1\n"), ("gone", b"1\n")]);
		for name in ["a", "b", "new"] {
			fs::write(folder.join(name), "mine\n").expect("written");
		}
		fs::remove_file(folder.join("gone")).expect("removed");
		let start = sandbox.snapshot(&folder);
		let mut app = TestAppContext::single();
		let (window, mut cx) = MainWindow::opened(&sandbox, &folder, &mut app);
		let cx = &mut cx;
		window.update_in(cx, |main, shown, cx| main.show(Section::WorkingCopy, shown, cx));
		let click = |file: &'static str, button, keys, cx: &mut VisualTestContext| {
			cx.run_until_parked();
			let place = cx.debug_bounds(file).expect("a row").center();
			cx.simulate_mouse_down(place, button, keys);
			cx.simulate_mouse_up(place, button, keys);
			cx.run_until_parked();
		};
		// the list counts a file as there only once git was asked anew
		let left = |there: usize, cx: &mut VisualTestContext| {
			MainWindow::until_status(&window, cx, |status| {
				let files = status.files.iter();
				files.filter(|file| !file.is_gone).count() == there
			});
			let names = Sandbox::names_in(&folder);
			names.into_iter().filter(|name| name != ".git").collect::<Vec<_>>()
		};
		// open in editor, stage, unstage and discard stand above it, of which those that would do nothing are passed over
		let menus =
			[("file new", "down down down enter", vec!["a", "b"]), ("file a", "down down down down enter", vec!["b", "new"])];
		for (file, keys, stay) in menus {
			click(file, MouseButton::Right, Modifiers::none(), cx);
			cx.simulate_keystrokes(keys);
			assert_eq!(left(2, cx), stay);
			cx.simulate_keystrokes("cmd-z");
			assert_eq!(left(3, cx), ["a", "b", "new"]);
		}
		click("file a", MouseButton::Left, Modifiers::none(), cx);
		click("file new", MouseButton::Left, Modifiers::shift(), cx);
		cx.simulate_keystrokes("cmd-backspace");
		assert_eq!(left(0, cx), Vec::<&str>::new());
		let (words, has_undo) = window.read_with(cx, MainWindow::card);
		assert_eq!((&words[..], has_undo), ("Moved to Trash: 3 files", true));
		cx.simulate_keystrokes("cmd-z");
		assert_eq!(left(3, cx), ["a", "b", "new"]);
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn undo_test_very_first_change_is_taken_back_while_it_still_runs() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("first", &[("file", b"1\n")]);
		fs::write(folder.join("file"), "mine\n").expect("written");
		let start = sandbox.snapshot(&folder);
		let mut app = TestAppContext::single();
		let (window, mut cx) = MainWindow::opened(&sandbox, &folder, &mut app);
		let cx = &mut cx;
		let can_undo = |cx: &mut VisualTestContext| cx.update(|window, cx| window.is_action_available(&Undo, cx));
		assert!(!can_undo(cx), "there is something to undo already");
		window.update(cx, |window, cx| window.act(Action::StageAll, cx));
		cx.simulate_keystrokes("cmd-z");
		MainWindow::until_status(&window, cx, |_| true);
		assert_eq!(window.read_with(cx, MainWindow::card).0, "Undone: Stage file");
		assert_eq!(sandbox.snapshot(&folder), start);
		assert!(!can_undo(cx), "something is left to undo");
	}

	#[test]
	fn undo_test_apply_that_ended_in_a_conflict_is_taken_back_with_command_z() {
		for by_the_app in [false, true] {
			let sandbox = Sandbox::new();
			let folder = sandbox.committed("conflict", &[("file", b"1\n"), ("other", b"1\n")]);
			let mut app = TestAppContext::single();
			fs::write(folder.join("file"), "mine\n").expect("written");
			fs::write(folder.join("other"), "mine\n").expect("written");
			let (window, mut cx) = MainWindow::opened(&sandbox, &folder, &mut app);
			let cx = &mut cx;
			cx.simulate_keystrokes("cmd-shift-s enter");
			MainWindow::until_status(&window, cx, |status| status.stashes == 1);
			match by_the_app {
				true => {
					fs::write(folder.join("file"), "theirs\n").expect("written");
					window.update(cx, |window, cx| window.act(Action::StageAll, cx));
					let commit = Action::Commit(String::from("theirs"), SignOff::No, Hooks::Run);
					window.update(cx, |window, cx| window.act(commit, cx));
					let committed = || sandbox.text(&folder, &["log", "-1", "--format=%s"]);
					MainWindow::until_status(&window, cx, |_| committed() == "theirs");
				}
				false => sandbox.commit(&folder, "file", "theirs\n"),
			}
			let stashes = || sandbox.text(&folder, &["stash", "list", "--format=%H %gs"]);
			let (before, listed) = (sandbox.snapshot(&folder), stashes());
			cx.simulate_keystrokes("cmd-alt-shift-s");
			MainWindow::until_asked(&window, cx);
			cx.simulate_keystrokes("enter");
			MainWindow::until_status(&window, cx, |status| !status.files.is_empty());
			assert_eq!(sandbox.text(&folder, &["status", "--short"]), "UU file\nM  other");
			// the box for deleting was ticked, and the stash is still there
			assert_eq!(stashes(), listed);
			let (words, has_undo) = window.read_with(cx, MainWindow::card);
			assert_eq!(
				words,
				Done::AppliedWithConflicts { entry: 0, files: Vec::new(), left: Vec::new(), skipped: Vec::new() }.to_string()
			);
			assert!(has_undo);
			MainWindow::undo(&window, cx, "Apply stash");
			assert_eq!(sandbox.snapshot(&folder), before, "{by_the_app}");
			assert_eq!(stashes(), listed);
		}
	}

	#[test]
	fn save_stash_test_nothing_that_git_tracks_changed_and_the_card_says_so() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("nothing", &[("file", b"1\n")]);
		fs::write(folder.join("new"), "untracked\n").expect("written");
		let mut app = TestAppContext::single();
		let (window, mut cx) = MainWindow::opened(&sandbox, &folder, &mut app);
		let cx = &mut cx;
		cx.simulate_keystrokes("cmd-shift-s enter");
		let began = Instant::now();
		while window.read_with(cx, MainWindow::card).0.is_empty() {
			assert!(began.elapsed() < Duration::from_secs(20), "nothing was said");
			MainWindow::until_status(&window, cx, |_| true);
			thread::sleep(Duration::from_millis(5));
		}
		assert_eq!(window.read_with(cx, MainWindow::card), (String::from("Nothing to stash"), false));
		assert_eq!(sandbox.text(&folder, &["status", "--short"]), "?? new");
		assert_eq!(sandbox.text(&folder, &["stash", "list"]), "");
	}

	#[test]
	fn show_branch_test_stashes_that_were_left_for_a_branch_or_a_commit_are_not_read_anymore() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("left");
		let mut app = TestAppContext::single();
		let (window, mut cx) = MainWindow::opened(&sandbox, &folder, &mut app);
		let cx = &mut cx;
		let are_read = |cx: &VisualTestContext| {
			window.read_with(cx, |window, cx| {
				let open = window.open.as_ref().and_then(Loaded::ready).expect("open");
				open.stashes.read(cx).are_read()
			})
		};
		cx.simulate_keystrokes("cmd-3");
		assert!(are_read(cx));
		window.update_in(cx, |main, window, cx| main.show_branch(OsStr::new("refs/heads/other"), window, cx));
		assert!(!are_read(cx));
		// nor the ones that were left for a commit out of a blame
		cx.simulate_keystrokes("cmd-3");
		assert!(are_read(cx));
		let wanted = CommitWanted(sandbox.text(&folder, &["rev-parse", "main"]));
		let session = window.read_with(cx, |window, _| window.session().cloned());
		let session = session.expect("an open repository");
		session.update(cx, |_, cx| cx.emit(wanted));
		cx.run_until_parked();
		assert!(!are_read(cx));
	}

	#[test]
	fn put_aside_test_stashes_are_not_read_out_of_sight_and_the_selected_one_is_there_again() {
		let sandbox = Sandbox::new();
		let [folder, other] = ["stashed", "other"].map(|name| sandbox.committed(name, &[("file", b"1\n")]));
		let put_aside = |words: &'static str| {
			fs::write(folder.join("file"), "2\n").expect("written");
			sandbox.git(&folder, &["stash", "push", "--quiet", words]);
		};
		for words in ["--message=oldest", "--message=middle", "--message=newest"] {
			put_aside(words);
		}
		let mut app = TestAppContext::single();
		let (window, mut cx) = MainWindow::opened(&sandbox, &folder, &mut app);
		let cx = &mut cx;
		let (session, stashes) = window.read_with(cx, |window, _| {
			let open = window.open.as_ref().and_then(Loaded::ready).expect("open");
			(open.session.clone(), open.stashes.clone())
		});
		let shows = |cx: &mut VisualTestContext, rows: &[&str]| {
			MainWindow::until(&window, cx, |_, cx| stashes.read(cx).rows() == rows);
		};
		cx.simulate_keystrokes("cmd-3");
		shows(cx, &["> newest", "middle", "oldest"]);
		cx.simulate_keystrokes("down");
		shows(cx, &["newest", "> middle", "oldest"]);
		cx.simulate_keystrokes("cmd-ctrl-r");
		window.read_with(cx, |window, _| assert!(window.open.is_none()));
		put_aside("--message=in a terminal");
		session.update(cx, |session, cx| session.refresh(cx));
		MainWindow::until(&window, cx, |_, cx| {
			let status = session.read(cx).status.ready();
			status.is_some_and(|status| status.stashes == 4)
		});
		assert!(!stashes.read_with(cx, |stashes, _| stashes.are_read()));
		// opened from the list it comes back with the stashes in sight, as they were left
		MainWindow::open_and_wait(&window, &folder, cx);
		assert!(stashes.read_with(cx, |stashes, _| stashes.are_read()));
		shows(cx, &["in a terminal", "newest", "> middle", "oldest"]);
		// the list has the keyboard again
		cx.simulate_keystrokes("up");
		shows(cx, &["in a terminal", "> newest", "middle", "oldest"]);
		MainWindow::open_and_wait(&window, &other, cx);
		assert!(!stashes.read_with(cx, |stashes, _| stashes.are_read()));
		MainWindow::open_and_wait(&window, &folder, cx);
		assert!(stashes.read_with(cx, |stashes, _| stashes.are_read()));
		shows(cx, &["in a terminal", "> newest", "middle", "oldest"]);
	}

	#[test]
	fn open_test_repository_that_was_put_aside_comes_back_in_the_view_that_it_was_left_in() {
		let sandbox = Sandbox::new();
		let [one, two] = ["one", "two"].map(|name| sandbox.committed(name, &[("file", b"1\n")]));
		let mut app = TestAppContext::single();
		let (window, mut cx) = MainWindow::opened(&sandbox, &one, &mut app);
		let cx = &mut cx;
		let shown = |cx: &VisualTestContext| window.read_with(cx, |window, _| window.section);
		let show =
			|section, cx: &mut VisualTestContext| window.update_in(cx, |main, window, cx| main.show(section, window, cx));
		for section in Section::views(Tool::Git).iter().copied() {
			show(section, cx);
			cx.simulate_keystrokes("cmd-ctrl-r");
			window.read_with(cx, |window, _| assert!(window.open.is_none()));
			MainWindow::open_and_wait(&window, &one, cx);
			assert_eq!(shown(cx), section);
		}
		// each has a view of its own, and one that was never open here starts with its working copy
		show(Section::History, cx);
		MainWindow::open_and_wait(&window, &two, cx);
		assert_eq!(shown(cx), Section::WorkingCopy);
		show(Section::Settings, cx);
		MainWindow::open_and_wait(&window, &one, cx);
		assert_eq!(shown(cx), Section::History);
		MainWindow::open_and_wait(&window, &two, cx);
		assert_eq!(shown(cx), Section::Settings);
	}

	#[test]
	fn open_test_repository_that_met_a_conflict_while_i_was_away_comes_back_with_its_panel() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_two_sides("away");
		let mut app = TestAppContext::single();
		let (window, mut cx) = MainWindow::opened(&sandbox, &folder, &mut app);
		let cx = &mut cx;
		window.update_in(cx, |main, window, cx| main.show(Section::History, window, cx));
		let session = window.read_with(cx, |main, _| main.session().cloned());
		let session = session.expect("open");
		let merge = Action::Merge(OsString::from("refs/heads/topic"), MergeCommit::WhenNeeded);
		session.update(cx, |session, cx| session.act(merge, cx));
		window.update_in(cx, |main, window, cx| main.show_repositories(window, cx));
		MainWindow::until(&window, cx, |_, cx| {
			let session = session.read(cx);
			!session.is_busy() && session.waits().is_some()
		});
		MainWindow::open_and_wait(&window, &folder, cx);
		let section = window.read_with(cx, |main, _| main.section);
		assert_eq!(section, Section::WorkingCopy);
	}

	#[test]
	fn new_test_list_of_stashes_has_the_keys_again_after_a_question_was_answered_with_return() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("keys", &[("file", b"1\n")]);
		for words in ["--message=oldest", "--message=middle", "--message=newest"] {
			fs::write(folder.join("file"), "2\n").expect("written");
			sandbox.git(&folder, &["stash", "push", "--quiet", words]);
		}
		let mut app = TestAppContext::single();
		let (window, mut cx) = MainWindow::opened(&sandbox, &folder, &mut app);
		let cx = &mut cx;
		cx.simulate_keystrokes("cmd-3");
		let began = Instant::now();
		while cx.debug_bounds("stash 2").is_none() {
			assert!(began.elapsed() < Duration::from_secs(20), "no list");
			cx.run_until_parked();
			thread::sleep(Duration::from_millis(5));
		}
		// a question that is called off gives the keys back, and one that is answered has to as well
		cx.simulate_keystrokes("backspace escape");
		for (left, last_row, expected) in
			[(2, "stash 2", "On main: middle\nOn main: oldest"), (1, "stash 1", "On main: oldest")]
		{
			// the dialog leaves the screen before the next key
			cx.executor().advance_clock(Duration::from_secs(1));
			cx.run_until_parked();
			cx.simulate_keystrokes("backspace");
			let is_asked = window.update_in(cx, |_, window, cx| window.has_active_dialog(cx));
			assert!(is_asked, "the key did nothing with {} stashes", left + 1);
			cx.simulate_keystrokes("enter");
			MainWindow::until_status(&window, cx, |status| status.stashes == left);
			// the list is read after the status, and until then it still has the stash that is gone
			let began = Instant::now();
			while cx.debug_bounds(last_row).is_some() {
				assert!(began.elapsed() < Duration::from_secs(20), "still listed");
				cx.run_until_parked();
				thread::sleep(Duration::from_millis(5));
			}
			assert_eq!(sandbox.text(&folder, &["stash", "list", "--format=%gs"]), expected);
		}
	}

	#[test]
	fn open_test_sheet_with_the_words_of_git_gives_the_keys_back_after_return() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("refused", &[("file", b"1\n")]);
		fs::write(folder.join("file"), "2\n").expect("written");
		sandbox.git(&folder, &["stash", "push", "--quiet"]);
		let mut app = TestAppContext::single();
		let (window, mut cx) = MainWindow::opened(&sandbox, &folder, &mut app);
		let cx = &mut cx;
		cx.simulate_keystrokes("cmd-3");
		let began = Instant::now();
		while cx.debug_bounds("stash 0").is_none() {
			assert!(began.elapsed() < Duration::from_secs(20), "no list");
			cx.run_until_parked();
			thread::sleep(Duration::from_millis(5));
		}
		window.update(cx, |window, cx| window.act(Action::Switch(OsString::from("nowhere")), cx));
		MainWindow::until_asked(&window, cx);
		cx.simulate_keystrokes("enter");
		cx.executor().advance_clock(Duration::from_secs(1));
		cx.run_until_parked();
		let is_open = |cx: &mut VisualTestContext| window.update_in(cx, |_, window, cx| window.has_active_dialog(cx));
		assert!(!is_open(cx));
		cx.simulate_keystrokes("backspace");
		assert!(is_open(cx), "the key did nothing");
	}

	#[test]
	fn sidebar_test_stash_that_is_dropped_on_the_working_copy_is_asked_about_and_stays_in_a_conflict() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("dropped", &[("file", b"1\n"), ("other", b"1\n")]);
		for (file, words) in [("file", "--message=older"), ("other", "--message=newer")] {
			fs::write(folder.join(file), "mine\n").expect("written");
			sandbox.git(&folder, &["stash", "push", "--quiet", words]);
		}
		sandbox.commit(&folder, "file", "theirs\n");
		let mut app = TestAppContext::single();
		let (window, mut cx) = MainWindow::opened(&sandbox, &folder, &mut app);
		let cx = &mut cx;
		let target = MainWindow::hold_over_working_copy("stash 1", cx);
		cx.simulate_mouse_up(target, MouseButton::Left, Modifiers::none());
		MainWindow::until_asked(&window, cx);
		// nothing happens before the answer
		assert_eq!(sandbox.text(&folder, &["status", "--short"]), "");
		cx.simulate_keystrokes("enter");
		MainWindow::until_status(&window, cx, |status| !status.files.is_empty());
		assert_eq!(sandbox.text(&folder, &["status", "--short"]), "UU file");
		// the box for deleting was ticked, and the stash is still there
		assert_eq!(sandbox.text(&folder, &["stash", "list", "--format=%gs"]), "On main: newer\nOn main: older");
	}

	#[test]
	fn sidebar_test_file_of_a_stash_that_is_dropped_on_the_working_copy_comes_back_alone() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("one of them", &[("a", b"1\n"), ("b", b"1\n")]);
		for file in ["a", "b", "new"] {
			fs::write(folder.join(file), "stashed\n").expect("written");
		}
		let save = Action::SaveStash { message: String::from("three files"), untracked: true, paths: Vec::new() };
		sandbox.apply(&folder, save).expect("saved");
		let start = sandbox.snapshot(&folder);
		let mut app = TestAppContext::single();
		let (window, mut cx) = MainWindow::opened(&sandbox, &folder, &mut app);
		let cx = &mut cx;
		// a row of the details by its number: the second file that git tracks, and the one that it didn't
		for (row, held, status) in [("file 1", "held b", " M b"), ("file 2", "held new", "?? new")] {
			let target = MainWindow::hold_over_working_copy(row, cx);
			// the row is wide, and its name is right beside the pointer all the same
			let held = cx.debug_bounds(held).expect("drawn").origin - target;
			assert!(held.x > px(0.) && held.x < px(20.), "{held:?}");
			// a file that is dragged selects no text on its way
			let selected = cx.update(TextSelection::selected_text);
			assert_eq!(selected.trim(), "");
			cx.simulate_mouse_up(target, MouseButton::Left, Modifiers::none());
			MainWindow::until_asked(&window, cx);
			// nothing happens before the answer
			assert_eq!(sandbox.snapshot(&folder), start);
			cx.simulate_keystrokes("enter");
			MainWindow::until_status(&window, cx, |status| status.files.len() == 1);
			let short = ["status", "--short"];
			let now = sandbox.text(&folder, &short);
			assert_eq!(now.trim(), status.trim());
			let (words, has_undo) = window.read_with(cx, MainWindow::card);
			let name = status.rsplit(' ').next().expect("a name");
			assert_eq!((words, has_undo), (format!("Applied {name}"), true));
			MainWindow::undo(&window, cx, &format!("Apply stashed changes in {name}"));
			assert_eq!(sandbox.snapshot(&folder), start);
			assert_eq!(sandbox.text(&folder, &["stash", "list", "--format=%gs"]).lines().count(), 1);
		}
	}

	#[test]
	fn row_test_menu_of_a_file_of_a_stash_brings_that_file_back_alone_without_a_drag() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("by its menu", &[("a", b"1\n"), ("b", b"1\n")]);
		for file in ["a", "b"] {
			fs::write(folder.join(file), "stashed\n").expect("written");
		}
		sandbox.git(&folder, &["stash", "push", "--quiet"]);
		let mut app = TestAppContext::single();
		let (window, mut cx) = MainWindow::opened(&sandbox, &folder, &mut app);
		let cx = &mut cx;
		let place = MainWindow::row_of_stashes("file 1", cx);
		cx.simulate_mouse_down(place, MouseButton::Right, Modifiers::none());
		cx.simulate_mouse_up(place, MouseButton::Right, Modifiers::none());
		cx.simulate_keystrokes("up enter");
		MainWindow::until_asked(&window, cx);
		assert_eq!(sandbox.text(&folder, &["status", "--short"]), "");
		cx.simulate_keystrokes("enter");
		MainWindow::until_status(&window, cx, |status| status.files.len() == 1);
		assert_eq!(sandbox.text(&folder, &["status", "--short"]).trim(), "M b");
	}

	#[test]
	fn sidebar_test_copied_file_of_a_stash_leaves_the_file_that_it_was_copied_from_alone() {
		let sandbox = Sandbox::new();
		let long = "a file\nthat is long\nenough to be known again\nand again\n";
		let folder = sandbox.committed("copies", &[("a", long.as_bytes())]);
		sandbox.git(&folder, &["config", "diff.renames", "copies"]);
		fs::write(folder.join("a"), format!("{long}mine\n")).expect("written");
		fs::write(folder.join("b"), long).expect("written");
		sandbox.git(&folder, &["add", "--all"]);
		sandbox.git(&folder, &["stash", "push", "--quiet"]);
		let mut app = TestAppContext::single();
		let (window, mut cx) = MainWindow::opened(&sandbox, &folder, &mut app);
		let cx = &mut cx;
		let target = MainWindow::hold_over_working_copy("file 1", cx);
		cx.simulate_mouse_up(target, MouseButton::Left, Modifiers::none());
		MainWindow::until_asked(&window, cx);
		cx.simulate_keystrokes("enter");
		MainWindow::until_status(&window, cx, |status| !status.files.is_empty());
		assert_eq!(sandbox.text(&folder, &["status", "--short"]), "A  b");
	}

	#[test]
	fn title_test_names_the_repository_the_view_the_branch_and_the_number_of_changed_files() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("lab", &[("file", b"1\n")]);
		let title = |section: Section| {
			let status = smol::block_on(sandbox.open(&folder).status()).expect("a status");
			MainWindow::title("lab", section, Tool::Git, Some(&status))
		};
		assert_eq!(title(Section::WorkingCopy), "lab \u{2013} Working Tree (main \u{2013} 0 Changed Files)");
		fs::write(folder.join("file"), "2\n").expect("written");
		assert_eq!(title(Section::WorkingCopy), "lab \u{2013} Working Tree (main \u{2013} 1 Changed File)");
		for file in ["a", "b", "c"] {
			fs::write(folder.join(file), "2\n").expect("written");
		}
		assert_eq!(title(Section::WorkingCopy), "lab \u{2013} Working Tree (main \u{2013} 4 Changed Files)");
		assert_eq!(title(Section::History), "lab \u{2013} History");
		sandbox.git(&folder, &["checkout", "--quiet", "--detach"]);
		let commit = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		assert_eq!(
			title(Section::WorkingCopy),
			format!("lab \u{2013} Working Tree ({} (detached) \u{2013} 4 Changed Files)", &commit[..8])
		);
		sandbox.git(&folder, &["stash", "push", "--quiet"]);
		assert_eq!(title(Section::Stashes), "lab \u{2013} Stashes (1 Stash)");
		// nothing is claimed about files that are not read yet
		assert_eq!(MainWindow::title("lab", Section::WorkingCopy, Tool::Git, None), "lab \u{2013} Working Tree");
	}

	#[test]
	fn set_undo_test_menu_never_names_another_action_than_the_one_it_takes_back() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("names");
		let mut app = TestAppContext::single();
		app.update(gpui_component::init);
		let runner = sandbox.runner().clone();
		let settings = SettingsFile::open(sandbox.root().join("settings.json"));
		let mut main = None;
		let (_, cx) = app.add_window_view(|window, cx| {
			let view = main.insert(cx.new(|cx| MainWindow::new(Ok(runner), settings, Some(folder.clone()), window, cx)));
			Root::new(view.clone(), window, cx)
		});
		let main = main.expect("a view");
		cx.simulate_resize(size(px(1200.), px(800.)));
		let until = |cx: &mut VisualTestContext, is_so: &dyn Fn(&MainWindow, &App) -> bool| {
			let began = Instant::now();
			while !{
				cx.run_until_parked();
				main.read_with(cx, |main, cx| is_so(main, cx))
			} {
				assert!(began.elapsed() < Duration::from_secs(20), "it never was");
				thread::sleep(Duration::from_millis(5));
			}
		};
		let is_idle = |main: &MainWindow, cx: &App| {
			let open = main.open.as_ref().and_then(Loaded::ready);
			open.is_some_and(|open| {
				let session = open.session.read(cx);
				let mut activity = session.activity.iter();
				session.references.ready().is_some() && activity.all(|activity| activity.result.is_some())
			})
		};
		until(cx, &is_idle);
		// a hook that runs the tests of a project before each commit takes its time
		let (began, goes_on) = (sandbox.root().join("began"), sandbox.root().join("goes on"));
		let waits = format!("touch '{}'; {}", began.display(), Sandbox::waits_for(&goes_on));
		Sandbox::with_hook(&folder, "pre-commit", &waits);
		fs::write(folder.join("file"), "3\n").expect("written");
		main.update(cx, |main, cx| main.act(Action::StageAll, cx));
		until(cx, &is_idle);
		let before = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		main.update(cx, |main, cx| {
			main.act(Action::Commit(String::from("mine"), SignOff::No, Hooks::Run), cx);
		});
		until(cx, &|_, _| began.exists());
		let named = cx.update(|_, cx| {
			let menus = cx.get_menus().expect("a menu bar");
			let edit = menus.iter().find(|menu| menu.name == "Edit");
			let Some(OwnedMenuItem::Action { name, .. }) = edit.expect("a menu").items.first() else {
				panic!("no undo");
			};
			name.clone()
		});
		cx.dispatch_action(Undo);
		fs::write(&goes_on, "").expect("written");
		until(cx, &is_idle);
		// while the commit runs the menu claims nothing, and the undo behind it takes back the commit and leaves the
		// file staged
		assert_eq!(named, "Undo");
		assert_eq!(sandbox.text(&folder, &["rev-parse", "HEAD"]), before);
		assert_eq!(sandbox.text(&folder, &["diff", "--cached", "--name-only"]), "file");
	}

	impl MainWindow {
		fn until(this: &Entity<Self>, cx: &mut VisualTestContext, done: impl Fn(&Self, &App) -> bool) {
			let began = Instant::now();
			loop {
				cx.run_until_parked();
				if this.read_with(cx, &done) {
					return;
				}
				assert!(began.elapsed() < Duration::from_secs(60), "never done");
				thread::sleep(Duration::from_millis(5));
			}
		}

		fn is_open(&self, folder: &Path, cx: &App) -> bool {
			let open = self.open.as_ref().and_then(Loaded::ready);
			open.is_some_and(|open| open.folder(cx) == folder)
		}

		fn open_and_wait(this: &Entity<Self>, folder: &Path, cx: &mut VisualTestContext) {
			cx.update(|window, cx| this.update(cx, |this, cx| this.open(folder.to_path_buf(), window, cx)));
			Self::until(this, cx, |this, cx| this.is_open(folder, cx));
		}

		/// the question about programs that is on screen
		fn asks_for(&self, cx: &App) -> Option<Allowed> {
			match self.open.as_ref()? {
				Loaded::Ready(open) => open.session.read(cx).asks_for().cloned(),
				Loaded::Failed(Failure::NamesPrograms(asked)) => Some(asked.clone()),
				_ => None,
			}
		}

		pub fn history(&self, _: &App) -> Entity<History> {
			self.ready().expect("open").history.clone()
		}

		fn commit_area(&self, cx: &App) -> Entity<CommitArea> {
			let open = self.open.as_ref().and_then(Loaded::ready).expect("open");
			open.working_copy.read(cx).commit_area().expect("an area").clone()
		}

		pub fn write(this: &Entity<Self>, message: &(String, String), cx: &mut VisualTestContext) {
			let area = this.read_with(cx, |this, cx| this.commit_area(cx));
			cx.update(|window, cx| area.update(cx, |area, cx| area.fill(message, window, cx)));
		}

		pub fn written(this: &Entity<Self>, cx: &mut VisualTestContext) -> (String, String) {
			this.read_with(cx, |this, cx| this.commit_area(cx).read(cx).typed(cx))
		}
	}

	#[test]
	fn open_test_message_i_typed_is_there_after_other_repositories_and_the_list() {
		let sandbox = Sandbox::new();
		let [one, two] = ["one", "two"].map(|name| sandbox.committed(name, &[("file", b"1\n")]));
		let file = sandbox.root().join("settings.json");
		let (gooey, mut cx) = MainWindow::started(&sandbox, &file, 0);
		cx.executor().allow_parking();
		let cx = cx.add_empty_window();
		let window = MainWindow::shown(&gooey, cx);
		let message = (String::from("Subject"), String::from("Body"));
		MainWindow::open_and_wait(&window, &one, cx);
		MainWindow::write(&window, &message, cx);
		MainWindow::open_and_wait(&window, &two, cx);
		assert_eq!(MainWindow::written(&window, cx), Default::default());
		cx.update(|shown, cx| window.update(cx, |this, cx| this.show_repositories(shown, cx)));
		window.read_with(cx, |this, _| assert!(this.open.is_none()));
		MainWindow::open_and_wait(&window, &two, cx);
		MainWindow::open_and_wait(&window, &one, cx);
		assert_eq!(MainWindow::written(&window, cx), message);
		window.read_with(cx, |this, _| assert_eq!(this.kept.len(), 1));
		// both were listed by being opened, the last one first among the recent ones
		cx.run_until_parked();
		let settings = Settings::load(&file).expect("saved");
		let recent = settings.repositories.recent_first().into_iter();
		let recent = recent.map(|listed| &listed.name[..]).collect::<Vec<_>>();
		assert_eq!(recent, ["one", "two"]);
	}

	#[test]
	fn open_test_message_i_typed_is_there_after_a_folder_that_can_not_be_opened() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("project", &[("file", b"1\n")]);
		let gone = sandbox.root().join("gone");
		let (gooey, mut cx) = MainWindow::started(&sandbox, &sandbox.root().join("file"), 0);
		cx.executor().allow_parking();
		let cx = cx.add_empty_window();
		let window = MainWindow::shown(&gooey, cx);
		let message = (String::from("Subject"), String::from("Body"));
		MainWindow::open_and_wait(&window, &folder, cx);
		MainWindow::write(&window, &message, cx);
		cx.update(|shown, cx| window.update(cx, |this, cx| this.open(gone, shown, cx)));
		MainWindow::until(&window, cx, |this, _| matches!(this.open, Some(Loaded::Failed(_))));
		cx.update(|shown, cx| window.update(cx, |this, cx| this.show_repositories(shown, cx)));
		MainWindow::open_and_wait(&window, &folder, cx);
		assert_eq!(MainWindow::written(&window, cx), message);
	}

	#[test]
	fn follow_move_test_open_repository_goes_along_with_the_message_i_typed() {
		let sandbox = Sandbox::new();
		let old = sandbox.committed("project", &[("file", b"1\n")]);
		let new = sandbox.root().join("moved");
		let file = sandbox.root().join("settings.json");
		let (gooey, mut cx) = MainWindow::started(&sandbox, &file, 0);
		cx.executor().allow_parking();
		let cx = cx.add_empty_window();
		let window = MainWindow::shown(&gooey, cx);
		let message = (String::from("Subject"), String::new());
		for in_sight in [true, false] {
			let (from, to) = match in_sight {
				true => (&old, &new),
				false => (&new, &old),
			};
			MainWindow::open_and_wait(&window, from, cx);
			MainWindow::write(&window, &message, cx);
			if !in_sight {
				cx.update(|shown, cx| window.update(cx, |this, cx| this.show_repositories(shown, cx)));
			}
			fs::rename(from, to).expect("moved");
			cx.update(|shown, cx| window.update(cx, |this, cx| this.follow_move(from, to, shown, cx)));
			if !in_sight {
				window.read_with(cx, |this, _| assert!(this.kept.is_empty()));
				MainWindow::open_and_wait(&window, to, cx);
			}
			MainWindow::until(&window, cx, |this, cx| this.is_open(to, cx));
			assert_eq!(MainWindow::written(&window, cx), message, "{in_sight}");
		}
	}

	#[test]
	fn follow_move_test_message_i_typed_is_there_after_a_move_that_was_undone_in_the_list() {
		let sandbox = Sandbox::new();
		let old = sandbox.committed("project", &[("file", b"1\n")]);
		let new = sandbox.root().join("moved");
		let file = sandbox.root().join("settings.json");
		let (gooey, mut cx) = MainWindow::started(&sandbox, &file, 0);
		cx.executor().allow_parking();
		let cx = cx.add_empty_window();
		let window = MainWindow::shown(&gooey, cx);
		let message = (String::from("Subject"), String::from("Body"));
		MainWindow::open_and_wait(&window, &old, cx);
		MainWindow::write(&window, &message, cx);
		cx.update(|shown, cx| {
			window.update(cx, |this, cx| {
				this.show_repositories(shown, cx);
				this.follow_move(&old, &new, shown, cx);
				this.follow_move(&new, &old, shown, cx);
			})
		});
		MainWindow::open_and_wait(&window, &old, cx);
		assert_eq!(MainWindow::written(&window, cx), message);
	}

	#[test]
	fn refresh_test_signers_that_a_terminal_changed_count_after_it_and_after_coming_back() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("signs", &[("file", b"start\n")]);
		let [mine, _, _] = sandbox.signed(&folder);
		let list = sandbox.root().join("signers");
		let signers = fs::read(&list).expect("a list");
		let mut app = TestAppContext::single();
		let (window, mut cx) = MainWindow::opened(&sandbox, &folder, &mut app);
		let signatures = window.read_with(&cx, |this, cx| {
			let session = this.session().expect("open");
			session.read(cx).signatures.clone()
		});
		let drawn = |cx: &mut VisualTestContext| Signatures::drawn(&signatures, &mine, cx);
		assert_eq!(drawn(&mut cx), Some(Signature::Verified));
		fs::write(&list, "").expect("written");
		window.update_in(&mut cx, |this, shown, cx| this.refresh(&Refresh, shown, cx));
		assert_eq!(drawn(&mut cx), Some(Signature::Unverified));
		fs::write(&list, signers).expect("written");
		window.update_in(&mut cx, |this, shown, cx| this.show_repositories(shown, cx));
		MainWindow::open_and_wait(&window, &folder, &mut cx);
		assert_eq!(drawn(&mut cx), Some(Signature::Verified));
	}

	#[test]
	fn allow_test_repository_that_was_open_before_asks_once_and_keeps_the_message_i_typed() {
		for in_sight in [true, false] {
			let sandbox = Sandbox::new();
			let folder = sandbox.committed("project", &[("file", b"1\n")]);
			let file = sandbox.root().join("settings.json");
			let (gooey, mut cx) = MainWindow::started(&sandbox, &file, 0);
			cx.executor().allow_parking();
			let cx = cx.add_empty_window();
			let window = MainWindow::shown(&gooey, cx);
			let message = (String::from("Subject"), String::from("Body"));
			MainWindow::open_and_wait(&window, &folder, cx);
			MainWindow::write(&window, &message, cx);
			sandbox.git(&folder, &["config", "filter.mine.clean", "cat"]);
			cx.update(|shown, cx| {
				window.update(cx, |this, cx| match in_sight {
					true => this.refresh(&Refresh, shown, cx),
					false => {
						this.show_repositories(shown, cx);
						this.open(folder.clone(), shown, cx);
					}
				})
			});
			MainWindow::until(&window, cx, |this, cx| this.asks_for(cx).is_some());
			let asked = window.read_with(cx, |this, cx| this.asks_for(cx));
			let asked = asked.expect("a question");
			cx.update(|shown, cx| window.update(cx, |this, cx| this.allow(asked, shown, cx)));
			MainWindow::until(&window, cx, |this, cx| this.is_open(&folder, cx));
			// only a refresh shows whether the session knows what was allowed
			let session = window.read_with(cx, |this, _| {
				let open = this.open.as_ref().and_then(Loaded::ready).expect("open");
				open.session.clone()
			});
			let refreshed = Rc::new(Cell::new(false));
			let heard = Rc::clone(&refreshed);
			cx.update(|_, cx| {
				let hears = move |_, _: &Refreshed, _: &mut App| heard.set(true);
				cx.subscribe(&session, hears).detach();
				session.update(cx, |session, cx| session.refresh(cx));
			});
			MainWindow::until(&window, cx, |_, _| refreshed.get());
			window.read_with(cx, |this, cx| assert_eq!(this.asks_for(cx), None));
			assert_eq!(MainWindow::written(&window, cx), message, "{in_sight}");
		}
	}

	#[test]
	fn allow_test_permission_that_i_take_back_is_asked_for_again_and_never_cuts_off_what_runs() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("project", &[("file", b"1\n")]);
		let file = sandbox.root().join("settings.json");
		let mut app = TestAppContext::single();
		app.executor().allow_parking();
		let (window, mut cx) = MainWindow::opened(&sandbox, &folder, &mut app);
		let cx = &mut cx;
		cx.update(|shown, cx| window.update(cx, |this, cx| this.show(Section::Settings, shown, cx)));
		cx.run_until_parked();
		assert_eq!(cx.debug_bounds("stop allowing"), None, "nothing is allowed");
		sandbox.git(&folder, &["config", "filter.mine.clean", "cat"]);
		let open = |cx: &mut VisualTestContext| {
			cx.update(|shown, cx| {
				window.update(cx, |this, cx| {
					this.show_repositories(shown, cx);
					this.open(folder.clone(), shown, cx);
				})
			});
		};
		let asked = |cx: &mut VisualTestContext| {
			MainWindow::until(&window, cx, |this, cx| this.asks_for(cx).is_some());
			window.read_with(cx, |this, cx| this.asks_for(cx)).expect("a question")
		};
		open(cx);
		let programs = asked(cx);
		cx.update(|shown, cx| window.update(cx, |this, cx| this.allow(programs.clone(), shown, cx)));
		MainWindow::until(&window, cx, |this, cx| this.is_open(&folder, cx));
		let message = (String::from("Subject"), String::from("Body"));
		MainWindow::write(&window, &message, cx);
		cx.update(|shown, cx| window.update(cx, |this, cx| this.show(Section::Settings, shown, cx)));
		MainWindow::until_status(&window, cx, |_| true);
		cx.run_until_parked();
		let button = cx.debug_bounds("stop allowing").expect("a button").center();
		// a change that runs goes on to its end
		window.update(cx, |this, cx| this.act(Action::StageAll, cx));
		cx.run_until_parked();
		let session = window.read_with(cx, |this, _| this.session().cloned()).expect("open");
		assert!(session.read_with(cx, |session, _| session.is_busy()));
		cx.simulate_click(button, Modifiers::none());
		assert!(window.read_with(cx, |this, cx| this.is_open(&folder, cx)));
		MainWindow::until_status(&window, cx, |_| true);
		Preferences::click("stop allowing", cx);
		assert_eq!(asked(cx), programs);
		cx.run_until_parked();
		let settings = Settings::load(&file).expect("readable settings");
		assert_eq!(settings.allowed, []);
		open(cx);
		assert_eq!(asked(cx), programs, "it was not answered");
		cx.update(|shown, cx| window.update(cx, |this, cx| this.allow(programs, shown, cx)));
		MainWindow::until(&window, cx, |this, cx| this.is_open(&folder, cx));
		assert_eq!(MainWindow::written(&window, cx), message);
	}

	#[test]
	fn open_test_damaged_settings_are_still_said_after_a_repository_was_opened() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("project", &[("file", b"1\n")]);
		let file = sandbox.root().join("settings.json");
		fs::write(&file, b"{").expect("written");
		let (gooey, mut cx) = MainWindow::started(&sandbox, &file, 0);
		cx.executor().allow_parking();
		let cx = cx.add_empty_window();
		// gooey is started with a folder, or i open one before i have read a word
		let window = MainWindow::shown(&gooey, cx);
		MainWindow::open_and_wait(&window, &folder, cx);
		cx.run_until_parked();
		assert_eq!(
			window.read_with(cx, |window, _| window.notice),
			Some(SettingsError::Broken(1)),
			"the list is gone and nobody says so"
		);
	}

	impl MainWindow {
		/// a window of the app beside the ones that are there, with a repository open in it
		fn beside(gooey: &Gooey, folder: &Path, cx: &mut TestAppContext) -> (AnyWindowHandle, Entity<Self>) {
			let there = cx.windows();
			cx.update(|cx| gooey.open_main_window(Some(folder.to_path_buf()), cx).detach());
			cx.run_until_parked();
			let mut windows = cx.windows().into_iter();
			let window = windows.find(|window| !there.contains(window)).expect("a new window");
			let view = cx.update(|cx| Gooey::view::<Self>(window, cx).expect("a window"));
			let is_read = |this: &Self, cx: &App| {
				let session = this.session().map(|session| session.read(cx));
				session.is_some_and(|session| session.references.ready().is_some())
			};
			Self::until(&view, &mut VisualTestContext::from_window(window, cx), is_read);
			(window, view)
		}

		/// moves a repository from the list of a window, as a yes to the question does
		fn carry_out(this: &Entity<Self>, from: &Path, to: &Path, cx: &mut VisualTestContext) {
			let [from, to] = [from, to].map(Folder::of);
			let list = this.read_with(cx, |this, _| this.repositories.clone());
			list.expect("a list").update(cx, |list, cx| list.carry_out(Move { from, to }, cx));
		}

		/// lists a repository with a name and a group of its own, and answers with the list
		fn list_as_mine(file: &SettingsFile, folder: &Path) -> Repositories {
			let folder = Folder::of(folder);
			file.edit(|settings| {
				let list = &mut settings.repositories;
				list.add(folder.clone());
				list.rename(&folder, "Mine").expect("listed");
				list.set_group(&folder, Some("Work")).expect("listed");
			});
			file.newest().repositories
		}

		/// the name of the undo in the menu
		fn undo_in_menu(cx: &mut TestAppContext) -> String {
			cx.run_until_parked();
			let menus = cx.update(|cx| cx.get_menus()).expect("a menu bar");
			let edit = menus.iter().find(|menu| menu.name == "Edit");
			match edit.expect("a menu").items.first() {
				Some(OwnedMenuItem::Action { name, .. }) => name.clone(),
				_ => panic!("no undo"),
			}
		}
	}

	#[test]
	fn take_settings_test_repository_that_is_put_aside_asks_again_as_well_when_it_comes_back() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("asks", &[("file", b"1\n")]);
		let (gooey, mut cx) = MainWindow::started(&sandbox, &sandbox.root().join("file"), 0);
		let file = gooey.settings_file.clone().expect("settings");
		file.edit(|settings| settings.lines_unasked = true);
		let (window, view) = MainWindow::beside(&gooey, &folder, &mut cx);
		let cx = &mut VisualTestContext::from_window(window, &cx);
		cx.update(|window, cx| view.update(cx, |this, cx| this.show_repositories(window, cx)));
		file.edit(|settings| settings.lines_unasked = false);
		cx.update(|_, cx| cx.set_global(file));
		cx.run_until_parked();
		MainWindow::open_and_wait(&view, &folder, cx);
		view.read_with(cx, |this, cx| {
			let open = this.open.as_ref().and_then(Loaded::ready).expect("open");
			assert!(!open.working_copy.read(cx).lines_unasked);
		});
	}

	#[test]
	fn follow_everywhere_test_every_window_goes_along_and_none_asks_again_what_i_allowed() {
		let sandbox = Sandbox::new();
		let old = sandbox.committed("project", &[("file", b"1\n")]);
		let other = sandbox.committed("other", &[("file", b"1\n")]);
		sandbox.git(&old, &["config", "filter.mine.clean", "cat"]);
		let new = sandbox.root().join("moved");
		let (gooey, mut cx) = MainWindow::started(&sandbox, &sandbox.root().join("file"), 0);
		cx.executor().allow_parking();
		let file = gooey.settings_file.clone().expect("settings");
		// the question is answered once, before there is any window
		let runner = Arc::clone(sandbox.runner());
		let asked = smol::block_on(Repository::open(&old, runner, &[]));
		let Err(Failure::NamesPrograms(asked)) = asked else {
			panic!("no question");
		};
		file.edit(|settings| settings.allowed.push(asked));
		let (_, first) = MainWindow::beside(&gooey, &old, &mut cx);
		let (writes, second) = MainWindow::beside(&gooey, &old, &mut cx);
		let (_, third) = MainWindow::beside(&gooey, &other, &mut cx);
		let message = (String::from("Subject"), String::from("Body"));
		let cx = &mut VisualTestContext::from_window(writes, &cx);
		MainWindow::write(&second, &message, cx);
		MainWindow::carry_out(&first, &old, &new, cx);
		for view in [&first, &second] {
			MainWindow::until(view, cx, |this, cx| {
				assert_eq!(this.asks_for(cx), None);
				this.is_open(&new, cx)
			});
		}
		assert_eq!(MainWindow::written(&second, cx), message);
		third.read_with(cx, |this, cx| assert!(this.is_open(&other, cx)));
	}

	#[test]
	fn follow_everywhere_test_other_window_goes_along_after_the_one_that_moves_was_closed() {
		let sandbox = Sandbox::new();
		let old = sandbox.committed("project", &[("file", b"1\n")]);
		let new = sandbox.root().join("moved");
		let (gooey, mut cx) = MainWindow::started(&sandbox, &sandbox.root().join("file"), 0);
		cx.executor().allow_parking();
		let (moves, first) = MainWindow::beside(&gooey, &old, &mut cx);
		let (writes, second) = MainWindow::beside(&gooey, &old, &mut cx);
		let message = (String::from("Subject"), String::from("Body"));
		let cx = &mut VisualTestContext::from_window(writes, &cx);
		MainWindow::write(&second, &message, cx);
		MainWindow::carry_out(&first, &old, &new, cx);
		moves.update(cx, |_, window, _| window.remove_window()).expect("an open window");
		let list = first.read_with(cx, |this, _| this.repositories.clone());
		let list = list.expect("a list").downgrade();
		drop(first);
		// what nobody holds anymore goes with the next update, and here before the move has begun
		cx.update(|_, _| {});
		assert!(list.upgrade().is_none(), "the window is still there");
		MainWindow::until(&second, cx, |this, cx| this.is_open(&new, cx));
		assert_eq!(MainWindow::written(&second, cx), message);
	}

	#[test]
	fn follow_everywhere_test_worktree_beside_the_repository_still_stages_after_the_move() {
		for in_sight in [true, false] {
			let sandbox = Sandbox::new();
			let old = sandbox.with_other_branch("project");
			let tree = sandbox.linked_tree(&old, "tree", "other");
			let new = sandbox.root().join("moved");
			let (gooey, mut cx) = MainWindow::started(&sandbox, &sandbox.root().join("file"), 0);
			cx.executor().allow_parking();
			let file = gooey.settings_file.clone().expect("settings");
			MainWindow::list_as_mine(&file, &old);
			let (window, view) = MainWindow::beside(&gooey, &tree, &mut cx);
			let cx = &mut VisualTestContext::from_window(window, &cx);
			let message = (String::from("Subject"), String::from("Body"));
			MainWindow::write(&view, &message, cx);
			if !in_sight {
				cx.update(|shown, cx| view.update(cx, |this, cx| this.show_repositories(shown, cx)));
			}
			MainWindow::carry_out(&view, &old, &new, cx);
			let knows_the_new_place = |this: &MainWindow, cx: &App| {
				let session = this.session().map(|session| session.read(cx));
				session.is_some_and(|session| session.repository.is_kept_in(&new))
			};
			if !in_sight {
				MainWindow::until(&view, cx, |this, _| this.kept.is_empty());
				MainWindow::open_and_wait(&view, &tree, cx);
			}
			MainWindow::until(&view, cx, knows_the_new_place);
			assert_eq!(MainWindow::written(&view, cx), message, "{in_sight}");
			fs::write(tree.join("fresh"), "mine\n").expect("written");
			view.update(cx, |this, cx| this.act(Action::StageAll, cx));
			MainWindow::until_status(&view, cx, |_| true);
			assert_eq!(sandbox.text(&tree, &["diff", "--cached", "--name-only"]), "fresh", "{in_sight}");
			assert!(!old.exists(), "something was written at the old place");
		}
	}

	#[test]
	fn follow_everywhere_test_window_goes_along_when_the_repository_was_found_elsewhere() {
		for through_a_link in [false, true] {
			let sandbox = Sandbox::new();
			let link = sandbox.root().join("link");
			symlink(sandbox.root(), &link).expect("a link");
			let old = sandbox.committed("project", &[("file", b"1\n")]);
			let new = sandbox.root().join("moved");
			let listed = match through_a_link {
				true => link.join("project"),
				false => old.clone(),
			};
			let (gooey, mut cx) = MainWindow::started(&sandbox, &sandbox.root().join("file"), 0);
			cx.executor().allow_parking();
			let (window, view) = MainWindow::beside(&gooey, &listed, &mut cx);
			let cx = &mut VisualTestContext::from_window(window, &cx);
			let file = gooey.settings_file.clone().expect("settings");
			let from = Folder::of(&listed);
			file.edit(|settings| {
				settings.repositories = Repositories::default();
				settings.repositories.add(from.clone())
			});
			fs::rename(&old, &new).expect("moved");
			let list = view.read_with(cx, |this, _| this.repositories.clone());
			list.expect("a list").update(cx, |list, cx| list.locate_at(from, new.clone(), cx));
			MainWindow::until(&view, cx, |this, cx| this.is_open(&new, cx));
		}
	}

	#[test]
	fn opened_test_repository_that_is_listed_through_a_link_keeps_its_one_entry() {
		let sandbox = Sandbox::new();
		let link = sandbox.root().join("link");
		symlink(sandbox.root(), &link).expect("a link");
		let folder = sandbox.committed("project", &[("file", b"1\n")]);
		sandbox.git(&folder, &["config", "filter.mine.clean", "cat"]);
		let (gooey, mut cx) = MainWindow::started(&sandbox, &sandbox.root().join("file"), 0);
		cx.executor().allow_parking();
		let file = gooey.settings_file.clone().expect("settings");
		let before = MainWindow::list_as_mine(&file, &link.join("project"));
		let cx = cx.add_empty_window();
		let window = MainWindow::shown(&gooey, cx);
		cx.update(|shown, cx| window.update(cx, |this, cx| this.open(link.join("project"), shown, cx)));
		MainWindow::until(&window, cx, |this, cx| this.asks_for(cx).is_some());
		let asked = window.read_with(cx, |this, cx| this.asks_for(cx));
		let asked = asked.expect("a question");
		cx.update(|shown, cx| window.update(cx, |this, cx| this.allow(asked, shown, cx)));
		MainWindow::until(&window, cx, |this, cx| this.is_open(&folder, cx));
		// the list also remembers what was opened last
		MainWindow::until(&window, cx, |_, _| file.newest().repositories != before);
		assert_eq!(file.newest().repositories.listed(), before.listed());
	}

	#[test]
	fn opened_test_other_window_adds_no_entry_after_a_move_to_a_place_behind_a_link() {
		let sandbox = Sandbox::new();
		let link = sandbox.root().join("link");
		let into = sandbox.root().join("into");
		fs::create_dir(&into).expect("a new folder");
		symlink(&into, &link).expect("a link");
		let old = sandbox.committed("project", &[("file", b"1\n")]);
		let (gooey, mut cx) = MainWindow::started(&sandbox, &sandbox.root().join("file"), 0);
		cx.executor().allow_parking();
		let file = gooey.settings_file.clone().expect("settings");
		MainWindow::list_as_mine(&file, &old);
		let (window, shows) = MainWindow::beside(&gooey, &old, &mut cx);
		let other = sandbox.committed("other", &[("file", b"1\n")]);
		let (_, moves) = MainWindow::beside(&gooey, &other, &mut cx);
		let cx = &mut VisualTestContext::from_window(window, &cx);
		let to = link.join("project");
		MainWindow::carry_out(&moves, &old, &to, cx);
		MainWindow::until(&shows, cx, |this, cx| this.is_open(&into.join("project"), cx));
		// the other repository is the one that was opened last, until this one is opened at its new place
		let last = || {
			let repositories = file.newest().repositories;
			repositories.recent_first()[0].clone()
		};
		MainWindow::until(&shows, cx, |_, _| last().folder != Folder::of(&other));
		let last = last();
		assert_eq!(last.folder, Folder::of(&to));
		assert_eq!((&last.name[..], last.group.as_deref()), ("Mine", Some("Work")));
		assert_eq!(file.newest().repositories.listed().len(), 2);
	}

	#[test]
	fn follow_test_default_folder_that_a_sheet_sets_is_heard_by_every_window_and_saved() {
		let sandbox = Sandbox::new();
		let path = sandbox.root().join("settings.json");
		let (gooey, mut cx) = MainWindow::started(&sandbox, &path, 0);
		let cx = cx.add_empty_window();
		let [first, second] = [(); 2].map(|()| MainWindow::shown(&gooey, cx));
		let file = gooey.settings_file.clone().expect("settings");
		let folder = Folder::of(sandbox.root());
		// what the view does for the sheets of clone and create
		file.edit(|settings| settings.repositories.default_folder = Some(folder.clone()));
		let list = first.read_with(cx, |this, _| this.repositories.clone());
		list.expect("a list").update(cx, |_, cx| cx.emit(Wanted::Save));
		cx.run_until_parked();
		second.read_with(cx, |this, _| {
			let default_folder = &this.settings.repositories.default_folder;
			assert_eq!(default_folder.as_ref(), Some(&folder));
		});
		let saved = Settings::load(&path).expect("readable settings");
		assert_eq!(saved.repositories.default_folder, Some(folder));
	}

	#[test]
	fn show_file_history_test_blame_of_a_repository_that_was_left_changes_nothing_in_another() {
		let sandbox = Sandbox::new();
		let [left, other] = ["left", "other"].map(|name| sandbox.committed(name, &[("file", b"1\n")]));
		let (gooey, mut cx) = MainWindow::started(&sandbox, &sandbox.root().join("file"), 0);
		let (window, view) = MainWindow::beside(&gooey, &left, &mut cx);
		let cx = &mut VisualTestContext::from_window(window, &cx);
		let session = view.read_with(cx, |this, _| this.session().cloned());
		let session = session.expect("open");
		MainWindow::open_and_wait(&view, &other, cx);
		cx.update(|_, cx| session.update(cx, |_, cx| cx.emit(FileHistoryWanted(PathBuf::from("file")))));
		view.read_with(cx, |this, _| assert_eq!(this.section, Section::WorkingCopy));
	}

	#[test]
	fn show_head_branch_test_command_0_shows_what_is_checked_out_and_the_list_leads_back_to_it() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("head");
		let (gooey, mut cx) = MainWindow::started(&sandbox, &sandbox.root().join("file"), 0);
		cx.update(|cx| cx.bind_keys(Gooey::keys()));
		let (window, view) = MainWindow::beside(&gooey, &folder, &mut cx);
		let cx = &mut VisualTestContext::from_window(window, &cx);
		let picked = |cx: &mut VisualTestContext| {
			view.read_with(cx, |this, cx| {
				let open = this.open.as_ref().and_then(Loaded::ready)?;
				this.picked(open, cx).map(OsString::from)
			})
		};
		cx.simulate_keystrokes("cmd-0");
		let main = Some(OsString::from("refs/heads/main"));
		assert_eq!(picked(cx), main);
		cx.simulate_keystrokes("cmd-ctrl-r");
		view.read_with(cx, |this, _| assert!(this.open.is_none()));
		// nothing is open that could have a branch
		cx.simulate_keystrokes("cmd-0");
		view.read_with(cx, |this, _| assert!(this.open.is_none()));
		// opened from the list, the repository shows the branch as it was left, and the key picks it again from another
		// view
		MainWindow::open_and_wait(&view, &folder, cx);
		assert_eq!(picked(cx), main);
		cx.simulate_keystrokes("cmd-1");
		assert_eq!(picked(cx), None);
		cx.simulate_keystrokes("cmd-0");
		assert_eq!(picked(cx), main);
		sandbox.git(&folder, &["checkout", "--quiet", "--detach"]);
		view.update(cx, |this, cx| {
			let session = this.session().expect("open").clone();
			session.update(cx, |session, cx| session.refresh(cx))
		});
		MainWindow::until(&view, cx, |this, cx| {
			let session = this.session().expect("open").read(cx);
			let status = session.status.ready();
			status.is_some_and(|status| matches!(status.head, Head::Detached { .. }))
		});
		cx.simulate_keystrokes("cmd-0");
		let commit = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		assert_eq!(picked(cx), Some(OsString::from(commit)));
	}

	#[test]
	fn navigation_test_bar_names_a_repository_only_while_it_shows_and_repositories_leads_to_the_list() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("project", &[("file", b"1\n")]);
		let (gooey, mut cx) = MainWindow::started(&sandbox, &sandbox.root().join("file"), 0);
		let (window, view) = MainWindow::beside(&gooey, &folder, &mut cx);
		let cx = &mut VisualTestContext::from_window(window, &cx);
		let session = view.read_with(cx, |this, _| this.session().cloned());
		let shown = |cx: &mut VisualTestContext| {
			cx.run_until_parked();
			let is_named = cx.debug_bounds("step repository").is_some();
			(is_named, view.read_with(cx, |this, _| this.title.clone()))
		};
		let inside = "project \u{2013} Working Tree (main \u{2013} 0 Changed Files)";
		assert_eq!(shown(cx), (true, String::from(inside)));
		let first = cx.debug_bounds("step repositories").expect("the first step");
		cx.simulate_click(first.center(), Modifiers::none());
		view.read_with(cx, |this, _| assert!(this.open.is_none()));
		assert_eq!(shown(cx), (false, String::from("Repositories")));
		// the way back is to open it from the list, which starts no second session of it
		MainWindow::open_and_wait(&view, &folder, cx);
		assert_eq!(shown(cx), (true, String::from(inside)));
		view.read_with(cx, |this, _| {
			assert_eq!(this.session().cloned(), session);
			assert!(this.kept.is_empty());
		});
	}

	#[test]
	fn show_repositories_test_what_goes_on_in_a_repository_that_i_left_is_listed_under_its_name_and_can_be_stopped() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("slow", &[("file", b"1\n")]);
		let (gooey, mut cx) = MainWindow::started(&sandbox, &sandbox.root().join("file"), 0);
		let (window, view) = MainWindow::beside(&gooey, &folder, &mut cx);
		let cx = &mut VisualTestContext::from_window(window, &cx);
		let session = view.read_with(cx, |this, _| this.session().cloned().expect("open"));
		let (began, goes_on) = (sandbox.root().join("began"), sandbox.root().join("goes on"));
		let waits = format!("touch '{}'; {}", began.display(), Sandbox::waits_for(&goes_on));
		Sandbox::with_hook(&folder, "pre-commit", &waits);
		let commit = |cx: &mut VisualTestContext| {
			let commit = Action::Commit(String::from("mine"), SignOff::No, Hooks::Run);
			let ticket = session.update(cx, |session, cx| session.act(commit, cx));
			(ticket, &*format!("{}-{ticket}", session.entity_id()).leak())
		};
		fs::write(folder.join("file"), "2\n").expect("written");
		view.update(cx, |this, cx| this.act(Action::StageAll, cx));
		let (_, line) = commit(cx);
		MainWindow::until(&view, cx, |_, _| began.exists());
		cx.update(|window, cx| view.update(cx, |this, cx| this.show_repositories(window, cx)));
		ActivityPanel::settle(cx);
		assert!(cx.debug_bounds(line).is_some(), "the list says nothing of the commit");
		let words = cx.update(|_, cx| MainWindow::listed_name(session.read(cx), cx));
		assert_eq!(words, "slow");
		let stop = cx.debug_bounds(format!("stop {line}").leak()).expect("a button").center();
		cx.simulate_click(stop, Modifiers::none());
		MainWindow::until(&view, cx, |_, cx| !session.read(cx).is_busy());
		assert_eq!(sandbox.text(&folder, &["rev-list", "--count", "HEAD"]), "1");
		// a failure stays until i have read why, which the list shows as well
		Sandbox::with_hook(&folder, "pre-commit", "echo no >&2; exit 1");
		let (ticket, line) = commit(cx);
		MainWindow::until(&view, cx, |_, cx| !session.read(cx).is_busy());
		cx.executor().advance_clock(Duration::from_secs(60));
		ActivityPanel::settle(cx);
		let explain = cx.debug_bounds(format!("explain {line}").leak()).expect("a button").center();
		cx.simulate_click(explain, Modifiers::none());
		MainWindow::until_asked(&view, cx);
		let close = cx.debug_bounds("close").expect("a button").center();
		cx.simulate_click(close, Modifiers::none());
		cx.run_until_parked();
		let is_left = session.read_with(cx, |session, _| session.activity.iter().any(|known| known.ticket == ticket));
		assert!(!is_left, "it is still listed after it was read");
	}

	#[test]
	fn show_repositories_test_commit_that_still_runs_goes_on_to_its_end_in_the_session_that_comes_back() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("slow", &[("file", b"1\n")]);
		let (gooey, mut cx) = MainWindow::started(&sandbox, &sandbox.root().join("file"), 0);
		let (window, view) = MainWindow::beside(&gooey, &folder, &mut cx);
		let cx = &mut VisualTestContext::from_window(window, &cx);
		let session = view.read_with(cx, |this, _| this.session().cloned().expect("open"));
		let is_idle = |cx: &App| {
			let mut activity = session.read(cx).activity.iter();
			activity.all(|activity| activity.result.is_some())
		};
		// a hook that takes its time, as one that runs the tests of a project does
		let (began, goes_on) = (sandbox.root().join("began"), sandbox.root().join("goes on"));
		let waits = format!("touch '{}'; {}", began.display(), Sandbox::waits_for(&goes_on));
		Sandbox::with_hook(&folder, "pre-commit", &waits);
		fs::write(folder.join("file"), "2\n").expect("written");
		view.update(cx, |this, cx| this.act(Action::StageAll, cx));
		MainWindow::until(&view, cx, |_, cx| is_idle(cx));
		view.update(cx, |this, cx| {
			this.act(Action::Commit(String::from("mine"), SignOff::No, Hooks::Run), cx);
		});
		MainWindow::until(&view, cx, |_, _| began.exists());
		cx.update(|window, cx| view.update(cx, |this, cx| this.show_repositories(window, cx)));
		view.read_with(cx, |this, _| assert!(this.open.is_none()));
		fs::write(&goes_on, "").expect("written");
		MainWindow::until(&view, cx, |_, cx| is_idle(cx));
		assert_eq!(sandbox.text(&folder, &["log", "-1", "--format=%s"]), "mine");
		MainWindow::open_and_wait(&view, &folder, cx);
		view.read_with(cx, |this, _| {
			assert_eq!(this.session(), Some(&session));
			assert!(this.kept.is_empty());
		});
	}

	#[test]
	fn toolbar_test_buttons_stand_evenly_and_stay_where_they_are_when_the_view_changes() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("project", &[("file", b"1\n")]);
		let (gooey, mut cx) = MainWindow::started(&sandbox, &sandbox.root().join("file"), 0);
		let (window, view) = MainWindow::beside(&gooey, &folder, &mut cx);
		let cx = &mut VisualTestContext::from_window(window, &cx);
		let (mut widest, mut pushed) = (Vec::new(), Vec::new());
		// a letter is wider in a test, so the first one is tighter than the 800 points of the smallest window
		for width in [920., 1000., 1280., 1900.] {
			cx.simulate_resize(size(px(width), px(600.)));
			let mut drawn = |section: Section| {
				cx.update(|window, cx| {
					view.update(cx, |this, cx| this.show(section, window, cx));
				});
				cx.run_until_parked();
				[
					"toolbar Open",
					"toolbar Fetch",
					"toolbar Pull",
					"toolbar Push",
					"toolbar Apply Stash",
					"toolbar Stash",
					"toolbar Merge",
					"toolbar Rebase",
					"toolbar Finder",
					"toolbar Terminal",
					"toolbar Activity",
					"toolbar Undo",
					"toolbar Refresh",
				]
				.map(|button| cx.debug_bounds(button).expect("a button"))
			};
			let working_copy = drawn(Section::WorkingCopy);
			let buttons = drawn(Section::History);
			// what makes room for the field where the window is too narrow for both comes back without it
			if width >= 1280. {
				assert_eq!(working_copy[..12], buttons[..12], "{width}");
			}
			let ends = |buttons: &[Bounds<Pixels>]| buttons[11].right() - buttons[0].left();
			assert!(ends(&working_copy) >= ends(&buttons), "{width}");
			if width >= 1000. {
				widest.push(ends(&working_copy));
			}
			pushed.push((ends(&working_copy), working_copy[12].left() - working_copy[11].right()));
			let apart = |place: usize| buttons[place + 1].left() - buttons[place].right();
			let within = [1, 2, 4, 6, 8, 9, 10].map(apart);
			let between = [0, 3, 5, 7].map(apart);
			// a point can be cut in two
			for gaps in [&within[..], &between[..]] {
				let first = gaps[0];
				assert!(gaps.iter().all(|gap| (*gap - first).abs() <= px(1.)), "{gaps:?}");
			}
			assert!(between[0] > within[0], "{width}");
			assert!(buttons[12].left() >= buttons[11].right(), "{width}");
			// room for the search field is only kept where there is one
			let beside = |refresh: Bounds<Pixels>| px(width) - refresh.right();
			let (without, with) = (beside(working_copy[12]), beside(buttons[12]));
			assert!(without <= px(16.), "{width}: {without:?}");
			assert!(with >= px(128.) && with <= px(316.), "{width}: {with:?}");
		}
		// nothing pushes them together as long as there is room for all of them
		assert!(widest.iter().all(|width| *width == widest[0]), "{widest:?}");
		// and where there is not, no room is left between them and refresh, which is what pushes them
		let touches = |(ends, gap): &(Pixels, Pixels)| *ends == widest[0] || *gap <= px(9.);
		assert!(pushed.iter().all(touches), "{pushed:?}");
	}

	#[test]
	fn toolbar_test_undo_takes_back_what_the_menu_names_and_rests_while_there_is_nothing() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("undone", &[("file", b"1\n")]);
		fs::write(folder.join("file"), "2\n").expect("written");
		let (gooey, mut cx) = MainWindow::started(&sandbox, &sandbox.root().join("file"), 0);
		let (window, view) = MainWindow::beside(&gooey, &folder, &mut cx);
		let cx = &mut VisualTestContext::from_window(window, &cx);
		let click = |cx: &mut VisualTestContext| {
			cx.run_until_parked();
			let button = cx.debug_bounds("toolbar Undo").expect("a button");
			cx.simulate_click(button.center(), Modifiers::default());
			cx.run_until_parked();
		};
		let is_over = |this: &MainWindow, cx: &App| {
			let session = this.session().expect("open").read(cx);
			!session.is_busy()
		};
		click(cx);
		MainWindow::until(&view, cx, is_over);
		view.update(cx, |this, cx| {
			assert_eq!(this.undoable(cx), None);
			let session = this.session().expect("open").clone();
			assert!(session.read(cx).activity.is_empty());
			session.update(cx, |session, cx| {
				session.act(Action::StageAll, cx);
			});
			// what comes back is not known as long as the change goes on
			assert_eq!(this.undo_button(cx), None);
		});
		MainWindow::until(&view, cx, is_over);
		view.read_with(cx, |this, cx| {
			let words = this.undo_button(cx);
			assert_eq!(words.as_deref(), Some("Undo Stage file"));
		});
		let staged = ["diff", "--cached", "--name-only"];
		assert_eq!(sandbox.text(&folder, &staged), "file");
		click(cx);
		MainWindow::until(&view, cx, |this, cx| is_over(this, cx) && this.undo_button(cx).is_none());
		assert_eq!(sandbox.text(&folder, &staged), "");
	}

	#[test]
	fn toolbar_test_undo_takes_back_what_its_tooltip_names_also_while_the_cursor_is_in_a_message() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("typing", &[("file", b"1\n")]);
		fs::write(folder.join("file"), "2\n").expect("written");
		let (gooey, mut cx) = MainWindow::started(&sandbox, &sandbox.root().join("file"), 0);
		let (window, view) = MainWindow::beside(&gooey, &folder, &mut cx);
		let cx = &mut VisualTestContext::from_window(window, &cx);
		let is_over = |this: &MainWindow, cx: &App| {
			let session = this.session().expect("open").read(cx);
			!session.is_busy()
		};
		view.update(cx, |this, cx| {
			let session = this.session().expect("open").clone();
			session.update(cx, |session, cx| {
				session.act(Action::StageAll, cx);
			});
		});
		MainWindow::until(&view, cx, |this, cx| is_over(this, cx) && this.undo_button(cx).is_some());
		cx.dispatch_action(FocusCommit);
		cx.simulate_input("typed");
		cx.run_until_parked();
		assert_eq!(MainWindow::written(&view, cx).0, "typed");
		let button = cx.debug_bounds("toolbar Undo").expect("a button");
		cx.simulate_click(button.center(), Modifiers::default());
		MainWindow::until(&view, cx, is_over);
		// the button said undo stage file, so that is what goes, and never a word of the message
		assert_eq!(MainWindow::written(&view, cx).0, "typed");
		let staged = ["diff", "--cached", "--name-only"];
		assert_eq!(sandbox.text(&folder, &staged), "");
	}

	#[test]
	fn undo_button_test_action_that_was_cut_off_or_can_not_be_read_can_still_be_undone() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("cut off", &[("file", b"1\n")]);
		// an action that was cut off before it did anything keeps its name
		let entry = sandbox.died_before(&folder, "Commit");
		let mut app = TestAppContext::single();
		let (window, mut cx) = MainWindow::opened(&sandbox, &folder, &mut app);
		let cx = &mut cx;
		let says = |words: &str, cx: &mut VisualTestContext| {
			let session = window.read_with(cx, |this, _| this.session().cloned());
			session.expect("open").update(cx, Session::refresh);
			MainWindow::until(&window, cx, |this, cx| this.undo_button(cx).as_deref() == Some(words));
		};
		says("Undo Commit", cx);
		// one that nobody can read has no name, and a click says what is wrong with it
		let entry = folder.join(format!(".git/gooey/undo/{entry:020}.json"));
		fs::write(entry, "{").expect("written");
		says("Undo", cx);
	}

	#[test]
	fn show_test_commit_that_ends_leaves_the_keyboard_to_a_sheet_or_a_field_that_has_it_by_then() {
		for place in ["sheet", "search", "other repository"] {
			let sandbox = Sandbox::new();
			let folder = sandbox.committed(place, &[("file", b"1\n")]);
			sandbox.commit(&folder, "file", "2\n");
			fs::write(folder.join("file"), "3\n").expect("written");
			fs::write(folder.join("other"), "mine\n").expect("written");
			sandbox.git(&folder, &["add", "file"]);
			let goes_on = sandbox.root().join("goes on");
			Sandbox::with_hook(&folder, "pre-commit", &Sandbox::waits_for(&goes_on));
			let mut app = TestAppContext::single();
			let (window, mut cx) = MainWindow::opened(&sandbox, &folder, &mut app);
			let cx = &mut cx;
			cx.dispatch_action(FocusCommit);
			cx.simulate_input("made");
			cx.simulate_keystrokes("cmd-enter");
			let count = || sandbox.text(&folder, &["rev-list", "--count", "HEAD"]);
			match place {
				"sheet" => cx.dispatch_action(CreateNewTag),
				"other repository" => {
					let other = sandbox.committed("shown", &[("file", b"1\n")]);
					window.update_in(cx, |main, window, cx| main.open(other.clone(), window, cx));
					MainWindow::until(&window, cx, |main, cx| main.is_open(&other, cx));
					MainWindow::until_status(&window, cx, |_| true);
					cx.dispatch_action(FocusCommit);
					cx.simulate_input("mine");
				}
				_ => {
					cx.simulate_keystrokes("cmd-2");
					cx.run_until_parked();
					let field = cx.debug_bounds("search field").expect("a field");
					cx.simulate_click(field.center(), Modifiers::none());
				}
			}
			cx.run_until_parked();
			let held = cx.update(|window, cx| window.focused(cx));
			assert!(held.is_some(), "{place}");
			assert_eq!(count(), "2", "{place}");
			fs::write(goes_on, "").expect("written");
			MainWindow::until_status(&window, cx, |_| count() == "3");
			assert!(cx.update(|window, cx| window.focused(cx)) == held, "{place}");
			cx.simulate_keystrokes("space");
			MainWindow::until_status(&window, cx, |_| true);
			let staged = sandbox.text(&folder, &["diff", "--cached", "--name-only"]);
			assert_eq!(staged, "", "{place}");
		}
	}

	#[test]
	fn show_test_what_i_write_as_a_change_stops_in_a_conflict_never_reaches_the_files() {
		// the area for a message gives way to the banner, and what is still typed for it goes nowhere
		for (place, reaches) in [("sheet", false), ("message", false), ("files", true)] {
			let sandbox = Sandbox::new();
			let folder = sandbox.with_two_sides(place);
			let mut app = TestAppContext::single();
			let (window, mut cx) = MainWindow::opened(&sandbox, &folder, &mut app);
			let cx = &mut cx;
			cx.simulate_keystrokes("cmd-1");
			if place == "message" {
				cx.dispatch_action(FocusCommit);
			}
			cx.run_until_parked();
			let session = window.read_with(cx, |main, _| main.session().cloned());
			let session = session.expect("open");
			let merge = Action::Merge(OsString::from("refs/heads/topic"), MergeCommit::WhenNeeded);
			session.update(cx, |session, cx| session.act(merge, cx));
			if place == "sheet" {
				cx.dispatch_action(CreateNewTag);
			}
			let held = cx.update(|window, cx| window.focused(cx));
			MainWindow::until(&window, cx, |_, cx| {
				let session = session.read(cx);
				!session.is_busy() && session.waits().is_some()
			});
			if place == "sheet" {
				assert!(cx.update(|window, cx| window.focused(cx)) == held);
			}
			cx.simulate_keystrokes("down space");
			MainWindow::until_status(&window, cx, |_| true);
			let unmerged = sandbox.text(&folder, &["ls-files", "--unmerged"]);
			assert_eq!(unmerged.is_empty(), reaches, "{place}");
		}
	}

	#[test]
	fn toolbar_test_activity_opens_its_one_window_also_from_the_list_of_repositories() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("logged", &[("file", b"1\n")]);
		let (gooey, mut app) = MainWindow::started(&sandbox, &sandbox.root().join("file"), 0);
		app.update(|cx| {
			cx.bind_keys(Gooey::keys());
			gooey.open_windows_when_asked(cx);
		});
		let (window, view) = MainWindow::beside(&gooey, &folder, &mut app);
		let mut cx = VisualTestContext::from_window(window, &app);
		cx.simulate_keystrokes("cmd-ctrl-r");
		view.read_with(&cx, |this, _| assert!(this.open.is_none()));
		for _ in 0..2 {
			let button = cx.debug_bounds("toolbar Activity").expect("a button");
			cx.simulate_click(button.center(), Modifiers::default());
			cx.run_until_parked();
			assert_eq!(app.windows().len(), 2);
		}
	}

	#[test]
	fn toolbar_test_terminal_opens_in_the_folder_of_the_repository_that_is_open() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("project", &[("file", b"1\n")]);
		let program = sandbox.root().join("open");
		fs::write(&program, "#!/bin/sh\necho \"$@\" > asked\n").expect("written");
		Sandbox::make_executable(&program);
		let (gooey, mut cx) = MainWindow::started(&sandbox, &sandbox.root().join("file"), 0);
		let (window, view) = MainWindow::beside(&gooey, &folder, &mut cx);
		let cx = &mut VisualTestContext::from_window(window, &cx);
		cx.simulate_resize(size(px(1200.), px(800.)));
		cx.run_until_parked();
		let button = cx.debug_bounds("toolbar Terminal").expect("a button");
		cx.simulate_click(button.center(), Modifiers::default());
		let asked = folder.join("asked");
		MainWindow::until(&view, cx, |_, _| fs::read_to_string(&asked).is_ok_and(|asked| asked == "-a Terminal .\n"));
	}

	#[test]
	fn toolbar_test_press_that_moves_a_little_before_it_is_let_go_is_a_click_and_moves_no_window() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("drift", &[("file", b"1\n")]);
		let program = sandbox.root().join("open");
		fs::write(&program, "#!/bin/sh\necho \"$@\" > asked\n").expect("written");
		Sandbox::make_executable(&program);
		let (gooey, mut cx) = MainWindow::started(&sandbox, &sandbox.root().join("file"), 0);
		let (window, view) = MainWindow::beside(&gooey, &folder, &mut cx);
		let cx = &mut VisualTestContext::from_window(window, &cx);
		cx.simulate_resize(size(px(1200.), px(800.)));
		cx.run_until_parked();
		let pressed = cx.debug_bounds("toolbar Terminal").expect("a button");
		let pressed = pressed.center();
		// the bar that the buttons stand in takes a press that moves for a move of the window, and the window
		// that moves keeps the release to itself
		let let_go = pressed + point(px(1.), px(0.));
		cx.simulate_mouse_down(pressed, MouseButton::Left, Modifiers::none());
		cx.simulate_mouse_move(let_go, Some(MouseButton::Left), Modifiers::none());
		cx.simulate_mouse_up(let_go, MouseButton::Left, Modifiers::none());
		let asked = folder.join("asked");
		MainWindow::until(&view, cx, |_, _| fs::read_to_string(&asked).is_ok_and(|asked| asked == "-a Terminal .\n"));
	}

	#[test]
	fn set_undo_test_menu_names_the_undo_of_the_window_in_front_and_of_no_other() {
		let sandbox = Sandbox::new();
		let [one, two] = ["one", "two"].map(|name| sandbox.committed(name, &[("file", b"1\n")]));
		fs::write(one.join("file"), "2\n").expect("written");
		let (gooey, mut cx) = MainWindow::started(&sandbox, &sandbox.root().join("file"), 0);
		let (behind, first) = MainWindow::beside(&gooey, &one, &mut cx);
		let (front, _) = MainWindow::beside(&gooey, &two, &mut cx);
		let bring = |window: AnyWindowHandle, cx: &mut TestAppContext| {
			window.update(cx, |_, window, _| window.activate_window()).expect("an open window");
			MainWindow::undo_in_menu(cx)
		};
		assert_eq!(bring(front, &mut cx), "Undo");
		first.update(&mut cx, |this, cx| this.act(Action::StageAll, cx));
		let mut cx = VisualTestContext::from_window(behind, &cx);
		// while the change runs there is something to take back that has no name yet
		MainWindow::until(&first, &mut cx, |this, cx| this.undoable(cx).is_some_and(|title| !title.is_empty()));
		assert_eq!(MainWindow::undo_in_menu(&mut cx), "Undo");
		let named = bring(behind, &mut cx);
		assert!(named.starts_with("Undo Stage"), "{named}");
		assert_eq!(bring(front, &mut cx), "Undo");
	}

	#[test]
	fn set_undo_test_list_goes_along_with_a_repository_that_opens_behind_it() {
		let sandbox = Sandbox::new();
		let folders = ["first", "second", "third"];
		let [first, second, third] = folders.map(|name| {
			let folder = sandbox.committed(name, &[("file", b"1\n")]);
			let branch = Action::CreateBranch(NewBranch {
				name: OsString::from(name),
				start: OsString::from("main"),
				tracks: false,
				checks_out: false,
			});
			sandbox.apply(&folder, branch).expect("made");
			folder
		});
		let (gooey, mut cx) = MainWindow::started(&sandbox, &sandbox.root().join("file"), 0);
		cx.executor().allow_parking();
		let (_, other) = MainWindow::beside(&gooey, &third, &mut cx);
		let (window, main) = MainWindow::beside(&gooey, &first, &mut cx);
		let there = cx.windows();
		let cx = &mut VisualTestContext::from_window(window, &cx);
		cx.update(|window, _| window.activate_window());
		cx.run_until_parked();
		cx.update(|_, cx| UndoWindow::open(cx));
		cx.run_until_parked();
		let mut windows = cx.windows().into_iter();
		let list = windows.find(|window| !there.contains(window));
		let list = list.expect("the list");
		list.update(cx, |_, window, _| window.activate_window()).expect("an open window");
		cx.run_until_parked();
		cx.update(|window, cx| main.update(cx, |this, cx| this.open(second.clone(), window, cx)));
		// the window behind both has something to draw while the repository is still on its way
		other.update(cx, |_, cx| cx.notify());
		MainWindow::until(&main, cx, |this, cx| this.is_open(&second, cx));
		assert_eq!(cx.update(|_, cx| cx.active_window()), Some(list));
		let title = |cx: &mut VisualTestContext| VisualTestContext::from_window(list, cx).window_title();
		assert_eq!(title(cx).as_deref(), Some("Undo History \u{2013} second"));
		other.update(cx, |_, cx| cx.notify());
		cx.run_until_parked();
		assert_eq!(title(cx).as_deref(), Some("Undo History \u{2013} second"));
	}

	#[test]
	fn new_test_window_that_closes_behind_another_leaves_the_undo_of_that_one_in_the_menu() {
		let sandbox = Sandbox::new();
		let [one, two] = ["one", "two"].map(|name| sandbox.committed(name, &[("file", b"1\n")]));
		fs::write(one.join("file"), "2\n").expect("written");
		let (gooey, mut cx) = MainWindow::started(&sandbox, &sandbox.root().join("file"), 0);
		let (behind, held) = MainWindow::beside(&gooey, &two, &mut cx);
		let other = held.downgrade();
		drop(held);
		let (front, view) = MainWindow::beside(&gooey, &one, &mut cx);
		front.update(&mut cx, |_, window, _| window.activate_window()).expect("an open window");
		view.update(&mut cx, |this, cx| this.act(Action::StageAll, cx));
		MainWindow::until(&view, &mut VisualTestContext::from_window(front, &cx), |this, cx| {
			this.undoable(cx).is_some_and(|title| !title.is_empty())
		});
		let named = MainWindow::undo_in_menu(&mut cx);
		assert!(named.starts_with("Undo Stage"), "{named}");
		let close = |window: AnyWindowHandle, cx: &mut TestAppContext| {
			window.update(cx, |_, window, _| window.remove_window()).expect("an open window");
			MainWindow::undo_in_menu(cx)
		};
		assert_eq!(close(behind, &mut cx), named);
		// a window that something still holds would not have touched the menu at all
		assert!(other.upgrade().is_none());
		// nothing is left to take back once the last one is gone
		drop(view);
		assert_eq!(close(front, &mut cx), "Undo");
	}

	#[test]
	fn render_test_option_that_is_let_go_while_a_sheet_is_open_turns_the_button_back() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("sheet", &[("file", b"1\n")]);
		let mut app = TestAppContext::single();
		let (main, mut cx) = MainWindow::opened(&sandbox, &folder, &mut app);
		let cx = &mut cx;
		cx.update(|window, _| window.activate_window());
		main.update_in(cx, |main, window, cx| main.show(Section::WorkingCopy, window, cx));
		let shown = |cx: &mut VisualTestContext| {
			cx.run_until_parked();
			["stage all", "unstage all"].map(|words| cx.debug_bounds(words).is_some())
		};
		assert_eq!(shown(cx), [true, false]);
		// as after a branch was dropped with the key held, which opens the sheet of a rebase
		cx.simulate_modifiers_change(Modifiers::alt());
		assert_eq!(shown(cx), [false, true]);
		cx.update(|window, cx| window.dispatch_action(Box::new(CreateNewBranch), cx));
		MainWindow::until_asked(&main, cx);
		cx.simulate_modifiers_change(Modifiers::none());
		assert_eq!(shown(cx), [true, false], "it still says Unstage All");
	}

	#[test]
	fn render_test_option_that_is_pressed_over_a_sheet_counts_once_the_sheet_is_closed() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("over a sheet", &[("file", b"1\n")]);
		let mut app = TestAppContext::single();
		let (main, mut cx) = MainWindow::opened(&sandbox, &folder, &mut app);
		let cx = &mut cx;
		cx.update(|window, _| window.activate_window());
		main.update_in(cx, |main, window, cx| main.show(Section::WorkingCopy, window, cx));
		let shown = |cx: &mut VisualTestContext| {
			cx.run_until_parked();
			["stage all", "unstage all"].map(|words| cx.debug_bounds(words).is_some())
		};
		cx.update(|window, cx| window.dispatch_action(Box::new(CreateNewBranch), cx));
		MainWindow::until_asked(&main, cx);
		cx.simulate_modifiers_change(Modifiers::alt());
		// whatever draws the window anew must not leave it behind the sheet either
		cx.update(|window, _| window.refresh());
		assert_eq!(shown(cx), [true, false]);
		cx.update(|window, cx| window.close_dialog(cx));
		assert_eq!(shown(cx), [false, true], "the key is still held");
		cx.simulate_modifiers_change(Modifiers::none());
		assert_eq!(shown(cx), [true, false]);
	}

	#[test]
	fn toolbar_test_nothing_goes_to_a_remote_without_an_open_repository() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("remote");
		let (gooey, mut app) = MainWindow::started(&sandbox, &sandbox.root().join("file"), 0);
		let asked = Rc::new(Cell::new(0));
		app.update(|cx| {
			cx.bind_keys(Gooey::keys());
			// what the window does not answer itself arrives here
			let (fetch, pull, push) = (asked.clone(), asked.clone(), asked.clone());
			cx.on_action(move |_: &Fetch, _| fetch.set(fetch.get() + 1));
			cx.on_action(move |_: &Pull, _| pull.set(pull.get() + 1));
			cx.on_action(move |_: &Push, _| push.set(push.get() + 1));
		});
		let (window, view) = MainWindow::beside(&gooey, &folder, &mut app);
		let cx = &mut VisualTestContext::from_window(window, &app);
		cx.simulate_resize(size(px(1200.), px(800.)));
		cx.run_until_parked();
		let buttons = ["toolbar Fetch", "toolbar Pull", "toolbar Push"];
		for button in buttons {
			let place = cx.debug_bounds(button).expect("a button").center();
			cx.simulate_click(place, Modifiers::none());
			MainWindow::until_asked(&view, cx);
			cx.simulate_keystrokes("escape");
			cx.run_until_parked();
		}
		cx.simulate_keystrokes("cmd-ctrl-r");
		view.read_with(cx, |this, _| assert!(this.open.is_none()));
		cx.run_until_parked();
		for button in buttons {
			let place = cx.debug_bounds(button).expect("a button").center();
			cx.simulate_click(place, Modifiers::none());
			cx.run_until_parked();
			assert!(!cx.update(|window, cx| window.has_active_dialog(cx)));
		}
		assert_eq!(asked.get(), 0);
	}

	#[test]
	fn refresh_test_list_of_repositories_looks_by_itself_and_the_button_rests_there() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("away", &[("file", b"1\n")]);
		let mut app = TestAppContext::single();
		let (main, mut cx) = MainWindow::opened(&sandbox, &folder, &mut app);
		let cx = &mut cx;
		let can_refresh = |cx: &mut VisualTestContext| cx.update(|window, cx| window.is_action_available(&Refresh, cx));
		cx.run_until_parked();
		assert!(can_refresh(cx));
		cx.simulate_keystrokes("cmd-ctrl-r");
		cx.run_until_parked();
		assert!(!can_refresh(cx));
		let is_missing = |cx: &mut VisualTestContext| cx.debug_bounds("missing away").is_some();
		assert!(!is_missing(cx));
		// another window adds a repository to the settings that all of them share
		let added = sandbox.committed("added", &[("file", b"1\n")]);
		let file = main.read_with(cx, |main, _| main.settings_file.clone());
		file.expect("settings").edit(|settings| settings.repositories.add(Folder::of(&added)));
		cx.run_until_parked();
		assert_eq!(cx.debug_bounds("row added"), None);
		let elsewhere = sandbox.root().join("elsewhere");
		for (from, to, gone) in [(&folder, &elsewhere, true), (&elsewhere, &folder, false)] {
			fs::rename(from, to).expect("moved");
			cx.deactivate_window();
			cx.run_until_parked();
			assert_eq!(is_missing(cx), !gone);
			cx.update(|window, _| window.activate_window());
			let began = Instant::now();
			while is_missing(cx) != gone {
				assert!(began.elapsed() < Duration::from_secs(20), "never seen");
				cx.run_until_parked();
				thread::sleep(Duration::from_millis(5));
			}
		}
		assert!(cx.debug_bounds("row added").is_some());
	}

	#[test]
	fn toolbar_test_search_field_is_as_tall_as_it_is_meant_to_be_and_in_line_with_the_buttons() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("search", &[("file", b"1\n")]);
		let (gooey, mut cx) = MainWindow::started(&sandbox, &sandbox.root().join("file"), 0);
		let (window, view) = MainWindow::beside(&gooey, &folder, &mut cx);
		let cx = &mut VisualTestContext::from_window(window, &cx);
		for width in [800., 920., 1280., 1900.] {
			cx.simulate_resize(size(px(width), px(600.)));
			for section in [Section::History, Section::Stashes] {
				cx.update(|window, cx| {
					view.update(cx, |this, cx| this.show(section, window, cx));
				});
				cx.run_until_parked();
				let field = cx.debug_bounds("search field").expect("a field");
				let button = cx.debug_bounds("toolbar Refresh").expect("a button");
				// 6 points more than the 19.5 that it had
				assert_eq!(field.size.height, px(25.5));
				assert!((field.center().y - button.center().y).abs() <= px(0.5));
				assert!(field.size.width >= px(120.), "{width}");
				if width >= 1280. {
					assert_eq!(field.size.width, px(300.), "{width}");
				}
			}
		}
	}

	#[test]
	fn pick_all_test_every_file_in_sight_is_picked_and_only_space_stages_them() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("every one", &[("a", b"1\n"), ("same", b"1\n")]);
		fs::create_dir(folder.join("in")).expect("a folder");
		for name in ["a", "in/b", "new"] {
			fs::write(folder.join(name), "2\n").expect("written");
		}
		let start = sandbox.snapshot(&folder);
		let mut app = TestAppContext::single();
		let (view, mut cx) = MainWindow::opened(&sandbox, &folder, &mut app);
		let cx = &mut cx;
		let staged = |cx: &mut VisualTestContext, count: usize| {
			cx.simulate_keystrokes("space");
			MainWindow::until_status(&view, cx, |status| {
				let files = status.files.iter();
				files.filter(|file| file.state.is_staged_whole()).count() == count
			});
		};
		for layout in [FileView::List, FileView::Tree, FileView::AllFiles] {
			let working_copy = view.read_with(cx, |view, _| view.ready().expect("an open one").working_copy.clone());
			working_copy.update(cx, |files, cx| files.set_view(layout, cx));
			for _ in 0..40 {
				cx.run_until_parked();
				thread::sleep(Duration::from_millis(5));
			}
			// also while something else in the window has the keyboard, which the files have from then on
			cx.update(|window, cx| view.read(cx).focus.clone().focus(window, cx));
			cx.simulate_keystrokes("cmd-a");
			assert_eq!(sandbox.snapshot(&folder), start, "{layout:?}");
			staged(cx, 3);
			staged(cx, 0);
			// and a click on one lets go of the others
			let one = cx.debug_bounds("file a").expect("a row").center();
			cx.simulate_click(one, Modifiers::none());
			staged(cx, 1);
			staged(cx, 0);
		}
		// in a text the key belongs to the text
		cx.simulate_keystrokes("cmd-shift-c");
		cx.simulate_input("words");
		cx.simulate_keystrokes("cmd-a");
		cx.simulate_input("x");
		let subject = view.read_with(cx, |view, cx| {
			let open = view.ready().expect("an open one");
			let commit_area = open.working_copy.read(cx).commit_area().expect("an area").clone();
			commit_area.read(cx).typed(cx).0
		});
		assert_eq!(subject, "x");
		// and in the history there is nothing for it to do
		cx.simulate_keystrokes("cmd-2 cmd-a");
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn toolbar_test_badge_says_what_is_searched_until_a_backspace_with_nothing_before_it() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("badge", &[("file", b"1\n")]);
		let mut app = TestAppContext::single();
		let (view, mut cx) = MainWindow::opened(&sandbox, &folder, &mut app);
		let cx = &mut cx;
		cx.update(|window, cx| view.update(cx, |this, cx| this.show(Section::History, window, cx)));
		let badges = |cx: &mut VisualTestContext| {
			cx.run_until_parked();
			["Message", "Author", "Committer", "Hash", "File"]
				.map(|kind| (kind, format!("badge {kind}").leak()))
				.into_iter()
				.filter_map(|(kind, selector)| cx.debug_bounds(selector).map(|_| kind))
				.collect::<Vec<_>>()
		};
		let words = |cx: &mut VisualTestContext| {
			view.read_with(cx, |this, cx| {
				let open = this.ready().expect("open");
				String::from(&*open.history.read(cx).searched(cx))
			})
		};
		let choose = |downs: &str, cx: &mut VisualTestContext| {
			cx.run_until_parked();
			let field = cx.debug_bounds("search field").expect("a field");
			let magnifier = point(field.left() + px(16.), field.center().y);
			cx.simulate_click(magnifier, Modifiers::none());
			cx.run_until_parked();
			cx.simulate_keystrokes(downs);
			cx.simulate_keystrokes("enter");
		};
		assert_eq!(badges(cx), [""; 0]);
		// the list had the keys, and the field has them as soon as a kind is chosen
		choose("down down", cx);
		assert_eq!(badges(cx), ["Author"]);
		// the badge stands where the magnifier was and opens the same menu
		choose("down down down down", cx);
		assert_eq!(badges(cx), ["Hash"]);
		choose("down down", cx);
		assert_eq!(badges(cx), ["Author"]);
		cx.simulate_input("test");
		assert_eq!(words(cx), "test");
		// a letter goes first, and the badge only when there is none before the cursor
		cx.simulate_keystrokes("backspace");
		assert_eq!((words(cx), badges(cx)), (String::from("tes"), vec!["Author"]));
		cx.simulate_keystrokes("home shift-right backspace");
		assert_eq!((words(cx), badges(cx)), (String::from("es"), vec!["Author"]));
		cx.simulate_keystrokes("backspace");
		assert_eq!((words(cx), badges(cx)), (String::from("es"), vec![]));
		// the words stay and are looked for in the messages
		let heading = |cx: &mut VisualTestContext| {
			view.read_with(cx, |this, cx| {
				let open = this.ready().expect("open");
				open.history.read(cx).title(cx)
			})
		};
		assert_eq!(heading(cx), "Message: es");
		// once more does nothing, and the field still has the keys
		cx.simulate_keystrokes("backspace");
		cx.simulate_input("y");
		assert_eq!((words(cx), badges(cx)), (String::from("yes"), vec![]));
	}

	#[test]
	fn toolbar_test_longest_badge_leaves_room_to_type_in_a_narrow_window() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("narrow", &[("file", b"1\n")]);
		let mut app = TestAppContext::single();
		let (view, mut cx) = MainWindow::opened(&sandbox, &folder, &mut app);
		let cx = &mut cx;
		cx.update(|window, cx| {
			view.update(cx, |this, cx| {
				this.show(Section::History, window, cx);
				let history = this.ready().expect("open").history.clone();
				history.update(cx, |history, cx| history.search_committers(window, cx));
			})
		});
		for width in [800., 860., 900., 920., 1000., 1280.] {
			cx.simulate_resize(size(px(width), px(600.)));
			cx.run_until_parked();
			let field = cx.debug_bounds("search field").expect("a field");
			let badge = cx.debug_bounds("badge Committer").expect("a badge");
			let refresh = cx.debug_bounds("toolbar Refresh").expect("a button");
			let undo = cx.debug_bounds("toolbar Undo").expect("a button");
			assert!(undo.right() <= refresh.left(), "{width}");
			assert!(refresh.right() <= field.left(), "{width}");
			// a letter is wider in a test, so a window has to be wider here for the same buttons
			if width >= 900. {
				assert!(field.right() <= px(width), "{width}");
			}
			assert!(field.right() - badge.right() >= px(40.), "{width}");
			assert!(badge.top() >= field.top() && badge.bottom() <= field.bottom());
			assert_eq!(field.size.height, px(25.5));
		}
	}

	#[test]
	fn open_test_files_have_the_keys_again_after_the_way_back_from_the_list() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("keys", &[("a", b"1\n"), ("b", b"1\n")]);
		for name in ["a", "b"] {
			fs::write(folder.join(name), "2\n").expect("written");
		}
		let mut app = TestAppContext::single();
		let (view, mut cx) = MainWindow::opened(&sandbox, &folder, &mut app);
		let cx = &mut cx;
		let staged = |cx: &mut VisualTestContext| {
			cx.simulate_keystrokes("space");
			for _ in 0..40 {
				cx.run_until_parked();
				thread::sleep(Duration::from_millis(5));
			}
			sandbox.text(&folder, &["diff", "--cached", "--name-only"])
		};
		cx.simulate_keystrokes("down");
		assert_eq!(staged(cx), "a");
		assert_eq!(staged(cx), "");
		cx.update(|window, cx| view.update(cx, |this, cx| this.show_repositories(window, cx)));
		cx.run_until_parked();
		MainWindow::open_and_wait(&view, &folder, cx);
		MainWindow::until_status(&view, cx, |status| status.files.len() == 2);
		// the same file is still picked
		assert_eq!(staged(cx), "a");
	}

	impl Gooey {
		/// the entries of the menus with these names, or of all of them where none is named
		fn entries_of(menus: &[&str], tool: Tool) -> Vec<(String, Box<dyn gpui::Action>)> {
			let all = Self::menus("Undo", tool).into_iter();
			let named = all.filter(|menu| menus.is_empty() || menus.contains(&&menu.name[..]));
			let entries = named.flat_map(|menu| menu.items).filter_map(|item| match item {
				MenuItem::Action { name, action, .. } => Some((name.to_string(), action)),
				_ => None,
			});
			entries.collect()
		}

		/// the shortcut that an action has wherever the keyboard is
		fn shortcut(action: &dyn gpui::Action) -> Option<String> {
			let mut keys = Self::keys().into_iter().filter(|key| key.predicate().is_none());
			let key = keys.find(|key| key.action().partial_eq(action))?;
			let strokes = key.keystrokes().iter().map(|stroke| stroke.inner().unparse(OperatingSystem::Mac));
			Some(strokes.collect::<Vec<_>>().join(" "))
		}
	}

	#[test]
	fn views_test_git_has_what_it_had() {
		let labels = |tool| Section::views(tool).iter().map(|section| section.label(tool)).collect::<Vec<_>>();
		assert_eq!(labels(Tool::Git), ["Working Tree", "History", "Stashes", "Settings"]);
		assert_eq!(labels(Tool::Jj), ["History", "Working Copy", "Settings"]);
		// command and a number show the view that stands at this place in the sidebar
		let shown = |tool| {
			let entries = Gooey::entries_of(&["View"], tool).into_iter();
			let keys = entries.map(|(name, action)| (name, Gooey::shortcut(&*action).unwrap_or_default()));
			keys.skip(1).collect::<Vec<_>>()
		};
		let written = |views: &[&str]| {
			let numbered = views.iter().zip(1..).map(|(view, place)| (format!("Show {view}"), format!("cmd-{place}")));
			let others = [("Show HEAD Branch", "cmd-0"), ("Refresh", "cmd-r")];
			let others = others.map(|(name, key)| (String::from(name), String::from(key)));
			numbered.chain(others).collect::<Vec<_>>()
		};
		for tool in [Tool::Git, Tool::Jj] {
			assert_eq!(shown(tool), written(&labels(tool)));
		}
		let titles = |tool| Gooey::menus("Undo", tool).map(|menu| menu.name.to_string());
		assert_eq!(titles(Tool::Git), ["Gooey", "File", "Edit", "View", "Repository", "Working Tree", "Window"]);
		assert_eq!(titles(Tool::Jj), ["Gooey", "File", "Edit", "View", "Repository", "Working Copy", "Window"]);
	}

	#[test]
	fn menu_test_entries_of_git_are_off_in_a_jj_repository() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.jj_clone();
		let mut app = TestAppContext::single();
		let mut shown = Shown::with_jj(&sandbox, &folder, &mut app);
		let in_bar = |shown: &mut Shown| {
			let menus = shown.cx.update(|_, cx| cx.get_menus()).expect("a menu bar");
			menus.into_iter().map(|menu| menu.name.to_string()).collect::<Vec<_>>()
		};
		assert!(in_bar(&mut shown).contains(&String::from("Working Copy")));
		let on = |shown: &mut Shown, menus: &[&str], tool| {
			shown.cx.update(|window, cx| {
				let entries = Gooey::entries_of(menus, tool).into_iter();
				let on = entries.filter(|(_, action)| window.is_action_available(&**action, cx));
				on.map(|(name, _)| name).collect::<Vec<_>>()
			})
		};
		let of_jj = [
			"Fetch\u{2026}",
			"Quick Fetch",
			"Push Bookmark\u{2026}",
			"Add New Remote\u{2026}",
			"Create New Bookmark\u{2026}",
			"Create New Tag\u{2026}",
			"Add New Workspace\u{2026}",
			"Rebase\u{2026}",
			"Restore All Files\u{2026}",
			"Describe\u{2026}",
			"Restore Files\u{2026}",
		];
		assert_eq!(on(&mut shown, &["Repository", "Working Copy"], Tool::Jj), of_jj);
		let view = ["Show Repositories", "Show History", "Show Working Copy", "Show Settings", "Refresh"];
		assert_eq!(on(&mut shown, &["View"], Tool::Jj), view);
		let file = on(&mut shown, &["File"], Tool::Jj);
		assert!(file.ends_with(&["Reveal in Finder", "Open in Terminal"].map(String::from)), "{file:?}");
		// and they are back with the next repository of git
		shown.open(&sandbox.root().join("beside"));
		assert!(in_bar(&mut shown).contains(&String::from("Working Tree")));
		let back = on(&mut shown, &["Repository", "Working Tree"], Tool::Git);
		for name in ["Fetch\u{2026}", "Create New Branch\u{2026}", "Stage All Local Changes", "Stash\u{2026}"] {
			assert!(back.contains(&String::from(name)), "{name}: {back:?}");
		}
		assert!(on(&mut shown, &["View"], Tool::Git).contains(&String::from("Show HEAD Branch")));
		for (place, view) in Section::views(Tool::Git).iter().enumerate().rev() {
			shown.cx.simulate_keystrokes(&format!("cmd-{}", place + 1));
			assert_eq!(shown.main.read_with(shown.cx, |main, _| main.section), *view);
		}
	}

	#[test]
	fn key_test_shortcut_of_git_does_nothing_in_a_jj_repository() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.jj_clone();
		let mut app = TestAppContext::single();
		let mut shown = Shown::with_jj(&sandbox, &folder, &mut app);
		let section = |shown: &mut Shown| shown.main.read_with(shown.cx, |main, _| main.section);
		assert_eq!(section(&mut shown), Section::History);
		for (key, shows) in [
			("cmd-2", Section::WorkingCopy),
			("cmd-3", Section::Settings),
			// there is no fourth one
			("cmd-4", Section::Settings),
			("cmd-1", Section::History),
		] {
			shown.cx.simulate_keystrokes(key);
			assert_eq!(section(&mut shown), shows, "{key}");
		}
		let commands = sandbox.entries().len();
		let keys = shown.cx.update(|window, cx| {
			let of_git = Gooey::entries_of(&["Repository", "Working Copy"], Tool::Jj).into_iter();
			let of_git = of_git.filter(|(_, action)| !window.is_action_available(&**action, cx));
			of_git.filter_map(|(_, action)| Gooey::shortcut(&*action)).collect::<Vec<_>>()
		});
		assert!(keys.len() > 6, "{keys:?}");
		for key in keys.iter().map(String::as_str).chain(["cmd-0"]) {
			shown.cx.simulate_keystrokes(key);
			shown.cx.run_until_parked();
			assert!(!shown.asks(), "{key}");
			assert!(shown.session(|session| !session.is_busy() && session.report.is_none()), "{key}");
			assert_eq!(section(&mut shown), Section::History, "{key}");
		}
		let wrote = sandbox.entries().split_off(commands).into_iter().filter(|entry| entry.effect == Effect::Writes);
		assert_eq!(wrote.count(), 0);
	}

	#[test]
	fn toolbar_test_jj_has_only_what_works_with_it() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.jj_clone();
		let mut app = TestAppContext::single();
		let mut shown = Shown::with_jj(&sandbox, &folder, &mut app);
		let of_both = [
			"toolbar Finder",
			"toolbar Terminal",
			"toolbar Activity",
			"toolbar Undo",
			"toolbar Fetch",
			"toolbar Push",
			"toolbar Rebase",
		];
		for name in of_both.into_iter().chain(["toolbar Split", "toolbar Squash"]) {
			shown.place(name);
		}
		let of_git = ["toolbar Pull", "toolbar Merge"];
		for name in of_git {
			assert!(shown.cx.debug_bounds(name).is_none(), "{name}");
		}
		shown.open(&sandbox.root().join("beside"));
		for name in of_git.into_iter().chain(of_both) {
			shown.place(name);
		}
	}

	#[test]
	fn fetch_test_jj_asks_only_where_there_is_more_than_one_remote() {
		let sandbox = Sandbox::new();
		let (folder, elsewhere) = sandbox.jj_clone();
		let mut app = TestAppContext::single();
		let mut shown = Shown::with_jj(&sandbox, &folder, &mut app);
		let brings = |shown: &mut Shown| {
			let before = sandbox.pushed_from(&elsewhere, "theirs", &format!("{:?}", Instant::now()));
			let button = shown.place("toolbar Fetch");
			shown.cx.simulate_click(button, Modifiers::none());
			before
		};
		let newest = brings(&mut shown);
		assert!(!shown.asks());
		shown.until("fetched", |_| (sandbox.jj_id(&folder, "main") == newest).then_some(()));
		shown.until("said", |shown| {
			let said = shown.session(|session| session.activity.last()?.outcome());
			said.filter(|said| said == "Fetched origin")
		});
		sandbox.jj(&folder, &["git", "remote", "add", "second", "../names.git"]);
		shown.until("read", |shown| {
			shown.main.update(shown.cx, |main, cx| main.session().expect("open").update(cx, Session::refresh));
			let count = shown.session(|session| session.references.ready().map(|references| references.remotes.len()));
			(count == Some(2)).then_some(())
		});
		let newest = brings(&mut shown);
		assert!(shown.asks());
		assert_ne!(sandbox.jj_id(&folder, "main"), newest);
		shown.cx.simulate_keystrokes("enter");
		shown.until("fetched from both", |_| {
			// there is no such name before
			let there = ["for-each-ref", "--format=%(objectname)", "refs/remotes/second/main"];
			(sandbox.text(&folder, &there) == newest).then_some(())
		});
		assert_eq!(sandbox.jj_id(&folder, "main@origin"), newest);
	}

	#[test]
	fn undo_button_test_jj_goes_back_by_button_and_key_and_forward_by_the_card() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.jj_clone();
		let mut app = TestAppContext::single();
		let mut shown = Shown::with_jj(&sandbox, &folder, &mut app);
		let start = sandbox.jj_id(&folder, "@");
		let names = |shown: &mut Shown, title: &str| {
			shown.until(title, |shown| {
				let label = shown.main.read_with(shown.cx, |main, cx| main.undo_button(cx));
				label.filter(|label| *label == title)
			});
		};
		let says = |shown: &mut Shown, words: &str| {
			shown.until(words, |shown| {
				let report = shown.session(|session| session.report.clone()?.ok());
				report.filter(|report| report.words == words)
			});
		};
		shown.cx.simulate_keystrokes("cmd-2");
		let new = shown.place("toolbar New");
		shown.cx.simulate_click(new, Modifiers::none());
		names(&mut shown, "Undo New empty commit");
		assert_eq!(sandbox.jj_id(&folder, "@-"), start);
		let undo = shown.place("toolbar Undo");
		shown.cx.simulate_click(undo, Modifiers::none());
		says(&mut shown, "Undone: New empty commit");
		assert_eq!(sandbox.jj_id(&folder, "@"), start);
		let card = shown.place("undo reported");
		shown.cx.simulate_click(card, Modifiers::none());
		says(&mut shown, "Redone: New empty commit");
		assert_eq!(sandbox.jj_id(&folder, "@-"), start);
		names(&mut shown, "Undo New empty commit");
		shown.cx.run_until_parked();
		shown.cx.dispatch_action(Undo);
		says(&mut shown, "Undone: New empty commit");
		assert_eq!(sandbox.jj_id(&folder, "@"), start);
		// it goes on with what was there before, and not forward again
		shown.until("the step before it", |shown| {
			let label = shown.main.read_with(shown.cx, |main, cx| main.undo_button(cx));
			label.filter(|label| *label != "Undo New empty commit")
		});
	}

	#[test]
	fn rebase_test_jj_moves_my_changes_onto_the_trunk_and_the_card_takes_it_back() {
		let sandbox = Sandbox::new();
		let (folder, elsewhere) = sandbox.jj_clone();
		sandbox.jj_commit(&folder, "mine");
		let before = sandbox.jj_id(&folder, "subject(mine)");
		let newest = sandbox.pushed_from(&elsewhere, "theirs", "1\n");
		sandbox.jj(&folder, &["git", "fetch"]);
		let mut app = TestAppContext::single();
		let mut shown = Shown::with_jj(&sandbox, &folder, &mut app);
		shown.click("toolbar Rebase", Modifiers::none());
		assert!(shown.asks());
		shown.cx.simulate_keystrokes("enter");
		let words = |shown: &mut Shown| shown.session(|session| Some(session.report.clone()?.ok()?.words));
		// by its id, because another change can be the current one by the time of the yes
		let rebased = format!("Rebased {} onto main", &sandbox.jj_change(&folder, "@")[..8]);
		shown.until("rebased", |shown| words(shown).filter(|words| *words == rebased));
		assert_eq!(sandbox.jj_id(&folder, "subject(mine)-"), newest);
		shown.click("undo reported", Modifiers::none());
		shown.until("undone", |_| (sandbox.jj_id(&folder, "subject(mine)") == before).then_some(()));
		// there is nothing to move a second time once it is there
		for outcome in [&rebased[..], "Nothing changed"] {
			shown.until("at rest", |shown| shown.main.update(shown.cx, |main, cx| main.can_join(cx)).then_some(()));
			shown.click("toolbar Rebase", Modifiers::none());
			shown.cx.simulate_keystrokes("enter");
			shown.until(outcome, |shown| words(shown).filter(|words| words == outcome));
		}
	}

	#[test]
	fn toolbar_test_new_is_for_jj_and_for_where_the_files_show() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.jj_clone();
		let mut app = TestAppContext::single();
		let mut shown = Shown::with_jj(&sandbox, &folder, &mut app);
		let start = sandbox.jj_id(&folder, "@");
		// the history doesn't show what would go into the change
		shown.click("toolbar New", Modifiers::none());
		shown.settle();
		assert_eq!(sandbox.jj_id(&folder, "@"), start);
		assert!(shown.cx.debug_bounds("details New").is_none());
		shown.cx.simulate_keystrokes("cmd-2");
		shown.click("toolbar New", Modifiers::none());
		shown.until("a new change", |_| (sandbox.jj_id(&folder, "@-") == start).then_some(()));
		// nor does a screen that covers the files
		fs::write(folder.join("edit"), "1\n").expect("written");
		shown.settle();
		let current = sandbox.jj_change(&folder, "@");
		shown.click("toolbar Split", Modifiers::none());
		shown.place("cancel rewrite");
		shown.click("toolbar New", Modifiers::none());
		shown.settle();
		assert_eq!(sandbox.jj_change(&folder, "@"), current);
		shown.click("cancel rewrite", Modifiers::none());
		shown.open(&sandbox.root().join("beside"));
		shown.place("toolbar Fetch");
		assert!(shown.cx.debug_bounds("toolbar New").is_none());
	}

	#[test]
	fn evolution_log_test_button_beside_describe_is_in_the_smallest_window_and_opens_it() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.jj_clone();
		let mut app = TestAppContext::single();
		let mut shown = Shown::with_jj(&sandbox, &folder, &mut app);
		shown.cx.simulate_resize(size(px(800.), px(500.)));
		shown.place("details Evolution Log");
		let button = shown.cx.debug_bounds("details Evolution Log").expect("drawn");
		assert!(button.right() <= px(800.), "{button:?}");
		shown.click("details Evolution Log", Modifiers::none());
		shown.place("close evolution");
	}

	#[test]
	fn settings_test_jj_says_who_commits_and_where_that_is_set() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.jj_clone();
		let mut app = TestAppContext::single();
		let mut shown = Shown::with_jj(&sandbox, &folder, &mut app);
		shown.cx.simulate_keystrokes("cmd-3");
		let name = shown.place("label Name:");
		for below in ["label Email:", "label Signing:", "label Remotes:", "label Uses:"] {
			assert!(shown.place(below).y > name.y, "{below}");
		}
	}

	impl Shown<'_> {
		/// asks for a folder that may not open
		fn ask_for(&mut self, folder: &Path) {
			self.main.update_in(self.cx, |main, window, cx| main.open(folder.to_path_buf(), window, cx));
		}

		fn tool(&self) -> Tool {
			self.main.read_with(self.cx, MainWindow::tool)
		}
	}

	#[test]
	fn open_test_folder_with_jj_opens_in_blue_on_its_history() {
		let sandbox = Sandbox::new();
		let (git, (folder, _)) = (sandbox.repository("git"), sandbox.jj_clone());
		let inside = folder.join("deep/er");
		fs::create_dir_all(&inside).expect("folders");
		let (gooey, mut cx) = MainWindow::started(&sandbox, &sandbox.root().join("file"), 0);
		cx.executor().allow_parking();
		cx.update(Gooey::apply_theme);
		let primary = |cx: &mut TestAppContext| cx.update(|cx| gpui_component::Theme::global(cx).primary);
		let pink = primary(&mut cx);
		let (window, view) = MainWindow::beside(&gooey, &inside, &mut cx);
		// only the window in front decides the color
		window.update(&mut cx, |_, window, _| window.activate_window()).expect("it is open");
		cx.run_until_parked();
		view.read_with(&cx, |this, cx| {
			assert!(this.is_open(&folder, cx));
			assert_eq!((this.tool(cx), this.section), (Tool::Jj, Section::History));
		});
		let blue = primary(&mut cx);
		assert_ne!(blue, pink);
		// the color is the one of what is open, and the list of repositories has none of its own
		let cx = &mut VisualTestContext::from_window(window, &cx);
		MainWindow::open_and_wait(&view, &git, cx);
		assert_eq!(primary(cx), pink);
		MainWindow::open_and_wait(&view, &folder, cx);
		assert_eq!(primary(cx), blue);
		view.update_in(cx, |this, window, cx| this.show_repositories(window, cx));
		cx.run_until_parked();
		assert_eq!(primary(cx), pink);
	}

	#[test]
	fn open_test_from_one_jj_repository_to_another_stays_blue() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.jj_clone();
		let (other, git) = (sandbox.jj_repository("other"), sandbox.root().join("beside"));
		let mut app = TestAppContext::single();
		let mut shown = Shown::with_jj(&sandbox, &folder, &mut app);
		// one of git is opened first, and another one of jj before that is there
		for (next, before) in [(&other, Tool::Jj), (&git, Tool::Jj), (&other, Tool::Jj)] {
			shown.ask_for(next);
			assert!(shown.main.read_with(shown.cx, |main, _| matches!(main.open, Some(Loaded::Loading))));
			assert_eq!(shown.tool(), before, "{}", next.display());
		}
		shown.open(&other);
		assert_eq!(shown.tool(), Tool::Jj);
		shown.open(&git);
		shown.ask_for(&other);
		assert_eq!(shown.tool(), Tool::Git);
	}

	#[test]
	fn open_test_without_jj_says_how_to_install_it() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.jj_clone();
		let jj = sandbox.runner().jj();
		let mut app = TestAppContext::single();
		let mut shown = Shown::with_jj(&sandbox, &folder, &mut app);
		shown.open(&sandbox.root().join("beside"));
		// a bare name is what is left where none is found
		sandbox.runner().use_jj(PathBuf::from("jj"));
		shown.ask_for(&folder);
		for selector in ["This Repository Uses Jujutsu", "Install jj to open it, then click Check Again.", "command get-jj"]
		{
			shown.place(selector);
		}
		assert_eq!(shown.tool(), Tool::Git);
		shown.click("Check Again", Modifiers::none());
		shown.place("Check Again");
		sandbox.runner().use_jj(jj);
		shown.click("Check Again", Modifiers::none());
		shown.place("Workspaces clone");
		assert_eq!(shown.tool(), Tool::Jj);
	}

	#[test]
	fn open_test_old_jj_says_both_versions() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.jj_clone();
		sandbox.runner().use_jj(sandbox.program_at("old/jj", "echo 'jj 0.47.0'"));
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(&sandbox, &folder, &mut app);
		shown.place("This is jj 0.47.0, and Gooey needs 0.48.0 or newer. Update it, then click Check Again.");
		shown.place("command get-jj");
		// one that is none at all can't be updated
		sandbox.runner().use_jj(sandbox.program_at("other/jj", "echo hello"));
		shown.click("Check Again", Modifiers::none());
		shown.until("no command", |shown| {
			let is_back = shown.cx.debug_bounds("Check Again").is_some();
			(is_back && shown.cx.debug_bounds("command get-jj").is_none()).then_some(())
		});
	}

	#[test]
	fn open_test_not_colocated_offers_the_command_and_runs_it_only_on_a_click() {
		let sandbox = Sandbox::new();
		sandbox.jj_repository("config");
		// git alone would find the one around it
		let outer = sandbox.repository("outer");
		let folder = outer.join("apart");
		fs::create_dir(&folder).expect("a folder");
		sandbox.jj(&folder, &["git", "init", "--no-colocate"]);
		fs::write(folder.join("edit"), "1").expect("written");
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(&sandbox, &folder, &mut app);
		for selector in ["This Repository Isn't Colocated with Git", "command colocate-command", "Enable Colocation"] {
			shown.place(selector);
		}
		assert!(!folder.join(".git").exists());
		shown.click("Enable Colocation", Modifiers::none());
		shown.place("Workspaces apart");
		assert!(folder.join(".git").exists());
		assert_eq!(fs::read_to_string(folder.join("edit")).expect("kept"), "1");
		assert!(shown.main.read_with(shown.cx, |main, cx| main.is_open(&folder, cx)));
	}

	#[test]
	fn colocate_test_refusal_of_jj_is_shown_and_the_offer_stays() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.jj_clone();
		// a git of somewhere else can't be moved here
		let apart = sandbox.root().join("apart");
		sandbox.jj(sandbox.root(), &["git", "init", "--git-repo=clone/.git", "apart"]);
		let mut app = TestAppContext::single();
		let mut shown = Shown::with_jj(&sandbox, &folder, &mut app);
		shown.ask_for(&apart);
		shown.click("Enable Colocation", Modifiers::none());
		shown.until("refused", |shown| shown.asks().then_some(()));
		shown.place("Enable Colocation");
		assert_eq!(shown.tool(), Tool::Git);
	}

	#[test]
	fn follow_everywhere_test_every_window_goes_to_jj_and_back_with_the_message_i_typed() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.jj_clone();
		let plain = sandbox.committed("plain", &[("file", b"1\n")]);
		let (gooey, mut app) = MainWindow::started(&sandbox, &sandbox.root().join("settings.json"), 0);
		app.executor().allow_parking();
		app.update(|cx| cx.set_app_identity("test", "Gooey"));
		let (_, beside) = MainWindow::beside(&gooey, &plain, &mut app);
		let mut shown = Shown::with_jj(&sandbox, &folder, &mut app);
		shown.open(&plain);
		let message = (String::from("Subject"), String::from("Body"));
		MainWindow::write(&shown.main, &message, shown.cx);
		for (to, before) in [(Tool::Jj, Tool::Git), (Tool::Git, Tool::Jj)] {
			assert_eq!(shown.tool(), before);
			shown.use_other();
			shown.click("switch", Modifiers::none());
			shown.until("the other tool", |shown| {
				let is_there =
					|main: &MainWindow, cx: &App| main.session().is_some_and(|session| session.read(cx).repository.tool() == to);
				let here = shown.main.read_with(shown.cx, is_there);
				(here && beside.read_with(shown.cx, is_there)).then_some(())
			});
		}
		shown.place("Workspace Stashes");
		assert_eq!(MainWindow::written(&shown.main, shown.cx), message);
		assert!(plain.join(".jj").is_dir());
	}

	impl Shown<'_> {
		/// asks for the other tool in the settings, once nothing there moves the button anymore
		fn use_other(&mut self) {
			self.main.update_in(self.cx, |main, window, cx| main.show(Section::Settings, window, cx));
			self.until("the page", |shown| {
				let settings = shown.main.read_with(shown.cx, |main, _| main.ready().map(|open| open.settings.clone()))?;
				settings.read_with(shown.cx, |settings, _| settings.is_read()).then_some(())
			});
			self.settle();
			self.click("use other", Modifiers::none());
		}
	}

	#[test]
	fn carry_out_test_repository_that_gooey_is_changing_stays_with_git() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("busy");
		Sandbox::with_hook(&folder, "post-checkout", "touch began; exec sleep 600");
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(&sandbox, &folder, &mut app);
		shown.place("Workspace Stashes");
		shown.use_other();
		shown.place("switch");
		let session = shown.main.read_with(shown.cx, |main, _| main.session().cloned()).expect("open");
		// begun while the question was open
		let ticket = session.update(shown.cx, |session, cx| session.act(Action::Switch(OsString::from("other")), cx));
		shown.until("the hook", |_| folder.join("began").exists().then_some(()));
		shown.click("switch", Modifiers::none());
		shown.place("close");
		session.update(shown.cx, |session, cx| session.cancel_activity(ticket, cx));
		shown.settle();
		assert!(!folder.join(".jj").exists());
		assert_eq!(shown.tool(), Tool::Git);
	}

	#[test]
	fn below_the_hint_test_changes_of_jj_are_asked_about_until_i_say_no() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.jj_clone();
		sandbox.jj_commit(&folder, "one");
		sandbox.jj(&folder, &["bookmark", "create", "mine", "--revision=@-"]);
		// the same repository as somebody else gets it, who has only git
		fs::remove_dir_all(folder.join(".jj")).expect("removed");
		sandbox.git(&folder, &["switch", "--quiet", "mine"]);
		let plain = sandbox.committed("plain", &[("file", b"1\n")]);
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(&sandbox, &folder, &mut app);
		shown.click("bar Use Jujutsu", Modifiers::none());
		shown.place("switch");
		shown.cx.simulate_keystrokes("escape");
		shown.cx.run_until_parked();
		shown.click("bar Dismiss", Modifiers::none());
		shown.until("noted", |_| folder.join(".git/gooey/jj-dismissed").exists().then_some(()));
		assert!(shown.cx.debug_bounds("bar Dismiss").is_none());
		shown.open(&plain);
		shown.open(&folder);
		shown.settle();
		assert!(shown.cx.debug_bounds("bar Dismiss").is_none());
		assert!(!folder.join(".jj").exists());
	}

	#[test]
	fn arrive_test_repository_that_became_one_of_jj_does_not_come_back_as_git() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.jj_clone();
		let mut app = TestAppContext::single();
		let mut shown = Shown::with_jj(&sandbox, &folder, &mut app);
		let beside = sandbox.committed("changes", &[("file", b"1\n")]);
		shown.open(&beside);
		let message = (String::from("Subject"), String::from("Body"));
		MainWindow::write(&shown.main, &message, shown.cx);
		shown.open(&folder);
		sandbox.jj(&beside, &["git", "init", "--colocate"]);
		shown.open(&beside);
		assert_eq!(shown.tool(), Tool::Jj);
		// what i wrote is there again once it is one of git again
		shown.open(&folder);
		fs::remove_dir_all(beside.join(".jj")).expect("removed");
		shown.open(&beside);
		assert_eq!(shown.tool(), Tool::Git);
		assert_eq!(MainWindow::written(&shown.main, shown.cx), message);
	}
}
