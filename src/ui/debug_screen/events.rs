use {
	super::{DebugWindow, samples::Samples},
	crate::{
		activities::{Activities, Job, Stops, Work},
		command::{LogError, Subject},
		git::GitError,
		github::Unanswered,
		settings::{SettingsError, SettingsFile},
		ui::{
			Gooey,
			gh_warning::GhWarning,
			main_window::{MainWindow, pretend::Pretended as State},
			quitting::Quitting,
			repositories::pretend::Pretended as Word,
			updates::{Updates, pretend::Pretended as Update},
		},
		update::UpdateError,
	},
	gpui::{App, AppContext, Div, Global, ParentElement, Window, div},
	gpui_kit_assets::IconName,
	std::{
		fs::{self, Permissions},
		future,
		io::{self, ErrorKind},
		os::unix::fs::PermissionsExt,
		path::{Path, PathBuf},
		time::Duration,
	},
};

/// the git that was used before one was made up
struct RealGit(PathBuf);

impl Global for RealGit {}

/// the pages with what happens around a repository and to the app itself
pub struct Events;

impl Events {
	/// a git that is older than what the app needs, whatever it is asked
	const OLD_GIT: &str = "#!/bin/sh\necho 'git version 2.40.0'\n";
	const AWAY: &str = " (away)";
	const LOCK: &str = ".git/index.lock";

	/// starts something that takes this long, or never ends, and then works or doesn't
	fn start(gooey: &Gooey, label: &'static str, stops: Stops, takes: Option<Duration>, fails: bool, cx: &mut App) {
		let Ok(runner) = &gooey.runner else {
			return DebugWindow::say("Without the activity log nothing runs", cx);
		};
		let job = Job {
			key: format!("made up {label}").into(),
			icon: IconName::RefreshCw,
			doing: format!("Made up: {label}\u{2026}"),
			failed: format!("Made up: {label} failed"),
			stops,
			explain: fails.then_some(|cx| DebugWindow::say("This is where the reason would be shown", cx)),
		};
		let clock = cx.background_executor().clone();
		let work = async move |_: Work| {
			match takes {
				Some(takes) => clock.timer(takes).await,
				None => future::pending().await,
			}
			if fails { Err(()) } else { Ok(()) }
		};
		Activities::start(job, runner, cx, work, move |()| format!("Made up: {label} is done")).detach();
	}

	pub fn activities(gooey: &Gooey, _: &mut Window, cx: &mut App) -> Div {
		let one = |label: &'static str, name: &'static str, about, stops, takes: Option<u64>, fails| {
			let gooey = gooey.clone();
			let takes = takes.map(Duration::from_secs);
			let button = DebugWindow::button(label, move |_, cx| Self::start(&gooey, name, stops, takes, fails, cx));
			DebugWindow::line(button, about, cx)
		};
		let many = gooey.clone();
		let many = DebugWindow::button("Seven at Once", move |_, cx| {
			let names = ["one", "two", "three", "four", "five", "six", "seven"];
			for (place, name) in names.into_iter().enumerate() {
				let takes = Duration::from_secs(4 + place as u64);
				Self::start(&many, name, Stops::AtOnce, Some(takes), place % 3 == 2, cx);
			}
		});
		let read = |label: &'static str, about, name: &'static str, subject: fn(&Path) -> Subject| {
			let button = DebugWindow::button(label, move |_, cx| {
				DebugWindow::in_repository(cx, |session, _, cx| {
					let subject = subject(session.read(cx).repository.folder());
					Activities::pretend_reading(subject, name, DebugWindow::MOMENT * 2, cx);
				});
			});
			DebugWindow::line(button, about, cx)
		};
		div()
			.child(
				DebugWindow::section("Something the App Does", "They show in the activity area of every main window.", cx)
					.child(one("Works", "short work", "3 seconds, can be stopped", Stops::AtOnce, Some(3), false))
					.child(one("Fails", "bad work", "Fails after 2 seconds and can say why", Stops::AtOnce, Some(2), true))
					.child(one("Hangs", "endless work", "Goes on until you stop it", Stops::AtOnce, None, false))
					.child(one(
						"Can't Be Stopped",
						"stubborn work",
						"15 seconds without a stop button",
						Stops::Never,
						Some(15),
						false,
					))
					.child(one("Over at Once", "quick work", "Whether it flickers", Stops::AtOnce, Some(0), false))
					.child(DebugWindow::line(many, "More than there's room for, and some fail", cx)),
			)
			.child(
				DebugWindow::section("A Slow Command", "Reading that takes 6 seconds, which only shows once it's slow.", cx)
					.child(read("Slow Status", "git status in the open repository", "git status", |folder| {
						Subject::Repository(folder.to_path_buf())
					}))
					.child(read("Slow Commit Details", "git show for a commit", "git show", |folder| {
						Subject::Details(folder.to_path_buf())
					}))
					.child(read("Slow Settings", "Keys and config", "ssh-keygen", |_| Subject::Settings))
					.child(read("Slow GitHub", "gh", "gh api", |_| Subject::GitHub))
					.child(read("Slow Images", "Avatars and images in messages", "curl", |_| Subject::Images)),
			)
	}

	pub fn updates(_: &Gooey, _: &mut Window, cx: &mut App) -> Div {
		let stage = |label: &'static str, about, update: fn() -> Update| {
			let button = DebugWindow::button(label, move |_, cx| Updates::pretend(update(), cx));
			DebugWindow::line(button, about, cx)
		};
		let failures = |title: &'static str, about, update: fn(UpdateError) -> Update| {
			let buttons = Samples::updates().into_iter().map(|error| {
				let label = Samples::name(&error);
				DebugWindow::button(label, move |_, cx| Updates::pretend(update(error.clone()), cx))
			});
			DebugWindow::section(title, about, cx).child(DebugWindow::wrapped().children(buttons))
		};
		let warning = |label: &'static str, about, warning: fn() -> GhWarning| {
			let button = DebugWindow::button(label, move |_, cx| {
				cx.set_global(warning());
				cx.refresh_windows();
			});
			DebugWindow::line(button, about, cx)
		};
		div()
			.child(
				DebugWindow::section(
					"A New Version",
					"Gooey 99.0.0 doesn't exist, so Install can only fail. Notifications need the real app bundle.",
					cx,
				)
				.child(stage("Checking", "For 3 seconds, then there's nothing new", || Update::Checking))
				.child(stage("Found", "With a button to install it", || Update::Found { can_install: true }))
				.child(stage("Found, Can't Install", "Only a link to the release", || Update::Found { can_install: false }))
				.child(stage("Downloading", "Until you stop it", || Update::Downloading))
				.child(stage("Installed", "Restart really quits, and nothing starts after it", || {
					Update::Installed(PathBuf::from("/nowhere/Gooey.app"))
				}))
				.child(stage("Nothing", "Takes the card away", || Update::Quiet)),
			)
			.child(failures("The Check Fails", "", Update::Unchecked))
			.child(failures("The Update Fails", "", Update::NotInstalled))
			.child(
				DebugWindow::section("The gh Tool", "", cx)
					.child(warning("gh Is Missing", "How to install it", || GhWarning::Shown(Unanswered::Missing)))
					.child(warning("gh Is Logged Out", "How to log in", || {
						let words = "You are not logged into any GitHub hosts.\n";
						GhWarning::Shown(Unanswered::LoggedOut(Samples::outcome(words)))
					}))
					.child(warning("gh Is Fine", "Takes the card away", || GhWarning::Quiet)),
			)
	}

	/// brings the main window into a state
	fn state(label: &'static str, about: &'static str, state: fn() -> State, cx: &App) -> Div {
		let button = DebugWindow::button(label, move |_, cx| {
			DebugWindow::in_main_window(cx, |main, window, cx| main.pretend(state(), window, cx));
		});
		DebugWindow::line(button, about, cx)
	}

	/// has every view of the open repository look as if git gave this answer
	fn answer(label: &'static str, about: &'static str, error: fn() -> Option<GitError>, cx: &App) -> Div {
		let button = DebugWindow::button(label, move |_, cx| {
			DebugWindow::in_repository(cx, |session, _, cx| {
				session.update(cx, |session, cx| session.pretend_answer(error().as_ref(), cx));
			});
		});
		DebugWindow::line(button, about, cx)
	}

	/// has the app use another git, and look at it at once
	fn use_git(gooey: &Gooey, git: Option<PathBuf>, cx: &mut App) {
		let Ok(runner) = &gooey.runner else {
			return;
		};
		if !cx.has_global::<RealGit>() {
			cx.set_global(RealGit(runner.git()));
		}
		runner.use_git(git.unwrap_or_else(|| cx.global::<RealGit>().0.clone()));
		// the notice about git looks again with every change of the settings
		if let Some(settings) = cx.try_global::<SettingsFile>().cloned() {
			cx.set_global(settings);
		}
	}

	fn old_git(gooey: &Gooey) -> io::Result<PathBuf> {
		let home = gooey.runner.as_ref().ok().and_then(|runner| runner.home());
		let git = home.ok_or(ErrorKind::NotFound)?.join("old-git");
		fs::write(&git, Self::OLD_GIT)?;
		fs::set_permissions(&git, Permissions::from_mode(0o755))?;
		Ok(git)
	}

	/// what another program does to a practice repository, and never to one of mine
	fn outside(
		gooey: &Gooey,
		label: &'static str,
		about: &'static str,
		change: fn(&Path) -> io::Result<()>,
		cx: &App,
	) -> Div {
		let home = gooey.runner.as_ref().ok().and_then(|runner| runner.home());
		let practice = home.map(|home| home.join("practice"));
		let button = DebugWindow::button(label, move |_, cx| {
			let practice = practice.clone();
			DebugWindow::in_repository(cx, move |session, _, cx| {
				let folder = session.read(cx).repository.folder().to_path_buf();
				if !practice.is_some_and(|practice| folder.starts_with(practice)) {
					return DebugWindow::say("Only for a practice repository, because this really changes it", cx);
				}
				let words = match change(&folder) {
					Ok(()) => format!("Done in {}", folder.display()),
					Err(error) => format!("That didn't work: {error}"),
				};
				DebugWindow::say(words, cx);
			});
		});
		DebugWindow::line(button, about, cx)
	}

	fn away(folder: &Path) -> PathBuf {
		let mut name = folder.file_name().unwrap_or_default().to_os_string();
		name.push(Self::AWAY);
		folder.with_file_name(name)
	}

	pub fn states(gooey: &Gooey, _: &mut Window, cx: &mut App) -> Div {
		let word = |label: &'static str, word: Word| {
			let home = gooey.runner.as_ref().ok().and_then(|runner| runner.home()).map(Path::to_path_buf);
			DebugWindow::button(label, move |_, cx| {
				let home = home.clone();
				DebugWindow::in_main_window(cx, |main, _, cx| {
					if let Some((repositories, home)) = main.repositories().cloned().zip(home) {
						repositories.update(cx, |repositories, cx| repositories.pretend(word, &home, cx));
					}
				});
			})
		};
		let (back, missing, old, real, quits) = (gooey.clone(), gooey.clone(), gooey.clone(), gooey.clone(), gooey.clone());
		let back = DebugWindow::button("Back to Normal", move |_, cx| {
			Self::use_git(&back, None, cx);
			let gooey = back.clone();
			DebugWindow::in_main_window(cx, |main, window, cx| main.stop_pretending(&gooey, window, cx));
		});
		let missing = DebugWindow::button("Git Is Gone", move |_, cx| {
			Self::use_git(&missing, Some(PathBuf::from("/nowhere/git")), cx);
		});
		let old = DebugWindow::button("Git Is Too Old", move |_, cx| match Self::old_git(&old) {
			Ok(git) => Self::use_git(&old, Some(git), cx),
			Err(error) => DebugWindow::say(format!("Couldn't write an old Git: {error}"), cx),
		});
		let real = DebugWindow::button("Real Git", move |_, cx| Self::use_git(&real, None, cx));
		let quit = DebugWindow::button("Quit in 10 Seconds", move |_, cx| {
			let held = cx.background_executor().timer(Duration::from_secs(10));
			let held = cx.background_spawn(held);
			Quitting::wait_for(String::from("Made up: something that must finish first"), held, cx);
			let gooey = quits.clone();
			cx.defer(move |cx| Quitting::ask_and_show(&gooey, cx));
		});
		let sections = |history| {
			move |_: &mut Window, cx: &mut App| {
				DebugWindow::in_main_window(cx, |main: &mut MainWindow, window, cx| {
					main.show_history_or_files(history, window, cx);
				});
			}
		};
		let outside = |label, about, change| Self::outside(gooey, label, about, change, cx);
		div()
			.child(
				DebugWindow::section("The Main Window", "These stay until you go back to normal.", cx)
					.child(DebugWindow::line(back, "Takes back everything on this page", cx))
					.child(Self::state("Opening", "A repository that takes forever to open", || State::Opening, cx))
					.child(Self::state(
						"Not a Repository",
						"A folder that can't be opened",
						|| {
							State::NotOpened(Samples::refused(
								"fatal: not a git repository (or any of the parent directories): .git\n",
							))
						},
						cx,
					))
					.child(Self::state(
						"Asks for Permission",
						"A repository that names a program",
						|| State::NotOpened(GitError::NamesPrograms(Samples::allowed())),
						cx,
					))
					.child(Self::state(
						"Settings Are Damaged",
						"The file has garbage in line 3",
						|| State::Settings(SettingsError::Broken(3)),
						cx,
					))
					.child(Self::state(
						"Settings Aren't Saved",
						"The disk is full",
						|| State::Settings(SettingsError::Write(ErrorKind::StorageFull)),
						cx,
					))
					.child(Self::state(
						"No Activity Log",
						"Without it nothing runs",
						|| State::NoLog(LogError::Write(ErrorKind::PermissionDenied)),
						cx,
					))
					.child(DebugWindow::line(missing, "The Git that was chosen isn't there anymore", cx))
					.child(DebugWindow::line(old, "Version 2.40.0, which answers nothing else", cx))
					.child(DebugWindow::line(real, "The one from before", cx)),
			)
			.child(
				DebugWindow::section("The Open Repository", "Until it's read again, as when you click its window.", cx)
					.child(
						DebugWindow::wrapped()
							.child(DebugWindow::button("Show History", sections(true)))
							.child(DebugWindow::button("Show Working Copy", sections(false))),
					)
					.child(Self::answer("Still Loading", "Nothing was read yet", || None, cx))
					.child(Self::answer(
						"Can't Be Read",
						"Every view shows a failure",
						|| Some(Samples::refused("fatal: bad object HEAD\n")),
						cx,
					)),
			)
			.child(
				DebugWindow::section("Changes From Outside", "Only for practice repositories, because these are real.", cx)
					.child(outside("Write a File", "As an editor does", |folder| {
						fs::write(folder.join("from outside.txt"), format!("{:?}\n", std::time::SystemTime::now()))
					}))
					.child(outside("Lock the Index", "Another Git is busy or crashed, so staging fails", |folder| {
						fs::write(folder.join(Self::LOCK), "")
					}))
					.child(outside("Unlock the Index", "Takes that lock away", |folder| fs::remove_file(folder.join(Self::LOCK))))
					.child(outside("Take the Folder Away", "As a disk that is unplugged", |folder| {
						fs::rename(folder, Self::away(folder))
					}))
					.child(outside("Bring the Folder Back", "Plugged in again", |folder| fs::rename(Self::away(folder), folder))),
			)
			.child(
				DebugWindow::section("Notices", "At the bottom of the main window.", cx).child(
					DebugWindow::wrapped()
						.child(word("Done", Word::Done))
						.child(word("Cloned", Word::Cloned))
						.child(word("Removed", Word::Removed))
						.child(word("Moved", Word::Moved))
						.child(word("Failed", Word::Failed))
						.child(word("Failed, Long", Word::Long)),
				),
			)
			.child(DebugWindow::section("Quit", "", cx).child(DebugWindow::line(
				quit,
				"Really quits once it's over, unless you cancel it",
				cx,
			)))
	}
}
