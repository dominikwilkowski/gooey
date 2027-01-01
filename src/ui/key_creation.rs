use {
	super::{copied::CopiedLine, off::Off, open_menu::DropdownMenu, preferences::Preferences},
	crate::{
		git::{NewKey, Signing},
		vcs::Failure,
	},
	gpui::{
		App, AppContext, Context, Entity, EventEmitter, IntoElement, ParentElement, Render, SharedString, Styled, Task,
		Text, Window, div, prelude::*,
	},
	gpui_component::{
		ActiveTheme, Sizable,
		button::{Button, ButtonVariants},
		h_flex,
		input::{Input, InputEvent, InputState},
		menu::PopupMenuItem,
	},
	std::{path::PathBuf, time::Duration},
};

/// the new key is there, or nobody wants one any more
pub struct Ended;

/// makes a key for signing: the app only writes the command down and hands it to a terminal, where openssh asks for
/// the passphrase, and looks by itself whether the key is there
pub struct KeyCreation {
	signing: Signing,
	/// what the installed openssh can make, and nothing until it was asked
	kinds: Option<Result<Vec<String>, Failure>>,
	kind: usize,
	name: Entity<InputState>,
	comment: Entity<InputState>,
	/// the last file that was seen to be free, so that a key which appears there is the new one
	free: Option<PathBuf>,
	is_taken: bool,
	failure: Option<Failure>,
	_asking: Task<()>,
	watching: Task<()>,
}

impl EventEmitter<Ended> for KeyCreation {}

impl KeyCreation {
	/// a name that says what the key is for, because what kind it is can change
	const NAME: &'static str = "id_signing";
	const LOOKS: Duration = Duration::from_secs(1);
	/// the kinds that are chosen before i choose, the best one first
	const WANTED: [&'static str; 2] = ["ssh-mldsa87-p384", "ecdsa-sha2-nistp384"];
	/// the kind that is only ever my own choice, wherever openssh lists it
	const UNWANTED: &'static str = "ssh-mldsa44-ed25519";

	pub fn new(signing: Signing, comment: String, window: &mut Window, cx: &mut App) -> Entity<Self> {
		cx.new(|cx| {
			let name = cx.new(|cx| InputState::new(window, cx).default_value(Self::NAME));
			let comment = cx.new(|cx| InputState::new(window, cx).default_value(comment));
			for field in [&name, &comment] {
				cx.subscribe(field, |this: &mut Self, _, event, cx| {
					if let InputEvent::Change = event {
						this.failure = None;
						this.watch(cx);
						cx.notify();
					}
				})
				.detach();
			}
			name.update(cx, |name, cx| name.focus(window, cx));
			let asked = signing.clone();
			let kinds = cx.background_spawn(async move { asked.key_types().await });
			let asking = cx.spawn(async move |this, cx| {
				let kinds = kinds.await;
				// the tab may be closed by now
				this
					.update(cx, |this: &mut Self, cx| {
						this.kinds = Some(kinds);
						let place = |wanted: &&str| this.kinds().iter().position(|kind| kind == wanted);
						let wanted = Self::WANTED.iter().find_map(place);
						let mut kinds = this.kinds().iter();
						let other = || kinds.position(|kind| kind != Self::UNWANTED);
						this.kind = wanted.or_else(other).unwrap_or_default();
						this.watch(cx);
						cx.notify();
					})
					.ok();
			});
			Self {
				signing,
				kinds: None,
				kind: 0,
				name,
				comment,
				free: None,
				is_taken: false,
				failure: None,
				_asking: asking,
				watching: Task::ready(()),
			}
		})
	}

	fn kinds(&self) -> &[String] {
		match &self.kinds {
			Some(Ok(kinds)) => kinds,
			_ => &[],
		}
	}

	/// what the fields say, and nothing where they name no file
	fn key(&self, cx: &App) -> Option<NewKey> {
		let folder = self.signing.keys_folder()?;
		let kind = self.kinds().get(self.kind)?;
		let (name, comment) = (self.name.read(cx).value(), self.comment.read(cx).value());
		let key = NewKey::named(&folder, name.trim(), kind, comment.trim())?;
		Some(key.made_in(self.signing.runner.openssh().as_deref()))
	}

	/// looks again and again whether the file is taken, and is done once a key stands where there was none
	/// the terminal can be anywhere by then, so nothing else says that openssh has finished
	fn watch(&mut self, cx: &mut Context<Self>) {
		let Some(key) = self.key(cx) else {
			self.is_taken = false;
			self.watching = Task::ready(());
			return;
		};
		self.watching = cx.spawn(async move |this, cx| {
			loop {
				let looked = key.clone();
				let look = async move { (looked.is_taken(), looked.public_half().exists()) };
				let (is_taken, is_made) = cx.background_spawn(look).await;
				let seen = this.update(cx, |this, cx| {
					let was_free = this.free.as_ref() == Some(&key.file);
					if was_free && is_made {
						cx.emit(Ended);
					}
					if !is_taken {
						this.free = Some(key.file.clone());
					}
					// openssh writes the private half first
					let is_taken = is_taken && !was_free;
					if this.is_taken != is_taken {
						this.is_taken = is_taken;
						cx.notify();
					}
				});
				if seen.is_err() {
					return;
				}
				cx.background_executor().timer(Self::LOOKS).await;
			}
		});
	}

	fn open_in_terminal(&self, cx: &mut Context<Self>) {
		let Some(key) = self.key(cx).filter(|_| !self.is_taken) else {
			return;
		};
		let signing = self.signing.clone();
		let opening = cx.background_spawn(async move { signing.create_key(&key).await });
		cx.spawn(async move |this, cx| {
			let opened = opening.await;
			// the tab may be closed by now
			this
				.update(cx, |this, cx| {
					this.failure = opened.err();
					cx.notify();
				})
				.ok();
		})
		.detach();
	}

	fn kind_label(kind: &str) -> String {
		match Signing::is_in_hardware(kind) {
			true => format!("{kind} (needs a security key)"),
			false => String::from(kind),
		}
	}

	fn kind_menu(&self, cx: &Context<Self>) -> impl IntoElement + use<> {
		let kinds = self.kinds().to_vec();
		let chosen = kinds.get(self.kind).map(|kind| Self::kind_label(kind));
		let (at, this) = (self.kind, cx.entity());
		Button::new("kind")
			.debug_selector(|| String::from("kind"))
			.label(chosen.unwrap_or_default())
			.small()
			.outline()
			.dropdown_caret(true)
			.dropdown_menu(move |menu, _, _| {
				kinds.iter().enumerate().fold(menu, |menu, (place, kind)| {
					let this = this.clone();
					let item = PopupMenuItem::new(Self::kind_label(kind)).checked(place == at);
					menu.item(item.on_click(move |_, _, cx| {
						this.update(cx, |this, cx| {
							this.kind = place;
							this.watch(cx);
							cx.notify();
						})
					}))
				})
			})
	}
}

impl Render for KeyCreation {
	fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
		let theme = cx.theme();
		let key = self.key(cx);
		let command = key.as_ref().map(NewKey::to_string).unwrap_or_default();
		let command = SharedString::from(command);
		let notice = match (&self.failure, &self.kinds) {
			(Some(failure), _) | (None, Some(Err(failure))) => Some(failure.to_string()),
			_ if self.is_taken => {
				Some(String::from("There's already a file with this name, and Gooey won't overwrite it. Choose another name."))
			}
			(None, Some(Ok(_))) if key.is_none() => Some(String::from("Enter a plain file name, without a slash.")),
			_ => None,
		};
		let is_ready = key.is_some() && !self.is_taken;
		let open = Button::new("open-in-terminal")
			.debug_selector(|| String::from("open-in-terminal"))
			.label("Open in Terminal")
			.small()
			.primary()
			.off(!is_ready)
			.on_click(cx.listener(|this, _, _, cx| this.open_in_terminal(cx)));
		let cancel = Button::new("cancel-key").label("Cancel").small().on_click(cx.listener(|_, _, _, cx| cx.emit(Ended)));
		Preferences::form(
			|this, cx| this.open_in_terminal(cx),
			|_, cx| cx.emit(Ended),
			cx,
		)
			.gap_3()
			.text_sm()
			.child(Preferences::field("Type:", self.kind_menu(cx)))
			.child(Preferences::field(
				"File name:",
				Input::new(&self.name).aria_label("File name:").small(),
			))
			.child(Preferences::field(
				"Comment:",
				Input::new(&self.comment).aria_label("Comment:").small(),
			))
			.children(is_ready.then(|| CopiedLine::new("key", command)))
			.children(notice.map(|notice| {
				let notice = Text::new("notice".into(), notice.into());
				div().text_color(theme.danger).child(notice)
			}))
			.children(is_ready.then(|| {
				div().text_xs().text_color(theme.muted_foreground).child(
					"This command creates the key. Run it in Terminal and type a passphrase there, where Gooey never sees it. Gooey notices on its own once the key exists. You can also log in with this key.",
				)
			}))
			.child(h_flex().justify_end().gap_2().child(cancel).child(open))
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{Ended, KeyCreation},
		crate::{
			command::{Effect, Invocation, Program},
			git::{NewKey, Signing},
			sandbox::Sandbox,
			ui::{Gooey, preferences::Preferences},
		},
		gpui::{Entity, TestAppContext, VisualTestContext},
		gpui_component::Root,
		std::{cell::Cell, fs, rc::Rc, thread, time::Duration},
	};

	impl KeyCreation {
		fn in_window(sandbox: &Sandbox, app: &mut TestAppContext) -> (Entity<Self>, Rc<Cell<bool>>, VisualTestContext) {
			app.update(|cx| {
				gpui_component::init(cx);
				cx.bind_keys(Gooey::keys());
			});
			let ended = Rc::new(Cell::new(false));
			let seen = ended.clone();
			let mut creation = None;
			let (_, cx) = app.add_window_view(|window, cx| {
				let comment = String::from("me@example.invalid");
				let view = creation.insert(Self::new(sandbox.signing(), comment, window, cx));
				cx.subscribe(view, move |_, _, _: &Ended, _| seen.set(true)).detach();
				Root::new(view.clone(), window, cx)
			});
			let (creation, mut cx) = (creation.expect("a view"), cx.clone());
			Preferences::until(&mut cx, |cx| creation.read_with(cx, |creation, _| !creation.kinds().is_empty()));
			(creation, ended, cx)
		}

		/// waits until the file that the fields name was seen to be free or to be taken
		fn looked(creation: &Entity<Self>, cx: &mut VisualTestContext) {
			Preferences::until(cx, |cx| {
				creation.read_with(cx, |creation, cx| {
					let file = creation.key(cx).map(|key| key.file);
					creation.is_taken || creation.free == file
				})
			});
		}
	}

	#[test]
	fn watch_test_key_that_appears_ends_it_and_one_that_was_there_before_only_keeps_its_name() {
		let sandbox = Sandbox::new();
		let keys = sandbox.root().join("home/.ssh");
		let old = sandbox.key(&keys, "id_signing", "ed25519", "old");
		let before = fs::read(&old).expect("a key");
		let mut app = TestAppContext::single();
		let (creation, ended, mut cx) = KeyCreation::in_window(&sandbox, &mut app);
		KeyCreation::looked(&creation, &mut cx);
		assert!(creation.read_with(&cx, |creation, _| creation.is_taken));
		// nothing offers a command that would ask to write over it
		assert!(cx.debug_bounds("command key").is_none());
		cx.update(|window, cx| {
			let name = creation.read(cx).name.clone();
			name.update(cx, |name, cx| name.set_value("id_new", window, cx));
			creation.update(cx, |creation, cx| creation.watch(cx));
		});
		KeyCreation::looked(&creation, &mut cx);
		assert!(!creation.read_with(&cx, |creation, _| creation.is_taken));
		assert!(!ended.get());
		sandbox.key(&keys, "id_new", "ed25519", "new");
		Preferences::until(&mut cx, |cx| {
			cx.executor().advance_clock(KeyCreation::LOOKS);
			ended.get()
		});
		assert_eq!(fs::read(&old).expect("a key"), before);
	}

	#[test]
	fn render_test_fields_and_the_name_that_is_taken_are_told_to_a_screen_reader() {
		let sandbox = Sandbox::new();
		let keys = sandbox.root().join("home/.ssh");
		sandbox.key(&keys, "id_signing", "ed25519", "old");
		let mut app = TestAppContext::single();
		let (creation, _, mut cx) = KeyCreation::in_window(&sandbox, &mut app);
		KeyCreation::looked(&creation, &mut cx);
		let told = Preferences::told(&mut cx);
		for words in [
			"File name:",
			"Comment:",
			"There's already a file with this name, and Gooey won't overwrite it. Choose another name.",
		] {
			assert!(told.contains(words), "{words}: {told}");
		}
	}

	#[test]
	fn open_in_terminal_test_return_runs_the_command_and_does_nothing_while_the_name_is_taken() {
		let sandbox = Sandbox::new();
		let keys = sandbox.root().join("home/.ssh");
		sandbox.key(&keys, "id_signing", "ed25519", "old");
		let opened = sandbox.root().join("opened");
		sandbox.set_open(&format!("cp \"$3\" '{}'", opened.display()));
		let mut app = TestAppContext::single();
		let (creation, ended, mut cx) = KeyCreation::in_window(&sandbox, &mut app);
		KeyCreation::looked(&creation, &mut cx);
		let name = creation.read_with(&cx, |creation, _| creation.name.clone());
		cx.update(|window, cx| name.update(cx, |name, cx| name.focus(window, cx)));
		cx.simulate_keystrokes("enter");
		// long enough for a refusal to arrive, which would take the place of the words about the name
		thread::sleep(Duration::from_millis(200));
		cx.run_until_parked();
		assert!(creation.read_with(&cx, |creation, _| creation.failure.is_none()));
		// a menu that is open has the key for itself
		Preferences::click("kind", &mut cx);
		cx.simulate_keystrokes("escape");
		assert!(!ended.get());
		cx.update(|window, cx| name.update(cx, |name, cx| name.focus(window, cx)));
		cx.simulate_keystrokes("cmd-a");
		cx.simulate_input("id_new");
		Preferences::until(&mut cx, |cx| creation.read_with(cx, |creation, _| !creation.is_taken));
		cx.simulate_keystrokes("enter");
		// the file is there a moment before its content
		Preferences::until(&mut cx, |_| fs::read_to_string(&opened).is_ok_and(|command| command.contains("id_new")));
		assert!(!ended.get());
		cx.simulate_keystrokes("escape");
		assert!(ended.get());
	}

	#[test]
	fn new_test_best_kind_that_openssh_lists_is_chosen_and_the_command_uses_the_same_openssh() {
		for (listed, chosen) in [
			("ssh-ed25519 ssh-mldsa44-ed25519 ecdsa-sha2-nistp384 ssh-mldsa87-p384", "ssh-mldsa87-p384"),
			("ssh-mldsa44-ed25519 ssh-ed25519 ecdsa-sha2-nistp384", "ecdsa-sha2-nistp384"),
			("ssh-ed25519 ssh-mldsa44-ed25519", "ssh-ed25519"),
			("ssh-mldsa44-ed25519 ssh-ed25519", "ssh-ed25519"),
		] {
			let sandbox = Sandbox::new();
			let script = format!("printf '%s\\n' {listed}");
			let openssh = sandbox.openssh("chosen one", &script, None);
			sandbox.runner().use_openssh(Some(openssh.clone())).expect("chosen");
			let mut app = TestAppContext::single();
			let (creation, _, cx) = KeyCreation::in_window(&sandbox, &mut app);
			let command = creation.read_with(&cx, |creation, cx| creation.key(cx).expect("a key").to_string());
			let start = format!("'{}' -t {chosen} ", openssh.join("ssh-keygen").display());
			assert!(command.starts_with(&start), "{command}");
		}
	}

	#[test]
	fn kinds_test_every_kind_that_is_offered_and_needs_no_device_makes_a_key_with_the_command() {
		let sandbox = Sandbox::new();
		let folder = sandbox.root().join("home/.ssh");
		fs::create_dir_all(&folder).expect("a folder");
		sandbox.set_open("sed 's/ssh-keygen/ssh-keygen -q -N \"\"/' \"$3\" | sh");
		let mut app = TestAppContext::single();
		let (creation, _, cx) = KeyCreation::in_window(&sandbox, &mut app);
		let mut kinds = creation.read_with(&cx, |creation, _| creation.kinds().to_vec());
		// the first one is what openssh itself makes without being told a kind
		let options = ["-q", "-N", ""];
		let make = Invocation::tool(Program::SshKeygen, Effect::Writes, &folder, &options);
		assert!(sandbox.run(make.option("-f", "untold")).succeeded());
		let untold = sandbox.key_text(&folder.join("untold.pub"));
		assert_eq!(kinds.first().map(String::as_str), Some(untold.key_type()));
		kinds.retain(|kind| !Signing::is_in_hardware(kind));
		for (number, kind) in kinds.iter().enumerate() {
			let name = format!("id {number}");
			let key = NewKey::named(&folder, &name, kind, "").expect("a key");
			let made = smol::block_on(sandbox.signing().create_key(&key));
			assert_eq!((kind, made), (kind, Ok(())));
			assert_eq!(sandbox.key_text(&key.public_half()).key_type(), kind);
		}
	}
}
