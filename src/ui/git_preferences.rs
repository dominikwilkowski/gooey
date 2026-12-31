use {
	super::{ChooseGit, off::Off, preferences::Preferences, repositories::FolderPicker},
	crate::{
		command::{BinaryError, GitVersion, LogError, RunError, Runner},
		settings::SettingsFile,
	},
	gpui::{
		App, AppContext, Context, Entity, IntoElement, ParentElement, Render, SharedString, Styled, Task, Text, WeakEntity,
		Window, div, prelude::*,
	},
	gpui_component::{ActiveTheme, Sizable, button::Button, h_flex, radio::Radio, v_flex},
	std::{
		io::ErrorKind,
		mem,
		path::{Path, PathBuf},
		sync::Arc,
	},
};

/// a git on this mac with its answer to the question for its version, and nothing until it gave one
struct Installed {
	path: PathBuf,
	version: Option<Result<GitVersion, BinaryError>>,
}

/// the tab where i choose which git runs
pub struct GitPreferences {
	/// not held, because the window holds this tab, and the two would keep each other after it closed
	preferences: WeakEntity<Preferences>,
	/// nothing runs without the log that every command goes into
	runner: Result<Arc<Runner>, LogError>,
	installed: Vec<Installed>,
	/// the one that was turned down last, and why
	refused: Option<(PathBuf, BinaryError)>,
	/// each one that is asked for its version, which ends when the tab closes
	asking: Vec<Task<()>>,
	/// the newest choice, which takes the place of one that is still being checked
	choosing: Option<Task<()>>,
}

impl GitPreferences {
	/// what the choice reaches, because nothing in this tab writes a setting of git
	const ONLY_GOOEY: &'static str = "Gooey uses this Git for every repository, starting with the next command. This only affects Gooey, nothing else on your Mac";

	pub fn open(
		preferences: &Entity<Preferences>,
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
			let mut git = Self {
				preferences: preferences.downgrade(),
				runner,
				installed: Vec::new(),
				refused: None,
				asking: Vec::new(),
				choosing: None,
			};
			git.look(cx);
			git
		})
	}

	/// lists every git on this mac and the one that is used, also where that is gone, and asks each for its version
	fn look(&mut self, cx: &mut Context<Self>) {
		let Ok(runner) = self.runner.clone() else {
			return;
		};
		let looking = Arc::clone(&runner);
		let found = cx.background_spawn(async move { looking.git_candidates() });
		self.asking = vec![cx.spawn(async move |this, cx| {
			let mut found = found.await;
			// the tab may be closed by now
			this
				.update(cx, |this, cx| {
					// asked for only now, because another one can have been chosen while the disk was looked through
					let used = runner.git();
					// a bare name is what is left where no git was found at all
					if used.is_absolute() && !found.contains(&used) {
						found.push(used);
					}
					let known = mem::take(&mut this.installed);
					for path in found {
						// what it said last stays in sight until it answers again
						let said = known.iter().find(|installed| installed.path == path);
						this.list(path, said.and_then(|said| said.version), cx);
					}
				})
				.ok();
		})];
	}

	/// adds a git to the list, and its version as soon as it says it
	fn list(&mut self, path: PathBuf, version: Option<Result<GitVersion, BinaryError>>, cx: &mut Context<Self>) {
		let Ok(runner) = self.runner.clone() else {
			return;
		};
		let asked = path.clone();
		let answer = cx.background_spawn(async move { runner.git_version(&asked).await });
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

	/// uses another git from now on and after the next start, if it answers as one that is new enough
	/// it is asked at this moment, because the file can be another one than when it was listed
	fn choose(&mut self, path: PathBuf, cx: &mut Context<Self>) {
		let Ok(runner) = self.runner.clone() else {
			return;
		};
		let (asking, asked) = (runner.clone(), path.clone());
		let version = cx.background_spawn(async move { asking.git_version(&asked).await });
		self.choosing = Some(cx.spawn(async move |this, cx| {
			let version = version.await;
			this
				.update(cx, |this, cx| {
					this.refused = version.err().map(|error| (path.clone(), error));
					if version.is_ok() {
						runner.use_git(path.clone());
						let mut installed = this.installed.iter_mut();
						match installed.find(|installed| installed.path == path) {
							Some(installed) => installed.version = Some(version),
							None => this.installed.push(Installed { path: path.clone(), version: Some(version) }),
						}
						this
							.preferences
							.update(cx, |preferences, cx| preferences.change(|settings| settings.git = Some(path), cx))
							.ok();
					}
					cx.notify();
				})
				.ok();
		}));
	}

	/// one git with its version below it, or with what is wrong with it
	fn row(&self, place: usize, installed: &Installed, used: &Path, cx: &Context<Self>) -> impl IntoElement + use<> {
		let gone = BinaryError::Run(RunError::Start(ErrorKind::NotFound));
		let said = match installed.version {
			None => Ok(String::from("Checking its version\u{2026}")),
			Some(Ok(version)) => Ok(format!("Git {version}")),
			Some(Err(error)) if error == gone => Err(String::from("This Git is gone. Put it back or choose another one")),
			Some(Err(error)) => Err(error.to_string()),
		};
		let path = installed.path.clone();
		let shown = SharedString::from(path.to_string_lossy().into_owned());
		let radio = Radio::new(("git", place))
			.accessibility_label(shown.clone())
			.checked(path == *used)
			.off(said.is_err())
			.on_click(cx.listener(move |this, _: &bool, _, cx| this.choose(path.clone(), cx)))
			.debug_selector(|| format!("git {place}"))
			.child(Preferences::program(shown, said, cx));
		Preferences::beside_radio(radio)
	}
}

impl Render for GitPreferences {
	fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
		let theme = cx.theme();
		let error = |words: String| {
			let words = Text::new("error".into(), words.into());
			div().text_color(theme.danger).child(words)
		};
		let runner = match &self.runner {
			Ok(runner) => runner,
			Err(reason) => {
				return Preferences::row("Git:", Preferences::lines(error(reason.to_string())));
			}
		};
		let used = runner.git();
		let installed = self.installed.iter().enumerate();
		let rows = installed.map(|(place, installed)| self.row(place, installed, &used, cx));
		let refused = self.refused.as_ref().map(|(path, reason)| {
			let words = format!("Didn't switch to {}. {reason}", path.display());
			error(words).debug_selector(|| String::from("refused git"))
		});
		let other = Button::new("choose-other-git").label("Choose Other\u{2026}").small().on_click(cx.listener(
			|_, _, window, cx| {
				let view = cx.entity().downgrade();
				FolderPicker::ask_for_file("Choose", window, cx, move |file, _, cx| {
					view.update(cx, |view, cx| view.choose(file, cx)).ok();
				});
			},
		));
		let explained = div()
			.debug_selector(|| String::from(Self::ONLY_GOOEY))
			.text_color(theme.muted_foreground)
			.child(Self::ONLY_GOOEY);
		Preferences::row(
			"Git:",
			v_flex().items_start().gap_3().children(rows).children(refused).child(other).child(explained),
		)
	}
}

/// the line above everything in a window that says that there is no git to run or only an old one, and nothing
/// while there is a good one
pub struct GitNotice {
	runner: Option<Arc<Runner>>,
	missing: Option<PathBuf>,
	/// the git that was asked for its version, and what it answered
	/// a good one is asked once and not whenever i come back to the window, because every question is logged
	asked: Option<(PathBuf, Result<GitVersion, BinaryError>)>,
	looking: Option<Task<()>>,
}

impl GitNotice {
	pub fn new(runner: Option<Arc<Runner>>, window: &mut Window, cx: &mut Context<Self>) -> Self {
		// another git was chosen, or this one was taken away or brought back meanwhile
		cx.observe_global::<SettingsFile>(Self::look).detach();
		cx.observe_window_activation(window, |this, window, cx| {
			if window.is_window_active() {
				this.look(cx);
			}
		})
		.detach();
		let mut notice = Self { runner, missing: None, asked: None, looking: None };
		notice.look(cx);
		notice
	}

	/// looks for the file away from the window, because it can be on a disk that sleeps
	/// another look never cuts off one that runs, because the log would keep its question as one that didn't finish
	fn look(&mut self, cx: &mut Context<Self>) {
		let Some(runner) = self.runner.clone() else {
			return;
		};
		if self.looking.is_some() {
			return;
		}
		let git = runner.git();
		let known = self.asked.clone().filter(|(_, answer)| answer.is_ok());
		let (asking, used) = (Arc::clone(&runner), git.clone());
		let looked = cx.background_spawn(async move {
			let missing = asking.missing_git();
			if missing.is_some() || known.as_ref().is_some_and(|(asked, _)| *asked == used) {
				return (missing, known);
			}
			let answer = asking.git_version(&used).await;
			(None, Some((used, answer)))
		});
		self.looking = Some(cx.spawn(async move |this, cx| {
			let (missing, asked) = looked.await;
			// the window may be closed by now
			this
				.update(cx, |this, cx| {
					(this.missing, this.asked) = (missing, asked);
					this.looking = None;
					// another one was chosen while this one was asked
					if runner.git() != git {
						this.look(cx);
					}
					cx.notify();
				})
				.ok();
		}));
	}

	/// what is wrong with the git that is used, if something is
	fn words(&self) -> Option<String> {
		if let Some(missing) = &self.missing {
			return Some(match missing.is_absolute() {
				true => format!(
					"The Git that Gooey uses is gone: {}. Nothing works until it's back or you choose another one.",
					missing.display()
				),
				false => String::from("Gooey found no Git on this Mac. Choose one to continue."),
			});
		}
		let Some((_, Err(BinaryError::TooOld(version)))) = &self.asked else {
			return None;
		};
		Some(format!(
			"Gooey is using Git {version} and needs {} or newer. With an older one an undo can lose what you staged. Get a new one with brew install git, then choose it here.",
			GitVersion::OLDEST
		))
	}
}

impl Render for GitNotice {
	fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
		let theme = cx.theme();
		let choose = || {
			Button::new("choose-git")
				.label("Choose Git\u{2026}")
				.small()
				.on_click(|_, window, cx| window.dispatch_action(Box::new(ChooseGit), cx))
		};
		div().children(self.words().map(|words| {
			h_flex()
				.gap_3()
				.px_3()
				.py_1()
				.border_b_1()
				.border_color(theme.border)
				.child(div().flex_1().min_w_0().text_color(theme.danger).child(Text::new("wrong git".into(), words.into())))
				.child(choose())
		}))
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{GitNotice, GitPreferences},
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
			sync::Arc,
			thread,
			time::Duration,
		},
	};

	impl GitPreferences {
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
			self.runner.as_ref().expect("a log").git()
		}
	}

	#[test]
	fn render_test_tab_says_that_its_choice_reaches_gooey_and_nothing_else() {
		let sandbox = Sandbox::new();
		let mut app = TestAppContext::single();
		let (_tab, mut cx) = Preferences::tab_in_window::<GitPreferences>(&sandbox, "Git", &mut app);
		cx.run_until_parked();
		let said = "Gooey uses this Git for every repository, starting with the next command. This only affects Gooey, nothing else on your Mac";
		assert!(cx.debug_bounds(said).is_some());
	}

	#[test]
	fn choose_test_new_git_runs_at_once_and_is_kept_and_an_unusable_one_changes_nothing() {
		let sandbox = Sandbox::new();
		let mut app = TestAppContext::single();
		let (tab, mut cx) = Preferences::tab_in_window::<GitPreferences>(&sandbox, "Git", &mut app);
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
			let (path, error) = GitPreferences::chosen(&tab, &file, cx).expect("a refusal");
			assert_eq!(path, file);
			assert!(error.to_string().contains(reason), "{error}");
			let told = Preferences::told(cx);
			assert!(told.contains("Didn't switch to "), "{told}");
			assert_eq!(sandbox.runner().git(), first);
			assert_eq!(saved().git, None);
		}
		let new = git("new", "git version 2.98.0");
		assert_eq!(GitPreferences::chosen(&tab, &new, cx), None);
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
		let (tab, mut cx) = Preferences::tab_in_window::<GitPreferences>(&sandbox, "Git", &mut app);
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
		let (tab, mut cx) = Preferences::tab_in_window::<GitPreferences>(&sandbox, "Git", &mut app);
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

	impl GitNotice {
		/// a notice in a window of its own, once its first look is over
		fn shown<'app>(sandbox: &Sandbox, app: &'app mut TestAppContext) -> (Entity<Self>, &'app mut VisualTestContext) {
			let runner = Some(Arc::clone(sandbox.runner()));
			app.update(gpui_component::init);
			let (notice, cx) = app.add_window_view(|window, cx| Self::new(runner, window, cx));
			Self::settle(&notice, cx);
			(notice, cx)
		}

		fn settle(notice: &Entity<Self>, cx: &mut VisualTestContext) {
			Preferences::until(cx, |cx| notice.read_with(cx, |notice, _| notice.looking.is_none()));
		}

		/// what it says after it looked anew
		fn says(notice: &Entity<Self>, cx: &mut VisualTestContext) -> Option<String> {
			notice.update(cx, Self::look);
			Self::settle(notice, cx);
			notice.read_with(cx, |notice, _| notice.words())
		}
	}

	#[test]
	fn look_test_old_git_is_named_until_it_is_a_newer_one_and_a_good_one_is_asked_once() {
		let sandbox = Sandbox::with_program("here=\"${0%/*}\"\necho >> \"$here/asked\"\ncat \"$here/version\"");
		let program = sandbox.runner().git();
		let answers = |said: &str| {
			fs::write(program.with_file_name("version"), said).expect("written");
		};
		let asked = || {
			let asked = fs::read(program.with_file_name("asked"));
			asked.expect("it was asked").len()
		};
		// an answer that is no version, as while an update replaces it, is not taken for a good one
		answers("not now\n");
		let mut app = TestAppContext::single();
		let (notice, cx) = GitNotice::shown(&sandbox, &mut app);
		assert_eq!(notice.read_with(cx, |notice, _| notice.words()), None);
		answers("git version 2.54.0 (Apple Git-157)\n");
		let told = GitNotice::says(&notice, cx).expect("words about it");
		assert!(told.contains("is using Git 2.54.0"), "{told}");
		assert!(told.contains("2.98.0 or newer"), "{told}");
		// an update puts the new one in the same place
		answers("git version 2.98.0\n");
		assert_eq!(GitNotice::says(&notice, cx), None);
		let before = asked();
		for _ in 0..3 {
			assert_eq!(GitNotice::says(&notice, cx), None);
		}
		assert_eq!(asked(), before);
	}

	#[test]
	fn look_test_many_looks_at_once_cut_none_off_and_the_git_that_is_chosen_meanwhile_counts() {
		let sandbox = Sandbox::with_program("sleep 0.3\necho 'git version 2.98.0'");
		let slow = sandbox.runner().git();
		let old = slow.with_file_name("old git");
		fs::write(&old, "#!/bin/sh\necho 'git version 2.54.0'\n").expect("written");
		Sandbox::make_executable(&old);
		let runner = Some(Arc::clone(sandbox.runner()));
		let mut app = TestAppContext::single();
		app.update(gpui_component::init);
		let (notice, cx) = app.add_window_view(|window, cx| GitNotice::new(runner, window, cx));
		for _ in 0..5 {
			notice.update(cx, GitNotice::look);
			cx.run_until_parked();
			thread::sleep(Duration::from_millis(20));
		}
		sandbox.runner().use_git(old.clone());
		notice.update(cx, GitNotice::look);
		GitNotice::settle(&notice, cx);
		let (asked, told) = notice.read_with(cx, |notice, _| (notice.asked.clone(), notice.words()));
		assert_eq!(asked.expect("it was asked").0, old);
		assert!(told.expect("words about it").contains("2.54.0"));
		// one question for each of the two, and none that the log calls unfinished
		let entries = sandbox.entries();
		let standings = entries.iter().map(|entry| entry.standing().to_string());
		assert_eq!(standings.collect::<Vec<_>>(), ["exit code 0"; 2]);
	}

	#[test]
	fn look_test_notice_is_there_only_while_the_git_is_not() {
		let sandbox = Sandbox::with_program("true");
		let program = sandbox.runner().git();
		let mut app = TestAppContext::single();
		let (notice, cx) = GitNotice::shown(&sandbox, &mut app);
		let mut says = |missing: Option<&Path>| {
			GitNotice::says(&notice, cx);
			let found = notice.read_with(cx, |notice, _| notice.missing.clone());
			assert_eq!(found.as_deref(), missing);
		};
		let aside = sandbox.root().join("aside");
		fs::rename(&program, &aside).expect("moved");
		says(Some(&program));
		fs::rename(&aside, &program).expect("moved");
		says(None);
		// a folder in its place is no git either
		fs::rename(&program, &aside).expect("moved");
		fs::create_dir(&program).expect("a folder");
		says(Some(&program));
		let words = notice.read_with(cx, |notice, _| notice.words());
		let words = words.expect("the git is gone");
		assert!(words.contains(&*program.to_string_lossy()), "{words}");
		let told = Preferences::told(cx);
		assert!(told.contains("The Git that Gooey uses is gone: "), "{told}");
	}
}
