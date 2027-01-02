use {
	super::{Repository, Step, Target},
	crate::{
		command::{Effect, Invocation},
		git,
		vcs::{Done, Failure, References},
	},
	smol::channel::Receiver,
	std::{
		ffi::{OsStr, OsString},
		fmt::{self, Display, Formatter},
		fs::File,
		sync::Arc,
	},
};

/// a name that stands at a change, which jj keeps here and for every remote
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Named {
	Bookmark(OsString),
	Tag(OsString),
}

/// what can be done with the names of a repository, where the remotes are the ones that it is done on as well
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Naming {
	Create {
		name: Named,
		target: Target,
	},
	/// has a bookmark stand at another change
	Move {
		name: OsString,
		to: Target,
		/// whether that is fine where the change isn't on top of where the bookmark is
		anyway: bool,
	},
	Rename {
		from: OsString,
		to: OsString,
	},
	Delete {
		name: Named,
		remotes: Vec<OsString>,
	},
	Push {
		name: Named,
		remote: OsString,
		/// whether it was deleted here and is to go there too
		deletes: bool,
	},
	/// whether a bookmark goes along with the one of the same name on a remote
	Track {
		name: OsString,
		remote: OsString,
		tracks: bool,
	},
}

/// what can be done with the remotes, which jj has to do because it knows what each of them had
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Remoting {
	Add {
		name: OsString,
		address: OsString,
	},
	/// nothing for an address that stays
	Edit {
		name: OsString,
		fetch: Option<OsString>,
		push: Option<OsString>,
	},
	Rename {
		from: OsString,
		to: OsString,
	},
	Remove(OsString),
}

impl Named {
	pub fn name(&self) -> &OsStr {
		match self {
			Self::Bookmark(name) | Self::Tag(name) => name,
		}
	}

	/// the name as the lists of git have it
	pub fn in_full(&self) -> OsString {
		match self {
			Self::Bookmark(name) => References::full("refs/heads", name),
			Self::Tag(name) => References::full("refs/tags", name),
		}
	}

	/// what it is called in a sentence
	pub fn kind(&self) -> &'static str {
		match self {
			Self::Bookmark(_) => "bookmark",
			Self::Tag(_) => "tag",
		}
	}

	fn option(&self) -> &'static str {
		match self {
			Self::Bookmark(_) => "--bookmark",
			Self::Tag(_) => "--tag",
		}
	}

	fn here(&self) -> String {
		format!("{}s({})", self.kind(), Repository::exactly(self.name()))
	}

	pub(super) fn on(&self, remote: &OsStr) -> String {
		format!("remote_{}s({}, remote={})", self.kind(), Repository::exactly(self.name()), Repository::exactly(remote))
	}
}

impl Display for Named {
	fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
		write!(formatter, "{} {}", self.kind(), self.name().display())
	}
}

impl Naming {
	/// what it does in words, while it runs, once it is done and where it failed, and what it does that to
	pub(super) fn described(&self) -> ([&'static str; 3], String) {
		match self {
			Self::Create { name, .. } => (["Creating", "Created", "Create failed:"], name.to_string()),
			Self::Move { name, to, .. } => {
				let to = match to {
					Target::Latest => String::new(),
					to => format!(" to {}", to.short()),
				};
				(["Moving", "Moved", "Move failed:"], format!("bookmark {}{to}", name.display()))
			}
			Self::Rename { from, to } => {
				let what = format!("bookmark {} to {}", from.display(), to.display());
				(["Renaming", "Renamed", "Rename failed:"], what)
			}
			Self::Delete { name, .. } => (["Deleting", "Deleted", "Delete failed:"], name.to_string()),
			Self::Push { name, remote, deletes: false } => {
				(["Pushing", "Pushed", "Push failed:"], format!("{name} to {}", remote.display()))
			}
			Self::Push { name, remote, deletes: true } => {
				(["Deleting", "Deleted", "Delete failed:"], format!("{name} on {}", remote.display()))
			}
			Self::Track { name, remote, tracks } => {
				let words = match tracks {
					true => ["Tracking", "Tracked", "Track failed:"],
					false => ["Untracking", "Untracked", "Untrack failed:"],
				};
				(words, format!("bookmark {} on {}", name.display(), remote.display()))
			}
		}
	}

	/// whether it has to do with a remote itself
	pub(super) fn pushes(&self) -> bool {
		match self {
			Self::Push { .. } => true,
			Self::Delete { remotes, .. } => !remotes.is_empty(),
			_ => false,
		}
	}
}

impl Remoting {
	pub(super) fn described(&self) -> ([&'static str; 3], String) {
		let remote = |name: &OsStr| format!("remote {}", name.display());
		match self {
			Self::Add { name, .. } => (["Adding", "Added", "Add failed:"], remote(name)),
			Self::Edit { name, .. } => (["Editing", "Edited", "Edit failed:"], remote(name)),
			Self::Rename { from, to } => {
				(["Renaming", "Renamed", "Rename failed:"], format!("{} to {}", remote(from), to.display()))
			}
			Self::Remove(name) => (["Removing", "Removed", "Remove failed:"], remote(name)),
		}
	}
}

impl Repository {
	/// a name as jj reads the ones that are new to it, which would otherwise be a syntax error with a `#` in it
	pub(super) fn new_name(name: &OsStr) -> String {
		Invocation::quoted(&name.to_string_lossy())
	}

	/// said in the place of an undo that would take edits along
	pub(super) const SAVED_MEANWHILE: &'static str =
		"Done. Files were edited in the meantime, so there's no Undo for this.";

	/// one of the commands that are there for bookmarks and for tags
	fn about_names(&self, name: &Named, command: &'static str) -> Invocation {
		Invocation::jj(Effect::Writes, self.folder(), &[name.kind(), command])
	}

	pub(super) async fn apply_to_names(
		&self,
		naming: Naming,
		alone: &Arc<File>,
		stopped: &Receiver<()>,
	) -> Result<Done, Failure> {
		match naming {
			Naming::Create { name, target } => {
				self.check_that_it_is_one(&target).await?;
				let command = match name {
					Named::Bookmark(_) => "create",
					// it refuses one that is there already, just like the other one
					Named::Tag(_) => "set",
				};
				let create = self.about_names(&name, command).option("--revision", target.revset());
				self.run_as_a_step(create.operand(Self::new_name(name.name()))?, String::new(), alone).await
			}
			Naming::Move { name, to, anyway } => {
				self.check_that_it_is_one(&to).await?;
				let to = to.revset();
				let name = Named::Bookmark(name);
				if self.is_nowhere(name.here()).await? {
					return Err(Failure::NameGone);
				}
				// jj itself does no more than warn of it once it is done
				if !anyway && !self.is_nowhere(format!("{} ~ ::{to}", name.here())).await? {
					return Err(Failure::MovedSince);
				}
				let moves = self.about_names(&name, "move").option("--to", to);
				self.run_as_a_step(moves.operand(Self::exactly(name.name()))?, String::new(), alone).await
			}
			Naming::Rename { from, to } => {
				let [from, to] = [from, to].map(|name| Self::new_name(&name));
				let rename = Invocation::jj(Effect::Writes, self.folder(), &["bookmark", "rename"]);
				self.run_as_a_step(rename.operand(from)?.operand(to)?, String::new(), alone).await
			}
			Naming::Delete { name, remotes } => self.delete_name(&name, &remotes, alone, stopped).await,
			Naming::Push { name, remote, deletes } => {
				let (is_gone, is_gone_there) = (self.is_nowhere(name.here()).await?, self.is_nowhere(name.on(&remote)).await?);
				// jj makes a deletion of a name that is gone by now, and says nothing where there is none to delete
				if is_gone != deletes || (deletes && is_gone_there) {
					return Err(if is_gone { Failure::NameGone } else { Failure::MovedSince });
				}
				if is_gone_there {
					// jj makes no new name on a second remote that it isn't told to track there
					self.track(&name, &remote, true, alone).await?;
				}
				self.push_name(&name, &remote, alone, stopped).await.map(|()| Done::Pushed)
			}
			Naming::Track { name, remote, tracks } => {
				let name = Named::Bookmark(name);
				if self.is_nowhere(name.on(&remote)).await? {
					return Err(Failure::NameGone);
				}
				let before = self.latest_operation().await?;
				self.track(&name, &remote, tracks, alone).await?;
				self.made_since(&before, String::new()).await
			}
		}
	}

	pub(super) async fn track(
		&self,
		name: &Named,
		remote: &OsStr,
		tracks: bool,
		alone: &Arc<File>,
	) -> Result<(), Failure> {
		let track = self.about_names(name, if tracks { "track" } else { "untrack" });
		let track = track.option("--remote", Self::exactly(remote)).operand(Self::exactly(name.name()))?;
		self.run_quietly(track, alone).await.map(|_| ())
	}

	/// has a remote take over where a name stands here, which deletes one there that was deleted here
	async fn push_name(
		&self,
		name: &Named,
		remote: &OsStr,
		alone: &Arc<File>,
		stopped: &Receiver<()>,
	) -> Result<(), Failure> {
		let push = Invocation::jj(Effect::Writes, self.folder(), &["git", "push"]);
		let push = push.option("--remote", Self::exactly(remote)).option(name.option(), Self::exactly(name.name()));
		self.push_to(push, remote, alone, stopped).await
	}

	/// deletes a name here and on these remotes, where one that is only on a remote has to be here first
	async fn delete_name(
		&self,
		name: &Named,
		remotes: &[OsString],
		alone: &Arc<File>,
		stopped: &Receiver<()>,
	) -> Result<Done, Failure> {
		let before = self.latest_operation().await?;
		let was_here = !self.is_nowhere(name.here()).await?;
		if !was_here {
			for remote in remotes {
				if self.is_nowhere(name.on(remote)).await? {
					return Err(Failure::NameGone);
				}
				self.track(name, remote, true, alone).await?;
			}
			if remotes.is_empty() {
				return Err(Failure::NameGone);
			}
		}
		let delete = self.about_names(name, "delete").operand(Self::exactly(name.name()))?;
		self.run_quietly(delete, alone).await?;
		let deleted = self.latest_operation().await?;
		for (count, remote) in remotes.iter().enumerate() {
			if let Err(failure) = self.push_name(name, remote, alone, stopped).await {
				// what no remote took leaves all of it as it was
				if count == 0 && failure != Failure::Stopped {
					self.take_back(&before, &deleted, alone).await;
				}
				return Err(match (count, failure) {
					(0, failure) | (_, failure @ Failure::Stopped) => failure,
					(_, failure) => Failure::DeletedInPart(remotes[..count].to_vec(), Box::new(failure)),
				});
			}
		}
		let Done::Made { back, note } = self.made_since(&before, String::new()).await? else {
			return Ok(Done::NothingChanged);
		};
		if was_here && !remotes.is_empty() && self.others_changed(&before, &[]).await? {
			return Ok(Done::GitSays(String::from(Self::SAVED_MEANWHILE)));
		}
		match (was_here, remotes.is_empty()) {
			(true, true) => Ok(Done::Made { back, note }),
			(true, false) => {
				let note =
					String::from(if remotes.len() == 1 { " here and on its remote" } else { " here and on its remotes" });
				let title = format!("Delete {name}");
				let leaves = Some("It's still gone on the remote");
				Ok(Done::Made { back: Step { title, leaves, to: before, keeps_remotes: true, ..back }, note })
			}
			(false, _) => Ok(Done::Pushed),
		}
	}

	pub(super) async fn apply_to_remotes(&self, remoting: Remoting, alone: &Arc<File>) -> Result<Done, Failure> {
		let asked = |command: &'static str| Invocation::jj(Effect::Writes, self.folder(), &["git", "remote", command]);
		let asked = match remoting {
			Remoting::Add { name, address } => {
				git::Repository::takes_address(&address)?;
				asked("add").operand(name)?.operand(address)?
			}
			Remoting::Edit { name, fetch, push } => {
				// jj writes the mark over the secret that it stands for, and no undo brings that back
				[&fetch, &push].into_iter().flatten().try_for_each(|address| git::Repository::takes_address(address))?;
				let edit = [("--fetch", fetch), ("--push", push)].into_iter().filter_map(|(what, to)| Some((what, to?)));
				edit.fold(asked("set-url"), |edit, (what, address)| edit.option(what, address)).operand(name)?
			}
			Remoting::Rename { from, to } => asked("rename").operand(from)?.operand(to)?,
			Remoting::Remove(name) => asked("remove").operand(name)?,
		};
		// an undo brings back none of it, so no card offers one
		self.run_quietly(asked, alone).await
	}
}

#[cfg(test)]
mod tests {
	use {
		super::*,
		crate::{jj::Action, sandbox::Sandbox, vcs::Described},
		std::{
			fs,
			path::{Path, PathBuf},
		},
	};

	impl Sandbox {
		/// does it and says what the card would say
		fn jj_name(&self, folder: &Path, naming: Naming) -> Result<String, Failure> {
			let action = Action::Name(naming);
			let Described { words: [_, done, _], what, .. } = action.described();
			Ok(match self.jj_apply(folder, action)? {
				Done::Made { note, .. } => format!("{done} {what}{note}"),
				done => done.to_string(),
			})
		}

		fn jj_remote(&self, folder: &Path, remoting: Remoting) -> Result<Done, Failure> {
			self.jj_apply(folder, Action::Remote(remoting))
		}

		/// a clone with a change of mine that a bookmark called work stands at, and a second remote without one
		fn with_jj_work(&self) -> PathBuf {
			let (folder, _) = self.jj_clone();
			self.with_remote("second");
			self.jj(&folder, &["git", "remote", "add", "second", "../second.git"]);
			self.jj_commit(&folder, "work");
			self.jj(&folder, &["bookmark", "create", "work", "--revision=@-"]);
			folder
		}

		/// what a remote has for a name in full
		fn in_remote(&self, remote: &str, full: &str) -> String {
			let listed = self.text(&self.root().join(remote), &["for-each-ref", "--format=%(refname) %(objectname)"]);
			let listed = listed.lines().filter_map(|line| line.split_once(' '));
			listed.filter(|(known, _)| *known == full).map(|(_, commit)| String::from(commit)).collect()
		}
	}

	impl Named {
		fn bookmark(name: &str) -> Self {
			Self::Bookmark(OsString::from(name))
		}

		fn tag(name: &str) -> Self {
			Self::Tag(OsString::from(name))
		}
	}

	impl Naming {
		fn moved(name: &str, anyway: bool) -> Self {
			Self::Move { name: OsString::from(name), to: Target::Latest, anyway }
		}

		fn pushed(name: Named, remote: &str, deletes: bool) -> Self {
			Self::Push { name, remote: OsString::from(remote), deletes }
		}
	}

	impl References {
		/// what was deleted here and where it still is
		fn left(&self) -> Vec<(String, Vec<OsString>)> {
			self.gone.iter().map(|gone| (gone.name.to_string(), gone.remotes.clone())).collect()
		}
	}

	#[test]
	fn create_test_name_with_any_sign_in_it_is_made_and_one_that_is_there_is_refused() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.jj_clone();
		sandbox.jj_commit(&folder, "work");
		let work = sandbox.jj_id(&folder, "@-");
		for name in ["plain", "feature/#12", "with space", "-dash", "quo\"te", "\u{fc}|x", "all()"] {
			for name in [Named::bookmark(name), Named::tag(name)] {
				let create = || Naming::Create { name: name.clone(), target: Target::Latest };
				assert_eq!(sandbox.jj_name(&folder, create()).expect("made"), format!("Created {name}"));
				assert!(matches!(sandbox.jj_name(&folder, create()), Err(Failure::Refused(_))), "{name}");
			}
			let references = sandbox.jj_references(&folder);
			let bookmark = references.branches.iter().find(|bookmark| bookmark.name == name).expect("a bookmark");
			let tag = references.tags.iter().find(|tag| tag.name == name).expect("a tag");
			assert_eq!((&bookmark.commit, &tag.commit), (&work, &work), "{name}");
		}
		let gone = Naming::Create { name: Named::bookmark("new"), target: Target::Change("k".repeat(32)) };
		assert!(sandbox.jj_name(&folder, gone).is_err());
		sandbox.jj_apply(&folder, Action::Undo(sandbox.jj_step(&folder))).expect("undone");
		assert!(!sandbox.jj_references(&folder).tags.iter().any(|tag| tag.name == "all()"));
	}

	#[test]
	fn move_test_bookmark_follows_my_changes_and_goes_anywhere_else_only_when_i_say_so() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_jj_work();
		sandbox.jj_commit(&folder, "more");
		let (work, more) = (sandbox.jj_id(&folder, "work"), sandbox.jj_id(&folder, "@-"));
		assert_eq!(sandbox.jj_name(&folder, Naming::moved("work", false)).expect("moved"), "Moved bookmark work");
		assert_eq!(sandbox.jj_id(&folder, "work"), more);
		sandbox.jj(&folder, &["new", "work-"]);
		let aside = sandbox.jj_id(&folder, "@-");
		assert_eq!(aside, work);
		assert_eq!(sandbox.jj_name(&folder, Naming::moved("work", false)), Err(Failure::MovedSince));
		assert_eq!(sandbox.jj_id(&folder, "work"), more);
		sandbox.jj_name(&folder, Naming::moved("work", true)).expect("moved");
		assert_eq!(sandbox.jj_id(&folder, "work"), aside);
		assert_eq!(sandbox.jj_name(&folder, Naming::moved("work", true)).expect("there"), "Nothing changed");
		assert_eq!(sandbox.jj_name(&folder, Naming::moved("gone", true)), Err(Failure::NameGone));
	}

	#[test]
	fn rename_test_bookmark_keeps_its_place_and_no_other_one_is_overwritten() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_jj_work();
		let work = sandbox.jj_id(&folder, "work");
		let rename = |from: &str, to: &str| {
			sandbox.jj_name(&folder, Naming::Rename { from: OsString::from(from), to: OsString::from(to) })
		};
		assert!(matches!(rename("work", "main"), Err(Failure::Refused(_))));
		assert_eq!(rename("work", "feature/#12").expect("renamed"), "Renamed bookmark work to feature/#12");
		assert_eq!(sandbox.jj_id(&folder, "bookmarks(exact:\"feature/#12\")"), work);
		assert!(matches!(rename("work", "other"), Err(Failure::Refused(_))));
	}

	#[test]
	fn delete_test_undo_keeps_what_the_remote_lost_through_a_fetch() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_jj_work();
		let work = sandbox.jj_id(&folder, "work");
		sandbox.jj(&folder, &["git", "push", "--bookmark=work"]);
		sandbox.jj(&folder, &["new", "main"]);
		let delete = |remotes: &[&str]| Naming::Delete {
			name: Named::bookmark("work"),
			remotes: remotes.iter().map(OsString::from).collect(),
		};
		// only here first, which leaves a row for it
		assert_eq!(sandbox.jj_name(&folder, delete(&[])).expect("deleted"), "Deleted bookmark work");
		assert_eq!(sandbox.jj_references(&folder).left(), [(String::from("bookmark work"), vec!["origin".into()])]);
		assert_eq!(sandbox.in_remote("names.git", "refs/heads/work"), work);
		sandbox.jj_apply(&folder, Action::Undo(sandbox.jj_step(&folder))).expect("undone");
		assert_eq!(sandbox.jj_references(&folder).left(), []);
		// then there as well
		let done = sandbox.jj_name(&folder, delete(&["origin"])).expect("deleted");
		assert_eq!(done, "Deleted bookmark work here and on its remote");
		assert_eq!(sandbox.in_remote("names.git", "refs/heads/work"), "");
		assert_eq!(sandbox.jj_references(&folder).left(), []);
		sandbox.jj_apply(&folder, Action::Undo(sandbox.jj_step(&folder))).expect("undone");
		sandbox.jj(&folder, &["git", "fetch"]);
		assert_eq!(sandbox.jj_id(&folder, "work"), work);
		sandbox.jj_name(&folder, Naming::pushed(Named::bookmark("work"), "origin", false)).expect("pushed");
		assert_eq!(sandbox.in_remote("names.git", "refs/heads/work"), work);
	}

	#[test]
	fn delete_test_remote_that_refuses_leaves_the_bookmark_here() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_jj_work();
		sandbox.jj(&folder, &["git", "push", "--bookmark=work"]);
		let work = sandbox.jj_id(&folder, "work");
		sandbox.git(&sandbox.root().join("names.git"), &["config", "receive.denyDeletes", "true"]);
		let delete = Naming::Delete { name: Named::bookmark("work"), remotes: vec!["origin".into()] };
		assert!(matches!(sandbox.jj_name(&folder, delete), Err(Failure::Refused(_))));
		assert_eq!(
			(sandbox.jj_id(&folder, "work"), sandbox.in_remote("names.git", "refs/heads/work")),
			(work.clone(), work)
		);
		assert_eq!(sandbox.jj_references(&folder).left(), []);
	}

	#[test]
	fn delete_test_edit_during_the_push_stays_and_a_second_remote_that_refuses_is_told_from_the_first() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_jj_work();
		let both = || vec![OsString::from("origin"), OsString::from("second")];
		let delete = || Naming::Delete { name: Named::bookmark("work"), remotes: both() };
		for remote in ["origin", "second"] {
			sandbox.jj_name(&folder, Naming::pushed(Named::bookmark("work"), remote, false)).expect("pushed");
		}
		// what an editor does while the first remote is asked
		let hook = sandbox.root().join("names.git/hooks/post-receive");
		fs::create_dir_all(hook.parent().expect("a folder")).expect("there");
		fs::write(&hook, format!("#!/bin/sh\necho typed > '{}'\n", folder.join("typed").display())).expect("written");
		Sandbox::make_executable(&hook);
		assert_eq!(sandbox.jj_name(&folder, delete()).expect("deleted"), Repository::SAVED_MEANWHILE);
		assert!(folder.join("typed").exists());
		sandbox.jj(&folder, &["bookmark", "create", "work", "--revision=@-"]);
		for remote in ["origin", "second"] {
			sandbox.jj_name(&folder, Naming::pushed(Named::bookmark("work"), remote, false)).expect("pushed");
		}
		sandbox.git(&sandbox.root().join("second.git"), &["config", "receive.denyDeletes", "true"]);
		let refused = sandbox.jj_name(&folder, delete());
		assert!(matches!(&refused, Err(Failure::DeletedInPart(on, _)) if *on == both()[..1]), "{refused:?}");
		assert_eq!(sandbox.in_remote("names.git", "refs/heads/work"), "");
	}

	#[test]
	fn delete_test_bookmark_that_only_a_remote_has_goes_there_and_leaves_none_here() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_jj_work();
		let delete = || Naming::Delete { name: Named::bookmark("theirs"), remotes: vec!["origin".into()] };
		assert!(!sandbox.in_remote("names.git", "refs/heads/theirs").is_empty());
		sandbox.jj_name(&folder, delete()).expect("deleted");
		assert_eq!(sandbox.in_remote("names.git", "refs/heads/theirs"), "");
		let references = sandbox.jj_references(&folder);
		assert!(!references.branches.iter().any(|bookmark| bookmark.name == "theirs"));
		assert!(!references.remote_branches.iter().any(|bookmark| bookmark.name == "origin/theirs"));
		assert_eq!(sandbox.jj_name(&folder, delete()), Err(Failure::NameGone));
		let nowhere = Naming::Delete { name: Named::tag("gone"), remotes: Vec::new() };
		assert_eq!(sandbox.jj_name(&folder, nowhere), Err(Failure::NameGone));
	}

	#[test]
	fn push_test_name_reaches_a_remote_that_never_had_it_and_its_deletion_does_too() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_jj_work();
		let work = sandbox.jj_id(&folder, "work");
		sandbox.jj(&folder, &["tag", "set", "v1", "--revision=work"]);
		for (name, full) in [(Named::bookmark("work"), "refs/heads/work"), (Named::tag("v1"), "refs/tags/v1")] {
			for (remote, folder_of) in [("origin", "names.git"), ("second", "second.git")] {
				sandbox.jj_name(&folder, Naming::pushed(name.clone(), remote, false)).expect("pushed");
				assert_eq!(sandbox.in_remote(folder_of, full), work, "{name} on {remote}");
			}
			// nothing was deleted here, so nothing goes there
			assert_eq!(sandbox.jj_name(&folder, Naming::pushed(name.clone(), "origin", true)), Err(Failure::MovedSince));
			sandbox.jj_name(&folder, Naming::Delete { name: name.clone(), remotes: Vec::new() }).expect("deleted");
			let on_both = vec![OsString::from("origin"), OsString::from("second")];
			assert_eq!(sandbox.jj_references(&folder).left(), [(name.to_string(), on_both)]);
			// and a push of it now would delete it there without a word
			assert_eq!(sandbox.jj_name(&folder, Naming::pushed(name.clone(), "origin", false)), Err(Failure::NameGone));
			sandbox.jj_name(&folder, Naming::pushed(name.clone(), "second", true)).expect("deleted there");
			assert_eq!(sandbox.in_remote("second.git", full), "");
			assert_eq!(sandbox.in_remote("names.git", full), work);
			sandbox.jj_name(&folder, Naming::pushed(name.clone(), "origin", true)).expect("deleted there");
			assert_eq!(sandbox.jj_references(&folder).left(), []);
		}
	}

	#[test]
	fn track_test_bookmark_goes_along_with_its_remote_until_it_is_untracked() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_jj_work();
		let track = |tracks| Naming::Track { name: "theirs".into(), remote: "origin".into(), tracks };
		let tracked = || {
			let references = sandbox.jj_references(&folder);
			let there = references.remote_branches.iter().find(|there| there.name == "origin/theirs").expect("there");
			(there.is_tracked, references.branches.iter().any(|bookmark| bookmark.name == "theirs"))
		};
		assert_eq!(tracked(), (false, false));
		assert_eq!(sandbox.jj_name(&folder, track(true)).expect("tracked"), "Tracked bookmark theirs on origin");
		assert_eq!(tracked(), (true, true));
		assert_eq!(sandbox.jj_name(&folder, track(true)).expect("tracked"), "Nothing changed");
		sandbox.jj_name(&folder, track(false)).expect("untracked");
		assert_eq!(tracked(), (false, true));
		let gone = Naming::Track { name: "gone".into(), remote: "origin".into(), tracks: true };
		assert_eq!(sandbox.jj_name(&folder, gone), Err(Failure::NameGone));
	}

	#[test]
	fn remote_test_is_added_edited_renamed_and_removed_without_a_step_back() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.jj_clone();
		let remotes = || {
			let remotes = smol::block_on(sandbox.open(&folder).remotes()).expect("remotes").into_iter();
			remotes.map(|remote| (remote.name, remote.fetch, remote.push)).collect::<Vec<_>>()
		};
		let origin = remotes();
		let add = || Remoting::Add { name: "fork".into(), address: "../names.git".into() };
		assert_eq!(sandbox.jj_remote(&folder, add()), Ok(Done::Quietly));
		assert!(matches!(sandbox.jj_remote(&folder, add()), Err(Failure::Refused(_))));
		assert_eq!(remotes().len(), 2);
		let rename = Remoting::Rename { from: "fork".into(), to: "upstream".into() };
		assert_eq!(sandbox.jj_remote(&folder, rename), Ok(Done::Quietly));
		assert_eq!(sandbox.jj_references(&folder).remotes, ["origin", "upstream"]);
		let edit = |fetch: Option<&str>, push: Option<&str>| {
			let [fetch, push] = [fetch, push].map(|address| address.map(OsString::from));
			sandbox.jj_remote(&folder, Remoting::Edit { name: "upstream".into(), fetch, push })
		};
		let before = remotes()[1].1.clone();
		assert_eq!(edit(None, Some("../push.git")), Ok(Done::Quietly));
		assert_eq!(remotes()[1].1, before);
		assert!(format!("{:?}", remotes()[1].2).contains("push.git"));
		assert_eq!(edit(Some("../fetch.git"), None), Ok(Done::Quietly));
		assert!(format!("{:?}", remotes()[1].1).contains("fetch.git"));
		// the mark that the list shows in the place of a secret never takes its place
		for (fetch, push) in [(Some("https://[removed]@host/a.git"), None), (None, Some("https://[removed]@host/a.git"))] {
			assert_eq!(edit(fetch, push), Err(Failure::MarkInAddress));
		}
		sandbox.jj(&folder, &["git", "remote", "add", "other", "../names.git"]);
		assert_eq!(sandbox.jj_remote(&folder, Remoting::Remove("other".into())), Ok(Done::Quietly));
		assert_eq!(remotes()[0], origin[0]);
		assert!(matches!(sandbox.jj_remote(&folder, Remoting::Remove("other".into())), Err(Failure::Refused(_))));
	}
}
