use {
	crate::{
		repository::{CreateError, Folder},
		settings::{Settings, SettingsFile, Ticks},
		ui::{Gooey, folder_field::FolderField, off::Off, switching::Switching},
		vcs::{Failure, Tool},
	},
	gpui::{
		App, AppContext, Context, Div, Entity, InteractiveElement, IntoElement, ParentElement, PathPromptOptions, Render,
		SharedString, Styled, Subscription, Task, Text, Window, div, px,
	},
	gpui_component::{
		ActiveTheme, WindowExt,
		button::{Button, ButtonVariants},
		checkbox::Checkbox,
		dialog::DialogFooter,
		h_flex,
		input::{Input, InputEvent, InputState},
		radio::{Radio, RadioGroup},
		v_flex,
	},
	std::{
		ffi::{OsStr, OsString},
		fs,
		io::ErrorKind,
		path::PathBuf,
		rc::Rc,
	},
};

/// the dialog of the system for a folder or a file
pub struct FolderPicker;

impl FolderPicker {
	/// asks for one folder, and goes on with it where one was picked
	pub fn ask(
		prompt: &'static str,
		window: &mut Window,
		cx: &mut App,
		then: impl FnOnce(PathBuf, &mut Window, &mut App) + 'static,
	) {
		let folder = PathPromptOptions { files: false, directories: true, multiple: false, prompt: Some(prompt.into()) };
		Self::pick(folder, window, cx, then);
	}

	/// the same for one file
	pub fn ask_for_file(
		prompt: &'static str,
		window: &mut Window,
		cx: &mut App,
		then: impl FnOnce(PathBuf, &mut Window, &mut App) + 'static,
	) {
		let file = PathPromptOptions { files: true, directories: false, multiple: false, prompt: Some(prompt.into()) };
		Self::pick(file, window, cx, then);
	}

	fn pick(
		options: PathPromptOptions,
		window: &mut Window,
		cx: &mut App,
		then: impl FnOnce(PathBuf, &mut Window, &mut App) + 'static,
	) {
		let chosen = cx.prompt_for_paths(options);
		let asked = window.spawn(cx, async move |cx| {
			// a cancelled or failed dialog leaves everything as it is
			let Ok(Ok(Some(chosen))) = chosen.await else {
				return;
			};
			if let Some(path) = chosen.into_iter().next() {
				cx.update(|window, cx| then(path, window, cx)).ok();
			}
		});
		asked.detach();
	}
}

/// how a new repository comes to be, with the field that only this way asks for
#[derive(Clone)]
enum Way {
	Clone { address: Entity<InputState> },
	Create { branch: Entity<InputState> },
}

/// what a new repository is made from
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Source {
	/// a clone of what stands at an address
	Address(String),
	/// nothing, with a first branch of this name, or of the one that my own settings say
	Nothing { branch: Option<OsString> },
}

/// what a yes to the sheet asks for
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Asked {
	pub source: Source,
	pub name: String,
	pub parent: Folder,
	/// the folder that it goes into is the default from now on
	pub becomes_default: bool,
	pub tool: Tool,
}

/// asks where a new repository goes: its folder starts with the default one, and its name is written behind it
pub struct Sheet {
	way: Way,
	name: Entity<InputState>,
	/// the name that the address gave, which follows the address until i write another one
	named: String,
	default_folder: Option<Folder>,
	folder: Option<Folder>,
	/// what stands in the way of a new folder of that name in that folder, and nothing until the disk has said so
	found: Option<Result<(), CreateError>>,
	/// whether all that it found is that no name was written yet, which is no mistake
	is_unwritten: bool,
	becomes_default: bool,
	/// whether there is a jj to choose, without which nothing speaks of it
	has_jj: bool,
	/// there while the disk is asked about what the sheet names now
	looking: Option<Task<()>>,
	_subscriptions: [Subscription; 2],
}

impl Sheet {
	/// as wide as the names of the fields in every other sheet
	const LABEL: f32 = 104.;
	/// wider than the other sheets, because the folder and the name stand in one row
	const WIDTH: f32 = 600.;
	/// room for a name of some twenty letters, and the folder before it keeps the rest
	const NAME: f32 = 160.;

	/// asks what to clone, starting with an address, which can be empty
	pub fn clone_from(
		address: &str,
		default_folder: Option<Folder>,
		has_jj: bool,
		window: &mut Window,
		cx: &mut App,
		yes: impl Fn(Asked, &mut Window, &mut App) + 'static,
	) {
		let address = Self::field(address, "https://github.com/owner/name.git", window, cx);
		Self::ask(Way::Clone { address }, default_folder, has_jj, window, cx, yes);
	}

	pub fn create(
		default_folder: Option<Folder>,
		has_jj: bool,
		window: &mut Window,
		cx: &mut App,
		yes: impl Fn(Asked, &mut Window, &mut App) + 'static,
	) {
		let branch = Self::field("", "As in your Git settings", window, cx);
		Self::ask(Way::Create { branch }, default_folder, has_jj, window, cx, yes);
	}

	fn field(holds: &str, placeholder: &'static str, window: &mut Window, cx: &mut App) -> Entity<InputState> {
		cx.new(|cx| InputState::new(window, cx).default_value(String::from(holds)).placeholder(placeholder))
	}

	fn new(way: Way, default_folder: Option<Folder>, has_jj: bool, window: &mut Window, cx: &mut Context<Self>) -> Self {
		let name = Self::field("", "", window, cx);
		let (Way::Clone { address: own } | Way::Create { branch: own }) = &way;
		let mut sheet = Self {
			_subscriptions: [
				cx.subscribe_in(own, window, |this, _, _: &InputEvent, window, cx| {
					this.follow_the_address(window, cx);
					cx.notify();
				}),
				cx.subscribe(&name, |this, _, event: &InputEvent, cx| {
					// return is an event too, and must find the answer of the disk that is there
					if matches!(event, InputEvent::Change) {
						this.look(cx);
					}
				}),
			],
			way,
			name,
			named: String::new(),
			// the first folder that i ever pick is meant to stay, unless i say otherwise
			becomes_default: default_folder.is_none(),
			folder: None,
			default_folder,
			found: None,
			is_unwritten: false,
			has_jj,
			looking: None,
		};
		cx.observe_global::<SettingsFile>(Self::take_default).detach();
		if has_jj {
			let before = Gooey::colored(cx);
			cx.on_release(move |_, cx| Gooey::color_sheet(None, before, cx)).detach();
			Gooey::color_sheet(Some(sheet.tool(cx)), before, cx);
		}
		sheet.follow_the_address(window, cx);
		if let Some(folder) = sheet.default_folder.clone() {
			sheet.put_into(folder, cx);
		}
		sheet
	}

	/// the name that git gives the folder of a clone: the last part of the address, without its ending
	fn name_in(address: &str) -> &str {
		let address = address.trim();
		let address = address.split_once("://").map_or(address, |(_, address)| address);
		// a login stands before the host and can hold a password
		let host = address.split('/').next().unwrap_or_default();
		let address = &address[host.rfind('@').map_or(0, |sign| sign + 1)..];
		let address = address.trim_end_matches('/');
		let address = address.strip_suffix("/.git").unwrap_or(address);
		// without a path the number at the end is the port of the host
		let address = match address.rsplit_once(':') {
			Some((host, port)) if !host.contains('/') && port.bytes().all(|byte| byte.is_ascii_digit()) => host,
			_ => address,
		};
		let last = address.rsplit(['/', ':']).next().unwrap_or_default();
		last.strip_suffix(".git").unwrap_or(last)
	}

	fn follow_the_address(&mut self, window: &mut Window, cx: &mut Context<Self>) {
		let Way::Clone { address } = &self.way else {
			return;
		};
		let named = String::from(Self::name_in(&address.read(cx).value()));
		if self.name.read(cx).value() == self.named && named != self.named {
			let name = named.clone();
			self.name.update(cx, |field, cx| field.set_value(name, window, cx));
			self.named = named;
			// a field that is filled in tells nobody
			self.look(cx);
		}
	}

	/// goes on with another default folder that was chosen in the preferences meanwhile, unless i picked a folder here
	fn take_default(&mut self, cx: &mut Context<Self>) {
		let default_folder = Settings::current(cx).repositories.default_folder;
		if default_folder == self.default_folder {
			return;
		}
		if self.folder == self.default_folder
			&& let Some(folder) = &default_folder
		{
			self.put_into(folder.clone(), cx);
		}
		// the first one was chosen by now, so this one needs a tick of mine
		self.becomes_default &= self.default_folder.is_some();
		self.default_folder = default_folder;
		cx.notify();
	}

	fn put_into(&mut self, folder: Folder, cx: &mut Context<Self>) {
		self.folder = Some(folder);
		self.look(cx);
	}

	/// asks the disk whether the folder can take something new and whether the name is free in it, away from the
	/// window, because a disk that is away can take long to answer
	/// what it said before stays in sight until then, so the lines below don't jump with every letter
	fn look(&mut self, cx: &mut Context<Self>) {
		cx.notify();
		let Some(folder) = self.folder.clone() else {
			return;
		};
		let name = String::from(self.name.read(cx).value().trim());
		let is_unwritten = name.is_empty();
		// the words that making it would fail with
		let taken = match self.way {
			Way::Clone { .. } => CreateError::Git(Failure::FolderTaken),
			Way::Create { .. } => CreateError::Exists,
		};
		let look = smol::unblock(move || {
			folder.usable().map_err(CreateError::In)?;
			let place = folder.child(OsStr::new(&name));
			let place = place.ok_or(CreateError::NotAFolderName)?;
			// a link that leads nowhere has the name too
			match fs::symlink_metadata(place) {
				Ok(_) => Err(taken),
				Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
				// a name that the disk takes from nobody, such as one that is too long
				Err(error) => Err(CreateError::NotMade(error.kind())),
			}
		});
		self.looking = Some(cx.spawn(async move |this, cx| {
			let found = look.await;
			this
				.update(cx, |this, cx| {
					// the color belongs to the answer, so the first letter does not turn the old one into a mistake
					this.is_unwritten = is_unwritten && found == Err(CreateError::NotAFolderName);
					(this.found, this.looking) = (Some(found), None);
					cx.notify();
				})
				.ok();
		}));
	}

	/// what a yes would ask for, and nothing while something is missing, the disk is still asked, or nothing new
	/// can be made at that place
	fn asked(&self, cx: &App) -> Option<Asked> {
		let written = |field: &Entity<InputState>| {
			let written = field.read(cx).value();
			let written = written.trim();
			(!written.is_empty()).then(|| String::from(written))
		};
		let is_free = self.looking.is_none() && self.found == Some(Ok(()));
		let parent = self.folder.clone().filter(|_| is_free)?;
		let name = written(&self.name)?;
		let tool = self.tool(cx);
		Some(Asked {
			source: match &self.way {
				Way::Clone { address } => Source::Address(written(address)?),
				Way::Create { branch } => Source::Nothing {
					// jj knows no branch that has no commit yet
					branch: written(branch).filter(|_| tool == Tool::Git).map(OsString::from),
				},
			},
			name,
			tool,
			becomes_default: self.becomes_default && self.default_folder.as_ref() != Some(&parent),
			parent,
		})
	}

	/// what it will be worked on with, which is what i chose the last time until i choose again
	fn tool(&self, cx: &App) -> Tool {
		match self.has_jj && cx.try_global::<Ticks>().is_some_and(|ticks| ticks.uses_jj) {
			true => Tool::Jj,
			false => Tool::Git,
		}
	}

	fn ask(
		way: Way,
		default_folder: Option<Folder>,
		has_jj: bool,
		window: &mut Window,
		cx: &mut App,
		yes: impl Fn(Asked, &mut Window, &mut App) + 'static,
	) {
		let (title, text, confirm) = match &way {
			Way::Clone { .. } => {
				("Clone Repository", "Clones into a new folder. Its name comes from the URL, change it if you like.", "Clone")
			}
			Way::Create { .. } => ("Create New Repository", "Makes an empty repository in a new folder.", "Create"),
		};
		let sheet = cx.new(|cx| Self::new(way, default_folder, has_jj, window, cx));
		// the button depends on what the fields hold
		window.observe(&sheet, cx, |_, window, _| window.refresh()).detach();
		let first = match &sheet.read(cx).way {
			Way::Clone { address } => address.clone(),
			Way::Create { .. } => sheet.read(cx).name.clone(),
		};
		let asked = sheet.clone();
		// whether the sheet closes, which it does not while something that is needed is missing
		let answer = Rc::new(move |window: &mut Window, cx: &mut App| {
			let asked = asked.read(cx).asked(cx);
			let is_whole = asked.is_some();
			if let Some(asked) = asked {
				yes(asked, window, cx);
			}
			is_whole
		});
		window.open_alert_dialog(cx, move |alert, _, cx| {
			let (pressed, confirmed) = (answer.clone(), answer.clone());
			let confirm = Button::new("ok").label(confirm).primary().off(sheet.read(cx).asked(cx).is_none()).on_click(
				move |_, window, cx| {
					// closed first, because a yes can bring up a sheet of its own
					window.close_dialog(cx);
					pressed(window, cx);
				},
			);
			alert
				.bg(Gooey::sheet(cx))
				.centered()
				.width(px(Self::WIDTH))
				.title(title)
				.description(text)
				.child(sheet.clone())
				.footer(DialogFooter::new().child(Gooey::cancel()).child(confirm))
				.on_ok(move |_, window, cx| confirmed(window, cx))
		});
		// only now, because what has the keyboard when the sheet opens gets it back when it closes
		first.update(cx, |field, cx| field.focus(window, cx));
	}

	pub fn row(label: &'static str, content: impl IntoElement) -> Div {
		let label = div().flex_none().w(px(Self::LABEL)).text_right().child(label);
		h_flex().gap_2().child(label).child(div().flex_1().min_w_0().child(content))
	}

	pub fn field_row(label: &'static str, field: &Entity<InputState>) -> Div {
		Self::row(label, Input::new(field).aria_label(label))
	}

	fn tool_row(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
		let tool = self.tool(cx);
		let tools = RadioGroup::horizontal("tools")
			.children([Tool::Git, Tool::Jj].map(|tool| {
				let name = Switching::name(tool);
				Radio::new(name).debug_selector(|| format!("use {name}")).label(name)
			}))
			.selected_index(Some(usize::from(tool == Tool::Jj)))
			.on_click(cx.listener(|this, place: &usize, _, cx| {
				cx.default_global::<Ticks>().uses_jj = *place == 1;
				let tool = this.tool(cx);
				Gooey::color_sheet(Some(tool), tool, cx);
				cx.notify();
			}));
		let others = (tool == Tool::Jj).then(|| {
			let quiet = div().text_xs().text_color(cx.theme().muted_foreground);
			quiet.child("Others can keep using Git. To them, nothing looks different.")
		});
		Self::row("Use:", v_flex().gap_1().child(tools).children(others)).items_start()
	}

	/// where the new repository goes: the folder, which is chosen, and behind it the name, which is written
	fn place_row(&self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement + use<> {
		let choose = FolderField::choose("choose-folder").on_click(cx.listener(|_, _, window, cx| {
			let sheet = cx.entity().downgrade();
			FolderPicker::ask("Choose", window, cx, move |folder, _, cx| {
				if let Ok(folder) = Folder::try_from(folder) {
					sheet.update(cx, |sheet, cx| sheet.put_into(folder, cx)).ok();
				}
			});
		}));
		let folder = self.folder.as_ref();
		let folder = folder.map(|folder| SharedString::from(folder.to_string()));
		let folder = FolderField::shown("folder", folder, "No folder chosen yet", window, cx);
		let folder = folder.aria_label("Folder");
		let slash = div().flex_none().text_color(cx.theme().muted_foreground);
		let name = div()
			.debug_selector(|| String::from("new name"))
			.flex_none()
			.w(px(Self::NAME))
			.child(Input::new(&self.name).aria_label("Name"));
		let place = h_flex().gap_1p5().child(div().flex_1().min_w_0().child(folder)).child(slash.child("/")).child(name);
		FolderField::row(place, choose)
	}
}

impl Render for Sheet {
	fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
		let is_default = self.folder.is_some() && self.folder == self.default_folder;
		let trouble = match &self.found {
			Some(Err(CreateError::In(unusable))) => Some(format!("{unusable}. Choose another one.")),
			Some(Err(trouble)) => Some(trouble.to_string()),
			_ => None,
		};
		let color = match self.is_unwritten {
			true => cx.theme().muted_foreground,
			false => cx.theme().danger,
		};
		let trouble = trouble.map(|trouble| {
			let trouble = Text::new("trouble".into(), trouble.into());
			div().text_color(color).child(trouble)
		});
		let default = Checkbox::new("default-folder")
			.label("Use as Default Folder")
			.checked(is_default || self.becomes_default)
			.off(is_default)
			.on_click(cx.listener(|this, now: &bool, _, cx| {
				this.becomes_default = *now;
				cx.notify();
			}));
		let below_the_folder = v_flex().pl(px(Self::LABEL + 8.)).gap_2().children(trouble).child(default);
		let rows = v_flex().mt_3().gap_3();
		let (place, rows) = match &self.way {
			Way::Clone { address } => {
				let address = Self::field_row("URL:", address);
				("Clone To:", rows.child(address))
			}
			Way::Create { .. } => ("Create In:", rows),
		};
		let rows = rows.child(Self::row(place, self.place_row(window, cx))).child(below_the_folder);
		let rows = rows.children(self.has_jj.then(|| self.tool_row(cx)));
		match &self.way {
			Way::Create { branch } if self.tool(cx) == Tool::Git => rows.child(Self::field_row("Initial Branch:", branch)),
			_ => rows,
		}
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{Asked, Sheet, Source, Way},
		crate::{
			repository::{CreateError, Folder, Unusable},
			sandbox::Sandbox,
			settings::{Settings, SettingsFile, Ticks},
			ui::Gooey,
			vcs::{Failure, Tool},
		},
		gpui::{AppContext, Entity, Modifiers, TestAppContext, VisualTestContext, point, px},
		gpui_component::{Root, input::InputState},
		std::{
			fs,
			io::ErrorKind,
			os::unix::fs::symlink,
			path::Path,
			thread,
			time::{Duration, Instant},
		},
	};

	#[test]
	fn name_in_test_is_the_folder_that_git_would_make() {
		for (address, name) in [
			("https://github.com/owner/name.git", "name"),
			("https://github.com/owner/name/", "name"),
			(" git@github.com:owner/name.git ", "name"),
			("host:name", "name"),
			("/srv/code/name/.git", "name"),
			("/srv/code/my name", "my name"),
			("", ""),
			("https://", ""),
		] {
			assert_eq!(Sheet::name_in(address), name, "{address}");
		}
	}

	#[test]
	fn name_in_test_password_and_port_of_an_address_never_become_the_name_of_a_folder() {
		for address in [
			"https://me:s3cret@host.invalid",
			"https://me:s3cret@host.invalid/",
			"https://s3cret@host.invalid/",
			"https://host.invalid:8080/",
		] {
			// what git clone itself names the folder
			assert_eq!(Sheet::name_in(address), "host.invalid", "{address}");
		}
	}

	impl Sheet {
		/// a sheet for a clone or a new repository in a window, with the default folder that the preferences have
		fn shown<'app>(
			address: Option<&str>,
			default_folder: &Path,
			cx: &'app mut TestAppContext,
		) -> (Entity<Self>, &'app mut VisualTestContext) {
			cx.executor().allow_parking();
			cx.update(gpui_component::init);
			let mut shown = None;
			let (_, cx) = cx.add_window_view(|window, cx| {
				let own = Self::field(address.unwrap_or_default(), "", window, cx);
				let way = match address {
					Some(_) => Way::Clone { address: own },
					None => Way::Create { branch: own },
				};
				let folder = Some(Folder::of(default_folder));
				let sheet = shown.insert(cx.new(|cx| Self::new(way, folder, true, window, cx)));
				Root::new(sheet.clone(), window, cx)
			});
			cx.run_until_parked();
			(shown.expect("made with the window"), cx)
		}

		/// types a name in the place of the one that stands there, and waits until the disk has said what is there
		fn name(this: &Entity<Self>, name: &str, cx: &mut VisualTestContext) -> Option<Asked> {
			let field = this.read_with(cx, |this, _| this.name.clone());
			Self::write(&field, name, cx);
			Self::settled(this, cx)
		}

		fn write(field: &Entity<InputState>, words: &str, cx: &mut VisualTestContext) {
			cx.update(|window, cx| field.update(cx, |field, cx| field.focus(window, cx)));
			cx.simulate_keystrokes("cmd-a backspace");
			cx.simulate_input(words);
		}

		fn settled(this: &Entity<Self>, cx: &mut VisualTestContext) -> Option<Asked> {
			let began = Instant::now();
			loop {
				cx.run_until_parked();
				let is_looking = this.read_with(cx, |this, _| this.looking.is_some());
				if !is_looking {
					return this.read_with(cx, |this, cx| this.asked(cx));
				}
				assert!(began.elapsed() < Duration::from_secs(20), "the disk never answered");
				thread::sleep(Duration::from_millis(5));
			}
		}
	}

	#[gpui::test]
	fn asked_test_name_comes_from_the_address_and_another_one_that_i_write_is_what_is_cloned_to(cx: &mut TestAppContext) {
		let sandbox = Sandbox::new();
		let parent = sandbox.root().join("default");
		fs::create_dir(&parent).expect("a new folder");
		let address = "https://github.com/owner/foo.git";
		let (sheet, cx) = Sheet::shown(Some(address), &parent, cx);
		let asked = |name: &str| Asked {
			source: Source::Address(String::from(address)),
			name: String::from(name),
			parent: Folder::of(&parent),
			becomes_default: false,
			tool: Tool::Git,
		};
		assert_eq!(Sheet::settled(&sheet, cx), Some(asked("foo")));
		assert_eq!(Sheet::name(&sheet, " bar ", cx), Some(asked("bar")));
		// the address no longer names the folder once i did
		let field = sheet.read_with(cx, |sheet, _| {
			let Way::Clone { address } = &sheet.way else {
				panic!("no clone");
			};
			address.clone()
		});
		let other = "https://github.com/owner/other.git";
		Sheet::write(&field, other, cx);
		let asked = Asked { source: Source::Address(String::from(other)), ..asked("bar") };
		assert_eq!(Sheet::settled(&sheet, cx), Some(asked));
	}

	#[gpui::test]
	fn asked_test_name_that_is_taken_empty_or_no_name_of_one_folder_asks_for_nothing(cx: &mut TestAppContext) {
		let sandbox = Sandbox::new();
		let parent = sandbox.root().join("default");
		fs::create_dir_all(parent.join("foo")).expect("new folders");
		fs::write(parent.join("a file"), "").expect("written");
		symlink("nowhere", parent.join("a link")).expect("a link");
		let (sheet, cx) = Sheet::shown(Some("https://github.com/owner/foo.git"), &parent, cx);
		let found = |cx: &mut VisualTestContext| sheet.read_with(cx, |sheet, _| sheet.found.clone());
		// the name that the address gave is taken, which is said in the words of a clone that found it so
		let taken = Some(Err(CreateError::Git(Failure::FolderTaken)));
		assert_eq!((Sheet::settled(&sheet, cx), found(cx)), (None, taken.clone()));
		// and so is a name that follows another address while the sheet is open
		let address = sheet.read_with(cx, |sheet, _| {
			let Way::Clone { address } = &sheet.way else {
				panic!("no clone");
			};
			address.clone()
		});
		Sheet::write(&address, "https://github.com/owner/free.git", cx);
		let free = Sheet::settled(&sheet, cx).expect("a free name");
		assert_eq!((free.name.as_str(), found(cx)), ("free", Some(Ok(()))));
		Sheet::write(&address, "git@github.com:owner/foo", cx);
		assert_eq!((Sheet::settled(&sheet, cx), found(cx)), (None, taken.clone()));
		for name in ["a file", "a link"] {
			let asked = Sheet::name(&sheet, name, cx);
			assert_eq!((asked, found(cx)), (None, taken.clone()), "{name:?}");
		}
		for name in ["", " ", "a/b", "/", "..", "."] {
			let asked = Sheet::name(&sheet, name, cx);
			let no_name = Some(Err(CreateError::NotAFolderName));
			assert_eq!((asked, found(cx)), (None, no_name), "{name:?}");
		}
		// the disk has no folder of 300 letters, which a clone would only find out after the sheet is gone
		let asked = Sheet::name(&sheet, &"n".repeat(300), cx);
		let too_long = Some(Err(CreateError::NotMade(ErrorKind::InvalidFilename)));
		assert_eq!((asked, found(cx)), (None, too_long));
		let free = Sheet::name(&sheet, "free", cx).expect("a free name");
		assert_eq!((free.name.as_str(), &free.parent), ("free", &Folder::of(&parent)));
		assert_eq!(found(cx), Some(Ok(())));
		assert!(!parent.join("free").exists(), "asking makes nothing");
		// a folder that went away is said before the name is looked at
		let gone = Folder::of(sandbox.root().join("gone"));
		sheet.update(cx, |sheet, cx| sheet.put_into(gone, cx));
		let missing = Some(Err(CreateError::In(Unusable::Missing)));
		assert_eq!((Sheet::settled(&sheet, cx), found(cx)), (None, missing));
	}

	#[gpui::test]
	fn asked_test_new_repository_is_not_asked_for_under_a_name_that_is_taken(cx: &mut TestAppContext) {
		let sandbox = Sandbox::new();
		let parent = sandbox.root().join("default");
		fs::create_dir_all(parent.join("foo")).expect("new folders");
		let (sheet, cx) = Sheet::shown(None, &parent, cx);
		let found = |cx: &mut VisualTestContext| sheet.read_with(cx, |sheet, _| sheet.found.clone());
		// nothing is written yet
		let no_name = Some(Err(CreateError::NotAFolderName));
		assert_eq!((Sheet::settled(&sheet, cx), found(cx)), (None, no_name));
		let asked = Sheet::name(&sheet, "foo", cx);
		assert_eq!((asked, found(cx)), (None, Some(Err(CreateError::Exists))));
		let asked = Sheet::name(&sheet, "bar", cx).expect("a free name");
		assert_eq!(asked.source, Source::Nothing { branch: None });
		assert_eq!(asked.name, "bar");
	}

	#[gpui::test]
	fn tool_row_test_choice_stays_for_the_next_sheet_and_jj_is_asked_for_no_branch(cx: &mut TestAppContext) {
		let sandbox = Sandbox::new();
		let (sheet, cx) = Sheet::shown(None, sandbox.root(), cx);
		let asked = Sheet::name(&sheet, "foo", cx).expect("a free name");
		assert_eq!(asked.tool, Tool::Git);
		sheet.update_in(cx, |sheet, window, cx| {
			let Way::Create { branch } = &sheet.way else {
				panic!("no new one");
			};
			branch.update(cx, |branch, cx| branch.set_value("trunk", window, cx));
		});
		let asked = Sheet::settled(&sheet, cx).expect("a free name");
		assert_eq!(asked.source, Source::Nothing { branch: Some("trunk".into()) });
		let jj = cx.debug_bounds("use Jujutsu").expect("drawn").center();
		cx.simulate_click(jj, Modifiers::none());
		let asked = Sheet::settled(&sheet, cx).expect("a free name");
		assert_eq!((asked.tool, asked.source), (Tool::Jj, Source::Nothing { branch: None }));
		assert!(cx.update(|_, cx| cx.global::<Ticks>().uses_jj && Gooey::colored(cx) == Tool::Jj));
		// a jj that was chosen the last time and is gone by now is not asked for
		sheet.update(cx, |sheet, cx| {
			sheet.has_jj = false;
			cx.notify();
		});
		cx.run_until_parked();
		assert_eq!(Sheet::settled(&sheet, cx).expect("a free name").tool, Tool::Git);
		assert!(cx.debug_bounds("use Jujutsu").is_none());
	}

	#[gpui::test]
	fn look_test_first_letter_of_a_name_does_not_turn_the_hint_into_a_mistake(cx: &mut TestAppContext) {
		let sandbox = Sandbox::new();
		let (sheet, cx) = Sheet::shown(None, sandbox.root(), cx);
		let no_name = Some(Err(CreateError::NotAFolderName));
		let hint = |sheet: &Sheet| (sheet.found.clone(), sheet.is_unwritten);
		assert_eq!(Sheet::settled(&sheet, cx), None);
		let quiet = (no_name.clone(), true);
		assert_eq!(sheet.read_with(cx, |sheet, _| hint(sheet)), quiet);
		// the disk can't answer before this ends, so what it said about no name at all is still in sight
		cx.update(|window, cx| {
			sheet.update(cx, |sheet, cx| {
				let name = sheet.name.clone();
				name.update(cx, |name, cx| name.set_value("a", window, cx));
				sheet.look(cx);
				assert_eq!(hint(sheet), quiet);
			})
		});
		let asked = Sheet::settled(&sheet, cx);
		assert_eq!(asked.map(|asked| asked.name).as_deref(), Some("a"));
		// a slash is a mistake
		assert_eq!(Sheet::name(&sheet, "a/b", cx), None);
		let loud = (no_name, false);
		assert_eq!(sheet.read_with(cx, |sheet, _| hint(sheet)), loud);
	}

	#[gpui::test]
	fn place_row_test_name_is_written_right_behind_the_folder_and_before_the_button(cx: &mut TestAppContext) {
		let sandbox = Sandbox::new();
		let address = Some("https://github.com/owner/foo.git");
		let (_, cx) = Sheet::shown(address, sandbox.root(), cx);
		let [place, name, choose] =
			["folder field", "new name", "choose-folder"].map(|selector| cx.debug_bounds(selector).expect("drawn"));
		assert_eq!(name.size.width, px(Sheet::NAME));
		assert_eq!((name.right(), name.top()), (place.right(), place.top()));
		assert!(choose.left() > name.right(), "{choose:?} {name:?}");
	}

	#[gpui::test]
	fn place_row_test_folder_is_selected_and_copied_whole_and_typing_in_it_changes_nothing(cx: &mut TestAppContext) {
		let sandbox = Sandbox::new();
		let parent = sandbox.root().join("default");
		fs::create_dir(&parent).expect("a new folder");
		let address = Some("https://github.com/owner/foo.git");
		let (sheet, cx) = Sheet::shown(address, &parent, cx);
		let asked = Sheet::settled(&sheet, cx).expect("a free name");
		let copied = |cx: &mut VisualTestContext| {
			cx.simulate_keystrokes("cmd-a cmd-c");
			cx.read_from_clipboard().and_then(|copied| copied.text())
		};
		// the folder stands at the start of the row, before the slash and the name
		let place = cx.debug_bounds("folder field").expect("drawn");
		let folder = point(place.left() + px(12.), place.center().y);
		cx.simulate_click(folder, Modifiers::none());
		let whole = Some(Folder::of(&parent).to_string());
		assert_eq!(copied(cx), whole);
		// it is chosen and never typed, so the keys change neither the folder nor the name behind it
		cx.simulate_input("typed");
		cx.simulate_keystrokes("backspace cmd-x cmd-v");
		assert_eq!(Sheet::settled(&sheet, cx), Some(asked));
		assert_eq!(copied(cx), whole);
		// the name is still a field of its own, and what is copied there is the name alone
		let name = cx.debug_bounds("new name").expect("drawn");
		cx.simulate_click(name.center(), Modifiers::none());
		assert_eq!(copied(cx).as_deref(), Some("foo"));
	}

	#[test]
	fn take_default_test_folder_from_the_preferences_shows_here_unless_i_picked_another_one() {
		let sandbox = Sandbox::new();
		let folder = |name: &str| {
			let folder = sandbox.root().join(name);
			fs::create_dir(&folder).expect("a new folder");
			Folder::of(&folder)
		};
		let [first, second, picked] = ["first", "second", "picked"].map(folder);
		let file = SettingsFile::open(sandbox.root().join("settings.json")).expect("settings");
		let mut cx = TestAppContext::single();
		cx.executor().allow_parking();
		cx.update(gpui_component::init);
		let cx = cx.add_empty_window();
		let choose = |folder: &Folder, cx: &mut VisualTestContext| {
			let folder = Some(folder.clone());
			let change = |settings: &mut Settings| settings.repositories.default_folder = folder;
			cx.update(|_, cx| file.edit_everywhere(change, cx).detach());
			cx.run_until_parked();
		};
		let sheet = cx.update(|window, cx| {
			let branch = Sheet::field("", "", window, cx);
			cx.new(|cx| Sheet::new(Way::Create { branch }, None, true, window, cx))
		});
		let shown =
			|cx: &mut VisualTestContext| sheet.read_with(cx, |sheet, _| (sheet.folder.clone(), sheet.becomes_default));
		assert_eq!(shown(cx), (None, true));
		choose(&first, cx);
		assert_eq!(shown(cx), (Some(first), false));
		choose(&second, cx);
		assert_eq!(shown(cx), (Some(second.clone()), false));
		sheet.update(cx, |sheet, cx| sheet.put_into(picked.clone(), cx));
		choose(&picked, cx);
		choose(&second, cx);
		assert_eq!(shown(cx).0, Some(second));
		sheet.update(cx, |sheet, cx| sheet.put_into(picked.clone(), cx));
		let third = folder("third");
		choose(&third, cx);
		assert_eq!(shown(cx), (Some(picked), false));
	}
}
