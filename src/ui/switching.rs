use {
	super::{Gooey, announcement::Announcement, main_window::MainWindow, question::Question, quitting::Quitting},
	crate::{
		activities::{Activities, Job, Stops},
		command::Runner,
		settings::Settings,
		vcs::{Failure, Meaning, NoSwitch, Switch, Tool},
	},
	gpui::{
		App, AppContext, EntityId, FontWeight, InteractiveElement, ParentElement, SharedString, Styled, Text, Window, div,
		px,
	},
	gpui_component::{
		ActiveTheme, Icon, Sizable, WindowExt,
		button::{Button, ButtonVariants},
		dialog::DialogFooter,
		h_flex, v_flex,
	},
	gpui_kit_assets::IconName,
	std::{
		cell::Cell,
		path::{Path, PathBuf},
		rc::Rc,
		sync::Arc,
	},
};

/// the sheet before a repository is worked on with the other tool, and what follows a yes
pub struct Switching;

impl Switching {
	/// the name in a sentence, where jj goes by its full one
	pub fn name(tool: Tool) -> &'static str {
		match tool {
			Tool::Git => "Git",
			Tool::Jj => "Jujutsu",
		}
	}

	/// whether there is a jj to go over to, without which the app doesn't speak of it
	pub fn has_jj(runner: &Runner) -> bool {
		// a bare name is what is left where none was found
		runner.jj().is_absolute()
	}

	/// looks at a repository and asks with what was found, or says why it can't be
	/// `then` comes after the repository was opened anew everywhere
	pub fn ask(
		about: EntityId,
		folder: PathBuf,
		to: Tool,
		runner: Arc<Runner>,
		window: &mut Window,
		cx: &mut App,
		then: impl Fn(&mut App) + 'static,
	) {
		let allowed = Settings::current(cx).allowed;
		let looking = Arc::clone(&runner);
		let look = cx.background_spawn(async move { Switch::look(&folder, to, looking, &allowed).await });
		let asking = window.spawn(cx, async move |cx| {
			let found = look.await;
			cx.update(|window, cx| match found {
				_ if window.has_active_dialog(cx) => {}
				Ok(switch) => Self::confirm(switch, window, cx, move |switch, window, cx| {
					Self::carry_out(switch, runner, window, cx, then);
				}),
				Err(error) => Question::show_refusal(&error, window, cx, |_| {}),
			})
			.ok();
		});
		Gooey::ask_once(about, asking, window, cx);
	}

	fn icon(meaning: &Meaning) -> IconName {
		match meaning {
			Meaning::Stashes(_) => IconName::Archive,
			Meaning::Staged { .. } => IconName::List,
			Meaning::Untracked(_) | Meaning::Hidden(_) | Meaning::Edited(_) => IconName::File,
			Meaning::Hooks(_) | Meaning::Filters(_) => IconName::SquareTerminal,
			Meaning::Worktrees(_) => IconName::FolderGit2,
			Meaning::Unnamed(_) => IconName::Bookmark,
			Meaning::Merge | Meaning::NoBranch => IconName::GitBranch,
			Meaning::Nameless | Meaning::Unreadable => IconName::TriangleAlert,
		}
	}

	pub fn confirm(
		switch: Switch,
		window: &mut Window,
		cx: &mut App,
		yes: impl FnOnce(Switch, &mut Window, &mut App) + 'static,
	) {
		let name = switch.folder.file_name().unwrap_or(switch.folder.as_os_str()).display();
		let tool = Self::name(switch.to);
		let title = SharedString::from(format!("Use {tool} in \u{201c}{name}\u{201d}?"));
		let (text, foot) = match switch.to {
			Tool::Jj if switch.folder.join(".jj").exists() => (
				"Gooey uses Jujutsu here again, with the .jj folder that's already there.",
				"Your commits, branches and files stay as they are. You can switch back to Git in Settings.",
			),
			Tool::Jj => (
				"Adds a .jj folder next to .git.",
				"Your commits, branches and files stay as they are. You can switch back to Git in Settings.",
			),
			Tool::Git => (
				"Gooey uses Git here from now on. The .jj folder stays, with its undo history.",
				"Your commits, files and remotes stay. Bookmarks are branches again. You can switch back to Jujutsu in Settings.",
			),
		};
		let text = match switch.meanings.as_slice() {
			[] => String::from(text),
			_ => format!("{text} For this repository, that means:"),
		};
		let confirm = format!("Use {tool}");
		let rows =
			Rc::new(switch.meanings.iter().map(|meaning| (Self::icon(meaning), meaning.words())).collect::<Vec<_>>());
		let answer = Cell::new(Some((switch, yes)));
		// the sheet fades away after the yes, and a second one in that time is none
		let answer = Rc::new(move |window: &mut Window, cx: &mut App| {
			if let Some((switch, yes)) = answer.take() {
				window.close_dialog(cx);
				yes(switch, window, cx);
			}
		});
		window.open_alert_dialog(cx, move |alert, _, cx| {
			let theme = cx.theme();
			let rows = rows.iter().cloned().enumerate().map(|(place, (icon, (title, words)))| {
				let words = Text::new(("meaning", place).into(), words.into());
				let said = v_flex()
					.flex_1()
					.min_w_0()
					.child(div().font_weight(FontWeight::SEMIBOLD).child(title))
					.child(div().text_color(theme.muted_foreground).child(words));
				h_flex().items_start().gap_2().child(Icon::new(icon).small().flex_none().mt(px(2.))).child(said)
			});
			let rows = rows.collect::<Vec<_>>();
			let block =
				(!rows.is_empty()).then(|| v_flex().p_3().gap_3().rounded_md().bg(theme.muted).text_sm().children(rows));
			let (clicked, returned) = (answer.clone(), answer.clone());
			let confirm = Button::new("switch")
				.debug_selector(|| String::from("switch"))
				.label(confirm.clone())
				.primary()
				.on_click(move |_, window, cx| clicked(window, cx));
			alert
				.bg(Gooey::sheet(cx))
				.centered()
				.width(px(520.))
				.title(title.clone())
				.description(text.clone())
				.children(block)
				.child(div().text_sm().text_color(theme.muted_foreground).child(foot))
				.footer(DialogFooter::new().child(Gooey::cancel()).child(confirm))
				.on_ok(move |_, window, cx| {
					returned(window, cx);
					false
				})
		});
	}

	/// whether a change of mine is not over in any working tree that the repository keeps
	fn is_busy(folder: &Path, cx: &App) -> bool {
		let mut sessions = Quitting::sessions(cx);
		sessions.any(|session| {
			let session = session.read(cx);
			session.is_busy() && session.repository.is_kept_in(folder)
		})
	}

	fn carry_out(
		switch: Switch,
		runner: Arc<Runner>,
		window: &mut Window,
		cx: &mut App,
		then: impl FnOnce(&mut App) + 'static,
	) {
		if Self::is_busy(&switch.folder, cx) {
			return Question::show_refusal(&Failure::from(NoSwitch::Changing), window, cx, |_| {});
		}
		let folder = switch.folder.clone();
		let name = folder.file_name().unwrap_or(folder.as_os_str()).display().to_string();
		let to = switch.to;
		let tool = Self::name(to);
		let job = Job {
			key: format!("switch {}", folder.display()).into(),
			icon: IconName::ArrowLeftRight,
			doing: format!("Setting up {tool} in {name}"),
			failed: format!("Setting up {tool} failed: {name}"),
			stops: Stops::Never,
			explain: None,
		};
		let line = job.doing.clone();
		let done = format!("{name} uses {tool} now");
		let allowed = Settings::current(cx).allowed;
		let switched = Activities::start(
			job,
			&runner,
			cx,
			move |work| async move { switch.carry_out(Arc::clone(work.runner()), &allowed).await },
			move |_: &()| done,
		);
		let asked_in = window.window_handle();
		let switched = cx.spawn(async move |cx| {
			let switched = switched.await;
			// also where it failed, because jj can be there by then and only have missed a branch
			let is_switched = Tool::of(&folder).await == Some(to);
			cx.update(|cx| {
				if is_switched {
					MainWindow::follow_everywhere(&folder, &folder, cx);
				}
				then(cx);
				if let Some(Err(error)) = switched {
					let shown = asked_in.update(cx, |_, window, cx| Question::show_refusal(&error, window, cx, |_| {}));
					// the window can be closed by now
					if shown.is_err() {
						Announcement::failed(&folder, &error, cx);
					}
				}
			});
		});
		Quitting::wait_for(line, switched, cx);
	}
}
