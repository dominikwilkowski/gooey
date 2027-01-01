use {
	super::ChooseGit,
	crate::{
		command::{BinaryError, Release, Runner},
		settings::SettingsFile,
		vcs::Tool,
	},
	gpui::{AppContext, Context, IntoElement, ParentElement, Render, Styled, Task, Text, Window, div},
	gpui_component::{ActiveTheme, Sizable, button::Button, h_flex},
	std::{path::PathBuf, sync::Arc},
};

/// the line above everything in a window that says that there is no git to run or only an old one, and nothing
/// while there is a good one
pub struct GitNotice {
	runner: Option<Arc<Runner>>,
	missing: Option<PathBuf>,
	/// the git that was asked for its version, and what it answered
	/// a good one is asked once and not whenever i come back to the window, because every question is logged
	asked: Option<(PathBuf, Result<Release, BinaryError>)>,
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
			let answer = asking.release_of(Tool::Git, &used).await;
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
		let Some((_, Err(BinaryError::TooOld(_, version)))) = &self.asked else {
			return None;
		};
		Some(format!(
			"Gooey is using Git {version} and needs {} or newer. With an older one an undo can lose what you staged. Get a new one with brew install git, then choose it here.",
			Release::oldest(Tool::Git)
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
		super::GitNotice,
		crate::{sandbox::Sandbox, ui::preferences::Preferences},
		gpui::{Entity, TestAppContext, VisualTestContext},
		std::{fs, path::Path, sync::Arc, thread, time::Duration},
	};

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
