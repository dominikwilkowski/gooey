use {
	super::{Loaded, MainWindow, Section, SidebarRow, ToolbarButton},
	crate::{
		command::LogError,
		settings::SettingsError,
		ui::{Gooey, repositories::RepositoriesView, sidebar::Mark},
		vcs::{Failure, Immutable, Tool, Waiting},
	},
	gpui::{AnyElement, App, Context, Entity, IntoElement, Window},
	gpui_kit_assets::IconName,
	std::rc::Rc,
};

/// a state of the window that is hard to get into
#[derive(Clone, Debug)]
pub enum Pretended {
	/// a word about my settings above the content
	Settings(SettingsError),
	/// the app without its activity log, which runs nothing
	NoLog(LogError),
	/// a repository that is being opened and never is
	Opening,
	/// a folder that can't be opened
	NotOpened(Failure),
}

impl MainWindow {
	/// brings the window into a state, where an open repository is put aside for one that covers it
	pub fn pretend(&mut self, state: Pretended, window: &mut Window, cx: &mut Context<Self>) {
		match state {
			Pretended::Settings(error) => self.notice = Some(error),
			Pretended::NoLog(error) => self.runner = Err(error),
			Pretended::Opening => {
				self.put_aside(window, cx);
				self.open = Some(Loaded::Loading);
			}
			Pretended::NotOpened(error) => {
				self.put_aside(window, cx);
				self.open = Some(Loaded::Failed(error));
			}
		}
		cx.notify();
	}

	/// takes back whatever was made up here, and opens the repository again that it covered
	pub fn stop_pretending(&mut self, gooey: &Gooey, window: &mut Window, cx: &mut Context<Self>) {
		self.runner = gooey.runner.clone();
		self.notice = None;
		if matches!(self.open, Some(Loaded::Failed(_))) || (self.opening.is_none() && self.is_opening()) {
			let kept = self.kept.last().map(|open| open.folder(cx));
			match kept {
				Some(folder) => self.open(folder, window, cx),
				None => self.show_repositories(window, cx),
			}
		}
		if let Some(open) = self.ready() {
			open.session.clone().update(cx, |session, cx| session.refresh(cx));
		}
		cx.notify();
	}

	fn is_opening(&self) -> bool {
		matches!(self.open, Some(Loaded::Loading))
	}

	pub fn repositories(&self) -> Option<&Entity<RepositoriesView>> {
		self.repositories.as_ref()
	}

	/// brings a view of the open repository on screen
	pub fn show_history_or_files(&mut self, history: bool, window: &mut Window, cx: &mut Context<Self>) {
		self.show(if history { Section::History } else { Section::WorkingCopy }, window, cx);
	}

	/// buttons of the toolbar that hand on their name, of which the last one has nothing to do
	/// jj has neither a pull nor a merge of its own
	pub fn pretended_toolbar(
		tool: Tool,
		clicked: impl Fn(&'static str, &mut Window, &mut App) + 'static,
	) -> Vec<AnyElement> {
		let clicked = Rc::new(clicked);
		let buttons = [
			("Fetch", IconName::CloudDownload),
			("Pull", IconName::ArrowDownToLine),
			("Push", IconName::ArrowUpFromLine),
			("Merge", IconName::GitMerge),
			("Nothing to Do", IconName::Archive),
		];
		let buttons = buttons.into_iter().filter(|(label, _)| tool == Tool::Git || !matches!(*label, "Pull" | "Merge"));
		let buttons = buttons.collect::<Vec<_>>();
		let last = buttons.len() - 1;
		let buttons = buttons.into_iter().enumerate().map(|(place, (label, icon))| {
			let clicked = Rc::clone(&clicked);
			let button = ToolbarButton::new(label, icon, move |_, window, cx| clicked(label, window, cx));
			button.enabled(place != last).into_any_element()
		});
		buttons.collect()
	}

	/// rows of the sidebar with everything that can stand in one
	pub fn pretended_sidebar(
		tool: Tool,
		picked: usize,
		clicked: impl Fn(usize, &mut Window, &mut App) + 'static,
	) -> Vec<AnyElement> {
		let clicked = Rc::new(clicked);
		let to_push = |commits| Mark::Commits(Waiting::ToPush, commits);
		let to_pull = |commits| Mark::Commits(Waiting::ToPull, commits);
		let rows = match tool {
			Tool::Git => [
				(0, None, "main", IconName::GitBranch, vec![Mark::Head, to_push(2), Mark::Default], None, false),
				(0, Some(true), "feature", IconName::Folder, Vec::new(), None, false),
				(1, None, "login", IconName::GitBranch, vec![to_push(1), to_pull(40)], None, false),
				(1, None, "is being checked out", IconName::GitBranch, Vec::new(), None, true),
				(1, None, "a-name-that-does-not-fit-into-the-sidebar", IconName::GitBranch, vec![to_push(1)], None, false),
				(0, Some(false), "closed", IconName::Folder, Vec::new(), None, false),
				(0, None, "locked worktree", IconName::FolderGit2, Vec::new(), Some(IconName::Lock), false),
				(0, None, "conflicts", IconName::File, vec![Mark::Files(3), Mark::Waits], None, false),
			],
			Tool::Jj => {
				let bookmark = IconName::Bookmark;
				[
					(0, None, "main", bookmark, vec![Mark::Default, Mark::Immutable(Immutable::InTrunk)], None, false),
					(0, Some(true), "feature", IconName::Folder, Vec::new(), None, false),
					(1, None, "login", bookmark, vec![Mark::Behind(2), to_push(1), to_pull(40)], None, false),
					(1, None, "moved twice", bookmark, vec![Mark::InConflict], None, false),
					(1, None, "a-name-that-does-not-fit-into-the-sidebar", bookmark, vec![to_push(1)], None, false),
					(0, Some(false), "closed", IconName::Folder, Vec::new(), None, false),
					(0, None, "workspace", IconName::FolderGit2, Vec::new(), Some(IconName::Check), false),
					(0, None, "conflicts", IconName::File, vec![Mark::Files(3), Mark::Waits], None, false),
				]
			}
		};
		let rows = rows.into_iter().enumerate().map(|(index, (depth, open, label, icon, marks, sign, arrives))| {
			let clicked = Rc::clone(&clicked);
			let row = SidebarRow {
				group: "Made Up",
				index,
				depth: Some(depth),
				open,
				label: label.into(),
				icon,
				sign: sign
					.map(|sign| (sign, None))
					.or_else(|| Mark::sign(&marks, Some("main")).map(|(sign, words)| (sign, Some(words)))),
				marks,
				arrives,
				selected: index == picked,
				on_click: Some(Box::new(move |_, window, cx| clicked(index, window, cx))),
				drags: None,
				takes: None,
			};
			row.into_any_element()
		});
		rows.collect()
	}
}
