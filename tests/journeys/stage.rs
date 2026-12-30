use {
	crate::{
		app,
		screen::{Button, Command, Held, Screen, Thing},
		world::World,
	},
	futures_channel::oneshot,
	gooey::{
		command::{ActivityLog, Effect},
		ui::Gooey,
	},
	gpui::{
		A11yCallbacks, Action, ActivityGuard, AnyWindowHandle, App, Application, AsyncApp, BackgroundExecutor, Bounds,
		Capslock, ClipboardItem, CursorStyle, DispatchEventResult, DummyKeyboardMapper, ExternalPaths, FileDropEvent,
		ForegroundExecutor, GpuSpecs, HeadlessAtlas, Keymap, Keystroke, Menu, MenuItem, Modifiers, MouseButton,
		MouseDownEvent, MouseMoveEvent, MouseUpEvent, OwnedMenu, OwnedMenuItem, PathPromptOptions, Pixels, Platform,
		PlatformAtlas, PlatformDisplay, PlatformInfo, PlatformInput, PlatformInputHandler, PlatformKeyboardLayout,
		PlatformKeyboardMapper, PlatformTextSystem, PlatformWindow, Point, PromptButton, PromptLevel, RequestFrameOptions,
		Result, Scene, Size, Task, ThermalState, ThreadedDispatcher, Window, WindowAppearance, WindowBackgroundAppearance,
		WindowBounds, WindowControlArea, WindowParams, WindowVisibility, accesskit::TreeUpdate, point,
		private::anyhow::anyhow, px,
	},
	nix::sys::signal::{SigSet, Signal},
	raw_window_handle::{DisplayHandle, HandleError, HasDisplayHandle, HasWindowHandle, WindowHandle},
	std::{
		cell::{Cell, RefCell},
		env,
		ffi::OsString,
		io::{self, BufRead, Write},
		path::{Path, PathBuf},
		process::{self, Command as Program, Stdio},
		rc::Rc,
		sync::Arc,
		thread,
		time::{Duration, Instant, SystemTime, UNIX_EPOCH},
	},
};

/// the ground the app runs on in a test: everything that a mac gives an app, without a window on the screen, the
/// keyboard, the clipboard or the notifications of whoever sits in front of this mac
/// the app draws its windows as always, and what is in them is read from the tree it gives to a screen reader
#[derive(Clone)]
pub struct Stage(Rc<Ground>);

struct Ground {
	/// the real platform, which is only asked for its fonts and its keyboard
	mac: Rc<dyn Platform>,
	dispatcher: Arc<ThreadedDispatcher>,
	app: RefCell<Option<AsyncApp>>,
	panes: RefCell<Vec<Rc<Pane>>>,
	menus: RefCell<Vec<OwnedMenu>>,
	clipboard: RefCell<Option<ClipboardItem>>,
	/// the folder that the next folder dialog answers with
	picked: Cell<Option<PathBuf>>,
	quitting: RefCell<Option<Box<dyn FnMut() -> bool>>>,
	is_over: Cell<bool>,
	log: Option<ActivityLog>,
	/// milliseconds since 1970, before which the log holds what an app that was killed left behind
	since: i64,
	/// is there for as long as a hook stands still
	held: PathBuf,
}

impl Stage {
	/// how long the app may take to come to rest, far more than it ever needs on a mac that is busy with builds
	const LIMIT: Duration = Duration::from_secs(240);
	/// between two looks at something that is not at rest yet
	const PAUSE: Duration = Duration::from_millis(4);

	/// how many looks in a row find an open command without a process before the app counts as done with it
	const ABANDONED: usize = 200;

	/// how many files in a row the app reads at most without a command and without drawing anything
	const FILES: usize = 50;

	/// how many looks the app gets while a hook stands still, long enough for the line about a slow change
	const HELD: usize = 75;

	/// runs the app until its input ends
	pub fn run() {
		// every thread that macos lends the app for its work is deaf to signals, and so is every thread here
		let mut deaf = SigSet::empty();
		deaf.add(Signal::SIGTERM);
		if let Err(error) = deaf.thread_block() {
			eprintln!("{error}");
		}
		let support = env::home_dir().unwrap_or_default().join("Library/Application Support/Gooey/activity");
		let world = PathBuf::from(env::var_os(app::App::ROLE).unwrap_or_default());
		let trash = world.join(World::TRASH);
		let since = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
		let stage = Self(Rc::new(Ground {
			mac: gpui_platform::current_platform(true),
			dispatcher: Arc::new(ThreadedDispatcher::new()),
			app: RefCell::default(),
			panes: RefCell::default(),
			menus: RefCell::default(),
			clipboard: RefCell::default(),
			picked: Cell::default(),
			quitting: RefCell::default(),
			is_over: Cell::default(),
			log: ActivityLog::open(&support).ok(),
			since: i64::try_from(since.as_millis()).unwrap_or(i64::MAX),
			held: world.join(World::HELD),
		}));
		let ground = Rc::clone(&stage.0);
		Gooey::start(
			Application::with_platform(Rc::new(stage)),
			|runner| runner.with_trash(trash),
			move |cx| {
				ground.app.replace(Some(cx.to_async()));
			},
		);
	}

	fn serve(&self) -> io::Result<()> {
		for line in io::stdin().lock().lines() {
			match serde_json::from_str::<Command>(&line?)? {
				Command::Look => {}
				command => self.act(command),
			}
			let is_settled = self.settle();
			let screen = serde_json::to_string(&self.screen(is_settled))?;
			let mut output = io::stdout().lock();
			writeln!(output, "{screen}")?;
			output.flush()?;
			if self.0.is_over.get() {
				break;
			}
		}
		Ok(())
	}

	fn act(&self, command: Command) {
		match command {
			Command::Look => {}
			Command::Back => {
				for is_active in [false, true] {
					if let Some(pane) = self.front() {
						Pane::call(&pane.on_active, |callback| callback(is_active));
					}
				}
			}
			Command::Pick(folder) => self.0.picked.set(Some(folder)),
			Command::Choose(words) => {
				let mut action = None;
				for item in self.0.menus.borrow().iter().flat_map(|menu| &menu.items) {
					if let OwnedMenuItem::Action { name, action: does, .. } = item
						&& *name == words
					{
						action = Some(does.boxed_clone());
					}
				}
				if let Some(action) = action {
					self.with_app(|cx| cx.dispatch_action(&*action));
				}
			}
			// gpui keeps the words of a key that it doesn't know for as long as the app runs
			Command::Key(keys) => match Keystroke::parse(keys.leak()) {
				Ok(key) => self.in_front(|window, cx| {
					window.dispatch_keystroke(key, cx);
				}),
				Err(error) => eprintln!("{error}"),
			},
			Command::Type(text) => {
				for letter in text.chars() {
					let key = Keystroke {
						modifiers: Modifiers::default(),
						key: String::from(letter),
						key_char: Some(String::from(letter)),
					};
					self.in_front(|window, cx| {
						window.dispatch_keystroke(key, cx);
					});
				}
			}
			Command::Click { at, button, times, held } => {
				let events = Pointer { button: button.into(), modifiers: held.into() };
				self.send([events.moved(at, false)]);
				for count in 1..=times {
					self.send([events.down(at, count), events.up(at, count)]);
				}
			}
			Command::Drag { from, to, held } => {
				let events = Pointer { button: MouseButton::Left, modifiers: held.into() };
				let halfway = ((from.0 + to.0) / 2., (from.1 + to.1) / 2.);
				self.send([
					events.moved(from, false),
					events.down(from, 1),
					events.moved(halfway, true),
					events.moved(to, true),
					events.moved(to, true),
					events.up(to, 1),
				]);
			}
			Command::Drop { folder, at } => {
				let position = Pointer::position(at);
				let paths = ExternalPaths([folder].into_iter().collect());
				self.send([
					PlatformInput::FileDrop(FileDropEvent::Entered { position, paths }),
					PlatformInput::FileDrop(FileDropEvent::Pending { position }),
					PlatformInput::FileDrop(FileDropEvent::Submit { position }),
				]);
			}
		}
	}

	/// gives events to the window in front, which is drawn between two of them as it is between two of a mouse
	fn send(&self, events: impl IntoIterator<Item = PlatformInput>) {
		for event in events {
			self.in_front(|window, cx| {
				window.dispatch_event(event, cx);
			});
			self.0.dispatcher.run_until_idle();
			self.draw();
		}
	}

	fn front(&self) -> Option<Rc<Pane>> {
		self.0.panes.borrow().last().cloned()
	}

	fn with_app(&self, act: impl FnOnce(&mut App)) {
		let app = self.0.app.borrow().clone();
		if let Some(app) = app {
			app.update(act);
		}
	}

	fn in_front(&self, act: impl FnOnce(&mut Window, &mut App)) {
		if let Some(pane) = self.front() {
			self.with_app(|cx| {
				// a window that closed in this very moment has nothing left to click on
				pane.handle.update(cx, |_, window, cx| act(window, cx)).ok();
			});
		}
	}

	/// draws the windows that ask for it, and says whether one did
	fn draw(&self) -> bool {
		let panes = self.0.panes.borrow().clone();
		let mut has_drawn = false;
		for pane in panes {
			if pane.wants_frame.take() {
				has_drawn = true;
				Pane::call(&pane.on_frame, |callback| {
					callback(RequestFrameOptions::default());
				});
			}
		}
		has_drawn
	}

	/// lets the app work until nothing runs anymore: no task, no thread, no command and no animation
	/// timers that are not due are not waited for, because the app always has some
	/// a change whose hook stands still never comes to rest, so then the app is only given a while for the rest
	fn settle(&self) -> bool {
		let began = Instant::now();
		let (mut quiet, mut abandoned) = (0, 0);
		loop {
			let is_held = self.0.held.exists();
			if quiet >= if is_held { Self::HELD } else { 3 } {
				return true;
			}
			if began.elapsed() > Self::LIMIT {
				return false;
			}
			for _ in 0..Self::FILES {
				self.0.dispatcher.run_until_idle();
				// the files are read and written by one thread of its own, which gets to this after everything before
				smol::block_on(smol::unblock(|| ()));
			}
			let has_drawn = self.draw();
			// a command that was called off never gets an end in the log, and after so many looks without a
			// process nothing else is left to hear of it
			abandoned = match self.has_an_open_command(is_held) {
				true if !Self::has_a_process() => abandoned + 1,
				is_open => usize::from(is_open),
			};
			// the bar of a change that runs is drawn all the time
			if (has_drawn && !is_held) || (1..Self::ABANDONED).contains(&abandoned) {
				quiet = 0;
				thread::sleep(Self::PAUSE);
			} else {
				quiet += 1;
				if is_held {
					thread::sleep(Self::PAUSE);
				}
			}
		}
	}

	/// the log says when the app is done with a command, which is a little later than the end of its process
	/// while a hook stands still, the one change that runs is the one that waits for it
	fn has_an_open_command(&self, is_held: bool) -> bool {
		let Some(log) = &self.0.log else {
			return false;
		};
		let days = log.days().unwrap_or_default();
		let mut entries = days.into_iter().flat_map(|day| log.entries(day).unwrap_or_default());
		entries.any(|entry| {
			let waits = is_held && entry.effect == Effect::Writes;
			entry.at >= self.0.since && entry.end.is_none() && !waits
		})
	}

	fn has_a_process() -> bool {
		let children =
			Program::new("/usr/bin/pgrep").args(["-P", &process::id().to_string()]).stdout(Stdio::null()).status();
		children.is_ok_and(|status| status.success())
	}

	fn screen(&self, is_settled: bool) -> Screen {
		let mut menu_bar = Vec::new();
		self.with_app(|cx| {
			for item in self.0.menus.borrow().iter().flat_map(|menu| &menu.items) {
				if let OwnedMenuItem::Action { name, action, disabled: false, .. } = item
					&& cx.is_action_available(&**action)
				{
					menu_bar.push(name.clone());
				}
			}
		});
		Screen { things: self.front().map(|pane| pane.things.borrow().clone()).unwrap_or_default(), menu_bar, is_settled }
	}
}

/// the events of one mouse button with some keys held down
struct Pointer {
	button: MouseButton,
	modifiers: Modifiers,
}

impl Pointer {
	fn position((across, down): (f32, f32)) -> Point<Pixels> {
		point(px(across), px(down))
	}

	fn moved(&self, at: (f32, f32), is_down: bool) -> PlatformInput {
		PlatformInput::MouseMove(MouseMoveEvent {
			position: Self::position(at),
			pressed_button: is_down.then_some(self.button),
			modifiers: self.modifiers,
		})
	}

	fn down(&self, at: (f32, f32), click_count: usize) -> PlatformInput {
		PlatformInput::MouseDown(MouseDownEvent {
			button: self.button,
			position: Self::position(at),
			modifiers: self.modifiers,
			click_count,
			first_mouse: false,
		})
	}

	fn up(&self, at: (f32, f32), click_count: usize) -> PlatformInput {
		PlatformInput::MouseUp(MouseUpEvent {
			button: self.button,
			position: Self::position(at),
			modifiers: self.modifiers,
			click_count,
		})
	}
}

impl From<Button> for MouseButton {
	fn from(button: Button) -> Self {
		match button {
			Button::Left => Self::Left,
			Button::Right => Self::Right,
		}
	}
}

impl From<Held> for Modifiers {
	fn from(held: Held) -> Self {
		Self { platform: held.command, shift: held.shift, alt: held.option, ..Self::default() }
	}
}

type Callback<Argument> = RefCell<Option<Box<dyn FnMut(Argument)>>>;

/// a window that nobody sees
struct Pane {
	handle: AnyWindowHandle,
	bounds: Cell<Bounds<Pixels>>,
	things: RefCell<Vec<Thing>>,
	wants_frame: Rc<Cell<bool>>,
	on_frame: Callback<RequestFrameOptions>,
	on_active: Callback<bool>,
	atlas: Arc<HeadlessAtlas>,
}

impl Pane {
	/// calls back without holding on to the callback, because the app may set another one or ask for more meanwhile
	fn call<Argument>(callback: &Callback<Argument>, call: impl FnOnce(&mut dyn FnMut(Argument))) {
		let taken = callback.borrow_mut().take();
		if let Some(mut taken) = taken {
			call(&mut *taken);
			callback.borrow_mut().get_or_insert(taken);
		}
	}
}

/// what gpui holds of such a window
struct PaneWindow {
	pane: Rc<Pane>,
	ground: Rc<Ground>,
	input_handler: Option<PlatformInputHandler>,
}

impl Drop for PaneWindow {
	fn drop(&mut self) {
		let mut panes = self.ground.panes.borrow_mut();
		panes.retain(|pane| !Rc::ptr_eq(pane, &self.pane));
	}
}

impl HasWindowHandle for PaneWindow {
	fn window_handle(&self) -> std::result::Result<WindowHandle<'_>, HandleError> {
		Err(HandleError::NotSupported)
	}
}

impl HasDisplayHandle for PaneWindow {
	fn display_handle(&self) -> std::result::Result<DisplayHandle<'_>, HandleError> {
		Err(HandleError::NotSupported)
	}
}

impl PlatformWindow for PaneWindow {
	fn bounds(&self) -> Bounds<Pixels> {
		self.pane.bounds.get()
	}

	fn is_maximized(&self) -> bool {
		false
	}

	fn window_bounds(&self) -> WindowBounds {
		WindowBounds::Windowed(self.bounds())
	}

	fn content_size(&self) -> Size<Pixels> {
		self.bounds().size
	}

	fn resize(&mut self, size: Size<Pixels>) {
		self.pane.bounds.set(Bounds::new(self.bounds().origin, size));
	}

	fn scale_factor(&self) -> f32 {
		1.
	}

	fn appearance(&self) -> WindowAppearance {
		WindowAppearance::Light
	}

	fn display(&self) -> Option<Rc<dyn PlatformDisplay>> {
		None
	}

	fn mouse_position(&self) -> Point<Pixels> {
		Point::default()
	}

	fn modifiers(&self) -> Modifiers {
		Modifiers::default()
	}

	fn capslock(&self) -> Capslock {
		Capslock::default()
	}

	fn set_input_handler(&mut self, input_handler: PlatformInputHandler) {
		self.input_handler = Some(input_handler);
	}

	fn take_input_handler(&mut self) -> Option<PlatformInputHandler> {
		self.input_handler.take()
	}

	fn prompt(&self, _: PromptLevel, _: &str, _: Option<&str>, _: &[PromptButton]) -> Option<oneshot::Receiver<usize>> {
		None
	}

	fn activate(&self) {
		let mut panes = self.ground.panes.borrow_mut();
		panes.retain(|pane| !Rc::ptr_eq(pane, &self.pane));
		panes.push(Rc::clone(&self.pane));
	}

	fn is_active(&self) -> bool {
		true
	}

	fn visibility(&self) -> WindowVisibility {
		WindowVisibility::Visible
	}

	fn is_hovered(&self) -> bool {
		true
	}

	fn background_appearance(&self) -> WindowBackgroundAppearance {
		WindowBackgroundAppearance::Opaque
	}

	fn set_title(&mut self, _: &str) {}

	fn set_background_appearance(&self, _: WindowBackgroundAppearance) {}

	fn minimize(&self) {}

	fn zoom(&self) {}

	fn toggle_fullscreen(&self) {}

	fn is_fullscreen(&self) -> bool {
		false
	}

	fn frame_waker(&self) -> Option<Rc<dyn Fn()>> {
		let wants_frame = Rc::clone(&self.pane.wants_frame);
		Some(Rc::new(move || wants_frame.set(true)))
	}

	fn schedule_frame(&self) {
		self.pane.wants_frame.set(true);
	}

	fn on_request_frame(&self, callback: Box<dyn FnMut(RequestFrameOptions)>) {
		self.pane.on_frame.replace(Some(callback));
	}

	fn on_input(&self, _: Box<dyn FnMut(PlatformInput) -> DispatchEventResult>) {}

	fn on_active_status_change(&self, callback: Box<dyn FnMut(bool)>) {
		self.pane.on_active.replace(Some(callback));
	}

	fn on_visibility_change(&self, _: Box<dyn FnMut(WindowVisibility)>) {}

	fn on_hover_status_change(&self, _: Box<dyn FnMut(bool)>) {}

	fn on_resize(&self, _: Box<dyn FnMut(Size<Pixels>, f32)>) {}

	fn on_moved(&self, _: Box<dyn FnMut()>) {}

	fn on_display_changed(&self, _: Box<dyn FnMut()>) {}

	fn on_should_close(&self, _: Box<dyn FnMut() -> bool>) {}

	fn on_hit_test_window_control(&self, _: Box<dyn FnMut() -> Option<WindowControlArea>>) {}

	fn on_close(&self, _: Box<dyn FnOnce()>) {}

	fn on_appearance_changed(&self, _: Box<dyn FnMut()>) {}

	fn draw(&self, _: &Scene) {}

	fn sprite_atlas(&self) -> Arc<dyn PlatformAtlas> {
		Arc::clone(&self.pane.atlas) as Arc<dyn PlatformAtlas>
	}

	fn is_subpixel_rendering_supported(&self) -> bool {
		false
	}

	fn gpu_specs(&self) -> Option<GpuSpecs> {
		None
	}

	fn update_ime_position(&self, _: Bounds<Pixels>) {}

	/// a screen reader connects at once, which is what makes the app describe its windows
	fn a11y_init(&self, callbacks: A11yCallbacks) {
		(callbacks.activation)();
	}

	fn a11y_tree_update(&self, tree: TreeUpdate) {
		let size = self.bounds().size;
		let things = Screen::things(tree, (size.width.into(), size.height.into()));
		self.pane.things.replace(things);
	}
}

impl Platform for Stage {
	fn platform_info(&self) -> PlatformInfo {
		self.0.mac.platform_info()
	}

	fn background_executor(&self) -> BackgroundExecutor {
		BackgroundExecutor::new(Arc::clone(&self.0.dispatcher) as _)
	}

	fn foreground_executor(&self) -> ForegroundExecutor {
		ForegroundExecutor::new(Arc::clone(&self.0.dispatcher) as _)
	}

	fn text_system(&self) -> Arc<dyn PlatformTextSystem> {
		self.0.mac.text_system()
	}

	fn run(&self, launch: Box<dyn FnOnce()>) {
		launch();
		if let Err(error) = self.serve() {
			eprintln!("the parent can't be understood: {error}");
		}
		if let Some(quitting) = self.0.quitting.borrow_mut().as_mut() {
			quitting();
		}
	}

	fn quit(&self) {
		self.0.is_over.set(true);
	}

	fn restart(&self, _: Option<PathBuf>, _: Vec<OsString>) {}

	fn activate(&self, _: bool) {}

	fn hide(&self) {}

	fn hide_other_apps(&self) {}

	fn unhide_other_apps(&self) {}

	fn displays(&self) -> Vec<Rc<dyn PlatformDisplay>> {
		Vec::new()
	}

	fn primary_display(&self) -> Option<Rc<dyn PlatformDisplay>> {
		None
	}

	fn on_displays_changed(&self, _: Box<dyn FnMut()>) {}

	fn active_window(&self) -> Option<AnyWindowHandle> {
		self.front().map(|pane| pane.handle)
	}

	fn open_window(&self, handle: AnyWindowHandle, options: WindowParams) -> Result<Box<dyn PlatformWindow>> {
		let mut bounds = options.bounds;
		if !options.is_resizable {
			// nobody scrolls in here, so a window that keeps its size has room for everything in it
			bounds.size.height = px(2400.);
		}
		let pane = Rc::new(Pane {
			handle,
			bounds: Cell::new(bounds),
			things: RefCell::default(),
			wants_frame: Rc::new(Cell::new(true)),
			on_frame: RefCell::default(),
			on_active: RefCell::default(),
			atlas: Arc::default(),
		});
		self.0.panes.borrow_mut().push(Rc::clone(&pane));
		Ok(Box::new(PaneWindow { pane, ground: Rc::clone(&self.0), input_handler: None }))
	}

	fn window_appearance(&self) -> WindowAppearance {
		WindowAppearance::Light
	}

	fn open_url(&self, _: &str) {}

	fn on_open_urls(&self, _: Box<dyn FnMut(Vec<String>)>) {}

	fn register_url_scheme(&self, _: &str) -> Task<Result<()>> {
		Task::ready(Ok(()))
	}

	fn prompt_for_paths(&self, _: PathPromptOptions) -> oneshot::Receiver<Result<Option<Vec<PathBuf>>>> {
		let (answer, answered) = oneshot::channel();
		// nobody waits for the answer when the window is gone
		answer.send(Ok(self.0.picked.take().map(|folder| vec![folder]))).ok();
		answered
	}

	fn prompt_for_new_path(&self, _: &Path, _: Option<&str>) -> oneshot::Receiver<Result<Option<PathBuf>>> {
		let (answer, answered) = oneshot::channel();
		answer.send(Ok(self.0.picked.take())).ok();
		answered
	}

	fn can_select_mixed_files_and_dirs(&self) -> bool {
		true
	}

	fn reveal_path(&self, _: &Path) {}

	fn open_with_system(&self, _: &Path) {}

	fn on_quit(&self, callback: Box<dyn FnMut() -> bool>) {
		self.0.quitting.replace(Some(callback));
	}

	fn on_reopen(&self, _: Box<dyn FnMut()>) {}

	fn on_system_sleep(&self, _: Box<dyn FnMut()>) {}

	fn on_system_wake(&self, _: Box<dyn FnMut()>) {}

	fn set_menus(&self, menus: Vec<Menu>, _: &Keymap) {
		let menus = menus.into_iter().map(Menu::owned).collect();
		self.0.menus.replace(menus);
	}

	fn set_dock_menu(&self, _: Vec<MenuItem>, _: &Keymap) {}

	fn on_app_menu_action(&self, _: Box<dyn FnMut(&dyn Action)>) {}

	fn on_will_open_app_menu(&self, _: Box<dyn FnMut()>) {}

	fn on_validate_app_menu_command(&self, _: Box<dyn FnMut(&dyn Action) -> bool>) {}

	fn thermal_state(&self) -> ThermalState {
		ThermalState::Nominal
	}

	fn on_thermal_state_change(&self, _: Box<dyn FnMut()>) {}

	fn prevent_idle_sleep(&self, _: &str) -> Task<Result<ActivityGuard>> {
		Task::ready(Ok(ActivityGuard::noop()))
	}

	fn app_path(&self) -> Result<PathBuf> {
		Err(anyhow!("the app of a test has no bundle"))
	}

	fn path_for_auxiliary_executable(&self, _: &str) -> Result<PathBuf> {
		Err(anyhow!("the app of a test has no bundle"))
	}

	fn set_cursor_style(&self, _: CursorStyle) {}

	fn hide_cursor_until_mouse_moves(&self) {}

	fn is_cursor_visible(&self) -> bool {
		true
	}

	fn should_auto_hide_scrollbars(&self) -> bool {
		true
	}

	fn read_from_clipboard(&self) -> Option<ClipboardItem> {
		self.0.clipboard.borrow().clone()
	}

	fn write_to_clipboard(&self, item: ClipboardItem) {
		self.0.clipboard.replace(Some(item));
	}

	fn read_from_find_pasteboard(&self) -> Option<ClipboardItem> {
		None
	}

	fn write_to_find_pasteboard(&self, _: ClipboardItem) {}

	fn write_credentials(&self, _: &str, _: &str, _: &[u8]) -> Task<Result<()>> {
		Task::ready(Err(anyhow!("a test has no keychain")))
	}

	fn read_credentials(&self, _: &str) -> Task<Result<Option<(String, Vec<u8>)>>> {
		Task::ready(Ok(None))
	}

	fn delete_credentials(&self, _: &str) -> Task<Result<()>> {
		Task::ready(Err(anyhow!("a test has no keychain")))
	}

	fn keyboard_layout(&self) -> Box<dyn PlatformKeyboardLayout> {
		self.0.mac.keyboard_layout()
	}

	fn keyboard_mapper(&self) -> Rc<dyn PlatformKeyboardMapper> {
		Rc::new(DummyKeyboardMapper)
	}

	fn on_keyboard_layout_change(&self, _: Box<dyn FnMut()>) {}
}
