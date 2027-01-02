use {
	super::{Repository, Step, Target},
	crate::{
		command::{Effect, Invocation},
		git::{self, AtStake},
		vcs::{Commit, Done, DraftFile, Failure, Field, Unreadable},
	},
	smol::{fs, future},
	std::{
		collections::HashSet,
		ffi::{OsStr, OsString},
		fs::File,
		io::ErrorKind,
		os::unix::ffi::OsStrExt,
		path::{Path, PathBuf},
		sync::{Arc, Mutex},
	},
};

/// another folder for the repository, with a change of its own in it
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewWorkspace {
	pub name: OsString,
	/// the folder to make, which must not be there yet, inside a folder that is
	pub folder: PathBuf,
	/// what its first change stands on
	pub onto: Target,
}

/// a workspace that is to go, with all that goes along and the change that stays
/// it is read for the question about it, and the removal takes it back as my word for exactly this
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Leaving {
	pub name: OsString,
	/// nothing where jj never wrote it down
	pub folder: Option<PathBuf>,
	/// the current change there, which has every edit that was saved
	pub change: Commit,
	/// what only the folder has, where nothing but ignored files and other repositories can be
	pub stake: AtStake,
}

impl Leaving {
	/// whether nothing else would go than what was agreed to, while the change that stays can have got more edits
	fn is_as_agreed(&self, agreed: &Self) -> bool {
		let is_the_same = self.name == agreed.name && self.folder == agreed.folder;
		is_the_same && self.change.change() == agreed.change.change() && self.stake == agreed.stake
	}

	/// what the description that is typed there goes by
	fn draft(&self) -> &str {
		let change = self.change.revision.as_ref().map(|revision| &revision.change);
		let change = change.filter(|change| change.offset.is_none());
		change.map_or(&self.change.hash, |change| &change.letters)
	}
}

/// a workspace as it was in one state of the repository
struct Seat {
	name: OsString,
	folder: Option<PathBuf>,
	commit: String,
	change: String,
	parents: Vec<String>,
	is_current: bool,
}

impl Seat {
	const TEMPLATE: [&'static str; 6] = [
		"stringify(name)",
		"if(root, root)",
		"target.commit_id()",
		"target.change_id()",
		"target.parents().map(|parent| parent.commit_id()).join(\" \")",
		"if(current_workspace, \"+\", \"-\")",
	];

	fn parse(fields: &[&[u8]]) -> Option<Self> {
		let [name, folder, commit, change, parents, is_current] = fields else {
			return None;
		};
		let parents = parents.split(|byte| *byte == b' ').filter(|parent| !parent.is_empty());
		Some(Self {
			name: Field::name(name)?,
			folder: Field::name(folder).map(PathBuf::from),
			commit: Field::hash(commit)?,
			change: str::from_utf8(change).ok().filter(|change| Repository::is_change(change))?.into(),
			parents: parents.map(Field::hash).collect::<Option<_>>()?,
			is_current: *is_current == b"+",
		})
	}

	/// whether it is also one of these, where one with another name was only renamed unless that one is here too
	fn is_among(&self, others: &[Self], here: &[Self]) -> bool {
		let is_new = |other: &Self| here.iter().all(|seat| seat.name != other.name);
		others.iter().any(|other| other.name == self.name || (other.change == self.change && is_new(other)))
	}
}

impl Repository {
	/// what saves the files on the disk, which the activity log has for every folder that the app saved before it went
	pub(super) const SAVE: [&'static str; 2] = ["util", "snapshot"];

	async fn seats(&self, at: &str) -> Result<Vec<Seat>, Failure> {
		let listed = self.list(at, &["workspace", "list"], &Self::template(&Seat::TEMPLATE)).await?;
		let seats = Self::fields(&listed, Seat::TEMPLATE.len()).map(|fields| Seat::parse(&fields));
		seats.collect::<Option<_>>().ok_or(Failure::Unreadable(Unreadable::References))
	}

	/// the repository as it is in the folder of another workspace
	async fn beside(&self, folder: &Path) -> Result<Self, Failure> {
		if fs::symlink_metadata(folder.join(".git")).await.is_err() {
			return Err(Failure::NotColocated(folder.to_path_buf()));
		}
		let git = self.git.linked(folder).await?;
		Ok(Self {
			git,
			listed: Arc::default(),
			last_save: Arc::<Mutex<_>>::default(),
			made: Arc::default(),
			moves: Arc::default(),
		})
	}

	/// the file that says where a workspace was that the app removed, by its change, because jj forgets that
	fn folder_of(&self, change: &str) -> DraftFile {
		DraftFile::new(self.git.git_directory(), &format!("folder-{change}"))
	}

	fn adding(&self, name: &OsStr, folder: &Path, onto: Vec<String>) -> Result<Invocation, Failure> {
		// my settings can say no to a folder for git, without which the app can't open it
		let add = Invocation::jj(Effect::Writes, self.folder(), &["workspace", "add", "--colocate"]);
		let add = onto.into_iter().fold(add.option("--name", name), |add, onto| add.option("--revision", onto));
		Ok(add.operand(folder)?)
	}

	pub(super) async fn add_workspace(&self, new: &NewWorkspace, alone: &Arc<File>) -> Result<Done, Failure> {
		let folder = git::Repository::new_folder(&new.folder).await?;
		self.check_that_it_is_one(&new.onto).await?;
		let before = self.latest_operation().await?;
		self.run_quietly(self.adding(&new.name, &folder, vec![new.onto.revset()])?, alone).await?;
		self.steps_since(before, None, format!("Add workspace {}", new.name.display()), String::new()).await
	}

	/// what goes with a workspace, after its files were saved into its change
	pub async fn leaving(&self, name: &OsStr) -> Result<Leaving, Failure> {
		let alone = Arc::new(self.git.alone().await?);
		self.leaving_alone(name, &alone).await
	}

	/// the same for whoever holds the lock already
	async fn leaving_alone(&self, name: &OsStr, alone: &Arc<File>) -> Result<Leaving, Failure> {
		let seats = self.seats("@").await?;
		let seat = seats.iter().find(|seat| seat.name == name).ok_or(Failure::NoSuchWorkingTree)?;
		if seat.is_current {
			return Err(Failure::OpenWorkingTree);
		}
		let (name, folder) = (seat.name.clone(), seat.folder.clone());
		let is_missing = match &folder {
			Some(folder) => match fs::symlink_metadata(folder).await {
				Ok(_) => false,
				Err(error) if error.kind() == ErrorKind::NotFound => true,
				Err(error) => return Err(Failure::FileUnreadable(error.kind())),
			},
			None => true,
		};
		let only = |mut found: Vec<Commit>| found.pop().ok_or(Failure::RewrittenSince);
		let Some(there) = folder.as_deref().filter(|_| !is_missing) else {
			let change = only(self.changes(&Target::Commit(seat.commit.clone()).revset(), 1).await?)?;
			return Ok(Leaving { name, folder, change, stake: AtStake { is_missing, ..AtStake::default() } });
		};
		let real = async |folder: &Path| fs::canonicalize(folder).await.map_err(Failure::unreadable);
		let around = real(there).await?;
		// this one too, whose folder jj can know by an old name
		let others = seats.iter().filter(|other| other.name != name).filter_map(|other| other.folder.as_deref());
		for other in others.chain([self.folder()]) {
			if real(other).await.is_ok_and(|other| other.starts_with(&around)) {
				return Err(Failure::HoldsWorkingTrees);
			}
		}
		let there = self.beside(there).await?;
		// by now another repository or another workspace can stand in that folder
		let shared = [self.git.shared_directory().await?, there.git.shared_directory().await?];
		let is_ours = real(&shared[0]).await? == real(&shared[1]).await?;
		if !is_ours || !there.seats("@").await?.iter().any(|seat| seat.is_current && seat.name == name) {
			return Err(Failure::NoSuchWorkingTree);
		}
		there.save_alone(alone).await?;
		let (mut stake, mut loose, listed) = there.git.beside_jj().await?;
		let known = there.files_of_the_current().await?.into_iter().collect::<HashSet<_>>();
		loose.retain(|file| !known.contains(file));
		// git goes by the commit below, so it lists a file that jj was told to let go of and that is ignored since
		let (saved, let_go) = listed.into_iter().partition::<Vec<_>, _>(|file| known.contains(file));
		stake.ignored.extend(let_go);
		stake.ignored.sort();
		// jj never looks at a file outside of what the workspace is to have
		let has = there.ask(|folder: &Path| Invocation::jj(Effect::Reads, folder, &["sparse", "list"])).await?;
		let has = has.split(|byte| *byte == b'\n').filter(|path| !path.is_empty());
		let has = has.map(|path| Path::new(OsStr::from_bytes(if path == b"." { b"" } else { path }))).collect::<Vec<_>>();
		loose.extend(saved.into_iter().filter(|file| !has.iter().any(|path| file.starts_with(path))));
		if !loose.is_empty() {
			return Err(Failure::LeavesOut(loose));
		}
		Ok(Leaving { name, folder, change: only(there.changes("@", 1).await?)?, stake })
	}

	/// removes a workspace with its folder, if what only that has is exactly what i agreed to lose
	pub(super) async fn remove_workspace(&self, agreed: &Leaving, alone: &Arc<File>) -> Result<Done, Failure> {
		let now = self.leaving_alone(&agreed.name, alone).await?;
		if !now.is_as_agreed(agreed) {
			return Err(Failure::NotAsAgreed);
		}
		let done = self.run_as_a_step(self.removal_of(&now).await?, String::new(), alone).await?;
		Ok(match self.has_late_edit(&now).await? {
			true => Done::GitSays(String::from(Self::SAVED_MEANWHILE)),
			false => done,
		})
	}

	/// whether an editor saved a file right before the folder was removed, which jj then keeps in a change of its own
	/// it has no operation of its own, so going back to before the removal would lose it
	async fn has_late_edit(&self, leaving: &Leaving) -> Result<bool, Failure> {
		let late = format!("commit_id({})+ ~ at_operation(@-, all())", leaving.change.hash);
		Ok(!leaving.stake.is_missing && !self.is_nowhere(late).await?)
	}

	/// the command that removes it, once it is written down what an undo needs
	/// jj looks at the files once more itself, and keeps a workspace with one that it can't save
	async fn removal_of(&self, leaving: &Leaving) -> Result<Invocation, Failure> {
		let asked = |command| Invocation::jj(Effect::Writes, self.folder(), &["workspace", command]);
		let Some(folder) = leaving.folder.as_deref().filter(|_| !leaving.stake.is_missing) else {
			return Ok(asked("forget").operand(&leaving.name)?);
		};
		let there = self.beside(folder).await?;
		// by the name that it was saved under, which the activity log has
		let folder = there.folder().to_str();
		if let (Some(change), Some(name), Some(to)) = (leaving.change.change(), leaving.name.to_str(), folder) {
			let file = self.folder_of(change);
			file.keep(&file.read(), &(String::from(name), String::from(to)))?;
		}
		there.hand_over(self, leaving.draft())?;
		Ok(asked("remove").operand(&leaving.name)?)
	}

	/// puts a description that was typed here and is not in jj yet where another workspace finds it, unless that has
	/// one of its own
	fn hand_over(&self, to: &Self, change: &str) -> Result<(), Failure> {
		let (typed, theirs) = (self.draft(change).read(), to.draft(change));
		let nothing = Default::default();
		if typed != nothing && theirs.read() == nothing {
			theirs.keep(&nothing, &typed)?;
		}
		Ok(())
	}

	/// makes the folders fit to the state that is to come back, because jj itself only knows the workspaces by name
	/// one that goes takes nothing along that only its folder has, and one that comes back is there for the files of
	/// its change, which `fill_workspaces` writes once jj is in that state
	pub(super) async fn fit_workspaces(
		&self,
		step: &Step,
		alone: &Arc<File>,
	) -> Result<(bool, Vec<(PathBuf, String)>), Failure> {
		let (now, then) = future::zip(self.seats("@"), self.seats(&step.to)).await;
		let (now, then) = (now?, then?);
		// one that can't go or come keeps all of them as they are
		let (mut going, mut coming) = (Vec::new(), Vec::new());
		for seat in now.iter().filter(|seat| !seat.is_current && !seat.is_among(&then, &now)) {
			let leaving = match self.leaving_alone(&seat.name, alone).await {
				// one that was added in a terminal can be without git, and then only its name goes, as in jj itself
				Err(Failure::NotColocated(_)) => continue,
				leaving => leaving?,
			};
			if leaving.stake.is_missing {
				continue;
			}
			// what was only saved now would not be in the state that an undo of this undo goes back to
			if leaving.stake != AtStake::default() || leaving.change.hash != seat.commit {
				return Err(Failure::UndoStale(step.title.clone()));
			}
			going.push(leaving);
		}
		for seat in then.iter().filter(|seat| !seat.is_among(&now, &then)) {
			let (name, folder) = self.folder_of(&seat.change).read();
			if folder.is_empty() || seat.name != name.as_str() {
				continue;
			}
			// a file that came with the repository could have its files written anywhere on this disk, so only a folder
			// comes back that the app had jj save, as it does right before it removes one
			let saved = Invocation::jj(Effect::Writes, Path::new(&folder), &Self::SAVE);
			if !self.git.runner().log().has_started(&saved).map_err(Failure::Unlogged)? {
				continue;
			}
			let folder = match git::Repository::new_folder(Path::new(&folder)).await {
				Ok(folder) => folder,
				Err(_) if going.iter().any(|leaving| leaving.folder.as_deref() == Some(Path::new(&folder))) => {
					PathBuf::from(folder)
				}
				Err(_) if fs::symlink_metadata(&folder).await.is_ok() => {
					return Err(Failure::LeftInTheWay(PathBuf::from(folder)));
				}
				// the disk or the folder around it is gone, and the name comes back all the same
				Err(_) => continue,
			};
			coming.push((seat, folder));
		}
		let is_moved = !going.is_empty() || !coming.is_empty();
		for leaving in going {
			self.run_quietly(self.removal_of(&leaving).await?, alone).await?;
			if self.has_late_edit(&leaving).await? {
				return Err(Failure::UndoStale(step.title.clone()));
			}
		}
		let mut back = Vec::new();
		for (seat, folder) in coming {
			// on top of what its change stands on, because git then knows already where it is
			let parents = seat.parents.iter().map(|parent| Target::Commit(parent.clone()).revset());
			self.run_quietly(self.adding(&seat.name, &folder, parents.collect())?, alone).await?;
			back.push((folder, seat.change.clone()));
		}
		Ok((is_moved, back))
	}

	/// writes the files of the workspaces that came back
	/// one where that fails is stale, which it says when it is opened, with the button that tries it again
	pub(super) async fn fill_workspaces(&self, back: Vec<(PathBuf, String)>, alone: &Arc<File>) {
		for (folder, change) in back {
			let update = Invocation::jj(Effect::Writes, &folder, &["workspace", "update-stale"]);
			self.run_quietly(update, alone).await.ok();
			if let Ok(there) = self.beside(&folder).await {
				self.hand_over(&there, &change).ok();
			}
		}
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{Leaving, NewWorkspace},
		crate::{
			jj::{Action, Repository, Target},
			sandbox::Sandbox,
			vcs::{Done, Failure},
		},
		std::{
			ffi::{OsStr, OsString},
			fs,
			path::{Path, PathBuf},
		},
	};

	impl Sandbox {
		/// a repository with one commit, and a workspace on top of it that the app added
		pub(in crate::jj) fn jj_workspace(&self, name: &str) -> (PathBuf, PathBuf) {
			let main = self.jj_repository("main");
			self.jj_commit(&main, "base");
			fs::write(main.join(".gitignore"), "target/\n").expect("written");
			self.jj_commit(&main, "rules");
			self.jj_add(&main, name).expect("added");
			(main, self.root().join(name))
		}

		fn jj_add(&self, folder: &Path, name: &str) -> Result<Done, Failure> {
			let onto = Target::Change(self.jj_change(folder, "@-"));
			let new = NewWorkspace { name: OsString::from(name), folder: self.root().join(name), onto };
			self.jj_apply(folder, Action::AddWorkspace(new))
		}

		pub fn jj_leaving(&self, folder: &Path, name: &str) -> Result<Leaving, Failure> {
			let opened = smol::block_on(Repository::open(folder, self.runner().clone(), &[])).expect("a repository");
			smol::block_on(opened.leaving(OsStr::new(name)))
		}

		fn jj_remove(&self, folder: &Path, leaving: Leaving) -> Result<Done, Failure> {
			self.jj_apply(folder, Action::RemoveWorkspace(Box::new(leaving)))
		}

		/// the names of the workspaces with the change that each one is at
		fn jj_seats(&self, folder: &Path) -> Vec<(String, String)> {
			let seats = ["workspace", "list", "--template=stringify(name) ++ \"\\0\" ++ target.change_id() ++ \"\\n\""];
			let listed = String::from_utf8(self.jj(folder, &seats).output).expect("text");
			let seats = listed.lines().filter_map(|seat| seat.split_once('\0'));
			seats.map(|(name, change)| (String::from(name), String::from(change))).collect()
		}
	}

	#[test]
	fn remove_workspace_test_edits_are_saved_first_and_undo_and_redo_take_the_folder_along() {
		let sandbox = Sandbox::new();
		let name = "it's a \"b\" *";
		let (main, side) = sandbox.jj_workspace(name);
		assert!(side.join(".git").exists());
		fs::write(side.join("not saved"), "mine").expect("written");
		let leaving = sandbox.jj_leaving(&main, name).expect("a look");
		assert!(leaving.stake.ignored.is_empty() && leaving.stake.repositories.is_empty(), "{leaving:?}");
		// one more edit while the question is open belongs to the same change
		fs::write(side.join("later"), "mine too").expect("written");
		let seats = sandbox.jj_seats(&main);
		let done = sandbox.jj_remove(&main, leaving).expect("removed");
		assert!(!side.exists());
		assert_eq!(sandbox.jj_seats(&main).len(), 1);
		let removed = sandbox.jj_apply(&main, Action::Undo(done.back()));
		for file in ["not saved", "later", "base.txt"] {
			assert!(side.join(file).exists(), "{file}: {removed:?}");
		}
		assert_eq!(sandbox.jj_seats(&main), seats);
		// it works there again, and nothing in git is out of step
		assert_eq!(sandbox.text(&side, &["status", "--short", "base.txt"]), "");
		let Ok(Done::SteppedBack(step)) = removed else { panic!("{removed:?}") };
		let again = sandbox.jj_apply(&main, Action::Redo(step));
		assert!(matches!(again, Ok(Done::SteppedForward(_))), "{again:?}");
		assert!(!side.exists());
		assert_eq!(sandbox.jj_seats(&main).len(), 1);
	}

	#[test]
	fn leaving_test_names_what_only_the_folder_has_and_a_new_one_is_asked_about_again() {
		let sandbox = Sandbox::new();
		let (main, side) = sandbox.jj_workspace("side");
		fs::create_dir(side.join("target")).expect("a folder");
		fs::write(side.join("target/built"), "1").expect("written");
		for (folder, options) in
			[("inner", &["git", "init", "--colocate"][..]), ("hidden", &["git", "init", "--no-colocate"])]
		{
			fs::create_dir(side.join(folder)).expect("a folder");
			sandbox.jj(&side.join(folder), options);
		}
		let leaving = sandbox.jj_leaving(&main, "side").expect("a look");
		assert_eq!(leaving.stake.ignored, [Path::new("target/")]);
		assert_eq!(leaving.stake.repositories, [Path::new("hidden/"), Path::new("inner/")]);
		fs::create_dir(side.join("more")).expect("a folder");
		sandbox.jj(&side.join("more"), &["git", "init"]);
		assert_eq!(sandbox.jj_remove(&main, leaving), Err(Failure::NotAsAgreed));
		assert!(side.join("target/built").exists());
		// what jj leaves out is in no change, so nothing goes
		fs::write(side.join("film"), vec![0; 2_000_000]).expect("written");
		assert_eq!(sandbox.jj_leaving(&main, "side"), Err(Failure::LeavesOut(vec![PathBuf::from("film")])));
	}

	#[test]
	fn leaving_test_file_that_jj_does_not_look_at_anymore_is_never_lost_in_silence() {
		let sandbox = Sandbox::new();
		let (main, side) = sandbox.jj_workspace("side");
		fs::write(side.join(".gitignore"), "target/\nbase.txt\n").expect("written");
		sandbox.jj(&side, &["file", "untrack", "base.txt"]);
		fs::write(side.join("base.txt"), "my settings").expect("written");
		let leaving = sandbox.jj_leaving(&main, "side").expect("a look");
		assert_eq!(leaving.stake.ignored, [Path::new("base.txt")]);
		let other = sandbox.root().join("other");
		sandbox.jj_add(&main, "other").expect("added");
		sandbox.jj(&other, &["sparse", "set", "--clear", "--add", ".gitignore"]);
		assert!(sandbox.jj_leaving(&main, "other").expect("a look").stake.ignored.is_empty());
		fs::write(other.join("base.txt"), "put there").expect("written");
		assert_eq!(sandbox.jj_leaving(&main, "other"), Err(Failure::LeavesOut(vec![PathBuf::from("base.txt")])));
	}

	#[test]
	fn has_late_edit_test_file_that_only_the_removal_itself_saved() {
		for is_late in [false, true] {
			let sandbox = Sandbox::new();
			let (main, side) = sandbox.jj_workspace("side");
			let leaving = sandbox.jj_leaving(&main, "side").expect("a look");
			if is_late {
				fs::write(side.join("late"), "mine").expect("written");
			}
			sandbox.jj(&main, &["workspace", "remove", "side"]);
			let found = smol::block_on(sandbox.open_jj(&main).has_late_edit(&leaving));
			assert_eq!(found, Ok(is_late));
		}
	}

	#[test]
	fn fit_workspaces_test_undo_of_a_workspace_without_git_leaves_its_folder() {
		let sandbox = Sandbox::new();
		let (main, _) = sandbox.jj_workspace("side");
		let add = ["workspace", "add", "--no-colocate", "--name=plain", "--revision=@-", "../plain"];
		sandbox.jj(&main, &add);
		let undone = sandbox.jj_apply(&main, Action::Undo(sandbox.jj_step(&main)));
		assert!(matches!(undone, Ok(Done::SteppedBack(_))), "{undone:?}");
		assert!(sandbox.root().join("plain/base.txt").exists());
	}

	#[test]
	fn leaving_test_folder_that_is_gone_or_holds_something_else_by_now() {
		let sandbox = Sandbox::new();
		let (main, side) = sandbox.jj_workspace("side");
		fs::write(side.join("saved"), "1").expect("written");
		sandbox.jj(&side, &["util", "snapshot"]);
		fs::rename(&side, sandbox.root().join("moved")).expect("moved");
		let leaving = sandbox.jj_leaving(&main, "side").expect("a look");
		assert!(leaving.stake.is_missing);
		// another repository in its place is none of its business
		sandbox.jj_repository("side");
		assert_eq!(sandbox.jj_remove(&main, leaving.clone()), Err(Failure::NoSuchWorkingTree));
		fs::remove_dir_all(&side).expect("removed");
		let done = sandbox.jj_remove(&main, leaving.clone()).expect("forgotten");
		assert_eq!(sandbox.jj_seats(&main).len(), 1);
		assert!(sandbox.root().join("moved/saved").exists());
		let back = sandbox.jj_apply(&main, Action::Undo(done.back()));
		assert!(matches!(back, Ok(Done::SteppedBack(_))), "{back:?}");
		assert_eq!(sandbox.jj_seats(&main).len(), 2);
		assert!(!side.exists());
		// neither the open one nor the one that has the repository goes
		assert_eq!(sandbox.jj_leaving(&main, "default"), Err(Failure::OpenWorkingTree));
	}

	#[test]
	fn add_workspace_test_undo_takes_it_away_only_while_it_holds_nothing_of_its_own() {
		let sandbox = Sandbox::new();
		let (main, side) = sandbox.jj_workspace("side");
		let step = sandbox.jj_step(&main);
		assert_eq!(step.title, "Create initial working-copy commit in workspace side");
		fs::create_dir(side.join("target")).expect("a folder");
		let undone = || sandbox.jj_apply(&main, Action::Undo(step.clone()));
		assert_eq!(undone(), Err(Failure::UndoStale(step.title.clone())));
		fs::remove_dir(side.join("target")).expect("removed");
		fs::write(side.join("mine"), "1").expect("written");
		assert_eq!(undone(), Err(Failure::UndoStale(step.title.clone())));
		assert!(side.join("mine").exists());
		// the edit was saved there, which is the last action by now
		assert_eq!(undone(), Err(Failure::NotTheLastAction));
	}

	#[test]
	fn add_workspace_test_both_operations_are_one_step_and_the_folder_has_to_be_new() {
		let sandbox = Sandbox::new();
		let (main, side) = sandbox.jj_workspace("side");
		assert_eq!(sandbox.jj_add(&main, "side"), Err(Failure::NotANewFolder));
		let undone = sandbox.jj_apply(&main, Action::Undo(sandbox.jj_step(&main)));
		let Ok(Done::SteppedBack(step)) = undone else { panic!("{undone:?}") };
		assert!(!side.exists());
		assert_eq!(sandbox.jj_seats(&main).len(), 1);
		let again = sandbox.jj_apply(&main, Action::Redo(step));
		assert!(matches!(again, Ok(Done::SteppedForward(_))), "{again:?}");
		assert!(side.join("base.txt").exists());
	}

	#[test]
	fn fit_workspaces_test_folder_that_the_app_never_saved_is_not_written_for_an_undo() {
		let sandbox = Sandbox::new();
		let (main, side) = sandbox.jj_workspace("side");
		let leaving = sandbox.jj_leaving(&main, "side").expect("a look");
		let change = String::from(leaving.change.change().expect("a change"));
		let done = sandbox.jj_remove(&main, leaving).expect("removed");
		let planted = sandbox.root().join("planted");
		let file = main.join(".git/gooey").join(format!("folder-{change}"));
		fs::write(file, format!("side\n{}", planted.display())).expect("written");
		sandbox.jj_apply(&main, Action::Undo(done.back())).expect("undone");
		assert_eq!(sandbox.jj_seats(&main).len(), 2);
		assert!(!planted.exists() && !side.exists());
	}

	#[test]
	fn remove_workspace_test_description_that_was_typed_there_goes_along() {
		let sandbox = Sandbox::new();
		let (main, side) = sandbox.jj_workspace("side");
		let leaving = sandbox.jj_leaving(&main, "side").expect("a look");
		let change = String::from(leaving.change.change().expect("a change"));
		let draft = |folder: &Path| {
			let opened = smol::block_on(Repository::open(folder, sandbox.runner().clone(), &[])).expect("a repository");
			opened.draft(&change)
		};
		let typed = Sandbox::draft("Fix it", "");
		draft(&side).keep(&Default::default(), &typed).expect("kept");
		let done = sandbox.jj_remove(&main, leaving).expect("removed");
		assert_eq!(draft(&main).read(), typed);
		sandbox.jj_apply(&main, Action::Undo(done.back())).expect("undone");
		assert_eq!(draft(&side).read(), typed);
	}

	#[test]
	fn fit_workspaces_test_one_that_can_not_go_keeps_the_others_too() {
		let sandbox = Sandbox::new();
		let (main, _) = sandbox.jj_workspace("aaa");
		sandbox.jj_add(&main, "bbb").expect("added");
		let bbb = sandbox.root().join("bbb");
		fs::create_dir(bbb.join("target")).expect("a folder");
		fs::write(bbb.join("target/mine"), "1").expect("written");
		let (past, _) = smol::block_on(sandbox.open_jj(&main).past(200)).expect("a log");
		let step = past[1].step.clone().expect("a step");
		let refused = sandbox.jj_apply(&main, Action::Undo(step.clone()));
		assert_eq!(refused, Err(Failure::UndoStale(step.title)));
		assert!(["aaa", "bbb"].iter().all(|name| sandbox.root().join(name).join("base.txt").exists()));
		assert_eq!(sandbox.jj_seats(&main).len(), 3);
	}

	#[test]
	fn fit_workspaces_test_one_at_the_same_change_as_another_comes_back_with_its_folder() {
		let sandbox = Sandbox::new();
		let (main, side) = sandbox.jj_workspace("side");
		let same = Target::Change(sandbox.jj_change(&main, "@"));
		sandbox.jj_apply(&side, Action::Edit(same)).expect("edited");
		let leaving = sandbox.jj_leaving(&main, "side").expect("a look");
		let done = sandbox.jj_remove(&main, leaving).expect("removed");
		assert!(!side.exists());
		sandbox.jj_apply(&main, Action::Undo(done.back())).expect("undone");
		assert!(side.join("base.txt").exists());
		assert_eq!(sandbox.jj_seats(&main).len(), 2);
	}
}
