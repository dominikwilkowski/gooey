use {
	super::{
		copied::CopiedLine, off::Off, open_menu::DropdownMenu, preferences::Preferences, repositories::FolderPicker,
	},
	crate::{
		command::{BinaryError, LogError, Release, RunError, Runner},
		jj,
		settings::Settings,
		vcs::{Failure, Tool},
	},
	gpui::{
		AnyElement, App, AppContext, Context, Entity, IntoElement, ParentElement, Render, SharedString, Styled, Task, Text,
		WeakEntity, Window, div, prelude::*,
	},
	gpui_component::{
		ActiveTheme, Sizable, button::Button, checkbox::Checkbox, h_flex, menu::PopupMenuItem, radio::Radio, v_flex,
	},
	std::{
		io::ErrorKind,
		mem,
		path::{Path, PathBuf},
		sync::Arc,
	},
};

/// a git or a jj on this mac with its answer to the question for its version, and nothing until it gave one
struct Installed {
	path: PathBuf,
	version: Option<Result<Release, BinaryError>>,
}

/// the tab where i choose which git runs, and the one where i choose which jj does
pub struct ToolPreferences {
	/// not held, because the window holds this tab, and the two would keep each other after it closed
	preferences: WeakEntity<Preferences>,
	tool: Tool,
	/// nothing runs without the log that every command goes into
	runner: Result<Arc<Runner>, LogError>,
	installed: Vec<Installed>,
	/// the one that was turned down last, and why
	refused: Option<(PathBuf, BinaryError)>,
	/// each one that is asked for its version, which ends when the tab closes
	asking: Vec<Task<()>>,
	/// the newest choice, which takes the place of one that is still being checked
	choosing: Option<Task<()>>,
	/// how large a new file may be in jj, in its own words, and nothing until it said so
	new_files: Option<Result<String, Failure>>,
	asking_jj: Option<Task<()>>,
}

impl ToolPreferences {
	const SAVES: &'static str =
		"Your edited files go into the current change as soon as they change. Turn it off to do that yourself with Refresh";

	const NEW_FILES: &'static str = "Larger new files stay out of your change until you track them. This is jj's own setting, so it counts in Terminal too";
	/// the sizes to choose from, as jj takes them
	const SIZES: [&'static str; 5] = ["1MiB", "5MiB", "10MiB", "50MiB", "100MiB"];

	/// what the choice reaches, because nothing in these tabs writes a setting of git or of jj
	fn reach(&self) -> &'static str {
		match self.tool {
			Tool::Git => {
				"Gooey uses this Git for every repository, starting with the next command. This only affects Gooey, nothing else on your Mac"
			}
			Tool::Jj => "You only need jj for repositories that use it. It fetches and pushes with the Git from the Git tab",
		}
	}

	pub fn open(
		preferences: &Entity<Preferences>,
		tool: Tool,
		runner: Result<Arc<Runner>, LogError>,
		window: &mut Window,
		cx: &mut App,
	) -> Entity<Self> {
		cx.new(|cx| {
			// one of them can have been taken away or put back meanwhile
			cx.observe_window_activation(window, |this: &mut Self, window, cx| {
				if window.is_window_active() {
					this.look(cx);
				}
			})
			.detach();
			let mut tab = Self {
				preferences: preferences.downgrade(),
				tool,
				runner,
				installed: Vec::new(),
				refused: None,
				asking: Vec::new(),
				choosing: None,
				new_files: None,
				asking_jj: None,
			};
			tab.look(cx);
			tab
		})
	}

	/// lists every one on this mac and the one that is used, also where that is gone, and asks each for its version
	fn look(&mut self, cx: &mut Context<Self>) {
		let Ok(runner) = self.runner.clone() else {
			return;
		};
		if self.tool == Tool::Jj {
			self.ask_jj(None, cx);
		}
		let (tool, looking) = (self.tool, Arc::clone(&runner));
		let found = cx.background_spawn(async move { looking.candidates(tool) });
		self.asking = vec![cx.spawn(async move |this, cx| {
			let mut found = found.await;
			// the tab may be closed by now
			this
				.update(cx, |this, cx| {
					// asked for only now, because another one can have been chosen while the disk was looked through
					let used = runner.used(tool);
					// a bare name is what is left where none was found at all
					if used.is_absolute() && !found.contains(&used) {
						found.push(used);
					}
					let known = mem::take(&mut this.installed);
					for path in found {
						// what it said last stays in sight until it answers again
						let said = known.iter().find(|installed| installed.path == path);
						this.list(path, said.and_then(|said| said.version), cx);
					}
					cx.notify();
				})
				.ok();
		})];
	}

	/// writes another size for new files where one was chosen, and asks jj which one counts now
	fn ask_jj(&mut self, size: Option<&'static str>, cx: &mut Context<Self>) {
		let Some(runner) = self.runner.clone().ok().filter(|runner| runner.used(Tool::Jj).is_absolute()) else {
			return;
		};
		let asked = cx.background_spawn(async move {
			if let Some(size) = size {
				jj::Repository::set_new_file_size(&runner, size).await?;
			}
			jj::Repository::new_file_size(&runner).await
		});
		self.asking_jj = Some(cx.spawn(async move |this, cx| {
			let size = asked.await;
			// the tab may be closed by now
			this
				.update(cx, |this, cx| {
					this.new_files = Some(size);
					cx.notify();
				})
				.ok();
		}));
	}

	/// a size in words, where one that is not on the list stays as jj has it
	fn size(size: &str) -> String {
		match size.strip_suffix("MiB") {
			_ if size == "0" => String::from("Any Size"),
			Some(count) => format!("Up to {count} MB"),
			None => format!("Up to {size}"),
		}
	}

	/// the sizes to choose from, with the one that counts now among them
	fn sizes(&self, cx: &Context<Self>) -> Option<AnyElement> {
		let now = match self.new_files.as_ref()? {
			Ok(now) => now.clone(),
			Err(failure) => {
				let words = Text::new("new-files-error".into(), failure.to_string().into());
				return Some(div().text_color(cx.theme().danger).child(words).into_any_element());
			}
		};
		let this = cx.entity().downgrade();
		let button = Button::new("new-files").debug_selector(|| String::from("new files")).label(Self::size(&now)).small();
		let button = button.outline().dropdown_caret(true).dropdown_menu(move |menu, _, _| {
			let menu = match Self::SIZES.contains(&&now[..]) {
				true => menu,
				false => menu.item(PopupMenuItem::new(Self::size(&now)).checked(true)),
			};
			Self::SIZES.into_iter().fold(menu, |menu, size| {
				let this = this.clone();
				let item = PopupMenuItem::new(Self::size(size)).checked(size == now);
				menu.item(item.on_click(move |_, _, cx| {
					this.update(cx, |this, cx| this.ask_jj(Some(size), cx)).ok();
				}))
			})
		});
		Some(button.into_any_element())
	}

	/// adds one to the list, and its version as soon as it says it
	fn list(&mut self, path: PathBuf, version: Option<Result<Release, BinaryError>>, cx: &mut Context<Self>) {
		let Ok(runner) = self.runner.clone() else {
			return;
		};
		let (tool, asked) = (self.tool, path.clone());
		let answer = cx.background_spawn(async move { runner.release_of(tool, &asked).await });
		let place = self.installed.len();
		self.installed.push(Installed { path, version });
		self.asking.push(cx.spawn(async move |this, cx| {
			let answer = answer.await;
			this
				.update(cx, |this, cx| {
					if let Some(installed) = this.installed.get_mut(place) {
						installed.version = Some(answer);
					}
					cx.notify();
				})
				.ok();
		}));
		cx.notify();
	}

	/// uses another one from now on and after the next start, if it answers as one that is new enough
	/// it is asked at this moment, because the file can be another one than when it was listed
	fn choose(&mut self, path: PathBuf, cx: &mut Context<Self>) {
		let Ok(runner) = self.runner.clone() else {
			return;
		};
		let (tool, asking, asked) = (self.tool, runner.clone(), path.clone());
		let version = cx.background_spawn(async move { asking.release_of(tool, &asked).await });
		self.choosing = Some(cx.spawn(async move |this, cx| {
			let version = version.await;
			this
				.update(cx, |this, cx| {
					this.refused = version.err().map(|error| (path.clone(), error));
					if version.is_ok() {
						match tool {
							Tool::Git => runner.use_git(path.clone()),
							Tool::Jj => runner.use_jj(path.clone()),
						}
						let mut installed = this.installed.iter_mut();
						match installed.find(|installed| installed.path == path) {
							Some(installed) => installed.version = Some(version),
							None => this.installed.push(Installed { path: path.clone(), version: Some(version) }),
						}
						let change = |settings: &mut Settings| match tool {
							Tool::Git => settings.git = Some(path),
							Tool::Jj => settings.jj = Some(path),
						};
						this.preferences.update(cx, |preferences, cx| preferences.change(change, cx)).ok();
					}
					cx.notify();
				})
				.ok();
		}));
	}

	/// one of them with its version below it, or with what is wrong with it
	fn row(&self, place: usize, installed: &Installed, used: &Path, cx: &Context<Self>) -> impl IntoElement + use<> {
		let (tool, name) = (self.tool, self.tool.program());
		let gone = BinaryError::Run(RunError::Start(ErrorKind::NotFound));
		let said = match installed.version {
			None => Ok(String::from("Checking its version\u{2026}")),
			Some(Ok(version)) => Ok(format!("{tool} {version}")),
			Some(Err(error)) if error == gone => Err(format!("This {tool} is gone. Put it back or choose another one")),
			Some(Err(error)) => Err(error.to_string()),
		};
		let path = installed.path.clone();
		let shown = SharedString::from(path.to_string_lossy().into_owned());
		let radio = Radio::new((name, place))
			.accessibility_label(shown.clone())
			.checked(path == *used)
			.off(said.is_err())
			.on_click(cx.listener(move |this, _: &bool, _, cx| this.choose(path.clone(), cx)))
			.debug_selector(|| format!("{name} {place}"))
			.child(Preferences::program(shown, said, cx));
		Preferences::beside_radio(radio)
	}
}

impl Render for ToolPreferences {
	fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
		let theme = cx.theme();
		let label = match self.tool {
			Tool::Git => "Git:",
			Tool::Jj => "jj:",
		};
		let error = |words: String| {
			let words = Text::new("error".into(), words.into());
			div().text_color(theme.danger).child(words)
		};
		let runner = match &self.runner {
			Ok(runner) => runner,
			Err(reason) => {
				return v_flex().child(Preferences::row(label, Preferences::lines(error(reason.to_string()))));
			}
		};
		let explained = |words: &'static str| {
			div().debug_selector(|| String::from(words)).text_color(theme.muted_foreground).child(words)
		};
		let used = runner.used(self.tool);
		let installed = self.installed.iter().enumerate();
		let rows = installed.map(|(place, installed)| self.row(place, installed, &used, cx));
		// without jj everything else goes on as it is, so this is no error
		let missing = (self.tool == Tool::Jj && !used.is_absolute()).then(|| {
			let command = CopiedLine::new("install-jj", "brew install jj".into());
			Preferences::lines(v_flex().gap_2().child("jj isn't installed").child(command))
		});
		let refused = self.refused.as_ref().map(|(path, reason)| {
			let words = format!("Didn't switch to {}. {reason}", path.display());
			error(words).debug_selector(|| format!("refused {}", self.tool.program()))
		});
		let other =
			Button::new("choose-other").label("Choose Other\u{2026}").small().on_click(cx.listener(|_, _, window, cx| {
				let view = cx.entity().downgrade();
				FolderPicker::ask_for_file("Choose", window, cx, move |file, _, cx| {
					view.update(cx, |view, cx| view.choose(file, cx)).ok();
				});
			}));
		let saves = (self.tool == Tool::Jj && missing.is_none()).then(|| {
			let saves = Checkbox::new("save-edits")
				.label("Save my edits automatically")
				.checked(!Settings::current(cx).saves_when_asked)
				.on_click(cx.listener(|this, saves: &bool, _, cx| {
					let saves = *saves;
					this.preferences.update(cx, |preferences, cx| preferences.save_when_asked(!saves, cx)).ok();
					cx.notify();
				}));
			let saves = Preferences::line(saves).debug_selector(|| String::from("save edits"));
			Preferences::row("Refresh:", v_flex().gap_2().child(saves).child(explained(Self::SAVES)))
		});
		let sizes = self.sizes(cx).filter(|_| missing.is_none());
		let sizes = sizes.map(|sizes| {
			let sizes = h_flex().child(sizes);
			Preferences::row("New Files:", v_flex().gap_2().child(Preferences::line(sizes)).child(explained(Self::NEW_FILES)))
		});
		let choice = v_flex()
			.items_start()
			.gap_3()
			.children(missing)
			.children(rows)
			.children(refused)
			.child(other)
			.child(explained(self.reach()));
		v_flex().gap_6().child(Preferences::row(label, choice)).children(saves).children(sizes)
	}
}

#[cfg(test)]
mod tests {
	use {
		super::ToolPreferences,
		crate::{
			command::{BinaryError, Effect, Invocation},
			sandbox::Sandbox,
			settings::Settings,
			ui::preferences::Preferences,
		},
		gpui::{Entity, TestAppContext, VisualTestContext},
		std::{
			collections::BTreeSet,
			fs,
			path::{Path, PathBuf},
		},
	};

	impl ToolPreferences {
		/// how a file answers that i choose
		fn chosen(tab: &Entity<Self>, path: &Path, cx: &mut VisualTestContext) -> Option<(PathBuf, BinaryError)> {
			let (path, before) = (path.to_path_buf(), tab.read_with(cx, |tab, _| tab.runner()));
			tab.update(cx, |tab, cx| {
				tab.refused = None;
				tab.choose(path.clone(), cx);
			});
			Preferences::until(cx, |cx| tab.read_with(cx, |tab, _| tab.refused.is_some() || tab.runner() == path));
			let refused = tab.read_with(cx, |tab, _| tab.refused.clone());
			assert!(refused.is_none() || tab.read_with(cx, |tab, _| tab.runner()) == before);
			refused
		}

		fn runner(&self) -> PathBuf {
			self.runner.as_ref().expect("a log").used(self.tool)
		}
	}

	#[test]
	fn render_test_tab_says_that_its_choice_reaches_gooey_and_nothing_else() {
		let sandbox = Sandbox::new();
		let mut app = TestAppContext::single();
		let (_tab, mut cx) = Preferences::tab_in_window::<ToolPreferences>(&sandbox, "Git", &mut app);
		cx.run_until_parked();
		let said = "Gooey uses this Git for every repository, starting with the next command. This only affects Gooey, nothing else on your Mac";
		assert!(cx.debug_bounds(said).is_some());
	}

	#[test]
	fn choose_test_new_git_runs_at_once_and_is_kept_and_an_unusable_one_changes_nothing() {
		let sandbox = Sandbox::new();
		let mut app = TestAppContext::single();
		let (tab, mut cx) = Preferences::tab_in_window::<ToolPreferences>(&sandbox, "Git", &mut app);
		let cx = &mut cx;
		let git = |place: &str, answer: &str| {
			let git = sandbox.root().join(place);
			fs::write(&git, format!("#!/bin/sh\necho '{answer}'\n")).expect("written");
			Sandbox::make_executable(&git);
			git
		};
		let first = sandbox.runner().git();
		let saved = || Settings::load(&sandbox.root().join("settings.json")).expect("settings");
		for (file, reason) in [
			(git("old", "git version 2.54.0"), "needs 2.98.0 or newer"),
			(git("else", "hello"), "didn't answer with a Git version"),
			(sandbox.root().join("gone"), "doesn't exist"),
		] {
			let (path, error) = ToolPreferences::chosen(&tab, &file, cx).expect("a refusal");
			assert_eq!(path, file);
			assert!(error.to_string().contains(reason), "{error}");
			let told = Preferences::told(cx);
			assert!(told.contains("Didn't switch to "), "{told}");
			assert_eq!(sandbox.runner().git(), first);
			assert_eq!(saved().git, None);
		}
		let new = git("new", "git version 2.98.0");
		assert_eq!(ToolPreferences::chosen(&tab, &new, cx), None);
		let asked = Invocation::git(Effect::Reads, sandbox.root(), &["status"]);
		assert_eq!(sandbox.run(asked).output, b"git version 2.98.0\n");
		Preferences::until(cx, |_| saved().git.as_ref() == Some(&new));
		// it was in none of the usual places, and is in the list from now on
		tab.read_with(cx, |tab, _| assert!(tab.installed.iter().any(|installed| installed.path == new)));
	}

	#[test]
	fn look_test_chosen_git_that_is_gone_is_listed_as_the_one_that_is_used() {
		let sandbox = Sandbox::with_git(PathBuf::from("/nonexistent/git"));
		let mut app = TestAppContext::single();
		let (tab, mut cx) = Preferences::tab_in_window::<ToolPreferences>(&sandbox, "Git", &mut app);
		Preferences::until(&mut cx, |cx| {
			tab.read_with(cx, |tab, _| {
				let mut installed = tab.installed.iter();
				let gone = installed.find(|installed| installed.path == tab.runner());
				gone.is_some_and(|gone| matches!(gone.version, Some(Err(_))))
			})
		});
		// and no other one took its place
		assert_eq!(sandbox.runner().git(), PathBuf::from("/nonexistent/git"));
	}

	#[test]
	fn open_test_git_that_is_put_back_can_be_used_once_i_come_back_to_the_window() {
		let sandbox = Sandbox::with_program("echo 'git version 2.98.0'");
		let (git, aside) = (sandbox.runner().git(), sandbox.root().join("aside"));
		fs::rename(&git, &aside).expect("moved");
		let mut app = TestAppContext::single();
		let (tab, mut cx) = Preferences::tab_in_window::<ToolPreferences>(&sandbox, "Git", &mut app);
		let cx = &mut cx;
		let is_there = |cx: &mut VisualTestContext| {
			tab.read_with(cx, |tab, _| {
				let mut installed = tab.installed.iter();
				let mine = installed.find(|installed| installed.path == git)?;
				Some(mine.version?.is_ok())
			})
		};
		Preferences::until(cx, |cx| is_there(cx) == Some(false));
		cx.deactivate_window();
		cx.run_until_parked();
		fs::rename(&aside, &git).expect("moved back");
		cx.update(|window, _| window.activate_window());
		Preferences::until(cx, |cx| is_there(cx) == Some(true));
		tab.read_with(cx, |tab, _| {
			let listed = tab.installed.iter().map(|installed| &installed.path);
			assert_eq!(listed.collect::<BTreeSet<_>>().len(), tab.installed.len());
		});
	}

	#[test]
	fn render_test_without_jj_its_tab_says_how_to_get_it_and_lists_it_once_it_is_there() {
		let sandbox = Sandbox::new();
		// nothing but the programs of this folder is found
		let programs = sandbox.programs(None);
		let mut app = TestAppContext::single();
		let (tab, mut cx) =
			Preferences::tab_with_runner::<ToolPreferences>(&sandbox, sandbox.searching(&programs), "Jujutsu", &mut app);
		let cx = &mut cx;
		cx.run_until_parked();
		assert!(cx.debug_bounds("command install-jj").is_some());
		assert!(cx.debug_bounds("save edits").is_none());
		let jj = programs.join("jj");
		fs::write(&jj, "#!/bin/sh\necho 'jj 0.48.0'\n").expect("written");
		Sandbox::make_executable(&jj);
		tab.update(cx, ToolPreferences::look);
		Preferences::until(cx, |cx| {
			tab.read_with(cx, |tab, _| tab.installed.iter().any(|found| matches!(found.version, Some(Ok(_)))))
		});
		assert!(cx.debug_bounds("command install-jj").is_none());
		assert!(cx.debug_bounds("jj 0").is_some() && cx.debug_bounds("save edits").is_some());
		assert_eq!(tab.read_with(cx, |tab, _| tab.runner()), jj);
	}

	#[test]
	fn choose_test_other_jj_runs_at_once_and_is_kept_and_leaves_the_git_alone() {
		let sandbox = Sandbox::new();
		let mut app = TestAppContext::single();
		let (tab, mut cx) = Preferences::tab_in_window::<ToolPreferences>(&sandbox, "Jujutsu", &mut app);
		let cx = &mut cx;
		let git = sandbox.runner().git();
		let jj = |place: &str, answer: &str| {
			let jj = sandbox.root().join(place);
			fs::write(&jj, format!("#!/bin/sh\necho '{answer}'\n")).expect("written");
			Sandbox::make_executable(&jj);
			jj
		};
		for (file, reason) in [
			(jj("old", "jj 0.47.9"), "This is jj 0.47.9, and Gooey needs 0.48.0 or newer"),
			(jj("git", "git version 2.98.0"), "didn't answer with a jj version"),
		] {
			let (_, error) = ToolPreferences::chosen(&tab, &file, cx).expect("a refusal");
			assert!(error.to_string().contains(reason), "{error}");
		}
		let new = jj("new", "jj 0.49.0-dev-abc123");
		assert_eq!(ToolPreferences::chosen(&tab, &new, cx), None);
		assert_eq!(sandbox.runner().git(), git);
		let saved = || Settings::load(&sandbox.root().join("settings.json")).expect("settings");
		Preferences::until(cx, |_| saved().jj.as_ref() == Some(&new));
		assert_eq!(saved().git, None);
	}

	#[test]
	fn new_files_test_only_a_choice_writes_the_config_and_a_value_of_mine_stays_listed() {
		let sandbox = Sandbox::new();
		sandbox.jj_repository("config");
		let file = Sandbox::jj_config(sandbox.root());
		let config = fs::read_to_string(&file).expect("a config") + "[snapshot]\nmax-new-file-size = \"3MB\" # mine\n";
		fs::write(&file, &config).expect("written");
		let mut app = TestAppContext::single();
		let (tab, mut cx) = Preferences::tab_in_window::<ToolPreferences>(&sandbox, "Jujutsu", &mut app);
		let says = |size: &str, cx: &mut VisualTestContext| {
			Preferences::until(cx, |cx| tab.read_with(cx, |tab, _| matches!(&tab.new_files, Some(Ok(now)) if now == size)));
		};
		says("3MB", &mut cx);
		assert_eq!(ToolPreferences::size("3MB"), "Up to 3MB");
		assert_eq!(fs::read_to_string(&file).expect("a config"), config);
		tab.update(&mut cx, |tab, cx| tab.ask_jj(Some("10MiB"), cx));
		says("10MiB", &mut cx);
		let now = fs::read_to_string(&file).expect("a config");
		assert!(now.contains("10MiB") && now.contains("author@example.invalid"), "{now}");
		// what counts is what the next save goes by
		let folder = sandbox.root().join("config");
		fs::write(folder.join("large"), vec![b'1'; 4 << 20]).expect("a file");
		let saved = smol::block_on(sandbox.open_jj(&folder).reading(false)).saved.expect("saved");
		assert!(saved.left_out.is_empty());
	}
}
