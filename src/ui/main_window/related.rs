use {
	super::{Loaded, MainWindow, Open, SidebarRow},
	crate::{
		git::{Action, Allowed, Done, Repository},
		jj,
		ui::{
			CreateNewWorktree,
			open_menu::OpenMenu,
			question::Question,
			related::{RelatedKind, RelatedMenu, RelatedRow},
			row_menu::{Outline, RowMenu},
			session::{Finished, Session},
			worktree_sheet::WorktreeSheet,
		},
		vcs::{Failure, Tool},
	},
	gpui::{AnyElement, App, ClickEvent, Context, Entity, ParentElement, SharedString, Window, div, prelude::*},
	std::{
		ffi::OsString,
		iter,
		path::{Path, PathBuf},
	},
};

/// what can be done with the worktrees and the submodules in the sidebar
impl MainWindow {
	/// a worktree or a submodule, where a click picks the row and a double click opens it as a repository
	pub(super) fn related_row(&self, index: usize, row: &RelatedRow, open: &Open, cx: &Context<Self>) -> AnyElement {
		let (clicked, listed, main) = (row.clone(), row.clone(), cx.weak_entity());
		let hint = SharedString::from(row.hint());
		let drawn = SidebarRow {
			group: row.title(),
			index,
			depth: None,
			open: None,
			label: row.to_string().into(),
			icon: row.icon(),
			marks: Vec::new(),
			// the hint of the whole row has the words
			sign: row.sign().map(|(sign, _)| (sign, None)),
			arrives: false,
			selected: open.related.read(cx).picked.as_ref() == Some(&row.folder),
			on_click: Some(Box::new(cx.listener(move |this, click: &ClickEvent, window, cx| {
				let is_double = this.sidebar.clicked_twice(click, clicked.folder.as_os_str());
				this.pick_related(&clicked, window, cx);
				if is_double {
					this.follow_related(RelatedMenu::Open, &clicked, window, cx);
				}
			}))),
			drags: None,
			takes: None,
		};
		let about = SharedString::from(format!("{}/{}", row.title(), row.folder.display()));
		let drawn = div().id(index).tooltip(OpenMenu::hint(hint)).child(drawn);
		RowMenu::new(drawn, about, Outline::Sidebar, move |menu, _, _| RelatedMenu::filled(menu, &listed, &main))
			.into_any_element()
	}

	/// gives a row the keys of the sidebar, while the view beside it stays as it is
	pub(super) fn pick_related(&mut self, row: &RelatedRow, window: &mut Window, cx: &mut Context<Self>) {
		if let Some(open) = self.ready() {
			let folder = row.folder.clone();
			open.related.update(cx, |related, cx| {
				related.picked = Some(folder);
				cx.notify();
			});
			self.sidebar.focus.focus(window, cx);
		}
	}

	/// the row that has the keys of the sidebar in the place of a branch
	pub(super) fn picked_related(&self, cx: &App) -> Option<RelatedRow> {
		self.ready()?.related.read(cx).picked_row().cloned()
	}

	/// does what an entry of the menu of a row stands for
	pub fn follow_related(&mut self, entry: RelatedMenu, row: &RelatedRow, window: &mut Window, cx: &mut Context<Self>) {
		match (entry, &row.kind) {
			(RelatedMenu::Open, kind) if row.can_open() => {
				if let (RelatedKind::Submodule(_), Some(open)) = (kind, self.ready()) {
					self.outer.insert(row.folder.clone(), open.folder(cx));
				}
				self.open(row.folder.clone(), window, cx);
			}
			(RelatedMenu::Remove, _) if row.can_go() => self.ask_to_remove(row.folder.clone(), window, cx),
			(RelatedMenu::Initialize, RelatedKind::Submodule(submodule)) => {
				let initialize = Action::InitializeSubmodule(submodule.path.clone());
				self.begin_related(initialize, row, cx);
			}
			(RelatedMenu::Update, RelatedKind::Submodule(submodule)) => {
				let update = Action::UpdateSubmodule(submodule.path.clone());
				self.begin_related(update, row, cx);
			}
			(RelatedMenu::ShowInFinder, _) => cx.reveal_path(&row.folder),
			(RelatedMenu::OpenInTerminal, _) => {
				let folder = row.folder.clone();
				self.ask_repositories(window, cx, |view, _, cx| view.open_in_terminal(&folder, cx));
			}
			_ => {}
		}
	}

	fn begin_related(&self, action: Action, row: &RelatedRow, cx: &mut Context<Self>) {
		if let Some(open) = self.ready() {
			let folder = row.folder.clone();
			open.related.update(cx, |related, cx| related.begin(action, folder, cx));
		}
	}

	/// goes on after a change of a row that needs another answer of mine, or after its folder is gone
	pub(super) fn related_ended(
		&mut self,
		session: &Entity<Session>,
		finished: &Finished,
		window: &mut Window,
		cx: &mut Context<Self>,
	) {
		// one that ends after another repository was opened here says how in its own card
		let Some(open) = self.ready().filter(|open| open.session == *session) else {
			return;
		};
		let begun = open.related.update(cx, |related, _| related.ended(finished.ticket));
		let Some(folder) = begun else {
			return;
		};
		match &finished.result {
			// the card says already why nothing came of it
			Err(Failure::NotAsAgreed | Failure::NamesPrograms(_))
				if Session::drops_question(&session.downgrade(), window, cx) => {}
			// what was confirmed is not true anymore, so what is true now is asked about in its place
			Err(Failure::NotAsAgreed) => {
				session.update(cx, Session::dismiss_report);
				self.ask_to_remove(folder, window, cx);
			}
			Err(Failure::NamesPrograms(asked)) => {
				session.update(cx, Session::dismiss_report);
				self.ask_about_programs(asked.clone(), window, cx);
			}
			// what was typed there waits for the undo that brings the worktree back
			Ok(Done::Deleted(_)) => {
				let mut kept = self.kept.iter();
				if let Some(kept) = kept.position(|open| open.folder(cx) == folder) {
					let open = self.kept.remove(kept);
					self.keep_draft(&open, folder, cx);
				}
			}
			_ => {}
		}
	}

	/// brings up the question about the programs of a repository, whose yes opens it
	fn ask_about_programs(&mut self, asked: Allowed, window: &mut Window, cx: &mut Context<Self>) {
		self.put_aside(window, cx);
		self.open = Some(Loaded::Failed(Failure::NamesPrograms(asked)));
		cx.notify();
	}

	/// asks before a worktree goes, with everything that would go along as it is at this moment
	fn ask_to_remove(&mut self, folder: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
		let Some(open) = self.ready() else {
			return;
		};
		if let Some(name) = open.related.read(cx).workspace_in(&folder) {
			return self.ask_to_remove_workspace(name, folder, window, cx);
		}
		let (main, session) = (cx.weak_entity(), open.session.downgrade());
		// another repository can be open here by the time that the question is answered
		let related = open.related.clone();
		let looked = folder.clone();
		// a refusal is an answer like the others here, because one of them is a question
		let look = |repository: Repository| async move {
			let trees = repository.worktrees().await;
			let stake = repository.at_stake(&looked).await;
			Ok(trees.and_then(|trees| {
				let tree = trees.into_iter().find(|tree| tree.path == looked);
				Ok((tree.ok_or(Failure::NoSuchWorkingTree)?, stake?))
			}))
		};
		let asked = session.clone();
		Session::look(&asked, "Remove Worktree", window, cx, look, move |found, window, cx| match found {
			Ok((tree, stake)) => {
				let question = Question::remove_worktree(&tree, stake);
				question.ask(&session, window, cx, move |answer, _, cx| {
					let folder = folder.clone();
					related.update(cx, |related, cx| related.begin(answer.action, folder, cx));
				});
			}
			// the question about programs is no sheet of `Question`, so it has to look for itself whether it has its place
			Err(Failure::NamesPrograms(asked)) => {
				if Session::drops_question(&session, window, cx) {
					return;
				}
				let ask = |main: &mut Self, cx: &mut Context<Self>| main.ask_about_programs(asked, window, cx);
				main.update(cx, ask).ok();
			}
			Err(error) => {
				let report = |session: &mut Session, cx: &mut Context<Session>| session.give_up(error, cx);
				session.update(cx, report).ok();
			}
		});
	}

	/// the same for a workspace of jj, whose files are saved into its change before anything is asked
	fn ask_to_remove_workspace(&self, name: OsString, folder: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
		let Some(open) = self.ready() else {
			return;
		};
		let (related, session) = (open.related.clone(), open.session.downgrade());
		let asked = session.clone();
		let look = |repository: jj::Repository| async move { repository.leaving(&name).await };
		Session::look(&asked, "Remove Workspace", window, cx, look, move |leaving, window, cx| {
			Question::remove_workspace(leaving).ask(&session, window, cx, move |answer, _, cx| {
				let folder = folder.clone();
				related.update(cx, |related, cx| related.begin(answer.action, folder, cx));
			});
		});
	}

	pub(super) fn create_worktree(&mut self, _: &CreateNewWorktree, window: &mut Window, cx: &mut Context<Self>) {
		if let Some(open) = self.ready() {
			if self.tool(cx) == Tool::Jj {
				return WorktreeSheet::ask_jj(&open.session.downgrade(), None, window, cx);
			}
			let checked_out = Self::checked_out(open, cx);
			let references = open.session.read(cx).references.ready();
			let branch = references.and_then(|references| references.branch(&checked_out));
			let from = branch.unwrap_or(checked_out.into());
			WorktreeSheet::ask(&open.session.downgrade(), from, window, cx);
		}
	}

	/// the repositories around the one in a folder, the outermost first, as far as submodules were opened here one
	/// from the other
	pub(super) fn around(&self, folder: &Path) -> Vec<PathBuf> {
		let around = iter::successors(self.outer.get(folder), |outer| self.outer.get(*outer));
		let mut around = around.cloned().collect::<Vec<_>>();
		around.reverse();
		around
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{RelatedMenu, RelatedRow},
		crate::{
			command::{Effect, Invocation},
			git::{Action, Allowed, Hooks, NewWorktree, Repository, Side, SignOff, TreeBranch},
			sandbox::Sandbox,
			settings::{Hooked, SettingsFile},
			ui::{
				Commit, CreateNewWorktree, OpenInTerminal, ShowInFinder,
				announcement::Announcement,
				main_window::{Loaded, MainWindow, Section, branches::tests::Shown},
				preferences::Preferences,
				question::Question,
				session::Session,
			},
			vcs::Failure,
		},
		gpui::{
			AppContext, Entity, Modifiers, MouseButton, MouseDownEvent, MouseUpEvent, Pixels, Point, TestAppContext, px, size,
		},
		smol::channel,
		std::{
			fs,
			os::unix::fs::symlink,
			path::{Path, PathBuf},
			sync::Arc,
			thread,
			time::Duration,
		},
	};

	impl Shown<'_> {
		pub fn double_click(&mut self, selector: &'static str) {
			let position = self.place(selector);
			self.click_twice(position, Modifiers::none());
		}

		pub fn click_twice(&mut self, position: Point<Pixels>, modifiers: Modifiers) {
			for click_count in [1, 2] {
				self.cx.simulate_event(MouseDownEvent {
					position,
					button: MouseButton::Left,
					click_count,
					..MouseDownEvent::default()
				});
				self.cx.simulate_event(MouseUpEvent { position, button: MouseButton::Left, click_count, modifiers });
			}
		}

		/// waits until a repository is open here, with what the sidebar lists for it
		pub fn arrives(&mut self, folder: &Path) {
			self.until(&format!("in {folder:?}"), |shown| {
				shown.main.read_with(shown.cx, |main, cx| {
					let open = main.ready()?;
					let session = open.session.read(cx);
					let is_read = session.references.ready().is_some();
					(is_read && open.folder(cx) == folder).then_some(())
				})
			});
		}

		fn row(&mut self, folder: &Path) -> RelatedRow {
			self.until(&format!("a row for {folder:?}"), |shown| {
				shown.main.read_with(shown.cx, |main, cx| {
					let related = main.ready()?.related.read(cx);
					let mut rows = related.sections().flat_map(|(_, rows)| rows);
					rows.find(|row| row.folder == folder)
				})
			})
		}

		fn choose(&mut self, entry: RelatedMenu, folder: &Path) {
			let row = self.row(folder);
			self.main.update_in(self.cx, |main, window, cx| main.follow_related(entry, &row, window, cx));
		}

		fn until_asked(&mut self) {
			self.until("asked", |shown| shown.asks().then_some(()));
		}

		/// the programs that the window asks about
		fn until_named(&mut self) -> Allowed {
			self.until("asked about programs", |shown| {
				shown.main.read_with(shown.cx, |main, _| match &main.open {
					Some(Loaded::Failed(Failure::NamesPrograms(asked))) => Some(asked.clone()),
					_ => None,
				})
			})
		}

		fn steps(&self, folder: &Path) -> Vec<String> {
			self.main.read_with(self.cx, |main, _| {
				let around = main.around(folder).into_iter();
				around.map(|step| step.display().to_string()).collect()
			})
		}
	}

	#[test]
	fn follow_related_test_terminal_opens_in_the_worktree_that_is_open_by_every_way_there_and_finder_is_offered() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("where");
		let tree = sandbox.linked_tree(&folder, "tree", "other");
		let asked = sandbox.root().join("asked");
		let open = format!("#!/bin/sh\npwd -P >> '{}'\n", asked.display());
		fs::write(sandbox.root().join("open"), open).expect("written");
		Sandbox::make_executable(&sandbox.root().join("open"));
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(&sandbox, &folder, &mut app);
		shown.arrives(&folder);
		enum Way {
			DoubleClick,
			Menu,
			Return,
		}
		let ways = [
			(&tree, "Worktrees tree", Way::DoubleClick),
			(&folder, "Worktrees where", Way::Menu),
			(&tree, "Worktrees tree", Way::Return),
			(&folder, "Worktrees where", Way::DoubleClick),
		];
		let mut opened = Vec::new();
		for (place, (to, row, way)) in ways.into_iter().enumerate() {
			// the keyboard is in the file list, which is not drawn anymore once the other one is open
			shown.cx.simulate_keystrokes("cmd-1");
			match way {
				Way::DoubleClick => shown.double_click(row),
				Way::Menu => {
					shown.open_menu(row);
					shown.cx.simulate_keystrokes("down enter");
				}
				Way::Return => {
					shown.click(row, Modifiers::none());
					shown.cx.simulate_keystrokes("enter");
				}
			}
			shown.arrives(to);
			// the test platform has no reveal, so which folder the finder shows is not attacked here
			let can_show = shown.cx.update(|window, cx| window.is_action_available(&ShowInFinder, cx));
			assert!(can_show, "after way {place}");
			shown.cx.dispatch_action(OpenInTerminal);
			shown.until("asked", |_| {
				let lines = fs::read_to_string(&asked).ok()?;
				(lines.lines().count() > place).then_some(())
			});
			opened.push(to.display().to_string());
		}
		let lines = fs::read_to_string(&asked).expect("asked");
		assert_eq!(lines.lines().collect::<Vec<_>>(), opened);
	}

	#[test]
	fn follow_related_test_submodule_opens_by_mouse_and_by_return_and_the_bar_leads_back() {
		let sandbox = Sandbox::new().allowing_local_clones();
		let outer = sandbox.with_cloned_submodule("inner");
		let inner = outer.join("inner");
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(&sandbox, &outer, &mut app);
		shown.double_click("Submodules inner");
		shown.arrives(&inner);
		assert_eq!(shown.steps(&inner), [outer.display().to_string()]);
		let step: &'static str = Box::leak(format!("step {}", outer.display()).into_boxed_str());
		shown.click(step, Modifiers::none());
		shown.arrives(&outer);
		assert_eq!(shown.steps(&outer), Vec::<String>::new());
		// down from the last branch, which is the one of the remote
		shown.click("Remotes main", Modifiers::none());
		shown.cx.simulate_keystrokes("down");
		let picked =
			|shown: &mut Shown| shown.main.read_with(shown.cx, |main, cx| main.picked_related(cx).map(|row| row.folder));
		assert_eq!(picked(&mut shown), Some(inner.clone()));
		shown.cx.simulate_keystrokes("up");
		assert_eq!(picked(&mut shown), None);
		shown.cx.simulate_keystrokes("down enter");
		shown.arrives(&inner);
	}

	#[test]
	fn around_test_bar_still_leads_back_after_the_repository_around_a_submodule_moved() {
		let sandbox = Sandbox::new().allowing_local_clones();
		let outer = sandbox.with_cloned_submodule("inner");
		let to = sandbox.root().join("moved");
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(&sandbox, &outer, &mut app);
		shown.double_click("Submodules inner");
		shown.arrives(&outer.join("inner"));
		fs::rename(&outer, &to).expect("moved");
		shown.main.update_in(shown.cx, |main, window, cx| main.follow_move(&outer, &to, window, cx));
		shown.arrives(&to.join("inner"));
		assert_eq!(shown.steps(&to.join("inner")), [to.display().to_string()]);
	}

	#[test]
	fn section_test_closed_heading_hides_its_rows_also_in_the_next_window() {
		let sandbox = Sandbox::new().allowing_local_clones();
		let outer = sandbox.with_cloned_submodule("inner");
		for closes in [true, false] {
			let mut app = TestAppContext::single();
			let mut shown = Shown::new(&sandbox, &outer, &mut app);
			shown.row(&outer.join("inner"));
			shown.place("heading Submodules");
			assert_eq!(shown.cx.debug_bounds("Submodules inner").is_some(), closes);
			if closes {
				shown.click("heading Submodules", Modifiers::none());
				assert!(shown.cx.debug_bounds("Submodules inner").is_none());
				shown.until("saved", |_| {
					let settings = fs::read_to_string(sandbox.root().join("settings.json"));
					settings.ok()?.contains("Submodules").then_some(())
				});
			}
		}
	}

	#[test]
	fn related_row_test_line_of_an_open_menu_is_around_the_worktree_or_the_heading_it_is_about() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("lined");
		sandbox.linked_tree(&folder, "tree", "other");
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(&sandbox, &folder, &mut app);
		for row in ["Worktrees tree", "heading Worktrees"] {
			shown.open_menu(row);
			let line = shown.cx.debug_bounds("menu outline").expect("a line");
			let around = shown.cx.debug_bounds(row).expect("a row");
			assert!(around.contains(&line.center()), "{row}");
			shown.cx.simulate_keystrokes("escape");
			assert_eq!(shown.cx.debug_bounds("menu outline"), None, "{row}");
		}
		// the menu picks nothing, and the one of the heading asks for a new worktree
		shown.main.read_with(shown.cx, |main, cx| {
			assert_eq!(main.picked_related(cx), None);
		});
		shown.open_menu("heading Worktrees");
		shown.cx.simulate_keystrokes("down enter");
		shown.until_asked();
	}

	#[test]
	fn ask_to_remove_test_nothing_at_stake_goes_with_return_and_comes_back_with_undo() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("plain");
		let tree = sandbox.linked_tree(&folder, "tree", "other");
		let start = sandbox.snapshot(&tree);
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(&sandbox, &folder, &mut app);
		// one that was looked at before stays behind in the window
		shown.double_click("Worktrees tree");
		shown.arrives(&tree);
		shown.main.update_in(shown.cx, |main, window, cx| main.open(folder.clone(), window, cx));
		shown.arrives(&folder);
		shown.click("Worktrees tree", Modifiers::none());
		shown.cx.simulate_keystrokes("backspace");
		shown.until_asked();
		shown.cx.simulate_keystrokes("escape");
		shown.settle();
		assert!(tree.exists());
		shown.cx.simulate_keystrokes("backspace");
		shown.until_asked();
		shown.cx.simulate_keystrokes("enter");
		shown.settle();
		assert!(!tree.exists());
		shown.main.read_with(shown.cx, |main, cx| {
			assert!(main.kept.iter().all(|open| open.folder(cx) != tree));
		});
		shown.cx.simulate_keystrokes("cmd-z");
		shown.settle();
		assert_eq!(sandbox.snapshot(&tree), start);
	}

	#[test]
	fn related_ended_test_message_i_typed_in_a_worktree_is_there_after_its_removal_was_undone() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("typed");
		let tree = sandbox.linked_tree(&folder, "tree", "other");
		let message = (String::from("Subject"), String::from("Body"));
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(&sandbox, &folder, &mut app);
		shown.arrives(&folder);
		shown.open(&tree);
		shown.main.update_in(shown.cx, |main, window, cx| {
			let working_copy = &main.ready().expect("open").working_copy;
			let commit_area = working_copy.read(cx).commit_area().expect("an area").clone();
			commit_area.update(cx, |area, cx| area.fill(&message, window, cx));
		});
		shown.open(&folder);
		shown.choose(RelatedMenu::Remove, &tree);
		shown.until_asked();
		shown.cx.simulate_keystrokes("enter");
		shown.settle();
		assert!(!tree.exists());
		shown.cx.simulate_keystrokes("cmd-z");
		shown.settle();
		shown.open(&tree);
		let typed = shown.main.read_with(shown.cx, |main, cx| {
			let working_copy = &main.ready().expect("open").working_copy;
			working_copy.read(cx).commit_area().expect("an area").read(cx).typed(cx)
		});
		assert_eq!(typed, message);
	}

	#[test]
	fn pick_related_test_branch_has_the_keys_again_once_the_picked_worktree_is_gone() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("picked");
		sandbox.git(&folder, &["branch", "topic"]);
		let tree = sandbox.linked_tree(&folder, "tree", "other");
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(&sandbox, &folder, &mut app);
		shown.click("Branches topic", Modifiers::none());
		shown.click("Worktrees tree", Modifiers::none());
		shown.cx.simulate_keystrokes("backspace");
		shown.until_asked();
		shown.cx.simulate_keystrokes("enter");
		shown.until("marked again", |shown| {
			shown.main.read_with(shown.cx, |main, cx| {
				let picked = main.picked(main.ready()?, cx)?;
				(picked == "refs/heads/topic").then_some(())
			})
		});
		assert!(!tree.exists());
		shown.cx.simulate_keystrokes("backspace");
		shown.until_asked();
	}

	#[test]
	fn ask_to_remove_test_what_came_after_the_warning_is_shown_before_anything_goes() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("warned");
		let tree = sandbox.linked_tree(&folder, "tree", "other");
		fs::write(tree.join("one"), "mine\n").expect("written");
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(&sandbox, &folder, &mut app);
		shown.choose(RelatedMenu::Remove, &tree);
		shown.until_asked();
		shown.place("item one");
		// a red button wants to be pressed itself
		shown.cx.simulate_keystrokes("enter");
		shown.settle();
		assert!(shown.asks() && tree.exists());
		fs::write(tree.join("two"), "mine too\n").expect("written");
		shown.click("yes", Modifiers::none());
		shown.place("item two");
		assert!(tree.join("one").exists() && tree.join("two").exists());
		shown.click("yes", Modifiers::none());
		shown.until("gone", |_| (!tree.exists()).then_some(()));
	}

	#[test]
	fn ask_to_remove_workspace_test_added_by_name_and_gone_after_i_saw_what_came_since_the_question() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("clone");
		sandbox.jj_commit(&folder, "base");
		fs::write(folder.join(".gitignore"), "built\n").expect("written");
		sandbox.jj_commit(&folder, "rules");
		let mut app = TestAppContext::single();
		let mut shown = Shown::with_jj(&sandbox, &folder, &mut app);
		shown.until("names", |shown| {
			let session = shown.main.read_with(shown.cx, |main, _| main.session().cloned())?;
			session.read_with(shown.cx, |session, _| session.references.ready().map(drop))
		});
		shown.main.update_in(shown.cx, |main, window, cx| main.create_worktree(&CreateNewWorktree, window, cx));
		shown.until_asked();
		shown.cx.simulate_input("hot fix");
		shown.cx.simulate_keystrokes("enter");
		let beside = folder.with_file_name("clone-hot fix");
		shown.until("added", |_| beside.join(".git").exists().then_some(()));
		fs::write(beside.join("built"), "1\n").expect("written");
		shown.choose(RelatedMenu::Remove, &beside);
		shown.until_asked();
		shown.place("item built");
		// a red button wants to be pressed itself
		shown.cx.simulate_keystrokes("enter");
		shown.settle();
		assert!(shown.asks() && beside.exists());
		fs::create_dir(beside.join("inner")).expect("a folder");
		sandbox.jj(&beside.join("inner"), &["git", "init"]);
		shown.click("yes", Modifiers::none());
		shown.place("item inner/");
		assert!(beside.join("built").exists());
		shown.click("yes", Modifiers::none());
		shown.until("gone", |_| (!beside.exists()).then_some(()));
	}

	#[test]
	fn related_ended_test_programs_of_a_submodule_are_asked_about_and_run_only_after_a_yes() {
		let sandbox = Sandbox::new().allowing_local_clones();
		let outer = sandbox.with_cloned_submodule("inner");
		let inner = outer.join("inner");
		sandbox.set(&inner, "filter.new.clean", "touch ../../ran; cat");
		fs::write(inner.join(".gitattributes"), "* filter=new\n").expect("written");
		fs::write(inner.join("file"), "changed\n").expect("written");
		let ran = sandbox.root().join("ran");
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(&sandbox, &outer, &mut app);
		shown.choose(RelatedMenu::Update, &inner);
		let asked = shown.until_named();
		assert_eq!(asked.folder, inner);
		assert!(!ran.exists());
		shown.main.update_in(shown.cx, |main, window, cx| main.allow(asked, window, cx));
		shown.arrives(&inner);
		// the repository around it knows of the permission as well
		shown.main.update_in(shown.cx, |main, window, cx| main.open(outer.clone(), window, cx));
		shown.arrives(&outer);
		// it comes back as it was left, and reads its rows anew
		shown.until("allowed there", |shown| {
			let (_, words) = shown.row(&inner).sign()?;
			(words == "Uncommitted changes inside").then_some(())
		});
	}

	#[test]
	fn follow_related_test_address_that_starts_a_program_is_asked_about_before_it_is_used() {
		let sandbox = Sandbox::new().allowing_local_clones();
		let outer = sandbox.with_submodule_in("inner");
		let modules = "[submodule \"inner\"]\n\tpath = inner\n\turl = ext::touch ran\n";
		fs::write(outer.join(".gitmodules"), modules).expect("written");
		let settings = sandbox.text(&outer, &["config", "--local", "--list"]);
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(&sandbox, &outer, &mut app);
		shown.choose(RelatedMenu::Initialize, &outer.join("inner"));
		let asked = shown.until_named();
		assert_eq!(asked.folder, outer);
		assert_eq!(asked.programs.len(), 1);
		assert_eq!(asked.programs[0].program, "ext::touch ran");
		assert_eq!(sandbox.text(&outer, &["config", "--local", "--list"]), settings);
		// a yes opens the repository again, and only then the same click goes through
		shown.main.update_in(shown.cx, |main, window, cx| main.allow(asked, window, cx));
		shown.arrives(&outer);
		shown.choose(RelatedMenu::Initialize, &outer.join("inner"));
		shown.until("initialized", |_| {
			let now = sandbox.text(&outer, &["config", "--local", "--list"]);
			now.contains("submodule.inner.url=ext::touch ran").then_some(())
		});
		assert!(!outer.join("ran").exists());
	}

	#[test]
	fn create_worktree_test_name_and_return_make_it_beside_the_repository_and_undo_takes_it_back() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("app", &[("file", b"1\n")]);
		let start = sandbox.snapshot(&folder);
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(&sandbox, &folder, &mut app);
		shown.arrives(&folder);
		shown.main.update_in(shown.cx, |main, window, cx| main.create_worktree(&CreateNewWorktree, window, cx));
		shown.until_asked();
		// nothing is made without a name
		shown.cx.simulate_keystrokes("enter");
		shown.settle();
		assert!(shown.asks());
		shown.cx.simulate_input("new/one");
		shown.cx.simulate_keystrokes("enter");
		assert!(!shown.asks());
		shown.settle();
		let tree = sandbox.root().join("app-new-one");
		assert_eq!(sandbox.text(&tree, &["branch", "--show-current"]), "new/one");
		shown.row(&tree);
		shown.place("heading Worktrees");
		shown.cx.simulate_keystrokes("cmd-z");
		shown.settle();
		assert!(!tree.exists());
		assert_eq!(sandbox.snapshot(&folder), start);
		shown.until("no section", |shown| {
			let heading = shown.cx.debug_bounds("heading Worktrees");
			heading.is_none().then_some(())
		});
	}

	#[test]
	fn ask_to_remove_test_question_or_sheet_about_a_repository_that_i_left_is_dropped_and_said() {
		for (asked, names_program) in [("Remove Worktree", false), ("Remove Worktree", true), ("Add New Worktree", false)] {
			let sandbox = Sandbox::new();
			let folder = sandbox.with_other_branch("left");
			let tree = sandbox.linked_tree(&folder, "tree", "other");
			if names_program {
				sandbox.git(&folder, &["config", "extensions.worktreeConfig", "true"]);
				let program = ["config", "--worktree", "filter.planted.clean", "cat"];
				sandbox.git(&tree, &program);
			}
			let other = sandbox.committed("shown", &[("file", b"1\n")]);
			let mut app = TestAppContext::single();
			let mut shown = Shown::new(&sandbox, &folder, &mut app);
			shown.open(&folder);
			shown.main.update_in(shown.cx, |main, window, cx| {
				match asked {
					"Remove Worktree" => main.ask_to_remove(tree.clone(), window, cx),
					_ => main.create_worktree(&CreateNewWorktree, window, cx),
				}
				main.open(other.clone(), window, cx);
			});
			let told = shown.until("told", |shown| {
				let told = Announcement::told(shown.cx);
				(!told.is_empty()).then_some(told)
			});
			assert_eq!(told, [format!("left: {}", Failure::NotAsked(asked))]);
			shown.arrives(&other);
			assert!(!shown.asks());
			shown.open(&folder);
			shown.settle();
			assert!(!shown.asks());
			assert_eq!(Announcement::told(shown.cx).len(), 1);
			assert!(tree.exists());
		}
	}

	#[test]
	fn related_ended_test_question_that_comes_back_behind_an_open_sheet_is_not_lost_without_a_word() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("covered");
		let tree = sandbox.linked_tree(&folder, "tree", "other");
		fs::write(tree.join("one"), "mine\n").expect("written");
		let goes_on = sandbox.root().join("goes on");
		Sandbox::with_hook(&folder, "pre-commit", &Sandbox::waits_for(&goes_on));
		fs::write(folder.join("file"), "2\n").expect("written");
		sandbox.git(&folder, &["add", "file"]);
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(&sandbox, &folder, &mut app);
		shown.arrives(&folder);
		let commit = Action::Commit(String::from("mine"), SignOff::No, Hooks::Run);
		shown.main.update(shown.cx, |main, cx| main.act(commit, cx));
		shown.choose(RelatedMenu::Remove, &tree);
		shown.until_asked();
		shown.click("yes", Modifiers::none());
		// what was confirmed is not true anymore once the removal has its turn, and by then i am in another sheet
		fs::write(tree.join("two"), "mine too\n").expect("written");
		shown.main.update_in(shown.cx, |main, window, cx| {
			let session = main.ready().expect("open").session.downgrade();
			Session::ask(&session, Question::fetch(), window, cx);
		});
		assert!(shown.asks());
		fs::write(&goes_on, "").expect("written");
		shown.settle();
		shown.cx.simulate_keystrokes("escape");
		shown.settle();
		assert!(tree.join("one").exists());
		let card = shown.session(|session| session.report.clone().and_then(Result::err));
		assert!(shown.asks() || card.is_some(), "the worktree is still there, and nothing says so");
	}

	#[test]
	fn related_ended_test_question_about_programs_does_not_take_the_window_from_under_a_sheet() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("covered");
		let tree = sandbox.linked_tree(&folder, "tree", "other");
		let goes_on = sandbox.root().join("goes on");
		Sandbox::with_hook(&folder, "pre-commit", &Sandbox::waits_for(&goes_on));
		fs::write(folder.join("file"), "2\n").expect("written");
		sandbox.git(&folder, &["add", "file"]);
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(&sandbox, &folder, &mut app);
		shown.arrives(&folder);
		let commit = Action::Commit(String::from("mine"), SignOff::No, Hooks::Run);
		shown.main.update(shown.cx, |main, cx| main.act(commit, cx));
		shown.choose(RelatedMenu::Remove, &tree);
		shown.until_asked();
		shown.click("yes", Modifiers::none());
		sandbox.git(&folder, &["config", "extensions.worktreeConfig", "true"]);
		sandbox.git(&tree, &["config", "--worktree", "filter.planted.clean", "cat"]);
		let session = shown.main.update_in(shown.cx, |main, window, cx| {
			let session = main.ready().expect("open").session.clone();
			Session::ask(&session.downgrade(), Question::fetch(), window, cx);
			session
		});
		assert!(shown.asks());
		fs::write(&goes_on, "").expect("written");
		shown.until("over", |shown| (!session.read_with(shown.cx, |session, _| session.is_busy())).then_some(()));
		shown.cx.run_until_parked();
		assert!(tree.exists() && shown.asks());
		let is_there = shown.main.read_with(shown.cx, |main, _| main.session() == Some(&session));
		assert!(is_there, "the sheet about the repository is open over another question");
	}

	#[test]
	fn ask_to_remove_test_backspace_twice_asks_once_so_that_cancel_leaves_no_second_question() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("twice");
		let tree = sandbox.linked_tree(&folder, "tree", "other");
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(&sandbox, &folder, &mut app);
		shown.click("Worktrees tree", Modifiers::none());
		// looking into a large worktree takes seconds in which nothing shows that the first one was heard
		shown.cx.simulate_keystrokes("backspace backspace");
		shown.until_asked();
		for _ in 0..50 {
			thread::sleep(Duration::from_millis(20));
			shown.cx.run_until_parked();
		}
		shown.cx.simulate_keystrokes("escape");
		shown.settle();
		assert!(tree.exists());
		assert!(!shown.asks(), "asked again after the answer was no");
	}

	#[test]
	fn follow_related_test_worktree_of_a_submodule_leads_back_to_the_submodule_itself() {
		let sandbox = Sandbox::new().allowing_local_clones();
		let inner = sandbox.with_cloned_submodule("inner").join("inner");
		sandbox.git(&inner, &["worktree", "add", "--quiet", "-b", "x", "../../tree"]);
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(&sandbox, &sandbox.root().join("tree"), &mut app);
		shown.double_click("Worktrees inner");
		shown.arrives(&inner);
	}

	#[test]
	fn create_worktree_test_new_one_where_another_one_was_runs_its_hooks_until_i_tick_the_box() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("app", &[("file", b"1\n")]);
		let tree = sandbox.root().join("app-topic");
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(&sandbox, &folder, &mut app);
		shown.arrives(&folder);
		shown.main.update(shown.cx, |main, cx| {
			let file = main.settings_file.as_ref().ok().cloned();
			cx.set_global(file.expect("settings"));
		});
		let creates = |shown: &mut Shown| {
			shown.main.update_in(shown.cx, |main, window, cx| main.create_worktree(&CreateNewWorktree, window, cx));
			shown.until_asked();
			shown.cx.simulate_input("topic");
			shown.cx.simulate_keystrokes("enter");
			shown.settle();
			assert!(tree.exists());
		};
		let skips = |shown: &mut Shown| shown.cx.update(|_, cx| SettingsFile::skips_hooks(&tree, Hooked::Commit, cx));
		creates(&mut shown);
		assert!(!skips(&mut shown));
		shown.cx.update(|_, cx| SettingsFile::skip_hooks(&tree, Hooked::Commit, true, cx));
		shown.choose(RelatedMenu::Remove, &tree);
		shown.until_asked();
		shown.cx.simulate_keystrokes("enter");
		shown.settle();
		assert!(!tree.exists());
		sandbox.git(&folder, &["branch", "-D", "topic"]);
		creates(&mut shown);
		assert!(!skips(&mut shown));
	}

	#[test]
	fn create_worktree_test_neither_an_undone_removal_nor_a_refused_folder_takes_a_tick_away() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("ticked");
		let tree = sandbox.linked_tree(&folder, "tree", "other");
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(&sandbox, &folder, &mut app);
		shown.arrives(&folder);
		shown.main.update(shown.cx, |main, cx| {
			let file = main.settings_file.as_ref().ok().cloned();
			cx.set_global(file.expect("settings"));
			SettingsFile::skip_hooks(&tree, Hooked::Commit, true, cx);
		});
		let skips = |shown: &mut Shown| shown.cx.update(|_, cx| SettingsFile::skips_hooks(&tree, Hooked::Commit, cx));
		shown.choose(RelatedMenu::Remove, &tree);
		shown.until_asked();
		shown.cx.simulate_keystrokes("enter");
		shown.settle();
		assert!(!tree.exists());
		shown.cx.simulate_keystrokes("cmd-z");
		shown.settle();
		assert!(tree.exists() && skips(&mut shown));
		let taken =
			Action::CreateWorktree(NewWorktree { folder: tree.clone(), branch: TreeBranch::Existing("main".into()) });
		shown.main.update(shown.cx, |main, cx| {
			let session = main.ready().expect("open").session.clone();
			session.update(cx, |session, cx| session.act(taken, cx));
		});
		shown.settle();
		assert!(skips(&mut shown));
	}

	impl Sandbox {
		/// a filter that leaves a line in a file each time git runs it, and then waits for as long as the second file
		/// is there
		fn counting(&self, folder: &Path, scope: &'static str) -> (PathBuf, PathBuf) {
			let [trace, holds] = ["trace", "holds"].map(|name| self.root().join(name));
			let program = format!(
				"echo ran >> '{}'; {}; cat",
				trace.display(),
				Self::waits_while(&format!("[ -e '{}' ]", holds.display()))
			);
			for setting in ["filter.counted.clean", "filter.counted.smudge"] {
				let set = Invocation::git(Effect::Writes, folder, &["config", scope]);
				assert!(self.run(set.option(setting, &program)).succeeded());
			}
			fs::write(folder.join(".gitattributes"), "file filter=counted\n").expect("written");
			(trace, holds)
		}

		fn runs(trace: &Path) -> usize {
			fs::read_to_string(trace).map_or(0, |trace| trace.lines().count())
		}
	}

	impl Shown<'_> {
		fn goes_to(&mut self, folder: &Path) {
			self.main.update_in(self.cx, |main, window, cx| main.open(folder.to_path_buf(), window, cx));
			self.until("open", |shown| {
				shown.main.read_with(shown.cx, |main, cx| (main.ready()?.folder(cx) == folder).then_some(()))
			});
		}

		fn says_yes(&mut self) {
			let asked = self.until_named();
			self.main.update_in(self.cx, |main, window, cx| main.allow(asked.clone(), window, cx));
			self.arrives(&asked.folder);
		}

		fn stops_allowing(&mut self) {
			self.main.update_in(self.cx, |main, window, cx| main.show(Section::Settings, window, cx));
			// a longer path of the sandbox takes more lines and moves the button down, and a click does not scroll
			self.cx.simulate_resize(size(px(1200.), px(1400.)));
			Preferences::click("stop allowing", self.cx);
			self.until_named();
		}

		/// long enough for a program that must not run to have run
		fn lives(&mut self) {
			for _ in 0..100 {
				self.cx.run_until_parked();
				thread::sleep(Duration::from_millis(5));
			}
		}
	}

	#[test]
	fn allow_test_repository_around_a_submodule_that_is_still_read_knows_what_i_took_back() {
		let sandbox = Sandbox::new().allowing_local_clones();
		let (outer, inner) = sandbox.with_submodule_ahead();
		let (trace, holds) = sandbox.counting(&inner, "--local");
		fs::write(inner.join("file"), "changed\n").expect("written");
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(&sandbox, &inner, &mut app);
		shown.says_yes();
		shown.settle();
		let before = Sandbox::runs(&trace);
		fs::write(&holds, "").expect("written");
		shown.goes_to(&outer);
		shown.until("began", |_| (Sandbox::runs(&trace) > before).then_some(()));
		shown.goes_to(&inner);
		shown.stops_allowing();
		fs::remove_file(&holds).expect("mine");
		shown.lives();
		let runs = Sandbox::runs(&trace);
		shown.open(&outer);
		shown.settle();
		shown.lives();
		assert_eq!(Sandbox::runs(&trace), runs, "ran without a new yes");
	}

	#[test]
	fn allow_test_worktree_that_git_lists_through_a_link_is_asked_about_again_before_it_is_removed() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("main one");
		sandbox.git(&folder, &["config", "extensions.worktreeConfig", "true"]);
		let [first, real] = ["first", "real"].map(|name| sandbox.root().join(name));
		fs::create_dir(&first).expect("a folder");
		let add = Invocation::git(Effect::Writes, &folder, &["worktree", "add", "--quiet"]);
		let add = add.operand(first.join("tree"));
		let add = add.and_then(|add| add.operand("other")).expect("names");
		assert!(sandbox.run(add).succeeded());
		fs::rename(&first, &real).expect("renamed");
		symlink(&real, &first).expect("a link");
		let (listed, tree) = (sandbox.trees_of(&folder)[1].clone(), real.join("tree"));
		assert_ne!(listed, tree);
		let (trace, _) = sandbox.counting(&tree, "--worktree");
		fs::write(tree.join("file"), "changed\n").expect("written");
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(&sandbox, &tree, &mut app);
		shown.says_yes();
		shown.open(&folder);
		shown.row(&listed);
		shown.goes_to(&tree);
		shown.settle();
		shown.stops_allowing();
		let runs = Sandbox::runs(&trace);
		assert!(runs > 0);
		shown.open(&folder);
		shown.settle();
		shown.choose(RelatedMenu::Remove, &listed);
		assert_eq!(shown.until_named().folder, tree);
		assert_eq!(Sandbox::runs(&trace), runs, "ran without a new yes");
	}

	#[test]
	fn allow_test_change_that_waits_in_the_repository_around_a_submodule_does_not_run_what_i_took_back() {
		let sandbox = Sandbox::new().allowing_local_clones();
		let (outer, inner) = sandbox.with_submodule_ahead();
		let (trace, _) = sandbox.counting(&inner, "--local");
		let goes_on = sandbox.root().join("goes on");
		Sandbox::with_hook(&outer, "pre-commit", &Sandbox::waits_for(&goes_on));
		fs::write(outer.join("file"), "staged\n").expect("written");
		sandbox.git(&outer, &["add", "file"]);
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(&sandbox, &inner, &mut app);
		shown.says_yes();
		shown.open(&outer);
		shown.row(&inner);
		let session = shown.main.read_with(shown.cx, |main, _| main.session().cloned());
		let session = session.expect("open");
		let commit = Action::Commit(String::from("slow"), SignOff::No, Hooks::Run);
		session.update(shown.cx, |session, cx| session.act(commit, cx));
		shown.choose(RelatedMenu::Update, &inner);
		shown.goes_to(&inner);
		shown.settle();
		shown.stops_allowing();
		let runs = Sandbox::runs(&trace);
		fs::write(&goes_on, "").expect("written");
		shown.until("over", |shown| {
			let is_busy = session.read_with(shown.cx, |session, _| session.is_busy());
			(!is_busy).then_some(())
		});
		assert_eq!(Sandbox::runs(&trace), runs, "ran without a new yes");
	}

	#[test]
	fn allow_test_question_that_git_still_looks_at_runs_nothing_that_i_took_back() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("looked at", &[("file", b"1\n")]);
		let (trace, _) = sandbox.counting(&folder, "--local");
		fs::write(folder.join("file"), "changed\n").expect("written");
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(&sandbox, &folder, &mut app);
		shown.says_yes();
		shown.settle();
		let session = shown.main.read_with(shown.cx, |main, _| main.session().map(Entity::downgrade));
		let session = session.expect("open");
		let (goes_on, waits) = channel::bounded::<()>(1);
		let (ended, end) = channel::bounded(1);
		shown.cx.update(|window, cx| {
			let look = move |repository: Repository| async move {
				waits.recv().await.ok();
				let looked = repository.diff(Side::Unstaged, &[]).await;
				ended.send(looked.is_err()).await.ok();
				looked
			};
			Session::look(&session, "Discard", window, cx, look, |_, _, _| {});
		});
		shown.stops_allowing();
		let runs = Sandbox::runs(&trace);
		goes_on.try_send(()).expect("it waits");
		let is_refused = shown.until("looked", |_| end.try_recv().ok());
		assert!(is_refused);
		assert_eq!(Sandbox::runs(&trace), runs, "ran without a new yes");
	}

	#[test]
	fn allow_test_other_window_runs_nothing_that_i_took_back_and_asks_as_well() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("in both", &[("file", b"1\n")]);
		let (trace, _) = sandbox.counting(&folder, "--local");
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(&sandbox, &folder, &mut app);
		shown.says_yes();
		shown.settle();
		let repository = shown.main.read_with(shown.cx, |main, cx| {
			let repository = &main.ready().expect("open").session.read(cx).repository;
			let (runner, allowed) = (Arc::clone(repository.runner()), &main.settings.allowed);
			smol::block_on(Repository::open(&folder, runner, allowed)).expect("allowed")
		});
		// what a window for blame holds as well, which never opens the repository again
		let session = shown.cx.update(|_, cx| cx.new(|cx| Session::new(repository, cx)));
		let is_read = |shown: &mut Shown| session.read_with(shown.cx, |session, _| session.status.ready().map(|_| ()));
		shown.until("read", is_read);
		shown.stops_allowing();
		let runs = Sandbox::runs(&trace);
		fs::write(folder.join("file"), "changed\n").expect("written");
		session.update(shown.cx, Session::refresh);
		let asked = shown.until("asked", |shown| session.read_with(shown.cx, |session, _| session.asks_for().cloned()));
		assert_eq!(asked.folder, folder);
		assert_eq!(Sandbox::runs(&trace), runs, "ran without a new yes");
	}

	#[test]
	fn allow_test_message_that_was_committed_around_a_submodule_does_not_come_back() {
		for commits in [false, true] {
			let sandbox = Sandbox::new().allowing_local_clones();
			let (outer, inner) = sandbox.with_submodule_ahead();
			sandbox.counting(&inner, "--local");
			let goes_on = sandbox.root().join("goes on");
			Sandbox::with_hook(&outer, "pre-commit", &Sandbox::waits_for(&goes_on));
			fs::write(outer.join("file"), "staged\n").expect("written");
			sandbox.git(&outer, &["add", "file"]);
			let head = sandbox.text(&outer, &["rev-parse", "HEAD"]);
			let message = (String::from("Outer words"), String::from("More"));
			let mut app = TestAppContext::single();
			let mut shown = Shown::new(&sandbox, &inner, &mut app);
			shown.says_yes();
			shown.open(&outer);
			shown.settle();
			let main = shown.main.clone();
			MainWindow::write(&main, &message, shown.cx);
			if commits {
				main.update_in(shown.cx, |main, window, cx| main.commit(&Commit, window, cx));
				shown.until("commits", |shown| shown.session(|session| session.is_busy()).then_some(()));
			}
			shown.goes_to(&inner);
			shown.settle();
			shown.stops_allowing();
			fs::write(&goes_on, "").expect("written");
			shown.open(&outer);
			shown.settle();
			let is_made = sandbox.text(&outer, &["rev-parse", "HEAD"]) != head;
			assert_eq!(is_made, commits);
			let left = match commits {
				true => Default::default(),
				false => message,
			};
			assert_eq!(MainWindow::written(&main, shown.cx), left);
		}
	}
}
