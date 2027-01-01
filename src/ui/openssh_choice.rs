use {
	super::{
		off::Off, own_settings::OwnSettingsChanged, preferences::Preferences, repositories::FolderPicker,
		setting_changes::AtHome,
	},
	crate::{
		command::{BinaryError, OpenSshVersion, Runner},
		git::{OwnPrograms, Signing},
		settings::Settings,
		vcs::Failure,
	},
	gpui::{
		AppContext, Context, IntoElement, ParentElement, Render, SharedString, Styled, Task, WeakEntity, Window, div,
		prelude::*,
	},
	gpui_component::{ActiveTheme, Sizable, button::Button, radio::Radio, v_flex},
	std::path::{Path, PathBuf},
};

/// an openssh on this mac, as it answered to the question for its version
struct Installed {
	folder: PathBuf,
	/// in front of its version, and nothing for one that i put somewhere myself
	whose: &'static str,
	version: Result<OpenSshVersion, BinaryError>,
}

impl Installed {
	/// each one that is there, and the chosen one also where it is gone
	async fn all(runner: &Runner) -> Vec<Self> {
		let mut folders = runner.openssh_candidates();
		let chosen = runner.openssh();
		folders.extend(chosen.filter(|chosen| !folders.contains(chosen)));
		let mut installed = Vec::new();
		for folder in folders {
			let version = runner.openssh_version(&folder).await;
			installed.push(Self { whose: Self::whose(&folder), folder, version });
		}
		installed
	}

	/// whose it is, where homebrew keeps everything of its own in a folder of this name
	fn whose(folder: &Path) -> &'static str {
		let program = folder.join("ssh").canonicalize().unwrap_or_default();
		let is_homebrews = program.components().any(|part| part.as_os_str() == "Cellar");
		if folder == Path::new(Runner::APPLE_OPENSSH) {
			"Apple's "
		} else if is_homebrews {
			"Homebrew's "
		} else {
			""
		}
	}
}

/// which openssh logs in, signs and checks signatures, for every repository
pub struct OpenSshChoice {
	/// not held, because the window holds this, and the two would keep each other after it closed
	preferences: WeakEntity<Preferences>,
	signing: Option<Signing>,
	installed: Vec<Installed>,
	/// what my own config names, and git uses whatever is chosen here
	programs: OwnPrograms,
	failure: Option<SharedString>,
	reading: Option<Task<()>>,
	choosing: Option<Task<()>>,
}

impl OpenSshChoice {
	/// what is said wherever a command of my own config wins over what is chosen
	pub const LOGS_IN_ITSELF: &'static str =
		"Your global Git settings have a custom SSH command (core.sshCommand), and Git uses that one";
	/// what the choice reaches: git finds this openssh through scripts of the app, which nothing else looks for
	const ONLY_GOOEY: &'static str = "Gooey logs in, signs and checks signatures with this OpenSSH, starting with the next command. This only affects Gooey, nothing else on your Mac";

	pub fn new(preferences: &WeakEntity<Preferences>, signing: Option<Signing>, cx: &mut Context<Self>) -> Self {
		cx.observe_global::<OwnSettingsChanged>(Self::read).detach();
		let mut choice = Self {
			preferences: preferences.clone(),
			signing,
			installed: Vec::new(),
			programs: OwnPrograms::default(),
			failure: None,
			reading: None,
			choosing: None,
		};
		choice.read(cx);
		choice
	}

	/// homebrew can install one or take it away at any time
	pub fn read(&mut self, cx: &mut Context<Self>) {
		let Some(signing) = self.signing.clone() else {
			return;
		};
		let found = cx.background_spawn(async move {
			let programs = signing.own_programs().await.unwrap_or_default();
			(Installed::all(&signing.runner).await, programs)
		});
		self.reading = Some(cx.spawn(async move |this, cx| {
			let (installed, programs) = found.await;
			// the tab may be closed by now
			this
				.update(cx, |this, cx| {
					(this.installed, this.programs) = (installed, programs);
					cx.notify();
				})
				.ok();
		}));
	}

	/// uses the openssh of a folder from now on, once it said that it is one
	fn choose(&mut self, folder: PathBuf, cx: &mut Context<Self>) {
		let Some(signing) = self.signing.clone() else {
			return;
		};
		let chosen = folder.clone();
		let choosing = cx.background_spawn(async move {
			let version = signing.runner.openssh_version(&chosen).await;
			version.map_err(|error| error.to_string())?;
			let before = signing.runner.openssh();
			signing.runner.use_openssh(Some(chosen)).map_err(|error| {
				// the app would go on with the new one, which git was never told of
				signing.runner.use_openssh(before).ok();
				Failure::FileUnwritable(error.kind()).to_string()
			})
		});
		self.choosing = Some(cx.spawn(async move |this, cx| {
			let chosen = choosing.await;
			this
				.update(cx, |this, cx| {
					let is_chosen = chosen.is_ok();
					this.failure =
						chosen.err().map(|reason| SharedString::from(format!("Didn't switch to {}. {reason}", folder.display())));
					if is_chosen {
						let change = |settings: &mut Settings| settings.openssh = Some(folder);
						this.preferences.update(cx, |preferences, cx| preferences.change(change, cx)).ok();
						// the keys and what can be made of them are asked of the new one
						cx.set_global(OwnSettingsChanged);
					}
					cx.notify();
				})
				.ok();
		}));
	}

	/// one openssh with its version below it, or with what is wrong with it, as the tab about git shows each git
	fn row(&self, installed: &Installed, is_chosen: bool, cx: &Context<Self>) -> impl IntoElement + use<> {
		let said = match &installed.version {
			Ok(version) => Ok(format!("{}{version}", installed.whose)),
			Err(error) if is_chosen => {
				Err(format!("{error}. Git can't log in or sign with SSH until you choose another one here"))
			}
			Err(error) => Err(error.to_string()),
		};
		let folder = installed.folder.clone();
		let shown = SharedString::from(folder.to_string_lossy().into_owned());
		let selector = shown.clone();
		let radio = Radio::new(SharedString::from(format!("openssh {shown}")))
			.accessibility_label(shown.clone())
			.checked(is_chosen)
			.off(said.is_err())
			.on_click(cx.listener(move |this, _: &bool, _, cx| this.choose(folder.clone(), cx)))
			.debug_selector(move || format!("openssh {selector}"))
			.child(Preferences::program(shown, said, cx));
		Preferences::beside_radio(radio)
	}

	/// what my own config names instead, which wins over the choice here
	fn overruled(&self) -> impl Iterator<Item = String> {
		let logs_in = self.programs.logs_in.then(|| String::from(Self::LOGS_IN_ITSELF));
		let signs = self.programs.ssh_keygen.as_ref().map(|program| {
			format!(
				"Your global Git settings name {} for signing and checking signatures (gpg.ssh.program), and Git uses that instead",
				AtHome(program)
			)
		});
		logs_in.into_iter().chain(signs)
	}
}

impl Render for OpenSshChoice {
	fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
		let chosen = self.signing.as_ref().and_then(|signing| signing.runner.openssh());
		// without a choice it is the first one that is found, which stands in front here too
		let first = self.installed.first().map(|first| first.folder.clone());
		let chosen = chosen.or(first);
		let rows = self.installed.iter().map(|installed| {
			let is_chosen = chosen.as_ref() == Some(&installed.folder);
			self.row(installed, is_chosen, cx)
		});
		let rows = rows.collect::<Vec<_>>();
		let theme = cx.theme();
		let refused = self.failure.clone().map(|failure| {
			let refused = div().text_color(theme.danger).child(failure);
			refused.debug_selector(|| String::from("refused openssh"))
		});
		let said = self.overruled().chain([String::from(Self::ONLY_GOOEY)]);
		let said = said.map(|words| {
			let named = words.clone();
			div().debug_selector(move || named).text_color(theme.muted_foreground).child(words)
		});
		let view = cx.entity().downgrade();
		let other =
			Button::new("choose-other-openssh").label("Choose Other\u{2026}").small().on_click(move |_, window, cx| {
				let view = view.clone();
				FolderPicker::ask("Choose", window, cx, move |folder, _, cx| {
					view.update(cx, |view, cx| view.choose(folder, cx)).ok();
				})
			});
		v_flex().items_start().gap_3().children(rows).children(refused).child(other).children(said)
	}
}

#[cfg(test)]
mod tests {
	use {
		super::OpenSshChoice,
		crate::{
			sandbox::Sandbox,
			settings::Settings,
			ui::{Gooey, preferences::Preferences},
		},
		gpui::{AppContext, Entity, TestAppContext, VisualTestContext},
		gpui_component::Root,
		std::{fs, path::Path},
	};

	impl OpenSshChoice {
		fn in_window(
			sandbox: &Sandbox,
			app: &mut TestAppContext,
		) -> (Entity<Self>, Entity<Preferences>, VisualTestContext) {
			let gooey = Gooey::sandboxed(sandbox);
			let file = gooey.settings_file.clone().expect("settings");
			app.update(|cx| {
				gpui_component::init(cx);
				cx.set_global(file);
			});
			let mut views = None;
			let (_, cx) = app.add_window_view(|window, cx| {
				let preferences = Preferences::new(gooey, window, cx);
				let signing = preferences.read(cx).signing();
				let choice = cx.new(|cx| Self::new(&preferences.downgrade(), signing, cx));
				views = Some((choice.clone(), preferences));
				Root::new(choice, window, cx)
			});
			let (choice, preferences) = views.expect("the views");
			let mut cx = cx.clone();
			Self::listed(&choice, &mut cx);
			(choice, preferences, cx)
		}

		fn listed(choice: &Entity<Self>, cx: &mut VisualTestContext) {
			Preferences::until(cx, |cx| choice.read_with(cx, |choice, _| choice.is_listed()));
		}

		/// whether the rows are there, which push everything below them down when they come
		pub(in crate::ui) fn is_listed(&self) -> bool {
			!self.installed.is_empty()
		}

		/// whether the one in this folder is listed, and answers with a version
		fn works(&self, folder: &Path) -> Option<bool> {
			let mut installed = self.installed.iter();
			let found = installed.find(|installed| installed.folder == folder)?;
			Some(found.version.is_ok())
		}
	}

	#[test]
	fn render_test_choice_says_that_it_reaches_gooey_and_nothing_else() {
		let sandbox = Sandbox::new();
		let mut app = TestAppContext::single();
		let (_choice, _preferences, mut cx) = OpenSshChoice::in_window(&sandbox, &mut app);
		cx.update(|window, _| window.refresh());
		cx.run_until_parked();
		let said = "Gooey logs in, signs and checks signatures with this OpenSSH, starting with the next command. This only affects Gooey, nothing else on your Mac";
		assert!(cx.debug_bounds(said).is_some());
	}

	#[test]
	fn choose_test_folder_with_openssh_is_used_and_saved_and_any_other_one_changes_nothing() {
		let sandbox = Sandbox::new();
		let other = sandbox.openssh("other", "echo 'OpenSSH_10.6p1, x' >&2", None);
		let mut app = TestAppContext::single();
		let (choice, _preferences, mut cx) = OpenSshChoice::in_window(&sandbox, &mut app);
		let saved = |cx: &mut VisualTestContext| cx.update(|_, cx| Settings::current(cx).openssh);
		// before a choice it is the one that git finds by itself
		assert_eq!((sandbox.runner().openssh(), saved(&mut cx)), (None, None));
		let nothing = sandbox.root().to_path_buf();
		choice.update(&mut cx, |choice, cx| choice.choose(nothing, cx));
		Preferences::until(&mut cx, |cx| choice.read_with(cx, |choice, _| choice.failure.is_some()));
		assert_eq!((sandbox.runner().openssh(), saved(&mut cx)), (None, None));
		choice.update(&mut cx, |choice, cx| choice.choose(other.clone(), cx));
		Preferences::until(&mut cx, |cx| saved(cx).is_some());
		assert_eq!(saved(&mut cx), Some(other.clone()));
		assert_eq!(sandbox.runner().openssh(), Some(other.clone()));
		Preferences::until(&mut cx, |cx| choice.read_with(cx, |choice, _| choice.works(&other) == Some(true)));
		assert!(choice.read_with(&cx, |choice, _| choice.failure.is_none()));
	}

	#[test]
	fn choose_test_folder_that_git_can_not_be_told_of_leaves_the_old_choice() {
		let sandbox = Sandbox::new();
		let [old, new] = ["old", "new"].map(|name| sandbox.openssh(name, "echo 'OpenSSH_10.6p1, x' >&2", None));
		let mut app = TestAppContext::single();
		let (choice, _preferences, mut cx) = OpenSshChoice::in_window(&sandbox, &mut app);
		let runner = sandbox.runner();
		let scripts = sandbox.root().join("openssh");
		for before in [None, Some(old)] {
			if before.is_some() {
				fs::remove_file(&scripts).expect("removed");
				runner.use_openssh(before.clone()).expect("chosen");
				fs::remove_dir_all(&scripts).expect("removed");
			}
			// where the folder should be is a file
			fs::write(&scripts, "").expect("written");
			choice.update(&mut cx, |choice, cx| {
				choice.failure = None;
				choice.choose(new.clone(), cx)
			});
			Preferences::until(&mut cx, |cx| choice.read_with(cx, |choice, _| choice.failure.is_some()));
			assert_eq!(runner.openssh(), before);
			assert_eq!(cx.update(|_, cx| Settings::current(cx).openssh), None);
		}
	}

	#[test]
	fn read_test_chosen_one_that_is_gone_stays_listed_and_apples_is_there_to_go_back_to() {
		let sandbox = Sandbox::new();
		let brewed = sandbox.openssh("brewed", "echo 'OpenSSH_10.6p1, x' >&2", None);
		sandbox.runner().use_openssh(Some(brewed.clone())).expect("chosen");
		fs::remove_dir_all(&brewed).expect("removed");
		let mut app = TestAppContext::single();
		let (choice, _preferences, cx) = OpenSshChoice::in_window(&sandbox, &mut app);
		choice.read_with(&cx, |choice, _| {
			assert_eq!(choice.works(&brewed), Some(false));
			assert_eq!(choice.works(Path::new("/usr/bin")), Some(true));
		});
		assert_eq!(sandbox.runner().openssh(), Some(brewed));
	}

	#[test]
	fn overruled_test_programs_of_my_own_config_are_named_and_those_of_a_repository_are_not() {
		let sandbox = Sandbox::new();
		let overruled = || {
			let mut app = TestAppContext::single();
			let (choice, _preferences, cx) = OpenSshChoice::in_window(&sandbox, &mut app);
			choice.read_with(&cx, |choice, _| choice.overruled().collect::<Vec<_>>())
		};
		sandbox.git(sandbox.root(), &["init", "--quiet"]);
		sandbox.set(sandbox.root(), "core.sshCommand", "evil");
		sandbox.set(sandbox.root(), "gpg.ssh.program", "/evil");
		assert_eq!(overruled(), [""; 0]);
		sandbox.configured_for_me("core.sshCommand", "ssh -v");
		sandbox.configured_for_me("gpg.ssh.program", "/my/keygen");
		let [logs_in, signs] = &overruled()[..] else {
			panic!("both are said");
		};
		assert!(logs_in.contains("core.sshCommand"), "{logs_in}");
		assert!(signs.contains("/my/keygen"), "{signs}");
	}
}
