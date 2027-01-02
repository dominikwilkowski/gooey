use {
	super::{About, Repository, Target, Trouble, Version, repairing::Onto},
	crate::{
		command::{Effect, Invocation},
		vcs::{Commit, DraftFile, Failure, Field, References},
	},
	smol::future,
	std::{
		collections::{BTreeMap, BTreeSet},
		ffi::OsString,
		path::Path,
	},
};

/// what took the commits away that changes of mine stand on
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cause {
	/// a bookmark of a remote stands at other commits now
	Rewritten,
	/// what they stand on is in the trunk by now, as other commits
	Merged,
	/// git moved a bookmark of mine, and nothing else
	LeftBehind,
}

/// changes of mine that stand on something that is not the newest anymore, as a fetch or git left them
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Stranded {
	pub cause: Cause,
	/// the bookmark that moved or was merged
	pub name: OsString,
	/// where that one is, which is nowhere for one of mine
	pub remote: Option<OsString>,
	/// the commit that it stood at before
	pub was: String,
	/// my changes, each by all of its letters
	pub changes: Vec<String>,
	/// the commits that they stood on right after it, because they wait for nothing once i put them anywhere else
	pub stands_on: BTreeSet<String>,
}

/// what an operation made of the bookmarks: each by its name and its remote, which is empty for mine, with its commit
/// where it has only one
type Places = BTreeMap<(String, String), Option<String>>;

/// what a look at the newest operations found
#[derive(Clone, Debug, Default)]
pub struct Found {
	/// the newest operation that was looked at, from which the next look goes on
	pub operation: Option<String>,
	/// everything that was found so far, also what is over, because an undo can bring it back
	pub known: Vec<About>,
	/// the ones that wait for a decision now
	pub waiting: Vec<About>,
}

impl Stranded {
	/// where the changes belong
	pub(super) fn onto(&self) -> String {
		match (self.cause, &self.remote) {
			(Cause::Merged, _) => String::from("trunk()"),
			(_, Some(remote)) => Target::RemoteBookmark { remote: remote.clone(), name: self.name.clone() }.every(),
			(_, None) => Target::Bookmark(self.name.clone()).every(),
		}
	}

	/// my changes as far as they are not on top of the new place, and not a part of it
	pub(super) fn mine(&self, onto: &str) -> String {
		let changes = self.changes.iter().map(|letters| Target::Change(letters.clone()).revset()).collect::<Vec<_>>();
		format!("({}) ~ ::commit_id({onto}) ~ commit_id({onto})::", changes.join(" | "))
	}
}

impl About {
	/// how it is called in the file with what i left as it is, in one line
	fn key(&self) -> Option<String> {
		let key = match self {
			Self::Stranded(stranded) => {
				let Stranded { cause, name, remote, was, .. } = stranded.as_ref();
				format!("{cause:?} {was} {} {}", remote.as_deref().unwrap_or_default().display(), name.display())
			}
			Self::Twice { change, commit } => format!("Twice {change} {commit}"),
			Self::Divergent(_) | Self::Bookmark(_) => return None,
		};
		Some(key)
	}
}

impl Repository {
	/// how many of the operations that can leave something behind are looked at, which is for a repository that was
	/// not open for long
	const LOOKS: usize = 5;
	/// how many bookmarks are asked about after the trunk moved, each of which takes a merge that is only tried
	const TRIED: usize = 20;
	/// how many decisions to leave something as it is are remembered
	const LEFT: usize = 100;

	/// looks at what was fetched or done with git since the last look, and at what is known to wait already
	pub async fn left_behind(&self, now: String, since: Found) -> Result<Found, Failure> {
		let Found { operation: seen, mut known, .. } = since;
		let newest = self.operations(&now, Self::OPERATIONS).await?;
		let since = newest.iter().take_while(|operation| Some(&operation.id) != seen.as_ref());
		let looked = since.filter_map(|operation| {
			let is_git = operation.description.starts_with("import git ");
			let can_leave = is_git || operation.description.starts_with("fetch from git remote");
			// one that brought two states together has no single one before it
			let [before] = &operation.parents[..] else { return None };
			can_leave.then_some((before, &operation.id, is_git))
		});
		// from the oldest one on, so that the last of them is the newest one here as well as after the next look
		let looked = looked.take(Self::LOOKS).collect::<Vec<_>>();
		for (before, after, is_git) in looked.into_iter().rev() {
			for about in self.left_by(before, after, is_git).await? {
				if !known.contains(&about) {
					known.push(about);
				}
			}
		}
		let left = self.left().read().1;
		let mut waiting = Vec::new();
		for about in &known {
			let is_left = about.key().is_some_and(|key| left.lines().any(|line| line == key));
			if !is_left && self.trouble(about).await?.is_some() {
				waiting.push(about.clone());
			}
		}
		Ok(Found { operation: Some(now), known, waiting })
	}

	/// what i left as it is, which is beside the drafts
	fn left(&self) -> DraftFile {
		DraftFile::new(self.git.git_directory(), "left")
	}

	/// remembers that i want something to stay as it is
	pub fn leave(&self, about: &About) -> Result<(), Failure> {
		let Some(key) = about.key() else {
			return Ok(());
		};
		let (file, was) = (self.left(), self.left().read());
		let lines = was.1.lines().filter(|line| *line != key).collect::<Vec<_>>();
		let newest = lines.len().saturating_sub(Self::LEFT - 1);
		let lines = lines.into_iter().skip(newest).chain([&key[..]]).collect::<Vec<_>>().join("\n");
		Ok(file.keep(&was, &(String::new(), lines))?)
	}

	/// what one operation left behind, which was a fetch or took over what git did
	async fn left_by(&self, before: &str, after: &str, is_git: bool) -> Result<Vec<About>, Failure> {
		let ((were, are), (trunk_was, trunk)) = future::zip(
			future::zip(self.places(before), self.places(after)),
			future::zip(self.hashes(before, "trunk()"), self.hashes(after, "trunk()")),
		)
		.await;
		let (were, are, trunk_was, trunk) = (were?, are?, trunk_was?, trunk?);
		let mut found = Vec::new();
		for ((name, remote), was) in &were {
			let (Some(was), Some(Some(now))) = (was, are.get(&(name.clone(), remote.clone()))) else {
				continue;
			};
			// one of mine only moves by git where no fetch brought it along
			let cause = match (remote.is_empty(), is_git) {
				(false, _) => Cause::Rewritten,
				(true, true) => Cause::LeftBehind,
				(true, false) => continue,
			};
			// a fetch in the terminal brings mine along with the one of the remote, and only that one was rewritten then
			let follows = are.iter().any(|(key, place)| {
				key.0 == *name && !key.1.is_empty() && place.as_ref() == Some(now) && were.get(key) != Some(place)
			});
			if was == now || (cause == Cause::LeftBehind && follows) {
				continue;
			}
			let remote = Some(OsString::from(remote)).filter(|remote| !remote.is_empty());
			let was = was.clone();
			found.extend(self.stranded(cause, OsString::from(name), remote, was, (before, after)).await?);
		}
		if let ([trunk_was], [trunk]) = (&trunk_was[..], &trunk[..])
			&& trunk_was != trunk
		{
			let mut asked = BTreeSet::new();
			for ((name, remote), tip) in self.tips(&were, &are, after).await? {
				// mine comes before the one of the remote, and both are the same story
				if !asked.insert(tip.clone()) {
					continue;
				}
				// one that was in there before says nothing about what came now
				if self.holds(trunk, &tip).await? && !self.holds(trunk_was, &tip).await? {
					let remote = Some(OsString::from(remote)).filter(|remote| !remote.is_empty());
					found.extend(self.stranded(Cause::Merged, OsString::from(name), remote, tip, (before, after)).await?);
				}
			}
		}
		let found = found.into_iter().map(|stranded| About::Stranded(Box::new(stranded)));
		let twice = if is_git { self.twice(before, after).await? } else { None };
		Ok(found.chain(twice).collect())
	}

	/// the bookmarks that can have been merged: the ones of mine that the trunk doesn't have as they are, and the ones
	/// that are gone from their remote since
	async fn tips(&self, were: &Places, are: &Places, after: &str) -> Result<Vec<((String, String), String)>, Failure> {
		// only one with something on top can have left that behind
		let open = "bookmarks() & mutable() ~ ::trunk() & ::((mutable() ~ (empty() & description(exact:\"\")))-)";
		let open = self.hashes(after, open).await?;
		let mine = are.iter().filter(|((_, remote), _)| remote.is_empty());
		let mine = mine.filter_map(|(key, commit)| Some((key.clone(), commit.clone()?)));
		let mine = mine.filter(|(_, commit)| open.contains(commit));
		let gone = were.iter().filter(|(key, _)| !key.1.is_empty() && !are.contains_key(key));
		let gone = gone.filter_map(|(key, commit)| Some((key.clone(), commit.clone()?)));
		Ok(mine.chain(gone).take(Self::TRIED).collect())
	}

	/// where every bookmark was in one state of the repository
	async fn places(&self, operation: &str) -> Result<Places, Failure> {
		let parts = [
			"stringify(name)",
			"if(remote, stringify(remote))",
			"if(normal_target, normal_target.commit_id())",
			// one that was deleted here is listed for as long as its remote has it
			"if(present, \"+\", \"-\")",
		];
		let listed = self.list(operation, &["bookmark", "list", "--all-remotes"], &Self::template(&parts)).await?;
		let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
		let places = Self::fields(&listed, parts.len()).filter(|fields| fields[1] != b"git" && fields[3] == b"+");
		Ok(places.map(|fields| ((text(fields[0]), text(fields[1])), Field::hash(fields[2]))).collect())
	}

	/// the commits that a revset stands for in one state of the repository
	pub(super) async fn hashes(&self, operation: &str, revset: &str) -> Result<Vec<String>, Failure> {
		let log = |folder: &Path| {
			Invocation::jj(Effect::Reads, folder, &["log", "--no-graph", "--template=commit_id ++ \"\\n\""])
				.option("--at-operation", operation)
				.option("--revisions", revset)
		};
		let found = self.ask(log).await?;
		Ok(found.split(|byte| *byte == b'\n').filter_map(Field::hash).collect())
	}

	fn any_of<'hash>(hashes: impl IntoIterator<Item = &'hash String>) -> String {
		let each = hashes.into_iter().map(|hash| format!("commit_id({hash})")).collect::<Vec<_>>();
		if each.is_empty() { String::from("none()") } else { format!("({})", each.join(" | ")) }
	}

	/// my changes that stood on top of something that was replaced, where they don't stand on what took its place
	async fn stranded(
		&self,
		cause: Cause,
		name: OsString,
		remote: Option<OsString>,
		was: String,
		(before, after): (&str, &str),
	) -> Result<Option<Stranded>, Failure> {
		let mut stranded = Stranded { cause, name, remote, was, changes: Vec::new(), stands_on: BTreeSet::new() };
		let [onto] = &self.hashes(after, &stranded.onto()).await?[..] else {
			return Ok(None);
		};
		let was = &stranded.was;
		// without any the old place is a part of the new one, as after every usual push and merge
		let replaced = self.hashes(after, &format!("roots(commit_id({onto})..commit_id({was}))")).await?;
		if replaced.is_empty() {
			return Ok(None);
		}
		// an empty change without a word is only there for the next edit
		let on_top =
			format!("{}:: ~ ::commit_id({was}) ~ (empty() & description(exact:\"\")) & mutable()", Self::any_of(&replaced));
		let on_top = self.changes_at(before, &on_top).await?;
		if on_top.is_empty() || on_top.len() == Self::LISTED {
			return Ok(None);
		}
		stranded.changes = on_top.iter().filter_map(Commit::change).map(String::from).collect();
		let mine = stranded.mine(onto);
		stranded.stands_on = self.hashes(after, &format!("roots({mine})-")).await?.into_iter().collect();
		if stranded.stands_on.is_empty() {
			return Ok(None);
		}
		// git leaves the files alone, so what they had can be a part of the new commit or of my current change already
		for head in self.hashes(after, &format!("heads({mine})")).await? {
			let current = self.hashes(after, &format!("@ ~ ({mine})::")).await?;
			for place in current.iter().chain([onto]) {
				if self.holds(place, &head).await? {
					return Ok(None);
				}
			}
		}
		Ok(Some(stranded))
	}

	/// what there is to decide about my changes, as long as they still stand where they were left
	pub(super) async fn stranded_trouble(
		&self,
		operation: &str,
		stranded: &Stranded,
	) -> Result<Option<Trouble>, Failure> {
		let Ok([onto]) = <[Version; 1]>::try_from(self.versions(operation, &stranded.onto()).await?) else {
			return Ok(None);
		};
		let name = match stranded.cause {
			// the trunk mostly is the main bookmark of a remote, and there can be others at the same commit
			Cause::Merged => {
				let names = onto.remote_bookmarks.iter().filter_map(|name| name.split('@').next());
				let usual = References::TRUNKS.into_iter().find(|usual| names.clone().any(|name| name == *usual));
				String::from(usual.or_else(|| names.clone().next()).unwrap_or("trunk()"))
			}
			Cause::Rewritten | Cause::LeftBehind => stranded.name.to_string_lossy().into_owned(),
		};
		let onto = Onto { hash: onto.commit.hash, name };
		let mine = stranded.mine(&onto.hash);
		let stands_on = self.hashes(operation, &format!("roots({mine})-")).await?;
		if stands_on.into_iter().collect::<BTreeSet<_>>() != stranded.stands_on {
			return Ok(None);
		}
		// a merge would lose its other parents, which have work that isn't in the new place
		let beside = format!("roots({mine})- ~ ::commit_id({})", stranded.was);
		if !self.hashes(operation, &beside).await?.is_empty() {
			return Ok(None);
		}
		let mut versions = self.versions(operation, &mine).await?;
		let is_clear = |version: &Version| {
			let revision = version.commit.revision.as_ref();
			revision.is_some_and(|revision| revision.immutable.is_none() && !revision.is_divergent())
		};
		if versions.is_empty() || !versions.iter().all(is_clear) {
			return Ok(None);
		}
		versions.reverse();
		let (onto_hash, was) = (&onto.hash, &stranded.was);
		let old = format!("(commit_id({onto_hash})..commit_id({was}))");
		// the bookmark that was merged goes with its commits, and the remote keeps its own until it's deleted there
		let merged = match (stranded.cause, &stranded.remote) {
			(Cause::Merged, None) => {
				let merged = Target::Bookmark(stranded.name.clone()).every();
				format!("({merged} | remote_{merged})")
			}
			_ => String::from("none()"),
		};
		let needed = format!(
			"::((((bookmarks() | remote_bookmarks()) ~ {merged} | tags() | working_copies()) ~ ({mine})::) | \
			 (visible_heads() ~ ({mine})::) ~ {old})"
		);
		let old = self.versions(operation, &format!("{old} & ::visible_heads() & mutable() ~ {needed}")).await?;
		// another bookmark of mine at the same commit would go as well
		let is_named = old.iter().flat_map(|old| &old.bookmarks).any(|name| {
			stranded.cause != Cause::Merged || stranded.remote.is_some() || *name != stranded.name.to_string_lossy()
		});
		let mut leftovers = if is_named { Vec::new() } else { old.into_iter().map(|old| old.commit).collect() };
		let mut only_there = Vec::new();
		if stranded.cause != Cause::Merged && !leftovers.is_empty() {
			// whoever pushed the new version can have thrown one of them away without knowing
			let new = self.changes_at(operation, &format!("commit_id({was})..commit_id({onto_hash})")).await?;
			for old in &leftovers {
				let is_again = |new: &Commit| {
					let is_from_then = new.authored.is_some() && new.authored == old.authored;
					(is_from_then && new.author == old.author && new.email == old.email)
						|| (new.change().is_some() && new.change() == old.change())
				};
				if !new.iter().any(is_again) && !self.holds(onto_hash, &old.hash).await? {
					only_there.push(old.clone());
				}
			}
			// without the others these would be written anew
			if !only_there.is_empty() {
				leftovers.clear();
			}
		}
		let about = About::Stranded(Box::new(stranded.clone()));
		Ok(Some(Trouble { onto: Some(onto), leftovers, only_there, ..Trouble::new(about, versions) }))
	}

	/// whether a commit has all of what another one brings, which a merge of both says without making one
	async fn holds(&self, place: &str, brought: &str) -> Result<bool, Failure> {
		let tree =
			Invocation::git(Effect::Reads, self.folder(), &["log", "--max-count=1", "--format=%T"]).operand(place)?;
		// the first commit of all can have been amended, and then the two have nothing in common
		let options = ["merge-tree", "--write-tree", "--no-messages", "--allow-unrelated-histories"];
		let trial = Invocation::git(Effect::Writes, self.folder(), &options).operand(place)?.operand(brought)?;
		let (tree, merged) = future::zip(Self::read(self.git.runner(), tree), self.git.trial_merge(trial)).await;
		let (tree, (merged, is_clean)) = (tree?, merged?);
		Ok(is_clean && Field::hash(tree.trim_ascii_end()).is_some_and(|tree| tree == merged))
	}

	/// the change that was the current one before git committed, where the commit of git has the very same edits
	async fn twice(&self, before: &str, after: &str) -> Result<Option<About>, Failure> {
		let Some(change) = self.changes_at(before, "@ & mutable() ~ empty()").await?.pop() else {
			return Ok(None);
		};
		let Some(letters) = change.change().map(String::from) else {
			return Ok(None);
		};
		let beside = format!("({0}-)+ ~ {0}", Target::Change(letters.clone()).revset());
		let (were, are) = future::zip(self.hashes(before, &beside), self.hashes(after, &beside)).await;
		let were = were?;
		for commit in are?.into_iter().filter(|commit| !were.contains(commit)) {
			if !self.both(after, &letters, &commit).await?.is_empty() {
				return Ok(Some(About::Twice { change: letters, commit }));
			}
		}
		Ok(None)
	}

	/// both of them with mine in front, as long as they have the same parents and the same files
	pub(super) async fn both(&self, operation: &str, change: &str, commit: &str) -> Result<Vec<Version>, Failure> {
		let mine = self.versions(operation, &Target::Change(String::from(change)).revset()).await?;
		let theirs = self.versions(operation, &format!("commit_id({commit}) & ::visible_heads()")).await?;
		let versions = mine.into_iter().chain(theirs).collect::<Vec<_>>();
		let [mine, theirs] = &versions[..] else {
			return Ok(Vec::new());
		};
		if mine.is_immutable() || mine.commit.hash == theirs.commit.hash {
			return Ok(Vec::new());
		}
		let about = Invocation::git(Effect::Reads, self.folder(), &["log", "--no-walk=unsorted", "--format=%T %P"]);
		let about = about.operand(&mine.commit.hash)?.operand(&theirs.commit.hash)?;
		let about = Self::read(self.git.runner(), about).await?;
		let lines = about.trim_ascii_end().split(|byte| *byte == b'\n').collect::<Vec<_>>();
		let is_same = matches!(&lines[..], [one, other] if one == other);
		// the same goes for a merge on top of mine
		let beside = format!("(commit_id({0})+)- ~ commit_id({0})", mine.commit.hash);
		let is_apart = is_same && self.hashes(operation, &beside).await?.is_empty();
		Ok(if is_apart { versions } else { Vec::new() })
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{Cause, Found, Stranded},
		crate::{
			jj::{About, Action, Fix, Trouble},
			sandbox::Sandbox,
			vcs::{Done, Failure},
		},
		std::{
			fs,
			path::{Path, PathBuf},
			slice,
		},
	};

	impl Sandbox {
		/// looks at everything that happened since another look
		fn jj_left_behind(&self, folder: &Path, since: Found) -> Found {
			let repository = self.open_jj(folder);
			let now = smol::block_on(repository.latest_operation()).expect("a state");
			smol::block_on(repository.left_behind(now, since)).expect("an answer")
		}

		/// the same once that branch was written anew with git and fetched
		pub fn jj_rewritten(&self, has_bookmark: bool) -> PathBuf {
			let (folder, elsewhere) = self.jj_built_on_theirs(has_bookmark);
			fs::write(elsewhere.join("theirs"), "2").expect("written");
			self.git(&elsewhere, &["commit", "--quiet", "--all", "--amend", "--message=better"]);
			self.git(&elsewhere, &["push", "--quiet", "--force"]);
			self.jj(&folder, &["git", "fetch"]);
			folder
		}

		/// a clone with a branch of somebody else, and with two changes of mine on top of it
		fn jj_built_on_theirs(&self, has_bookmark: bool) -> (PathBuf, PathBuf) {
			let (folder, elsewhere) = self.jj_clone();
			self.git(&elsewhere, &["switch", "--quiet", "--create", "feature"]);
			self.commit(&elsewhere, "theirs", "1");
			self.git(&elsewhere, &["push", "--quiet", "--set-upstream", "origin", "feature"]);
			self.jj(&folder, &["git", "fetch"]);
			self.jj(&folder, &["new", "feature@origin"]);
			self.jj_commit(&folder, "one");
			self.jj_commit(&folder, "two");
			if has_bookmark {
				self.jj(&folder, &["bookmark", "create", "mine", "--revision=@-"]);
			}
			(folder, elsewhere)
		}

		fn jj_solve(&self, folder: &Path, trouble: &Trouble, fix: Fix) -> Done {
			self.jj_apply(folder, Action::Repair(Box::new(trouble.clone()), fix)).expect("solved")
		}

		/// whether the first commit is below the second one
		fn jj_is_below(&self, folder: &Path, one: &str, other: &str) -> bool {
			let revset = format!("--revisions=({one}) & ::({other})");
			!self.jj(folder, &["log", "--no-graph", "--template=commit_id", revset.leak()]).output.is_empty()
		}
	}

	impl Found {
		#[track_caller]
		fn only(&self) -> (&About, &Stranded) {
			let [about] = &self.waiting[..] else { panic!("{:?}", self.waiting) };
			let About::Stranded(stranded) = about else { panic!("{about:?}") };
			(about, stranded)
		}
	}

	#[test]
	fn left_behind_test_rewritten_branch_below_my_changes_with_and_without_a_bookmark() {
		for has_bookmark in [true, false] {
			let sandbox = Sandbox::new();
			let folder = sandbox.jj_rewritten(has_bookmark);
			let found = sandbox.jj_left_behind(&folder, Found::default());
			let (about, stranded) = found.only();
			assert_eq!((stranded.cause, &stranded.name, stranded.changes.len()), (Cause::Rewritten, &"feature".into(), 2));
			let trouble = sandbox.jj_trouble(&folder, about).expect("something to decide");
			let subjects = trouble.versions.iter().map(|version| version.commit.words()).collect::<Vec<_>>();
			assert_eq!(subjects, ["one", "two"]);
			assert_eq!(trouble.leftovers.len(), usize::from(has_bookmark));
			let done = sandbox.jj_solve(&folder, &trouble, Fix::Rebase);
			assert!(sandbox.jj_is_below(&folder, "feature@origin", "subject(two)"));
			assert!(
				sandbox
					.jj(&folder, &["log", "--revisions=conflicts()", "--no-graph", "--template=commit_id"])
					.output
					.is_empty()
			);
			assert_eq!(sandbox.jj_left_behind(&folder, found.clone()).waiting, []);
			// what the old version leaves is gone, and one undo has all of it back
			let old = format!("commit_id({}) & ::visible_heads()", stranded.was);
			assert!(!sandbox.jj_is_below(&folder, &old, "visible_heads()"));
			sandbox.jj_apply(&folder, Action::Undo(done.back())).expect("undone");
			assert_eq!(sandbox.jj_left_behind(&folder, found.clone()).waiting, found.waiting);
		}
	}

	#[test]
	fn left_behind_test_commit_that_the_new_version_does_not_have_stays() {
		let sandbox = Sandbox::new();
		let (folder, elsewhere) = sandbox.jj_built_on_theirs(true);
		sandbox.git(&elsewhere, &["reset", "--quiet", "--hard", "HEAD~1"]);
		fs::write(elsewhere.join("instead"), "1").expect("written");
		sandbox.git(&elsewhere, &["add", "."]);
		sandbox.git(&elsewhere, &["commit", "--quiet", "--message=instead", "--date=2001-02-03T04:05:06Z"]);
		sandbox.git(&elsewhere, &["push", "--quiet", "--force"]);
		sandbox.jj(&folder, &["git", "fetch"]);
		let found = sandbox.jj_left_behind(&folder, Found::default());
		let (about, stranded) = found.only();
		let trouble = sandbox.jj_trouble(&folder, about).expect("something to decide");
		assert_eq!((trouble.leftovers.len(), trouble.only_there.len()), (0, 1));
		sandbox.jj_solve(&folder, &trouble, Fix::Rebase);
		assert!(sandbox.jj_is_below(&folder, "feature@origin", "subject(two)"));
		assert!(sandbox.jj_is_below(&folder, &format!("commit_id({})", stranded.was), "visible_heads()"));
	}

	#[test]
	fn left_behind_test_merge_of_mine_keeps_its_other_parent() {
		let sandbox = Sandbox::new();
		let (folder, elsewhere) = sandbox.jj_built_on_theirs(true);
		sandbox.jj(&folder, &["new", "main"]);
		sandbox.jj_commit(&folder, "apart");
		sandbox.jj(&folder, &["rebase", "--source=subject(one)", "--onto=feature@origin", "--onto=subject(apart)"]);
		fs::write(elsewhere.join("theirs"), "2").expect("written");
		sandbox.git(&elsewhere, &["commit", "--quiet", "--all", "--amend", "--message=better"]);
		sandbox.git(&elsewhere, &["push", "--quiet", "--force"]);
		sandbox.jj(&folder, &["git", "fetch"]);
		assert_eq!(sandbox.jj_left_behind(&folder, Found::default()).waiting, []);
	}

	#[test]
	fn left_behind_test_usual_push_merge_and_changes_that_i_moved_since_are_nothing_to_decide() {
		let sandbox = Sandbox::new();
		let (folder, elsewhere) = sandbox.jj_built_on_theirs(true);
		sandbox.pushed_from(&elsewhere, "more", "more");
		sandbox.git(&elsewhere, &["switch", "--quiet", "main"]);
		sandbox.git(&elsewhere, &["merge", "--quiet", "--no-ff", "--message=merge", "feature"]);
		sandbox.git(&elsewhere, &["push", "--quiet"]);
		sandbox.jj(&folder, &["git", "fetch"]);
		assert_eq!(sandbox.jj_left_behind(&folder, Found::default()).known, []);
		sandbox.git(&elsewhere, &["switch", "--quiet", "feature"]);
		sandbox.git(&elsewhere, &["commit", "--quiet", "--amend", "--message=better"]);
		sandbox.git(&elsewhere, &["push", "--quiet", "--force"]);
		sandbox.jj(&folder, &["git", "fetch"]);
		// it stands on a commit that the main branch has as well, which is no reason to move it
		let found = sandbox.jj_left_behind(&folder, Found::default());
		assert_eq!(found.waiting, [], "{found:?}");
	}

	#[test]
	fn left_behind_test_squashed_branch_goes_on_from_the_trunk_and_takes_the_merged_ones_away() {
		for is_deleted in [false, true] {
			let sandbox = Sandbox::new();
			let (folder, elsewhere) = sandbox.jj_clone();
			for name in ["a", "b"] {
				fs::write(folder.join(name), name).expect("written");
				sandbox.jj(&folder, &["commit", "--message", name]);
			}
			sandbox.jj(&folder, &["bookmark", "create", "topical", "--revision=@-"]);
			sandbox.jj(&folder, &["git", "push", "--bookmark=topical"]);
			fs::write(folder.join("c"), "c").expect("written");
			sandbox.jj(&folder, &["commit", "--message=on top"]);
			sandbox.git(&elsewhere, &["fetch", "--quiet"]);
			sandbox.git(&elsewhere, &["merge", "--quiet", "--squash", "origin/topical"]);
			sandbox.git(&elsewhere, &["commit", "--quiet", "--message=squashed"]);
			sandbox.git(&elsewhere, &["push", "--quiet"]);
			if is_deleted {
				sandbox.git(&elsewhere, &["push", "--quiet", "origin", "--delete", "topical"]);
			}
			sandbox.jj(&folder, &["git", "fetch"]);
			let found = sandbox.jj_left_behind(&folder, Found::default());
			let (about, stranded) = found.only();
			assert_eq!((stranded.cause, stranded.remote.is_some()), (Cause::Merged, is_deleted));
			let trouble = sandbox.jj_trouble(&folder, about).expect("something to decide");
			assert_eq!(trouble.onto.as_ref().map(|onto| &onto.name[..]), Some("main"));
			assert_eq!(trouble.leftovers.len(), if is_deleted { 0 } else { 2 });
			let done = sandbox.jj_solve(&folder, &trouble, Fix::Rebase);
			assert!(sandbox.jj_is_below(&folder, "main@origin", "subject(\"on top\")"));
			assert!(!sandbox.jj_is_below(&folder, "subject(exact:\"a\")", "visible_heads()"));
			assert!(sandbox.jj_references(&folder).branches.iter().all(|name| name.name != "topical"));
			sandbox.jj_apply(&folder, Action::Undo(done.back())).expect("undone");
			assert!(sandbox.jj_trouble(&folder, about).is_some());
		}
	}

	#[test]
	fn left_behind_test_branch_that_git_amended_leaves_my_change_until_i_say_leave_it() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("amended");
		sandbox.jj_commit(&folder, "base");
		sandbox.jj(&folder, &["bookmark", "create", "branch", "--revision=@-"]);
		fs::write(folder.join("mine"), "1").expect("written");
		sandbox.jj(&folder, &["commit", "--message=on top"]);
		sandbox.git(&folder, &["switch", "--quiet", "branch"]);
		sandbox.git(&folder, &["commit", "--quiet", "--amend", "--message=amended"]);
		sandbox.jj(&folder, &["status"]);
		let found = sandbox.jj_left_behind(&folder, Found::default());
		let (about, stranded) = found.only();
		assert_eq!((stranded.cause, &stranded.name), (Cause::LeftBehind, &"branch".into()));
		let trouble = sandbox.jj_trouble(&folder, about).expect("something to decide");
		sandbox.open_jj(&folder).leave(about).expect("remembered");
		assert_eq!(sandbox.jj_left_behind(&folder, Found::default()).waiting, []);
		let done = sandbox.jj_solve(&folder, &trouble, Fix::Rebase);
		assert!(sandbox.jj_is_below(&folder, "branch", "subject(\"on top\")"));
		sandbox.jj_apply(&folder, Action::Undo(done.back())).expect("undone");
		// nothing is done once the branch is somewhere else again
		sandbox.jj(&folder, &["bookmark", "set", "branch", "--allow-backwards", "--revision=subject(\"on top\")"]);
		let refused = sandbox.jj_apply(&folder, Action::Repair(Box::new(trouble), Fix::Rebase));
		assert_eq!(refused, Err(Failure::SolvedSince));
	}

	#[test]
	fn left_behind_test_commit_of_git_with_all_of_my_edits_or_with_only_some() {
		for has_all in [true, false] {
			let sandbox = Sandbox::new();
			let folder = sandbox.jj_repository("twice");
			sandbox.jj_commit(&folder, "base");
			fs::write(folder.join("one"), "1").expect("written");
			fs::write(folder.join("two"), "2").expect("written");
			sandbox.jj(&folder, &["describe", "--message=mine"]);
			let change = sandbox.jj_change(&folder, "@");
			sandbox.git(&folder, &["add", if has_all { "." } else { "one" }]);
			sandbox.git(&folder, &["commit", "--quiet", "--message=with git"]);
			sandbox.jj(&folder, &["status"]);
			let found = sandbox.jj_left_behind(&folder, Found::default());
			if !has_all {
				assert_eq!(found.waiting, []);
				continue;
			}
			let commit = sandbox.jj_id(&folder, "subject(\"with git\")");
			let about = About::Twice { change, commit };
			assert_eq!(found.waiting, slice::from_ref(&about));
			let trouble = sandbox.jj_trouble(&folder, &about).expect("both");
			let done = sandbox.jj_solve(&folder, &trouble, Fix::Keep(1));
			assert_eq!(sandbox.jj_trouble(&folder, &about), None);
			assert_eq!(fs::read(folder.join("two")).expect("still there"), b"2");
			sandbox.jj_apply(&folder, Action::Undo(done.back())).expect("undone");
			// an edit of the older one makes them two different things
			sandbox.jj(&folder, &["edit", "subject(mine)"]);
			fs::write(folder.join("one"), "3").expect("written");
			sandbox.jj(&folder, &["status"]);
			assert_eq!(sandbox.jj_trouble(&folder, &about), None);
		}
	}
}
