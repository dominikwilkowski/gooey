mod about;
mod activity;
mod activity_panel;
mod activity_preferences;
mod activity_text;
mod announcement;
mod assets;
mod avatars;
mod background_fetch;
mod bar;
mod blame;
mod branch_menu;
mod branch_questions;
mod browser;
mod changed_image;
mod changeset;
mod clearing;
mod commit_area;
mod commit_menu;
mod committer_menu;
mod conflict_view;
mod conflicts;
mod copied;
mod current_change;
#[cfg(feature = "debug-screen")]
mod debug_screen;
mod describe_area;
mod diff_colors;
mod diff_row;
mod draft;
mod dragged;
mod dropping;
mod evolution_view;
mod file_order;
mod file_row;
mod file_tree;
mod folder_field;
mod general_preferences;
mod gh_warning;
mod git_notice;
mod graph_cell;
mod history;
mod host_changes;
mod host_preferences;
mod hosted_signature;
mod identity_preferences;
mod image_difference;
mod image_heading;
mod key_creation;
mod line_counts;
mod main_window;
mod message_editor;
mod message_highlight;
mod message_images;
mod message_view;
mod name_menu;
mod naming_questions;
mod off;
mod open_menu;
mod openssh_choice;
mod own_settings;
mod palette;
mod parts_picker;
mod picks;
mod preferences;
mod push_view;
mod question;
mod quitting;
mod related;
mod remote_questions;
mod repair_view;
mod repositories;
mod repository_settings;
mod reset;
mod resolve_view;
mod resolving;
mod revset_functions;
mod revset_help;
mod revset_names;
mod revset_view;
mod rewrite_view;
mod row_menu;
mod row_selection;
mod rubber_band;
mod screen;
mod session;
mod setting_changes;
mod sidebar;
mod sideways;
mod signatures;
mod signing_keys;
mod signing_preferences;
mod stashes;
mod sticky;
mod switching;
mod syntax;
mod tall_list;
mod text_pane;
mod tool_preferences;
mod tree;
mod undo_list;
mod updates;
mod whitespace;
mod working_copy;
mod worktree_removal;
mod worktree_sheet;

use {
	crate::{
		activities::Activities,
		command::{ActivityLog, LogError, Runner},
		settings::{Settings, SettingsError, SettingsFile},
		vcs::Tool,
	},
	about::AboutWindow,
	activity::ActivityWindow,
	announcement::Announcement,
	assets::Assets,
	clearing::Old,
	gh_warning::GhWarning,
	gpui::{
		Action, AnyWindowHandle, App, AppContext, Application, Bounds, Context, Entity, EntityId, Global, Hsla, KeyBinding,
		Menu, MenuItem, Pixels, Render, SystemMenuType, Task, TitlebarOptions, Window, WindowBounds, WindowHandle,
		WindowId, WindowOptions, actions, http_client::Url, point, px, size,
	},
	gpui_component::{
		ActiveTheme, Root, Theme, TitleBar, WindowExt,
		button::{Button, ButtonCustomVariant},
		dialog::{Cancel, Confirm},
		spinner::Spinner,
	},
	main_window::{MainWindow, Section},
	palette::Palette,
	preferences::Preferences,
	quitting::Quitting,
	repositories::{CloneRepository, CreateRepository, OpenQuickly, RepositoriesView, ShowRepositories},
	smol::channel::{self, Receiver},
	std::{
		collections::HashMap,
		env,
		ops::Range,
		panic::Location,
		path::{Path, PathBuf},
		rc::Rc,
		sync::Arc,
	},
	undo_list::UndoWindow,
	updates::Updates,
};

/// shows the view at a place in the workspace part of the sidebar, counted from zero
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = gooey, no_json)]
struct ShowView(usize);

actions!(
	gooey,
	[
		Quit,
		ShowAbout,
		CheckForUpdates,
		ShowPreferences,
		ManageIdentities,
		ChooseGit,
		ChooseJj,
		OpenRepository,
		Refresh,
		Undo,
		ShowUndoList,
		Fetch,
		QuickFetch,
		Pull,
		QuickPull,
		Push,
		QuickPush,
		PressMain,
		Commit,
		FocusCommit,
		StageAll,
		UnstageAll,
		ToggleStaged,
		SelectNext,
		SelectPrevious,
		DiscardSelected,
		TrashSelected,
		DiscardAll,
		ShowHeadBranch,
		CreateNewBranch,
		CheckOutRevision,
		SaveStash,
		ApplyStash,
		DeleteStash,
		Merge,
		QuickMerge,
		Rebase,
		QuickRebase,
		RenameBranch,
		DeleteBranches,
		CreateNewTag,
		CreateNewWorktree,
		PublishTag,
		AddRemote,
		ShowInFinder,
		OpenInTerminal,
		OpenFolder,
		CloseFolder,
		Find,
		ShowCommit,
		ShowActivity,
		OpenCommand,
		CloseCommand,
		TurnPageDown,
		TurnPageUp,
		FindCommand,
		CopyPicked,
		PickAll,
		CloseWindow
	]
);

/// the app itself: what every window shares, and what happens before any window exists
#[derive(Clone)]
pub struct Gooey {
	runner: Result<Arc<Runner>, LogError>,
	/// an error when the settings exist and could not be read
	settings_file: Result<SettingsFile, SettingsError>,
}

/// what is still looked up for the questions of each window, by what they are about and the place in the code that asks
#[derive(Default)]
struct Asking(HashMap<(WindowId, EntityId, &'static Location<'static>), Task<()>>);

impl Global for Asking {}

/// the tool whose color main buttons, tick boxes and radios have now
struct Colored(Tool);

impl Global for Colored {}

/// the tool that was picked in an open sheet, whose color counts until the sheet is gone
#[derive(Default)]
struct PickedTool(Option<Tool>);

impl Global for PickedTool {}

impl Gooey {
	const FONT_SIZE: f32 = 13.;
	/// the blue of a selected row on a mac, which gpui has no way to ask the system for
	pub const SELECTED: u32 = 0x0063e1;
	/// how wide a list may be that has the details of its rows beside it, and those
	/// both fit into the smallest window, where the longer one of them gives way first
	pub const LIST: Range<Pixels> = px(280.)..px(900.);
	pub const DETAILS: Range<Pixels> = px(300.)..Pixels::MAX;
	/// the gray behind the white words of a pill, dark enough for them and light enough to show on a dark sidebar, with
	/// a little of the tint that everything has there
	pub const PILL: u32 = 0x57566e;
	/// the empty room below the end of what is scrolled
	pub const ROOM: f32 = 32.;

	/// how many rows a list of rows of this height scrolls over, so that its last one does not stick to the edge
	pub fn with_room(rows: usize, height: f32) -> usize {
		rows + (Self::ROOM / height).round().max(1.) as usize
	}

	/// what is under the pointer and can be clicked, dark enough to be seen on every background
	pub fn hovered(cx: &App) -> Hsla {
		cx.theme().foreground.opacity(0.1)
	}

	/// a button that is only a word or a sign until the pointer is on it
	/// the one of the component library would turn as blue as an entry of a menu
	pub fn quiet(cx: &App) -> ButtonCustomVariant {
		ButtonCustomVariant::new(cx).hover(Self::hovered(cx)).active(cx.theme().secondary_active)
	}

	/// what turns while something is on its way
	/// the one of the component library slows down and speeds up with every turn, which looks like a pulse
	/// a button that loads brings that one along, unless it is given this one as its icon
	pub fn wheel() -> Spinner {
		Spinner::new().ease(|turned| turned)
	}

	/// keeps what is looked up for a question until the question is there, so that one click brings one question
	/// what is asked for from the same place takes the place of what was asked before, also where it is about another
	/// branch or file, and a click on a button that an open question was not drawn over yet, as in a window behind
	/// others, asks nothing
	#[track_caller]
	fn ask_once(about: EntityId, looking: Task<()>, window: &mut Window, cx: &mut App) {
		if window.has_active_dialog(cx) {
			return;
		}
		// the same place in the code asks the same question about the same thing
		let question = (window.window_handle().window_id(), about, Location::caller());
		cx.default_global::<Asking>().0.insert(question, looking);
	}

	/// the button that closes a dialog and does nothing else
	fn cancel() -> Button {
		Button::new("cancel").label("Cancel").on_click(|_, window, cx| window.close_dialog(cx))
	}

	/// the keyboard shortcuts, which are bound after the ones of the component library and so win over them
	fn keys() -> Vec<KeyBinding> {
		let keys = vec![
			KeyBinding::new("cmd-q", Quit, None),
			KeyBinding::new("cmd-,", ShowPreferences, None),
			KeyBinding::new("cmd-o", OpenRepository, None),
			KeyBinding::new("cmd-r", Refresh, None),
			// while the cursor is in a text field the key belongs to the text
			KeyBinding::new("cmd-z", Undo, Some("!Input")),
			KeyBinding::new("cmd-alt-z", ShowUndoList, None),
			// the shortcuts for what git does
			KeyBinding::new("cmd-shift-f", Fetch, None),
			KeyBinding::new("cmd-shift-p", Pull, None),
			KeyBinding::new("cmd-shift-u", Push, None),
			KeyBinding::new("cmd-shift-c", FocusCommit, None),
			KeyBinding::new("cmd-b", CreateNewBranch, None),
			KeyBinding::new("cmd-shift-b", CheckOutRevision, None),
			KeyBinding::new("cmd-shift-t", CreateNewTag, None),
			KeyBinding::new("cmd-shift-m", Merge, None),
			KeyBinding::new("cmd-shift-r", Rebase, None),
			KeyBinding::new("cmd-enter", Commit, None),
			KeyBinding::new("cmd-shift-a", StageAll, None),
			KeyBinding::new("cmd-alt-shift-a", UnstageAll, None),
			KeyBinding::new("space", ToggleStaged, Some("Files")),
			// as in the finder
			KeyBinding::new("cmd-backspace", TrashSelected, Some("Files")),
			KeyBinding::new("down", SelectNext, Some("Files")),
			KeyBinding::new("up", SelectPrevious, Some("Files")),
			// while the cursor is in a text field the key belongs to the text
			KeyBinding::new("cmd-shift-backspace", DiscardSelected, Some("!Input")),
			// every file of the working copy, wherever in the window the keyboard is, but for a text
			KeyBinding::new("cmd-a", PickAll, Some("!Input && !TextView")),
			KeyBinding::new("down", SelectNext, Some("History")),
			KeyBinding::new("up", SelectPrevious, Some("History")),
			KeyBinding::new("down", SelectNext, Some("Tree || Lines")),
			KeyBinding::new("up", SelectPrevious, Some("Tree || Lines")),
			KeyBinding::new("right", OpenFolder, Some("Tree")),
			KeyBinding::new("left", CloseFolder, Some("Tree")),
			KeyBinding::new("enter", ShowCommit, Some("Lines")),
			KeyBinding::new("cmd-f", Find, Some("Browser")),
			KeyBinding::new("cmd-alt-a", ShowActivity, None),
			KeyBinding::new("down", SelectNext, Some("Activity")),
			KeyBinding::new("up", SelectPrevious, Some("Activity")),
			KeyBinding::new("right", OpenCommand, Some("Activity")),
			KeyBinding::new("left", CloseCommand, Some("Activity")),
			KeyBinding::new("pagedown", TurnPageDown, Some("Activity")),
			KeyBinding::new("pageup", TurnPageUp, Some("Activity")),
			KeyBinding::new("cmd-c", CopyPicked, Some("Activity")),
			KeyBinding::new("cmd-a", PickAll, Some("Activity")),
			KeyBinding::new("cmd-f", FindCommand, Some("ActivityWindow")),
			KeyBinding::new(
				"cmd-w",
				CloseWindow,
				Some("AboutWindow || ActivityWindow || BlameWindow || Preferences || UndoWindow"),
			),
			// a branch that is picked in the sidebar, where return renames as in the finder
			KeyBinding::new("down", SelectNext, Some("Sidebar")),
			KeyBinding::new("up", SelectPrevious, Some("Sidebar")),
			KeyBinding::new("enter", RenameBranch, Some("Sidebar")),
			KeyBinding::new("backspace", DeleteBranches, Some("Sidebar")),
			KeyBinding::new("cmd-1", ShowView(0), None),
			KeyBinding::new("cmd-2", ShowView(1), None),
			KeyBinding::new("cmd-3", ShowView(2), None),
			KeyBinding::new("cmd-4", ShowView(3), None),
			KeyBinding::new("cmd-shift-s", SaveStash, None),
			KeyBinding::new("cmd-alt-shift-s", ApplyStash, None),
			KeyBinding::new("down", SelectNext, Some("Stashes")),
			KeyBinding::new("up", SelectPrevious, Some("Stashes")),
			KeyBinding::new("backspace", DeleteStash, Some("Stashes")),
			KeyBinding::new("cmd-0", ShowHeadBranch, None),
			// return presses the main button of a dialog whatever has the focus in it, as on any mac, where the
			// library leaves the key to a tick box or to cancel, and space is what presses these
			// a question whose button is red doesn't listen to it
			KeyBinding::new("enter", Confirm { secondary: false }, Some("DialogContent")),
			// a list to choose from would open with return, and space and the arrows do that
			KeyBinding::new("enter", PressMain, Some("DialogContent > Select")),
			// a form inside the preferences listens to both keys as a sheet does
			KeyBinding::new("enter", Confirm { secondary: false }, Some("Form")),
			KeyBinding::new("escape", Cancel, Some("Form")),
		];
		#[cfg(feature = "debug-screen")]
		let keys = [keys, vec![KeyBinding::new("cmd-w", CloseWindow, Some("DebugWindow"))]].concat();
		[keys, RepositoriesView::keys()].concat()
	}

	/// the menu bar, with the name that the undo has at the moment and the views in the order of a tool
	fn menus(undo: &str, tool: Tool) -> [Menu; 7] {
		let views = Section::views(tool).iter().enumerate();
		let views = views.map(|(place, view)| MenuItem::action(format!("Show {}", view.label(tool)), ShowView(place)));
		let show = vec![MenuItem::action("Show Repositories", ShowRepositories), MenuItem::separator()].into_iter();
		let show = show.chain(views).chain([
			MenuItem::action("Show HEAD Branch", ShowHeadBranch),
			MenuItem::separator(),
			MenuItem::action("Refresh", Refresh),
		]);
		let (push, creates, adds) = match tool {
			Tool::Git => ("Push HEAD…", "Create New Branch…", "Add New Worktree…"),
			Tool::Jj => ("Push Bookmark…", "Create New Bookmark…", "Add New Workspace…"),
		};
		[
			Menu::new("Gooey").items([
				MenuItem::action("About Gooey", ShowAbout),
				MenuItem::action("Check for Updates…", CheckForUpdates),
				MenuItem::separator(),
				MenuItem::action("Preferences…", ShowPreferences),
				MenuItem::separator(),
				MenuItem::os_submenu("Services", SystemMenuType::Services),
				MenuItem::separator(),
				MenuItem::action("Quit Gooey", Quit),
			]),
			Menu::new("File").items([
				MenuItem::action("Open…", OpenRepository),
				MenuItem::action("Open Quickly…", OpenQuickly),
				MenuItem::separator(),
				MenuItem::action("Create New Repository…", CreateRepository),
				MenuItem::action("Clone Repository…", CloneRepository),
				MenuItem::separator(),
				MenuItem::action("Reveal in Finder", ShowInFinder),
				MenuItem::action("Open in Terminal", OpenInTerminal),
			]),
			Menu::new("Edit")
				.items([MenuItem::action(String::from(undo), Undo), MenuItem::action(tool.past(), ShowUndoList)]),
			Menu::new("View").items(show),
			Menu::new("Repository").items([
				MenuItem::action("Fetch…", Fetch),
				MenuItem::action("Quick Fetch", QuickFetch),
				MenuItem::separator(),
				MenuItem::action("Pull…", Pull),
				MenuItem::action("Quick Pull", QuickPull),
				MenuItem::separator(),
				MenuItem::action(push, Push),
				MenuItem::action("Quick Push HEAD", QuickPush),
				MenuItem::action("Push Tag…", PublishTag),
				MenuItem::separator(),
				MenuItem::action("Add New Remote…", AddRemote),
				MenuItem::separator(),
				MenuItem::action(creates, CreateNewBranch),
				MenuItem::action("Create New Tag…", CreateNewTag),
				MenuItem::action(adds, CreateNewWorktree),
			]),
			Menu::new(Section::WorkingCopy.label(tool)).items([
				MenuItem::action("Checkout Revision…", CheckOutRevision),
				MenuItem::separator(),
				MenuItem::action("Merge…", Merge),
				MenuItem::action("Quick Merge", QuickMerge),
				MenuItem::action("Rebase…", Rebase),
				MenuItem::action("Quick Rebase", QuickRebase),
				MenuItem::separator(),
				MenuItem::action("Stash…", SaveStash),
				MenuItem::action("Apply Stash…", ApplyStash),
				MenuItem::separator(),
				MenuItem::action(tool.discards_all(), DiscardAll),
				MenuItem::separator(),
				MenuItem::action(tool.names_a_commit(), FocusCommit),
				MenuItem::separator(),
				MenuItem::action("Stage All Local Changes", StageAll),
				MenuItem::action("Unstage All Local Changes", UnstageAll),
				MenuItem::action(tool.discards(), DiscardSelected),
				MenuItem::action("Move to Trash", TrashSelected),
			]),
			Menu::new("Window").items([
				MenuItem::action("Activity Log", ShowActivity),
				#[cfg(feature = "debug-screen")]
				MenuItem::action("Debug Screen", debug_screen::ShowDebugScreen),
			]),
		]
	}

	pub fn run() {
		#[cfg(not(feature = "debug-screen"))]
		let equip = |runner| runner;
		// before anything reads where my home is
		#[cfg(feature = "debug-screen")]
		let equip = debug_screen::Home::move_in();
		Self::start(gpui_platform::application(), equip, |_| ());
	}

	/// the app on a platform of any kind and with a runner that `equip` can change, which lets the end-to-end tests
	/// keep it out of sight and away from my trash, and hold on to it
	pub fn start(application: Application, equip: impl FnOnce(Runner) -> Runner, ready: impl FnOnce(&mut App) + 'static) {
		let support = env::home_dir().unwrap_or_default().join("Library/Application Support/Gooey");
		let settings_file = SettingsFile::open(support.join("settings.json"));
		// a file that can't be read leaves the runner and every window with the settings of nobody, which keep
		// undo for the longest and the log forever
		let read = settings_file.clone().unwrap_or_else(|_| SettingsFile::nowhere());
		let gooey =
			Self { runner: Self::runner(&support, &read.newest()).map(|runner| Arc::new(equip(runner))), settings_file };
		// here and not where the runner is made, because a test makes one too, and its home is my real one
		if let Ok(runner) = &gooey.runner {
			runner.clear_downloads();
		}
		if let (Ok(runner), Ok(file)) = (&gooey.runner, &gooey.settings_file) {
			// without this folder there is no activity log either, and then nothing runs at all
			runner.use_openssh(file.newest().openssh).ok();
			Old::expire_by(runner.log(), file.clone());
		}
		let application = application.with_assets(Assets);
		// a click on the dock icon brings a window back after the last one was closed
		let reopened = gooey.clone();
		application.on_reopen(move |cx| reopened.show_window(None, cx));
		// macos hands these over before the app has started where a drop on the dock icon starts it
		let (dropped, drops) = channel::unbounded();
		application.on_open_urls(move |addresses| {
			dropped.try_send(addresses).ok();
		});
		application.run(move |cx: &mut App| {
			gpui_component::init(cx);
			Self::apply_theme(cx);
			gooey.save_when_quitting(cx);
			// keys come first, because the menu bar reads its shortcuts from them
			cx.bind_keys(Self::keys());
			cx.on_action(|_: &ShowAbout, cx| AboutWindow::open(cx));
			gooey.open_windows_when_asked(cx);
			cx.set_global(read);
			if let Ok(runner) = &gooey.runner {
				Activities::watch(runner, cx);
				GhWarning::check(Arc::clone(runner), cx);
				Updates::begin(Arc::clone(runner), cx);
			}
			let clicked = gooey.clone();
			Announcement::when_clicked(cx, move |folder, cx| clicked.show_window(Some(folder), cx));
			cx.set_menus(Self::menus("Undo", Tool::default()));
			gooey.show_window(env::args_os().nth(1).map(PathBuf::from), cx);
			#[cfg(feature = "debug-screen")]
			debug_screen::DebugWindow::begin(&gooey, cx);
			gooey.add_dropped(drops, cx);
			cx.activate(true);
			ready(cx);
		});
	}

	/// answers what asks for a window, whichever one is in front
	/// that one can't be told from the others while it hands on the key, so the look at them comes after it
	fn open_windows_when_asked(&self, cx: &mut App) {
		let quits = self.clone();
		cx.on_action(move |_: &Quit, cx| {
			let gooey = quits.clone();
			cx.defer(move |cx| Quitting::ask_and_show(&gooey, cx));
		});
		let updates = self.clone();
		cx.on_action(move |_: &CheckForUpdates, cx| {
			let gooey = updates.clone();
			cx.defer(move |cx| Updates::ask(&gooey, cx));
		});
		let activity = self.clone();
		cx.on_action(move |_: &ShowActivity, cx| {
			let gooey = activity.clone();
			cx.defer(move |cx| ActivityWindow::open(&gooey, cx));
		});
		cx.on_action(|_: &ShowUndoList, cx| cx.defer(UndoWindow::open));
		let preferences = self.clone();
		cx.on_action(move |_: &ShowPreferences, cx| {
			let gooey = preferences.clone();
			cx.defer(move |cx| Preferences::open(&gooey, cx));
		});
		let identities = self.clone();
		cx.on_action(move |_: &ManageIdentities, cx| {
			let gooey = identities.clone();
			cx.defer(move |cx| Preferences::open_identities(&gooey, cx));
		});
		let git = self.clone();
		cx.on_action(move |_: &ChooseGit, cx| {
			let gooey = git.clone();
			cx.defer(move |cx| Preferences::open_tool(&gooey, Tool::Git, cx));
		});
		let jj = self.clone();
		cx.on_action(move |_: &ChooseJj, cx| {
			let gooey = jj.clone();
			cx.defer(move |cx| Preferences::open_tool(&gooey, Tool::Jj, cx));
		});
		// a window to work in answers this itself, so it arrives here when there is none, when another window is in
		// front or while a question is open
		let without_window = self.clone();
		cx.on_action(move |_: &OpenRepository, cx| {
			let gooey = without_window.clone();
			cx.defer(move |cx| gooey.show_window(None, cx));
		});
	}

	/// what a window shows, unless that is another view than this one
	fn view<View: Render>(window: AnyWindowHandle, cx: &App) -> Option<Entity<View>> {
		let root = window.downcast::<Root>()?.read(cx).ok()?;
		root.view().clone().downcast().ok()
	}

	/// adds every folder that is dropped on the dock icon to the list of repositories, from now on
	fn add_dropped(&self, drops: Receiver<Vec<String>>, cx: &mut App) {
		let gooey = self.clone();
		cx.spawn(async move |cx| {
			while let Ok(addresses) = drops.recv().await {
				let folders = addresses.iter().filter_map(|address| {
					let address = Url::parse(address).ok()?;
					address.to_file_path().ok()
				});
				let folders = folders.collect::<Vec<_>>();
				if !cx.update(Self::bring_to_front::<MainWindow>) {
					cx.update(|cx| gooey.open_main_window(None, cx)).await;
				}
				cx.update(|cx| Self::in_main_window(cx, |main, window, cx| main.add_folders(folders, window, cx)));
			}
		})
		.detach();
	}

	/// the window with this view, and the one in front where there are several
	fn front<View: Render>(cx: &App) -> Option<(AnyWindowHandle, Entity<View>)> {
		// not every platform knows what is in front, and a window in the dock may be missing there
		let from_the_front = cx.window_stack().unwrap_or_default().into_iter();
		let mut windows = from_the_front.chain(cx.windows());
		windows.find_map(|window| Some((window, Self::view(window, cx)?)))
	}

	/// goes on in the window to work in, and says whether there is one
	fn in_main_window(cx: &mut App, then: impl FnOnce(&mut MainWindow, &mut Window, &mut Context<MainWindow>)) -> bool {
		// a window that closed in this very moment is none
		Self::front(cx).is_some_and(|(window, main)| {
			window
				.update(cx, |_, window, cx| {
					window.activate_window();
					main.update(cx, |main, cx| then(main, window, cx));
				})
				.is_ok()
		})
	}

	/// brings the window with this view to the front, and says whether there is one
	fn bring_to_front<View: Render>(cx: &mut App) -> bool {
		// a window that closed in this very moment needs no bringing to the front
		Self::front::<View>(cx)
			.is_some_and(|(window, _)| window.update(cx, |_, window, _| window.activate_window()).is_ok())
	}

	/// opens a window that shows a view and follows the light or dark look of the system
	/// all windows share one color, so the one in front says which, by the tool that its view is about
	fn open_window<View: Render>(
		options: WindowOptions,
		tool: fn(&View, &App) -> Tool,
		cx: &mut App,
		view: impl FnOnce(&mut Window, &mut App) -> Entity<View> + 'static,
	) -> Task<gpui::Result<WindowHandle<Root>>> {
		cx.open_window(options, move |window, cx| {
			window
				.observe_window_appearance(|window, cx| {
					Theme::sync_system_appearance(Some(window), cx);
				})
				.detach();
			let view = view(window, cx);
			let shown = view.downgrade();
			let color = move |window: &Window, cx: &mut App| {
				if window.is_window_active()
					&& let Some(shown) = shown.upgrade()
				{
					let picked = cx.default_global::<PickedTool>().0;
					Self::color_for(picked.unwrap_or_else(|| tool(shown.read(cx), cx)), cx);
				}
			};
			cx.new(|cx| {
				let changed = color.clone();
				cx.observe_in(&view, window, move |_, _, window, cx| changed(window, cx)).detach();
				cx.observe_window_activation(window, move |_, window, cx| color(window, cx)).detach();
				Root::new(view, window, cx)
			})
		})
	}

	/// opens the window to work in, or brings the one that is open to the front, where the folder shows from then on
	/// a question that is open there is about the repository behind it, which stays until i answered
	fn show_window(&self, folder: Option<PathBuf>, cx: &mut App) {
		let shown = folder.clone();
		let is_open = Self::in_main_window(cx, |main, window, cx| {
			if let Some(folder) = shown
				&& !window.has_active_dialog(cx)
			{
				main.open(folder, window, cx);
			}
		});
		if !is_open {
			self.open_main_window(folder, cx).detach();
		}
	}

	/// opens another window to work in, which is there once this is done
	fn open_main_window(&self, folder: Option<PathBuf>, cx: &mut App) -> Task<()> {
		let options = WindowOptions {
			window_bounds: Some(WindowBounds::Windowed(Bounds::centered(None, size(px(1280.), px(800.)), cx))),
			window_min_size: Some(size(px(800.), px(500.))),
			titlebar: Some(TitlebarOptions {
				title: Some("Gooey".into()),
				appears_transparent: true,
				// centered in the taller toolbar
				traffic_light_position: Some(point(px(14.), px(18.))),
			}),
			..TitleBar::window_options()
		};
		let gooey = self.clone();
		let opened = Self::open_window(options, MainWindow::tool, cx, move |window, cx| {
			cx.new(|cx| MainWindow::new(gooey.runner, gooey.settings_file, folder, window, cx))
		});
		cx.spawn(async move |cx| {
			// an app with a menu bar and no window would give no hint of what went wrong
			if let Err(error) = opened.await {
				eprintln!("Gooey couldn't open its window: {error}");
				cx.update(|cx| cx.quit());
			}
		})
	}

	/// the app only gives a future a moment when it quits, so the last click is waited for before that
	fn save_when_quitting(&self, cx: &App) {
		let Ok(file) = self.settings_file.clone() else {
			return;
		};
		cx.on_app_quit(move |_| {
			smol::block_on(file.save()).ok();
			async {}
		})
		.detach();
	}

	/// the one runner of the app, or the reason why no command may run
	/// it runs the git that i chose, also where that is gone, and the first one that is found without a choice, and
	/// keeps what was done for as long as i chose, and saves as i chose
	fn runner(support: &Path, chosen: &Settings) -> Result<Runner, LogError> {
		let log = ActivityLog::open(&support.join("activity"))?;
		let runner = Runner::new(PathBuf::from("git"), log, env::vars_os());
		let found = || runner.candidates(Tool::Git).into_iter().next();
		if let Some(git) = chosen.git.clone().or_else(found) {
			runner.use_git(git);
		}
		if let Some(jj) = &chosen.jj {
			runner.use_jj(jj.clone());
		}
		runner.keep_undo_for(chosen.undo_kept.duration());
		runner.save_when_asked(chosen.saves_when_asked);
		Ok(runner)
	}

	/// the text size of a mac app, the light or dark look that the system asks for, and the blue of a selected row
	/// for the entry of a menu that the pointer or the keyboard is on
	fn apply_theme(cx: &mut App) {
		Theme::update(cx, |theme| {
			theme.font_size = px(Self::FONT_SIZE);
			// in both looks, because every change between them reads its colors anew
			for look in [&mut theme.light_theme, &mut theme.dark_theme] {
				let colors = &mut Rc::make_mut(look).colors;
				colors.accent = Some(format!("#{:06x}", Self::SELECTED).into());
				colors.accent_foreground = Some("#ffffff".into());
				// what has the keyboard is in the blue of the mac, as far as its color can be told
				colors.ring = colors.accent.clone();
				// the library has a red button pale with red words, which reads as switched off
				colors.button_danger = Some("red-600".into());
				colors.button_danger_hover = Some("red-600/90".into());
				colors.button_danger_active = Some("red-700".into());
				colors.button_danger_foreground = Some("#ffffff".into());
			}
			Palette::apply(theme, Tool::default());
		});
		Theme::sync_system_appearance(None, cx);
	}

	/// the tool whose color shows now
	fn colored(cx: &App) -> Tool {
		cx.try_global::<Colored>().map_or_else(Tool::default, |colored| colored.0)
	}

	/// has the color follow what is picked in a sheet, and gives it back to the window after that
	fn color_sheet(picked: Option<Tool>, otherwise: Tool, cx: &mut App) {
		cx.set_global(PickedTool(picked));
		Self::color_for(picked.unwrap_or(otherwise), cx);
	}

	/// gives main buttons, tick boxes and radios the color of a tool, unless they have it already
	fn color_for(tool: Tool, cx: &mut App) {
		if Self::colored(cx) != tool {
			cx.set_global(Colored(tool));
			Theme::update(cx, |theme| Palette::apply(theme, tool));
			// the look that shows reads its colors anew, and stays the one it is
			Theme::change(cx.theme().mode, None, cx);
		}
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{Gooey, PressMain},
		crate::{
			git::{Action, NewBranch},
			sandbox::Sandbox,
			settings::{Settings, SettingsFile, UndoKept},
			vcs::Tool,
		},
		gpui::{
			AnyWindowHandle, AppContext, Context, Hsla, IntoElement, KeyBinding, KeyContext, Keymap, Keystroke, NoAction,
			Render, TestAppContext, Window, WindowOptions, div, rgb, white,
		},
		gpui_component::{ActiveTheme, Theme, ThemeMode, dialog::Confirm},
		std::{ffi::OsString, fs, path::PathBuf},
	};

	/// a view that is about a tool and nothing else
	struct Shown(Tool);

	impl Render for Shown {
		fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
			div()
		}
	}

	#[test]
	fn apply_theme_test_menus_are_as_blue_as_a_selected_row_after_every_change_of_the_look() {
		let app = TestAppContext::single();
		app.update(|cx| {
			gpui_component::init(cx);
			let plain = [ThemeMode::Light, ThemeMode::Dark].map(|mode| {
				Theme::change(mode, None, cx);
				(cx.theme().list_active, cx.theme().table_active)
			});
			Gooey::apply_theme(cx);
			for mode in [ThemeMode::Light, ThemeMode::Dark, ThemeMode::Light] {
				Theme::change(mode, None, cx);
				let theme = cx.theme();
				let blue = u32::from(theme.accent.to_rgb()) >> 8;
				assert_eq!(blue, Gooey::SELECTED, "{mode:?}");
				assert_eq!(theme.accent_foreground, white(), "{mode:?}");
				// nothing else turns blue with it, and the text keeps its size
				let others = (theme.list_active, theme.table_active);
				assert_eq!(others, plain[usize::from(mode.is_dark())], "{mode:?}");
				for ground in [theme.muted, theme.list_hover, theme.table_hover] {
					assert!(ground.s < 0.25, "{mode:?}: {ground:?}");
				}
				assert_eq!(theme.font_size, gpui::px(Gooey::FONT_SIZE));
			}
		});
	}

	#[test]
	fn color_for_test_primary_is_the_one_of_the_tool_and_everything_else_stays() {
		TestAppContext::single().update(|cx| {
			gpui_component::init(cx);
			Gooey::apply_theme(cx);
			for mode in [ThemeMode::Light, ThemeMode::Dark] {
				Theme::change(mode, None, cx);
				let pink = (cx.theme().colors, cx.theme().tokens);
				Gooey::color_for(Tool::Jj, cx);
				let blue = cx.theme().colors;
				let shown = [blue.primary, blue.button_primary, blue.button_primary_hover, blue.button_primary_active];
				for (shown, expected) in shown.into_iter().zip([0x0186c3, 0x0186c3, 0x017ab2, 0x016f9f]) {
					let (shown, expected) = (shown.to_rgb(), rgb(expected));
					// a color is kept by its hue, which moves each part of it by less than one step
					let parts = [shown.r - expected.r, shown.g - expected.g, shown.b - expected.b];
					assert!(parts.iter().all(|part| part.abs() < 1. / 255.), "{mode:?}: {shown:?}, {expected:?}");
				}
				// a look that was picked stays, whatever the system asks for
				assert_eq!(cx.theme().mode, mode);
				assert_eq!((blue.accent, blue.ring), (pink.0.accent, pink.0.ring), "{mode:?}");
				Gooey::color_for(Tool::Git, cx);
				assert!((cx.theme().colors, cx.theme().tokens) == pink, "{mode:?}");
			}
			// the other look has the color too, before anyone asks for it
			Gooey::color_for(Tool::Jj, cx);
			let blue = cx.theme().primary;
			Theme::change(ThemeMode::Light, None, cx);
			assert_eq!(cx.theme().primary, blue);
		});
	}

	#[test]
	fn open_window_test_window_in_front_decides_the_color_also_once_it_shows_something_else() {
		let mut app = TestAppContext::single();
		app.update(|cx| {
			gpui_component::init(cx);
			Gooey::apply_theme(cx);
		});
		let [(git, in_git), (jj, _)] = [Tool::Git, Tool::Jj].map(|tool| {
			let window = app.update(|cx| {
				let options = WindowOptions::default();
				Gooey::open_window(options, |shown: &Shown, _| shown.0, cx, move |_, cx| cx.new(|_| Shown(tool)))
			});
			let window = AnyWindowHandle::from(app.foreground_executor().block_test(window).expect("a window"));
			let view = app.update(|cx| Gooey::view::<Shown>(window, cx));
			(window, view.expect("its view"))
		});
		let color = |app: &mut TestAppContext| {
			app.run_until_parked();
			app.update(|cx| cx.theme().primary)
		};
		let front = |window: AnyWindowHandle, app: &mut TestAppContext| {
			window.update(app, |_, window, _| window.activate_window()).expect("it is open");
			color(app)
		};
		let show = |tool, app: &mut TestAppContext| {
			in_git.update(app, |shown, cx| {
				shown.0 = tool;
				cx.notify();
			});
			color(app)
		};
		let pink = front(git, &mut app);
		let blue = front(jj, &mut app);
		assert_ne!(pink, blue);
		// what changes behind the window in front says nothing until it comes to the front itself
		assert_eq!(show(Tool::Git, &mut app), blue);
		assert_eq!(front(git, &mut app), pink);
		assert_eq!(show(Tool::Jj, &mut app), blue);
		assert_eq!(show(Tool::Git, &mut app), pink);
	}

	#[test]
	fn runner_test_chosen_git_is_the_one_from_the_start_also_while_it_is_gone() {
		let sandbox = Sandbox::new();
		let runs = |chosen: Option<&PathBuf>| {
			let chosen = Settings { git: chosen.cloned(), ..Settings::default() };
			let runner = Gooey::runner(&sandbox.root().join("support"), &chosen);
			runner.expect("a log").git()
		};
		let gone = PathBuf::from("/nonexistent/git");
		assert_eq!(runs(Some(&gone)), gone);
		assert!(runs(None).ends_with("git"));
		assert_ne!(runs(None), gone);
	}

	#[test]
	fn runner_test_making_one_removes_no_file_so_no_test_clears_the_pictures_in_my_real_home() {
		let sandbox = Sandbox::new();
		let support = sandbox.root().join("support");
		// what a crash left of a download goes together with the old pictures, which a runner made here looks for
		// in the home of whoever runs the tests
		let left = support.join("downloads/1-0/file");
		fs::create_dir_all(left.parent().expect("a folder")).expect("folders");
		fs::write(&left, "half an image").expect("written");
		Gooey::runner(&support, &Settings::default()).expect("a log");
		assert!(left.exists());
	}

	#[test]
	fn runner_test_undo_is_kept_from_the_start_for_as_long_as_the_settings_say() {
		let sandbox = Sandbox::new();
		let days = UndoKept::ALL.map(|undo_kept| {
			let chosen = Settings { undo_kept, ..Settings::default() };
			let runner = Gooey::runner(&sandbox.root().join("support"), &chosen);
			runner.expect("a log").undo_kept().as_secs() / (24 * 60 * 60)
		});
		assert_eq!(days, [14, 30, 90, 365]);
	}

	#[test]
	fn runner_test_settings_that_are_damaged_or_can_not_be_read_let_go_of_no_entry_that_a_year_keeps() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("kept", &[("file", b"1\n")]);
		let branch = |name: &str| {
			Action::CreateBranch(NewBranch {
				name: OsString::from(name),
				start: OsString::from("main"),
				tracks: false,
				checks_out: false,
			})
		};
		sandbox.apply(&folder, branch("old")).expect("a branch");
		// the branch was made twenty days ago
		let undo = folder.join(".git/gooey/undo");
		let entries = fs::read_dir(&undo).expect("the journal");
		let entries = entries.map(|entry| entry.expect("readable").path());
		let mut entries = entries.filter(|entry| entry.extension().is_some_and(|kind| kind == "json"));
		let entry = entries.next().expect("an entry");
		let mut json = serde_json::from_slice::<serde_json::Value>(&fs::read(&entry).expect("readable")).expect("json");
		let old = json["id"].as_u64().expect("a number") - 20 * 24 * 60 * 60 * 1_000_000;
		json["id"] = old.into();
		let old = undo.join(format!("{old:020}.json"));
		fs::write(&old, serde_json::to_vec(&json).expect("json")).expect("written");
		fs::remove_file(entry).expect("removed");
		let support = sandbox.root().join("support");
		fs::create_dir(&support).expect("a new folder");
		let path = support.join("settings.json");
		// a year was chosen, and the file was cut off
		fs::write(&path, b"{\"undo_kept\": \"Year\", \"lines_unasked\": tr").expect("written");
		// the start that finds the damage, the one after it, before which nothing was saved, and one that finds
		// a folder where the file was
		for start in ["damaged", "after", "unreadable"] {
			if start == "unreadable" {
				fs::remove_file(&path).expect("removed");
				fs::create_dir(&path).expect("a new folder");
			}
			let file = SettingsFile::open(path.clone());
			assert_eq!(file.is_err(), start == "unreadable", "{start}");
			let read = file.unwrap_or_else(|_| SettingsFile::nowhere());
			let runner = Gooey::runner(&support, &read.newest()).expect("a log");
			assert_eq!(runner.undo_kept(), UndoKept::Year.duration(), "{start}");
			// the next action is what lets go of an entry that is too old
			sandbox.runner().keep_undo_for(runner.undo_kept());
			sandbox.apply(&folder, branch(start)).expect("a branch");
			assert!(old.exists(), "{start}");
		}
		// and the two weeks of a start without any file do let go of it, so the look above can fail
		fs::remove_dir(&path).expect("removed");
		let file = SettingsFile::open(path).expect("opened");
		let runner = Gooey::runner(&support, &file.newest()).expect("a log");
		sandbox.runner().keep_undo_for(runner.undo_kept());
		sandbox.apply(&folder, branch("first")).expect("a branch");
		assert!(!old.exists());
	}

	impl Gooey {
		/// how far two colors are apart for the eye, from 1 for the same to 21 for black on white
		pub(super) fn contrast(one: Hsla, other: Hsla) -> f32 {
			let bright = |color: Hsla| {
				let color = color.to_rgb();
				let part = |part: f32| match part <= 0.04045 {
					true => part / 12.92,
					false => ((part + 0.055) / 1.055).powf(2.4),
				};
				0.2126 * part(color.r) + 0.7152 * part(color.g) + 0.0722 * part(color.b)
			};
			let (one, other) = (bright(one), bright(other));
			(one.max(other) + 0.05) / (one.min(other) + 0.05)
		}
	}

	#[test]
	fn apply_theme_test_red_button_is_filled_and_its_words_can_be_read_on_it() {
		let app = TestAppContext::single();
		app.update(|cx| {
			gpui_component::init(cx);
			Gooey::apply_theme(cx);
			for mode in [ThemeMode::Light, ThemeMode::Dark] {
				Theme::change(mode, None, cx);
				let theme = cx.theme();
				let words = theme.button_danger_foreground;
				// a pale one reads as switched off, which is how one that is switched off looks
				for red in [theme.button_danger, theme.button_danger_active] {
					assert_eq!(red.a, 1., "{mode:?}");
					let apart = Gooey::contrast(words, red);
					assert!(apart >= 4.5, "{mode:?}: {apart}");
				}
				assert!(theme.button_danger_hover.a >= 0.9, "{mode:?}");
				let red = theme.button_danger.to_rgb();
				assert!(red.r > 2. * red.g.max(red.b), "{mode:?}: {red:?}");
			}
		});
	}

	#[test]
	fn apply_theme_test_sidebar_is_a_gray_that_names_can_be_read_on_and_a_field_with_the_keys_is_blue() {
		let contrast = Gooey::contrast;
		let app = TestAppContext::single();
		app.update(|cx| {
			gpui_component::init(cx);
			Gooey::apply_theme(cx);
			for mode in [ThemeMode::Light, ThemeMode::Dark] {
				Theme::change(mode, None, cx);
				let theme = cx.theme();
				let around = theme.sidebar;
				let picked = around.blend(theme.sidebar_foreground.opacity(0.15));
				for behind in [around, picked] {
					let names = contrast(theme.sidebar_foreground, behind);
					assert!(names >= 4.5, "{mode:?}: {names}");
				}
				// 1.31 between the two is what looks right
				let apart = contrast(around, theme.background);
				assert!((1.25..1.4).contains(&apart), "{mode:?}: {apart}");
				// what stands beside the names is softer than they are
				let icons = contrast(theme.muted_foreground, around);
				assert!(icons < contrast(theme.sidebar_foreground, around));
				assert_eq!(u32::from(theme.ring.to_rgb()) >> 8, Gooey::SELECTED);
			}
		});
	}

	#[test]
	fn keys_test_return_presses_the_main_button_and_space_stays_with_what_has_the_focus() {
		let confirm = Confirm { secondary: false };
		// the component library takes return away from everything inside a dialog
		let library = [
			KeyBinding::new("enter", confirm.clone(), Some("Dialog")),
			KeyBinding::new("enter", NoAction, Some("DialogContent")),
			KeyBinding::new("enter", confirm.clone(), Some("Select")),
			KeyBinding::new("enter", confirm.clone(), Some("List")),
		];
		let keymap = Keymap::new(library.into_iter().chain(Gooey::keys()).collect());
		let bound = |key: &'static str, contexts: &[&str]| {
			let contexts = contexts.iter().map(|context| KeyContext::parse(context).expect("a context"));
			let key = Keystroke::parse(key).expect("a key");
			let (bindings, _) = keymap.bindings_for_input(&[key], &contexts.collect::<Vec<_>>());
			bindings.into_vec()
		};
		let dialog = ["Root", "Dialog", "DialogContent"];
		let pressed = bound("enter", &dialog);
		let first = pressed.first().expect("a binding for return");
		assert!(first.action().partial_eq(&confirm));
		// also from a list that is closed, which the library opens with it, and not from one that is open
		let first_of = |contexts: &[&str]| {
			let bindings = bound("enter", contexts);
			bindings.first().expect("a binding").action().boxed_clone()
		};
		let closed = [&dialog[..], &["Select"]].concat();
		assert!(first_of(&closed).partial_eq(&PressMain));
		let open = [&closed[..], &["List"]].concat();
		assert!(first_of(&open).partial_eq(&confirm));
		// a tick box is ticked with it, and cancel is pressed with it
		assert!(bound("space", &dialog).is_empty());
		// outside of a dialog return means nothing to the app
		for context in ["Files", "History", "Input"] {
			assert!(bound("enter", &["Root", context]).is_empty(), "{context}");
		}
	}
}
