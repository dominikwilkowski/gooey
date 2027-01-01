use {
	super::{
		file_row::FileRow,
		main_window::MainWindow,
		off::Off,
		session::{Refreshed, Session},
	},
	crate::{
		git::{Action, Repository, Submodule, SubmoduleState, Worktree},
		vcs::{Commit, Failure},
	},
	gpui::{AppContext, Context, Entity, WeakEntity},
	gpui_component::menu::{PopupMenu, PopupMenuItem},
	gpui_kit_assets::IconName,
	smol::{fs, future},
	std::{
		collections::BTreeMap,
		fmt::{self, Display, Formatter},
		io::ErrorKind,
		mem,
		path::{Path, PathBuf},
	},
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RelatedKind {
	Worktree {
		tree: Worktree,
		/// whether this is the one that the window shows
		is_open: bool,
		/// whether it is the one that the repository was made with, which holds the repository itself
		is_main: bool,
		is_missing: bool,
	},
	Submodule(Submodule),
}

/// a worktree or a submodule as the sidebar lists it, each of which opens as a repository of its own
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RelatedRow {
	pub folder: PathBuf,
	pub kind: RelatedKind,
}

impl RelatedRow {
	/// the heading that the row stands under
	pub fn title(&self) -> &'static str {
		match self.kind {
			RelatedKind::Worktree { .. } => Related::WORKTREES,
			RelatedKind::Submodule(_) => Related::SUBMODULES,
		}
	}

	pub fn icon(&self) -> IconName {
		match self.kind {
			RelatedKind::Worktree { .. } => IconName::FolderGit2,
			RelatedKind::Submodule(_) => IconName::Package,
		}
	}

	/// how a commit is meant that differs from the one that is recorded for a submodule
	fn elsewhere(commit: Option<&String>, recorded: Option<&String>) -> String {
		let at = match commit {
			Some(commit) => format!("At commit {}", Commit::short(commit)),
			None => String::from("No commit yet"),
		};
		let recorded = recorded.map(|recorded| Commit::short(recorded));
		format!("{at}, but this repository records {}", recorded.unwrap_or("none"))
	}

	/// the sign at the end of the row with what it means, and none where everything is as it should be
	pub fn sign(&self) -> Option<(IconName, String)> {
		let words = String::from;
		Some(match &self.kind {
			RelatedKind::Worktree { tree, is_open, is_missing, .. } => {
				if *is_missing {
					(IconName::FolderX, words("Its folder is missing. It was deleted or moved, or its disk isn't connected"))
				} else if let Some(reason) = &tree.locked {
					let reason = reason.to_string_lossy();
					let locked = match reason.is_empty() {
						true => words("Locked"),
						false => format!("Locked: {reason}"),
					};
					(IconName::Lock, locked)
				} else if *is_open {
					(IconName::Check, words("Open in this window"))
				} else {
					return None;
				}
			}
			RelatedKind::Submodule(submodule) => {
				let recorded = submodule.recorded.as_ref();
				match &submodule.state {
					SubmoduleState::AtRecordedCommit => return None,
					SubmoduleState::NotInitialized => (IconName::CircleDashed, words("Not initialized")),
					SubmoduleState::MissingFromDisk => (IconName::CloudDownload, words("Not cloned yet. Update clones it")),
					SubmoduleState::InConflict { .. } => {
						(IconName::TriangleAlert, words("In conflict: the two sides of a merge record different commits"))
					}
					SubmoduleState::AtAnotherCommit(commit) => {
						(IconName::GitCommitHorizontal, Self::elsewhere(commit.as_ref(), recorded))
					}
					SubmoduleState::WithLocalChanges(commit) => {
						let mut inside = words("Uncommitted changes inside");
						if commit.as_ref() != recorded {
							inside = format!("{inside}\n{}", Self::elsewhere(commit.as_ref(), recorded));
						}
						(IconName::Pencil, inside)
					}
					SubmoduleState::CanNotBeRead(Failure::NamesPrograms(_)) => (
						IconName::TriangleAlert,
						words("Its Git settings name programs for Git to run, and you haven't allowed them yet. Open it to decide"),
					),
					SubmoduleState::CanNotBeRead(error) => (IconName::TriangleAlert, error.to_string()),
				}
			}
		})
	}

	/// where it is, what is checked out there and what its sign means
	pub fn hint(&self) -> String {
		let mut lines = vec![self.folder.to_string_lossy().into_owned()];
		if let RelatedKind::Worktree { tree, .. } = &self.kind {
			lines.push(match (&tree.branch, &tree.commit) {
				_ if tree.is_bare => String::from("Bare: only the history, no files"),
				(Some(branch), _) => {
					let branch = String::from_utf8_lossy(Repository::short(branch));
					format!("On \u{201c}{branch}\u{201d}")
				}
				(None, Some(commit)) => {
					format!("At commit {}, on no branch", Commit::short(commit))
				}
				(None, None) => String::from("No commit yet"),
			});
		}
		lines.extend(self.sign().map(|(_, words)| words));
		lines.join("\n")
	}

	/// whether there is a repository to open, which the one that is open already is not
	pub fn can_open(&self) -> bool {
		match &self.kind {
			RelatedKind::Worktree { tree, is_open, is_missing, .. } => !tree.is_bare && !is_open && !is_missing,
			// git takes a folder without a repository of its own for a part of the one around it
			RelatedKind::Submodule(submodule) => !matches!(
				submodule.state,
				SubmoduleState::NotInitialized
					| SubmoduleState::MissingFromDisk
					| SubmoduleState::InConflict { is_cloned: false }
					| SubmoduleState::CanNotBeRead(Failure::WorkingTreeElsewhere)
			),
		}
	}

	/// whether git can remove it, which it can't the worktree that holds the repository or the one that is open
	pub fn can_go(&self) -> bool {
		matches!(self.kind, RelatedKind::Worktree { is_open: false, is_main: false, .. })
	}
}

impl Display for RelatedRow {
	/// a submodule goes by its place in the repository, and a worktree, which can be anywhere, by its folder
	fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
		let name = match &self.kind {
			RelatedKind::Worktree { .. } => Path::new(self.folder.file_name().unwrap_or(self.folder.as_os_str())),
			RelatedKind::Submodule(submodule) => &submodule.path,
		};
		formatter.write_str(&FileRow::one_line(&name.to_string_lossy()))?;
		match self.kind {
			RelatedKind::Worktree { is_missing: true, .. } => formatter.write_str(" (missing)"),
			_ => Ok(()),
		}
	}
}

/// what the menu of a worktree or a submodule offers
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RelatedMenu {
	Open,
	Initialize,
	Update,
	ShowInFinder,
	OpenInTerminal,
	Remove,
}

impl RelatedMenu {
	/// the entries that stand together, with a line between one group and the next
	fn groups(row: &RelatedRow) -> &'static [&'static [Self]] {
		let RelatedKind::Submodule(submodule) = &row.kind else {
			return &[&[Self::Open], &[Self::ShowInFinder, Self::OpenInTerminal], &[Self::Remove]];
		};
		match submodule.state {
			SubmoduleState::NotInitialized => {
				&[&[Self::Open], &[Self::Initialize], &[Self::ShowInFinder, Self::OpenInTerminal]]
			}
			// nobody could tell whether it is initialized
			SubmoduleState::CanNotBeRead(_) => {
				&[&[Self::Open], &[Self::Initialize, Self::Update], &[Self::ShowInFinder, Self::OpenInTerminal]]
			}
			_ => &[&[Self::Open], &[Self::Update], &[Self::ShowInFinder, Self::OpenInTerminal]],
		}
	}

	fn is_on(self, row: &RelatedRow) -> bool {
		match (self, &row.kind) {
			(Self::Open, _) => row.can_open(),
			(Self::Remove, _) => row.can_go(),
			// it is where it belongs already, or nobody knows yet where that is
			(Self::Update, RelatedKind::Submodule(submodule)) => {
				!matches!(submodule.state, SubmoduleState::AtRecordedCommit | SubmoduleState::InConflict { .. })
			}
			(Self::ShowInFinder | Self::OpenInTerminal, RelatedKind::Worktree { is_missing, .. }) => !is_missing,
			_ => true,
		}
	}

	pub fn filled(menu: PopupMenu, row: &RelatedRow, main: &WeakEntity<MainWindow>) -> PopupMenu {
		Self::groups(row).iter().fold(menu, |menu, entries| {
			entries.iter().fold(menu.separator(), |menu, entry| {
				let (entry, row, main) = (*entry, row.clone(), main.clone());
				let item = PopupMenuItem::new(entry.to_string()).off(!entry.is_on(&row));
				menu.item(item.on_click(move |_, window, cx| {
					main.update(cx, |main, cx| main.follow_related(entry, &row, window, cx)).ok();
				}))
			})
		})
	}
}

impl Display for RelatedMenu {
	/// an entry that asks something first ends in three dots, as on a mac
	fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
		formatter.write_str(match self {
			Self::Open => "Open",
			Self::Initialize => "Initialize",
			Self::Update => "Update",
			Self::ShowInFinder => "Reveal in Finder",
			Self::OpenInTerminal => "Open in Terminal",
			Self::Remove => "Remove\u{2026}",
		})
	}
}

/// the worktrees and the submodules of a repository
/// they are read beside every refresh and not in it, because git has to look into each submodule by itself
pub struct Related {
	session: Entity<Session>,
	rows: Vec<RelatedRow>,
	/// why they could not be read, which must not look like a repository without any
	pub failure: Option<Failure>,
	/// the row that has the keys of the sidebar, by its folder
	pub picked: Option<PathBuf>,
	/// the changes that were asked for from a row, by their numbers, with the folder of the row
	begun: BTreeMap<u64, PathBuf>,
	is_reading: bool,
	/// whether something can have changed since the reading began
	is_stale: bool,
}

impl Related {
	pub const SUBMODULES: &'static str = "Submodules";
	pub const WORKTREES: &'static str = "Worktrees";

	pub fn new(session: Entity<Session>, cx: &mut Context<Self>) -> Self {
		cx.subscribe(&session, |this, _, _: &Refreshed, cx| this.read(cx)).detach();
		Self {
			session,
			rows: Vec::new(),
			failure: None,
			picked: None,
			begun: BTreeMap::new(),
			is_reading: false,
			is_stale: false,
		}
	}

	/// reads both lists away from the window, and once more afterwards where something changed meanwhile
	/// one that runs is never given up for a newer one, because with many submodules none would ever get to its end
	fn read(&mut self, cx: &mut Context<Self>) {
		let session = self.session.read(cx);
		// nothing is read from a repository while it is asked about its programs
		if session.asks_for().is_some() {
			return;
		}
		let Some(repository) = session.repository.git().cloned() else {
			return;
		};
		if self.is_reading {
			self.is_stale = true;
			return;
		}
		self.is_reading = true;
		let reading = cx.background_spawn(async move {
			let open = repository.folder();
			let (trees, submodules) = future::zip(repository.several_worktrees(), repository.named_submodules()).await;
			// one list that can't be read is no reason to hide the other
			let failure = submodules.as_ref().err().or(trees.as_ref().err()).cloned();
			let submodules = submodules.unwrap_or_default().into_iter();
			let submodules = submodules
				.map(|submodule| RelatedRow { folder: open.join(&submodule.path), kind: RelatedKind::Submodule(submodule) });
			let mut rows = submodules.collect::<Vec<_>>();
			let trees = trees.unwrap_or_default();
			// a repository whose other worktrees are all gone from its list has only the one that is open
			let several = trees.len() > 1;
			// git goes on listing a folder in the letters it was made with, or through a link
			let real = fs::canonicalize(open).await;
			let real = real.unwrap_or_else(|_| open.to_path_buf());
			for (place, tree) in trees.into_iter().enumerate().filter(|_| several) {
				// git says nothing about the folder of a worktree that is locked
				let there = fs::canonicalize(&tree.path).await;
				rows.push(RelatedRow {
					folder: tree.path.clone(),
					kind: RelatedKind::Worktree {
						is_open: there.as_ref().is_ok_and(|there| *there == real),
						is_main: place == 0,
						is_missing: there.is_err_and(|error| error.kind() == ErrorKind::NotFound),
						tree,
					},
				});
			}
			(rows, failure)
		});
		cx.spawn(async move |this, cx| {
			let read = reading.await;
			this
				.update(cx, |this, cx| {
					this.is_reading = false;
					(this.rows, this.failure) = read;
					// a row that is gone gives the keys of the sidebar back
					if this.picked_row().is_none() {
						this.picked = None;
					}
					cx.notify();
					if mem::take(&mut this.is_stale) {
						this.read(cx);
					}
				})
				.ok();
		})
		.detach();
	}

	/// asks for a change of the row with this folder
	pub fn begin(&mut self, action: Action, folder: PathBuf, cx: &mut Context<Self>) {
		let ticket = self.session.update(cx, |session, cx| session.act(action, cx));
		self.begun.insert(ticket, folder);
	}

	/// the folder that a change was about which just ended, and nothing for one that was asked for elsewhere
	pub fn ended(&mut self, ticket: u64) -> Option<PathBuf> {
		self.begun.remove(&ticket)
	}

	/// the headings that have rows, with the rows
	pub fn sections(&self) -> impl Iterator<Item = (&'static str, Vec<RelatedRow>)> {
		let sections = [Self::SUBMODULES, Self::WORKTREES].into_iter();
		let sections = sections.map(|title| {
			let rows = self.rows.iter().filter(|row| row.title() == title);
			(title, rows.cloned().collect::<Vec<_>>())
		});
		sections.filter(|(_, rows)| !rows.is_empty())
	}

	pub fn picked_row(&self) -> Option<&RelatedRow> {
		let picked = self.picked.as_ref()?;
		self.rows.iter().find(|row| row.folder == *picked)
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{Related, RelatedMenu, RelatedRow},
		crate::{
			git::Repository,
			sandbox::Sandbox,
			ui::session::{Opened, Session},
		},
		gpui::{AppContext, Entity},
		gpui_kit_assets::IconName,
		std::{
			cell::Cell,
			fs,
			path::Path,
			rc::Rc,
			thread,
			time::{Duration, Instant},
		},
	};

	impl RelatedRow {
		/// the entries of its menu, each that is off behind a minus, with a line between two groups
		fn menu(&self) -> String {
			let groups = RelatedMenu::groups(self).iter().map(|group| {
				let entries = group.iter().map(|entry| match entry.is_on(self) {
					true => entry.to_string(),
					false => format!("-{entry}"),
				});
				entries.collect::<Vec<_>>().join(", ")
			});
			groups.collect::<Vec<_>>().join(" | ")
		}
	}

	impl Related {
		/// what is listed for a repository once it was read after the first refresh
		fn of(sandbox: &Sandbox, folder: &Path) -> (Opened, Entity<Self>) {
			// a linked worktree is only found the way the app does it
			let repository = Repository::open(folder, sandbox.runner().clone(), &[]);
			let mut opened = Opened::with(smol::block_on(repository).expect("opens"));
			let session = opened.session.clone();
			let related = opened.cx.new(|cx| Self::new(session, cx));
			let told = Rc::new(Cell::new(false));
			let tells = told.clone();
			opened.cx.update(|cx| cx.observe(&related, move |_, _| tells.set(true)).detach());
			opened.session.update(&mut opened.cx, Session::refresh);
			let began = Instant::now();
			while !told.get() {
				opened.cx.run_until_parked();
				assert!(began.elapsed() < Duration::from_secs(20), "never read");
				thread::sleep(Duration::from_millis(5));
			}
			(opened, related)
		}

		fn listed(sandbox: &Sandbox, folder: &Path) -> Vec<RelatedRow> {
			let (opened, related) = Self::of(sandbox, folder);
			related.read_with(&opened.cx, |related, _| {
				assert_eq!(related.failure, None);
				related.rows.clone()
			})
		}
	}

	#[test]
	fn read_test_repository_with_neither_costs_not_one_command_more_than_a_refresh() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("plain", &[("file", b"1\n")]);
		let (opened, related) = Related::of(&sandbox, &folder);
		let sections = related.read_with(&opened.cx, |related, _| related.sections().count());
		assert_eq!(sections, 0);
		let asked = sandbox.entries().into_iter().map(|entry| entry.command);
		let asked = asked.filter(|command| {
			["git worktree", "git ls-files", "git submodule"].iter().any(|start| command.starts_with(start))
		});
		assert_eq!(asked.collect::<Vec<_>>(), Vec::<String>::new());
	}

	#[test]
	fn sign_test_every_state_of_a_submodule_has_a_sign_with_words_and_the_menu_that_helps() {
		let sandbox = Sandbox::new().allowing_local_clones();
		let outer = sandbox.with_submodule_in("inner");
		let inner = outer.join("inner");
		let row = || {
			let mut rows = Related::listed(&sandbox, &outer);
			assert_eq!(rows.len(), 1, "{rows:?}");
			rows.remove(0)
		};
		let words = |row: &RelatedRow| row.sign().map(|(_, words)| words);
		let off = row();
		assert_eq!((off.to_string().as_str(), &off.folder), ("inner", &inner));
		assert_eq!(words(&off).as_deref(), Some("Not initialized"));
		let rest = "Reveal in Finder, Open in Terminal";
		assert_eq!(off.menu(), format!("-Open | Initialize | {rest}"));
		sandbox.git(&outer, &["submodule", "--quiet", "init"]);
		assert_eq!(words(&row()).as_deref(), Some("Not cloned yet. Update clones it"));
		assert_eq!(row().menu(), format!("-Open | Update | {rest}"));
		sandbox.git(&outer, &["submodule", "--quiet", "update"]);
		assert_eq!(row().sign(), None);
		assert_eq!(row().menu(), format!("Open | -Update | {rest}"));
		fs::write(inner.join("notes"), "mine\n").expect("written");
		assert_eq!(words(&row()).as_deref(), Some("Uncommitted changes inside"));
		let recorded = sandbox.text(&inner, &["rev-parse", "HEAD"]);
		sandbox.git(&inner, &["checkout", "--quiet", "--detach", "origin/main"]);
		let tip = sandbox.text(&inner, &["rev-parse", "HEAD"]);
		let moved = format!("At commit {}, but this repository records {}", &tip[..8], &recorded[..8]);
		assert_eq!(words(&row()), Some(format!("Uncommitted changes inside\n{moved}")));
		fs::remove_file(inner.join("notes")).expect("removed");
		assert_eq!(words(&row()), Some(moved));
		assert_eq!(row().menu(), format!("Open | Update | {rest}"));
	}

	#[test]
	fn read_test_program_that_a_submodule_names_is_not_started_to_see_its_state() {
		let sandbox = Sandbox::new().allowing_local_clones();
		let outer = sandbox.with_cloned_submodule("inner");
		let inner = outer.join("inner");
		sandbox.set(&inner, "filter.new.clean", "touch ../../ran; cat");
		fs::write(inner.join(".gitattributes"), "* filter=new\n").expect("written");
		fs::write(inner.join("file"), "changed\n").expect("written");
		let rows = Related::listed(&sandbox, &outer);
		let sign = rows[0].sign().map(|(_, words)| words);
		assert_eq!(
			sign.as_deref(),
			Some("Its Git settings name programs for Git to run, and you haven't allowed them yet. Open it to decide")
		);
		assert!(rows[0].can_open());
		assert!(!sandbox.root().join("ran").exists());
	}

	#[test]
	fn read_test_list_that_can_not_be_read_does_not_take_the_other_one_along() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("marked");
		let tree = sandbox.linked_tree(&folder, "tree", "other");
		// what a merge leaves behind
		fs::write(folder.join(".gitmodules"), "<<<<<<< HEAD\n").expect("written");
		let (opened, related) = Related::of(&sandbox, &folder);
		related.read_with(&opened.cx, |related, _| {
			assert!(related.failure.is_some());
			let folders = related.rows.iter().map(|row| &row.folder);
			assert_eq!(folders.collect::<Vec<_>>(), [&folder, &tree]);
		});
	}

	#[test]
	fn can_open_test_folder_without_a_repository_of_its_own_would_open_the_one_around_it() {
		let sandbox = Sandbox::new().allowing_local_clones();
		let outer = sandbox.with_cloned_submodule("inner");
		let inner = outer.join("inner");
		let can_open = || {
			let rows = Related::listed(&sandbox, &outer);
			assert_eq!(rows.len(), 1, "{rows:?}");
			rows[0].can_open()
		};
		// two commits of which neither holds the other, each recorded on a branch of its own
		sandbox.git(&inner, &["checkout", "--quiet", "-b", "ours"]);
		sandbox.commit(&inner, "ours", "ours\n");
		sandbox.git(&outer, &["commit", "--quiet", "--all", "--message=ours"]);
		sandbox.git(&outer, &["checkout", "--quiet", "-b", "theirs", "HEAD~1"]);
		sandbox.git(&inner, &["checkout", "--quiet", "-b", "theirs", "HEAD~1"]);
		sandbox.commit(&inner, "theirs", "theirs\n");
		sandbox.git(&outer, &["commit", "--quiet", "--all", "--message=theirs"]);
		sandbox.stops(&outer, &["merge", "main"]);
		assert!(can_open(), "a conflict is solved in there");
		fs::remove_dir_all(&inner).expect("removed");
		fs::create_dir(&inner).expect("a folder");
		assert!(!can_open(), "in conflict");
		sandbox.git(&outer, &["merge", "--abort"]);
		// git looks further up where this holds nothing
		fs::create_dir_all(inner.join(".git")).expect("a folder");
		assert!(!can_open(), "not in conflict");
	}

	#[test]
	fn sign_test_worktree_says_where_i_am_and_which_one_is_locked_or_missing() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("many");
		for branch in ["held", "gone"] {
			sandbox.git(&folder, &["branch", branch]);
		}
		let other = sandbox.linked_tree(&folder, "a", "other");
		let held = sandbox.linked_tree(&folder, "b", "held");
		sandbox.linked_tree(&folder, "c", "gone");
		sandbox.git(&folder, &["worktree", "lock", "--reason=on a disk", "../b"]);
		// git itself says nothing about the folder of a locked one
		sandbox.git(&folder, &["worktree", "lock", "../c"]);
		fs::remove_dir_all(sandbox.root().join("c")).expect("removed");
		let seen = |from: &Path| {
			let mut rows = Related::listed(&sandbox, from);
			// git lists all but the first in whatever order the disk has them
			rows.sort_by_key(|row| (row.to_string() != "many", row.to_string()));
			let rows = rows.iter().map(|row| {
				let sign = row.sign().map(|(sign, _)| sign);
				(row.to_string(), sign, row.menu())
			});
			rows.collect::<Vec<_>>()
		};
		let row = |label: &str, sign, menu: &str| (String::from(label), sign, String::from(menu));
		let away = "Open | Reveal in Finder, Open in Terminal | Remove\u{2026}";
		let main = "Open | Reveal in Finder, Open in Terminal | -Remove\u{2026}";
		let here = "-Open | Reveal in Finder, Open in Terminal | -Remove\u{2026}";
		let gone = "-Open | -Reveal in Finder, -Open in Terminal | Remove\u{2026}";
		assert_eq!(
			seen(&folder),
			[
				row("many", Some(IconName::Check), here),
				row("a", None, away),
				row("b", Some(IconName::Lock), away),
				row("c (missing)", Some(IconName::FolderX), gone),
			]
		);
		assert_eq!(
			seen(&other),
			[
				row("many", None, main),
				row("a", Some(IconName::Check), here),
				row("b", Some(IconName::Lock), away),
				row("c (missing)", Some(IconName::FolderX), gone),
			]
		);
		let rows = Related::listed(&sandbox, &folder);
		let held = rows.iter().find(|row| row.folder == held).expect("listed");
		assert_eq!(held.hint(), format!("{}\nOn \u{201c}held\u{201d}\nLocked: on a disk", held.folder.display()));
	}

	#[test]
	fn read_test_submodule_with_a_worktree_is_the_open_one_and_not_a_folder_inside_dot_git() {
		let sandbox = Sandbox::new().allowing_local_clones();
		let inner = sandbox.with_cloned_submodule("inner").join("inner");
		sandbox.git(&inner, &["worktree", "add", "--quiet", "-b", "x", "../../tree"]);
		let rows = Related::listed(&sandbox, &inner);
		// git itself names the folder in which it keeps the submodule
		let main = rows.first().expect("listed");
		assert_eq!(main.folder, inner);
		assert_eq!(main.sign().map(|(sign, _)| sign), Some(IconName::Check));
	}

	#[test]
	fn read_test_open_worktree_is_known_in_other_letters_than_git_lists_it_in() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("letters");
		let tree = sandbox.linked_tree(&folder, "tree", "other");
		let renamed = tree.with_file_name("Tree");
		fs::rename(&tree, &renamed).expect("renamed");
		let rows = Related::listed(&sandbox, &renamed);
		let signs = rows.iter().map(|row| (&row.folder, row.sign().is_some()));
		assert_eq!(signs.collect::<Vec<_>>(), [(&folder, false), (&tree, true)]);
		assert!(!rows[1].can_open() && !rows[1].can_go());
	}
}
