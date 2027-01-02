use {
	super::{Parts, Repository, Target},
	crate::{
		command::{Effect, Invocation},
		vcs::{Commit, Details, Done, Failure, FileDiff, Take},
	},
	std::{ffi::OsStr, fs::File, sync::Arc},
};

/// a change as it was on screen when something was chosen for it
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Seen {
	pub target: Target,
	/// the version that was read then
	pub commit: String,
}

/// a change that is about to become another one, with what there is to say about it before
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rewriting {
	pub change: Details,
	/// what it does to each file, where some of that can be picked
	pub files: Vec<FileDiff>,
	/// the changes below and on top of it that it can go into, the newest first, and none where it is split
	pub others: Vec<Commit>,
	/// the one of them that was asked for, or else its only parent, and nothing where it can't go there
	pub into: Option<Details>,
	/// how many changes stay, and are put on top of the result
	pub on_top: usize,
}

impl Seen {
	/// nothing for a commit of git
	pub fn of(details: &Details) -> Option<Self> {
		let change = &details.revision.as_ref()?.change;
		Some(Self { target: change.target(&details.hash), commit: details.hash.clone() })
	}
}

impl Repository {
	pub async fn squashing(&self, change: &Target, into: Option<&Target>) -> Result<Rewriting, Failure> {
		let change = self.details_of(change).await?;
		let files = self.changes_of(OsStr::new(&change.hash), &[]).await?;
		let here = format!("commit_id({})", change.hash);
		let others = format!("(::{here} | {here}::) & mutable() ~ {here}");
		let others = self.changes(&others, Self::LISTED).await?;
		let into = match (into, &change.parents[..]) {
			(Some(into), _) => self.changes(&into.revset(), 1).await?.pop().map(|into| into.hash),
			(None, [parent]) => Some(parent.hash.clone()),
			_ => None,
		};
		let into = match into.filter(|into| others.iter().any(|other| other.hash == *into)) {
			Some(into) => Some(self.details(OsStr::new(&into)).await?),
			None => None,
		};
		let on_top = match &into {
			Some(Details { hash, .. }) => {
				let on_top = format!("(commit_id({hash}):: | {here}::) ~ commit_id({hash}) ~ {here}");
				self.changes(&on_top, Self::LISTED).await?.len()
			}
			None => 0,
		};
		Ok(Rewriting { change, files, others, into, on_top })
	}

	pub async fn splitting(&self, change: &Target) -> Result<Rewriting, Failure> {
		let change = self.details_of(change).await?;
		let files = self.changes_of(OsStr::new(&change.hash), &[]).await?;
		let on_top = self.changes(&format!("commit_id({0}):: ~ commit_id({0})", change.hash), Self::LISTED).await?.len();
		Ok(Rewriting { change, files, others: Vec::new(), into: None, on_top })
	}

	/// everything about the one version that a target stands for now
	pub async fn details_of(&self, target: &Target) -> Result<Details, Failure> {
		let change = self.changes(&target.revset(), 1).await?.pop().ok_or(Failure::RewrittenSince)?;
		self.details(OsStr::new(&change.hash)).await
	}

	/// puts one change into another one, or some parts of it, and that one gets the description
	pub(super) async fn squash(
		&self,
		from: &Seen,
		into: &Seen,
		parts: Option<&Parts>,
		message: String,
		alone: &Arc<File>,
	) -> Result<Done, Failure> {
		self.check_that_it_is_as_seen(from).await?;
		self.check_that_it_is_as_seen(into).await?;
		let squash = Invocation::jj(Effect::Writes, self.folder(), &["squash"])
			.option("--from", Self::as_seen(&from.commit))
			.option("--into", Self::as_seen(&into.commit))
			.option("--message", message);
		let Some(parts) = parts else {
			let before = self.latest_operation().await?;
			self.run_as_seen(squash, &[&from.commit, &into.commit], alone).await?;
			return self.made_since(&before, String::new()).await;
		};
		let (squash, prepared) = self.only(squash, &from.commit, parts, Take::Picked).await?;
		// what is in between or comes from another parent has a say in what the files become
		let others = format!("parents(commit_id({})) ~ commit_id({})", from.commit, into.commit);
		let is_right_below = self.is_nowhere(others).await?;
		self
			.run_on_parts(squash, prepared, &[&from.commit, &into.commit], is_right_below.then_some(&into.target), alone)
			.await
	}

	/// refuses a change that isn't what somebody looked at anymore
	/// what they picked and wrote was for that version, also where only an edit of a file came after it
	pub(super) async fn check_that_it_is_as_seen(&self, seen: &Seen) -> Result<(), Failure> {
		self.check_that_it_is_one(&seen.target).await?;
		match self.ask_about(&seen.target, "commit_id").await? == seen.commit.as_bytes() {
			true => Ok(()),
			false => Err(Failure::RewrittenSince),
		}
	}
}

#[cfg(test)]
mod tests {
	use {
		super::Seen,
		crate::{
			jj::{Action, Target},
			sandbox::Sandbox,
			vcs::{Done, Failure},
		},
		std::{fs, path::Path},
	};

	impl Sandbox {
		pub(in crate::jj) fn jj_seen(&self, folder: &Path, revset: &str) -> Seen {
			Seen { target: Target::Change(self.jj_change(folder, revset)), commit: self.jj_id(folder, revset) }
		}

		/// a repository with the changes one, two and three in a line, where i am on an empty one on top
		fn jj_three(&self, name: &str) -> std::path::PathBuf {
			let folder = self.jj_repository(name);
			for subject in ["one", "two", "three"] {
				self.jj_commit(&folder, subject);
			}
			folder
		}
	}

	#[test]
	fn squash_test_joins_two_changes_under_the_words_that_were_written_and_one_step_takes_it_back() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_three("joined");
		sandbox.jj(&folder, &["bookmark", "create", "mark", "--revision", "subject(two)"]);
		let repository = sandbox.open_jj(&folder);
		let two = Target::Change(sandbox.jj_change(&folder, "subject(two)"));
		let known = smol::block_on(repository.squashing(&two, None)).expect("known");
		let into = known.into.as_ref().expect("the parent");
		assert_eq!((&known.change.message[..], &into.message[..], known.on_top), (&b"two\n"[..], &b"one\n"[..], 2));
		let others = known.others.iter().map(|other| other.subject.to_string_lossy()).collect::<Vec<_>>();
		assert_eq!(others, ["", "three", "one"]);
		let [from, into] = [&known.change, into].map(|details| Seen::of(details).expect("of jj"));
		let before = sandbox.jj_id(&folder, "@");
		let message = String::from("-both\n\n  \"of\" them\n");
		let squash = Action::Squash { from: from.clone(), into: into.clone(), parts: None, message: message.clone() };
		let done = sandbox.jj_apply(&folder, squash.clone()).expect("squashed");
		let Done::Made { back, .. } = done else { panic!("{done:?}") };
		let joined = sandbox.jj_id(&folder, "mark");
		assert_eq!(sandbox.jj_change(&folder, "mark"), sandbox.jj_change(&folder, "@--"));
		let details = smol::block_on(repository.details(joined.as_ref())).expect("details");
		assert_eq!(String::from_utf8_lossy(&details.message), message);
		assert!(folder.join("two.txt").exists());
		// the versions that were seen are gone
		assert_eq!(sandbox.jj_apply(&folder, squash), Err(Failure::RewrittenSince));
		sandbox.jj_apply(&folder, Action::Undo(back)).expect("undone");
		assert_eq!(sandbox.jj_id(&folder, "@"), before);
	}

	#[test]
	fn squash_test_edit_since_the_look_keeps_everything_as_it_is() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_three("edited");
		let (from, into) = (sandbox.jj_seen(&folder, "@"), sandbox.jj_seen(&folder, "@-"));
		fs::write(folder.join("edit"), "1").expect("written");
		let squash = |from, into| Action::Squash { from, into, parts: None, message: String::from("words") };
		assert_eq!(sandbox.jj_apply(&folder, squash(from, into.clone())), Err(Failure::RewrittenSince));
		let id = sandbox.jj_id(&folder, "@-");
		assert_eq!(id, into.commit);
		// the current change goes as well, and leaves an empty one in its place
		let from = sandbox.jj_seen(&folder, "@");
		sandbox.jj_apply(&folder, squash(from.clone(), into)).expect("squashed");
		assert!(folder.join("edit").exists());
		assert_ne!(sandbox.jj_change(&folder, "@"), sandbox.jj_change(&folder, "@-"));
		assert_eq!(sandbox.jj_id(&folder, "@- & description(exact:\"words\\n\")").len(), 40);
		assert_ne!(Target::Change(sandbox.jj_change(&folder, "@")), from.target);
	}

	#[test]
	fn squashing_test_immutable_parent_and_two_parents_leave_the_choice_to_me() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.jj_clone();
		let known = |target| smol::block_on(sandbox.open_jj(&folder).squashing(&target, None)).expect("known");
		let trunk = known(Target::Change(sandbox.jj_change(&folder, "@")));
		assert_eq!((trunk.into, trunk.others.len()), (None, 0));
		for subject in ["one", "two"] {
			sandbox.jj(&folder, &["new", "main@origin"]);
			sandbox.jj_commit(&folder, subject);
		}
		sandbox.jj(&folder, &["new", "subject(one)", "subject(two)"]);
		let merge = known(Target::Current);
		assert_eq!((merge.into, merge.others.len(), merge.change.parents.len()), (None, 2, 2));
	}
}
