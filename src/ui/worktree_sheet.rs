use {
	super::{
		Gooey, PressMain,
		folder_field::FolderField,
		off::Off,
		repositories::{FolderPicker, Sheet},
		session::Session,
	},
	crate::{
		git::{Action, NewWorktree, Repository, TreeBranch, Worktree},
		jj::{self, NewWorkspace, Target},
		repository::Folder,
		vcs::{self, References},
	},
	gpui::{
		App, AppContext, Context, Entity, IntoElement, ParentElement, Render, SharedString, Styled, Subscription,
		WeakEntity, Window, prelude::*, px,
	},
	gpui_component::{
		IndexPath, WindowExt,
		button::{Button, ButtonVariants},
		dialog::DialogFooter,
		input::{Input, InputEvent, InputState},
		radio::{Radio, RadioGroup},
		searchable_list::SearchableVec,
		select::{Select, SelectEvent, SelectState},
		v_flex,
	},
	std::{
		env,
		ffi::{OsStr, OsString},
		os::unix::ffi::OsStrExt,
		path::{Path, PathBuf},
		rc::Rc,
	},
};

/// asks which branch a new worktree has checked out, and in which folder it goes
pub struct WorktreeSheet {
	references: References,
	/// what a workspace of jj can stand on, in the order of the list, and nothing for a worktree of git
	onto: Option<Vec<Target>>,
	is_new: bool,
	/// a branch that is there, where one that is checked out in a worktree is left out, because git has each branch
	/// checked out only once
	branch: Entity<SelectState<SearchableVec<SharedString>>>,
	has_branches: bool,
	/// the name of a new branch and what it starts at
	name: Entity<InputState>,
	start: Entity<InputState>,
	folder: Entity<InputState>,
	/// the worktree that holds the repository, which the folder of a new one is named after
	main: PathBuf,
	/// the folder that the new one is made in
	around: PathBuf,
	/// the folder that the branch gave, which follows the branch until i write another one
	filled_in: String,
	_subscriptions: [Subscription; 4],
}

impl WorktreeSheet {
	/// asks for a worktree that has to do with a branch, by its name in full, or with a commit
	/// git is asked at this moment which branches are checked out somewhere
	pub fn ask(session: &WeakEntity<Session>, from: OsString, window: &mut Window, cx: &mut App) {
		let begun = session.clone();
		let look = |repository: Repository| async move { repository.worktrees().await };
		Session::look(session, "Add New Worktree", window, cx, look, move |trees, window, cx| {
			if Session::drops_question(&begun, window, cx) {
				return;
			}
			let references = begun.read_with(cx, |session, _| session.references.ready().cloned());
			let Ok(Some(references)) = references else {
				return;
			};
			let sheet = cx.new(|cx| Self::new(&trees, references, &from, window, cx));
			Self::open(sheet, window, cx, move |new, window, cx| Session::begin(&begun, new, window, cx));
		});
	}

	/// the same for a workspace of jj, which starts on top of a change or a bookmark, and of the trunk where none is
	/// named, as in jj itself
	pub fn ask_jj(session: &WeakEntity<Session>, onto: Option<(Target, String)>, window: &mut Window, cx: &mut App) {
		let begun = session.clone();
		if Session::drops_question(&begun, window, cx) {
			return;
		}
		let known = begun.read_with(cx, |session, _| {
			Some((session.references.ready().cloned()?, session.repository.folder().to_path_buf()))
		});
		let Ok(Some((references, open))) = known else {
			return;
		};
		let sheet = cx.new(|cx| Self::new_jj(references, open, onto, window, cx));
		Self::open(sheet, window, cx, move |new, window, cx| Session::begin(&begun, new, window, cx));
	}

	fn new_jj(
		references: References,
		open: PathBuf,
		onto: Option<(Target, String)>,
		window: &mut Window,
		cx: &mut Context<Self>,
	) -> Self {
		let mut folders = references.workspaces.iter().filter_map(|workspace| workspace.folder.clone());
		// the others have a file there that leads to the one that holds the repository
		let main = folders.find(|folder| folder.join(".jj/repo").is_dir()).unwrap_or(open);
		let choices = references.single_bookmarks().into_iter().filter_map(|full| {
			let target = Target::named(&full, &references)?;
			Some((target, references.shown(&full)?))
		});
		let choices = choices.chain([(Target::Current, String::from("@"))]).collect::<Vec<_>>();
		let listed = |name: &str| choices.iter().find(|(_, shown)| shown == name).cloned();
		let theirs = || listed(&references.defaults.first()?.to_string_lossy());
		let trunk = || references.trunk().and_then(listed).or_else(theirs);
		let (chosen, named) = onto.or_else(trunk).unwrap_or((Target::Current, String::from("@")));
		let is_listed = choices.iter().any(|(target, _)| *target == chosen);
		let named = (!is_listed).then_some((chosen.clone(), named));
		let (targets, shown) = named.into_iter().chain(choices).unzip::<_, _, Vec<_>, Vec<_>>();
		let place = targets.iter().position(|target| *target == chosen).map(IndexPath::new);
		let trees = [Worktree { path: main, ..Worktree::default() }];
		let mut sheet = Self::new(&trees, References::default(), OsStr::new(""), window, cx);
		sheet.branch = cx.new(|cx| {
			let is_long = shown.len() > Self::SHORT;
			let shown = shown.into_iter().map(SharedString::from).collect::<Vec<_>>();
			SelectState::new(SearchableVec::new(shown), place, window, cx).searchable(is_long)
		});
		sheet.onto = Some(targets);
		sheet
	}

	fn new(
		trees: &[Worktree],
		references: References,
		from: &OsStr,
		window: &mut Window,
		cx: &mut Context<Self>,
	) -> Self {
		let shown = references.shown(from);
		let shown = shown.unwrap_or_else(|| from.to_string_lossy().into_owned());
		let taken = |name: &OsString| {
			let name = References::full("refs/heads", name);
			let mut taken = trees.iter().filter_map(|tree| tree.branch.as_deref());
			taken.any(|taken| taken == name.as_bytes())
		};
		let free = references.branches.iter().map(|branch| &branch.name);
		let free = free.filter(|name| !taken(name));
		let free = free.map(|name| SharedString::from(name.to_string_lossy().into_owned()));
		let free = free.collect::<Vec<_>>();
		let is_mine = from.as_bytes().starts_with(b"refs/heads/");
		let chosen = free.iter().position(|name| is_mine && *name == shown);
		let (is_long, has_branches) = (free.len() > Self::SHORT, !free.is_empty());
		let branch = cx.new(|cx| {
			let chosen = chosen.map(IndexPath::new);
			SelectState::new(SearchableVec::new(free), chosen, window, cx).searchable(is_long)
		});
		// a branch of a remote is mostly wanted here under its own name
		let theirs = from.to_string_lossy();
		let theirs = theirs.strip_prefix("refs/remotes/");
		let name = theirs.and_then(|theirs| references.own_name(theirs));
		let name = name.unwrap_or_default();
		let mut field = |holds: &str| cx.new(|cx| InputState::new(window, cx).default_value(holds));
		let (name, start, folder) = (field(&name), field(&shown), field(""));
		let main = trees.first().map(|main| main.path.clone());
		let main = main.unwrap_or_default();
		let mut sheet = Self {
			_subscriptions: [
				cx.subscribe_in(&branch, window, |this, _, _: &SelectEvent<_>, window, cx| this.follow_the_branch(window, cx)),
				cx.subscribe_in(&name, window, |this, _, _: &InputEvent, window, cx| this.follow_the_branch(window, cx)),
				cx.subscribe(&start, |_, _, _: &InputEvent, cx| cx.notify()),
				cx.subscribe(&folder, |_, _, _: &InputEvent, cx| cx.notify()),
			],
			references,
			onto: None,
			is_new: chosen.is_none(),
			branch,
			has_branches,
			name,
			start,
			folder,
			around: main.parent().unwrap_or(&main).to_path_buf(),
			main,
			filled_in: String::new(),
		};
		sheet.follow_the_branch(window, cx);
		sheet
	}

	/// so many branches are found without a field to search them
	const SHORT: usize = 8;

	/// what a field holds, and nothing while it is empty
	fn written(field: &Entity<InputState>, cx: &App) -> Option<String> {
		let written = field.read(cx).value();
		let written = written.trim();
		(!written.is_empty()).then(|| String::from(written))
	}

	/// the name of the branch that the worktree gets
	fn named(&self, cx: &App) -> Option<String> {
		match self.is_new {
			true => Self::written(&self.name, cx),
			false => {
				let chosen = self.branch.read(cx).selected_value();
				chosen.map(|chosen| String::from(chosen.as_str()))
			}
		}
	}

	/// puts the worktree beside the repository, under the names of both, unless i wrote another folder
	fn follow_the_branch(&mut self, window: &mut Window, cx: &mut Context<Self>) {
		let filled_in = self.named(cx).map(|branch| {
			let main = self.main.file_name().unwrap_or_default();
			let name = format!("{}-{}", main.to_string_lossy(), branch.replace('/', "-"));
			self.around.join(name).to_string_lossy().into_owned()
		});
		let filled_in = filled_in.unwrap_or_default();
		if self.folder.read(cx).value() == self.filled_in && filled_in != self.filled_in {
			FolderField::fill(&self.folder, filled_in.clone(), window, cx);
			// a field of one line leaves out the line feeds of a name
			self.filled_in = String::from(self.folder.read(cx).value().as_str());
		}
		cx.notify();
	}

	/// goes into another folder, under the name that it has by now
	fn put_into(&mut self, around: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
		self.around = around;
		let written = self.folder.read(cx).value();
		if written != self.filled_in
			&& let Some(name) = Path::new(written.as_str()).file_name()
		{
			let folder = self.around.join(name).to_string_lossy().into_owned();
			FolderField::fill(&self.folder, folder, window, cx);
		}
		self.follow_the_branch(window, cx);
	}

	/// what a yes asks for, and nothing while something is missing
	fn asked(&self, cx: &App) -> Option<vcs::Action> {
		let written = Self::written(&self.folder, cx)?;
		let home = env::home_dir().unwrap_or_default();
		let folder = Folder::written(Path::new(&written), &home)?;
		let named = self.named(cx)?;
		if let Some(onto) = &self.onto {
			let onto = onto.get(self.branch.read(cx).selected_index(cx)?.row)?.clone();
			let folder = AsRef::<Path>::as_ref(&folder).to_path_buf();
			return Some(jj::Action::AddWorkspace(NewWorkspace { name: OsString::from(named), folder, onto }).into());
		}
		let branch = match self.is_new {
			true => {
				let start = Self::written(&self.start, cx)?;
				let start = self.references.revision(&start)?;
				TreeBranch::New {
					name: OsString::from(named),
					// what starts at a branch of a remote follows it, as git does by itself
					tracks: self.references.is_fetched(&start),
					start,
				}
			}
			false => TreeBranch::Existing(self.references.mine(&named)?.to_os_string()),
		};
		Some(Action::CreateWorktree(NewWorktree { folder: AsRef::<Path>::as_ref(&folder).to_path_buf(), branch }).into())
	}

	fn open(
		sheet: Entity<Self>,
		window: &mut Window,
		cx: &mut App,
		yes: impl Fn(vcs::Action, &mut Window, &mut App) + 'static,
	) {
		// the button depends on what the fields hold
		window.observe(&sheet, cx, |_, window, _| window.refresh()).detach();
		let asked = sheet.clone();
		// says yes and closes the sheet, which stays open while something is missing
		let answer = Rc::new(move |window: &mut Window, cx: &mut App| {
			if let Some(new) = asked.read(cx).asked(cx) {
				// closed first, because a yes can bring up a sheet of its own
				window.close_dialog(cx);
				yes(new, window, cx);
			}
		});
		let shown = sheet.clone();
		let (title, add, about) = match sheet.read(cx).onto {
			None => (
				"Add New Worktree",
				"Add Worktree",
				"A worktree is another folder of this repository, with its own branch checked out.",
			),
			Some(_) => (
				"Add New Workspace",
				"Add Workspace",
				"A workspace is another folder of this repository, with its own current change.",
			),
		};
		window.open_alert_dialog(cx, move |alert, _, cx| {
			let (pressed, returned, chosen) = (answer.clone(), answer.clone(), answer.clone());
			let confirm = Button::new("ok")
				.label(add)
				.primary()
				.off(shown.read(cx).asked(cx).is_none())
				.on_click(move |_, window, cx| pressed(window, cx));
			let fields = v_flex()
				// return in a list that is closed is the return of the sheet
				.on_action(move |_: &PressMain, window, cx| chosen(window, cx))
				.child(shown.clone());
			alert
				.bg(Gooey::sheet(cx))
				.centered()
				.width(px(520.))
				.title(title)
				.description(about)
				.child(fields)
				.footer(DialogFooter::new().child(Gooey::cancel()).child(confirm))
				.on_ok(move |_, window, cx| {
					returned(window, cx);
					false
				})
		});
		// only now, because what has the keyboard when the sheet opens gets it back when it closes
		sheet.update(cx, |sheet, cx| sheet.focus(window, cx));
	}

	/// gives the keyboard to what is to be filled in first
	fn focus(&self, window: &mut Window, cx: &mut Context<Self>) {
		match self.is_new {
			true => self.name.update(cx, |field, cx| field.focus(window, cx)),
			false => self.branch.update(cx, |field, cx| field.focus(window, cx)),
		}
	}
}

impl Render for WorktreeSheet {
	fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
		let ways = RadioGroup::horizontal("ways")
			.child(Radio::new("existing").label("Existing Branch").off(!self.has_branches))
			.child(Radio::new("new").label("New Branch"))
			.selected_index(Some(usize::from(self.is_new)))
			.on_click(cx.listener(|this, place: &usize, window, cx| {
				this.is_new = *place == 1;
				this.follow_the_branch(window, cx);
				this.focus(window, cx);
			}));
		let choose = FolderField::choose("choose-folder").on_click(cx.listener(|_, _, window, cx| {
			let sheet = cx.entity().downgrade();
			FolderPicker::ask("Choose", window, cx, move |around, window, cx| {
				sheet.update(cx, |sheet, cx| sheet.put_into(around, window, cx)).ok();
			});
		}));
		let folder = FolderField::row(Input::new(&self.folder).aria_label("Folder:"), choose);
		let rows = v_flex().mt_3().gap_3();
		if self.onto.is_some() {
			let onto = Select::new(&self.branch).accessibility_label("Starting Point:");
			let rows = rows.child(Sheet::field_row("Name:", &self.name)).child(Sheet::row("Starting Point:", onto));
			return rows.child(Sheet::row("Folder:", folder));
		}
		let rows = rows.child(Sheet::row("Check Out:", ways));
		let rows = match self.is_new {
			true => rows.child(Sheet::field_row("Name:", &self.name)).child(Sheet::field_row("Starting Point:", &self.start)),
			false => rows.child(Sheet::row("Branch:", Select::new(&self.branch).accessibility_label("Branch:"))),
		};
		rows.child(Sheet::row("Folder:", folder))
	}
}

#[cfg(test)]
mod tests {
	use {
		super::WorktreeSheet,
		crate::{
			git::{Action, NewWorktree, TreeBranch},
			jj::{self, NewWorkspace, Target},
			sandbox::Sandbox,
			vcs,
		},
		gpui::{AppContext, Entity, TestAppContext, VisualTestContext},
		gpui_component::{IndexPath, input::InputState},
		std::{
			ffi::{OsStr, OsString},
			fs,
			os::unix::ffi::OsStrExt,
			path::Path,
		},
	};

	impl WorktreeSheet {
		/// the sheet about a branch or a commit, with what git says about the repository now
		fn of(sandbox: &Sandbox, folder: &Path, from: impl AsRef<OsStr>, cx: &mut VisualTestContext) -> Entity<Self> {
			let trees = smol::block_on(sandbox.open(folder).worktrees()).expect("a list");
			let references = smol::block_on(sandbox.open(folder).references()).expect("branches");
			cx.update(|window, cx| cx.new(|cx| Self::new(&trees, references, from.as_ref(), window, cx)))
		}

		fn asks_for(this: &Entity<Self>, cx: &VisualTestContext) -> Option<NewWorktree> {
			match this.read_with(cx, |sheet, cx| sheet.asked(cx))? {
				vcs::Action::Git(Action::CreateWorktree(new)) => Some(new),
				other => panic!("{other:?}"),
			}
		}
	}

	#[test]
	fn new_jj_test_starts_at_the_trunk_or_where_it_was_asked_and_names_the_folder_after_both() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.jj_clone();
		sandbox.jj(&folder, &["bookmark", "create", "mine"]);
		let references = sandbox.jj_references(&folder);
		let mut app = TestAppContext::single();
		let cx = window(&mut app);
		let bookmark = |name: &str| Target::Bookmark(OsString::from(name));
		let change = Target::Change("k".repeat(32));
		for (onto, expected) in [
			(None, bookmark("main")),
			(Some((bookmark("mine"), String::from("mine"))), bookmark("mine")),
			(Some((change.clone(), String::from("kkkkkkkk"))), change),
		] {
			let (references, open) = (references.clone(), folder.clone());
			let sheet = cx.update(|window, cx| cx.new(|cx| WorktreeSheet::new_jj(references, open, onto, window, cx)));
			let asked = |cx: &mut VisualTestContext| sheet.read_with(cx, |sheet, cx| sheet.asked(cx));
			assert_eq!(asked(cx), None);
			let name = sheet.read_with(cx, |sheet, _| sheet.name.clone());
			write(&name, "a b/\"c\"", cx);
			let main = folder.file_name().expect("a name").to_string_lossy();
			let beside = folder.with_file_name(format!("{main}-a b-\"c\""));
			let new = NewWorkspace { name: OsString::from("a b/\"c\""), folder: beside, onto: expected };
			assert_eq!(asked(cx), Some(jj::Action::AddWorkspace(new).into()));
		}
	}

	fn window(app: &mut TestAppContext) -> &mut VisualTestContext {
		app.update(gpui_component::init);
		app.add_empty_window()
	}

	/// writes into a field in place of what it holds
	fn write(field: &Entity<InputState>, text: &str, cx: &mut VisualTestContext) {
		let text = String::from(text);
		cx.update(|window, cx| {
			field.update(cx, |field, cx| field.replace_all(text, window, cx));
		});
		cx.run_until_parked();
	}

	fn new(folder: &Path, name: &str, start: impl AsRef<OsStr>, tracks: bool) -> Option<NewWorktree> {
		Some(NewWorktree {
			folder: folder.to_path_buf(),
			branch: TreeBranch::New { name: OsString::from(name), start: OsString::from(start.as_ref()), tracks },
		})
	}

	#[test]
	fn new_test_free_branch_is_checked_out_itself_and_one_that_is_taken_can_not_be_picked() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("app");
		sandbox.git(&folder, &["branch", "fix/a-b"]);
		sandbox.linked_tree(&folder, "elsewhere", "other");
		let mut app = TestAppContext::single();
		let cx = window(&mut app);
		let sheet = WorktreeSheet::of(&sandbox, &folder, "refs/heads/fix/a-b", cx);
		let beside = |name: &str| sandbox.root().join(name);
		assert_eq!(
			WorktreeSheet::asks_for(&sheet, cx),
			Some(NewWorktree { folder: beside("app-fix-a-b"), branch: TreeBranch::Existing(OsString::from("fix/a-b")) })
		);
		// main is checked out here and other elsewhere, so there is no second one to choose
		sheet.update_in(cx, |sheet, window, cx| {
			sheet.branch.update(cx, |branch, cx| branch.set_selected_index(Some(IndexPath::new(1)), window, cx))
		});
		assert_eq!(WorktreeSheet::asks_for(&sheet, cx), None);
		for taken in ["other", "main"] {
			let from = format!("refs/heads/{taken}");
			let sheet = WorktreeSheet::of(&sandbox, &folder, &from, cx);
			assert_eq!(WorktreeSheet::asks_for(&sheet, cx), None);
			let name = sheet.read_with(cx, |sheet, _| sheet.name.clone());
			write(&name, "mine", cx);
			assert_eq!(WorktreeSheet::asks_for(&sheet, cx), new(&beside("app-mine"), "mine", &from, false));
		}
	}

	#[test]
	fn follow_the_branch_test_folder_that_i_wrote_stays_and_goes_along_into_another_folder() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("app", &[("file", b"1\n")]);
		let mut app = TestAppContext::single();
		let cx = window(&mut app);
		let sheet = WorktreeSheet::of(&sandbox, &folder, "refs/heads/main", cx);
		let (name, written) = sheet.read_with(cx, |sheet, _| (sheet.name.clone(), sheet.folder.clone()));
		let shown = |cx: &mut VisualTestContext| written.read_with(cx, |field, _| field.value());
		write(&name, "a/b", cx);
		assert_eq!(*shown(cx), *sandbox.root().join("app-a-b").to_string_lossy());
		let choose = |around: &str, cx: &mut VisualTestContext| {
			let around = around.into();
			sheet.update_in(cx, |sheet, window, cx| sheet.put_into(around, window, cx));
			cx.run_until_parked();
		};
		choose("/disk", cx);
		assert_eq!(shown(cx), "/disk/app-a-b");
		write(&name, "c", cx);
		assert_eq!(shown(cx), "/disk/app-c");
		write(&written, "/disk/mine", cx);
		write(&name, "d", cx);
		assert_eq!(shown(cx), "/disk/mine");
		choose("/other", cx);
		assert_eq!(shown(cx), "/other/mine");
		write(&written, " ", cx);
		assert_eq!(WorktreeSheet::asks_for(&sheet, cx), None);
	}

	#[test]
	fn follow_the_branch_test_folder_goes_on_following_where_the_repository_has_two_lines() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("two\nlines", &[("file", b"1\n")]);
		let mut app = TestAppContext::single();
		let cx = window(&mut app);
		let sheet = WorktreeSheet::of(&sandbox, &folder, "refs/heads/main", cx);
		let name = sheet.read_with(cx, |sheet, _| sheet.name.clone());
		for branch in ["x", "y"] {
			write(&name, branch, cx);
			let asked = WorktreeSheet::asks_for(&sheet, cx).expect("everything is there");
			let beside = sandbox.root().join(format!("twolines-{branch}"));
			assert_eq!(asked.folder, beside);
		}
	}

	#[test]
	fn asked_test_branch_of_a_remote_gets_a_branch_here_that_follows_it_and_a_commit_does_not() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("app");
		sandbox.git(&folder, &["push", "--quiet", "origin", "main:team/topic"]);
		// git finds the branch of mine first where one has the name of the remote one
		sandbox.git(&folder, &["branch", "origin/team/topic"]);
		let mut app = TestAppContext::single();
		let cx = window(&mut app);
		let from = "refs/remotes/origin/team/topic";
		let sheet = WorktreeSheet::of(&sandbox, &folder, from, cx);
		assert_eq!(
			WorktreeSheet::asks_for(&sheet, cx),
			new(&sandbox.root().join("app-team-topic"), "team/topic", from, true)
		);
		let commit = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		let sheet = WorktreeSheet::of(&sandbox, &folder, &commit, cx);
		let name = sheet.read_with(cx, |sheet, _| sheet.name.clone());
		write(&name, "x", cx);
		assert_eq!(WorktreeSheet::asks_for(&sheet, cx), new(&sandbox.root().join("app-x"), "x", &commit, false));
	}

	#[test]
	fn asked_test_branch_that_no_fetch_brings_gets_a_worktree_and_is_not_followed() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("app");
		// as a clone of one branch has it, where another one was fetched by hand
		let only = "+refs/heads/main:refs/remotes/origin/main";
		sandbox.git(&folder, &["config", "remote.origin.fetch", only]);
		let from = "refs/remotes/origin/topic";
		sandbox.git(&folder, &["update-ref", from, "HEAD"]);
		let mut app = TestAppContext::single();
		let cx = window(&mut app);
		let sheet = WorktreeSheet::of(&sandbox, &folder, from, cx);
		let asked = WorktreeSheet::asks_for(&sheet, cx);
		let tree = sandbox.root().join("app-topic");
		assert_eq!(asked, new(&tree, "topic", from, false));
		let create = Action::CreateWorktree(asked.expect("everything is there"));
		sandbox.apply(&folder, create).expect("created");
		let head = ["symbolic-ref", "--short", "HEAD"];
		assert_eq!(sandbox.text(&tree, &head), "topic");
	}

	#[test]
	fn new_test_name_of_a_remote_branch_that_is_not_text_is_mine_to_write() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("app");
		let commit = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		// this disk takes no file with such a name
		let from = b"refs/remotes/origin/caf\xe9";
		let packed = [commit.as_bytes(), b" ", from, b"\n"].concat();
		fs::write(folder.join(".git/packed-refs"), packed).expect("written");
		let from = OsStr::from_bytes(from);
		let mut app = TestAppContext::single();
		let cx = window(&mut app);
		let sheet = WorktreeSheet::of(&sandbox, &folder, from, cx);
		assert_eq!(WorktreeSheet::asks_for(&sheet, cx), None);
		let name = sheet.read_with(cx, |sheet, _| sheet.name.clone());
		write(&name, "cafe", cx);
		assert_eq!(WorktreeSheet::asks_for(&sheet, cx), new(&sandbox.root().join("app-cafe"), "cafe", from, true));
	}

	#[test]
	fn new_test_seen_from_another_worktree_the_folder_is_named_after_the_repository() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("app");
		let tree = sandbox.linked_tree(&folder, "app-other", "other");
		sandbox.git(&folder, &["branch", "free"]);
		let mut app = TestAppContext::single();
		let cx = window(&mut app);
		let sheet = WorktreeSheet::of(&sandbox, &tree, "refs/heads/free", cx);
		let asked = WorktreeSheet::asks_for(&sheet, cx).expect("everything is there");
		assert_eq!(asked.folder, sandbox.root().join("app-free"));
	}

	#[test]
	fn new_test_worktree_of_a_submodule_is_never_suggested_inside_the_git_folder_around_it() {
		let sandbox = Sandbox::new().allowing_local_clones();
		let inner = sandbox.with_cloned_submodule("inner").join("inner");
		sandbox.git(&inner, &["branch", "topic"]);
		let mut app = TestAppContext::single();
		let cx = window(&mut app);
		let sheet = WorktreeSheet::of(&sandbox, &inner, "refs/heads/topic", cx);
		let asked = WorktreeSheet::asks_for(&sheet, cx).expect("everything is there");
		assert_eq!(asked.folder, inner.with_file_name("inner-topic"));
	}
}
