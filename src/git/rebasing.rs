use {
	super::{
		Done, Field, GitError, InProgress, Repository, StagedPath, Status, Stopped, Warnings, branches::Listed,
		picking::Replay,
	},
	crate::{
		command::{Effect, Invocation},
		undo::{Journal, JournalError, Kind, State},
	},
	std::{
		collections::BTreeSet,
		ffi::{OsStr, OsString},
		os::unix::ffi::OsStrExt,
		time::SystemTime,
	},
};

/// what a rebase or a reset means for others, by the rows of the table of risks, the lowest first
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Risk {
	/// no remote branch holds a commit that leaves the branch, so nobody else can have one
	NeverPushed,
	/// a remote branch holds some of them, or did as far as anybody can tell
	Pushed,
	/// the branch is main or the branch that a remote names as its default, or one that a remote has while nothing
	/// here says which branch is its default
	Main,
}

/// what becomes of the merges among the commits that a rebase makes anew
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Merges {
	LeftOut,
	MadeAnew,
}

impl Merges {
	fn option(self) -> &'static str {
		match self {
			Self::LeftOut => "--no-rebase-merges",
			Self::MadeAnew => "--rebase-merges",
		}
	}
}

impl Repository {
	/// a rebase, whatever my own settings say: about stashing on the way, which puts changes back without what
	/// was staged, about other branches to move along, which no undo entry would know, and about the way to merge,
	/// which the look ahead for what is written over could not follow
	/// what they say about cleaning up messages is overruled where the command is made
	const REBASE: [&'static str; 5] = ["rebase", "--quiet", "--strategy=ort", "--no-autostash", "--no-update-refs"];

	/// what stands in front of the name in the title of a rebase
	const ONTO: &'static str = "Rebase onto ";

	/// the steps in git's list for a rebase whose words can look like a commit and never are one that git makes
	/// anew, each also as the one letter that git takes for it, and the sign for a comment, which git takes out of
	/// its own list and reads over in one that somebody wrote
	const NAME_NO_COMMIT: [&'static [u8]; 9] = [b"exec", b"x", b"label", b"l", b"reset", b"t", b"drop", b"d", b"#"];

	/// makes the commits of what is checked out anew on top of a branch, a tag or a commit, where a branch is named
	/// in full as in `refs/heads/main`
	/// the commits that it replaces are kept for as long as the undo entry lives
	pub(super) async fn rebase(&self, revision: &OsStr, asked: Risk) -> Result<Done, GitError> {
		// what waits for its end is said first, because there is nothing to ask about a rebase that can't begin
		if self.concludes_something().await? {
			return Err(GitError::OperationInProgress);
		}
		// a rebase waits for its turn behind a switch or a push, so by now it can reach what others have, where it
		// did not when i was asked about it
		if self.rebase_risk(revision).await? > asked {
			return Err(GitError::RebasesAnother);
		}
		let onto = OsStr::from_bytes(Self::short_with_remote(revision.as_bytes()));
		let title = format!("{}{}", Self::ONTO, onto.display());
		let rebased = self.rebase_onto(revision, None, Merges::LeftOut, title).await?;
		Ok(rebased.map_or(Done::Quietly, Done::Rebased))
	}

	/// the rebase itself, under the title that its undo entry gets, of which it gives back the number, and none
	/// where nothing moved
	/// it makes the commits after the fork point anew, or without one every commit that the other side lacks
	pub(super) async fn rebase_onto(
		&self,
		revision: &OsStr,
		fork_point: Option<&str>,
		merges: Merges,
		title: String,
	) -> Result<Option<u64>, GitError> {
		// a merge, a pick or a rebase that waits for its end would lose its place
		if self.concludes_something().await? {
			return Err(GitError::OperationInProgress);
		}
		// git gets the other side by its hash, so that no word of mine is read as something else than a commit
		let onto = self.resolved(revision).await?;
		let mine = self.commit_id().await?.ok_or(GitError::NoSuchCommit)?;
		// a fork point that the other side still holds says no more than the other side itself
		let fork_point = match fork_point {
			Some(fork_point) if !self.is_built_on(&onto, fork_point).await? => Some(fork_point),
			_ => None,
		};
		let Some(replayed) = self.replayed(&mine, &onto, fork_point, merges).await? else {
			return Ok(None);
		};
		// where a commit on the way writes a file that git was told not to look at, git stops there, and its way
		// back puts every file back as the branch had it, so what such a file holds would be in the way for good
		if !replayed.is_empty() {
			self.looks_at_everything().await?;
		}
		// git writes files where it checks out the other side, and where a commit on the way brings a file, also one
		// that a later commit takes away again, and whether the rebase stops on that way is left to it
		let (trees, _) = self.trial_replay(Replay::Pick, &replayed, &onto).await?;
		let written = trees.iter().chain([&onto]).map(String::as_str);
		let before = self.leaving_for(&mine, &written.collect::<Vec<_>>()).await?;
		// a commit that is made anew keeps its message byte for byte, where a setting of mine for cleaning up the
		// messages that i write would take every line out of it that starts with the sign for a comment
		let options = [&Self::REBASE[..], &[merges.option()]].concat();
		let rebase = Invocation::git(Effect::Writes, &self.folder, &options)
			.setting("commit.cleanup", "verbatim")
			// git writes the list of its steps with this, so a repository could add steps and programs of its own
			.setting("rebase.instructionFormat", "%s")
			// and it writes the subjects in this encoding, in some of which a letter becomes a new line
			.setting("i18n.logOutputEncoding", "UTF-8");
		let rebase = match fork_point {
			Some(fork_point) => rebase.option("--onto", onto).operand(fork_point)?,
			None => rebase.operand(onto)?,
		};
		self.run_rebase(title, before, rebase).await
	}

	/// goes on with a rebase that waits, whoever started it, if everything about it is still as it was shown
	/// once it is through, its undo goes back to before the rebase, and where it stops again there is the abort
	pub(super) async fn continue_rebase(&self, shown: &InProgress) -> Result<Done, GitError> {
		let now = self.in_progress(&self.status().await?).await?;
		if now.as_ref() != Some(shown) {
			return Err(GitError::NoLongerInProgress);
		}
		let go_on = match shown.stopped {
			Stopped::Empty => "--skip",
			_ => "--continue",
		};
		let rebase = Invocation::git(Effect::Writes, &self.folder, &["rebase", go_on]);
		let Some(state) = self.waiting_rebase()? else {
			// a git that was killed can leave a folder behind that lacks the start of the rebase, and only git can say more
			return self.succeed(rebase).await.map(|_| Done::Quietly);
		};
		let branch = self.kept(&format!("{state}/head-name")).await?;
		let branch = branch.unwrap_or_default();
		let branch = branch.trim_ascii_end();
		let commit = self.commit_in(state).await?;
		// the commits that are still to come write their files on top of what is staged now
		let here = self.index_tree().await?.ok_or(GitError::InConflict)?;
		let to_come = self.still_to_come().await?;
		let (trees, _) = self.trial_replay(Replay::Pick, &to_come, &here).await?;
		let trees = trees.iter().map(String::as_str).collect::<Vec<_>>();
		let State::Head { branch: checked_out, copies, .. } = self.leaving_for(&here, &trees).await? else {
			return Err(GitError::Journal(JournalError::Damaged));
		};
		// my own settings can have a rebase from a terminal move other branches along, which git lists here, and a
		// branch that was checked out since gets every commit until the end
		let moved = self.kept("rebase-merge/update-refs").await?;
		let moved = moved.unwrap_or_default();
		let along = Self::lines(&moved)
			.filter(|line| line.starts_with(b"refs/heads/") && !line.contains(&0))
			.chain(checked_out.as_deref())
			.filter(|name| *name != branch);
		let before = State::Head {
			// without a branch git writes words there
			branch: branch.starts_with(b"refs/heads/").then(|| branch.to_vec()),
			index: Some(self.tree_of(&commit).await?),
			commit: Some(commit),
			copies,
			along: self.along(along.collect()).await?,
		};
		let title = String::from("Rebase");
		let began = self.rebase_began()?;
		let left = self.commit_id().await?;
		let step = self.marked_operation(None).await?;
		let rebased = self.run_rebase(title, before, rebase).await;
		// it can stop again at the very same commit, where the undo of a solution would bring back a conflict of the
		// step before, while a hook that refuses the commit leaves it at the step that was solved
		if rebased.is_err()
			&& let Ok(now) = self.marked_operation(None).await
			&& now != step
		{
			self.retire_solutions(left).await.ok();
		}
		let rebased = rebased?;
		// the rebase is through, whatever becomes of its undo information
		self.retire_on_the_way(began).ok();
		Ok(rebased.map_or(Done::Quietly, Done::Rebased))
	}

	/// the commits that a rebase which waits has still to make anew, by either of git's two ways to rebase
	async fn still_to_come(&self) -> Result<Vec<String>, GitError> {
		let todo = self.kept("rebase-merge/git-rebase-todo").await?;
		let mut steps = todo.unwrap_or_default();
		let next = self.kept("rebase-apply/next").await?.unwrap_or_default();
		if let Some(next) = Field::number(next.trim_ascii_end()) {
			// the first line of each patch names its commit, and the numbers have no gap
			for number in (next..=usize::MAX).skip(1) {
				let patch = self.kept(&format!("rebase-apply/{number:04}")).await?;
				let Some(patch) = patch else {
					break;
				};
				let first = patch.split_inclusive(|byte| *byte == b'\n').next();
				steps.extend(first.into_iter().flatten());
			}
		}
		// the word for the step is never the commit, also where it is one letter that could be a hash, and the
		// commit comes right after it, or after an option of a fixup or a merge
		// a step that is not known here is read like one that names a commit, so that the look ahead misses none
		let commits = Self::steps(&steps).filter_map(|mut words| {
			if Self::NAME_NO_COMMIT.contains(&words.next()?) {
				return None;
			}
			words.take(2).find_map(Field::hash)
		});
		Ok(commits.collect())
	}

	/// runs a command that starts a rebase or goes on with one, which can stop on its way
	async fn run_rebase(&self, title: String, before: State, rebase: Invocation) -> Result<Option<u64>, GitError> {
		let mut refusal = None;
		let rebase = async {
			match self.succeed(rebase).await {
				// git stopped on the way and waits there, which is what the action left and no failure to start
				Err(stopped) if self.waiting_rebase()?.is_some() => {
					refusal = Some(stopped);
					Ok(())
				}
				moved => moved.map(drop),
			}
		};
		let keeps_copies = !before.copies().is_empty();
		let entry = self.change(Kind::Moved, title, before, rebase).await?;
		let Some(refusal) = refusal else {
			return Ok(entry);
		};
		// a rebase that stopped is continued or taken back in git's own ways and is nothing to undo, while the
		// entry goes on keeping the commits that the branch had
		// where it keeps copies of files, the entry is what brings those back once the rebase is taken back
		if let Some(id) = entry
			&& !keeps_copies
		{
			self.journal().retire(id)?;
		}
		let conflicts = self.index_paths(&StagedPath::CONFLICTS).await?;
		Err(if conflicts.is_empty() { GitError::RebaseStopped(Box::new(refusal)) } else { GitError::InConflict })
	}

	/// takes back a rebase that stopped on its way, whoever started it
	/// git puts the branch and every file back, so what i was shown to be lost goes with it, in conflict or not, and
	/// this can't be taken back
	/// a commit that was made since the rebase stopped, by me or by a step that went on, leaves the branch too,
	/// and is kept for as long as an undo entry lives
	pub(super) async fn abort_rebase(&self, shown: &InProgress, status: &Status) -> Result<Done, GitError> {
		let abort = Invocation::git(Effect::Writes, &self.folder, &["rebase", "--abort"]);
		let Some(state) = self.waiting_rebase()? else {
			// a git that was killed can leave a folder behind that lacks the start of the rebase, and only git can say more
			return self.succeed(abort).await.map(|_| Done::Quietly);
		};
		// git checks out no branch while a rebase waits, so a branch that is checked out now was checked out since,
		// and git's way back would move a branch back over the commits that it got since
		let before = self.checked_out().await?;
		if matches!(&before, State::Head { branch: Some(_), .. }) {
			return Err(GitError::LeftWhileStopped);
		}
		// i was asked about these by their names, and git puts them back as the branch had them
		// a repository of its own goes with every commit in it, which its name alone doesn't say
		let named = shown.files.iter().map(|(path, _)| path).chain(&shown.lost);
		let named = named.filter(|path| !Self::is_git_directory(path));
		// by the names that the branch has for them, which this disk can have in other letters
		// behind a link in the place of a folder stands another file, which nobody was asked about
		let named = named.flat_map(|path| {
			let mut above = path.ancestors().skip(1);
			let is_elsewhere = above.any(|above| self.folder.join(above).is_symlink());
			let spelled = self.spelled_on_disk(path).filter(|_| !is_elsewhere);
			[Some(path.clone()), spelled]
		});
		let named = named.flatten().collect::<BTreeSet<_>>();
		let mut hidden = self.hidden().await?.into_iter().map(|name| Self::path(&name));
		if let Some(path) = hidden.find(|path| !named.contains(path)) {
			return Err(GitError::CanNotBeSaved(path));
		}
		// git goes by the times of the files on the way back, and would write one anew that it sees no change in, with
		// what a filter or the rules for line ends hide from it
		self.refresh_index().await?;
		let started = self.commit_in(state).await?;
		let State::Head { commit: Some(here), .. } = &before else {
			return Err(GitError::NoSuchCommit);
		};
		// what git would write over without a word and nobody was asked about stays
		let is_named = |refusal: &GitError| {
			matches!(
				refusal,
				GitError::HiddenInTheWay(path)
					| GitError::IgnoredInTheWay(path)
					| GitError::UntrackedInTheWay(path) if named.contains(path)
			)
		};
		let overlooked = self.overlooked(here, &[&started]).await?;
		if let Some(refusal) = overlooked.into_values().find(|refusal| !is_named(refusal)) {
			return Err(refusal);
		}
		if let Some(path) = shown.lost.iter().find(|path| Self::is_git_directory(path)) {
			return Err(GitError::UntrackedInTheWay(path.clone()));
		}
		// what git wrote over since the rebase began comes back from the entry of the rebase, which is not the newest
		// one where something was staged since
		let of_the_rebase = self.last_of_the_rebase()?;
		let began = self.rebase_began()?;
		// git leaves behind the commit that is checked out, and with it every commit that was made since the rebase
		// stopped, which nothing but the entry holds from then on
		let title = String::from("Abort rebase");
		let entry = self.change(Kind::Moved, title, before, async {
			// git writes over every file that it tracks, so one that was saved since is looked for right before
			if self.status().await?.files != status.files {
				return Err(GitError::ChangedSince);
			}
			self.succeed(abort).await
		});
		// the way back itself is nothing to undo, because nothing could make the rebase wait again
		if let Some(id) = entry.await? {
			self.journal().retire(id)?;
		}
		self.retire_on_the_way(began).ok();
		let given_back = self.give_back_from(of_the_rebase).await;
		// by then the rebase is aborted, which the refusal alone would not say
		given_back.map_err(|refusal| GitError::AbortedInPart(Box::new(refusal)))?;
		Ok(Done::Quietly)
	}

	/// the entry of the last step of the rebase that waits, and none where the app had no part in it so far
	/// an older entry can be about the same branch, and was written before git made its folder for this rebase
	pub(super) fn last_of_the_rebase(&self) -> Result<Option<u64>, GitError> {
		Ok(match self.rebase_began()? {
			Some(began) => self.journal().last_since(Kind::Moved, began)?,
			None => None,
		})
	}

	/// the name of what the rebase that waits is onto, where it was picked in the app
	pub(super) fn picked_onto(&self) -> Result<Option<OsString>, GitError> {
		let start = self.last_of_the_rebase()?;
		let start = self.journal().start_of_the_rebase(start);
		let onto = start.as_ref();
		let onto = onto.and_then(|start| start.title.strip_prefix(Self::ONTO));
		Ok(onto.map(OsString::from))
	}

	/// when git began the rebase that waits
	fn rebase_began(&self) -> Result<Option<SystemTime>, GitError> {
		let Some(state) = self.waiting_rebase()? else {
			return Ok(None);
		};
		let folder = self.git_directory.join(state).metadata();
		let began = folder.and_then(|folder| folder.created());
		began.map(Some).map_err(GitError::unreadable)
	}

	/// takes out of what can be undone what was staged and committed while a rebase waited that is over by now
	/// the rebase took all of it along, so an undo of it could only be refused, in the way of everything before it
	fn retire_on_the_way(&self, began: Option<SystemTime>) -> Result<(), GitError> {
		let journal = self.journal();
		let ids = journal.ids()?.into_iter();
		for id in ids.take_while(|id| began.is_some_and(|began| Journal::moment(*id) >= began)) {
			let on_the_way =
				journal.read(id).is_ok_and(|entry| matches!(entry.kind, Kind::Staged | Kind::Committed | Kind::Amended));
			if on_the_way {
				journal.retire(id)?;
			}
		}
		Ok(())
	}

	/// gives back the files that a rebase wrote over, by the entry of its last step, once everything else is as it
	/// was before the rebase
	pub(super) async fn give_back_from(&self, last: Option<u64>) -> Result<(), GitError> {
		for entry in &self.journal().of_the_rebase(last) {
			let now = self.current(&entry.before).await?;
			if now != entry.before && now.has_the_index_of(&entry.before) {
				self.undo_entry(entry, &now).await?;
			}
		}
		Ok(())
	}

	/// the commit that git noted down as the start of a rebase, in the folder that it keeps for one
	async fn commit_in(&self, state: &str) -> Result<String, GitError> {
		let note = self.kept(&format!("{state}/orig-head")).await?;
		let note = note.unwrap_or_default();
		Field::hash(note.trim_ascii_end()).ok_or(GitError::NoSuchCommit)
	}

	/// what a rebase of what is checked out onto a branch, a tag or a commit means for others, where a branch is
	/// named in full
	/// only what the remote branches of this repository show can be told, and where that is not enough, the
	/// higher risk is the answer
	pub async fn rebase_risk(&self, revision: &OsStr) -> Result<Risk, GitError> {
		let onto = self.resolved(revision).await?;
		let State::Head { branch, commit: Some(mine), .. } = self.head().await? else {
			return Err(GitError::NoSuchCommit);
		};
		// where git leaves every commit as it is, nobody sees a thing
		let replayed = self.replayed(&mine, &onto, None, Merges::LeftOut);
		if replayed.await?.is_none() {
			return Ok(Risk::NeverPushed);
		}
		self.risk_of_leaving(branch.as_deref(), &mine, &onto).await
	}

	/// what a reset of what is checked out to a commit means for others, by the same rules
	pub async fn reset_risk(&self, revision: &OsStr) -> Result<Risk, GitError> {
		let to = self.resolved(revision).await?;
		match self.head().await? {
			State::Head { branch, commit: Some(mine), .. } => self.risk_of_leaving(branch.as_deref(), &mine, &to).await,
			// before the first commit there is none that could leave
			_ => Ok(Risk::NeverPushed),
		}
	}

	/// what it means for others that a branch, or a checkout without one, goes from one commit to another one
	async fn risk_of_leaving(&self, branch: Option<&[u8]>, mine: &str, to: &str) -> Result<Risk, GitError> {
		// every commit between the two leaves the branch
		let between = format!("{to}..{mine}");
		let leaving = self.commits_in(&["rev-list"], between.clone()).await?;
		// where the branch only moves forward, nobody sees a thing
		if leaving.is_empty() {
			return Ok(Risk::NeverPushed);
		}
		let mut lost_its_remote_branch = false;
		if let Some(branch) = branch {
			if self.has_a_main_branch(&[Self::short(branch)]).await? {
				return Ok(Risk::Main);
			}
			// a branch that follows a remote branch which is gone was pushed once, and nothing here says who
			// has its commits
			// nor does anything where git keeps no copy of the remote branch at all, as in a clone of a single
			// branch, and then only the settings of the branch say that it follows one
			let remote = [b"branch.", Self::short(branch), b".remote"].concat();
			// the name goes in as the value of the option, and starts with a word that is no option
			let remote =
				Invocation::git(Effect::Reads, &self.folder, &["config"]).option("--get", OsStr::from_bytes(&remote));
			let remote = self.optional(remote).await?;
			let format = "--format=%(upstream)%00%(upstream:track)";
			let followed = Invocation::git(Effect::Reads, &self.folder, &["for-each-ref", format]);
			let followed = followed.operand(OsStr::from_bytes(branch))?;
			let followed = Self::read(&self.runner, followed, Warnings::SpoilTheAnswer).await?;
			lost_its_remote_branch = remote.is_some_and(|remote| remote != b".")
				&& Field::split_once(followed.trim_ascii_end(), b"\0")
					.is_none_or(|(copy, track)| copy.is_empty() || track == b"[gone]");
		}
		// each commit that leaves and that a remote branch holds is one that others can have
		let on_no_remote = ["rev-list", "--not", "--remotes", "--not"];
		let only_here = self.commits_in(&on_no_remote, between).await?;
		Ok(if lost_its_remote_branch || only_here.len() < leaving.len() { Risk::Pushed } else { Risk::NeverPushed })
	}

	/// whether one of these is the name of a branch that the table of risks sets apart: main, or the branch that a
	/// remote names as its default
	pub(super) async fn has_a_main_branch(&self, names: &[&[u8]]) -> Result<bool, GitError> {
		// this disk keeps a branch under the same name in upper and in lower case
		if names.iter().any(|name| name.eq_ignore_ascii_case(b"main")) {
			return Ok(true);
		}
		let listed = self.listed_under("refs/remotes").await?;
		// the names of the remotes say where the name of a remote ends, which can hold a slash as that of a
		// branch can, and the settings of one can keep its branches here under another name than its own
		let (remotes, mappings) = (self.remote_names().await?, self.mappings().await?);
		Ok(listed.iter().any(|branch| {
			let here = &branch.name[..];
			let below = here.strip_prefix(b"refs/remotes/").unwrap_or(here);
			let of_a_remote = remotes.iter().filter_map(|remote| {
				let (name, there) = below.split_at_checked(remote.len())?;
				let there = there.strip_prefix(b"/")?;
				name.eq_ignore_ascii_case(remote.as_bytes()).then(|| (remote.clone(), there.to_vec()))
			});
			let places = mappings.iter().filter_map(|known| known.place(here));
			let placed = places.map(|place| {
				let there = Self::short(place.branch.as_bytes()).to_vec();
				(place.remote, there)
			});
			// in whatever letters, as the name of the remote, because this disk has one place for a name in upper and
			// in lower case
			let mut named =
				of_a_remote.chain(placed).filter(|(_, there)| names.iter().any(|name| there.eq_ignore_ascii_case(name)));
			named.any(|(remote, there)| Self::can_be_default(&listed, here, &remote, &there))
		}))
	}

	/// whether a remote has this branch as its default, or names none here, and then it can be this very branch
	fn can_be_default(listed: &[Listed], here: &[u8], remote: &OsStr, there: &[u8]) -> bool {
		// a remote says which branch is its default with a pointer named head beside its branches, and a setting can
		// keep one of them away from the others
		let beside = here.strip_suffix(there).map(<[u8]>::to_vec);
		let own = [b"refs/remotes/", remote.as_bytes(), b"/"].concat();
		let default = beside.into_iter().chain([own]).find_map(|folder| {
			let pointer = [&folder[..], b"HEAD"].concat();
			let mut pointers = listed.iter().filter(|listed| !listed.points_at.is_empty());
			pointers.find(|listed| listed.name == pointer)
		});
		default.is_none_or(|default| default.points_at.eq_ignore_ascii_case(here))
	}

	/// the commits that a rebase of a commit onto another one makes anew, the oldest first, and no list at all
	/// where git leaves everything as it is, because the commit is built on the other one in one line, or with
	/// merges that stay
	async fn replayed(
		&self,
		mine: &str,
		onto: &str,
		fork_point: Option<&str>,
		merges: Merges,
	) -> Result<Option<Vec<String>>, GitError> {
		let any_merge = ["rev-list", "--max-count=1", "--merges"];
		if fork_point.is_none()
			&& self.is_built_on(mine, onto).await?
			&& (merges == Merges::MadeAnew || self.commits_in(&any_merge, format!("{onto}..{mine}")).await?.is_empty())
		{
			return Ok(None);
		}
		// the list that git's own rebase makes: no merges, and no commit whose change the other side has already
		let options = ["rev-list", "--reverse", "--topo-order", "--no-merges", "--right-only", "--cherry-pick"];
		let since = fork_point.unwrap_or(onto);
		self.commits_in(&options, format!("{since}...{mine}")).await.map(Some)
	}

	/// whether a commit has another one among the commits before it, or is that very one
	async fn is_built_on(&self, commit: &str, other: &str) -> Result<bool, GitError> {
		let options = ["merge-base", "--is-ancestor"];
		let asked = Invocation::git(Effect::Reads, &self.folder, &options);
		let answer = self.optional(asked.operand(other)?.operand(commit)?).await?;
		Ok(answer.is_some())
	}

	/// the commits that git lists for a range between two hashes
	async fn commits_in(&self, options: &[&'static str], range: String) -> Result<Vec<String>, GitError> {
		let list = Invocation::git(Effect::Reads, &self.folder, options).operand(range)?;
		let listed = Self::read(&self.runner, list, Warnings::SpoilTheAnswer).await?;
		let commits = listed.split(|byte| *byte == b'\n').filter_map(Field::hash);
		Ok(commits.collect())
	}

	/// the folder in which git keeps a rebase that has not ended, by either of its two ways to rebase
	/// only a rebase has the note of where it started in there, while the folder is also where git keeps patches
	/// that it is applying
	pub(super) fn waiting_rebase(&self) -> Result<Option<&'static str>, GitError> {
		for state in ["rebase-merge", "rebase-apply"] {
			if self.has(&format!("{state}/orig-head"))? {
				return Ok(Some(state));
			}
		}
		Ok(None)
	}
}

#[cfg(test)]
mod tests {
	use {
		super::Risk,
		crate::{
			command::{Effect, Invocation, InvocationError},
			git::{
				Action, Back, Done, FileState, GitError, Hooks, NewBranch, NewTag, Operation, PullFrom, Repository, SignOff,
				Stopped, Unreadable,
			},
			sandbox::{Sandbox, Snapshot},
			undo::{Journal, Kind, State},
		},
		std::{
			ffi::{OsStr, OsString},
			fs::{self, File},
			os::unix::fs::symlink,
			path::{Path, PathBuf},
			process::Command,
			sync::Arc,
			time::{Duration, SystemTime},
		},
	};

	impl Sandbox {
		/// a commit that adds a file and has the name of the file as its message
		fn adds(&self, folder: &Path, file: &str) {
			fs::write(folder.join(file), format!("{file}\n")).expect("the file is written");
			self.git(folder, &["add", "--all"]);
			let commit = Invocation::git(Effect::Writes, folder, &["commit", "--quiet"]);
			assert!(self.run(commit.option("--message", file)).succeeded());
		}

		/// in a repository with one commit: a branch topic with the commits t1 and t2, which is checked out, and
		/// a commit m that main got since
		fn grows_a_topic(&self, folder: &Path) {
			self.git(folder, &["checkout", "--quiet", "-b", "topic"]);
			self.adds(folder, "t1");
			self.adds(folder, "t2");
			self.git(folder, &["checkout", "--quiet", "main"]);
			self.adds(folder, "m");
			self.git(folder, &["checkout", "--quiet", "topic"]);
		}

		fn with_a_topic(&self, name: &str) -> PathBuf {
			let folder = self.committed(name, &[("file", b"1\n")]);
			self.grows_a_topic(&folder);
			folder
		}

		/// in a repository with a commit: a branch topic, which is checked out, whose first commit changes the line
		/// of the file that main changed too, and whose second commit adds the file t2
		fn grows_a_topic_in_conflict(&self, folder: &Path) {
			self.git(folder, &["checkout", "--quiet", "-b", "topic"]);
			self.commit(folder, "file", "topic\n");
			self.adds(folder, "t2");
			self.git(folder, &["checkout", "--quiet", "main"]);
			self.commit(folder, "file", "main\n");
			self.git(folder, &["checkout", "--quiet", "topic"]);
		}

		fn with_a_topic_in_conflict(&self, name: &str) -> PathBuf {
			let folder = self.committed(name, &[("file", b"1\n")]);
			self.grows_a_topic_in_conflict(&folder);
			folder
		}

		/// a rebase that waits at a conflict, beside a file and a folder with a file in it that both branches have
		fn waits_beside_what_both_branches_have(&self, name: &str) -> PathBuf {
			let folder = self.repository(name);
			fs::create_dir(folder.join("folder")).expect("a new folder");
			fs::write(folder.join("folder/inside"), b"inside\n").expect("the file is written");
			fs::write(folder.join("kept"), b"kept\n").expect("the file is written");
			self.commit(&folder, "file", "1\n");
			self.grows_a_topic_in_conflict(&folder);
			assert_eq!(self.apply(&folder, Self::rebase_onto("refs/heads/main")), Err(GitError::InConflict));
			folder
		}

		/// a branch topic, which is checked out, and a main branch that changed the file since, which no commit
		/// of the topic writes
		fn with_a_file_that_main_changed(&self, name: &str) -> PathBuf {
			let folder = self.with_a_topic(name);
			self.git(&folder, &["checkout", "--quiet", "main"]);
			self.commit(&folder, "file", "2\n");
			self.git(&folder, &["checkout", "--quiet", "topic"]);
			folder
		}

		/// a branch topic, which is checked out, with a commit that changes the file and one that changes it back,
		/// and a commit m that main got since
		fn with_a_change_and_its_opposite(&self, name: &str) -> PathBuf {
			let folder = self.committed(name, &[("file", b"1\n")]);
			self.git(&folder, &["checkout", "--quiet", "-b", "topic"]);
			self.commit(&folder, "file", "2\n");
			self.commit(&folder, "file", "1\n");
			self.git(&folder, &["checkout", "--quiet", "main"]);
			self.adds(&folder, "m");
			self.git(&folder, &["checkout", "--quiet", "topic"]);
			folder
		}

		/// a branch trunk, which is checked out and pushed, where the settings of the remote named origin keep its
		/// branches here as company/main and company/trunk
		pub(in crate::git) fn with_branches_under_another_name(&self, name: &str) -> PathBuf {
			let (folder, _) = self.with_remote(name);
			self.git(&folder, &["checkout", "--quiet", "-b", "trunk"]);
			self.commit(&folder, "file", "trunk\n");
			self.git(&folder, &["push", "--quiet", "origin", "trunk"]);
			let kept = "+refs/heads/*:refs/remotes/company/*";
			self.git(&folder, &["config", "remote.origin.fetch", kept]);
			self.git(&folder, &["fetch", "--quiet"]);
			for left in ["refs/remotes/origin/main", "refs/remotes/origin/trunk"] {
				self.git(&folder, &["update-ref", "-d", left]);
			}
			folder
		}

		/// what makes git take a file for unchanged that holds more than git keeps of it, after the one line that
		/// git keeps: a line end that git converts, and a line that a filter takes out
		const HIDDEN: [&'static [u8]; 2] = [b"\r\n", b"\noutput of a long night\n"];

		/// has git convert the line ends of every file, and run a filter of mine over it that takes lines out, as
		/// one for the output in notebooks does
		fn hides_bytes_in(&self, folder: &Path) {
			let filter = "[filter \"strip\"]\n\tclean = sed /output/d\n";
			fs::write(self.root().join("home/.gitconfig"), filter).expect("the settings are written");
			fs::write(folder.join(".git/info/attributes"), "* text=auto filter=strip\n").expect("the rules are written");
		}

		/// gives the main branch a commit m that adds a file, with no working file of that name, which this disk
		/// could not keep beside a file of the same name in other letters
		fn adds_to_main_unseen(&self, folder: &Path, file: &str, content: &[u8]) {
			let answer = |asked: Result<Invocation, InvocationError>| {
				let answered = self.run(asked.expect("names"));
				assert!(answered.succeeded(), "{}", String::from_utf8_lossy(&answered.errors));
				String::from(String::from_utf8_lossy(&answered.output).trim_end_matches('\n'))
			};
			let git = |options: &[&'static str]| Invocation::git(Effect::Writes, folder, options);
			let blob = git(&["hash-object", "-w", "--stdin"]).input(content.to_vec());
			let blob = answer(Ok(blob));
			let listed = answer(Ok(git(&["ls-tree", "-z", "refs/heads/main"])));
			let listed = format!("{listed}100644 blob {blob}\t{file}\0");
			let tree = answer(Ok(git(&["mktree", "-z"]).input(listed.into_bytes())));
			let commit = git(&["commit-tree", "-m", "m", "-p", "refs/heads/main"]);
			let commit = answer(commit.operand(tree));
			answer(git(&["update-ref", "refs/heads/main"]).operand(commit));
		}

		/// a repository of its own in a folder, as a submodule is one, with a commit, a change that is not committed
		/// and a file that it does not know
		fn works_in_a_repository_of_its_own(&self, inner: &Path) {
			fs::create_dir_all(inner).expect("a folder");
			self.git(inner, &["init", "--quiet", "--initial-branch=main"]);
			self.commit(inner, "file", "first\n");
			fs::write(inner.join("file"), b"work of mine\n").expect("the file is written");
			fs::write(inner.join("notes"), b"nowhere else\n").expect("the file is written");
		}

		/// a branch topic, which is checked out, with a submodule that holds work of its own, and a main branch
		/// with a file at a name that the topic lacks
		fn with_a_submodule_on_the_topic(&self, submodule: &str, arriving: &str) -> PathBuf {
			let folder = self.committed("outer", &[("file", b"1\n")]);
			if let Some(above) = Path::new(arriving).parent() {
				fs::create_dir_all(folder.join(above)).expect("a folder");
			}
			self.adds(&folder, arriving);
			self.git(&folder, &["checkout", "--quiet", "-b", "topic", "main~1"]);
			self.works_in_a_repository_of_its_own(&folder.join(submodule));
			self.commit(&folder, "beside", "with a submodule\n");
			folder
		}

		/// the changes that git sees, asked in a way that leaves what git remembers of the files as it is
		fn changes_that_git_sees(&self, folder: &Path) -> String {
			let status = Invocation::git(Effect::Reads, folder, &["status", "--porcelain"]);
			String::from_utf8_lossy(&self.run(status).output).into_owned()
		}

		fn rebase_onto(revision: &str) -> Action {
			Action::Rebase(OsString::from(revision), Risk::Main)
		}

		fn rebase_waits_in(folder: &Path) -> bool {
			folder.join(".git/rebase-merge").exists()
		}

		fn subjects_from_the_tip(&self, folder: &Path) -> String {
			self.text(folder, &["log", "--format=%s"])
		}

		/// removes everything that only git's own memory of what was checked out still holds
		fn cleans_up(&self, folder: &Path) {
			self.git(folder, &["update-ref", "-d", "ORIG_HEAD"]);
			self.git(folder, &["reflog", "expire", "--expire=now", "--all"]);
			self.git(folder, &["gc", "--quiet", "--prune=now"]);
		}

		fn rebase_risk(&self, folder: &Path, onto: &str) -> Result<Risk, GitError> {
			smol::block_on(self.open(folder).rebase_risk(OsStr::new(onto)))
		}
	}

	#[test]
	fn rebase_test_commits_land_on_top_of_the_other_branch_and_undo_brings_the_old_ones_back() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_a_topic("rebase");
		// a name with signs that mean something to git in other places
		sandbox.git(&folder, &["branch", "--move", "topic", "+wörk/ünï"]);
		// and a commit with what git keeps in ways of its own: a link, a file to run, line ends and bytes
		symlink("t1", folder.join("link")).expect("a link");
		fs::write(folder.join("tool"), b"#!/bin/sh\n").expect("the file is written");
		Sandbox::make_executable(&folder.join("tool"));
		fs::write(folder.join("bytes"), b"\0\xff\r\n\0").expect("the file is written");
		sandbox.commit(&folder, "line ends", "one\r\ntwo");
		fs::write(folder.join("notes of mine"), b"in no commit\n").expect("the file is written");
		let main = sandbox.text(&folder, &["rev-parse", "main"]);
		let start = sandbox.snapshot(&folder);
		let rebased = sandbox.apply(&folder, Sandbox::rebase_onto("refs/heads/main"));
		assert!(matches!(rebased, Ok(Done::Rebased(_))), "{rebased:?}");
		assert_eq!(sandbox.subjects_from_the_tip(&folder), "commit\nt2\nt1\nm\nstart");
		assert_eq!(sandbox.text(&folder, &["symbolic-ref", "HEAD"]), "refs/heads/+wörk/ünï");
		let now = sandbox.snapshot(&folder);
		for file in ["link", "tool", "bytes", "line ends", "t1", "t2", "file"] {
			let file = Path::new(file);
			assert_eq!(now.files.get(file), start.files.get(file), "{file:?}");
		}
		assert_eq!(sandbox.text(&folder, &["rev-parse", "main"]), main);
		assert_eq!(fs::read(folder.join("notes of mine")).expect("still there"), b"in no commit\n");
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Rebase onto main"))));
		assert_eq!(sandbox.snapshot(&folder), start);
		assert_eq!(sandbox.undoable(&folder), Ok(None));
	}

	#[test]
	fn rebase_test_commits_that_were_replaced_come_back_after_git_has_cleaned_up() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_a_topic("cleaned up");
		let start = sandbox.snapshot(&folder);
		let rebased = sandbox.apply(&folder, Sandbox::rebase_onto("refs/heads/main"));
		assert!(matches!(rebased, Ok(Done::Rebased(_))), "{rebased:?}");
		// no branch holds the old commits anymore
		sandbox.cleans_up(&folder);
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Rebase onto main"))));
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn rebase_test_conflict_is_said_as_what_it_is_and_the_way_out_puts_everything_back() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_a_topic_in_conflict("conflict");
		let start = sandbox.snapshot(&folder);
		assert_eq!(sandbox.apply(&folder, Sandbox::rebase_onto("refs/heads/main")), Err(GitError::InConflict));
		assert!(Sandbox::rebase_waits_in(&folder));
		assert!(matches!(Sandbox::state_in(&sandbox.open(&folder), "file"), FileState::Conflicted(_)));
		// a rebase that stopped is continued or taken back, and is no step that an undo could take
		let waiting = sandbox.snapshot(&folder);
		assert_eq!(sandbox.undoable(&folder), Ok(None));
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::NothingToUndo));
		assert_eq!(sandbox.snapshot(&folder), waiting);
		assert_eq!(sandbox.apply(&folder, Action::Abort(sandbox.waiting(&folder))), Ok(Done::Quietly));
		assert_eq!(sandbox.snapshot(&folder), start);
		assert!(!Sandbox::rebase_waits_in(&folder));
	}

	#[test]
	fn rebase_test_undo_of_what_was_done_before_is_not_given_up_while_the_rebase_waits() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_a_topic_in_conflict("done before");
		fs::write(folder.join("later"), b"later\n").expect("the file is written");
		sandbox.git(&folder, &["add", "later"]);
		let committed = sandbox.apply(&folder, Action::Commit(String::from("Later"), SignOff::No, Hooks::Run));
		assert!(matches!(committed, Ok(Done::Committed(_))), "{committed:?}");
		assert_eq!(sandbox.apply(&folder, Sandbox::rebase_onto("refs/heads/main")), Err(GitError::InConflict));
		// what is checked out is on its way, so the commit only looks like one that can never be taken back
		let waiting = sandbox.snapshot(&folder);
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Err(GitError::OperationInProgress));
		assert_eq!(sandbox.snapshot(&folder), waiting);
		assert_eq!(sandbox.apply(&folder, Action::Abort(sandbox.waiting(&folder))), Ok(Done::Quietly));
		assert_eq!(
			sandbox.apply(&folder, Action::Undo(None)),
			Ok(Done::Undone(String::from("Commit \u{201c}Later\u{201d}")))
		);
	}

	#[test]
	fn rebase_test_commits_of_a_rebase_that_was_ended_in_a_terminal_are_kept_and_no_undo_takes_it_back() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_a_topic_in_conflict("ended elsewhere");
		let old = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		assert_eq!(sandbox.apply(&folder, Sandbox::rebase_onto("refs/heads/main")), Err(GitError::InConflict));
		fs::write(folder.join("file"), b"solved\n").expect("the file is written");
		sandbox.git(&folder, &["add", "file"]);
		sandbox.git(&folder, &["rebase", "--continue"]);
		assert!(!Sandbox::rebase_waits_in(&folder));
		let ended = sandbox.snapshot(&folder);
		// the undo list knows the state in which the rebase stopped, which this is not
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::NothingToUndo));
		assert_eq!(sandbox.snapshot(&folder), ended);
		sandbox.cleans_up(&folder);
		let kept = Invocation::git(Effect::Reads, &folder, &["cat-file", "-e"]).operand(format!("{old}^{{commit}}"));
		assert!(sandbox.run(kept.expect("a name")).succeeded(), "the commits that the branch had are gone for good");
	}

	#[test]
	fn rebase_test_merge_pick_revert_or_rebase_that_waits_is_left_as_it_is() {
		for waiting in ["merge", "cherry-pick", "revert", "rebase"] {
			let sandbox = Sandbox::new();
			let folder = sandbox.with_a_topic_in_conflict("waiting");
			// each of them stops at the line that both sides changed
			let begin = Invocation::git(Effect::Writes, &folder, &[waiting]).operand("main");
			assert!(!sandbox.run(begin.expect("a name")).succeeded(), "{waiting}");
			let marks = || {
				let marks = ["MERGE_HEAD", "CHERRY_PICK_HEAD", "REVERT_HEAD", "rebase-merge"]
					.map(|mark| folder.join(".git").join(mark).exists());
				(marks, sandbox.snapshot(&folder))
			};
			let stopped = marks();
			assert_eq!(stopped.0.iter().filter(|mark| **mark).count(), 1, "{waiting}");
			assert_eq!(
				sandbox.apply(&folder, Sandbox::rebase_onto("refs/heads/main")),
				Err(GitError::OperationInProgress),
				"{waiting}"
			);
			assert_eq!(marks(), stopped, "{waiting}");
		}
	}

	#[test]
	fn rebase_test_changes_that_are_not_committed_stop_it_before_anything_moves_whatever_my_settings_say() {
		for staged in [false, true] {
			let sandbox = Sandbox::new();
			let folder = sandbox.with_a_topic("changes");
			// stashing on the way would put the changes back without what was staged
			sandbox.git(&folder, &["config", "rebase.autoStash", "true"]);
			fs::write(folder.join("file"), b"work of mine\n").expect("the file is written");
			if staged {
				sandbox.git(&folder, &["add", "file"]);
				fs::write(folder.join("file"), b"and more of it\n").expect("the file is written");
			}
			let start = sandbox.snapshot(&folder);
			let refused = sandbox.apply(&folder, Sandbox::rebase_onto("refs/heads/main"));
			assert!(matches!(refused, Err(GitError::Refused(_))), "staged {staged}: {refused:?}");
			assert_eq!(sandbox.snapshot(&folder), start, "staged {staged}");
			assert!(!Sandbox::rebase_waits_in(&folder), "staged {staged}");
			assert_eq!(sandbox.undoable(&folder), Ok(None), "staged {staged}");
		}
	}

	#[test]
	fn rebase_test_file_that_git_does_not_know_is_not_overwritten_by_one_that_arrives() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_a_topic("in the way");
		fs::write(folder.join("m"), b"nowhere else\n").expect("the file is written");
		let start = sandbox.snapshot(&folder);
		let refused = sandbox.apply(&folder, Sandbox::rebase_onto("refs/heads/main"));
		assert!(matches!(refused, Err(GitError::Refused(_))), "{refused:?}");
		assert_eq!(sandbox.snapshot(&folder), start);
		assert!(!Sandbox::rebase_waits_in(&folder));
		assert_eq!(sandbox.undoable(&folder), Ok(None));
	}

	#[test]
	fn rebase_test_file_that_git_does_not_know_stops_a_commit_on_the_way_and_the_way_out_still_works() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_a_topic("on the way");
		// one of my commits brought the file and a later one took it away, and now one of my own has the name
		sandbox.git(&folder, &["rm", "--quiet", "t1"]);
		sandbox.git(&folder, &["commit", "--quiet", "--message=t1 gone"]);
		fs::write(folder.join("t1"), b"nowhere else\n").expect("the file is written");
		let start = sandbox.snapshot(&folder);
		let stopped = sandbox.apply(&folder, Sandbox::rebase_onto("refs/heads/main"));
		assert!(matches!(stopped, Err(GitError::RebaseStopped(_))), "{stopped:?}");
		assert_eq!(fs::read(folder.join("t1")).expect("still there"), b"nowhere else\n");
		assert!(Sandbox::rebase_waits_in(&folder));
		assert_eq!(sandbox.undoable(&folder), Ok(None));
		assert_eq!(sandbox.apply(&folder, Action::Abort(sandbox.waiting(&folder))), Ok(Done::Quietly));
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn rebase_test_ignored_file_of_mine_comes_back_from_the_other_branch_and_from_a_commit_on_the_way() {
		let sandbox = Sandbox::new();
		// a file that the other branch has
		let folder = sandbox.with_a_topic("arrives");
		Sandbox::ignoring(&folder, "m\n");
		fs::write(folder.join("m"), b"nowhere else\n").expect("the file is written");
		let action = Sandbox::rebase_onto("refs/heads/main");
		sandbox.goes_over_and_back(&folder, action, &["m"], &[]);
		// the same where my branch only has to move forward, with no commit of mine on the way
		let folder = sandbox.with_a_topic("forward");
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "behind", "main~1"]);
		Sandbox::ignoring(&folder, "m\n");
		fs::write(folder.join("m"), b"nowhere else\n").expect("the file is written");
		let action = Sandbox::rebase_onto("refs/heads/main");
		sandbox.goes_over_and_back(&folder, action, &["m"], &[]);
		// a file that one of my own commits brought and a later one took away again, which git writes on the way
		let folder = sandbox.with_a_topic("comes and goes");
		sandbox.adds(&folder, "my local*.env");
		sandbox.git(&folder, &["rm", "--quiet", "my local*.env"]);
		sandbox.git(&folder, &["commit", "--quiet", "--message=gone again"]);
		Sandbox::ignoring(&folder, "*.env\n");
		fs::write(folder.join("my local*.env"), b"nowhere else\n").expect("the file is written");
		let action = Sandbox::rebase_onto("refs/heads/main");
		sandbox.goes_over_and_back(&folder, action, &["my local*.env"], &[]);
		// the commits are looked at in the order in which git makes them anew: the first one brings the file,
		// and the last one changes a line that only the one before it made what it is
		let folder = sandbox.with_a_topic("in order");
		sandbox.adds(&folder, "local.env");
		sandbox.git(&folder, &["rm", "--quiet", "local.env"]);
		sandbox.git(&folder, &["commit", "--quiet", "--message=gone again"]);
		sandbox.commit(&folder, "file", "2\n");
		sandbox.commit(&folder, "file", "3\n");
		Sandbox::ignoring(&folder, "*.env\n");
		fs::write(folder.join("local.env"), b"nowhere else\n").expect("the file is written");
		let action = Sandbox::rebase_onto("refs/heads/main");
		sandbox.goes_over_and_back(&folder, action, &["local.env"], &[]);
	}

	#[test]
	fn rebase_test_submodule_with_work_of_its_own_is_not_cleared_away_for_a_file_that_arrives() {
		// a file of the other branch at the name of the submodule, at that name in other letters, which is the
		// same name on this disk, and at the name of the folder that holds it, each with what the refusal names
		// where the submodule is filled and where it is not
		// and a file that arrives over one in the folder, which git refuses by itself
		for (submodule, arriving, in_the_way) in [
			("inner", "inner", Some(["inner/.git", "inner/file"])),
			("inner", "INNER", Some(["INNER/.git", "INNER/file"])),
			("above/inner", "above", Some(["above/inner/.git", "above/inner/file"])),
			("inner", "inner/notes", None),
			("inner", "INNER/notes", None),
		] {
			// a submodule that is filled, and one whose folder holds files without a repository of its own
			for is_filled in [true, false] {
				let sandbox = Sandbox::new();
				let folder = sandbox.with_a_submodule_on_the_topic(submodule, arriving);
				let inner = folder.join(submodule);
				if !is_filled {
					// git sees nothing of what such a folder holds
					fs::remove_dir_all(inner.join(".git")).expect("removed");
					assert_eq!(sandbox.changes_that_git_sees(&folder), "");
				}
				let start = sandbox.snapshot(&folder);
				let refused = sandbox.apply(&folder, Sandbox::rebase_onto("refs/heads/main"));
				assert_eq!(
					fs::read(inner.join("notes")).ok(),
					Some(b"nowhere else\n".to_vec()),
					"{arriving}, filled {is_filled}: {refused:?}"
				);
				match in_the_way {
					Some([filled, bare]) => assert_eq!(
						refused,
						Err(GitError::UntrackedInTheWay(PathBuf::from(if is_filled { filled } else { bare }))),
						"{arriving}, filled {is_filled}"
					),
					None => assert!(matches!(refused, Err(GitError::Refused(_))), "{arriving}, filled {is_filled}: {refused:?}"),
				}
				assert_eq!(sandbox.snapshot(&folder), start, "{arriving}, filled {is_filled}");
				assert_eq!(inner.join(".git").is_dir(), is_filled, "{arriving}, filled {is_filled}");
				assert!(!Sandbox::rebase_waits_in(&folder), "{arriving}, filled {is_filled}");
				assert_eq!(sandbox.undoable(&folder), Ok(None), "{arriving}, filled {is_filled}");
			}
		}
	}

	#[test]
	fn rebase_test_submodule_with_work_of_its_own_is_in_the_way_of_no_file_beside_it() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_a_submodule_on_the_topic("inner", "m");
		let start = sandbox.snapshot(&folder);
		let rebased = sandbox.apply(&folder, Sandbox::rebase_onto("refs/heads/main"));
		assert!(matches!(rebased, Ok(Done::Rebased(_))), "{rebased:?}");
		assert_eq!(sandbox.subjects_from_the_tip(&folder), "commit\nm\nstart");
		// the submodule is where it was, with everything that it holds
		assert!(folder.join("inner/.git").is_dir());
		assert_eq!(fs::read(folder.join("inner/file")).ok(), Some(b"work of mine\n".to_vec()));
		assert_eq!(fs::read(folder.join("inner/notes")).ok(), Some(b"nowhere else\n".to_vec()));
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Rebase onto main"))));
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn rebase_test_ignored_file_comes_back_where_the_clocks_of_the_commits_disagree() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("clocks", &[("file", b"1\n")]);
		sandbox.adds(&folder, "m");
		// a commit that brings a file, with a clock far ahead, then two lines of commits from it that a merge
		// joins, of which the older one takes the file away again and changes a line that the first commit made
		let commit = |branch: &str, seconds: u64, message: &str| {
			format!(
				"commit refs/heads/{branch}\ncommitter C <c@example.invalid> {seconds} +0000\ndata {}\n{message}\n",
				message.len()
			)
		};
		let stream = [
			&commit("topic", 2_000_000_000, "brings"),
			"from refs/heads/main~1\n",
			"M 100644 inline file\ndata 2\n2\n\nM 100644 inline local.env\ndata 2\ne\n\n",
			&commit("side", 1_000_000_010, "takes away"),
			"from refs/heads/topic\n",
			"M 100644 inline file\ndata 2\n3\n\nD local.env\n",
			&commit("topic", 1_000_000_050, "beside"),
			"M 100644 inline beside\ndata 2\nb\n\n",
			&commit("topic", 2_000_000_100, "joins"),
			"merge refs/heads/side\nM 100644 inline file\ndata 2\n3\n\nD local.env\n",
		]
		.concat();
		let import = Invocation::git(Effect::Writes, &folder, &["fast-import", "--quiet"]);
		let imported = sandbox.run(import.input(stream.into_bytes()));
		assert!(imported.succeeded(), "{}", String::from_utf8_lossy(&imported.errors));
		sandbox.git(&folder, &["checkout", "--quiet", "topic"]);
		// by their clocks, the commit that takes the file away was made before the one that brings it
		assert_eq!(sandbox.subjects_from_the_tip(&folder), "joins\nbeside\nbrings\nstart\ntakes away");
		Sandbox::ignoring(&folder, "*.env\n");
		fs::write(folder.join("local.env"), b"nowhere else\n").expect("the file is written");
		let action = Sandbox::rebase_onto("refs/heads/main");
		sandbox.goes_over_and_back(&folder, action, &["local.env"], &[]);
	}

	#[test]
	fn rebase_test_file_that_git_was_told_not_to_look_at_keeps_what_it_holds() {
		for mark in ["--assume-unchanged", "--skip-worktree"] {
			let sandbox = Sandbox::new();
			let hide = |folder: &Path| {
				sandbox.git(folder, &["update-index", mark, "file"]);
				fs::write(folder.join("file"), b"work that git does not see\n").expect("the file is written");
			};
			let work = |folder: &Path| fs::read(folder.join("file")).ok();
			let hidden = Some(b"work that git does not see\n".to_vec());
			let can_not_be_saved = Err(GitError::CanNotBeSaved(PathBuf::from("file")));
			// a file that only a commit on the way writes, and a later one writes back, and a file that no commit
			// writes at all, which is refused all the same, as a merge is
			for folder in [sandbox.with_a_change_and_its_opposite("on the way"), sandbox.with_a_topic("beside")] {
				hide(&folder);
				let start = sandbox.snapshot(&folder);
				assert_eq!(
					sandbox.apply(&folder, Sandbox::rebase_onto("refs/heads/main")),
					can_not_be_saved,
					"{mark} in {folder:?}"
				);
				assert_eq!(sandbox.snapshot(&folder), start, "{mark} in {folder:?}");
				assert!(!Sandbox::rebase_waits_in(&folder), "{mark} in {folder:?}");
				assert_eq!(sandbox.undoable(&folder), Ok(None), "{mark} in {folder:?}");
			}
			// where the branch only moves forward, git looks at the file itself before it writes it
			let folder = sandbox.with_a_topic_in_conflict("forward");
			sandbox.git(&folder, &["checkout", "--quiet", "-b", "behind", "main~1"]);
			hide(&folder);
			let start = sandbox.snapshot(&folder);
			let refused = sandbox.apply(&folder, Sandbox::rebase_onto("refs/heads/main"));
			assert_eq!(work(&folder), hidden, "{mark}: {refused:?}");
			assert!(matches!(refused, Err(GitError::Refused(_))), "{mark}: {refused:?}");
			assert_eq!(sandbox.snapshot(&folder), start, "{mark}");
			assert_eq!(sandbox.undoable(&folder), Ok(None), "{mark}");
			// and a file that moving forward does not write is in the way of nothing
			let folder = sandbox.with_a_topic("forward beside");
			sandbox.git(&folder, &["checkout", "--quiet", "-b", "behind", "main~1"]);
			hide(&folder);
			let start = sandbox.snapshot(&folder);
			let rebased = sandbox.apply(&folder, Sandbox::rebase_onto("refs/heads/main"));
			assert!(matches!(rebased, Ok(Done::Rebased(_))), "{mark}: {rebased:?}");
			assert_eq!(work(&folder), hidden, "{mark}");
			assert_eq!(
				sandbox.apply(&folder, Action::Undo(None)),
				Ok(Done::Undone(String::from("Rebase onto main"))),
				"{mark}"
			);
			assert_eq!(sandbox.snapshot(&folder), start, "{mark}");
		}
	}

	#[test]
	fn rebase_test_bytes_that_git_does_not_see_as_a_change_come_back_with_an_undo() {
		for hidden in Sandbox::HIDDEN.map(|ending| [b"1", ending].concat()) {
			let sandbox = Sandbox::new();
			// a file that the other branch changed, and one that only my own commits write on the way, of which
			// the last one writes it back
			let changed_there = sandbox.with_a_file_that_main_changed("changed there");
			let on_the_way = sandbox.with_a_change_and_its_opposite("written on the way");
			for folder in [changed_there, on_the_way] {
				sandbox.hides_bytes_in(&folder);
				fs::write(folder.join("file"), &hidden).expect("the file is written");
				assert_eq!(sandbox.changes_that_git_sees(&folder), "", "{folder:?}");
				let action = Sandbox::rebase_onto("refs/heads/main");
				sandbox.goes_over_and_back(&folder, action, &["file"], &[]);
			}
		}
	}

	#[test]
	fn rebase_test_bytes_that_git_does_not_see_come_back_from_a_file_named_in_other_letters() {
		for hidden in Sandbox::HIDDEN.map(|ending| [b"1", ending].concat()) {
			let sandbox = Sandbox::new();
			// the other branch got a file beside mine whose name this disk can't tell from the name of mine
			let folder = sandbox.with_a_topic("other letters");
			sandbox.adds_to_main_unseen(&folder, "FILE", b"2\n");
			sandbox.hides_bytes_in(&folder);
			fs::write(folder.join("file"), &hidden).expect("the file is written");
			assert_eq!(sandbox.changes_that_git_sees(&folder), "");
			let action = Sandbox::rebase_onto("refs/heads/main");
			// git stops there, because this disk has no place for both of the names
			let abort = ["rebase", "--abort"];
			sandbox.goes_over_and_back(&folder, action, &["file"], &abort);
		}
	}

	#[test]
	fn rebase_test_bytes_that_git_does_not_see_stay_in_a_file_that_no_commit_writes() {
		for hidden in Sandbox::HIDDEN.map(|ending| [b"1", ending].concat()) {
			let sandbox = Sandbox::new();
			let folder = sandbox.with_a_topic("beside");
			sandbox.hides_bytes_in(&folder);
			fs::write(folder.join("file"), &hidden).expect("the file is written");
			assert_eq!(sandbox.changes_that_git_sees(&folder), "");
			let start = sandbox.snapshot(&folder);
			let rebased = sandbox.apply(&folder, Sandbox::rebase_onto("refs/heads/main"));
			assert!(matches!(rebased, Ok(Done::Rebased(_))), "{rebased:?}");
			assert_eq!(fs::read(folder.join("file")).ok(), Some(hidden));
			assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Rebase onto main"))));
			assert_eq!(sandbox.snapshot(&folder), start);
		}
	}

	#[test]
	fn rebase_test_change_that_git_sees_behind_what_it_does_not_see_is_refused_in_its_own_words() {
		for hidden in Sandbox::HIDDEN.map(|ending| [b"work of mine", ending].concat()) {
			let sandbox = Sandbox::new();
			let folder = sandbox.with_a_file_that_main_changed("seen");
			sandbox.hides_bytes_in(&folder);
			fs::write(folder.join("file"), &hidden).expect("the file is written");
			assert_eq!(sandbox.changes_that_git_sees(&folder), " M file\n");
			let start = sandbox.snapshot(&folder);
			let refused = sandbox.apply(&folder, Sandbox::rebase_onto("refs/heads/main"));
			assert!(matches!(refused, Err(GitError::Refused(_))), "{refused:?}");
			assert_eq!(sandbox.snapshot(&folder), start);
			assert!(!Sandbox::rebase_waits_in(&folder));
			assert_eq!(sandbox.undoable(&folder), Ok(None));
		}
	}

	#[test]
	fn rebase_test_line_ends_that_git_wrote_itself_are_in_the_way_of_nothing() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_a_file_that_main_changed("by git");
		// a rule has git write other line ends than it keeps, and git writes the file anew by it
		fs::write(folder.join(".git/info/attributes"), "file text eol=crlf\n").expect("the rules are written");
		fs::remove_file(folder.join("file")).expect("removed");
		sandbox.git(&folder, &["checkout-index", "--all"]);
		assert_eq!(fs::read(folder.join("file")).ok(), Some(b"1\r\n".to_vec()));
		assert_eq!(sandbox.changes_that_git_sees(&folder), "");
		let start = sandbox.snapshot(&folder);
		let rebased = sandbox.apply(&folder, Sandbox::rebase_onto("refs/heads/main"));
		assert!(matches!(rebased, Ok(Done::Rebased(_))), "{rebased:?}");
		assert_eq!(fs::read(folder.join("file")).ok(), Some(b"2\r\n".to_vec()));
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Rebase onto main"))));
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn abort_rebase_test_file_that_git_was_told_not_to_look_at_stays_unless_it_is_named() {
		for mark in ["--assume-unchanged", "--skip-worktree"] {
			let sandbox = Sandbox::new();
			let folder = sandbox.with_a_change_and_its_opposite("from a terminal");
			sandbox.git(&folder, &["update-index", mark, "file"]);
			fs::write(folder.join("file"), b"work that git does not see\n").expect("the file is written");
			// a terminal starts what the app refuses, and git stops at the commit that writes the file
			let rebase = Invocation::git(Effect::Writes, &folder, &["rebase", "main"]);
			assert!(!sandbox.run(rebase).succeeded(), "{mark}");
			assert!(Sandbox::rebase_waits_in(&folder), "{mark}");
			let waiting = sandbox.snapshot(&folder);
			// git's way out puts the file back as the branch had it, with what it holds gone for good
			let shown = sandbox.waiting(&folder);
			if mark == "--assume-unchanged" {
				assert_eq!(shown.lost, [Path::new("file")]);
				let aborted = sandbox.apply(&folder, Action::Abort(shown));
				assert_eq!(aborted, Ok(Done::Quietly));
				assert_eq!(fs::read(folder.join("file")).ok(), Some(b"1\n".to_vec()));
				continue;
			}
			assert_eq!(shown.lost, [""; 0].map(PathBuf::from));
			let refused = sandbox.apply(&folder, Action::Abort(sandbox.waiting(&folder)));
			assert_eq!(
				fs::read(folder.join("file")).expect("still there"),
				b"work that git does not see\n",
				"{mark}: {refused:?}"
			);
			assert_eq!(refused, Err(GitError::CanNotBeSaved(PathBuf::from("file"))), "{mark}");
			assert_eq!(sandbox.snapshot(&folder), waiting, "{mark}");
			assert!(Sandbox::rebase_waits_in(&folder), "{mark}");
			// with the mark taken off, as the refusal says how, the file is one with a change of mine
			sandbox.git(&folder, &["update-index", "--no-skip-worktree", "file"]);
			let shown = sandbox.waiting(&folder);
			assert_eq!(shown.lost, [Path::new("file")]);
			let aborted = sandbox.apply(&folder, Action::Abort(shown));
			assert_eq!(aborted, Ok(Done::Quietly));
			assert_eq!(fs::read(folder.join("file")).ok(), Some(b"1\n".to_vec()));
		}
	}

	#[test]
	fn rebase_test_remote_branch_is_called_by_its_short_name() {
		let sandbox = Sandbox::new();
		let (folder, elsewhere) = sandbox.with_remote("short name");
		sandbox.pushed_from(&elsewhere, "file", "theirs\n");
		sandbox.git(&folder, &["fetch", "--quiet"]);
		sandbox.commit(&folder, "untouched", "mine\n");
		let rebased = sandbox.apply(&folder, Sandbox::rebase_onto("refs/remotes/origin/main"));
		assert!(matches!(rebased, Ok(Done::Rebased(_))), "{rebased:?}");
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Rebase onto origin/main"))));
	}

	#[test]
	fn rebase_test_words_that_are_no_commit_rebase_nothing_and_end_nothing() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_a_topic_in_conflict("words");
		// a rebase that stopped, which the words below would end, skip or throw away
		assert_eq!(sandbox.apply(&folder, Sandbox::rebase_onto("refs/heads/main")), Err(GitError::InConflict));
		let waiting = sandbox.snapshot(&folder);
		for word in ["--abort", "--quit", "--skip", "--continue"] {
			assert_eq!(sandbox.apply(&folder, Sandbox::rebase_onto(word)), Err(GitError::OperationInProgress), "{word}");
			assert_eq!(sandbox.snapshot(&folder), waiting, "{word}");
			assert!(Sandbox::rebase_waits_in(&folder), "{word}");
		}
		// and where nothing waits, the same words are still no commits
		assert_eq!(sandbox.apply(&folder, Action::Abort(sandbox.waiting(&folder))), Ok(Done::Quietly));
		let clean = sandbox.snapshot(&folder);
		let like_an_option = GitError::Invocation(InvocationError::OperandLooksLikeOption);
		for (word, refusal) in [
			("--abort", like_an_option.clone()),
			("--quit", like_an_option.clone()),
			("--skip", like_an_option.clone()),
			("--continue", like_an_option.clone()),
			("--root", like_an_option.clone()),
			("-i", like_an_option.clone()),
			("-", like_an_option),
			("", GitError::NoSuchCommit),
			("nothing of that name", GitError::NoSuchCommit),
			("HEAD~99", GitError::NoSuchCommit),
			("main..topic", GitError::NoSuchCommit),
			("main topic", GitError::NoSuchCommit),
			("^main", GitError::NoSuchCommit),
			("main^{tree}", GitError::NoSuchCommit),
		] {
			assert_eq!(sandbox.apply(&folder, Sandbox::rebase_onto(word)), Err(refusal.clone()), "{word:?}");
			assert_eq!(sandbox.rebase_risk(&folder, word), Err(refusal), "{word:?}");
			assert_eq!(sandbox.snapshot(&folder), clean, "{word:?}");
			assert!(!Sandbox::rebase_waits_in(&folder), "{word:?}");
		}
		assert_eq!(sandbox.undoable(&folder), Ok(None));
	}

	#[test]
	fn rebase_test_branch_named_in_full_is_the_branch_where_a_tag_has_its_name() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_a_topic("tagged");
		// git would take the short name for the tag, which is at a commit of my own
		sandbox.git(&folder, &["tag", "main", "topic~1"]);
		let rebased = sandbox.apply(&folder, Sandbox::rebase_onto("refs/heads/main"));
		assert!(matches!(rebased, Ok(Done::Rebased(_))), "{rebased:?}");
		assert_eq!(sandbox.subjects_from_the_tip(&folder), "t2\nt1\nm\nstart");
	}

	#[test]
	fn rebase_test_commit_checked_out_without_a_branch_is_rebased_and_no_branch_moves() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_a_topic("no branch");
		sandbox.git(&folder, &["checkout", "--quiet", "--detach"]);
		let branches = sandbox.text(&folder, &["for-each-ref", "refs/heads"]);
		let start = sandbox.snapshot(&folder);
		let rebased = sandbox.apply(&folder, Sandbox::rebase_onto("refs/heads/main"));
		assert!(matches!(rebased, Ok(Done::Rebased(_))), "{rebased:?}");
		assert_eq!(sandbox.subjects_from_the_tip(&folder), "t2\nt1\nm\nstart");
		assert_eq!(sandbox.snapshot(&folder).branch, "");
		assert_eq!(sandbox.text(&folder, &["for-each-ref", "refs/heads"]), branches);
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Rebase onto main"))));
		assert_eq!(sandbox.snapshot(&folder), start);
		assert_eq!(sandbox.text(&folder, &["for-each-ref", "refs/heads"]), branches);
	}

	#[test]
	fn rebase_test_repository_or_branch_without_a_commit_has_nothing_to_rebase_and_loses_nothing() {
		let sandbox = Sandbox::new();
		let empty = sandbox.repository("empty");
		fs::write(empty.join("file"), b"work of mine\n").expect("the file is written");
		let start = sandbox.snapshot(&empty);
		assert_eq!(sandbox.apply(&empty, Sandbox::rebase_onto("HEAD")), Err(GitError::NoSuchCommit));
		assert_eq!(sandbox.snapshot(&empty), start);
		// a branch without a commit beside one that has some, with everything staged and a new file
		let folder = sandbox.with_a_topic("no commit yet");
		sandbox.git(&folder, &["checkout", "--quiet", "--orphan", "fresh"]);
		fs::write(folder.join("m"), b"work of mine\n").expect("the file is written");
		let start = sandbox.snapshot(&folder);
		assert_eq!(sandbox.apply(&folder, Sandbox::rebase_onto("refs/heads/main")), Err(GitError::NoSuchCommit));
		assert_eq!(sandbox.rebase_risk(&folder, "refs/heads/main"), Err(GitError::NoSuchCommit));
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn rebase_test_linked_working_tree_is_stopped_and_taken_back_where_it_is() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_a_topic_in_conflict("trees");
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		let linked = sandbox.root().join("linked tree");
		let add = Invocation::git(Effect::Writes, &folder, &["worktree", "add", "--quiet"])
			.operand(&linked)
			.and_then(|add| add.operand("topic"));
		assert!(sandbox.run(add.expect("names")).succeeded());
		let (main_tree, start) = (sandbox.snapshot(&folder), sandbox.snapshot(&linked));
		// git keeps what a linked working tree is in the middle of in a folder of its own
		let opened = Repository::open(&linked, Arc::clone(sandbox.runner()), &[]);
		let repository = smol::block_on(opened).expect("opens");
		let rebase = Sandbox::rebase_onto("refs/heads/main");
		assert_eq!(smol::block_on(repository.apply(rebase)), Err(GitError::InConflict));
		assert_ne!(sandbox.snapshot(&linked), start);
		assert_eq!(sandbox.snapshot(&folder), main_tree);
		assert_eq!(smol::block_on(repository.apply(Action::Abort(sandbox.waiting(&linked)))), Ok(Done::Quietly));
		assert_eq!(sandbox.snapshot(&linked), start);
		assert_eq!(sandbox.snapshot(&folder), main_tree);
	}

	#[test]
	fn rebase_test_repository_with_long_hashes() {
		let sandbox = Sandbox::new();
		let folder = sandbox.root().join("long hashes");
		fs::create_dir(&folder).expect("a new folder");
		sandbox.git(&folder, &["init", "--quiet", "--initial-branch=main", "--object-format=sha256"]);
		sandbox.commit(&folder, "file", "1\n");
		sandbox.grows_a_topic(&folder);
		let start = sandbox.snapshot(&folder);
		assert_eq!(start.head.trim_ascii_end().len(), 64);
		assert_eq!(sandbox.rebase_risk(&folder, "refs/heads/main"), Ok(Risk::NeverPushed));
		let rebased = sandbox.apply(&folder, Sandbox::rebase_onto("refs/heads/main"));
		assert!(matches!(rebased, Ok(Done::Rebased(_))), "{rebased:?}");
		assert_eq!(sandbox.subjects_from_the_tip(&folder), "t2\nt1\nm\ncommit");
		sandbox.cleans_up(&folder);
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Rebase onto main"))));
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn rebase_test_my_own_settings_do_not_change_what_a_rebase_is() {
		for settings in [
			// to move other branches along, and to make merges anew
			"[rebase]\n\tupdateRefs = true\n\trebaseMerges = true\n",
			// to melt commits into the ones that their messages name, and to rebase from where the reflog says
			"[rebase]\n\tautoSquash = true\n\tforkPoint = true\n\tstat = true\n",
			// to rebase in the older of git's two ways
			"[rebase]\n\tbackend = apply\n",
			// to merge in a way that keeps my side whatever the other one says
			"[pull]\n\ttwohead = ours\n",
		] {
			let sandbox = Sandbox::new();
			let folder = sandbox.with_a_topic("settings");
			// a branch in the middle of my commits, and a merge among them
			sandbox.git(&folder, &["branch", "middle", "topic~1"]);
			sandbox.git(&folder, &["checkout", "--quiet", "-b", "side", "topic~1"]);
			sandbox.adds(&folder, "s");
			sandbox.git(&folder, &["checkout", "--quiet", "topic"]);
			sandbox.git(&folder, &["merge", "--quiet", "--no-edit", "side"]);
			sandbox.adds(&folder, "fixup! t1");
			fs::write(sandbox.root().join("home/.gitconfig"), settings).expect("the config is written");
			let others = || sandbox.text(&folder, &["rev-parse", "middle", "side", "main"]);
			let (start, before) = (sandbox.snapshot(&folder), others());
			let rebased = sandbox.apply(&folder, Sandbox::rebase_onto("refs/heads/main"));
			assert!(matches!(rebased, Ok(Done::Rebased(_))), "{settings}: {rebased:?}");
			assert_eq!(others(), before, "{settings}");
			assert_eq!(sandbox.text(&folder, &["rev-list", "--count", "--merges", "main..HEAD"]), "0", "{settings}");
			assert_eq!(sandbox.text(&folder, &["rev-list", "--count", "main..HEAD"]), "4", "{settings}");
			for file in ["t1", "t2", "s", "m", "fixup! t1"] {
				assert_eq!(fs::read(folder.join(file)).ok(), Some(format!("{file}\n").into_bytes()), "{settings}");
			}
			assert_eq!(
				sandbox.apply(&folder, Action::Undo(None)),
				Ok(Done::Undone(String::from("Rebase onto main"))),
				"{settings}"
			);
			assert_eq!(sandbox.snapshot(&folder), start, "{settings}");
		}
	}

	#[test]
	fn rebase_test_hook_that_says_no_is_obeyed_and_nothing_moves() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_a_topic("hook");
		Sandbox::with_hook(&folder, "pre-rebase", "echo 'not today' >&2\nexit 1");
		let start = sandbox.snapshot(&folder);
		let refused = sandbox.apply(&folder, Sandbox::rebase_onto("refs/heads/main"));
		let Err(GitError::Refused(said)) = refused else { panic!("the hook was skipped: {refused:?}") };
		assert!(said.errors.starts_with(b"not today\n"), "{}", String::from_utf8_lossy(&said.errors));
		assert_eq!(sandbox.snapshot(&folder), start);
		assert!(!Sandbox::rebase_waits_in(&folder));
		assert_eq!(sandbox.undoable(&folder), Ok(None));
	}

	#[test]
	fn rebase_test_hook_that_refuses_to_move_the_branch_at_the_end_loses_no_commit() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_a_topic("last step");
		// every commit is made anew, and the hook says no when the branch is to move to them
		Sandbox::with_hook(
			&folder,
			"reference-transaction",
			"[ \"$1\" = prepared ] || exit 0\nwhile read old new name; do\n\tif [ \"$name\" = refs/heads/topic ] && [ \"$new\" != \"$(git rev-parse refs/heads/topic)\" ]; then\n\t\techo 'not this branch' >&2\n\t\texit 1\n\tfi\ndone\nexit 0",
		);
		let old = sandbox.text(&folder, &["rev-parse", "topic"]);
		let start = sandbox.snapshot(&folder);
		let stopped = sandbox.apply(&folder, Sandbox::rebase_onto("refs/heads/main"));
		let Err(GitError::RebaseStopped(refusal)) = stopped else {
			panic!("the hook was skipped, or its refusal is not said as a rebase that waits: {stopped:?}")
		};
		assert!(refusal.to_string().starts_with("not this branch\n"), "{refusal}");
		assert!(Sandbox::rebase_waits_in(&folder));
		assert_eq!(sandbox.text(&folder, &["rev-parse", "topic"]), old);
		assert_eq!(sandbox.undoable(&folder), Ok(None));
		assert_eq!(sandbox.apply(&folder, Action::Abort(sandbox.waiting(&folder))), Ok(Done::Quietly));
		assert_eq!(sandbox.snapshot(&folder), start);
		assert!(!Sandbox::rebase_waits_in(&folder));
	}

	#[test]
	fn rebase_test_undo_takes_back_nothing_that_was_committed_or_staged_since() {
		for since in ["committed", "staged"] {
			let sandbox = Sandbox::new();
			let folder = sandbox.with_a_topic("since");
			let rebased = sandbox.apply(&folder, Sandbox::rebase_onto("refs/heads/main"));
			assert!(matches!(rebased, Ok(Done::Rebased(_))), "{rebased:?}");
			fs::write(folder.join("later"), b"later\n").expect("the file is written");
			sandbox.git(&folder, &["add", "later"]);
			if since == "committed" {
				sandbox.git(&folder, &["commit", "--quiet", "--message=later"]);
			}
			let now = sandbox.snapshot(&folder);
			assert_eq!(
				sandbox.apply(&folder, Action::Undo(None)),
				Err(GitError::UndoStale(String::from("Rebase onto main"))),
				"{since}"
			);
			assert_eq!(sandbox.snapshot(&folder), now, "{since}");
		}
	}

	#[test]
	fn rebase_test_undo_goes_back_around_my_changes_or_not_at_all() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_a_topic("around");
		let old = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		let rebased = sandbox.apply(&folder, Sandbox::rebase_onto("refs/heads/main"));
		assert!(matches!(rebased, Ok(Done::Rebased(_))), "{rebased:?}");
		// a change to a file that is not there in the commits to go back to
		fs::write(folder.join("m"), b"changed since\n").expect("the file is written");
		let now = sandbox.snapshot(&folder);
		let refused = sandbox.apply(&folder, Action::Undo(None));
		assert!(matches!(refused, Err(GitError::Refused(_))), "{refused:?}");
		assert_eq!(sandbox.snapshot(&folder), now);
		// without it, and with a change that is in nobody's way
		fs::write(folder.join("m"), b"m\n").expect("the file is written");
		fs::write(folder.join("t1"), b"changed since\n").expect("the file is written");
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Rebase onto main"))));
		assert_eq!(sandbox.text(&folder, &["rev-parse", "HEAD"]), old);
		assert_eq!(fs::read(folder.join("t1")).expect("still there"), b"changed since\n");
		assert!(!folder.join("m").exists());
	}

	#[test]
	fn rebase_test_branch_that_is_built_on_the_other_one_already_stays_as_it_is() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_a_topic("built on");
		// changes of mine are no reason to refuse what moves nothing
		fs::write(folder.join("t1"), b"work of mine\n").expect("the file is written");
		let start = sandbox.snapshot(&folder);
		for onto in ["HEAD~2", "refs/heads/topic"] {
			assert_eq!(sandbox.apply(&folder, Sandbox::rebase_onto(onto)), Ok(Done::Quietly), "{onto}");
			assert_eq!(sandbox.snapshot(&folder), start, "{onto}");
			assert_eq!(sandbox.undoable(&folder), Ok(None), "{onto}");
		}
	}

	#[test]
	fn rebase_test_branch_that_merged_the_other_one_becomes_one_line_on_top_of_it() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_a_topic("merged");
		// the other branch is among my commits already, through a merge, which a rebase leaves out
		sandbox.git(&folder, &["merge", "--quiet", "--no-edit", "main"]);
		sandbox.adds(&folder, "t3");
		let start = sandbox.snapshot(&folder);
		let rebased = sandbox.apply(&folder, Sandbox::rebase_onto("refs/heads/main"));
		assert!(matches!(rebased, Ok(Done::Rebased(_))), "{rebased:?}");
		assert_eq!(sandbox.subjects_from_the_tip(&folder), "t3\nt2\nt1\nm\nstart");
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Rebase onto main"))));
		assert_eq!(sandbox.snapshot(&folder), start);
		// a file that only the merge brought, and that both branches took away since, is written by no commit
		// that git makes anew, so a file of mine under its name is in nobody's way
		for branch in ["topic", "main"] {
			sandbox.git(&folder, &["checkout", "--quiet", branch]);
			sandbox.git(&folder, &["rm", "--quiet", "m"]);
			sandbox.git(&folder, &["commit", "--quiet", "--message=m gone"]);
		}
		sandbox.git(&folder, &["checkout", "--quiet", "topic"]);
		Sandbox::ignoring(&folder, "m\n");
		fs::write(folder.join("m"), b"nowhere else\n").expect("the file is written");
		let rebased = sandbox.apply(&folder, Sandbox::rebase_onto("refs/heads/main"));
		assert!(matches!(rebased, Ok(Done::Rebased(_))), "{rebased:?}");
		assert_eq!(sandbox.subjects_from_the_tip(&folder), "t3\nt2\nt1\nm gone\nm\nstart");
		assert_eq!(fs::read(folder.join("m")).expect("still there"), b"nowhere else\n");
	}

	#[test]
	fn rebase_test_commits_that_the_other_branch_took_over_already_are_left_out_and_write_nothing() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("taken over", &[("file", b"1\n")]);
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "topic"]);
		sandbox.adds(&folder, "made");
		sandbox.git(&folder, &["rm", "--quiet", "made"]);
		sandbox.git(&folder, &["commit", "--quiet", "--message=made gone"]);
		// the other branch picked both of my commits, so git has nothing left to make anew
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		sandbox.adds(&folder, "m");
		sandbox.git(&folder, &["cherry-pick", "topic~1", "topic"]);
		sandbox.git(&folder, &["checkout", "--quiet", "topic"]);
		// and a file of mine has the name that one of them wrote, which is no reason to refuse
		Sandbox::ignoring(&folder, "made\n");
		fs::write(folder.join("made"), b"nowhere else\n").expect("the file is written");
		let start = sandbox.snapshot(&folder);
		let rebased = sandbox.apply(&folder, Sandbox::rebase_onto("refs/heads/main"));
		assert!(matches!(rebased, Ok(Done::Rebased(_))), "{rebased:?}");
		assert_eq!(sandbox.text(&folder, &["rev-parse", "HEAD"]), sandbox.text(&folder, &["rev-parse", "main"]));
		assert_eq!(fs::read(folder.join("made")).expect("still there"), b"nowhere else\n");
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Rebase onto main"))));
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn rebase_test_branch_that_is_behind_moves_forward_and_undo_moves_it_back() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_a_topic("behind");
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "behind", "main~1"]);
		let start = sandbox.snapshot(&folder);
		let rebased = sandbox.apply(&folder, Sandbox::rebase_onto("refs/heads/main"));
		assert!(matches!(rebased, Ok(Done::Rebased(_))), "{rebased:?}");
		assert_eq!(sandbox.text(&folder, &["rev-parse", "behind"]), sandbox.text(&folder, &["rev-parse", "main"]));
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Rebase onto main"))));
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn rebase_test_failure_halfway_is_repaired_by_the_undo() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_a_topic("locked head");
		let start = sandbox.snapshot(&folder);
		let lock = folder.join(".git/HEAD.lock");
		fs::write(&lock, b"").expect("a lock");
		// git moves the files to the other branch and then finds that it can't move what is checked out
		let rebased = sandbox.apply(&folder, Sandbox::rebase_onto("refs/heads/main"));
		assert!(matches!(rebased, Err(GitError::Refused(_))), "{rebased:?}");
		assert!(!Sandbox::rebase_waits_in(&folder));
		fs::remove_file(&lock).expect("the test's own lock");
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(sandbox.snapshot(&folder), start, "{undone:?}");
		assert_eq!(sandbox.undoable(&folder), Ok(None));
	}

	#[test]
	fn abort_rebase_test_rebase_that_the_app_did_not_see_the_end_of_is_taken_back_all_the_same() {
		// by either of the two ways that git has to rebase, as a terminal can start both
		for way in ["--merge", "--apply"] {
			let sandbox = Sandbox::new();
			let folder = sandbox.with_a_topic_in_conflict("killed");
			let start = sandbox.snapshot(&folder);
			// the entry is written, git stops at the conflict, and the app is gone before it wrote down what
			// was left
			let before = smol::block_on(sandbox.open(&folder).checked_out()).expect("a state");
			let title = String::from("Rebase onto main");
			Journal::new(&folder.join(".git")).begin(Kind::Moved, title.clone(), before).expect("written");
			let rebase = Invocation::git(Effect::Writes, &folder, &["rebase", way, "main"]);
			assert!(!sandbox.run(rebase).succeeded(), "{way}");
			let waiting = sandbox.snapshot(&folder);
			assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Err(GitError::UndoInterrupted(title)), "{way}");
			assert_eq!(sandbox.snapshot(&folder), waiting, "{way}");
			assert_eq!(sandbox.apply(&folder, Action::Abort(sandbox.waiting(&folder))), Ok(Done::Quietly), "{way}");
			assert_eq!(sandbox.snapshot(&folder), start, "{way}");
		}
	}

	#[test]
	fn abort_rebase_test_abort_that_was_cut_off_among_the_files_is_not_said_to_have_never_happened() {
		let sandbox = Sandbox::with_program(
			"case \"$*\" in 'rebase --abort') echo t2 > t2; : > ../dead; exec sleep 20;; esac\nexec git \"$@\"",
		);
		let folder = sandbox.with_a_topic_in_conflict("cut off");
		assert_eq!(sandbox.apply(&folder, Sandbox::rebase_onto("refs/heads/main")), Err(GitError::InConflict));
		let waiting = sandbox.snapshot(&folder);
		let abort = Action::Abort(sandbox.waiting(&folder));
		sandbox.cut_off(&folder, abort);
		assert_ne!(sandbox.snapshot(&folder), waiting);
		assert_eq!(
			sandbox.apply(&folder, Action::Undo(None)),
			Err(GitError::UndoInterrupted(String::from("Abort rebase")))
		);
	}

	#[test]
	fn abort_rebase_test_file_that_is_saved_while_the_abort_gets_ready_stops_it() {
		let sandbox = Sandbox::with_program(
			"[ \"$*\" = 'update-index -q --refresh' ] && [ -e ../saves ] && echo saved > untouched\nexec git \"$@\"",
		);
		let folder = sandbox.with_a_topic_in_conflict("saved meanwhile");
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		sandbox.commit(&folder, "untouched", "1\n");
		sandbox.git(&folder, &["checkout", "--quiet", "topic"]);
		sandbox.stops(&folder, &["rebase", "main"]);
		let abort = Action::Abort(sandbox.waiting(&folder));
		fs::write(sandbox.root().join("saves"), "").expect("written");
		assert_eq!(sandbox.apply(&folder, abort), Err(GitError::ChangedSince));
		let saved = fs::read_to_string(folder.join("untouched"));
		assert_eq!(saved.expect("readable"), "saved\n");
		// the next question names the file, and a yes to that one goes through
		fs::remove_file(sandbox.root().join("saves")).expect("removed");
		let shown = sandbox.waiting(&folder);
		assert!(shown.lost.contains(&PathBuf::from("untouched")), "{shown:?}");
		assert_eq!(sandbox.apply(&folder, Action::Abort(shown)), Ok(Done::Quietly));
	}

	#[test]
	fn abort_test_rebase_that_was_ended_outside_takes_nothing_back_whatever_waits_now() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_a_topic_in_conflict("no rebase");
		let clean = sandbox.snapshot(&folder);
		sandbox.stops(&folder, &["rebase", "main"]);
		let shown = sandbox.waiting(&folder);
		sandbox.git(&folder, &["rebase", "--abort"]);
		let abort = || sandbox.apply(&folder, Action::Abort(shown.clone()));
		let is_over = || Err(GitError::NoLongerInProgress);
		assert_eq!(abort(), is_over());
		assert_eq!(sandbox.snapshot(&folder), clean);
		// a merge that waits is no rebase
		let merge = Invocation::git(Effect::Writes, &folder, &["merge", "main"]);
		assert!(!sandbox.run(merge).succeeded());
		let merging = sandbox.snapshot(&folder);
		assert_eq!(abort(), is_over());
		assert_eq!(sandbox.snapshot(&folder), merging);
		assert!(folder.join(".git/MERGE_HEAD").exists());
		// nor is a patch that git stopped at, which it keeps in a folder that one of its ways to rebase has too
		sandbox.git(&folder, &["merge", "--abort"]);
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		let patch = sandbox.git(&folder, &["format-patch", "--stdout", "-1", "topic~1"]);
		let apply = Invocation::git(Effect::Writes, &folder, &["am"]).input(patch.output);
		assert!(!sandbox.run(apply).succeeded());
		let applying = sandbox.snapshot(&folder);
		assert_eq!(abort(), is_over());
		assert_eq!(sandbox.snapshot(&folder), applying);
		assert!(folder.join(".git/rebase-apply").exists());
	}

	#[test]
	fn abort_rebase_test_file_of_mine_that_stands_where_a_file_comes_back_goes_only_where_it_is_named() {
		for ignored in [true, false] {
			let sandbox = Sandbox::new();
			let folder = sandbox.with_a_topic_in_conflict("comes back");
			let start = sandbox.snapshot(&folder);
			assert_eq!(sandbox.apply(&folder, Sandbox::rebase_onto("refs/heads/main")), Err(GitError::InConflict));
			// the rebase stopped at my first commit, so the file of the second one is not there, and i put one of
			// my own in its place
			if ignored {
				Sandbox::ignoring(&folder, "t2\n");
			}
			fs::write(folder.join("t2"), b"nowhere else\n").expect("the file is written");
			let waiting = sandbox.snapshot(&folder);
			let shown = sandbox.waiting(&folder);
			if ignored {
				// git overwrites it without a word, so the question names it
				assert_eq!(shown.lost, [Path::new("t2")]);
				let aborted = sandbox.apply(&folder, Action::Abort(shown));
				assert_eq!(aborted, Ok(Done::Quietly));
				assert_eq!(sandbox.snapshot(&folder), start);
				continue;
			}
			assert_eq!(shown.lost, Vec::<PathBuf>::new());
			let refused = sandbox.apply(&folder, Action::Abort(shown));
			assert_eq!(fs::read(folder.join("t2")).expect("still there"), b"nowhere else\n", "{refused:?}");
			assert!(matches!(refused, Err(GitError::Refused(_))), "{refused:?}");
			assert_eq!(sandbox.snapshot(&folder), waiting);
			assert!(Sandbox::rebase_waits_in(&folder));
			// and once the file is out of the way, the way out is open again
			fs::remove_file(folder.join("t2")).expect("removed");
			assert_eq!(sandbox.apply(&folder, Action::Abort(sandbox.waiting(&folder))), Ok(Done::Quietly));
		}
	}

	#[test]
	fn abort_rebase_test_ignored_file_that_is_named_goes_in_whatever_letters_this_disk_has_it() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_a_topic_in_conflict("letters");
		let start = sandbox.snapshot(&folder);
		assert_eq!(sandbox.apply(&folder, Sandbox::rebase_onto("refs/heads/main")), Err(GitError::InConflict));
		Sandbox::ignoring(&folder, "T2\n");
		fs::write(folder.join("T2"), b"nowhere else\n").expect("the file is written");
		let shown = sandbox.waiting(&folder);
		assert_eq!(shown.lost, [Path::new("t2")]);
		assert_eq!(sandbox.apply(&folder, Action::Abort(shown)), Ok(Done::Quietly));
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn abort_rebase_test_ignored_file_that_is_named_goes_in_whatever_signs_this_disk_takes_for_the_same() {
		// a letter with an accent in lower and in upper case, one that the disk has as two signs, and a sharp s
		for (theirs, mine) in [("\u{fc}ber", "\u{dc}ber"), ("caf\u{e9}", "cafe\u{301}"), ("stra\u{df}e", "STRASSE")] {
			let sandbox = Sandbox::new();
			let folder = sandbox.with_a_topic_in_conflict("signs");
			sandbox.adds(&folder, theirs);
			let start = sandbox.snapshot(&folder);
			assert_eq!(sandbox.apply(&folder, Sandbox::rebase_onto("refs/heads/main")), Err(GitError::InConflict));
			Sandbox::ignoring(&folder, &format!("{mine}\n{theirs}\n"));
			fs::write(folder.join(mine), b"nowhere else\n").expect("the file is written");
			let shown = sandbox.waiting(&folder);
			assert_eq!(shown.lost, [Path::new(theirs)]);
			// the question named it and i said yes
			assert_eq!(sandbox.apply(&folder, Action::Abort(shown)), Ok(Done::Quietly), "{mine}");
			assert_eq!(sandbox.snapshot(&folder), start, "{mine}");
		}
	}

	#[test]
	fn abort_rebase_test_file_behind_a_link_in_the_place_of_a_named_folder_is_not_named_with_it() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("behind a link");
		for name in ["one", "two"] {
			fs::create_dir(folder.join(name)).expect("a new folder");
			fs::write(folder.join(name).join("inside"), b"1\n").expect("the file is written");
		}
		sandbox.commit(&folder, "file", "1\n");
		sandbox.grows_a_topic_in_conflict(&folder);
		// git writes this one on the way back
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		sandbox.commit(&folder, "two/inside", "2\n");
		sandbox.git(&folder, &["checkout", "--quiet", "topic"]);
		sandbox.hides_bytes_in(&folder);
		assert_eq!(sandbox.apply(&folder, Sandbox::rebase_onto("refs/heads/main")), Err(GitError::InConflict));
		let hidden = b"2\noutput of a long night\n";
		fs::write(folder.join("two/inside"), hidden).expect("the file is written");
		fs::remove_dir_all(folder.join("one")).expect("removed");
		symlink("two", folder.join("one")).expect("a link");
		let waiting = sandbox.snapshot(&folder);
		let shown = sandbox.waiting(&folder);
		assert_eq!(shown.lost, [Path::new("one"), Path::new("one/inside")]);
		let refused = sandbox.apply(&folder, Action::Abort(shown));
		assert_eq!(fs::read(folder.join("two/inside")).expect("still there"), hidden, "{refused:?}");
		assert_eq!(refused, Err(GitError::HiddenInTheWay(PathBuf::from("two/inside"))));
		assert_eq!(sandbox.snapshot(&folder), waiting);
		assert!(Sandbox::rebase_waits_in(&folder));
	}

	#[test]
	fn lost_commits_test_names_a_solved_conflict_and_not_what_a_rebase_only_made_anew() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("made", &[("file", b"1\n")]);
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "topic"]);
		sandbox.adds(&folder, "clean");
		sandbox.commit(&folder, "file", "topic\n");
		sandbox.commit(&folder, "file", "topic again\n");
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		sandbox.commit(&folder, "file", "main\n");
		sandbox.git(&folder, &["checkout", "--quiet", "topic"]);
		let made = || sandbox.lost_commits(&folder);
		let rebase = Action::Rebase(OsString::from("refs/heads/main"), Risk::NeverPushed);
		assert_eq!(sandbox.apply(&folder, rebase), Err(GitError::InConflict));
		// the first commit went through as it was, and is still on the branch
		assert_eq!(made(), [""; 0]);
		sandbox.commit(&folder, "file", "solved\n");
		let solved = [sandbox.text(&folder, &["rev-parse", "HEAD"])];
		assert_eq!(made(), solved);
		// and it is still named at the next stop
		let go_on = Invocation::git(Effect::Writes, &folder, &["rebase", "--continue"]);
		assert!(!sandbox.run(go_on).succeeded());
		assert!(Sandbox::rebase_waits_in(&folder));
		assert_eq!(made(), solved);
	}

	#[test]
	fn abort_rebase_test_change_of_mine_beside_the_conflict_is_named_and_goes_after_the_yes() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_a_topic_in_conflict("beside");
		// two files that the other branch has, so that they are there while the rebase waits
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		sandbox.adds(&folder, "kept");
		sandbox.adds(&folder, "given up");
		sandbox.git(&folder, &["checkout", "--quiet", "topic"]);
		let start = sandbox.snapshot(&folder);
		let stops = || {
			assert_eq!(sandbox.apply(&folder, Sandbox::rebase_onto("refs/heads/main")), Err(GitError::InConflict));
		};
		stops();
		// work on something else, which has nothing to do with the conflict
		fs::write(folder.join("kept"), b"work of mine\n").expect("the file is written");
		let shown = sandbox.waiting(&folder);
		assert_eq!(shown.lost, [Path::new("kept")]);
		assert_eq!(sandbox.apply(&folder, Action::Abort(shown)), Ok(Done::Quietly));
		assert_eq!(sandbox.snapshot(&folder), start);
		// a file that was only written anew, at another time than git knows it by, is no change and not named, and one
		// that i removed comes back
		stops();
		let another_time = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000);
		let kept = File::options().write(true).open(folder.join("kept"));
		kept.and_then(|kept| kept.set_modified(another_time)).expect("a time that can be set");
		fs::write(folder.join("file"), b"solved\n").expect("the file is written");
		fs::remove_file(folder.join("given up")).expect("removed");
		let shown = sandbox.waiting(&folder);
		assert_eq!(shown.lost, [Path::new("given up")]);
		assert_eq!(sandbox.apply(&folder, Action::Abort(shown)), Ok(Done::Quietly));
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn abort_rebase_test_folder_of_mine_that_stands_where_a_file_is_gone_goes_with_all_that_is_named() {
		for ignored in [false, true] {
			let sandbox = Sandbox::new();
			let folder = sandbox.waits_beside_what_both_branches_have("folder for a file");
			// the old branch has the file too, so git clears the folder away to put the file back
			fs::remove_file(folder.join("kept")).expect("removed");
			fs::create_dir(folder.join("kept")).expect("a new folder");
			if ignored {
				Sandbox::ignoring(&folder, "notes\n");
			}
			fs::write(folder.join("kept/notes"), b"nowhere else\n").expect("the file is written");
			let shown = sandbox.waiting(&folder);
			assert_eq!(shown.lost, [Path::new("kept"), Path::new("kept/notes")], "ignored {ignored}");
			assert_eq!(sandbox.apply(&folder, Action::Abort(shown)), Ok(Done::Quietly), "ignored {ignored}");
			assert_eq!(fs::read(folder.join("kept")).ok(), Some(b"kept\n".to_vec()), "ignored {ignored}");
		}
	}

	#[test]
	fn abort_rebase_test_repository_of_mine_that_stands_where_a_file_is_gone_is_never_cleared_away() {
		let sandbox = Sandbox::new();
		let folder = sandbox.waits_beside_what_both_branches_have("repository for a file");
		let kept = folder.join("kept");
		fs::remove_file(&kept).expect("removed");
		sandbox.works_in_a_repository_of_its_own(&kept);
		let waiting = sandbox.snapshot(&folder);
		let refused = sandbox.apply(&folder, Action::Abort(sandbox.waiting(&folder)));
		assert!(kept.join(".git").is_dir(), "{refused:?}");
		assert_eq!(refused, Err(GitError::UntrackedInTheWay(PathBuf::from("kept/.git"))));
		assert_eq!(sandbox.snapshot(&folder), waiting);
		assert!(Sandbox::rebase_waits_in(&folder));
	}

	#[test]
	fn abort_rebase_test_file_of_mine_that_stands_where_a_folder_is_gone_goes_and_is_named() {
		for ignored in [false, true] {
			let sandbox = Sandbox::new();
			let folder = sandbox.waits_beside_what_both_branches_have("file for a folder");
			// the old branch has the folder too, so git clears the file away to put the folder back
			fs::remove_dir_all(folder.join("folder")).expect("removed");
			if ignored {
				Sandbox::ignoring(&folder, "/folder\n");
			}
			fs::write(folder.join("folder"), b"nowhere else\n").expect("the file is written");
			let shown = sandbox.waiting(&folder);
			assert_eq!(shown.lost, [Path::new("folder"), Path::new("folder/inside")], "ignored {ignored}");
			assert_eq!(sandbox.apply(&folder, Action::Abort(shown)), Ok(Done::Quietly), "ignored {ignored}");
			assert_eq!(fs::read(folder.join("folder/inside")).ok(), Some(b"inside\n".to_vec()), "ignored {ignored}");
		}
	}

	#[test]
	fn abort_rebase_test_bytes_that_git_does_not_see_as_a_change_are_not_written_over() {
		for hidden in Sandbox::HIDDEN.map(|ending| [b"kept", ending].concat()) {
			let sandbox = Sandbox::new();
			let folder = sandbox.with_a_topic_in_conflict("hidden beside");
			// a file that only the other branch has, which is there while the rebase waits and goes on the way back
			sandbox.git(&folder, &["checkout", "--quiet", "main"]);
			sandbox.adds(&folder, "kept");
			sandbox.git(&folder, &["checkout", "--quiet", "topic"]);
			sandbox.hides_bytes_in(&folder);
			let start = sandbox.snapshot(&folder);
			assert_eq!(sandbox.apply(&folder, Sandbox::rebase_onto("refs/heads/main")), Err(GitError::InConflict));
			fs::write(folder.join("kept"), &hidden).expect("the file is written");
			assert_eq!(sandbox.changes_that_git_sees(&folder), "UU file\n");
			let waiting = sandbox.snapshot(&folder);
			assert_eq!(
				sandbox.apply(&folder, Action::Abort(sandbox.waiting(&folder))),
				Err(GitError::HiddenInTheWay(PathBuf::from("kept")))
			);
			assert_eq!(sandbox.snapshot(&folder), waiting);
			assert!(Sandbox::rebase_waits_in(&folder));
			// as git wrote it, the file holds nothing that could be lost
			fs::write(folder.join("kept"), b"kept\n").expect("the file is written");
			assert_eq!(sandbox.apply(&folder, Action::Abort(sandbox.waiting(&folder))), Ok(Done::Quietly));
			assert_eq!(sandbox.snapshot(&folder), start);
			// and a file that the way back does not write keeps what it holds
			let folder = sandbox.waits_beside_what_both_branches_have("left alone");
			sandbox.hides_bytes_in(&folder);
			fs::write(folder.join("kept"), &hidden).expect("the file is written");
			assert_eq!(sandbox.changes_that_git_sees(&folder), "UU file\n");
			assert_eq!(sandbox.apply(&folder, Action::Abort(sandbox.waiting(&folder))), Ok(Done::Quietly));
			assert_eq!(fs::read(folder.join("kept")).ok(), Some(hidden));
		}
	}

	#[test]
	fn abort_rebase_test_work_of_mine_that_is_staged_beside_the_conflict_is_named_and_goes() {
		// a file that is new, a change to a file that is there, and both
		for staged in [&["brand new"][..], &["kept"], &["brand new", "kept"]] {
			let sandbox = Sandbox::new();
			let folder = sandbox.with_a_topic_in_conflict("staged beside");
			sandbox.git(&folder, &["checkout", "--quiet", "main"]);
			sandbox.adds(&folder, "kept");
			sandbox.git(&folder, &["checkout", "--quiet", "topic"]);
			let start = sandbox.snapshot(&folder);
			assert_eq!(sandbox.apply(&folder, Sandbox::rebase_onto("refs/heads/main")), Err(GitError::InConflict));
			for file in staged {
				fs::write(folder.join(file), b"work of mine\n").expect("the file is written");
				sandbox.git(&folder, &["add", file]);
			}
			let shown = sandbox.waiting(&folder);
			assert_eq!(shown.lost, Vec::from_iter(staged.iter().map(PathBuf::from)));
			assert_eq!(sandbox.apply(&folder, Action::Abort(shown)), Ok(Done::Quietly), "{staged:?}");
			assert_eq!(sandbox.snapshot(&folder), start, "{staged:?}");
		}
	}

	#[test]
	fn abort_rebase_test_what_the_rebase_staged_itself_and_a_conflict_that_was_solved_go_with_it() {
		// by either of the two ways that git has to rebase, as a terminal can start both
		for way in ["--merge", "--apply"] {
			let sandbox = Sandbox::new();
			let folder = sandbox.committed("staged by git", &[("file", b"1\n"), ("beside", b"b\n")]);
			// my commit changes two files, of which the other branch changed one and gave the other a new name
			sandbox.git(&folder, &["checkout", "--quiet", "-b", "topic"]);
			fs::write(folder.join("beside"), b"topic\n").expect("the file is written");
			sandbox.commit(&folder, "file", "topic\n");
			sandbox.git(&folder, &["checkout", "--quiet", "main"]);
			sandbox.git(&folder, &["mv", "beside", "moved"]);
			sandbox.commit(&folder, "file", "main\n");
			sandbox.git(&folder, &["checkout", "--quiet", "topic"]);
			let start = sandbox.snapshot(&folder);
			let rebase = Invocation::git(Effect::Writes, &folder, &["rebase", way, "main"]);
			assert!(!sandbox.run(rebase).succeeded(), "{way}");
			// git staged the change that fits by itself, under the name that the other branch gave the file
			assert_eq!(sandbox.staged(&folder, "moved"), b"topic\n", "{way}");
			fs::write(folder.join("file"), b"solved\n").expect("the file is written");
			sandbox.git(&folder, &["add", "file"]);
			assert_eq!(sandbox.apply(&folder, Action::Abort(sandbox.waiting(&folder))), Ok(Done::Quietly), "{way}");
			assert_eq!(sandbox.snapshot(&folder), start, "{way}");
		}
	}

	#[test]
	fn abort_rebase_test_first_commit_of_a_history_that_stopped_is_taken_back_too() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("no parent", &[("file", b"1\n")]);
		// a history of its own, whose one commit has no commit before it to compare it with
		sandbox.git(&folder, &["checkout", "--quiet", "--orphan", "fresh"]);
		fs::write(folder.join("beside"), b"fresh\n").expect("the file is written");
		sandbox.commit(&folder, "file", "fresh\n");
		let start = sandbox.snapshot(&folder);
		let rebase = ["rebase", "--root", "--onto", "main"];
		let rebase = Invocation::git(Effect::Writes, &folder, &rebase);
		assert!(!sandbox.run(rebase).succeeded());
		assert_eq!(sandbox.staged(&folder, "beside"), b"fresh\n");
		assert_eq!(sandbox.apply(&folder, Action::Abort(sandbox.waiting(&folder))), Ok(Done::Quietly));
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn abort_rebase_test_branch_named_like_the_mark_of_the_commit_that_stopped_is_no_such_mark() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_a_topic("planted");
		// a branch under the name that git gives the commit at which a rebase stops, whose commit brings a file
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "REBASE_HEAD", "main"]);
		sandbox.commit(&folder, "brand new", "work of mine\n");
		sandbox.git(&folder, &["checkout", "--quiet", "topic"]);
		// every commit is made anew, and the rebase waits at its end, where no commit stopped it
		Sandbox::with_hook(
			&folder,
			"reference-transaction",
			"[ \"$1\" = prepared ] || exit 0\nwhile read old new name; do\n\tif [ \"$name\" = refs/heads/topic ] && [ \"$new\" != \"$(git rev-parse refs/heads/topic)\" ]; then\n\t\texit 1\n\tfi\ndone\nexit 0",
		);
		let stopped = sandbox.apply(&folder, Sandbox::rebase_onto("refs/heads/main"));
		assert!(matches!(stopped, Err(GitError::RebaseStopped(_))), "{stopped:?}");
		// a file of mine that holds what the commit of that branch would bring
		fs::write(folder.join("brand new"), b"work of mine\n").expect("the file is written");
		sandbox.git(&folder, &["add", "brand new"]);
		let shown = sandbox.waiting(&folder);
		assert_eq!(shown.lost, [Path::new("brand new")]);
		assert_eq!(sandbox.apply(&folder, Action::Abort(shown)), Ok(Done::Quietly));
		assert!(!folder.join("brand new").exists());
	}

	#[test]
	fn abort_rebase_test_submodule_that_moved_on_while_the_rebase_waits_is_in_the_way_of_nothing() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("outer", &[("file", b"1\n")]);
		let inner = folder.join("inner");
		fs::create_dir(&inner).expect("a new folder");
		sandbox.git(&inner, &["init", "--quiet", "--initial-branch=main"]);
		sandbox.commit(&inner, "file", "first\n");
		sandbox.commit(&folder, "beside", "with a submodule\n");
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "topic"]);
		sandbox.commit(&folder, "file", "topic\n");
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		sandbox.commit(&folder, "file", "main\n");
		sandbox.git(&folder, &["checkout", "--quiet", "topic"]);
		let old = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		assert_eq!(sandbox.apply(&folder, Sandbox::rebase_onto("refs/heads/main")), Err(GitError::InConflict));
		// a commit in the submodule, whose folder git leaves alone when it puts the outer files back
		sandbox.commit(&inner, "file", "second\n");
		let moved_on = sandbox.text(&inner, &["rev-parse", "HEAD"]);
		assert_eq!(sandbox.apply(&folder, Action::Abort(sandbox.waiting(&folder))), Ok(Done::Quietly));
		assert_eq!(sandbox.text(&inner, &["rev-parse", "HEAD"]), moved_on);
		assert_eq!(fs::read(inner.join("file")).expect("still there"), b"second\n");
		assert_eq!(sandbox.text(&folder, &["symbolic-ref", "HEAD"]), "refs/heads/topic");
		assert_eq!(sandbox.text(&folder, &["rev-parse", "HEAD"]), old);
	}

	#[test]
	fn abort_rebase_test_submodule_that_is_in_conflict_itself_is_in_the_way_of_nothing() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("outer", &[("file", b"1\n")]);
		let inner = folder.join("inner");
		fs::create_dir(&inner).expect("a new folder");
		sandbox.git(&inner, &["init", "--quiet", "--initial-branch=main"]);
		sandbox.commit(&inner, "file", "first\n");
		sandbox.commit(&folder, "beside", "with a submodule\n");
		// both branches moved the submodule on, each to a commit of its own
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "topic"]);
		sandbox.commit(&inner, "file", "topic\n");
		sandbox.commit(&folder, "t1", "t1\n");
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		sandbox.git(&inner, &["checkout", "--quiet", "--detach", "HEAD~1"]);
		sandbox.commit(&inner, "file", "main\n");
		sandbox.commit(&folder, "m", "m\n");
		sandbox.git(&folder, &["checkout", "--quiet", "topic"]);
		sandbox.git(&inner, &["checkout", "--quiet", "main"]);
		let start = sandbox.snapshot(&folder);
		assert_eq!(sandbox.apply(&folder, Sandbox::rebase_onto("refs/heads/main")), Err(GitError::InConflict));
		assert_eq!(sandbox.changes_that_git_sees(&folder), "UU inner\nA  t1\n");
		// git leaves the folder of a submodule alone when it puts the outer files back
		assert_eq!(sandbox.apply(&folder, Action::Abort(sandbox.waiting(&folder))), Ok(Done::Quietly));
		assert!(inner.join(".git").is_dir());
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn abort_rebase_test_submodule_that_was_filled_while_the_rebase_waits_is_not_cleared_away_for_a_file() {
		// the branch from before has a file at the name of the submodule, which git would put back, a file at
		// the name of one that the submodule holds, or nothing
		for had in [Some("inner"), Some("inner/notes"), None] {
			let sandbox = Sandbox::new();
			let folder = sandbox.committed("outer", &[("file", b"1\n")]);
			let inner = folder.join("inner");
			if let Some(file) = had {
				let above = folder.join(file);
				fs::create_dir_all(above.parent().expect("a folder")).expect("a folder");
				sandbox.adds(&folder, file);
			}
			sandbox.git(&folder, &["checkout", "--quiet", "-b", "topic"]);
			sandbox.commit(&folder, "file", "topic\n");
			sandbox.git(&folder, &["checkout", "--quiet", "main"]);
			// the other branch has a submodule at that name, whose folder is not there while mine is checked out
			// taken out of the index first, or git would take the new folder for the one it has files of
			if had.is_some() {
				sandbox.git(&folder, &["rm", "--quiet", "-r", "inner"]);
			}
			fs::create_dir(&inner).expect("a new folder");
			sandbox.git(&inner, &["init", "--quiet", "--initial-branch=main"]);
			sandbox.commit(&inner, "file", "first\n");
			sandbox.commit(&folder, "file", "main\n");
			fs::remove_dir_all(&inner).expect("removed");
			sandbox.git(&folder, &["checkout", "--quiet", "topic"]);
			assert_eq!(
				sandbox.apply(&folder, Sandbox::rebase_onto("refs/heads/main")),
				Err(GitError::InConflict),
				"had {had:?}"
			);
			// the rebase stopped on top of the other branch, where i fill the submodule and work in it
			sandbox.works_in_a_repository_of_its_own(&inner);
			let commit = sandbox.text(&inner, &["rev-parse", "HEAD"]);
			let waiting = sandbox.snapshot(&folder);
			let answered = sandbox.apply(&folder, Action::Abort(sandbox.waiting(&folder)));
			assert!(inner.join(".git").is_dir(), "had {had:?}: {answered:?}");
			assert_eq!(fs::read(inner.join("file")).ok(), Some(b"work of mine\n".to_vec()), "had {had:?}");
			assert_eq!(fs::read(inner.join("notes")).ok(), Some(b"nowhere else\n".to_vec()), "had {had:?}: {answered:?}");
			assert_eq!(sandbox.text(&inner, &["rev-parse", "HEAD"]), commit, "had {had:?}");
			match had {
				Some("inner") => assert_eq!(answered, Err(GitError::UntrackedInTheWay(PathBuf::from("inner/.git")))),
				// git refuses by itself to write over a file that it doesn't know
				Some(_) => assert!(matches!(answered, Err(GitError::Refused(_))), "{answered:?}"),
				// where nothing comes back at that name, git leaves the folder alone
				None => {
					assert_eq!(answered, Ok(Done::Quietly));
					assert_eq!(sandbox.text(&folder, &["symbolic-ref", "HEAD"]), "refs/heads/topic");
					assert!(!Sandbox::rebase_waits_in(&folder));
				}
			}
			if had.is_some() {
				assert_eq!(sandbox.snapshot(&folder), waiting, "had {had:?}");
				assert!(Sandbox::rebase_waits_in(&folder), "had {had:?}");
			}
		}
	}

	#[test]
	fn abort_rebase_test_ignored_folder_of_mine_in_the_place_of_a_file_in_conflict_goes_unless_it_is_a_repository() {
		// a folder with a repository of its own, and one with nothing but a file
		for is_a_repository in [true, false] {
			let sandbox = Sandbox::new();
			let folder = sandbox.committed("outer", &[("file", b"1\n"), ("inner", b"1\n")]);
			// my commit changes a file that the other branch has no more
			sandbox.git(&folder, &["checkout", "--quiet", "-b", "topic"]);
			sandbox.commit(&folder, "inner", "topic\n");
			sandbox.git(&folder, &["checkout", "--quiet", "main"]);
			sandbox.git(&folder, &["rm", "--quiet", "inner"]);
			sandbox.git(&folder, &["commit", "--quiet", "--message=gone"]);
			sandbox.git(&folder, &["checkout", "--quiet", "topic"]);
			let start = sandbox.snapshot(&folder);
			assert_eq!(sandbox.apply(&folder, Sandbox::rebase_onto("refs/heads/main")), Err(GitError::InConflict));
			assert_eq!(sandbox.changes_that_git_sees(&folder), "DU inner\n");
			// what the file became is a folder, which i put in its place and which git is told to leave alone
			let inner = folder.join("inner");
			fs::remove_file(&inner).expect("removed");
			Sandbox::ignoring(&folder, "/inner\n");
			if !is_a_repository {
				fs::create_dir(&inner).expect("a new folder");
				fs::write(inner.join("notes"), b"nowhere else\n").expect("the file is written");
				let shown = sandbox.waiting(&folder);
				assert_eq!(shown.lost, [Path::new("inner/notes")]);
				let aborted = sandbox.apply(&folder, Action::Abort(shown));
				assert_eq!(aborted, Ok(Done::Quietly));
				assert_eq!(sandbox.snapshot(&folder), start);
				continue;
			}
			sandbox.works_in_a_repository_of_its_own(&inner);
			let waiting = sandbox.snapshot(&folder);
			let refused = sandbox.apply(&folder, Action::Abort(sandbox.waiting(&folder)));
			assert!(inner.join(".git").is_dir(), "{refused:?}");
			assert_eq!(refused, Err(GitError::UntrackedInTheWay(PathBuf::from("inner/.git"))));
			assert_eq!(sandbox.snapshot(&folder), waiting);
			assert!(Sandbox::rebase_waits_in(&folder));
		}
	}

	#[test]
	fn abort_rebase_test_repository_of_its_own_at_a_name_in_conflict_that_the_old_branch_lacks_stays() {
		for ignored in [true, false] {
			let sandbox = Sandbox::new();
			let folder = sandbox.committed("outer", &[("file", b"1\n"), ("inner", b"1\n")]);
			// my first commit changes a file that the other branch changed too, and my second one takes it away
			sandbox.git(&folder, &["checkout", "--quiet", "-b", "topic"]);
			sandbox.commit(&folder, "inner", "topic\n");
			sandbox.git(&folder, &["rm", "--quiet", "inner"]);
			sandbox.git(&folder, &["commit", "--quiet", "--message=gone"]);
			sandbox.git(&folder, &["checkout", "--quiet", "main"]);
			sandbox.commit(&folder, "inner", "main\n");
			sandbox.git(&folder, &["checkout", "--quiet", "topic"]);
			let old = sandbox.text(&folder, &["rev-parse", "HEAD"]);
			assert_eq!(sandbox.apply(&folder, Sandbox::rebase_onto("refs/heads/main")), Err(GitError::InConflict));
			assert_eq!(sandbox.changes_that_git_sees(&folder), "UU inner\n");
			// a repository of its own in the place of the file, where git's way back has nothing to write
			let inner = folder.join("inner");
			fs::remove_file(&inner).expect("removed");
			sandbox.works_in_a_repository_of_its_own(&inner);
			if ignored {
				Sandbox::ignoring(&folder, "/inner\n");
			}
			let answered = sandbox.apply(&folder, Action::Abort(sandbox.waiting(&folder)));
			assert!(inner.join(".git").is_dir(), "ignored {ignored}: {answered:?}");
			assert_eq!(fs::read(inner.join("notes")).ok(), Some(b"nowhere else\n".to_vec()), "ignored {ignored}");
			if ignored {
				// git leaves alone what it is told not to look at
				assert_eq!(answered, Ok(Done::Quietly));
				assert_eq!(sandbox.text(&folder, &["rev-parse", "HEAD"]), old);
			} else {
				// and refuses in its own words to clear away what it does not know
				assert!(matches!(answered, Err(GitError::Refused(_))), "{answered:?}");
				assert!(Sandbox::rebase_waits_in(&folder));
			}
		}
	}

	#[test]
	fn rebase_risk_test_commits_that_a_remote_branch_holds_make_a_branch_a_pushed_one() {
		let sandbox = Sandbox::new();
		let (folder, elsewhere) = sandbox.with_remote("risk");
		// a branch of mine that follows the remote's main branch, as git sets it up, and was never pushed itself
		sandbox.git(&folder, &["checkout", "--quiet", "--track", "-b", "topic", "origin/main"]);
		sandbox.adds(&folder, "t1");
		sandbox.pushed_from(&elsewhere, "file", "theirs\n");
		sandbox.git(&folder, &["fetch", "--quiet"]);
		let onto = "refs/remotes/origin/main";
		assert_eq!(sandbox.rebase_risk(&folder, onto), Ok(Risk::NeverPushed));
		// pushed under another name, and then one more commit that is only here
		sandbox.git(&folder, &["push", "--quiet", "origin", "topic:shared"]);
		sandbox.adds(&folder, "t2");
		assert_eq!(sandbox.rebase_risk(&folder, onto), Ok(Risk::Pushed));
		// somebody else added to it, so the remote branch is at a commit that is none of mine
		sandbox.git(&elsewhere, &["fetch", "--quiet"]);
		sandbox.git(&elsewhere, &["checkout", "--quiet", "shared"]);
		sandbox.pushed_from(&elsewhere, "theirs", "theirs\n");
		sandbox.git(&folder, &["fetch", "--quiet"]);
		assert_eq!(sandbox.rebase_risk(&folder, onto), Ok(Risk::Pushed));
		// the same commits without a branch
		sandbox.git(&folder, &["checkout", "--quiet", "--detach"]);
		assert_eq!(sandbox.rebase_risk(&folder, onto), Ok(Risk::Pushed));
		// main itself where it only has to move forward, which makes no commit anew
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		assert_eq!(sandbox.rebase_risk(&folder, onto), Ok(Risk::NeverPushed));
		// and with a commit of its own, which nobody else has
		sandbox.adds(&folder, "mine");
		assert_eq!(sandbox.rebase_risk(&folder, onto), Ok(Risk::Main));
		// and nothing at all where no commit is made anew
		assert_eq!(sandbox.rebase_risk(&folder, "refs/heads/main"), Ok(Risk::NeverPushed));
	}

	#[test]
	fn rebase_risk_test_names_of_main_branches_and_names_that_only_look_like_them() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_a_topic("names");
		let mut risks = Vec::new();
		// git sees main in any letters as one name on this disk, so main itself has to be out of the way
		sandbox.git(&folder, &["branch", "base", "main"]);
		sandbox.git(&folder, &["branch", "--delete", "--force", "main"]);
		for name in ["Main", "maintenance", "master", "remain", "trunk"] {
			sandbox.git(&folder, &["branch", "--move", name]);
			risks.push(sandbox.rebase_risk(&folder, "refs/heads/base"));
		}
		assert_eq!(
			risks,
			[Ok(Risk::Main), Ok(Risk::NeverPushed), Ok(Risk::NeverPushed), Ok(Risk::NeverPushed), Ok(Risk::NeverPushed)]
		);
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "main", "base"]);
		assert_eq!(sandbox.rebase_risk(&folder, "refs/heads/trunk"), Ok(Risk::Main));
		// built on the other one already, no commit of it is made anew
		assert_eq!(sandbox.rebase_risk(&folder, "HEAD~1"), Ok(Risk::NeverPushed));
	}

	#[test]
	fn rebase_risk_test_default_branch_of_a_remote_whose_name_has_a_slash() {
		let sandbox = Sandbox::new();
		let remote = sandbox.root().join("fork.git");
		fs::create_dir(&remote).expect("a new folder");
		sandbox.git(&remote, &["init", "--quiet", "--bare", "--initial-branch=trunk"]);
		let folder = sandbox.with_a_topic("default");
		sandbox.git(&folder, &["remote", "add", "team/fork", "../fork.git"]);
		sandbox.git(&folder, &["branch", "--move", "trunk"]);
		let risk = || sandbox.rebase_risk(&folder, "refs/heads/main");
		assert_eq!(risk(), Ok(Risk::NeverPushed));
		// the remote has the branch now, and nothing here says which branch is its default, so it can be this one,
		// as it is
		sandbox.git(&folder, &["push", "--quiet", "team/fork", "trunk"]);
		assert_eq!(risk(), Ok(Risk::Main));
		// once the remote names another one, the branch is one that was pushed
		sandbox.git(&folder, &["push", "--quiet", "team/fork", "main:other"]);
		sandbox.git(&folder, &["remote", "set-head", "team/fork", "other"]);
		assert_eq!(risk(), Ok(Risk::Pushed));
		sandbox.git(&folder, &["remote", "set-head", "team/fork", "trunk"]);
		assert_eq!(risk(), Ok(Risk::Main));
		// this disk has one place for a name in upper and in lower case, so the default branch can be checked out
		// in other letters than the remote has it in
		sandbox.git(&folder, &["branch", "--move", "elsewhere"]);
		sandbox.git(&folder, &["branch", "--move", "Trunk"]);
		assert_eq!(risk(), Ok(Risk::Main));
		// the part of the remote's name is no part of the name of its default branch
		sandbox.git(&folder, &["branch", "--move", "fork/trunk"]);
		assert_eq!(risk(), Ok(Risk::Pushed));
		// nor is a folder of a remote branch a remote that names no default
		sandbox.git(&folder, &["branch", "--move", "login"]);
		sandbox.git(&folder, &["push", "--quiet", "team/fork", "login:feature/login"]);
		assert_eq!(risk(), Ok(Risk::Pushed));
		// a pointer that leads nowhere says nothing about the default
		sandbox.git(&folder, &["branch", "--move", "trunk"]);
		sandbox.git(&folder, &["update-ref", "-d", "refs/remotes/team/fork/other"]);
		sandbox.git(&folder, &["symbolic-ref", "refs/remotes/team/fork/HEAD", "refs/remotes/team/fork/other"]);
		assert_eq!(risk(), Ok(Risk::Main));
		// nor does one that is no pointer at all
		sandbox.git(&folder, &["symbolic-ref", "--delete", "refs/remotes/team/fork/HEAD"]);
		sandbox.git(&folder, &["update-ref", "refs/remotes/team/fork/HEAD", "refs/heads/main"]);
		assert_eq!(risk(), Ok(Risk::Main));
	}

	#[test]
	fn rebase_risk_test_master_is_a_main_branch_only_where_a_remote_may_start_from_it() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("old name");
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "master"]);
		sandbox.adds(&folder, "mine");
		sandbox.git(&folder, &["push", "--quiet", "origin", "master"]);
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		sandbox.adds(&folder, "theirs");
		sandbox.git(&folder, &["checkout", "--quiet", "master"]);
		let risk = || sandbox.rebase_risk(&folder, "refs/heads/main");
		assert_eq!(risk(), Ok(Risk::Main), "nothing says what the default is");
		for (default, expected) in [("main", Risk::Pushed), ("master", Risk::Main)] {
			sandbox.git(&folder, &["remote", "set-head", "origin", default]);
			assert_eq!(risk(), Ok(expected), "beside a default {default}");
		}
	}

	#[test]
	fn rebase_risk_test_branch_whose_remote_branch_is_gone_counts_as_pushed() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("gone");
		// as a clone knows it
		sandbox.git(&folder, &["remote", "set-head", "origin", "main"]);
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "topic"]);
		sandbox.adds(&folder, "t1");
		sandbox.git(&folder, &["push", "--quiet", "--set-upstream", "origin", "topic"]);
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		sandbox.adds(&folder, "m");
		sandbox.git(&folder, &["checkout", "--quiet", "topic"]);
		assert_eq!(sandbox.rebase_risk(&folder, "refs/heads/main"), Ok(Risk::Pushed));
		// deleted on the remote, as after a merge there, so no remote branch holds the commit anymore
		sandbox.git(&folder, &["push", "--quiet", "origin", "--delete", "topic"]);
		assert_eq!(sandbox.text(&folder, &["for-each-ref", "refs/remotes/origin/topic"]), "");
		assert_eq!(sandbox.rebase_risk(&folder, "refs/heads/main"), Ok(Risk::Pushed));
		// while a branch that follows nothing and has the same commits was never pushed
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "copy"]);
		assert_eq!(sandbox.rebase_risk(&folder, "refs/heads/main"), Ok(Risk::NeverPushed));
		// nor was one that follows a branch of this repository which is gone
		sandbox.git(&folder, &["branch", "--quiet", "--set-upstream-to=topic"]);
		sandbox.git(&folder, &["branch", "--quiet", "-D", "topic"]);
		assert_eq!(sandbox.rebase_risk(&folder, "refs/heads/main"), Ok(Risk::NeverPushed));
	}

	#[test]
	fn rebase_test_ignored_file_of_mine_comes_back_where_a_rule_of_the_other_branch_solves_the_conflict() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_a_topic_in_conflict("solved by a rule");
		// a commit on the way brings a file that a later one takes away again
		sandbox.adds(&folder, "cache");
		sandbox.git(&folder, &["rm", "--quiet", "cache"]);
		sandbox.git(&folder, &["commit", "--quiet", "--message=cache gone"]);
		// with the rule that only the other branch has, git merges the first commit without a conflict and goes on
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		sandbox.commit(&folder, ".gitattributes", "file merge=union\n");
		sandbox.git(&folder, &["checkout", "--quiet", "topic"]);
		Sandbox::ignoring(&folder, "cache\n");
		fs::write(folder.join("cache"), b"nowhere else\n").expect("the file is written");
		let action = Sandbox::rebase_onto("refs/heads/main");
		sandbox.goes_over_and_back(&folder, action, &["cache"], &[]);
	}

	#[test]
	fn abort_rebase_test_branch_that_moved_on_since_a_forgotten_rebase_keeps_its_commits() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_a_topic_in_conflict("forgotten");
		assert_eq!(sandbox.apply(&folder, Sandbox::rebase_onto("refs/heads/main")), Err(GitError::InConflict));
		// left in a terminal by a checkout of the branch, on which work goes on
		sandbox.git(&folder, &["checkout", "--quiet", "--force", "topic"]);
		sandbox.adds(&folder, "later");
		let later = sandbox.text(&folder, &["rev-parse", "refs/heads/topic"]);
		assert!(Sandbox::rebase_waits_in(&folder));
		let aborted = sandbox.apply(&folder, Action::Abort(sandbox.waiting(&folder)));
		assert_eq!(sandbox.text(&folder, &["rev-parse", "refs/heads/topic"]), later, "{aborted:?}");
	}

	#[test]
	fn abort_rebase_test_commit_made_while_the_rebase_waits_survives_a_cleanup() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_a_topic_in_conflict("solved and committed");
		assert_eq!(sandbox.apply(&folder, Sandbox::rebase_onto("refs/heads/main")), Err(GitError::InConflict));
		sandbox.commit(&folder, "file", "solved with care\n");
		let solved = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		let aborted = sandbox.apply(&folder, Action::Abort(sandbox.waiting(&folder)));
		sandbox.cleans_up(&folder);
		let kept = Invocation::git(Effect::Reads, &folder, &["cat-file", "-e"]).operand(format!("{solved}^{{commit}}"));
		assert!(sandbox.run(kept.expect("a name")).succeeded(), "the commit is gone for good: {aborted:?}");
	}

	#[test]
	fn rebase_test_undo_does_not_write_over_bytes_that_git_does_not_see_as_a_change() {
		for hidden in Sandbox::HIDDEN.map(|ending| [b"2", ending].concat()) {
			let sandbox = Sandbox::new();
			let folder = sandbox.with_a_file_that_main_changed("hidden since");
			sandbox.hides_bytes_in(&folder);
			let rebased = sandbox.apply(&folder, Sandbox::rebase_onto("refs/heads/main"));
			assert!(matches!(rebased, Ok(Done::Rebased(_))), "{rebased:?}");
			fs::write(folder.join("file"), &hidden).expect("the file is written");
			assert_eq!(sandbox.changes_that_git_sees(&folder), "");
			let undone = sandbox.apply(&folder, Action::Undo(None));
			assert_eq!(fs::read(folder.join("file")).ok(), Some(hidden), "{undone:?}");
		}
	}

	#[test]
	fn rebase_test_messages_keep_every_line_whatever_my_settings_say() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_a_topic("messages");
		let message = "Fix the login\n\n#42 has the details";
		let commit =
			Invocation::git(Effect::Writes, &folder, &["commit", "--quiet", "--allow-empty", "--cleanup=verbatim"]);
		assert!(sandbox.run(commit.option("--message", message)).succeeded());
		sandbox.git(&folder, &["config", "commit.cleanup", "strip"]);
		let rebased = sandbox.apply(&folder, Sandbox::rebase_onto("refs/heads/main"));
		assert!(matches!(rebased, Ok(Done::Rebased(_))), "{rebased:?}");
		assert_eq!(sandbox.text(&folder, &["log", "--max-count=1", "--format=%B"]), message);
	}

	#[test]
	fn rebase_test_commit_that_can_not_be_signed_stops_it_and_the_way_out_puts_everything_back() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_a_topic("signing");
		fs::write(sandbox.root().join("home/.gitconfig"), "[commit]\n\tgpgSign = true\n[gpg]\n\tprogram = false\n")
			.expect("the settings are written");
		let start = sandbox.snapshot(&folder);
		let stopped = sandbox.apply(&folder, Sandbox::rebase_onto("refs/heads/main"));
		assert!(matches!(stopped, Err(GitError::RebaseStopped(_))), "{stopped:?}");
		assert_eq!(sandbox.apply(&folder, Action::Abort(sandbox.waiting(&folder))), Ok(Done::Quietly));
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn rebase_risk_test_branch_pushed_from_a_clone_of_a_single_branch_is_not_called_never_pushed() {
		let sandbox = Sandbox::new();
		sandbox.with_remote("single");
		sandbox.git(sandbox.root(), &["clone", "--quiet", "--single-branch", "single.git", "narrow"]);
		let folder = sandbox.root().join("narrow");
		sandbox.grows_a_topic(&folder);
		// git keeps no remote branch for it here, while the settings of the branch say where it was pushed to
		sandbox.git(&folder, &["push", "--quiet", "--set-upstream", "origin", "topic"]);
		assert_eq!(sandbox.text(&folder, &["config", "branch.topic.merge"]), "refs/heads/topic");
		assert_eq!(sandbox.rebase_risk(&folder, "refs/heads/main"), Ok(Risk::Pushed));
	}

	#[test]
	fn abort_rebase_test_files_that_the_rebase_wrote_over_before_it_stopped_come_back() {
		// taken back in the app, and in a terminal with an undo after it
		for in_the_app in [true, false] {
			let sandbox = Sandbox::new();
			let folder = sandbox.with_a_topic_in_conflict("before the conflict");
			sandbox.git(&folder, &["checkout", "--quiet", "main"]);
			sandbox.adds(&folder, "cache");
			sandbox.git(&folder, &["checkout", "--quiet", "topic"]);
			Sandbox::ignoring(&folder, "cache\n");
			fs::write(folder.join("cache"), b"nowhere else\n").expect("the file is written");
			let start = sandbox.snapshot(&folder);
			let rebased = sandbox.apply(&folder, Sandbox::rebase_onto("refs/heads/main"));
			assert_eq!(
				rebased,
				Err(GitError::WroteOver { refusal: Box::new(GitError::InConflict), files: vec![PathBuf::from("cache")] })
			);
			assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Err(GitError::OperationInProgress));
			let undone = if in_the_app {
				sandbox.apply(&folder, Action::Abort(sandbox.waiting(&folder)))
			} else {
				sandbox.git(&folder, &["rebase", "--abort"]);
				sandbox.apply(&folder, Action::Undo(None))
			};
			let says = match in_the_app {
				true => Done::Quietly,
				false => Done::Undone(String::from("Rebase onto main")),
			};
			assert_eq!(undone, Ok(says));
			assert_eq!(sandbox.snapshot(&folder), start, "in the app {in_the_app}");
			assert_eq!(sandbox.undoable(&folder), Ok(None));
		}
	}

	#[test]
	fn undo_test_rebase_that_went_on_in_a_terminal_says_where_the_old_content_of_a_file_is() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_a_topic_in_conflict("went on");
		// a commit after the one that stops brings the file, and the next one takes it away again
		sandbox.adds(&folder, "cache");
		sandbox.git(&folder, &["rm", "--quiet", "cache"]);
		sandbox.git(&folder, &["commit", "--quiet", "--message=no cache"]);
		Sandbox::ignoring(&folder, "cache\n");
		fs::write(folder.join("cache"), b"nowhere else\n").expect("the file is written");
		let rebased = sandbox.apply(&folder, Sandbox::rebase_onto("refs/heads/main"));
		assert_eq!(rebased, Err(GitError::InConflict));
		assert!(folder.join("cache").exists());
		fs::write(folder.join("file"), b"solved\n").expect("written");
		sandbox.git(&folder, &["add", "file"]);
		sandbox.git(&folder, &["-c", "core.editor=true", "rebase", "--continue"]);
		assert!(!folder.join("cache").exists());
		let undone = sandbox.apply(&folder, Action::Undo(None));
		let Err(GitError::CopiesKept { files, folder: copies, .. }) = undone else { panic!("{undone:?}") };
		assert_eq!(files, [PathBuf::from("cache")]);
		let copy = fs::read(copies.join("0"));
		assert_eq!(copy.ok(), Some(b"nowhere else\n".to_vec()));
	}

	#[test]
	fn abort_rebase_test_merge_that_stopped_while_it_was_made_anew_is_taken_back_too() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("merge anew", &[("file", b"1\n")]);
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "topic"]);
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "side"]);
		sandbox.adds(&folder, "s");
		sandbox.commit(&folder, "file", "side\n");
		sandbox.git(&folder, &["checkout", "--quiet", "topic"]);
		sandbox.commit(&folder, "file", "topic\n");
		let merge = Invocation::git(Effect::Writes, &folder, &["merge", "--quiet", "side"]);
		assert!(!sandbox.run(merge).succeeded());
		sandbox.commit(&folder, "file", "solved\n");
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		sandbox.adds(&folder, "m");
		sandbox.git(&folder, &["checkout", "--quiet", "topic"]);
		let start = sandbox.snapshot(&folder);
		let rebase = ["rebase", "--rebase-merges", "main"];
		let rebase = Invocation::git(Effect::Writes, &folder, &rebase);
		assert!(!sandbox.run(rebase).succeeded());
		assert!(Sandbox::rebase_waits_in(&folder));
		// nothing is here but what the merge itself left
		assert_eq!(sandbox.changes_that_git_sees(&folder), "UU file\nA  s\n");
		assert_eq!(sandbox.apply(&folder, Action::Abort(sandbox.waiting(&folder))), Ok(Done::Quietly));
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn abort_rebase_test_branch_that_was_checked_out_since_a_rebase_without_a_branch_stays_where_it_is() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_a_topic_in_conflict("left for a branch");
		// a rebase of a commit that is checked out without a branch, which has no branch to go back to
		sandbox.git(&folder, &["checkout", "--quiet", "--detach"]);
		assert_eq!(sandbox.apply(&folder, Sandbox::rebase_onto("refs/heads/main")), Err(GitError::InConflict));
		// left in a terminal by a checkout of another branch, on which work goes on
		sandbox.git(&folder, &["checkout", "--quiet", "--force", "main"]);
		sandbox.adds(&folder, "later");
		let left = sandbox.snapshot(&folder);
		assert_eq!(sandbox.apply(&folder, Action::Abort(sandbox.waiting(&folder))), Err(GitError::LeftWhileStopped));
		assert_eq!(sandbox.snapshot(&folder), left);
		assert!(Sandbox::rebase_waits_in(&folder));
		assert_eq!(sandbox.undoable(&folder), Ok(None));
	}

	#[test]
	fn rebase_test_file_in_a_folder_comes_back_from_a_file_that_arrives_under_the_name_of_the_folder_in_capitals() {
		for hidden in Sandbox::HIDDEN.map(|ending| [b"1", ending].concat()) {
			let sandbox = Sandbox::new();
			let folder = sandbox.repository("folder in capitals");
			fs::create_dir(folder.join("deps")).expect("a new folder");
			fs::write(folder.join("deps/file"), b"1\n").expect("the file is written");
			sandbox.commit(&folder, "file", "1\n");
			sandbox.grows_a_topic(&folder);
			// the other branch got a file beside the folder, which this disk keeps in the place of the folder, so
			// git clears the folder away for it, with a file that it takes for unchanged
			sandbox.adds_to_main_unseen(&folder, "DEPS", b"2\n");
			sandbox.hides_bytes_in(&folder);
			fs::write(folder.join("deps/file"), &hidden).expect("the file is written");
			assert_eq!(sandbox.changes_that_git_sees(&folder), "");
			let action = Sandbox::rebase_onto("refs/heads/main");
			// git stops there, because this disk has no place for both of the names
			let abort = ["rebase", "--abort"];
			sandbox.goes_over_and_back(&folder, action, &["deps/file"], &abort);
		}
	}

	#[test]
	fn abort_rebase_test_bytes_that_git_does_not_see_go_only_with_a_file_that_is_named() {
		for hidden in Sandbox::HIDDEN.map(|ending| [b"2", ending].concat()) {
			let sandbox = Sandbox::new();
			let folder = sandbox.committed("staged on the way", &[("file", b"1\n"), ("kept", b"1\n")]);
			// my first commit changes a file beside the one in conflict, and my second one changes it back, so
			// the commit that the rebase stopped on and the one to go back to hold the same of it
			sandbox.git(&folder, &["checkout", "--quiet", "-b", "topic"]);
			fs::write(folder.join("kept"), b"2\n").expect("the file is written");
			sandbox.commit(&folder, "file", "topic\n");
			sandbox.commit(&folder, "kept", "1\n");
			sandbox.git(&folder, &["checkout", "--quiet", "main"]);
			sandbox.commit(&folder, "file", "main\n");
			sandbox.git(&folder, &["checkout", "--quiet", "topic"]);
			sandbox.hides_bytes_in(&folder);
			assert_eq!(sandbox.apply(&folder, Sandbox::rebase_onto("refs/heads/main")), Err(GitError::InConflict));
			// the rebase staged the file as my first commit has it, and git's way back writes it anew
			fs::write(folder.join("kept"), &hidden).expect("the file is written");
			assert_eq!(sandbox.changes_that_git_sees(&folder), "UU file\nM  kept\n");
			let shown = sandbox.waiting(&folder);
			assert_eq!(shown.lost, [Path::new("kept")]);
			assert_eq!(sandbox.apply(&folder, Action::Abort(shown)), Ok(Done::Quietly));
			assert_eq!(fs::read(folder.join("kept")).ok(), Some(b"1\n".to_vec()));
		}
	}

	#[test]
	fn hidden_among_test_file_named_like_a_side_of_the_conflict_is_held_against_its_own_entry() {
		let sandbox = Sandbox::new();
		// behind a colon alone git reads `1:file` as the first side of the conflict in `file`, which is what both
		// branches started from, and here that holds the very bytes that i hide in the other file
		let hidden = b"2\r\noutput of a long night\r\n";
		let folder =
			sandbox.committed("named like a side", &[("file", b"2\noutput of a long night\n"), ("1:file", b"1\n")]);
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "topic"]);
		fs::write(folder.join("1:file"), b"2\n").expect("the file is written");
		sandbox.commit(&folder, "file", "topic\n");
		sandbox.commit(&folder, "1:file", "1\n");
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		sandbox.commit(&folder, "file", "main\n");
		sandbox.git(&folder, &["checkout", "--quiet", "topic"]);
		sandbox.hides_bytes_in(&folder);
		fs::write(folder.join(".git/info/attributes"), "* text eol=crlf filter=strip\n").expect("the rules are written");
		assert_eq!(sandbox.apply(&folder, Sandbox::rebase_onto("refs/heads/main")), Err(GitError::InConflict));
		let file = PathBuf::from("1:file");
		let blob = sandbox.text(&folder, &["rev-parse", ":0:1:file"]);
		let named = [(file.clone(), blob)];
		let found = || smol::block_on(sandbox.open(&folder).hidden_among(None, &named));
		assert_eq!(fs::read(folder.join("1:file")).ok(), Some(b"2\r\n".to_vec()));
		// with the line ends that git wrote, the file holds no more than its own entry
		assert_eq!(found(), Ok(Vec::new()));
		fs::write(folder.join("1:file"), hidden).expect("the file is written");
		assert_eq!(sandbox.changes_that_git_sees(&folder), "M  1:file\nUU file\n");
		assert_eq!(found(), Ok(vec![file]));
	}

	#[test]
	fn rebase_test_undo_that_was_refused_still_holds_the_commits_that_it_would_bring_back() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_a_topic("refused undo");
		let start = sandbox.snapshot(&folder);
		let rebased = sandbox.apply(&folder, Sandbox::rebase_onto("refs/heads/main"));
		assert!(matches!(rebased, Ok(Done::Rebased(_))), "{rebased:?}");
		// a change of mine stands in the way back, which git refuses to write over
		fs::write(folder.join("m"), b"changed since\n").expect("the file is written");
		let refused = sandbox.apply(&folder, Action::Undo(None));
		assert!(matches!(refused, Err(GitError::Refused(_))), "{refused:?}");
		// no branch holds the old commits, and after a cleanup nothing of git's own does either
		fs::write(folder.join("m"), b"m\n").expect("the file is written");
		sandbox.cleans_up(&folder);
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Rebase onto main"))));
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn rebase_test_file_that_git_put_its_own_words_into_is_no_reason_to_refuse_after_a_commit() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("ident", &[(".gitattributes", b"file ident\n"), ("file", b"$Id$\n1\n")]);
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "topic"]);
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		sandbox.adds(&folder, "m");
		sandbox.git(&folder, &["checkout", "--quiet", "topic"]);
		// git writes the name of the blob into the first line, and i edit another line and commit, which leaves
		// the name of the older blob in the file
		fs::remove_file(folder.join("file")).expect("removed");
		sandbox.git(&folder, &["checkout-index", "--all"]);
		let written = fs::read_to_string(folder.join("file")).expect("readable");
		assert!(written.starts_with("$Id: "), "{written}");
		sandbox.commit(&folder, "file", &written.replace("\n1\n", "\n3\n"));
		assert_eq!(sandbox.changes_that_git_sees(&folder), "");
		let start = sandbox.snapshot(&folder);
		let rebased = sandbox.apply(&folder, Sandbox::rebase_onto("refs/heads/main"));
		assert!(matches!(rebased, Ok(Done::Rebased(_))), "{rebased:?}");
		assert_eq!(sandbox.subjects_from_the_tip(&folder), "commit\nm\nstart");
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Rebase onto main"))));
		// the way back writes the file anew, with the name of the blob that it holds now
		let name = sandbox.text(&folder, &["rev-parse", "HEAD:file"]);
		assert_eq!(fs::read_to_string(folder.join("file")).ok(), Some(format!("$Id: {name} $\n3\n")));
		let back = sandbox.snapshot(&folder);
		assert_eq!((back.index, back.head, back.branch), (start.index, start.head, start.branch));
	}

	#[test]
	fn abort_rebase_test_file_that_git_put_aside_for_a_folder_of_its_name_is_no_work_of_mine() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("put aside", &[("inner", b"1\n")]);
		// my commit changes a file that the other branch replaced by a folder of its name
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "topic"]);
		sandbox.commit(&folder, "inner", "topic\n");
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		fs::remove_file(folder.join("inner")).expect("removed");
		fs::create_dir(folder.join("inner")).expect("a new folder");
		sandbox.adds(&folder, "inner/x");
		sandbox.git(&folder, &["checkout", "--quiet", "topic"]);
		let start = sandbox.snapshot(&folder);
		assert_eq!(sandbox.apply(&folder, Sandbox::rebase_onto("refs/heads/main")), Err(GitError::InConflict));
		// git keeps my side of the file under a name that it makes of the commit, and that is all there is
		let left = sandbox.changes_that_git_sees(&folder);
		assert!(left.contains("inner~") && left.lines().count() == 1, "{left}");
		assert_eq!(sandbox.apply(&folder, Action::Abort(sandbox.waiting(&folder))), Ok(Done::Quietly));
		assert_eq!(sandbox.snapshot(&folder), start);
		assert!(!Sandbox::rebase_waits_in(&folder));
	}

	#[test]
	fn abort_rebase_test_file_that_the_rebase_wrote_over_comes_back_after_i_staged_a_solved_conflict() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_a_topic_in_conflict("staged since");
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		sandbox.adds(&folder, "cache");
		sandbox.git(&folder, &["checkout", "--quiet", "topic"]);
		Sandbox::ignoring(&folder, "cache\n");
		fs::write(folder.join("cache"), b"nowhere else\n").expect("the file is written");
		let start = sandbox.snapshot(&folder);
		let rebased = sandbox.apply(&folder, Sandbox::rebase_onto("refs/heads/main"));
		assert!(matches!(rebased, Err(GitError::WroteOver { .. })), "{rebased:?}");
		// i solve the conflict, stage it in the app, and then give the rebase up in the app
		fs::write(folder.join("file"), b"solved\n").expect("the file is written");
		let staged = sandbox.apply(&folder, Action::Stage(vec![PathBuf::from("file")]));
		assert_eq!(staged, Ok(Done::Quietly));
		assert_eq!(sandbox.apply(&folder, Action::Abort(sandbox.waiting(&folder))), Ok(Done::Quietly));
		// it said that the rebase is undone, so all of it has to be
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn abort_rebase_test_ignored_file_that_i_wrote_while_it_waited_does_not_make_the_abort_a_failure() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_a_topic_in_conflict("written while it waited");
		// a commit after the one that stops brings the file, so git never gets to it, and the next takes it away
		sandbox.adds(&folder, "cache");
		sandbox.git(&folder, &["rm", "--quiet", "cache"]);
		sandbox.git(&folder, &["commit", "--quiet", "--message=no cache"]);
		Sandbox::ignoring(&folder, "cache\n");
		fs::write(folder.join("cache"), b"before\n").expect("the file is written");
		let action = Sandbox::rebase_onto("refs/heads/main");
		assert_eq!(sandbox.apply(&folder, action), Err(GitError::InConflict));
		fs::write(folder.join("cache"), b"written while it waited\n").expect("written");
		let aborted = sandbox.apply(&folder, Action::Abort(sandbox.waiting(&folder)));
		assert!(!Sandbox::rebase_waits_in(&folder), "{aborted:?}");
		assert_eq!(fs::read_to_string(folder.join("cache")).ok(), Some(String::from("written while it waited\n")));
		assert_eq!(aborted, Ok(Done::Quietly));
	}

	#[test]
	fn undo_test_ignored_file_that_no_command_wrote_over_does_not_block_the_undo_of_older_actions() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_a_topic_in_conflict("blocked");
		// a commit after the one that stops brings the file, so git never gets to it, and the next takes it away
		sandbox.adds(&folder, "cache");
		sandbox.git(&folder, &["rm", "--quiet", "cache"]);
		sandbox.git(&folder, &["commit", "--quiet", "--message=no cache"]);
		Sandbox::ignoring(&folder, "cache\n");
		fs::write(folder.join("cache"), b"before\n").expect("the file is written");
		let rename = Action::RenameBranch { from: OsString::from("main"), to: OsString::from("trunk") };
		assert_eq!(sandbox.apply(&folder, rename), Ok(Done::Quietly));
		let action = Sandbox::rebase_onto("refs/heads/trunk");
		assert_eq!(sandbox.apply(&folder, action), Err(GitError::InConflict));
		fs::write(folder.join("cache"), b"written while it waited\n").expect("written");
		sandbox.git(&folder, &["rebase", "--abort"]);
		// the first undo may say that the rebase is nothing to take back anymore
		let first = sandbox.apply(&folder, Action::Undo(None));
		let second = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(fs::read_to_string(folder.join("cache")).ok(), Some(String::from("written while it waited\n")));
		let earlier = Ok(Done::Undone(String::from("Rename branch main to trunk")));
		assert!([&first, &second].contains(&&earlier), "{first:?} {second:?}");
	}

	#[test]
	fn abort_rebase_test_ignored_file_comes_back_that_a_step_in_a_terminal_wrote_over_after_the_stop() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_a_topic_in_conflict("went on");
		// the rebase stops before the commit that brings the file, and once more before the one that takes it away
		sandbox.adds(&folder, "cache");
		sandbox.commit(&folder, "file", "topic again\n");
		sandbox.git(&folder, &["rm", "--quiet", "cache"]);
		sandbox.git(&folder, &["commit", "--quiet", "--message=no cache"]);
		Sandbox::ignoring(&folder, "cache\n");
		fs::write(folder.join("cache"), b"nowhere else\n").expect("the file is written");
		let start = sandbox.snapshot(&folder);
		let action = Sandbox::rebase_onto("refs/heads/main");
		assert_eq!(sandbox.apply(&folder, action), Err(GitError::InConflict));
		fs::write(folder.join("file"), b"solved\n").expect("the file is written");
		sandbox.git(&folder, &["add", "file"]);
		let go_on = ["-c", "core.editor=true", "rebase", "--continue"];
		let went_on = sandbox.run(Invocation::git(Effect::Writes, &folder, &go_on));
		assert!(!went_on.succeeded() && Sandbox::rebase_waits_in(&folder));
		assert_eq!(fs::read_to_string(folder.join("cache")).ok(), Some(String::from("cache\n")));
		// the entry was written at the first stop, where the file was still as it had been
		assert_eq!(sandbox.apply(&folder, Action::Abort(sandbox.waiting(&folder))), Ok(Done::Quietly));
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn abort_rebase_test_file_that_an_earlier_rebase_wrote_over_is_no_business_of_this_one() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_a_topic_in_conflict("earlier rebase");
		sandbox.git(&folder, &["branch", "other", "main"]);
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		sandbox.adds(&folder, "cache");
		sandbox.git(&folder, &["checkout", "--quiet", "topic"]);
		Sandbox::ignoring(&folder, "cache\n");
		fs::write(folder.join("cache"), b"first\n").expect("the file is written");
		let rebased = sandbox.apply(&folder, Sandbox::rebase_onto("refs/heads/main"));
		assert!(matches!(rebased, Err(GitError::WroteOver { .. })), "{rebased:?}");
		// given up in a terminal, which leaves its entry behind, and then a tool of mine makes the file anew
		sandbox.git(&folder, &["rebase", "--abort"]);
		fs::write(folder.join("cache"), b"second\n").expect("the file is written");
		let start = sandbox.snapshot(&folder);
		// this one writes no such file
		assert_eq!(sandbox.apply(&folder, Sandbox::rebase_onto("refs/heads/other")), Err(GitError::InConflict));
		assert_eq!(sandbox.apply(&folder, Action::Abort(sandbox.waiting(&folder))), Ok(Done::Quietly));
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	impl Sandbox {
		/// solves the file in conflict as this and stages it
		fn solves(&self, folder: &Path, content: &str) {
			fs::write(folder.join("file"), content).expect("written");
			self.git(folder, &["add", "file"]);
		}

		/// solves it the same way, but in the app, which writes down what was staged
		fn solves_in_the_app(&self, folder: &Path, content: &str) {
			fs::write(folder.join("file"), content).expect("written");
			let stage = Action::Stage(vec![PathBuf::from("file")]);
			self.apply(folder, stage).expect("staged");
		}

		fn goes_on(&self, folder: &Path) -> Result<Done, GitError> {
			self.apply(folder, Action::ContinueRebase(self.waiting(folder)))
		}
	}

	#[test]
	fn continue_rebase_test_messages_stay_as_git_leaves_them_and_the_undo_goes_back_to_the_start() {
		let message = "subject\n\n# a line with a sign\nsee Conflicts:\nend\n";
		// git takes the message of a solved commit for one that i write, and drops the line there
		let solved = "subject\n\nsee Conflicts:\nend\n";
		let cases = [(true, "sha1"), (true, "sha256"), (false, "sha1"), (false, "sha256")];
		for (by_the_app, format) in cases {
			for detached in [false, true] {
				let case = format!("by the app {by_the_app}, {format}, detached {detached}");
				let sandbox = Sandbox::new();
				let folder = sandbox.root().join("goes on");
				fs::create_dir(&folder).expect("a new folder");
				let init = ["init", "--quiet", "--initial-branch=main"];
				let init = Invocation::git(Effect::Writes, &folder, &init);
				assert!(sandbox.run(init.option("--object-format", format)).succeeded());
				fs::write(folder.join("later"), "1\n").expect("written");
				sandbox.commit(&folder, "file", "1\n");
				sandbox.git(&folder, &["checkout", "--quiet", "-b", "topic"]);
				for file in ["file", "later"] {
					fs::write(folder.join(file), "topic\n").expect("written");
					let commit = ["commit", "--quiet", "--all", "--cleanup=verbatim", "--file=-"];
					let commit = Invocation::git(Effect::Writes, &folder, &commit);
					assert!(sandbox.run(commit.input(message.into())).succeeded());
				}
				sandbox.git(&folder, &["checkout", "--quiet", "main"]);
				sandbox.commit(&folder, "file", "main\n");
				sandbox.git(&folder, &["checkout", "--quiet", "topic"]);
				if detached {
					sandbox.git(&folder, &["checkout", "--quiet", "--detach"]);
				}
				let start = sandbox.snapshot(&folder);
				if by_the_app {
					let rebase = Sandbox::rebase_onto("refs/heads/main");
					assert_eq!(sandbox.apply(&folder, rebase), Err(GitError::InConflict));
				} else {
					sandbox.stops(&folder, &["rebase", "main"]);
				}
				sandbox.solves(&folder, "both\n");
				let went_on = sandbox.goes_on(&folder);
				assert!(matches!(went_on, Ok(Done::Rebased(_))), "{case}: {went_on:?}");
				for (commit, message) in [("HEAD~1", solved), ("HEAD", message)] {
					let made = sandbox.git(&folder, &["cat-file", "commit", commit]).output;
					let made = String::from_utf8(made).expect("text");
					let (_, kept) = made.split_once("\n\n").expect("a message");
					assert_eq!(kept, message, "{case}");
				}
				let now = sandbox.snapshot(&folder);
				assert_eq!(now.branch, start.branch, "{case}");
				assert_eq!(
					sandbox.text(&folder, &["rev-parse", "HEAD~2"]),
					sandbox.text(&folder, &["rev-parse", "main"]),
					"{case}"
				);
				assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Rebase"))), "{case}");
				assert_eq!(sandbox.snapshot(&folder), start, "{case}");
			}
		}
	}

	#[test]
	fn continue_rebase_test_next_conflict_leaves_nothing_to_undo_and_the_abort_goes_to_the_start() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("again", &[("file", b"1\n")]);
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "topic"]);
		sandbox.commit(&folder, "file", "topic\n");
		sandbox.commit(&folder, "file", "topic again\n");
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		sandbox.commit(&folder, "file", "main\n");
		sandbox.git(&folder, &["checkout", "--quiet", "topic"]);
		let start = sandbox.snapshot(&folder);
		let rebase = Sandbox::rebase_onto("refs/heads/main");
		assert_eq!(sandbox.apply(&folder, rebase), Err(GitError::InConflict));
		sandbox.solves(&folder, "both\n");
		assert_eq!(sandbox.goes_on(&folder), Err(GitError::InConflict));
		assert_eq!(sandbox.undoable(&folder), Ok(None));
		let shown = sandbox.waiting(&folder);
		assert!(!shown.can_go_on());
		assert!(sandbox.apply(&folder, Action::Abort(shown)).is_ok());
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn continue_rebase_test_undo_brings_back_no_conflict_of_a_step_that_is_over() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("step before", &[("file", b"1\n"), ("other", b"1\n")]);
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "topic"]);
		sandbox.commit(&folder, "file", "topic\n");
		sandbox.commit(&folder, "other", "topic\n");
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		sandbox.commit(&folder, "file", "main\n");
		sandbox.commit(&folder, "other", "main\n");
		sandbox.git(&folder, &["checkout", "--quiet", "topic"]);
		assert_eq!(sandbox.apply(&folder, Sandbox::rebase_onto("refs/heads/main")), Err(GitError::InConflict));
		// main is right, so nothing is left of the first commit, and the next one stops on the very same commit
		sandbox.solves_in_the_app(&folder, "main\n");
		assert_eq!(sandbox.goes_on(&folder), Err(GitError::InConflict));
		let waiting = sandbox.snapshot(&folder);
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(
			sandbox.text(&folder, &["diff", "--name-only", "--diff-filter=U", "--no-relative"]),
			"other",
			"{undone:?}"
		);
		assert_eq!(sandbox.snapshot(&folder), waiting);
	}

	#[test]
	fn undo_test_solution_brings_back_no_conflict_of_a_step_that_a_terminal_ended() {
		for ends in ["--continue", "--skip", "--abort"] {
			let sandbox = Sandbox::new();
			let folder = sandbox.committed("ended", &[("file", b"1\n"), ("other", b"1\n")]);
			sandbox.git(&folder, &["checkout", "--quiet", "-b", "topic"]);
			sandbox.commit(&folder, "file", "topic\n");
			sandbox.commit(&folder, "other", "topic\n");
			sandbox.git(&folder, &["checkout", "--quiet", "main"]);
			sandbox.commit(&folder, "file", "main\n");
			sandbox.commit(&folder, "other", "main\n");
			sandbox.git(&folder, &["checkout", "--quiet", "topic"]);
			let rebase = Sandbox::rebase_onto("refs/heads/main");
			assert_eq!(sandbox.apply(&folder, rebase), Err(GitError::InConflict));
			// main is right, so nothing is left of the first commit, and the next one stops on the very same commit
			sandbox.solves_in_the_app(&folder, "main\n");
			let end = Invocation::git(Effect::Writes, &folder, &["rebase", ends]);
			assert_eq!(sandbox.run(end).succeeded(), ends == "--abort", "{ends}");
			let ended = sandbox.snapshot(&folder);
			let undone = sandbox.apply(&folder, Action::Undo(None));
			assert_eq!(sandbox.snapshot(&folder), ended, "{ends}: {undone:?}");
			assert_eq!(undone, Err(GitError::UndoStale(String::from("Stage file"))), "{ends}");
		}
	}

	#[test]
	fn continue_rebase_test_solution_that_a_hook_refused_to_commit_is_still_undone() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_a_topic_in_conflict("refused");
		assert_eq!(sandbox.apply(&folder, Sandbox::rebase_onto("refs/heads/main")), Err(GitError::InConflict));
		sandbox.solves_in_the_app(&folder, "both\n");
		Sandbox::with_hook(&folder, "prepare-commit-msg", "exit 1");
		let refused = sandbox.goes_on(&folder);
		assert!(matches!(refused, Err(GitError::RebaseStopped(_))), "{refused:?}");
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Stage file"))));
		assert_eq!(sandbox.waiting(&folder).stopped, Stopped::Conflict);
	}

	#[test]
	fn rebase_risk_test_branch_that_is_kept_away_from_the_others_goes_by_the_default_of_its_remote() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("kept away");
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "topic"]);
		sandbox.adds(&folder, "mine");
		sandbox.git(&folder, &["push", "--quiet", "origin", "topic"]);
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		sandbox.adds(&folder, "theirs");
		sandbox.git(&folder, &["checkout", "--quiet", "topic"]);
		let also = "+refs/heads/topic:refs/remotes/reviews/topic";
		sandbox.git(&folder, &["config", "--add", "remote.origin.fetch", also]);
		sandbox.git(&folder, &["fetch", "--quiet"]);
		let head = "refs/remotes/origin/HEAD";
		for (default, expected) in [("refs/remotes/origin/main", Risk::Pushed), ("refs/remotes/origin/topic", Risk::Main)] {
			sandbox.git(&folder, &["symbolic-ref", head, default]);
			let risk = sandbox.rebase_risk(&folder, "refs/heads/main");
			assert_eq!(risk, Ok(expected), "{default}");
		}
	}

	#[test]
	fn continue_rebase_test_solution_that_was_staged_anew_since_it_was_shown_is_not_committed_unseen() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_a_topic_in_conflict("since");
		let rebase = Sandbox::rebase_onto("refs/heads/main");
		assert_eq!(sandbox.apply(&folder, rebase), Err(GitError::InConflict));
		sandbox.solves(&folder, "both\n");
		let shown = sandbox.waiting(&folder);
		sandbox.git(&folder, &["rm", "--quiet", "--cached", "file"]);
		let now = sandbox.snapshot(&folder);
		assert_eq!(sandbox.apply(&folder, Action::ContinueRebase(shown)), Err(GitError::NoLongerInProgress));
		assert_eq!(sandbox.snapshot(&folder), now);
	}

	#[test]
	fn continue_rebase_test_commit_that_was_solved_to_what_is_here_already_is_left_out() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_a_topic_in_conflict("empty");
		let start = sandbox.snapshot(&folder);
		let rebase = Sandbox::rebase_onto("refs/heads/main");
		assert_eq!(sandbox.apply(&folder, rebase), Err(GitError::InConflict));
		sandbox.solves(&folder, "main\n");
		assert!(sandbox.waiting(&folder).can_go_on());
		assert!(matches!(sandbox.goes_on(&folder), Ok(Done::Rebased(_))));
		assert_eq!(sandbox.text(&folder, &["rev-parse", "HEAD~1"]), sandbox.text(&folder, &["rev-parse", "main"]));
		assert!(sandbox.apply(&folder, Action::Undo(None)).is_ok());
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn continue_rebase_test_commits_that_become_one_later_get_no_comment_of_git_either() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("later", &[("file", b"1\n")]);
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "topic"]);
		sandbox.commit(&folder, "file", "topic\n");
		sandbox.adds(&folder, "t2");
		fs::write(folder.join("more"), "more\n").expect("written");
		sandbox.git(&folder, &["add", "more"]);
		let squash = ["commit", "--quiet", "--squash=HEAD", "--message=more"];
		sandbox.git(&folder, &squash);
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		sandbox.commit(&folder, "file", "main\n");
		sandbox.git(&folder, &["checkout", "--quiet", "topic"]);
		sandbox.stops(&folder, &["rebase", "--interactive", "--autosquash", "main"]);
		sandbox.solves(&folder, "both\n");
		let went_on = sandbox.goes_on(&folder);
		assert!(matches!(went_on, Ok(Done::Rebased(_))), "{went_on:?}");
		assert_eq!(sandbox.text(&folder, &["log", "-1", "--format=%B"]), "t2\n\nmore");
	}

	#[test]
	fn continue_rebase_test_commits_that_become_one_get_no_comment_of_git_into_their_message() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("squashed", &[("file", b"1\n")]);
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "topic"]);
		sandbox.adds(&folder, "t1");
		fs::write(folder.join("file"), "topic\n").expect("written");
		let squash = ["commit", "--quiet", "--all", "--squash=HEAD", "--message=more"];
		sandbox.git(&folder, &squash);
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		sandbox.commit(&folder, "file", "main\n");
		sandbox.git(&folder, &["checkout", "--quiet", "topic"]);
		sandbox.stops(&folder, &["rebase", "--interactive", "--autosquash", "main"]);
		sandbox.solves(&folder, "both\n");
		let went_on = sandbox.goes_on(&folder);
		assert!(matches!(went_on, Ok(Done::Rebased(_))), "{went_on:?}");
		let message = sandbox.text(&folder, &["log", "-1", "--format=%B"]);
		assert!(message.starts_with("t1\n"), "{message}");
		assert!(message.contains("more"), "{message}");
		assert!(!message.contains('#'), "{message}");
	}

	#[test]
	fn continue_rebase_test_undo_brings_back_the_ignored_file_that_the_rebase_wrote_over() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_a_topic_in_conflict("wrote over");
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		sandbox.adds(&folder, "cache");
		sandbox.git(&folder, &["checkout", "--quiet", "topic"]);
		Sandbox::ignoring(&folder, "cache\n");
		fs::write(folder.join("cache"), b"nowhere else\n").expect("written");
		let start = sandbox.snapshot(&folder);
		let rebased = sandbox.apply(&folder, Sandbox::rebase_onto("refs/heads/main"));
		assert!(matches!(rebased, Err(GitError::WroteOver { .. })), "{rebased:?}");
		sandbox.solves(&folder, "both\n");
		let went_on = sandbox.goes_on(&folder);
		assert!(matches!(went_on, Ok(Done::Rebased(_))), "{went_on:?}");
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(undone, Ok(Done::Undone(String::from("Rebase"))));
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn continue_rebase_test_undo_brings_back_the_branch_that_was_checked_out_while_it_waited() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_a_topic_in_conflict("elsewhere");
		let branches = || sandbox.text(&folder, &["for-each-ref", "refs/heads"]);
		sandbox.stops(&folder, &["rebase", "main"]);
		sandbox.solves(&folder, "both\n");
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "new"]);
		let start = branches();
		let went_on = sandbox.goes_on(&folder);
		assert!(matches!(went_on, Ok(Done::Rebased(_))), "{went_on:?}");
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(undone, Ok(Done::Undone(String::from("Rebase"))));
		assert_eq!(branches(), start);
	}

	#[test]
	fn still_to_come_test_every_kind_of_step_gives_its_commit_and_never_a_word_that_looks_like_one() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("steps", &[("file", b"1\n")]);
		// each step as git writes it, in full and with one letter, and whether it names a commit that is still made
		// anew, which a dropped one is not
		// the words around the commits are ones that could be hashes, as a branch named fade or a program named
		// add are
		let steps = [
			("label onto", false),
			("# Branch fade", false),
			("reset onto", false),
			("reset [new root]", false),
			("pick {} add", true),
			("pick {} # dead beef", true),
			("p {} bad", true),
			("reword {} # cafe", true),
			("r {} # cafe", true),
			("edit {} # cafe", true),
			("e {} # cafe", true),
			("squash {} # cafe", true),
			("s {} # cafe", true),
			("fixup {} # cafe", true),
			("fixup -C {} # cafe", true),
			("fixup -c {} # cafe", true),
			("f {} # cafe", true),
			("f -C {} # cafe", true),
			("merge -C {} fade # Merge branch 'fade'", true),
			("merge -c {} fade # Merge branch 'fade'", true),
			("m -C {} fade", true),
			("drop {} # dead", false),
			("d {} # dead", false),
			("exec git add -A", false),
			("exec make add", false),
			("x add", false),
			("x 123 456", false),
			("break", false),
			("b", false),
			("update-ref refs/heads/fade", false),
			("u refs/heads/add", false),
			("label fade", false),
			("l bad", false),
			("reset fade", false),
			("t bad", false),
			("noop", false),
		];
		// long and short hashes, as the two kinds of repositories have them
		let hash = |number: usize| format!("{number:0width$x}", width = 40 + 24 * (number % 2));
		let (mut todo, mut expected) = (String::new(), Vec::new());
		for (number, (step, names_a_commit)) in steps.into_iter().enumerate() {
			todo += &format!("{}\n", step.replace("{}", &hash(number)));
			expected.extend(names_a_commit.then(|| hash(number)));
		}
		// what git writes below the steps of a rebase that i may edit
		let help = "
# Rebase 1234abc..5678def onto 1234abc (36 commands)
#
# Commands:
# p, pick <commit> = use commit
# r, reword <commit> = use commit, but edit the commit message
# e, edit <commit> = use commit, but stop for amending
# s, squash <commit> = use commit, but meld into previous commit
# f, fixup [-C | -c] <commit> = like \"squash\" but keep only the previous
#                    commit's log message, unless -C is used, in which case
#                    keep only this commit's message; -c is same as -C but
#                    opens the editor
# x, exec <command> = run command (the rest of the line) using shell
# b, break = stop here (continue rebase later with 'git rebase --continue')
# d, drop <commit> = remove commit
# l, label <label> = label current HEAD with a name
# t, reset <label> = reset HEAD to a label
# m, merge [-C <commit> | -c <commit>] <label> [# <oneline>]
#         create a merge commit using the original merge commit's
#         message (or the oneline, if no original merge commit was
#         specified); use -c <commit> to reword the commit message
# u, update-ref <ref> = track a placeholder for the <ref> to be updated
#                       to this position in the new commits. The <ref> is
#                       updated at the end of the rebase
#
# These lines can be re-ordered; they are executed from top to bottom.
#
# If you remove a line here THAT COMMIT WILL BE LOST.
#
# However, if you remove everything, the rebase will be aborted.
#
";
		let state = folder.join(".git/rebase-merge");
		fs::create_dir(&state).expect("a new folder");
		fs::write(state.join("git-rebase-todo"), todo + help).expect("written");
		let repository = sandbox.open(&folder);
		assert_eq!(smol::block_on(repository.still_to_come()), Ok(expected));
		// the other way to rebase keeps a patch for each commit, which begins with a line that names it
		fs::remove_dir_all(&state).expect("removed");
		let state = folder.join(".git/rebase-apply");
		fs::create_dir(&state).expect("a new folder");
		fs::write(state.join("next"), "2\n").expect("written");
		for number in 1..=4 {
			let patch = format!("From {} Mon Sep 17 00:00:00 2001\nSubject: add\n", hash(number));
			fs::write(state.join(format!("{number:04}")), patch).expect("written");
		}
		assert_eq!(smol::block_on(repository.still_to_come()), Ok(vec![hash(3), hash(4)]));
	}

	#[test]
	fn continue_rebase_test_step_that_i_spaced_in_my_own_way_still_has_its_ignored_file_kept() {
		// git reads each of these like the first one
		let mut lost = Vec::new();
		for step in ["pick {} subject", "pick\t{} subject", "pick   {} subject", "  pick {} subject"] {
			let sandbox = Sandbox::new();
			let folder = sandbox.with_a_topic_in_conflict("spaced");
			sandbox.commit(&folder, "env", "theirs\n");
			let commit = sandbox.text(&folder, &["rev-parse", "HEAD"]);
			sandbox.stops(&folder, &["rebase", "main"]);
			sandbox.solves(&folder, "both\n");
			Sandbox::ignoring(&folder, "env\n");
			fs::write(folder.join("env"), b"nowhere else\n").expect("written");
			let steps = format!("{}\n", step.replace("{}", &commit));
			fs::write(folder.join(".git/rebase-merge/git-rebase-todo"), steps).expect("written");
			let went_on = sandbox.goes_on(&folder);
			sandbox.apply(&folder, Action::Undo(None)).ok();
			if fs::read(folder.join("env")).ok() != Some(b"nowhere else\n".to_vec()) {
				lost.push((step, went_on));
			}
		}
		assert_eq!(lost, []);
	}

	#[test]
	fn continue_rebase_test_steps_from_a_terminal_that_name_no_commit_are_no_reason_to_refuse() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_a_topic_in_conflict("steps");
		let start = sandbox.snapshot(&folder);
		sandbox.stops(&folder, &["rebase", "main"]);
		sandbox.solves(&folder, "both\n");
		// what is still to come, as somebody who writes the steps with one letter would have it
		let later = sandbox.text(&folder, &["rev-parse", "topic"]);
		fs::write(folder.join(".git/rebase-merge/git-rebase-todo"), format!("exec git add -A\nlabel fade\nf {later} t2\n"))
			.expect("written");
		let went_on = sandbox.goes_on(&folder);
		assert!(matches!(went_on, Ok(Done::Rebased(_))), "{went_on:?}");
		// the last step made one commit of the two
		assert_eq!(sandbox.text(&folder, &["rev-parse", "HEAD~1"]), sandbox.text(&folder, &["rev-parse", "main"]));
		assert_eq!(fs::read(folder.join("t2")).ok(), Some(b"t2\n".to_vec()));
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Rebase"))));
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn continue_rebase_test_link_where_a_dropped_commit_has_a_file_is_not_in_the_way() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_a_topic_in_conflict("dropped");
		sandbox.stops(&folder, &["rebase", "main"]);
		sandbox.solves(&folder, "both\n");
		// as git writes the list after i took the commit out of it, so nothing writes its file
		let later = sandbox.text(&folder, &["rev-parse", "topic"]);
		fs::write(folder.join(".git/rebase-merge/git-rebase-todo"), format!("drop {later} # t2\n")).expect("written");
		Sandbox::ignoring(&folder, "t2\n");
		symlink("elsewhere", folder.join("t2")).expect("a link");
		let went_on = sandbox.goes_on(&folder);
		assert!(matches!(went_on, Ok(Done::Rebased(_))), "{went_on:?}");
		assert_eq!(fs::read_link(folder.join("t2")).ok(), Some(PathBuf::from("elsewhere")));
	}

	#[test]
	fn continue_rebase_test_pipe_where_git_notes_the_start_is_not_waited_on() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_a_topic_in_conflict("pipe");
		sandbox.stops(&folder, &["rebase", "main"]);
		sandbox.solves(&folder, "both\n");
		// reading a pipe never ends, and a repository from elsewhere can bring one
		let note = folder.join(".git/rebase-merge/orig-head");
		fs::remove_file(&note).expect("removed");
		let made = Command::new("mkfifo").arg(&note).status();
		assert!(made.expect("mkfifo runs").success());
		assert_eq!(sandbox.goes_on(&folder), Err(GitError::NoSuchCommit));
		assert!(Sandbox::rebase_waits_in(&folder));
	}

	#[test]
	fn rebase_risk_test_default_branch_that_is_kept_under_another_name_than_its_remote_is_a_main_branch() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_branches_under_another_name("placed");
		// a commit that trunk lacks, so that a rebase onto it makes the pushed one anew
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		sandbox.adds(&folder, "m");
		sandbox.git(&folder, &["checkout", "--quiet", "trunk"]);
		let risk = || {
			let onto = OsStr::new("refs/heads/main");
			smol::block_on(sandbox.open(&folder).rebase_risk(onto)).expect("a risk")
		};
		let head = "refs/remotes/company/HEAD";
		for (default, expected) in [("refs/remotes/company/main", Risk::Pushed), ("refs/remotes/company/trunk", Risk::Main)]
		{
			sandbox.git(&folder, &["symbolic-ref", head, default]);
			assert_eq!(risk(), expected, "{default}");
		}
		// nothing here says which branch is the default, so it can be this one
		sandbox.git(&folder, &["symbolic-ref", "--delete", head]);
		assert_eq!(risk(), Risk::Main);
	}

	#[test]
	fn rebase_risk_test_default_branch_of_a_remote_that_this_disk_has_in_other_letters_is_a_main_branch() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("letters");
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "trunk"]);
		sandbox.adds(&folder, "mine");
		sandbox.git(&folder, &["push", "--quiet", "origin", "trunk"]);
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		sandbox.adds(&folder, "theirs");
		sandbox.git(&folder, &["checkout", "--quiet", "trunk"]);
		// the folder of the old name is there already, and a fetch for the new one leaves the branches in it
		let sections = ["remote.origin", "remote.Origin"];
		sandbox.git(&folder, &[&["config", "--rename-section"], &sections[..]].concat());
		let kept = "+refs/heads/*:refs/remotes/Origin/*";
		sandbox.git(&folder, &["config", "remote.Origin.fetch", kept]);
		sandbox.git(&folder, &["fetch", "--quiet", "Origin"]);
		let trunk = "refs/remotes/origin/trunk";
		let listed = ["for-each-ref", "--format=%(refname)", trunk];
		let listed = sandbox.git(&folder, &listed).output;
		assert_eq!(listed.trim_ascii_end(), trunk.as_bytes());
		for (default, expected) in [("refs/remotes/origin/main", Risk::Pushed), (trunk, Risk::Main)] {
			let head = "refs/remotes/origin/HEAD";
			sandbox.git(&folder, &["symbolic-ref", head, default]);
			let risk = sandbox.rebase_risk(&folder, "refs/heads/main");
			assert_eq!(risk, Ok(expected), "{default}");
		}
	}

	#[test]
	fn rebase_risk_test_branch_that_a_fetch_also_keeps_under_another_name_is_not_taken_for_the_default() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("another name");
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "topic"]);
		sandbox.adds(&folder, "mine");
		sandbox.git(&folder, &["push", "--quiet", "origin", "topic"]);
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		sandbox.adds(&folder, "theirs");
		sandbox.git(&folder, &["checkout", "--quiet", "topic"]);
		// the remote says that its default is main
		let (head, main) = ("refs/remotes/origin/HEAD", "refs/remotes/origin/main");
		sandbox.git(&folder, &["symbolic-ref", head, main]);
		let risk = || sandbox.rebase_risk(&folder, "refs/heads/main");
		assert_eq!(risk(), Ok(Risk::Pushed));
		let also = "+refs/heads/topic:refs/remotes/origin/reviewed";
		sandbox.git(&folder, &["config", "--add", "remote.origin.fetch", also]);
		sandbox.git(&folder, &["fetch", "--quiet"]);
		assert_eq!(risk(), Ok(Risk::Pushed));
	}

	#[test]
	fn has_a_main_branch_test_list_of_remote_branches_that_can_not_be_read_is_no_answer() {
		// a line without the commit and without what the name points at, which git never prints
		let sandbox = Sandbox::with_program(
			"case \"$*\" in for-each-ref*refs/remotes) echo refs/remotes/origin/topic;; *) exec git \"$@\";; esac",
		);
		let folder = sandbox.committed("no list", &[("file", b"1\n")]);
		let asked = smol::block_on(sandbox.open(&folder).has_a_main_branch(&[b"topic"]));
		assert_eq!(asked, Err(GitError::Unreadable(Unreadable::References)));
	}

	#[test]
	fn continue_rebase_test_rebase_that_moved_on_is_not_said_to_be_no_abort() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_a_topic_in_conflict("words");
		sandbox.stops(&folder, &["rebase", "main"]);
		sandbox.solves(&folder, "both\n");
		let shown = sandbox.waiting(&folder);
		sandbox.git(&folder, &["rebase", "--continue"]);
		let refused = sandbox.apply(&folder, Action::ContinueRebase(shown));
		let words = refused.expect_err("nothing waits").to_string();
		assert!(!words.contains("abort"), "Continue failed: {words}");
	}

	#[test]
	fn continue_rebase_test_one_undo_brings_back_every_file_and_branch_by_either_way_to_rebase() {
		// git moves other branches along in only one of the two
		for (way, along) in [("--merge", "true"), ("--apply", "false")] {
			let sandbox = Sandbox::new();
			let folder = sandbox.with_a_topic_in_conflict("all of it");
			sandbox.adds(&folder, "cache");
			sandbox.git(&folder, &["rm", "--quiet", "cache"]);
			sandbox.git(&folder, &["commit", "--quiet", "--message=no cache"]);
			sandbox.git(&folder, &["branch", "middle", "topic~1"]);
			sandbox.git(&folder, &["config", "rebase.updateRefs", along]);
			Sandbox::ignoring(&folder, "cache\n");
			fs::write(folder.join("cache"), b"nowhere else\n").expect("written");
			let everything = || (sandbox.snapshot(&folder), sandbox.text(&folder, &["for-each-ref", "refs/heads"]));
			let start = everything();
			sandbox.stops(&folder, &["rebase", way, "main"]);
			sandbox.solves(&folder, "both\n");
			let went_on = sandbox.goes_on(&folder);
			let Ok(Done::WroteOver { entry, files }) = went_on else {
				panic!("{way}: {went_on:?}");
			};
			assert_eq!(files, [PathBuf::from("cache")], "{way}");
			assert!(!folder.join("cache").exists(), "{way}");
			assert_eq!(sandbox.apply(&folder, Action::Undo(entry)), Ok(Done::Undone(String::from("Rebase"))), "{way}");
			assert_eq!(everything(), start, "{way}");
		}
	}

	#[test]
	fn continue_rebase_test_undo_leaves_a_branch_that_points_elsewhere_a_pointer() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_a_topic_in_conflict("pointer");
		sandbox.git(&folder, &["update-ref", "refs/other/place", "topic~1"]);
		let alias = ["symbolic-ref", "refs/heads/alias", "refs/other/place"];
		sandbox.git(&folder, &alias);
		sandbox.git(&folder, &["config", "rebase.updateRefs", "true"]);
		let list = ["for-each-ref", "--format=%(refname) %(objectname) %(symref)"];
		let branches = || sandbox.text(&folder, &[&list[..], &["refs/heads", "refs/other"]].concat());
		let start = branches();
		sandbox.stops(&folder, &["rebase", "main"]);
		sandbox.solves(&folder, "both\n");
		let went_on = sandbox.goes_on(&folder);
		assert!(matches!(went_on, Ok(Done::Rebased(_))), "{went_on:?}");
		assert_ne!(branches(), start);
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Rebase"))));
		assert_eq!(branches(), start);
	}

	#[test]
	fn continue_rebase_test_undo_moves_no_branch_away_under_another_working_tree() {
		// this disk finds the branch under both names, and git checks it out as it was typed
		for typed in ["middle", "MIDDLE"] {
			let sandbox = Sandbox::new();
			let folder = sandbox.with_a_topic_in_conflict("elsewhere");
			sandbox.git(&folder, &["branch", "middle", "topic~1"]);
			sandbox.git(&folder, &["config", "rebase.updateRefs", "true"]);
			sandbox.stops(&folder, &["rebase", "main"]);
			sandbox.solves(&folder, "both\n");
			let went_on = sandbox.goes_on(&folder);
			assert!(matches!(went_on, Ok(Done::Rebased(_))), "{went_on:?}");
			sandbox.linked_tree(&folder, "tree", typed);
			let branches = || sandbox.text(&folder, &["for-each-ref", "refs/heads"]);
			let start = branches();
			let undone = sandbox.apply(&folder, Action::Undo(None));
			assert!(matches!(undone, Err(GitError::UndoStale(_))), "{typed}: {undone:?}");
			assert_eq!(branches(), start, "{typed}");
		}
	}

	#[test]
	fn put_head_back_test_branch_made_since_at_a_name_that_was_left_free_is_not_moved() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_a_topic_in_conflict("made since");
		sandbox.git(&folder, &["branch", "middle", "topic~1"]);
		sandbox.git(&folder, &["config", "rebase.updateRefs", "true"]);
		sandbox.stops(&folder, &["rebase", "main"]);
		sandbox.solves(&folder, "both\n");
		let went_on = sandbox.goes_on(&folder);
		assert!(matches!(went_on, Ok(Done::Rebased(_))), "{went_on:?}");
		// an entry of a rebase that left no branch of the name, and a hook that makes one on the way back
		sandbox.git(&folder, &["branch", "--quiet", "-D", "middle"]);
		let journal = Journal::new(&folder.join(".git"));
		let id = journal.ids().expect("readable")[0];
		let mut entry = journal.read(id).expect("an entry");
		let Some(State::Head { along, .. }) = &mut entry.after else { panic!("what was checked out: {entry:?}") };
		let middle = along.iter_mut().find(|(name, _)| name == b"refs/heads/middle");
		middle.expect("the branch that moved along").1 = None;
		let file = folder.join(format!(".git/gooey/undo/{id:020}.json"));
		fs::write(file, serde_json::to_vec(&entry).expect("json")).expect("written");
		Sandbox::with_hook(&folder, "post-checkout", "git branch middle main 2>/dev/null; true");
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert!(undone.is_err(), "{undone:?}");
		assert_eq!(
			sandbox.text(&folder, &["rev-parse", "refs/heads/middle"]),
			sandbox.text(&folder, &["rev-parse", "main"])
		);
	}

	#[test]
	fn picked_onto_test_entry_that_is_cut_off_gives_no_name_and_no_error() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_a_topic_in_conflict("cut off");
		sandbox.commit(&folder, "file", "topic again\n");
		assert_eq!(sandbox.apply(&folder, Sandbox::rebase_onto("refs/heads/main")), Err(GitError::InConflict));
		let picked = || sandbox.open(&folder).picked_onto();
		let journal = Journal::new(&folder.join(".git"));
		let start = journal.kept().expect("readable")[0];
		let file = folder.join(format!(".git/gooey/undo/{start:020}.retired"));
		let whole = fs::read(&file).expect("an entry");
		let half = &whole[..whole.len() / 2];
		assert_eq!(picked(), Ok(Some(OsString::from("main"))));
		fs::write(&file, half).expect("written");
		assert_eq!(picked(), Ok(None), "the only entry");
		assert!(matches!(sandbox.waiting(&folder).operation, Operation::Rebase(_)));
		fs::write(&file, &whole).expect("written");
		// and the same once a later step leads back to it
		sandbox.solves(&folder, "both\n");
		assert_eq!(sandbox.goes_on(&folder), Err(GitError::InConflict));
		assert_ne!(journal.kept().expect("readable")[0], start);
		assert_eq!(picked(), Ok(Some(OsString::from("main"))));
		fs::write(&file, half).expect("written");
		assert_eq!(picked(), Ok(None), "the entry of the start");
	}

	#[test]
	fn abort_rebase_test_files_come_back_that_were_written_over_before_and_after_the_app_went_on() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_a_topic_in_conflict("twice");
		// the first file goes at the start, and the second one between the two conflicts
		sandbox.adds(&folder, "second");
		sandbox.commit(&folder, "file", "topic again\n");
		sandbox.git(&folder, &["rm", "--quiet", "second"]);
		sandbox.git(&folder, &["commit", "--quiet", "--message=no second"]);
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		sandbox.adds(&folder, "first");
		sandbox.git(&folder, &["checkout", "--quiet", "topic"]);
		Sandbox::ignoring(&folder, "first\nsecond\n");
		for file in ["first", "second"] {
			fs::write(folder.join(file), b"nowhere else\n").expect("written");
		}
		let start = sandbox.snapshot(&folder);
		let named = |result: Result<Done, GitError>, file: &str| {
			let wrote_over =
				GitError::WroteOver { refusal: Box::new(GitError::InConflict), files: vec![PathBuf::from(file)] };
			assert_eq!(result, Err(wrote_over));
		};
		let rebase = Sandbox::rebase_onto("refs/heads/main");
		named(sandbox.apply(&folder, rebase), "first");
		sandbox.solves(&folder, "both\n");
		named(sandbox.goes_on(&folder), "second");
		let aborted = sandbox.apply(&folder, Action::Abort(sandbox.waiting(&folder)));
		assert_eq!(aborted, Ok(Done::Quietly));
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn abort_rebase_test_file_comes_back_where_the_app_went_on_and_wrote_over_nothing_more() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_a_topic_in_conflict("once");
		sandbox.commit(&folder, "file", "topic again\n");
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		sandbox.adds(&folder, "cache");
		sandbox.git(&folder, &["checkout", "--quiet", "topic"]);
		Sandbox::ignoring(&folder, "cache\n");
		fs::write(folder.join("cache"), b"nowhere else\n").expect("written");
		let start = sandbox.snapshot(&folder);
		let rebased = sandbox.apply(&folder, Sandbox::rebase_onto("refs/heads/main"));
		assert!(matches!(rebased, Err(GitError::WroteOver { .. })), "{rebased:?}");
		sandbox.solves(&folder, "both\n");
		assert_eq!(sandbox.goes_on(&folder), Err(GitError::InConflict));
		let aborted = sandbox.apply(&folder, Action::Abort(sandbox.waiting(&folder)));
		assert_eq!(aborted, Ok(Done::Quietly));
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	/// a topic that was rebased through the app, which went on after each of its two conflicts, was solved and staged
	/// there, and wrote over one file at the start and over another one on the way
	/// what was there before the rebase was asked for comes along, and how the last step went
	fn went_on_twice(sandbox: &Sandbox) -> (PathBuf, (Snapshot, String), Result<Done, GitError>) {
		let folder = sandbox.with_a_topic_in_conflict("went on");
		sandbox.adds(&folder, "second");
		sandbox.commit(&folder, "file", "topic again\n");
		sandbox.git(&folder, &["rm", "--quiet", "second"]);
		sandbox.git(&folder, &["commit", "--quiet", "--message=no second"]);
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		sandbox.adds(&folder, "first");
		sandbox.git(&folder, &["checkout", "--quiet", "topic"]);
		Sandbox::ignoring(&folder, "first\nsecond\n");
		for file in ["first", "second"] {
			fs::write(folder.join(file), b"nowhere else\n").expect("written");
		}
		let start = everything(sandbox, &folder);
		fs::write(folder.join("file"), "before\n").expect("written");
		sandbox.apply(&folder, Action::StageAll).expect("staged");
		let before = Action::Commit(String::from("before"), SignOff::No, Hooks::Run);
		sandbox.apply(&folder, before).expect("made");
		let rebase = Sandbox::rebase_onto("refs/heads/main");
		assert!(sandbox.apply(&folder, rebase).is_err());
		sandbox.solves_in_the_app(&folder, "both\n");
		let tag = Action::CreateTag(NewTag {
			name: OsString::from("v1"),
			revision: OsString::from("refs/heads/main"),
			message: None,
		});
		sandbox.apply(&folder, tag).expect("made");
		let mut went_on = sandbox.goes_on(&folder);
		while went_on.is_err() {
			sandbox.solves_in_the_app(&folder, "both again\n");
			went_on = sandbox.goes_on(&folder);
		}
		(folder, start, went_on)
	}

	/// the files and what is checked out, and every branch and tag
	fn everything(sandbox: &Sandbox, folder: &Path) -> (Snapshot, String) {
		(sandbox.snapshot(folder), sandbox.text(folder, &["for-each-ref", "refs/heads", "refs/tags"]))
	}

	#[test]
	fn undo_to_test_rebase_that_the_app_went_on_with_is_one_action_and_the_ones_before_it_go_too() {
		let sandbox = Sandbox::new();
		let (folder, start, went_on) = went_on_twice(&sandbox);
		assert!(went_on.is_ok(), "{went_on:?}");
		let past = sandbox.open(&folder).past().expect("readable");
		let titles = past.iter().map(|past| past.title.as_str());
		assert_eq!(titles.collect::<Vec<_>>(), ["Rebase", "Create tag v1", "Commit \u{201c}before\u{201d}", "Stage file"]);
		// what each step wrote over is told where all of it comes back
		assert_eq!(
			past[0].back[1..],
			[
				Back::Words(String::from("Files that Git overwrote get their old content back")),
				Back::File(PathBuf::from("first")),
				Back::File(PathBuf::from("second")),
			]
		);
		let ids = past.iter().map(|past| past.id).collect();
		assert_eq!(
			sandbox.apply(&folder, Action::UndoTo(ids)),
			Ok(Done::UndoneTo { actions: 4, last: String::from("Stage file"), here_only: false })
		);
		// the file as it was changed before it was staged is all that is left of it
		fs::write(folder.join("file"), "topic again\n").expect("written");
		assert_eq!(everything(&sandbox, &folder), start);
		assert_eq!(sandbox.open(&folder).past(), Ok(Vec::new()));
	}

	#[test]
	fn undo_test_file_that_can_not_come_back_does_not_hide_that_the_rebase_was_undone() {
		let newer = || {
			Action::CreateBranch(NewBranch {
				name: OsString::from("newer"),
				start: OsString::from("main"),
				tracks: false,
				checks_out: false,
			})
		};
		for to_here in [false, true] {
			let sandbox = Sandbox::new();
			let (folder, start, went_on) = went_on_twice(&sandbox);
			assert!(went_on.is_ok(), "{went_on:?}");
			let made = sandbox.text(&folder, &["rev-parse", "topic"]);
			if to_here {
				sandbox.apply(&folder, newer()).expect("made");
			}
			fs::write(folder.join("second"), "written since\n").expect("written");
			let past = sandbox.open(&folder).past().expect("readable").into_iter();
			let undo = match to_here {
				// the branch and the rebase
				true => Action::UndoTo(past.map(|past| past.id).take(2).collect()),
				false => Action::Undo(None),
			};
			let refused = sandbox.apply(&folder, undo).expect_err("it is in the way");
			assert_ne!(sandbox.text(&folder, &["rev-parse", "topic"]), made);
			let words = refused.to_string();
			for part in ["\u{201c}Rebase\u{201d} was undone, and then Undo stopped.", "\u{201c}second\u{201d}"] {
				assert!(words.contains(part), "{words}");
			}
			let content = |file: &str| fs::read_to_string(folder.join(file)).ok();
			assert_eq!(content("second"), Some(String::from("written since\n")));
			// once it is out of the way, the next undo brings back what is missing
			fs::remove_file(folder.join("second")).expect("removed");
			assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Rebase"))));
			for file in ["first", "second"] {
				assert_eq!(content(file), Some(String::from("nowhere else\n")));
			}
			for _ in ["tag", "commit", "stage"] {
				let undone = sandbox.apply(&folder, Action::Undo(None));
				assert!(matches!(undone, Ok(Done::Undone(_))), "{undone:?}");
			}
			fs::write(folder.join("file"), "topic again\n").expect("written");
			assert_eq!(everything(&sandbox, &folder), start);
		}
	}

	#[test]
	fn undo_stopped_test_rebase_of_several_steps_counts_as_the_one_action_that_it_is() {
		let sandbox = Sandbox::new();
		let (folder, _, went_on) = went_on_twice(&sandbox);
		assert!(went_on.is_ok(), "{went_on:?}");
		let repository = sandbox.open(&folder);
		let entries = repository.undoable().entries;
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(undone, Ok(Done::Undone(String::from("Rebase"))));
		// more than one entry went with it
		assert!(repository.undoable().entries.len() + 1 < entries.len());
		// stopped right before its end was reported
		assert_eq!(
			smol::block_on(repository.undo_stopped(&entries, 1)),
			GitError::UndoneUpTo {
				actions: 1,
				last: String::from("Rebase"),
				here_only: false,
				refusal: Box::new(GitError::Stopped),
			}
		);
	}

	#[test]
	fn abort_rebase_test_file_that_can_not_come_back_does_not_hide_that_the_rebase_was_aborted() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_a_topic_in_conflict("not all of it");
		sandbox.adds(&folder, "second");
		sandbox.git(&folder, &["rm", "--quiet", "second"]);
		sandbox.git(&folder, &["commit", "--quiet", "--message=no second"]);
		sandbox.commit(&folder, "file", "topic again\n");
		Sandbox::ignoring(&folder, "second\n");
		fs::write(folder.join("second"), b"nowhere else\n").expect("written");
		let start = sandbox.snapshot(&folder);
		let rebase = Sandbox::rebase_onto("refs/heads/main");
		assert_eq!(sandbox.apply(&folder, rebase), Err(GitError::InConflict));
		sandbox.solves(&folder, "both\n");
		let went_on = sandbox.goes_on(&folder);
		assert!(matches!(went_on, Err(GitError::WroteOver { .. })), "{went_on:?}");
		fs::write(folder.join("second"), "written since\n").expect("written");
		let refused = sandbox.apply(&folder, Action::Abort(sandbox.waiting(&folder)));
		assert!(!Sandbox::rebase_waits_in(&folder));
		assert!(matches!(refused, Err(GitError::AbortedInPart(_))), "{refused:?}");
		// once it is out of the way, an undo brings back what is missing
		fs::remove_file(folder.join("second")).expect("removed");
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Rebase"))));
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn undo_to_test_pull_that_put_changes_aside_and_then_went_on_as_a_rebase_brings_all_of_it_back() {
		let sandbox = Sandbox::new();
		let (folder, elsewhere) = sandbox.with_remote("aside");
		sandbox.pushed_from(&elsewhere, "cache", "theirs\n");
		sandbox.pushed_from(&elsewhere, "file", "theirs\n");
		sandbox.commit(&folder, "file", "mine\n");
		Sandbox::ignoring(&folder, "cache\n");
		fs::write(folder.join("cache"), b"nowhere else\n").expect("written");
		fs::write(folder.join("untouched"), "staged\n").expect("written");
		sandbox.git(&folder, &["add", "untouched"]);
		let start = sandbox.snapshot(&folder);
		let titles = || {
			let past = sandbox.open(&folder).past().expect("readable");
			let past = past.into_iter().map(|past| (past.id, past.title));
			past.unzip::<_, _, Vec<_>, Vec<_>>()
		};
		let pull = Action::WithStash {
			message: String::from("aside"),
			reapplies: true,
			then: Box::new(Action::Pull(PullFrom { place: None, rebases: true })),
		};
		let pulled = sandbox.apply(&folder, pull);
		assert!(pulled.is_err(), "{pulled:?}");
		// all that was done so far is one change
		assert_eq!(titles().1, ["Pull"]);
		sandbox.solves_in_the_app(&folder, "both\n");
		let went_on = sandbox.goes_on(&folder);
		assert!(matches!(went_on, Ok(Done::Rebased(_))), "{went_on:?}");
		// the changes wait in the stash, which the rebase has no part in
		let (ids, names) = titles();
		assert_eq!(names, ["Rebase", "Save stash"]);
		assert_eq!(
			sandbox.apply(&folder, Action::UndoTo(ids)),
			Ok(Done::UndoneTo { actions: 2, last: String::from("Save stash"), here_only: false })
		);
		assert_eq!(sandbox.snapshot(&folder), start);
		assert_eq!(sandbox.text(&folder, &["stash", "list"]), "");
		assert_eq!(titles().1, [""; 0]);
	}

	#[test]
	fn abort_rebase_test_what_was_staged_on_the_way_is_no_longer_there_to_undo() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_a_topic_in_conflict("on the way");
		sandbox.commit(&folder, "file", "topic again\n");
		let branch = Action::CreateBranch(NewBranch {
			name: OsString::from("before"),
			start: OsString::from("main"),
			tracks: false,
			checks_out: false,
		});
		sandbox.apply(&folder, branch).expect("made");
		let rebase = Sandbox::rebase_onto("refs/heads/main");
		assert_eq!(sandbox.apply(&folder, rebase), Err(GitError::InConflict));
		sandbox.solves_in_the_app(&folder, "both\n");
		assert_eq!(sandbox.goes_on(&folder), Err(GitError::InConflict));
		let aborted = sandbox.apply(&folder, Action::Abort(sandbox.waiting(&folder)));
		assert_eq!(aborted, Ok(Done::Quietly));
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Create branch before"))));
	}

	#[test]
	fn undo_test_file_that_an_earlier_rebase_wrote_over_is_no_business_of_one_from_a_terminal() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_a_topic_in_conflict("earlier");
		sandbox.git(&folder, &["branch", "other", "main"]);
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		sandbox.adds(&folder, "cache");
		sandbox.git(&folder, &["checkout", "--quiet", "topic"]);
		Sandbox::ignoring(&folder, "cache\n");
		fs::write(folder.join("cache"), b"first\n").expect("written");
		let rebased = sandbox.apply(&folder, Sandbox::rebase_onto("refs/heads/main"));
		assert!(matches!(rebased, Err(GitError::WroteOver { .. })), "{rebased:?}");
		sandbox.git(&folder, &["rebase", "--abort"]);
		fs::write(folder.join("cache"), b"second\n").expect("written");
		let start = sandbox.snapshot(&folder);
		sandbox.stops(&folder, &["rebase", "other"]);
		sandbox.solves(&folder, "both\n");
		let went_on = sandbox.goes_on(&folder);
		assert!(matches!(went_on, Ok(Done::Rebased(_))), "{went_on:?}");
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Rebase"))));
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn rebase_test_step_that_a_setting_of_the_repository_adds_to_the_list_runs_no_program() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_a_topic("planted-step");
		let trace = sandbox.root().join("ran");
		// git writes the list of what a rebase does with this format, and a line that begins with exec is a program
		let format = format!("%s%nexec /usr/bin/touch '{}'", trace.display());
		sandbox.set(&folder, "rebase.instructionFormat", format);
		let opened = Repository::open(&folder, Arc::clone(sandbox.runner()), &[]);
		let opened = smol::block_on(opened).map(|_| ());
		let rebased = sandbox.apply(&folder, Sandbox::rebase_onto("refs/heads/main"));
		assert!(opened.is_err() || !trace.exists(), "a program ran unasked: {rebased:?}");
	}

	#[test]
	fn rebase_test_step_that_a_setting_of_the_repository_adds_to_the_list_drops_no_commit() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_a_topic("planted-reset");
		sandbox.set(&folder, "rebase.instructionFormat", "%s%nreset main");
		let start = sandbox.subjects_from_the_tip(&folder);
		let rebased = sandbox.apply(&folder, Sandbox::rebase_onto("refs/heads/main"));
		let after = sandbox.subjects_from_the_tip(&folder);
		assert!(after == start || after == "t2\nt1\nm\nstart", "{rebased:?} left only {after:?}");
	}

	#[test]
	fn rebase_test_subject_that_the_encoding_of_the_repository_breaks_into_a_step_runs_no_program() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_a_topic("planted-encoding");
		sandbox.commit(&folder, "t3", "3\n");
		// git writes the subjects into the list of what a rebase does in the encoding that the repository names, and in
		// this one the two signs become the bytes of a new line, an x, a tab and a quote, which is a step that runs
		// what follows
		let amend = ["commit", "--amend", "--quiet"];
		let amend = Invocation::git(Effect::Writes, &folder, &amend);
		let amend = amend.option("--message", "t3\u{e461}\u{e3b2}';touch ../ran");
		assert!(sandbox.run(amend).succeeded());
		sandbox.set(&folder, "i18n.logOutputEncoding", "CP50221");
		let rebased = sandbox.apply(&folder, Sandbox::rebase_onto("refs/heads/main"));
		assert!(matches!(rebased, Ok(Done::Rebased(_))), "{rebased:?}");
		assert!(!sandbox.root().join("ran").exists(), "a program ran unasked");
	}
}
