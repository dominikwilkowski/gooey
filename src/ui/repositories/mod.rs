mod details;
mod hosted;
mod hosted_list;
mod list;
mod making;
mod menu;
mod notice;
#[cfg(feature = "debug-screen")]
pub mod pretend;
mod quickly;
mod rows;
mod sheet;

pub use sheet::{FolderPicker, Sheet};

use {
	super::{
		Gooey, SelectNext, SelectPrevious, history::History, main_window::MainWindow, open_menu::DropdownMenu,
		quitting::Quitting, session::Loaded, sidebar::Mark, switching::Switching,
	},
	crate::{
		activities::{Activities, Stops, Work},
		command::{Invocation, Runner},
		git::Repository,
		repository::{Folder, ListError, Listed, Move},
		settings::{Settings, SettingsFile},
		vcs::{Failure, Tool},
	},
	details::Details,
	gpui::{
		AnyElement, App, AppContext, Context, Div, Entity, EventEmitter, ExternalPaths, FocusHandle, FontWeight,
		IntoElement, KeyBinding, ParentElement, Render, ScrollStrategy, SharedString, Styled, Subscription, Task,
		UniformListScrollHandle, Window, actions, div, prelude::*, px, rgb,
	},
	gpui_component::{
		ActiveTheme, Icon, ResizableState, WindowExt,
		button::{Button, ButtonVariants},
		dialog::DialogFooter,
		h_flex, h_resizable,
		input::{InputEvent, InputState},
		resizable_panel, v_flex,
	},
	gpui_kit_assets::IconName,
	hosted::{CloneWanted, Hosted, OrderWanted},
	menu::RepositoryMenu,
	notice::{Notice, Offer},
	quickly::Quickly,
	rows::{Picked, Row},
	smol::{fs, future},
	std::{
		collections::{HashMap, HashSet},
		path::{Path, PathBuf},
		sync::Arc,
	},
};

actions!(
	gooey,
	[
		ShowRepositories,
		OpenQuickly,
		CloneRepository,
		CreateRepository,
		OpenPicked,
		RenamePicked,
		RemovePicked,
		OpenGroup,
		CloseGroup,
		NewGroup
	]
);

/// what the list wants from the window that it is in
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Wanted {
	Open(PathBuf),
	OpenInNewWindow(PathBuf),
	/// the settings have changed and want to be saved
	Save,
}

impl EventEmitter<Wanted> for RepositoriesView {}

/// a name in the list that is being written anew
struct Renaming {
	picked: Picked,
	name: Entity<InputState>,
	_typed: Subscription,
}

/// my repositories in the folders that i made for them, which are groups in the code, and what github has
pub struct RepositoriesView {
	runner: Arc<Runner>,
	settings_file: SettingsFile,
	/// what the file held when it was looked at last
	settings: Settings,
	picked: Option<Picked>,
	/// the folder that would take the repository that is held over it
	takes: Option<Picked>,
	words: Entity<InputState>,
	focus: FocusHandle,
	scroll: UniformListScrollHandle,
	split: Entity<ResizableState>,
	/// the folders that are gone, as far as their disks have answered
	missing: HashSet<PathBuf>,
	/// the listed folders that are repositories of jj
	of_jj: HashSet<PathBuf>,
	/// the ones that jj knows, also where i chose git for them
	known_to_jj: HashSet<PathBuf>,
	/// the folders whose disk has not answered yet, and whether they are to be asked about once more after that
	looking: HashMap<PathBuf, bool>,
	details: Option<(Folder, Loaded<Details>)>,
	reading: Option<Task<()>>,
	renaming: Option<Renaming>,
	/// whether what an earlier move left is still being looked at, which can change the list
	is_recovering: bool,
	moving: Option<Move>,
	/// the clones that are running, by their names among what goes on
	clones: Vec<SharedString>,
	/// how many repositories were made or moved here, which numbers them
	tickets: u64,
	notices: Vec<Notice>,
	hosted: Entity<Hosted>,
	_typed: Subscription,
}

impl RepositoriesView {
	/// what the settings keep the closed groups under, where the other folders stand under their repository
	const GROUPS: &'static str = "";

	pub fn keys() -> Vec<KeyBinding> {
		let here = Some("Repositories");
		vec![
			// the shortcut for the list of repositories
			KeyBinding::new("cmd-ctrl-r", ShowRepositories, None),
			KeyBinding::new("cmd-shift-o", OpenQuickly, None),
			KeyBinding::new("down", SelectNext, here),
			KeyBinding::new("up", SelectPrevious, here),
			KeyBinding::new("enter", OpenPicked, here),
			KeyBinding::new("shift-enter", RenamePicked, here),
			// the key that deletes a branch in the sidebar
			KeyBinding::new("backspace", RemovePicked, here),
			KeyBinding::new("right", OpenGroup, here),
			KeyBinding::new("left", CloseGroup, here),
			// the shortcut of the finder
			KeyBinding::new("cmd-shift-n", NewGroup, here),
			// the field has the keyboard while the arrows go through the list below it
			KeyBinding::new("down", SelectNext, Some("OpenQuickly > Input")),
			KeyBinding::new("up", SelectPrevious, Some("OpenQuickly > Input")),
		]
	}

	pub fn new(runner: Arc<Runner>, settings_file: SettingsFile, window: &mut Window, cx: &mut Context<Self>) -> Self {
		let words = cx.new(|cx| InputState::new(window, cx).placeholder("Find a repository"));
		let _typed = cx.subscribe_in(&words, window, |this, words, event, window, cx| match event {
			InputEvent::Change => {
				this.scroll.scroll_to_item(0, ScrollStrategy::Top);
				cx.notify();
			}
			// nothing was looked for yet, and the first of all repositories is no find
			InputEvent::PressEnter { .. } if !words.read(cx).value().trim().is_empty() => {
				let mut rows = this.rows(cx).into_iter();
				let found = rows.find_map(|row| match row {
					Row::Repository(listed) => Some(listed.folder),
					Row::Group { .. } => None,
				});
				if let Some(folder) = found {
					this.pick(Picked::Repository(folder.clone()), cx);
					this.open_or_locate(&folder, window, cx);
				}
			}
			_ => {}
		});
		let settings = settings_file.clone();
		let hosted = cx.new(|cx| Hosted::new(Arc::clone(&runner), settings, window, cx));
		cx.subscribe_in(&hosted, window, |this, _, wanted: &CloneWanted, window, cx| {
			this.ask_to_clone(&wanted.0, window, cx)
		})
		.detach();
		cx.subscribe(&hosted, |this, _, wanted: &OrderWanted, cx| {
			this.change(|settings| settings.hosted_order = wanted.0, cx);
		})
		.detach();
		// what it asks github in the background is said beside the running clones
		cx.observe(&hosted, |_, _, cx| cx.notify()).detach();
		cx.on_release(Self::leave_clones).detach();
		// the preferences and every other window change the same settings
		cx.observe_global::<SettingsFile>(|this, cx| {
			this.settings = this.settings_file.newest();
			cx.notify();
		})
		.detach();
		let mut view = Self {
			runner,
			settings: settings_file.newest(),
			settings_file,
			picked: None,
			takes: None,
			words,
			focus: cx.focus_handle(),
			scroll: UniformListScrollHandle::new(),
			split: cx.new(|_| ResizableState::default()),
			missing: HashSet::new(),
			of_jj: HashSet::new(),
			known_to_jj: HashSet::new(),
			looking: HashMap::new(),
			details: None,
			reading: None,
			renaming: None,
			is_recovering: false,
			moving: None,
			clones: Vec::new(),
			tickets: 0,
			notices: Vec::new(),
			hosted,
			_typed,
		};
		view.recover(cx);
		view
	}

	/// brings the list and the disk back together after a move that never came to its end, before the list shows
	fn recover(&mut self, cx: &mut Context<Self>) {
		self.is_recovering = true;
		let (runner, file) = (Arc::clone(&self.runner), self.settings_file.clone());
		let recovering = cx.background_spawn(async move { Move::recover(&runner, &file).await });
		// a window that closes meanwhile stops nothing halfway
		cx.spawn(async move |this, cx| {
			let recovered = recovering.await;
			this
				.update(cx, |this, cx| {
					this.is_recovering = false;
					match recovered {
						Ok(remains) => this.notices.extend(remains.iter().map(Notice::failed)),
						Err(error) => this.notices.push(Notice::failed(error)),
					}
					// a save that has nothing to write would take back what the window says about a damaged file
					if this.settings != this.settings_file.newest() {
						cx.emit(Wanted::Save);
					}
					this.refresh(cx);
				})
				.ok();
		})
		.detach();
	}

	/// comes on screen and takes the keyboard
	pub fn show(&mut self, window: &mut Window, cx: &mut Context<Self>) {
		self.focus.focus(window, cx);
		self.refresh(cx);
	}

	/// looks at the settings and the folders anew
	pub fn refresh(&mut self, cx: &mut Context<Self>) {
		self.settings = self.settings_file.newest();
		self.look(cx);
		self.read_details(cx);
		cx.notify();
	}

	/// whether what is on screen comes from github, which is asked again when it is picked and when i say so
	pub fn is_github(&self) -> bool {
		self.picked == Some(Picked::GitHub)
	}

	/// whether the list of github is on screen and says in its own place that gh is missing or logged out
	pub fn says_gh_is_shut(&self, cx: &App) -> bool {
		self.is_github() && self.hosted.read(cx).names_remedy(cx)
	}

	/// asks github anew for the list that is on screen
	pub fn reload(&mut self, cx: &mut Context<Self>) {
		self.hosted.update(cx, Hosted::refresh);
	}

	/// changes the settings on top of what they are by now, and has the window save them
	fn change<Answer>(&mut self, change: impl FnOnce(&mut Settings) -> Answer, cx: &mut Context<Self>) -> Answer {
		let answer = self.settings_file.edit(change);
		self.settings = self.settings_file.newest();
		cx.emit(Wanted::Save);
		cx.notify();
		answer
	}

	fn rows(&self, cx: &App) -> Vec<Row> {
		let words = self.words.read(cx).value();
		Row::of(&self.settings.repositories, &words, |group| Self::is_open(&self.settings, group))
	}

	fn listed(&self, folder: &Folder) -> Option<&Listed> {
		let mut listed = self.settings.repositories.listed().iter();
		listed.find(|listed| listed.folder == *folder)
	}

	fn is_missing(&self, folder: &Folder) -> bool {
		self.missing.contains(AsRef::<Path>::as_ref(folder))
	}

	/// whether a repository can go elsewhere, which one of jj can't, because its other workspaces would not find it
	/// there, and only one goes at a time
	fn can_move(&self, folder: &Folder) -> bool {
		!self.is_missing(folder) && !self.known_to_jj.contains(AsRef::<Path>::as_ref(folder)) && self.moving.is_none()
	}

	/// the other tool that a repository could be worked on with, and nothing where there is none
	fn can_use(&self, folder: &Folder) -> Option<Tool> {
		match self.of_jj.contains(AsRef::<Path>::as_ref(folder)) {
			_ if self.is_missing(folder) => None,
			true => Some(Tool::Git),
			false => Switching::has_jj(&self.runner).then_some(Tool::Jj),
		}
	}

	/// asks for each folder whether it is still there and what it is, each on its own and away from the window, because
	/// a disk that is away can take long to answer and must hold up neither the window nor the other folders
	fn look(&mut self, cx: &mut Context<Self>) {
		let listed = self.settings.repositories.listed().iter();
		let folders = listed.map(|listed| listed.folder.clone());
		for folder in folders.collect::<Vec<_>>() {
			self.look_at(folder, cx);
		}
	}

	fn look_at(&mut self, folder: Folder, cx: &mut Context<Self>) {
		let path = AsRef::<Path>::as_ref(&folder).to_path_buf();
		// the answer on its way can be from before what this is asked for, so it is asked for once more then
		if let Some(again) = self.looking.get_mut(&path) {
			*again = true;
			return;
		}
		self.looking.insert(path.clone(), false);
		let asked = folder.clone();
		let look = smol::unblock(move || asked.is_missing());
		cx.spawn(async move |this, cx| {
			let tools = future::zip(Tool::of(&path), Tool::has_jj(&path));
			let (is_missing, (tool, has_jj)) = future::zip(look, tools).await;
			this
				.update(cx, |this, cx| {
					let again = this.looking.remove(&path) == Some(true);
					let sets = [
						(&mut this.of_jj, tool == Some(Tool::Jj)),
						(&mut this.known_to_jj, has_jj),
						(&mut this.missing, is_missing),
					];
					let changed = sets.map(|(set, is_in)| match is_in {
						true => set.insert(path.clone()),
						false => set.remove(&path),
					});
					if changed.contains(&true) {
						this.read_details(cx);
						cx.notify();
					}
					if again {
						this.look_at(folder, cx);
					}
				})
				.ok();
		})
		.detach();
	}

	fn pick(&mut self, picked: Picked, cx: &mut Context<Self>) {
		if picked == Picked::GitHub {
			self.hosted.update(cx, |hosted, cx| hosted.show(cx));
		}
		self.picked = Some(picked);
		self.read_details(cx);
		cx.notify();
	}

	/// asks git about the selected repository, where a selection that goes on meanwhile takes the question back
	fn read_details(&mut self, cx: &mut Context<Self>) {
		let folder = match &self.picked {
			Some(Picked::Repository(folder)) if !self.is_missing(folder) => folder.clone(),
			_ => {
				(self.details, self.reading) = (None, None);
				return;
			}
		};
		// what is known of the same repository stays on screen until there is something newer
		if self.details.as_ref().is_none_or(|(known, _)| *known != folder) {
			self.details = Some((folder.clone(), Loaded::Loading));
		}
		let path = AsRef::<Path>::as_ref(&folder).to_path_buf();
		let allowed = self.settings.allowed.clone();
		let reading = Details::read(path, Arc::clone(&self.runner), allowed);
		let reading = cx.background_spawn(reading);
		self.reading = Some(cx.spawn(async move |this, cx| {
			let details = reading.await;
			this
				.update(cx, |this, cx| {
					this.details = Some((folder, details.into()));
					cx.notify();
				})
				.ok();
		}));
	}

	/// the list learns that a repository was opened: under the folder that it is listed with, or as a new one
	pub fn opened(&mut self, asked: &Path, top: &Path, cx: &mut Context<Self>) {
		let open = |this: &mut Self, folder: Folder, cx: &mut Context<Self>| {
			this.picked = Some(Picked::Repository(folder.clone()));
			this.change(|settings| settings.repositories.open(folder), cx);
		};
		let [asked, top] = [asked, top].map(|path| Folder::try_from(path.to_path_buf()).ok());
		if let Some(listed) = asked.filter(|asked| self.listed(asked).is_some()) {
			open(self, listed, cx);
		} else if let Some(top) = top {
			self.find_listed(top, cx, open);
		}
	}

	/// goes on with the folder that a repository is listed with, which can lead to it through a link, or with its
	/// own where it is not listed
	fn find_listed(
		&mut self,
		top: Folder,
		cx: &mut Context<Self>,
		then: impl FnOnce(&mut Self, Folder, &mut Context<Self>) + 'static,
	) {
		let repositories = self.settings_file.newest().repositories;
		let looking = smol::unblock(move || {
			let mut listed = repositories.listed().iter().map(|listed| &listed.folder);
			let is_same = |listed: &&Folder| {
				let real = AsRef::<Path>::as_ref(*listed).canonicalize();
				real.is_ok_and(|real| real == AsRef::<Path>::as_ref(&top))
			};
			listed.find(is_same).unwrap_or(&top).clone()
		});
		cx.spawn(async move |this, cx| {
			let folder = looking.await;
			this.update(cx, |this, cx| then(this, folder, cx)).ok();
		})
		.detach();
	}

	fn open(&mut self, folder: &Folder, cx: &mut Context<Self>) {
		let path = AsRef::<Path>::as_ref(folder).to_path_buf();
		cx.emit(Wanted::Open(path));
	}

	/// opens a repository, or looks for one whose folder is gone
	fn open_or_locate(&mut self, folder: &Folder, window: &mut Window, cx: &mut Context<Self>) {
		match self.is_missing(folder) {
			true => self.locate(folder.clone(), window, cx),
			false => self.open(folder, cx),
		}
	}

	pub fn open_quickly(&mut self, window: &mut Window, cx: &mut Context<Self>) {
		// another window can have changed the list since it was looked at here
		let repositories = self.settings_file.newest().repositories;
		let listed = repositories.recent_first();
		let listed = listed.into_iter().cloned().collect();
		let view = cx.entity().downgrade();
		Quickly::ask(listed, window, cx, move |folder, _, cx| {
			view.update(cx, |view, cx| view.open(folder, cx)).ok();
		});
	}

	fn follow(&mut self, entry: RepositoryMenu, folder: &Folder, window: &mut Window, cx: &mut Context<Self>) {
		let path = AsRef::<Path>::as_ref(folder);
		match entry {
			RepositoryMenu::Open => self.open(folder, cx),
			RepositoryMenu::OpenInNewWindow => cx.emit(Wanted::OpenInNewWindow(path.to_path_buf())),
			RepositoryMenu::ShowInFinder => cx.reveal_path(path),
			RepositoryMenu::OpenInTerminal => self.open_in_terminal(path, cx),
			RepositoryMenu::Locate => self.locate(folder.clone(), window, cx),
			RepositoryMenu::MoveTo => self.ask_where_to(folder.clone(), window, cx),
			RepositoryMenu::UseJj => self.ask_to_use(Tool::Jj, folder, window, cx),
			RepositoryMenu::UseGit => self.ask_to_use(Tool::Git, folder, window, cx),
			RepositoryMenu::Rename => self.rename(Picked::Repository(folder.clone()), window, cx),
			RepositoryMenu::Remove => self.remove(folder, cx),
			// it only opens the groups beside it
			RepositoryMenu::Group => {}
		}
	}

	fn ask_to_use(&self, tool: Tool, folder: &Folder, window: &mut Window, cx: &mut Context<Self>) {
		let path = AsRef::<Path>::as_ref(folder).to_path_buf();
		let view = cx.entity().downgrade();
		Switching::ask(cx.entity_id(), path, tool, Arc::clone(&self.runner), window, cx, move |cx| {
			view.update(cx, Self::refresh).ok();
		});
	}

	pub fn open_in_terminal(&mut self, folder: &Path, cx: &mut Context<Self>) {
		let runner = Arc::clone(&self.runner);
		let terminal = Invocation::terminal(folder);
		let opening = cx.background_spawn(async move { runner.run(terminal).await });
		cx.spawn(async move |this, cx| {
			let failure = match opening.await {
				Ok(outcome) if outcome.succeeded() => return,
				Ok(outcome) => Failure::Refused(outcome),
				Err(error) => Failure::Run(error),
			};
			this.update(cx, |this, cx| this.notify(Notice::failed(failure), cx)).ok();
		})
		.detach();
	}

	/// finds the repository that a folder belongs to and goes on with the top of it, and says so where there is
	/// none
	fn find(
		&mut self,
		folder: PathBuf,
		cx: &mut Context<Self>,
		then: impl FnOnce(&mut Self, Folder, &mut Context<Self>) + 'static,
	) {
		let (runner, allowed) = (Arc::clone(&self.runner), self.settings.allowed.clone());
		let looked = folder.clone();
		let look = cx.background_spawn(async move {
			match Tool::found_at(&looked).await {
				// what is missing for it is said when it is opened, and git would find another one around it
				Some((Tool::Jj, top)) => Ok(top),
				_ => Repository::open(&looked, runner, &allowed).await.map(|repository| repository.folder().to_path_buf()),
			}
		});
		cx.spawn(async move |this, cx| {
			let top = match look.await {
				Ok(top) => Ok(top),
				// it is a repository, and its programs are asked about when it is opened
				Err(Failure::NamesPrograms(asked)) => Ok(asked.folder),
				Err(error) => Err(error),
			};
			this
				.update(cx, |this, cx| match top {
					Ok(top) => match Folder::try_from(top.clone()) {
						Ok(top) => then(this, top, cx),
						Err(_) => this.notify(
							Notice::failed(format!(
								"\u{201c}{}\u{201d} isn't valid UTF-8, so it can't go in the list",
								top.display()
							)),
							cx,
						),
					},
					Err(error) => this.notify(
						Notice::failed(format!("Couldn't open \u{201c}{}\u{201d} as a repository: {error}", folder.display())),
						cx,
					),
				})
				.ok();
		})
		.detach();
	}

	pub fn add(&mut self, folder: PathBuf, cx: &mut Context<Self>) {
		self.find(folder, cx, |this, top, cx| {
			this.find_listed(top, cx, |this, folder, cx| {
				let added = folder.clone();
				this.change(|settings| settings.repositories.add(added), cx);
				this.look(cx);
				this.pick(Picked::Repository(folder), cx);
			})
		});
	}

	fn ask_to_add(&mut self, window: &mut Window, cx: &mut Context<Self>) {
		let view = cx.entity().downgrade();
		FolderPicker::ask("Add", window, cx, move |folder, _, cx| {
			view.update(cx, |view, cx| view.add(folder, cx)).ok();
		});
	}

	fn locate(&mut self, from: Folder, window: &mut Window, cx: &mut Context<Self>) {
		let view = cx.entity().downgrade();
		FolderPicker::ask("Locate", window, cx, move |folder, _, cx| {
			view.update(cx, |view, cx| view.locate_at(from, folder, cx)).ok();
		});
	}

	/// gives a repository whose folder is gone the folder where it is now, with everything that is kept for it
	pub fn locate_at(&mut self, from: Folder, folder: PathBuf, cx: &mut Context<Self>) {
		let gone = AsRef::<Path>::as_ref(&from).to_path_buf();
		let looking = cx.background_spawn(async move {
			// what is kept stands under the folder as the disk spells it, and only the one around it can still say
			let around = fs::canonicalize(gone.parent()?).await.ok()?;
			Some(around.join(gone.file_name()?))
		});
		cx.spawn(async move |this, cx| {
			let real = looking.await;
			let real = real.unwrap_or_else(|| AsRef::<Path>::as_ref(&from).to_path_buf());
			let found = move |this: &mut Self, top: Folder, cx: &mut Context<Self>| {
				// its disk can be back since the list looked
				if top == from {
					this.look(cx);
					return this.pick(Picked::Repository(top), cx);
				}
				let to = AsRef::<Path>::as_ref(&top).to_path_buf();
				let located = this.change(
					|settings| {
						settings.repositories.relocate(&from, top.clone())?;
						settings.rekey(&real, &to);
						Ok::<_, ListError>(())
					},
					cx,
				);
				match located {
					Ok(()) => {
						this.follow_notices(&from, &top);
						// the window with this list can only follow once this is done
						cx.defer(move |cx| MainWindow::follow_everywhere(&real, &to, cx));
						this.look(cx);
						this.pick(Picked::Repository(top), cx);
					}
					Err(error) => this.notify(Notice::failed(error), cx),
				}
			};
			this.update(cx, |this, cx| this.find(folder, cx, found)).ok();
		})
		.detach();
	}

	fn rename(&mut self, picked: Picked, window: &mut Window, cx: &mut Context<Self>) {
		let name = match &picked {
			Picked::Group(name) if self.settings.repositories.groups().contains(name) => name.clone(),
			Picked::Repository(folder) => match self.listed(folder) {
				Some(listed) => listed.name.clone(),
				None => return,
			},
			// another window can have taken the group off the list
			Picked::Group(_) | Picked::GitHub => return,
		};
		let name = cx.new(|cx| InputState::new(window, cx).default_value(name));
		name.update(cx, |name, cx| {
			name.focus(window, cx);
			name.select_all(window, cx);
		});
		let typed = cx.subscribe_in(&name, window, |this, _, event: &InputEvent, window, cx| {
			match event {
				InputEvent::PressEnter { .. } => this.leave_field(window, cx),
				// a click elsewhere keeps the new name, as in the finder
				InputEvent::Blur => this.finish_renaming(cx),
				_ => {}
			}
		});
		self.picked = Some(picked.clone());
		self.reveal(&picked, window, cx);
		self.renaming = Some(Renaming { picked, name, _typed: typed });
		cx.notify();
	}

	/// scrolls to a line of the list, and takes away what hides it: the words in the field or a closed group
	fn reveal(&mut self, picked: &Picked, window: &mut Window, cx: &mut Context<Self>) {
		let place = |this: &Self, cx: &App| {
			let rows = this.rows(cx);
			rows.iter().position(|row| row.picked() == *picked)
		};
		if place(self, cx).is_none() {
			self.words.update(cx, |words, cx| words.set_value("", window, cx));
		}
		if place(self, cx).is_none()
			&& let Picked::Repository(folder) = picked
			&& let Some(group) = self.listed(folder).and_then(|listed| listed.group.clone())
		{
			self.toggle(&group, cx);
		}
		if let Some(place) = place(self, cx) {
			self.scroll.scroll_to_item(place, ScrollStrategy::Nearest);
		}
	}

	/// keeps the name that is typed and gives the keyboard to the list, also before a menu opens, which gives it back
	/// to what had it and would find the field gone
	fn leave_field(&mut self, window: &mut Window, cx: &mut Context<Self>) {
		if self.renaming.is_some() {
			self.finish_renaming(cx);
			self.focus.focus(window, cx);
		}
	}

	fn finish_renaming(&mut self, cx: &mut Context<Self>) {
		let Some(renaming) = self.renaming.take() else {
			return;
		};
		cx.notify();
		let name = String::from(renaming.name.read(cx).value().trim());
		// a name that was emptied stays what it was, as in the finder
		if name.is_empty() {
			return;
		}
		let renamed = match &renaming.picked {
			Picked::Repository(folder) => self.change(|settings| settings.repositories.rename(folder, &name), cx),
			Picked::Group(group) => {
				let renamed = self.change(
					|settings| {
						settings.repositories.rename_group(group, &name)?;
						// a closed group stays closed under its new name
						let is_open = Self::is_open(settings, group);
						Self::set_open_in(settings, group, true);
						Self::set_open_in(settings, &name, is_open);
						Ok(())
					},
					cx,
				);
				if renamed.is_ok() {
					self.picked = Some(Picked::Group(name));
				}
				renamed
			}
			Picked::GitHub => Ok(()),
		};
		if let Err(error) = renamed {
			self.notify(Notice::failed(error), cx);
		}
	}

	/// makes a group for a repository or without anything in it, open for what will be, and has its name written
	/// right away as in the finder
	fn new_group(&mut self, member: Option<&Folder>, window: &mut Window, cx: &mut Context<Self>) {
		// the keys work in the field too, and the name in it is meant for the group before this one
		self.finish_renaming(cx);
		let made = self.change(
			|settings| {
				let list = &mut settings.repositories;
				let group = Row::new_group(list);
				match member {
					Some(folder) => list.set_group(folder, Some(&group))?,
					None => list.add_group(&group)?,
				}
				// an earlier one of this name can have left its mark that it was closed
				Self::set_open_in(settings, &group, true);
				Ok::<_, ListError>(group)
			},
			cx,
		);
		match made {
			Ok(group) => self.rename(Picked::Group(group), window, cx),
			Err(error) => self.notify(Notice::failed(error), cx),
		}
	}

	/// takes a group off the list, where what is in it stays listed, so it needs no question
	fn delete_group(&mut self, group: &str, cx: &mut Context<Self>) {
		match self.change(|settings| settings.repositories.remove_group(group), cx) {
			Ok(removed) => {
				if self.picked == Some(Picked::Group(removed.name.clone())) {
					self.picked = None;
				}
				let text = format!(
					"Deleted the folder \u{201c}{}\u{201d} from the list. Its repositories are still listed, and nothing \
					 changed on disk",
					removed.name
				);
				let offer = Offer::PutGroupBack(removed);
				self.notify(Notice::done(text, Some(offer)), cx);
			}
			Err(error) => self.notify(Notice::failed(error), cx),
		}
	}

	/// puts a repository at the end of a group, or out of every group
	fn put_into(&mut self, folder: &Folder, group: Option<&str>, cx: &mut Context<Self>) {
		let put = self.change(|settings| settings.repositories.set_group(folder, group), cx);
		if let Err(error) = put {
			self.notify(Notice::failed(error), cx);
		}
	}

	fn drop_onto(&mut self, dragged: &Picked, onto: Option<&Row>, cx: &mut Context<Self>) {
		self.takes = None;
		let dropped = self.change(|settings| dragged.drop_onto(onto, &mut settings.repositories), cx);
		if let Err(error) = dropped {
			self.notify(Notice::failed(error), cx);
		}
	}

	/// takes a repository off the list and never touches its folder, so it needs no question
	fn remove(&mut self, folder: &Folder, cx: &mut Context<Self>) {
		let listed = self.settings.repositories.listed().iter();
		let mut after = listed.skip_while(|listed| listed.folder != *folder).skip(1);
		let before = after.next().map(|listed| listed.folder.clone());
		match self.change(|settings| settings.repositories.remove(folder), cx) {
			Ok(listed) => {
				if self.picked == Some(Picked::Repository(folder.clone())) {
					self.picked = None;
					self.read_details(cx);
				}
				let text = format!("Removed \u{201c}{}\u{201d} from the list. Its folder is still on disk", listed.name);
				let offer = Offer::PutBack(listed, before);
				self.notify(Notice::done(text, Some(offer)), cx);
			}
			Err(error) => self.notify(Notice::failed(error), cx),
		}
	}

	fn ask_where_to(&mut self, from: Folder, window: &mut Window, cx: &mut Context<Self>) {
		let view = cx.entity().downgrade();
		FolderPicker::ask("Move Here", window, cx, move |parent, window, cx| {
			let name = AsRef::<Path>::as_ref(&from).file_name();
			let place = Folder::try_from(parent).ok().zip(name);
			if let Some(to) = place.and_then(|(parent, name)| parent.child(name)) {
				Self::confirm_move(Move { from, to }, window, cx, move |moving, cx| {
					view.update(cx, |view, cx| view.carry_out(moving, cx)).ok();
				});
			}
		});
	}

	fn confirm_move(moving: Move, window: &mut Window, cx: &mut App, yes: impl Fn(Move, &mut App) + Clone + 'static) {
		let shown = |folder: &Folder| {
			let folder = SharedString::from(folder.to_string());
			div().w_full().child(folder)
		};
		window.open_alert_dialog(cx, move |alert, _, cx| {
			let muted = cx.theme().muted_foreground;
			let row = |label: &'static str, folder: &Folder| {
				let label = div().flex_none().w(px(48.)).text_color(muted).child(label);
				h_flex().items_start().gap_2().child(label).child(div().flex_1().min_w_0().child(shown(folder)))
			};
			let (moving, yes) = (moving.clone(), yes.clone());
			let (pressed, press) = (moving.clone(), yes.clone());
			alert
				.bg(Gooey::sheet(cx))
				.centered()
				.width(px(520.))
				.title("Move This Repository?")
				.description(
					"It keeps its place in the list, its name and its settings. When it goes to another disk, Gooey copies it \
					 first, compares the copy with the original, and only then removes it from the old folder.",
				)
				.child(v_flex().mt_3().gap_1().child(row("From:", &moving.from)).child(row("To:", &moving.to)))
				.footer(DialogFooter::new().child(Gooey::cancel()).child(Button::new("ok").label("Move").primary().on_click(
					move |_, window, cx| {
						window.close_dialog(cx);
						press(pressed.clone(), cx);
					},
				)))
				.on_ok(move |_, _, cx| {
					yes(moving.clone(), cx);
					true
				})
		});
	}

	/// moves a repository away from the window, where nothing stops it halfway but the end of the app, after which
	/// the next start picks it up
	pub fn carry_out(&mut self, moving: Move, cx: &mut Context<Self>) {
		if self.moving.is_some() {
			return;
		}
		self.moving = Some(moving.clone());
		cx.notify();
		let name = Path::file_name(moving.from.as_ref()).unwrap_or_default();
		let name = name.to_string_lossy().into_owned();
		let job = self.job(IconName::FolderInput, ["Moving", "Move failed:"], &name, Stops::Never, cx);
		let (file, carried) = (self.settings_file.clone(), moving.clone());
		let carry_out = async move |work: Work| {
			// an open repository knows its folder as the disk spells it, which nobody can ask for afterwards
			let from = fs::canonicalize(&carried.from).await;
			let moved = carried.carry_out(work.runner(), &file).await;
			let to = fs::canonicalize(&carried.to).await;
			// a link that the list named stays where it was, so the way back leads to the folder behind it
			let link = fs::symlink_metadata(&carried.from).await;
			let is_link = link.is_ok_and(|link| link.is_symlink());
			let behind = from.as_ref().ok().filter(|_| is_link).cloned();
			let back = behind.and_then(|folder| Folder::try_from(folder).ok());
			let back = back.unwrap_or(carried.from);
			moved.map(|remains| (remains, back, from.ok().zip(to.ok())))
		};
		let done = format!("Moved {name}");
		let working = Activities::start(job, &self.runner, cx, carry_out, |_| done);
		let line = format!("{name}: Moving to \u{201c}{}\u{201d}", moving.to);
		let moved = cx.spawn(async move |this, cx| {
			let Some(moved) = working.await else {
				return;
			};
			// the window with the list can be closed by now, and the others follow all the same
			if let Ok((_, _, Some((from, to)))) = &moved {
				cx.update(|cx| MainWindow::follow_everywhere(from, to, cx));
			}
			this
				.update(cx, |this, cx| {
					this.moving = None;
					match moved {
						Ok((remains, back, real)) => {
							this.follow_notices(&moving.from, &moving.to);
							// what was inside can have been listed by another road, as past a link
							if let Some((from, to)) = real
								&& let (Ok(from), Ok(to)) = (Folder::try_from(from), Folder::try_from(to))
							{
								this.follow_notices(&from, &to);
							}
							if this.picked == Some(Picked::Repository(moving.from.clone())) {
								this.picked = Some(Picked::Repository(moving.to.clone()));
							}
							let text = format!("Moved the repository to \u{201c}{}\u{201d}", moving.to);
							let back = Offer::MoveBack(Move { from: moving.to, to: back });
							this.notices.push(Notice::done(text, Some(back)));
							this.notices.extend(remains.iter().map(Notice::failed));
						}
						Err(error) => this.notices.push(Notice::failed(error)),
					}
					cx.emit(Wanted::Save);
					this.refresh(cx);
				})
				.ok();
		});
		// a quit waits for it, because a copy to another disk that the end of the app cuts off was made for nothing
		Quitting::wait_for(line, moved, cx);
	}

	fn select_neighbor(&mut self, forward: bool, cx: &mut Context<Self>) {
		let rows = self.rows(cx);
		// github stands below the last row
		let picked = match &self.picked {
			Some(Picked::GitHub) => Some(rows.len()),
			picked => rows.iter().position(|row| Some(row.picked()) == *picked),
		};
		let next = History::neighbor(picked, rows.len() + 1, forward).unwrap_or_default();
		match rows.get(next) {
			Some(row) => {
				self.scroll.scroll_to_item(next, ScrollStrategy::Nearest);
				self.pick(row.picked(), cx);
			}
			None => self.pick(Picked::GitHub, cx),
		}
	}

	fn open_picked(&mut self, _: &OpenPicked, window: &mut Window, cx: &mut Context<Self>) {
		match self.picked.clone() {
			Some(Picked::Repository(folder)) => self.open_or_locate(&folder, window, cx),
			Some(Picked::Group(name)) => self.toggle(&name, cx),
			Some(Picked::GitHub) => self.hosted.update(cx, |hosted, cx| hosted.focus(window, cx)),
			None => {}
		}
	}

	/// takes what is picked off the list, which its notice offers to undo
	fn remove_picked(&mut self, _: &RemovePicked, _: &mut Window, cx: &mut Context<Self>) {
		match self.picked.clone() {
			Some(Picked::Repository(folder)) => self.remove(&folder, cx),
			Some(Picked::Group(name)) => self.delete_group(&name, cx),
			Some(Picked::GitHub) | None => {}
		}
	}

	fn is_open(settings: &Settings, group: &str) -> bool {
		!settings.is_toggled(Path::new(Self::GROUPS), group)
	}

	fn set_open_in(settings: &mut Settings, group: &str, open: bool) {
		if Self::is_open(settings, group) != open {
			settings.toggle(Path::new(Self::GROUPS), group);
		}
	}

	fn toggle(&mut self, group: &str, cx: &mut Context<Self>) {
		self.change(|settings| settings.toggle(Path::new(Self::GROUPS), group), cx);
	}

	/// opens or closes the group that is selected, or closes the one that the selected repository is in
	fn set_open(&mut self, open: bool, cx: &mut Context<Self>) {
		let group = match &self.picked {
			Some(Picked::Group(group)) => Some(group.clone()),
			Some(Picked::Repository(folder)) if !open => self.listed(folder).and_then(|listed| listed.group.clone()),
			_ => None,
		};
		let Some(group) = group else {
			return;
		};
		if Self::is_open(&self.settings, &group) != open {
			self.toggle(&group, cx);
		}
		self.pick(Picked::Group(group), cx);
	}

	/// what is known of the selected repository, and what can be done with it
	fn selected(&self, listed: &Listed, cx: &Context<Self>) -> Div {
		let theme = cx.theme();
		let is_missing = self.is_missing(&listed.folder);
		let fact = |label: &'static str, value: AnyElement| {
			let label = div().flex_none().w(px(110.)).text_right().text_color(theme.muted_foreground).child(label);
			h_flex().items_start().gap_2().child(label).child(div().flex_1().min_w_0().child(value))
		};
		let words = |text: String| div().child(SharedString::from(text)).into_any_element();
		let details = self.details.as_ref();
		let details = details.filter(|(folder, _)| *folder == listed.folder);
		let facts = match details.map(|(_, details)| details) {
			_ if is_missing => vec![fact(
				"",
				words(String::from("Can't find this folder. It may have been moved or deleted, or its disk isn't connected.")),
			)],
			Some(Loaded::Ready(details)) => {
				let branch = h_flex()
					.gap_2()
					.child(div().min_w_0().child(SharedString::from(details.head.clone())))
					.children(Mark::pill(&details.waiting, theme.background));
				let checked_out = match details.tool {
					Tool::Git => "Branch:",
					Tool::Jj => "Change:",
				};
				let uses = (details.tool == Tool::Jj || Switching::has_jj(&self.runner))
					.then(|| fact("Uses:", words(String::from(Switching::name(details.tool)))));
				let mut facts = Vec::from_iter(uses);
				facts.extend([
					fact(checked_out, branch.into_any_element()),
					fact("Changed Files:", words(details.changed_files.to_string())),
				]);
				let address = details.address.clone();
				facts.extend(address.map(|address| fact("Remote:", words(address))));
				facts
			}
			Some(Loaded::Failed(Failure::NamesPrograms(_))) => vec![fact(
				"",
				words(String::from(
					"This repository's Git settings name programs for Git to run. Gooey asks about them when you open it.",
				)),
			)],
			Some(Loaded::Failed(error)) => {
				vec![fact("", div().text_color(theme.danger).child(error.to_string()).into_any_element())]
			}
			Some(Loaded::Loading) | None => {
				vec![fact("", words(String::from("Loading\u{2026}")))]
			}
		};
		let main = match is_missing {
			true => RepositoryMenu::Locate,
			false => RepositoryMenu::Open,
		};
		let opened = listed.folder.clone();
		let (in_menu, view) = (opened.clone(), cx.entity().downgrade());
		let buttons = h_flex()
			.pl(px(118.))
			.gap_2()
			.child(
				Button::new("open-selected")
					.label(main.to_string())
					.primary()
					.on_click(cx.listener(move |this, _, window, cx| this.follow(main, &opened, window, cx))),
			)
			.child(
				Button::new("more")
					.label("More")
					.dropdown_caret(true)
					.dropdown_menu(move |menu, window, cx| RepositoryMenu::filled(menu, &in_menu, &view, window, cx)),
			);
		v_flex()
			.w(px(560.))
			.max_w_full()
			.gap_3()
			.child(
				div().pl(px(118.)).text_xl().font_weight(FontWeight::SEMIBOLD).child(SharedString::from(listed.name.clone())),
			)
			.child(fact("Folder:", words(listed.folder.to_string())))
			.children(facts)
			.child(buttons)
	}

	/// the ways to a first repository, or to another one
	fn invitation(&self, cx: &Context<Self>) -> Div {
		let theme = cx.theme();
		let line = rgb(Gooey::SELECTED);
		let buttons = h_flex()
			.gap_2()
			.child(
				Button::new("add")
					.label("Add Existing\u{2026}")
					.on_click(cx.listener(|this, _, window, cx| this.ask_to_add(window, cx))),
			)
			.child(
				Button::new("clone")
					.label("Clone\u{2026}")
					.on_click(cx.listener(|this, _, window, cx| this.ask_to_clone("", window, cx))),
			)
			.child(
				Button::new("create")
					.label("Create\u{2026}")
					.on_click(cx.listener(|this, _, window, cx| this.ask_to_create(window, cx))),
			);
		let area = v_flex()
			.w(px(320.))
			.max_w_full()
			.h(px(140.))
			.items_center()
			.justify_center()
			.gap_2()
			.rounded_lg()
			.border_2()
			.border_dashed()
			.border_color(theme.border)
			.text_color(theme.muted_foreground)
			.drag_over::<ExternalPaths>(move |style, _, _, _| style.border_color(line))
			.child(Icon::new(IconName::FolderOpen))
			.child("Drop a folder here to add it");
		v_flex().items_center().gap_4().child(area).child(buttons)
	}
}

impl Render for RepositoriesView {
	fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
		let selected = match &self.picked {
			Some(Picked::Repository(folder)) => self.listed(folder),
			_ => None,
		};
		let centered =
			|content: Div| v_flex().size_full().items_center().justify_center().p_4().child(content).into_any_element();
		let content = match (&self.picked, selected) {
			(Some(Picked::GitHub), _) => self.hosted.clone().into_any_element(),
			(_, Some(listed)) => centered(self.selected(listed, cx)),
			(_, None) => centered(self.invitation(cx)),
		};
		div()
			.id("repositories-view")
			.size_full()
			.on_drop(cx.listener(|this, dropped: &ExternalPaths, _, cx| {
				for folder in dropped.paths() {
					this.add(folder.clone(), cx);
				}
			}))
			.child(
				h_resizable("repositories")
					.with_state(&self.split)
					.child(resizable_panel().size(px(280.)).size_range(px(200.)..px(480.)).child(self.sidebar(cx)))
					.child(resizable_panel().child(content)),
			)
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{Notice, Offer, Picked, RepositoriesView, RepositoryMenu, Row, Wanted},
		crate::{
			command::Runner,
			repository::{Folder, Move, Repositories},
			sandbox::Sandbox,
			settings::{Settings, SettingsFile},
			ui::{Gooey, session::Loaded},
			vcs::Tool,
		},
		gpui::{AppContext, Entity, Modifiers, MouseButton, Pixels, Point, TestAppContext, VisualTestContext, point, px},
		gpui_component::{Root, WindowExt},
		std::{
			cell::RefCell,
			fs,
			os::unix::fs::symlink,
			path::{Path, PathBuf},
			rc::Rc,
			sync::Arc,
			thread,
			time::{Duration, Instant},
		},
	};

	/// the list in a window of its own, with everything it asked the window for
	pub struct Shown<'app> {
		pub view: Entity<RepositoriesView>,
		pub file: SettingsFile,
		pub wanted: Rc<RefCell<Vec<Wanted>>>,
		pub cx: &'app mut VisualTestContext,
	}

	impl<'app> Shown<'app> {
		pub fn new(sandbox: &Sandbox, runner: &Arc<Runner>, listed: &[&Path], cx: &'app mut TestAppContext) -> Self {
			// the disk is asked on threads that the test does not run itself
			cx.executor().allow_parking();
			cx.update(|cx| {
				gpui_component::init(cx);
				cx.bind_keys(Gooey::keys());
			});
			let file = SettingsFile::open(sandbox.root().join("settings.json")).expect("settings");
			file.edit(|settings| {
				for folder in listed {
					settings.repositories.add(Folder::of(folder));
				}
			});
			let (runner, settings) = (Arc::clone(runner), file.clone());
			let mut view = None;
			let (_, cx) = cx.add_window_view(|window, cx| {
				let shown = cx.new(|cx| RepositoriesView::new(runner, settings, window, cx));
				view = Some(shown.clone());
				Root::new(shown, window, cx)
			});
			let view = view.expect("made with the window");
			let wanted = Rc::new(RefCell::new(Vec::new()));
			let heard = Rc::clone(&wanted);
			cx.update(|_, cx| {
				cx.subscribe(&view, move |_, wanted: &Wanted, _| heard.borrow_mut().push(wanted.clone())).detach()
			});
			let mut shown = Self { view, file, wanted, cx };
			shown.until(|view| !view.is_recovering && view.looking.is_empty());
			shown
		}

		pub fn until(&mut self, done: impl Fn(&RepositoriesView) -> bool) {
			let began = Instant::now();
			loop {
				self.cx.run_until_parked();
				if self.view.read_with(self.cx, |view, _| done(view)) {
					return;
				}
				assert!(began.elapsed() < Duration::from_secs(60), "never done");
				thread::sleep(Duration::from_millis(5));
			}
		}

		pub fn notices(&self) -> Vec<Notice> {
			self.view.read_with(self.cx, |view, _| view.notices.clone())
		}

		pub fn take_offer(&mut self) {
			self.view.update(self.cx, |view, cx| view.take(0, cx));
		}

		pub fn list(&self) -> Repositories {
			self.file.newest().repositories
		}
	}

	#[gpui::test]
	fn carry_out_test_moves_with_what_is_kept_and_undo_moves_back(cx: &mut TestAppContext) {
		let sandbox = Sandbox::new();
		let old = sandbox.committed("project", &[("file", b"1\n")]);
		let elsewhere = sandbox.root().join("elsewhere");
		fs::create_dir(&elsewhere).expect("a new folder");
		let new = elsewhere.join("project");
		let mut shown = Shown::new(&sandbox, sandbox.runner(), &[&old], cx);
		shown.view.update(shown.cx, |view, cx| {
			view.pick(Picked::Repository(Folder::of(&old)), cx);
			view.change(
				|settings| {
					let mine = settings.repositories.set_group(&Folder::of(&old), Some("Mine"));
					mine.expect("listed");
					settings.toggle(&old, "Branches");
				},
				cx,
			);
			let moving = Move { from: Folder::of(&old), to: Folder::of(&new) };
			view.carry_out(moving, cx)
		});
		shown.until(|view| view.moving.is_none());
		assert!(new.join("file").exists() && !old.exists());
		let list = shown.list();
		assert_eq!(list.listed()[0].folder, Folder::of(&new));
		assert_eq!(list.listed()[0].group.as_deref(), Some("Mine"));
		// what is clicked after the move is kept on top of it, and the old folder does not come back
		shown.view.update(shown.cx, |view, cx| view.toggle("Mine", cx));
		assert_eq!(shown.list().listed()[0].folder, Folder::of(&new));
		assert!(shown.file.newest().is_toggled(&new, "Branches"));
		shown.take_offer();
		shown.until(|view| view.moving.is_none());
		assert!(old.join("file").exists() && !new.exists());
		assert_eq!(shown.list().listed()[0].folder, Folder::of(&old));
		shown.view.read_with(shown.cx, |view, _| assert_eq!(view.picked, Some(Picked::Repository(Folder::of(&old)))));
	}

	#[gpui::test]
	fn new_test_default_folder_of_the_preferences_is_the_one_that_a_sheet_starts_with(cx: &mut TestAppContext) {
		let sandbox = Sandbox::new();
		let shown = Shown::new(&sandbox, sandbox.runner(), &[], cx);
		let folder = Folder::of(sandbox.root());
		let chosen = Some(folder.clone());
		let change = |settings: &mut Settings| settings.repositories.default_folder = chosen;
		shown.cx.update(|_, cx| shown.file.edit_everywhere(change, cx).detach());
		shown.cx.run_until_parked();
		shown.view.read_with(shown.cx, |view, _| {
			let default_folder = &view.settings.repositories.default_folder;
			assert_eq!(default_folder.as_ref(), Some(&folder));
		});
	}

	#[gpui::test]
	fn locate_at_test_what_is_kept_follows_also_when_the_list_names_a_link(cx: &mut TestAppContext) {
		let sandbox = Sandbox::new();
		let link = sandbox.root().join("link");
		symlink(sandbox.root(), &link).expect("a link");
		let [old, new] = ["project", "moved"].map(|name| sandbox.root().join(name));
		sandbox.repository("project");
		let mut shown = Shown::new(&sandbox, sandbox.runner(), &[], cx);
		for listed in [old.clone(), link.join("project")] {
			let folder = Folder::of(&listed);
			shown.file.edit(|settings| {
				settings.repositories = Repositories::default();
				settings.repositories.add(folder.clone());
				settings.folders.clear();
				// what is kept for a repository stands under the folder that git names
				settings.toggle(&old, "Branches");
			});
			fs::rename(&old, &new).expect("moved");
			shown.view.update(shown.cx, |view, cx| view.locate_at(folder, new.clone(), cx));
			let arrived = Some(Picked::Repository(Folder::of(&new)));
			shown.until(|view| view.picked == arrived);
			assert_eq!(shown.list().listed()[0].folder, Folder::of(&new));
			assert!(shown.file.newest().is_toggled(&new, "Branches"));
			fs::rename(&new, &old).expect("moved back");
			shown.view.update(shown.cx, |view, _| view.picked = None);
		}
	}

	#[gpui::test]
	fn remove_test_folder_stays_and_undo_gives_back_name_group_and_place(cx: &mut TestAppContext) {
		let sandbox = Sandbox::new();
		let [one, two] = ["one", "two"].map(|name| sandbox.repository(name));
		let mut shown = Shown::new(&sandbox, sandbox.runner(), &[&one, &two], cx);
		let start = shown.view.update(shown.cx, |view, cx| {
			let folder = Folder::of(&one);
			view.change(
				|settings| {
					let list = &mut settings.repositories;
					list.rename(&folder, "Mine").expect("listed");
					list.set_group(&folder, Some("Work")).expect("listed");
				},
				cx,
			);
			let start = view.settings.repositories.clone();
			view.remove(&folder, cx);
			start
		});
		assert!(one.join(".git").exists());
		assert_eq!(shown.list().listed().len(), 1);
		assert!(matches!(shown.notices()[0].offer, Some(Offer::PutBack(..))));
		shown.take_offer();
		assert_eq!(shown.list(), start);
	}

	#[gpui::test]
	fn open_quickly_test_repository_that_another_window_listed_is_offered(cx: &mut TestAppContext) {
		let sandbox = Sandbox::new();
		let shown = Shown::new(&sandbox, sandbox.runner(), &[], cx);
		shown.file.edit(|settings| {
			settings.repositories.add(Folder::of("/code/late"));
		});
		let view = shown.view.clone();
		shown.cx.update(|window, cx| view.update(cx, |view, cx| view.open_quickly(window, cx)));
		shown.cx.run_until_parked();
		assert!(shown.cx.debug_bounds("quickly late").is_some());
	}

	#[gpui::test]
	fn new_test_return_in_the_search_field_opens_only_what_was_looked_for_and_locates_what_is_gone(
		cx: &mut TestAppContext,
	) {
		let sandbox = Sandbox::new();
		let (there, gone) = (sandbox.repository("there"), sandbox.root().join("gone"));
		let shown = Shown::new(&sandbox, sandbox.runner(), &[&there, &gone], cx);
		let view = shown.view.clone();
		let opened = || {
			let wanted = shown.wanted.borrow();
			let opened = wanted.iter().filter_map(|wanted| match wanted {
				Wanted::Open(folder) => Some(folder.clone()),
				_ => None,
			});
			opened.collect::<Vec<_>>()
		};
		for (typed, opens, locates) in
			[("", vec![], false), ("  ", vec![], false), ("gone", vec![], true), ("there", vec![there.clone()], true)]
		{
			shown.cx.update(|window, cx| {
				let words = view.read(cx).words.clone();
				words.update(cx, |words, cx| {
					words.focus(window, cx);
					words.set_value(typed, window, cx);
				});
			});
			shown.cx.run_until_parked();
			shown.cx.simulate_keystrokes("enter");
			shown.cx.run_until_parked();
			assert_eq!(opened(), opens, "{typed:?}");
			assert_eq!(shown.cx.did_prompt_for_paths(), locates, "{typed:?}");
			if typed.trim().is_empty() {
				assert_eq!(view.read_with(shown.cx, |view, _| view.picked.clone()), None);
			}
		}
	}

	#[gpui::test]
	fn look_test_folder_that_goes_while_an_answer_is_on_its_way_is_asked_about_again(cx: &mut TestAppContext) {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("going", &[("file", b"1\n")]);
		let mut shown = Shown::new(&sandbox, sandbox.runner(), &[&folder], cx);
		shown.until(|view| view.looking.is_empty());
		for _ in 0..20 {
			let away = sandbox.root().join("away");
			for (from, to, is_gone) in [(&folder, &away, true), (&away, &folder, false)] {
				shown.view.update(shown.cx, |view, cx| view.look(cx));
				fs::rename(from, to).expect("moved");
				shown.view.update(shown.cx, |view, cx| view.look(cx));
				shown.until(|view| view.looking.is_empty());
				assert_eq!(shown.view.read_with(shown.cx, |view, _| view.is_missing(&Folder::of(&folder))), is_gone);
			}
		}
	}

	#[gpui::test]
	fn look_test_missing_folder_is_marked_until_it_is_back(cx: &mut TestAppContext) {
		let sandbox = Sandbox::new();
		let folder = sandbox.root().join("away");
		let mut shown = Shown::new(&sandbox, sandbox.runner(), &[&folder], cx);
		let is_missing = |view: &RepositoriesView| view.is_missing(&Folder::of(&folder));
		assert!(shown.view.read_with(shown.cx, |view, _| is_missing(view)));
		sandbox.repository("away");
		shown.view.update(shown.cx, |view, cx| view.refresh(cx));
		shown.until(|view| !is_missing(view));
	}

	#[gpui::test]
	fn read_details_test_shows_branch_counts_changes_and_remote(cx: &mut TestAppContext) {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("project");
		sandbox.commit(&folder, "file", "2\n");
		fs::write(folder.join("new"), "1\n").expect("written");
		let mut shown = Shown::new(&sandbox, sandbox.runner(), &[&folder], cx);
		shown.view.update(shown.cx, |view, cx| view.pick(Picked::Repository(Folder::of(&folder)), cx));
		let read = |view: &RepositoriesView| {
			let details = view.details.as_ref();
			details.and_then(|(_, details)| details.ready().cloned())
		};
		shown.until(|view| read(view).is_some());
		let details = shown.view.read_with(shown.cx, |view, _| read(view));
		let details = details.expect("read");
		assert_eq!((&details.head[..], details.changed_files), ("main", 1));
		assert_eq!(details.waiting.len(), 1);
		let remote = sandbox.root().join("project.git");
		assert_eq!(details.address.as_deref(), remote.to_str());
	}

	#[gpui::test]
	fn add_test_folder_inside_lists_the_top_and_no_repository_is_refused(cx: &mut TestAppContext) {
		let sandbox = Sandbox::new();
		let top = sandbox.repository("project");
		let inside = top.join("inside");
		let plain = sandbox.root().join("plain");
		for folder in [&inside, &plain] {
			fs::create_dir(folder).expect("a new folder");
		}
		let mut shown = Shown::new(&sandbox, sandbox.runner(), &[], cx);
		shown.view.update(shown.cx, |view, cx| view.add(inside, cx));
		shown.until(|view| !view.settings.repositories.listed().is_empty());
		assert_eq!(shown.list().listed()[0].folder, Folder::of(&top));
		shown.view.update(shown.cx, |view, cx| view.add(plain, cx));
		shown.until(|view| !view.notices.is_empty());
		assert!(shown.notices()[0].failed);
		assert_eq!(shown.list().listed().len(), 1);
	}

	#[gpui::test]
	fn open_in_terminal_test_folder_that_looks_like_an_option_is_only_a_folder(cx: &mut TestAppContext) {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("-n; x");
		let script = "#!/bin/sh\necho \"$@\" > asked\n";
		let program = sandbox.root().join("open");
		fs::write(&program, script).expect("written");
		Sandbox::make_executable(&program);
		let mut shown = Shown::new(&sandbox, sandbox.runner(), &[&folder], cx);
		shown.view.update(shown.cx, |view, cx| view.open_in_terminal(&folder, cx));
		let asked = folder.join("asked");
		shown.until(|_| fs::read(&asked).is_ok_and(|asked| !asked.is_empty()));
		assert_eq!(fs::read_to_string(&asked).expect("readable"), "-a Terminal .\n");
		assert_eq!(shown.notices(), []);
	}

	#[gpui::test]
	fn rename_test_closed_group_stays_closed_and_joins_no_other(cx: &mut TestAppContext) {
		let sandbox = Sandbox::new();
		let [one, two] = ["one", "two"].map(|name| sandbox.repository(name));
		let mut shown = Shown::new(&sandbox, sandbox.runner(), &[&one, &two], cx);
		let rename = |shown: &mut Shown, name: &'static str| {
			let view = shown.view.clone();
			shown.cx.update(|window, cx| {
				view.update(cx, |view, cx| {
					view.rename(Picked::Group(String::from("One")), window, cx);
					let field = view.renaming.as_ref().expect("a field").name.clone();
					field.update(cx, |field, cx| field.set_value(name, window, cx));
					view.finish_renaming(cx);
				})
			});
		};
		shown.view.update(shown.cx, |view, cx| {
			view.change(
				|settings| {
					let list = &mut settings.repositories;
					for (folder, group) in [(&one, "One"), (&two, "Two")] {
						list.set_group(&Folder::of(folder), Some(group)).expect("listed");
					}
				},
				cx,
			);
			view.toggle("One", cx);
		});
		rename(&mut shown, "Two");
		assert_eq!(shown.notices().len(), 1);
		rename(&mut shown, "  ");
		assert_eq!(shown.list().listed()[0].group.as_deref(), Some("One"));
		rename(&mut shown, "Three");
		let group = |name: &str, is_open| Row::Group { name: String::from(name), is_open };
		shown.view.read_with(shown.cx, |view, cx| {
			let rows = view.rows(cx);
			assert_eq!(rows[..2], [group("Three", false), group("Two", true)]);
		});
	}

	#[gpui::test]
	fn new_test_unread_details_of_no_repository_say_so(cx: &mut TestAppContext) {
		let sandbox = Sandbox::new();
		let folder = sandbox.root().join("plain");
		fs::create_dir(&folder).expect("a new folder");
		let mut shown = Shown::new(&sandbox, sandbox.runner(), &[&folder], cx);
		shown.view.update(shown.cx, |view, cx| view.pick(Picked::Repository(Folder::of(&folder)), cx));
		shown.until(|view| matches!(view.details, Some((_, Loaded::Failed(_)))));
	}

	#[gpui::test]
	fn locate_at_test_folder_that_is_back_where_it_was_is_found_there(cx: &mut TestAppContext) {
		let sandbox = Sandbox::new();
		let folder = sandbox.root().join("away");
		let mut shown = Shown::new(&sandbox, sandbox.runner(), &[&folder], cx);
		// its disk is connected again while the list still shows it in gray
		sandbox.repository("away");
		shown.view.update(shown.cx, |view, cx| view.locate_at(Folder::of(&folder), folder.clone(), cx));
		let away = Folder::of(&folder);
		shown.until(|view| !view.notices.is_empty() || !view.is_missing(&away));
		let notices = shown.notices();
		assert_eq!(notices, [], "it is the only repository in the list");
	}

	#[gpui::test]
	fn take_test_undo_of_a_removal_gives_name_and_group_back_also_after_it_was_opened_again(cx: &mut TestAppContext) {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("project");
		let mut shown = Shown::new(&sandbox, sandbox.runner(), &[&folder], cx);
		shown.view.update(shown.cx, |view, cx| {
			let listed = Folder::of(&folder);
			view.change(
				|settings| {
					let list = &mut settings.repositories;
					list.rename(&listed, "Mine").expect("listed");
					list.set_group(&listed, Some("Work")).expect("listed");
				},
				cx,
			);
			view.remove(&listed, cx);
			view.opened(&folder, &folder, cx);
		});
		shown.until(|view| !view.settings.repositories.listed().is_empty());
		shown.take_offer();
		let list = shown.list();
		let back = &list.listed()[0];
		assert_eq!((&back.name[..], back.group.as_deref()), ("Mine", Some("Work")));
	}

	#[gpui::test]
	fn add_test_repository_that_is_listed_through_a_link_is_not_listed_twice(cx: &mut TestAppContext) {
		let sandbox = Sandbox::new();
		let link = sandbox.root().join("link");
		symlink(sandbox.root(), &link).expect("a link");
		let folder = sandbox.repository("project");
		let listed = link.join("project");
		let mut shown = Shown::new(&sandbox, sandbox.runner(), &[&listed], cx);
		let before = shown.list();
		shown.view.update(shown.cx, |view, cx| view.add(folder, cx));
		shown.until(|view| view.picked.is_some());
		assert_eq!(shown.list(), before);
		let picked = Some(Picked::Repository(Folder::of(&listed)));
		shown.view.read_with(shown.cx, |view, _| assert_eq!(view.picked, picked));
	}

	#[gpui::test]
	fn new_group_test_empty_one_is_named_filled_by_a_drag_and_still_there_when_it_is_emptied(cx: &mut TestAppContext) {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("project");
		let mut shown = Shown::new(&sandbox, sandbox.runner(), &[&folder], cx);
		let at = |shown: &mut Shown, row: &'static str| {
			shown.cx.run_until_parked();
			let row = shown.cx.debug_bounds(row);
			row.unwrap_or_else(|| panic!("no row")).center()
		};
		let groups = |shown: &Shown| {
			let list = shown.list();
			let group = list.listed()[0].group.clone();
			(list.groups().to_vec(), group)
		};
		// the menu of the empty room below the rows
		let below = at(&mut shown, "row project") + point(px(0.), px(200.));
		let (right, none) = (MouseButton::Right, Modifiers::none());
		shown.cx.simulate_mouse_down(below, right, none);
		shown.cx.simulate_mouse_up(below, right, none);
		shown.cx.run_until_parked();
		shown.cx.simulate_keystrokes("down enter");
		shown.cx.run_until_parked();
		assert_eq!(groups(&shown), (vec![String::from("New Folder")], None));
		shown.cx.simulate_input("Work");
		shown.cx.simulate_keystrokes("enter");
		let work = || vec![String::from("Work")];
		assert_eq!(groups(&shown), (work(), None));
		let drag = |shown: &mut Shown, to: Point<Pixels>| {
			let (from, left) = (at(shown, "row project"), MouseButton::Left);
			shown.cx.simulate_mouse_down(from, left, none);
			for place in [from + point(px(0.), px(8.)), to] {
				shown.cx.simulate_mouse_move(place, left, none);
			}
			shown.cx.simulate_mouse_up(to, left, none);
		};
		let row = at(&mut shown, "row Work");
		drag(&mut shown, row);
		assert_eq!(groups(&shown), (work(), Some(String::from("Work"))));
		drag(&mut shown, below);
		assert_eq!(groups(&shown), (work(), None));
		at(&mut shown, "row Work");
		// the button above the list and the keys make another one, and escape leaves the name that it starts with
		let button = shown.cx.debug_bounds("new folder").expect("a button");
		shown.cx.simulate_click(button.center(), none);
		shown.cx.simulate_keystrokes("escape cmd-shift-n enter");
		let (names, _) = groups(&shown);
		assert_eq!(names, ["Work", "New Folder", "New Folder 2"]);
	}

	#[gpui::test]
	fn named_test_button_without_words_says_what_it_does_under_the_pointer(cx: &mut TestAppContext) {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("project");
		let shown = Shown::new(&sandbox, sandbox.runner(), &[&folder], cx);
		let button = shown.cx.debug_bounds("new folder").expect("a button").center();
		assert_eq!(shown.cx.debug_bounds("hint New Folder"), None);
		shown.cx.simulate_mouse_move(button, None, Modifiers::none());
		shown.cx.executor().advance_clock(Duration::from_secs(1));
		shown.cx.run_until_parked();
		assert!(shown.cx.debug_bounds("hint New Folder").is_some());
	}

	#[gpui::test]
	fn row_test_folder_is_lit_only_while_it_would_take_the_repository_that_is_held_over_it(cx: &mut TestAppContext) {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("project");
		let mut shown = Shown::new(&sandbox, sandbox.runner(), &[&folder], cx);
		shown.view.update(shown.cx, |view, cx| {
			for name in ["Play", "Work"] {
				let added = view.change(|settings| settings.repositories.add_group(name), cx);
				added.expect("a new name");
			}
		});
		shown.cx.run_until_parked();
		let [play, work, project] = ["row Play", "row Work", "row project"].map(|row| {
			let row = shown.cx.debug_bounds(row);
			row.expect("a row").center()
		});
		let lit = |shown: &mut Shown| {
			shown.cx.run_until_parked();
			shown.view.read_with(shown.cx, |view, _| view.takes.clone())
		};
		let (left, none) = (MouseButton::Left, Modifiers::none());
		let work_is_lit = Some(Picked::Group(String::from("Work")));
		// a folder goes above another one and never into it
		shown.cx.simulate_mouse_down(play, left, none);
		shown.cx.simulate_mouse_move(play + point(px(0.), px(8.)), left, none);
		shown.cx.simulate_mouse_move(work, left, none);
		assert_eq!(lit(&mut shown), None);
		shown.cx.simulate_mouse_up(play, left, none);
		shown.cx.simulate_mouse_down(project, left, none);
		shown.cx.simulate_mouse_move(project + point(px(0.), px(8.)), left, none);
		shown.cx.simulate_mouse_move(work, left, none);
		assert_eq!(lit(&mut shown), work_is_lit);
		shown.cx.simulate_mouse_move(project, left, none);
		assert_eq!(lit(&mut shown), None);
		shown.cx.simulate_mouse_move(work, left, none);
		shown.cx.simulate_mouse_up(work, left, none);
		assert_eq!(lit(&mut shown), None);
		assert_eq!(shown.list().listed()[0].group.as_deref(), Some("Work"));
	}

	#[gpui::test]
	fn new_group_test_name_that_is_typed_is_kept_when_the_keys_make_the_next_one(cx: &mut TestAppContext) {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("project");
		let shown = Shown::new(&sandbox, sandbox.runner(), &[&folder], cx);
		shown.cx.run_until_parked();
		let row = shown.cx.debug_bounds("row project").expect("a row");
		shown.cx.simulate_click(row.center(), Modifiers::none());
		for name in ["Work", "Play"] {
			shown.cx.simulate_keystrokes("cmd-shift-n");
			shown.cx.simulate_input(name);
		}
		shown.cx.simulate_keystrokes("enter");
		assert_eq!(shown.list().groups(), ["Work", "Play"]);
		assert_eq!(shown.notices(), []);
	}

	#[gpui::test]
	fn new_group_test_arrows_in_the_field_leave_the_selection_and_the_name_alone(cx: &mut TestAppContext) {
		let sandbox = Sandbox::new();
		let folders = ["one", "two"].map(|name| sandbox.repository(name));
		let shown = Shown::new(&sandbox, sandbox.runner(), &[&folders[0], &folders[1]], cx);
		shown.cx.run_until_parked();
		let row = shown.cx.debug_bounds("row one").expect("a row");
		shown.cx.simulate_click(row.center(), Modifiers::none());
		shown.cx.simulate_keystrokes("cmd-shift-n");
		let picked = |shown: &Shown| shown.view.read_with(shown.cx, |view, _| view.picked.clone());
		let before = picked(&shown);
		for keys in ["down", "up", "up"] {
			shown.cx.simulate_keystrokes(keys);
			assert_eq!(picked(&shown), before, "{keys}");
		}
		shown.cx.simulate_input("Work");
		shown.cx.simulate_keystrokes("down enter");
		assert_eq!(shown.list().groups(), ["Work"]);
		// the list has them again
		shown.cx.simulate_keystrokes("down");
		assert_ne!(picked(&shown), before);
	}

	#[gpui::test]
	fn new_group_test_repository_stays_in_sight_where_a_closed_one_had_the_name(cx: &mut TestAppContext) {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("project");
		let shown = Shown::new(&sandbox, sandbox.runner(), &[&folder], cx);
		let view = shown.view.clone();
		shown.cx.update(|window, cx| {
			view.update(cx, |view, cx| {
				view.new_group(None, window, cx);
				view.finish_renaming(cx);
				view.toggle("New Folder", cx);
				view.delete_group("New Folder", cx);
				view.new_group(Some(&Folder::of(&folder)), window, cx);
			})
		});
		shown.cx.run_until_parked();
		shown.cx.simulate_input("Work");
		shown.cx.simulate_keystrokes("enter");
		shown.cx.run_until_parked();
		assert_eq!(shown.list().listed()[0].group.as_deref(), Some("Work"));
		assert!(shown.cx.debug_bounds("row project").is_some());
	}

	#[gpui::test]
	fn new_group_test_menus_know_the_name_that_is_still_typed(cx: &mut TestAppContext) {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("project");
		let mut shown = Shown::new(&sandbox, sandbox.runner(), &[&folder], cx);
		let (right, none) = (MouseButton::Right, Modifiers::none());
		// only the field of an active window hears that it lost the keyboard
		shown.cx.update(|window, _| window.activate_window());
		let name = |shown: &mut Shown, name: &str| {
			let view = shown.view.clone();
			shown.cx.update(|window, cx| view.update(cx, |view, cx| view.new_group(None, window, cx)));
			shown.cx.run_until_parked();
			shown.cx.simulate_input(name);
		};
		let open_menu = |shown: &mut Shown, place: Point<Pixels>| {
			shown.cx.simulate_mouse_down(place, right, none);
			shown.cx.simulate_mouse_up(place, right, none);
			shown.cx.run_until_parked();
		};
		name(&mut shown, "Work");
		let row = shown.cx.debug_bounds("row project").expect("a row");
		open_menu(&mut shown, row.center());
		// move to folder, and the first folder in it
		shown.cx.simulate_keystrokes("down down down down down down right enter");
		shown.cx.run_until_parked();
		assert_eq!(shown.list().groups(), ["Work"]);
		assert_eq!(shown.list().listed()[0].group.as_deref(), Some("Work"));
		assert_eq!(shown.notices(), []);
		// beside the field, where delete folder would look for the name before
		name(&mut shown, "Play");
		let row = shown.cx.debug_bounds("row New Folder").expect("a row");
		open_menu(&mut shown, row.origin + point(px(14.), px(14.)));
		assert_eq!(shown.list().groups(), ["Work", "Play"]);
		shown.cx.simulate_keystrokes("up enter");
		shown.cx.run_until_parked();
		assert_eq!(shown.notices(), []);
		assert_eq!(shown.list().groups(), ["Work", "Play", "New Folder"]);
	}

	#[gpui::test]
	fn new_group_test_keys_work_again_once_a_menu_over_a_typed_name_is_closed(cx: &mut TestAppContext) {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("project");
		let shown = Shown::new(&sandbox, sandbox.runner(), &[&folder], cx);
		let (right, none) = (MouseButton::Right, Modifiers::none());
		// only the field of an active window hears that it lost the keyboard
		shown.cx.update(|window, _| window.activate_window());
		shown.cx.run_until_parked();
		let row = shown.cx.debug_bounds("row project").expect("a row");
		shown.cx.simulate_click(row.center(), none);
		let mut names = Vec::new();
		// at the repository, in the empty room below the rows, and beside the field itself
		for (name, row, aside) in [
			("One", "row project", point(px(14.), px(14.))),
			("Two", "row project", point(px(14.), px(200.))),
			("Three", "row New Folder", point(px(14.), px(14.))),
		] {
			shown.cx.simulate_keystrokes("cmd-shift-n");
			shown.cx.run_until_parked();
			shown.cx.simulate_input(name);
			let row = shown.cx.debug_bounds(row).expect("a row");
			let place = row.origin + aside;
			shown.cx.simulate_mouse_down(place, right, none);
			shown.cx.simulate_mouse_up(place, right, none);
			shown.cx.run_until_parked();
			shown.cx.simulate_keystrokes("escape");
			shown.cx.run_until_parked();
			names.push(name);
			assert_eq!(shown.list().groups(), names);
			let picked = |shown: &Shown| shown.view.read_with(shown.cx, |view, _| view.picked.clone());
			assert_eq!(picked(&shown), Some(Picked::Group(String::from(name))));
			shown.cx.simulate_keystrokes("down");
			let below = Some(Picked::Repository(Folder::of(&folder)));
			assert_eq!(picked(&shown), below, "{name}");
		}
	}

	#[gpui::test]
	fn delete_group_test_repositories_stay_and_undo_brings_it_back_closed(cx: &mut TestAppContext) {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("project");
		let on_disk = sandbox.snapshot(&folder);
		let mut shown = Shown::new(&sandbox, sandbox.runner(), &[&folder], cx);
		shown.view.update(shown.cx, |view, cx| {
			view.put_into(&Folder::of(&folder), Some("Work"), cx);
			view.toggle("Work", cx);
			view.pick(Picked::Group(String::from("Work")), cx);
		});
		let before = shown.list();
		assert_eq!(before.listed()[0].group.as_deref(), Some("Work"));
		shown.view.update(shown.cx, |view, cx| view.delete_group("Work", cx));
		assert_eq!(shown.list().groups(), [""; 0]);
		assert_eq!(shown.list().listed()[0].group, None);
		assert_eq!(sandbox.snapshot(&folder), on_disk);
		assert_eq!(
			shown.notices()[0].text,
			"Deleted the folder \u{201c}Work\u{201d} from the list. Its repositories are still listed, and nothing \
			 changed on disk"
		);
		shown.view.read_with(shown.cx, |view, _| assert_eq!(view.picked, None));
		shown.take_offer();
		assert_eq!(shown.list(), before);
		shown.cx.run_until_parked();
		assert!(shown.cx.debug_bounds("row Work").is_some());
		assert!(shown.cx.debug_bounds("row project").is_none());
		// a new one of the same name starts open, whatever the one before it was
		shown.view.update(shown.cx, |view, cx| {
			view.delete_group("Work", cx);
			view.change(
				|settings| {
					let list = &mut settings.repositories;
					list.add_group("Later").expect("a name");
				},
				cx,
			);
		});
		let view = shown.view.clone();
		shown.cx.update(|window, cx| {
			view.update(cx, |view, cx| {
				view.rename(Picked::Group(String::from("Later")), window, cx);
				let field = view.renaming.as_ref().expect("a field").name.clone();
				field.update(cx, |field, cx| field.set_value("Work", window, cx));
				view.finish_renaming(cx);
				view.put_into(&Folder::of(&folder), Some("Work"), cx);
			})
		});
		assert_eq!(shown.list().listed()[0].group.as_deref(), Some("Work"));
		shown.cx.run_until_parked();
		assert!(shown.cx.debug_bounds("row project").is_some());
	}

	#[gpui::test]
	fn new_group_test_field_for_its_name_is_in_sight(cx: &mut TestAppContext) {
		let sandbox = Sandbox::new();
		let folders = (0..200).map(|number| sandbox.root().join(format!("{number}")));
		let folders = folders.collect::<Vec<_>>();
		let listed = folders.iter().map(|folder| folder.as_path());
		let listed = listed.collect::<Vec<_>>();
		let shown = Shown::new(&sandbox, sandbox.runner(), &listed, cx);
		let (first, last) = (Folder::of(&folders[0]), Folder::of(&folders[199]));
		shown.view.update(shown.cx, |view, cx| {
			for folder in [&first, &last] {
				view.put_into(folder, Some("Work"), cx);
			}
		});
		let list = shown.list();
		for place in [0, 199] {
			assert_eq!(list.listed()[place].group.as_deref(), Some("Work"));
		}
		shown.cx.run_until_parked();
		// the last one stands right below the first one, because both are in the group at the top
		assert!(shown.cx.debug_bounds("row 199").is_some());
		let view = shown.view.clone();
		shown.cx.update(|window, cx| view.update(cx, |view, cx| view.new_group(Some(&last), window, cx)));
		shown.cx.run_until_parked();
		shown.cx.simulate_input("Mine");
		shown.cx.simulate_keystrokes("enter");
		let list = shown.list();
		assert_eq!(list.listed()[199].group.as_deref(), Some("Mine"));
	}

	#[gpui::test]
	fn rename_test_field_is_in_sight_also_where_words_or_a_closed_group_hid_the_line(cx: &mut TestAppContext) {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("project");
		let shown = Shown::new(&sandbox, sandbox.runner(), &[&folder], cx);
		let (view, listed) = (shown.view.clone(), Folder::of(&folder));
		shown.cx.update(|window, cx| {
			view.update(cx, |view, cx| {
				view.put_into(&listed, Some("Work"), cx);
				view.toggle("Work", cx);
				view.rename(Picked::Repository(listed.clone()), window, cx);
			})
		});
		assert_eq!(shown.list().listed()[0].group.as_deref(), Some("Work"));
		shown.cx.run_until_parked();
		shown.cx.simulate_input("Mine");
		shown.cx.simulate_keystrokes("enter");
		assert_eq!(shown.list().listed()[0].name, "Mine");
		// only the name of its group fits the words, and it goes into another group
		shown.cx.update(|window, cx| {
			view.update(cx, |view, cx| {
				view.words.update(cx, |words, cx| words.set_value("work", window, cx));
				view.new_group(Some(&listed), window, cx);
			})
		});
		shown.cx.run_until_parked();
		shown.cx.simulate_input("Play");
		shown.cx.simulate_keystrokes("enter");
		assert_eq!(shown.list().listed()[0].group.as_deref(), Some("Play"));
	}

	#[gpui::test]
	fn take_test_undo_of_a_deleted_folder_also_finds_a_repository_that_was_moved_on_the_disk_since(
		cx: &mut TestAppContext,
	) {
		let sandbox = Sandbox::new();
		let old = sandbox.committed("project", &[("file", b"1\n")]);
		let elsewhere = sandbox.root().join("elsewhere");
		fs::create_dir(&elsewhere).expect("a new folder");
		let new = Folder::of(elsewhere.join("project"));
		let mut shown = Shown::new(&sandbox, sandbox.runner(), &[&old], cx);
		shown.view.update(shown.cx, |view, cx| {
			view.put_into(&Folder::of(&old), Some("Work"), cx);
			view.delete_group("Work", cx);
			let moving = Move { from: Folder::of(&old), to: new.clone() };
			view.carry_out(moving, cx)
		});
		shown.until(|view| view.moving.is_none());
		assert_eq!(shown.list().listed()[0].folder, new);
		// the notice about the folder still offers its undo
		shown.take_offer();
		assert_eq!(shown.list().groups(), ["Work"]);
		assert_eq!(shown.list().listed()[0].group.as_deref(), Some("Work"));
	}

	#[gpui::test]
	fn row_test_line_of_an_open_menu_stays_at_its_repository_when_another_window_changes_the_list(
		cx: &mut TestAppContext,
	) {
		let sandbox = Sandbox::new();
		let listed = ["one", "two", "three"].map(|name| sandbox.repository(name));
		let listed = listed.each_ref().map(|folder| folder.as_path());
		let shown = Shown::new(&sandbox, sandbox.runner(), &listed, cx);
		shown.cx.run_until_parked();
		let row = shown.cx.debug_bounds("row two").expect("a row");
		let (right, none) = (MouseButton::Right, Modifiers::none());
		shown.cx.simulate_mouse_down(row.center(), right, none);
		shown.cx.simulate_mouse_up(row.center(), right, none);
		shown.cx.run_until_parked();
		let line = shown.cx.debug_bounds("menu outline").expect("a line");
		assert!(row.contains(&line.center()));
		let first = Folder::of(listed[0]);
		let remove = |settings: &mut Settings| drop(settings.repositories.remove(&first));
		shown.cx.update(|_, cx| shown.file.edit_everywhere(remove, cx).detach());
		shown.cx.run_until_parked();
		assert_eq!(shown.cx.debug_bounds("row one"), None);
		// the menu is still about the second one, so a line around any other row would name the wrong repository
		if let Some(line) = shown.cx.debug_bounds("menu outline") {
			let row = shown.cx.debug_bounds("row two").expect("a row");
			assert!(row.contains(&line.center()), "{line:?} is not at {row:?}");
		}
	}

	#[gpui::test]
	fn rename_test_picked_folder_that_another_window_deleted_does_not_lock_the_list(cx: &mut TestAppContext) {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("project");
		let shown = Shown::new(&sandbox, sandbox.runner(), &[&folder], cx);
		shown.cx.update(|window, _| window.activate_window());
		shown.view.update(shown.cx, |view, cx| {
			let added = view.change(|settings| settings.repositories.add_group("Work"), cx);
			assert_eq!(added, Ok(()));
		});
		shown.cx.run_until_parked();
		let work = shown.cx.debug_bounds("row Work").expect("a folder");
		shown.cx.simulate_click(work.center(), Modifiers::none());
		let delete = |settings: &mut Settings| drop(settings.repositories.remove_group("Work"));
		shown.cx.update(|_, cx| shown.file.edit_everywhere(delete, cx).detach());
		shown.cx.run_until_parked();
		shown.cx.simulate_keystrokes("shift-enter");
		shown.cx.run_until_parked();
		let row = shown.cx.debug_bounds("row project").expect("a row");
		// the first click could still end a name that is being written
		for _ in 0..2 {
			shown.cx.simulate_click(row.center(), Modifiers::none());
			shown.cx.run_until_parked();
		}
		let picked = Some(Picked::Repository(Folder::of(&folder)));
		shown.view.read_with(shown.cx, |view, _| assert_eq!(view.picked, picked));
	}

	#[gpui::test]
	fn row_test_line_goes_with_a_menu_whose_place_is_gone_from_the_list(cx: &mut TestAppContext) {
		let sandbox = Sandbox::new();
		let listed = ["one", "two", "three"].map(|name| sandbox.repository(name));
		let listed = listed.each_ref().map(|folder| folder.as_path());
		let shown = Shown::new(&sandbox, sandbox.runner(), &listed, cx);
		shown.cx.run_until_parked();
		let (right, none) = (MouseButton::Right, Modifiers::none());
		// a second click on the same row opens a new menu, and the one before it takes no line away
		for _ in 0..2 {
			let row = shown.cx.debug_bounds("row three").expect("a row");
			shown.cx.simulate_mouse_down(row.center(), right, none);
			shown.cx.simulate_mouse_up(row.center(), right, none);
			shown.cx.run_until_parked();
			assert!(shown.cx.debug_bounds("menu outline").is_some());
		}
		let first = Folder::of(listed[0]);
		let remove = |settings: &mut Settings| drop(settings.repositories.remove(&first));
		shown.cx.update(|_, cx| shown.file.edit_everywhere(remove, cx).detach());
		shown.cx.run_until_parked();
		assert!(shown.cx.debug_bounds("row three").is_some());
		assert_eq!(shown.cx.debug_bounds("menu outline"), None);
	}

	#[gpui::test]
	fn remove_picked_test_key_takes_a_folder_and_a_repository_off_the_list_and_never_while_i_write(
		cx: &mut TestAppContext,
	) {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("project");
		let mut shown = Shown::new(&sandbox, sandbox.runner(), &[&folder], cx);
		shown.view.update(shown.cx, |view, cx| view.put_into(&Folder::of(&folder), Some("Work"), cx));
		shown.cx.run_until_parked();
		let start = shown.list();
		let row = shown.cx.debug_bounds("row project").expect("a row");
		shown.cx.simulate_click(row.center(), Modifiers::none());
		// in the field the key belongs to the name
		shown.cx.simulate_keystrokes("shift-enter right backspace enter");
		assert_eq!(shown.list().listed()[0].name, "projec");
		shown.cx.simulate_keystrokes("shift-enter right t enter");
		assert_eq!(shown.list(), start);
		shown.cx.simulate_keystrokes("backspace");
		assert_eq!(shown.list().listed(), []);
		assert!(folder.join(".git").exists());
		shown.take_offer();
		assert_eq!(shown.list(), start);
		// left goes from the repository to the folder around it
		shown.cx.simulate_keystrokes("left backspace");
		assert_eq!(shown.list().groups(), [""; 0]);
		assert_eq!(shown.list().listed().len(), 1);
		shown.take_offer();
		assert_eq!(shown.list(), start);
	}

	#[gpui::test]
	fn selected_test_keys_reach_the_menu_that_puts_a_repository_into_a_folder(cx: &mut TestAppContext) {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("project");
		let shown = Shown::new(&sandbox, sandbox.runner(), &[&folder], cx);
		shown.view.update(shown.cx, |view, cx| {
			let added = view.change(|settings| settings.repositories.add_group("Work"), cx);
			assert_eq!(added, Ok(()));
		});
		shown.cx.run_until_parked();
		let row = shown.cx.debug_bounds("row project").expect("a row");
		shown.cx.simulate_click(row.center(), Modifiers::none());
		shown.cx.run_until_parked();
		// open, then more, and in its menu move to folder with the first one in it
		shown.cx.simulate_keystrokes("tab tab space");
		shown.cx.run_until_parked();
		shown.cx.simulate_keystrokes("down down down down down down right enter");
		shown.cx.run_until_parked();
		assert_eq!(shown.list().listed()[0].group.as_deref(), Some("Work"));
	}

	impl Shown<'_> {
		/// moves a repository the way a yes in the dialog does, and waits until that is over
		fn carry_out(&mut self, from: &Path, to: &Path) {
			let (from, to) = (Folder::of(from), Folder::of(to));
			self.view.update(self.cx, |view, cx| {
				view.carry_out(Move { from, to }, cx);
			});
			self.until(|view| view.moving.is_none());
		}
	}

	#[gpui::test]
	fn carry_out_test_undo_of_an_earlier_move_never_moves_another_repository(cx: &mut TestAppContext) {
		let sandbox = Sandbox::new();
		let first = sandbox.committed("project", &[("file", b"1\n")]);
		let [second, third] = ["second", "third"].map(|name| {
			let folder = sandbox.root().join(name);
			fs::create_dir(&folder).expect("a new folder");
			folder.join("project")
		});
		let mut shown = Shown::new(&sandbox, sandbox.runner(), &[&first], cx);
		shown.carry_out(&first, &second);
		shown.carry_out(&second, &third);
		sandbox.committed("second/project", &[("new", b"another one\n")]);
		shown.file.edit(|settings| {
			settings.repositories.add(Folder::of(&second));
		});
		// the notice of the first move is still there
		shown.take_offer();
		shown.until(|view| view.moving.is_none());
		assert!(second.join("new").exists() && !first.exists());
		// and the last move still has its undo
		let last = shown.notices().pop().and_then(|notice| notice.offer);
		assert_eq!(last, Some(Offer::MoveBack(Move { from: Folder::of(&third), to: Folder::of(&second) })));
	}

	#[gpui::test]
	fn carry_out_test_undo_leads_to_the_old_place_also_after_another_repository_stood_there(cx: &mut TestAppContext) {
		let sandbox = Sandbox::new();
		let [place, second, other, third] = ["place", "second", "other", "third"].map(|name| {
			let folder = sandbox.root().join(name);
			fs::create_dir(&folder).expect("a new folder");
			folder.join("project")
		});
		sandbox.committed("place/project", &[("file", b"1\n")]);
		sandbox.committed("other/project", &[("other", b"2\n")]);
		let mut shown = Shown::new(&sandbox, sandbox.runner(), &[&place, &other], cx);
		shown.carry_out(&place, &second);
		shown.carry_out(&other, &place);
		shown.carry_out(&place, &third);
		// the notice of the first move
		shown.take_offer();
		shown.until(|view| view.moving.is_none());
		assert!(place.join("file").exists(), "{:?}", shown.notices());
		assert!(!second.exists() && third.join("other").exists());
	}

	#[gpui::test]
	fn carry_out_test_undo_brings_a_repository_that_was_listed_as_a_link_back_to_where_it_stood(cx: &mut TestAppContext) {
		let sandbox = Sandbox::new();
		let real = sandbox.committed("project", &[("file", b"1\n")]);
		let link = sandbox.root().join("link");
		symlink(&real, &link).expect("a link");
		let elsewhere = sandbox.root().join("elsewhere");
		fs::create_dir(&elsewhere).expect("a new folder");
		let mut shown = Shown::new(&sandbox, sandbox.runner(), &[&link], cx);
		shown.carry_out(&link, &elsewhere.join("project"));
		assert!(!real.exists());
		shown.take_offer();
		shown.until(|view| view.moving.is_none());
		assert!(real.join("file").exists(), "{:?}", shown.notices());
		assert!(link.join("file").exists());
		assert_eq!(shown.list().listed()[0].folder, Folder::of(&real));
	}

	#[gpui::test]
	fn take_test_undo_of_a_removal_finds_a_repository_that_went_along_with_the_one_around_it(cx: &mut TestAppContext) {
		let sandbox = Sandbox::new();
		let outer = sandbox.committed("outer", &[("file", b"1\n")]);
		let [inner, next] = ["inner", "next"].map(|name| sandbox.committed(&format!("outer/{name}"), &[("file", b"2\n")]));
		let elsewhere = sandbox.root().join("elsewhere");
		fs::create_dir(&elsewhere).expect("a new folder");
		let to = elsewhere.join("outer");
		let mut shown = Shown::new(&sandbox, sandbox.runner(), &[&outer, &inner, &next], cx);
		shown.view.update(shown.cx, |view, cx| {
			view.remove(&Folder::of(&inner), cx);
			view.notify(Notice::done(String::from("made"), Some(Offer::Open(Folder::of(&next)))), cx);
		});
		shown.carry_out(&outer, &to);
		shown.take_offer();
		let list = shown.list();
		let listed = list.listed().iter().map(|listed| listed.folder.clone());
		// also before the one that it stood before, which went along as well
		assert_eq!(listed.collect::<Vec<_>>(), [to.clone(), to.join("inner"), to.join("next")].map(Folder::of));
		// a folder that was moved outside of the app and found again takes the offers along too
		let found = sandbox.root().join("found");
		fs::rename(&to, &found).expect("moved");
		shown.view.update(shown.cx, |view, cx| view.locate_at(Folder::of(&to), found.clone(), cx));
		let arrived = Some(Picked::Repository(Folder::of(&found)));
		shown.until(|view| view.picked == arrived);
		shown.wanted.borrow_mut().clear();
		shown.take_offer();
		assert_eq!(shown.wanted.borrow()[..], [Wanted::Open(found.join("next"))]);
	}

	#[gpui::test]
	fn take_test_undo_of_a_removal_finds_a_repository_that_went_along_by_another_road(cx: &mut TestAppContext) {
		let sandbox = Sandbox::new();
		let outer = sandbox.committed("outer", &[("file", b"1\n")]);
		let inner = sandbox.committed("outer/inner", &[("file", b"2\n")]);
		let link = sandbox.root().join("link");
		symlink(&outer, &link).expect("a link");
		let elsewhere = sandbox.root().join("elsewhere");
		fs::create_dir(&elsewhere).expect("a new folder");
		let to = elsewhere.join("outer");
		// the outer one is listed as a link, and the one inside it by where it stands
		let mut shown = Shown::new(&sandbox, sandbox.runner(), &[&link, &inner], cx);
		shown.view.update(shown.cx, |view, cx| {
			view.remove(&Folder::of(&inner), cx);
		});
		shown.carry_out(&link, &to);
		shown.take_offer();
		let list = shown.list();
		let listed = list.listed().iter().map(|listed| listed.folder.clone());
		assert_eq!(listed.collect::<Vec<_>>(), [to.clone(), to.join("inner")].map(Folder::of));
	}

	#[gpui::test]
	fn confirm_move_test_escape_moves_nothing_and_return_moves_once(cx: &mut TestAppContext) {
		let sandbox = Sandbox::new();
		let shown = Shown::new(&sandbox, sandbox.runner(), &[], cx);
		let moving = Move { from: Folder::of("/code/project"), to: Folder::of("/elsewhere/project") };
		let answered = Rc::new(RefCell::new(Vec::new()));
		let ask = |cx: &mut VisualTestContext| {
			let (moving, heard) = (moving.clone(), Rc::clone(&answered));
			cx.update(|window, cx| {
				RepositoriesView::confirm_move(moving, window, cx, move |moving, _| heard.borrow_mut().push(moving))
			});
			cx.run_until_parked();
		};
		let is_open = |cx: &mut VisualTestContext| cx.update(|window, cx| window.has_active_dialog(cx));
		ask(shown.cx);
		assert!(is_open(shown.cx));
		shown.cx.simulate_keystrokes("escape");
		assert_eq!(answered.take(), []);
		assert!(!is_open(shown.cx));
		ask(shown.cx);
		shown.cx.simulate_keystrokes("enter");
		assert_eq!(answered.take(), [moving]);
		assert!(!is_open(shown.cx));
	}

	#[gpui::test]
	fn move_test_not_offered_with_jj(cx: &mut TestAppContext) {
		let sandbox = Sandbox::new();
		let (git, jj) = (sandbox.repository("git"), sandbox.jj_repository("jj"));
		let shown = Shown::new(&sandbox, sandbox.runner(), &[&git, &jj], cx);
		shown.view.read_with(shown.cx, |view, _| {
			assert!(view.can_move(&Folder::of(&git)));
			assert!(!view.can_move(&Folder::of(&jj)));
			assert!(!view.is_missing(&Folder::of(&jj)));
		});
	}

	#[gpui::test]
	fn ask_to_use_test_repository_goes_to_git_and_back_and_the_list_says_so(cx: &mut TestAppContext) {
		let sandbox = Sandbox::new();
		let jj = sandbox.jj_repository("jj");
		let listed = Folder::of(&jj);
		let mut shown = Shown::new(&sandbox, sandbox.runner(), &[&jj], cx);
		for (entry, to) in [(RepositoryMenu::UseGit, Tool::Git), (RepositoryMenu::UseJj, Tool::Jj)] {
			shown.until(|view| view.can_use(&listed) == Some(to));
			assert_eq!(shown.cx.debug_bounds("jj jj").is_some(), to == Tool::Git);
			shown.view.update_in(shown.cx, |view, window, cx| view.follow(entry, &listed, window, cx));
			let began = Instant::now();
			while shown.cx.debug_bounds("switch").is_none() {
				assert!(began.elapsed() < Duration::from_secs(60), "never asked");
				shown.cx.run_until_parked();
				thread::sleep(Duration::from_millis(5));
			}
			shown.cx.simulate_keystrokes("enter");
			shown.until(|view| view.can_use(&listed) != Some(to));
			assert_eq!(smol::block_on(Tool::of(&jj)), Some(to));
			// its other workspaces look for it here either way
			shown.view.read_with(shown.cx, |view, _| assert!(!view.can_move(&listed)));
		}
		// without jj there is nothing to go over to, but always a way back to git
		let git = Folder::of(sandbox.repository("git"));
		sandbox.runner().use_jj(PathBuf::from("jj"));
		shown.view.read_with(shown.cx, |view, _| {
			assert_eq!((view.can_use(&git), view.can_use(&listed)), (None, Some(Tool::Git)));
		});
	}

	#[gpui::test]
	fn read_details_test_change_of_jj_is_shown_and_nothing_is_saved(cx: &mut TestAppContext) {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.jj_clone();
		sandbox.runner().save_when_asked(false);
		fs::write(folder.join("new"), "1\n").expect("written");
		let (before, change) = (sandbox.jj_id(&folder, "@"), sandbox.jj_change(&folder, "@"));
		let mut shown = Shown::new(&sandbox, sandbox.runner(), &[&folder], cx);
		shown.view.update(shown.cx, |view, cx| view.pick(Picked::Repository(Folder::of(&folder)), cx));
		shown.until(|view| view.details.as_ref().is_some_and(|(_, details)| details.ready().is_some()));
		let details = shown.view.read_with(shown.cx, |view, _| view.details.as_ref()?.1.ready().cloned());
		let details = details.expect("read");
		assert_eq!(details.tool, Tool::Jj);
		assert!(details.head.contains(&change[..8]), "{}", details.head);
		// the new file is none yet for jj, which was not asked to look
		assert_eq!(details.changed_files, 0);
		assert_eq!(sandbox.jj_id(&folder, "@"), before);
		assert!(details.address.is_some_and(|address| address.ends_with("names.git")));
	}

	#[gpui::test]
	fn add_test_jj_repository_inside_of_one_of_git_is_listed_itself(cx: &mut TestAppContext) {
		let sandbox = Sandbox::new();
		sandbox.jj_repository("config");
		let folder = sandbox.repository("outer").join("apart");
		let inside = folder.join("deep");
		fs::create_dir_all(&inside).expect("folders");
		sandbox.jj(&folder, &["git", "init", "--no-colocate"]);
		// it takes no jj to list it
		sandbox.runner().use_jj("jj".into());
		let mut shown = Shown::new(&sandbox, sandbox.runner(), &[], cx);
		shown.view.update(shown.cx, |view, cx| view.add(inside, cx));
		shown.until(|view| !view.settings.repositories.listed().is_empty());
		assert_eq!(shown.list().listed()[0].folder, Folder::of(&folder));
	}
}
