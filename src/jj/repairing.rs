use {
	super::{Repository, Stranded, Target},
	crate::{
		command::{Effect, Invocation},
		vcs::{Commit, Done, Failure, Field, References, Unreadable},
	},
	smol::future,
	std::{
		collections::BTreeSet,
		ffi::{OsStr, OsString},
		fs::File,
		path::Path,
		sync::Arc,
	},
};

/// something in the history that waits for a decision of mine, by what leads to it for as long as it lasts
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum About {
	/// a change with more than one version, by all of its letters
	Divergent(String),
	/// a bookmark that was moved in two places
	Bookmark(OsString),
	/// changes of mine on top of something that was replaced
	Stranded(Box<Stranded>),
	/// the same edits in a change of mine, by all of its letters, and in a commit that git made
	Twice { change: String, commit: String },
}

/// one version of a change, or one place of a bookmark
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Version {
	pub commit: Commit,
	/// when it was written last, in seconds since 1970
	pub changed: Option<i64>,
	/// the bookmarks that stand there, where one in conflict counts while it has no place but the versions of one change
	pub bookmarks: Vec<String>,
	/// the same with their remotes, as jj writes them
	pub remote_bookmarks: Vec<String>,
	/// how many changes stand on top of it
	pub on_top: usize,
	/// the remotes that have the bookmark in question there
	pub remotes: Vec<OsString>,
}

/// where changes that were left behind belong
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Onto {
	pub hash: String,
	/// what it is called
	pub name: String,
}

/// everything that a decision goes by, which has to be just as true when it is carried out
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Trouble {
	pub about: About,
	/// the versions of a change in the order of their numbers, the places of a bookmark with mine in front, my changes
	/// that were left behind with the lowest in front, or the two with the same edits, again with mine in front
	pub versions: Vec<Version>,
	/// whether a bookmark was deleted in one of the two places
	pub is_deleted: bool,
	/// what only the remote has of a bookmark that stands at one place here and at one there
	pub theirs: Vec<Commit>,
	/// where that bookmark was before both of them moved it
	pub base: Option<String>,
	/// where changes that were left behind belong
	pub onto: Option<Onto>,
	/// the old commits below them that nothing else needs, which leave the history with the rebase
	pub leftovers: Vec<Commit>,
	/// the old commits whose edits the new place doesn't have, which keeps all of the old ones in the history
	pub only_there: Vec<Commit>,
}

/// one way out of it, where the numbers are places in the list of versions
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fix {
	/// keeps one version of a change, or has the bookmark stand at one of its places
	Keep(usize),
	/// puts the edits of one version into the other, which keeps its description
	Squash { from: usize, into: usize },
	/// gives every version but one a change id of its own
	Separate,
	/// deletes the bookmark here as well
	Delete,
	/// puts my changes on top of the ones of the remote
	Rebase,
}

impl Version {
	const TEMPLATE: [&'static str; 5] = [
		"commit_id",
		"if(root, \"\", committer.timestamp().format(\"%s\"))",
		// no name has a line break in it
		"local_bookmarks.filter(|own| !own.conflict()).map(|own| stringify(own.name())).join(\"\\n\")",
		"remote_bookmarks.filter(|own| own.remote() != \"git\").map(|own| own.name() ++ \"@\" ++ own.remote()).join(\"\\n\")",
		// an empty change without a word is only there for the next edit
		"revset(commit_id ++ \":: ~ \" ++ commit_id ++ \" ~ (@ & empty() & description(exact:''))\").len()",
	];

	fn parse(fields: &[&[u8]], commits: &mut Vec<Commit>) -> Option<Self> {
		let [hash, changed, bookmarks, remote_bookmarks, on_top] = fields else {
			return None;
		};
		let hash = Field::hash(hash)?;
		let place = commits.iter().position(|commit| commit.hash == hash)?;
		let lines = |names: &[u8]| Some(str::from_utf8(names).ok()?.lines().map(String::from).collect::<Vec<_>>());
		Some(Self {
			commit: commits.swap_remove(place),
			changed: Field::seconds(changed),
			bookmarks: lines(bookmarks)?,
			remote_bookmarks: lines(remote_bookmarks)?,
			on_top: Field::number(on_top)?,
			remotes: Vec::new(),
		})
	}

	fn revset(&self) -> String {
		Target::Commit(self.commit.hash.clone()).revset()
	}

	/// the same for a command, which jj refuses once an editor saved into it
	fn as_seen(&self) -> String {
		Repository::as_seen(&self.commit.hash)
	}

	pub fn is_immutable(&self) -> bool {
		self.commit.revision.as_ref().is_some_and(|revision| revision.immutable.is_some())
	}

	/// the number that jj gives this version
	pub fn number(&self) -> usize {
		self.commit.revision.as_ref().and_then(|revision| revision.change.offset).unwrap_or(0)
	}

	/// what a decision goes by, without what every other change in the repository has a say in, such as how many
	/// letters are enough to name this one
	fn facts(&self) -> (&str, bool, &[String], &[String], usize, &[OsString]) {
		let Self { commit, bookmarks, remote_bookmarks, on_top, remotes, .. } = self;
		(&commit.hash, self.is_immutable(), bookmarks, remote_bookmarks, *on_top, remotes)
	}
}

impl Trouble {
	pub fn new(about: About, versions: Vec<Version>) -> Self {
		Self {
			about,
			versions,
			is_deleted: false,
			theirs: Vec::new(),
			base: None,
			onto: None,
			leftovers: Vec::new(),
			only_there: Vec::new(),
		}
	}

	fn is_as_agreed(&self, agreed: &Self) -> bool {
		let hashes = |commits: &[Commit]| commits.iter().map(|commit| commit.hash.clone()).collect::<Vec<_>>();
		self.about == agreed.about
			&& self.is_deleted == agreed.is_deleted
			&& self.versions.iter().map(Version::facts).eq(agreed.versions.iter().map(Version::facts))
			&& hashes(&self.theirs) == hashes(&agreed.theirs)
			&& self.base == agreed.base
			&& hashes(&self.leftovers) == hashes(&agreed.leftovers)
			&& hashes(&self.only_there) == hashes(&agreed.only_there)
			&& self.onto == agreed.onto
	}

	/// the place of a bookmark here and the one on a remote, where it has one of each and no more
	pub fn here_and_there(&self) -> Option<(&Version, &Version)> {
		match (&self.about, &self.versions[..]) {
			(About::Bookmark(_), [here, there]) if here.remotes.is_empty() && !there.remotes.is_empty() => {
				Some((here, there))
			}
			_ => None,
		}
	}

	/// whether jj would do it, which changes nothing that is immutable
	pub fn allows(&self, fix: Fix) -> bool {
		let others = |kept: usize| self.versions.iter().enumerate().filter(move |(place, _)| *place != kept);
		let is_mutable = |place: usize| self.versions.get(place).is_some_and(|version| !version.is_immutable());
		match (&self.about, fix) {
			(About::Divergent(_), Fix::Keep(kept)) => {
				kept < self.versions.len() && others(kept).all(|(_, other)| !other.is_immutable())
			}
			(About::Divergent(_), Fix::Squash { from, into }) => {
				self.versions.len() == 2 && from != into && is_mutable(from) && is_mutable(into)
			}
			(About::Divergent(_), Fix::Separate) => self.versions.iter().filter(|version| version.is_immutable()).count() < 2,
			(About::Bookmark(_), Fix::Keep(kept)) => kept < self.versions.len(),
			(About::Stranded(_), Fix::Rebase) | (About::Twice { .. }, Fix::Keep(1)) => true,
			(About::Bookmark(_), Fix::Delete) => self.is_deleted,
			(About::Bookmark(_), Fix::Rebase) => self.here_and_there().is_some_and(|(here, _)| !here.is_immutable()),
			_ => false,
		}
	}

	/// the version that keeps its change id where all of them stay, which an immutable one has to
	pub fn keeps_its_id(&self) -> usize {
		self.versions.iter().position(Version::is_immutable).unwrap_or(0)
	}

	/// what the change is called where there is room for a word
	fn short(letters: &str) -> &str {
		letters.get(..8).unwrap_or(letters)
	}

	/// what it is about, in a word or two
	pub fn what(&self) -> String {
		match &self.about {
			About::Divergent(letters) => String::from(Self::short(letters)),
			About::Bookmark(name) => name.to_string_lossy().into_owned(),
			About::Stranded(_) => match self.versions.len() {
				1 => String::from("1 change"),
				count => format!("{count} changes"),
			},
			About::Twice { change, .. } => String::from(Self::short(change)),
		}
	}

	/// the forms of its words, the last one for the undo of it, and what it is done to
	fn words(&self, fix: Fix) -> ([&'static str; 4], String) {
		let words = match (&self.about, fix) {
			(About::Divergent(_), Fix::Keep(_)) => {
				["Keeping one version of", "Kept one version of", "Keep failed:", "Keep one version of"]
			}
			(About::Twice { .. }, _) => ["Abandoning", "Abandoned", "Abandon failed:", "Abandon"],
			(_, Fix::Keep(_)) => ["Setting bookmark", "Set bookmark", "Set failed:", "Set bookmark"],
			(_, Fix::Squash { .. }) => {
				["Squashing both versions of", "Squashed both versions of", "Squash failed:", "Squash both versions of"]
			}
			(_, Fix::Separate) => {
				["Giving a new change ID to", "Gave a new change ID to", "New change ID failed:", "Give a new change ID to"]
			}
			(_, Fix::Delete) => ["Deleting bookmark", "Deleted bookmark", "Delete failed:", "Delete bookmark"],
			(_, Fix::Rebase) => ["Rebasing", "Rebased", "Rebase failed:", "Rebase"],
		};
		let what = match fix {
			Fix::Separate => format!("a version of {}", self.what()),
			_ => self.what(),
		};
		(words, what)
	}

	/// what the undo of it says
	pub(super) fn title(&self, fix: Fix) -> String {
		let ([.., does], what) = self.words(fix);
		format!("{does} {what}")
	}

	/// the three forms of its words and what it is done to
	pub(super) fn described(&self, fix: Fix) -> ([&'static str; 3], String) {
		let ([doing, done, failed, _], what) = self.words(fix);
		([doing, done, failed], what)
	}

	/// the commands of a way out, in which every version goes by its commit id, because its number is another one once
	/// anything was written anew
	fn commands(&self, fix: Fix, folder: &Path) -> Result<Vec<Invocation>, Failure> {
		if !self.allows(fix) {
			return Err(Failure::RewrittenSince);
		}
		let jj = |command: &[&'static str]| Invocation::jj(Effect::Writes, folder, command);
		let at = |place: usize| self.versions.get(place).map(Version::as_seen).unwrap_or_default();
		let every_but = |kept: usize| {
			let others = self.versions.iter().enumerate().filter(move |(place, _)| *place != kept);
			others.map(|(_, version)| version)
		};
		// jj would delete a bookmark along with the version that it stands at, and the next push would do the same on the
		// remote
		let moves = |kept: usize| -> Result<Option<Invocation>, Failure> {
			let names = every_but(kept).flat_map(|version| &version.bookmarks).collect::<BTreeSet<_>>();
			if names.is_empty() {
				return Ok(None);
			}
			let set = jj(&["bookmark", "set", "--allow-backwards"]).option("--revision", at(kept));
			Ok(Some(names.into_iter().try_fold(set, |set, name| set.operand(Repository::new_name(OsStr::new(name))))?))
		};
		Ok(match (&self.about, fix) {
			(About::Bookmark(name), Fix::Keep(kept)) => {
				let set = jj(&["bookmark", "set", "--allow-backwards"]).option("--revision", at(kept));
				vec![set.operand(Repository::new_name(name))?]
			}
			(About::Divergent(_), Fix::Keep(kept)) => {
				let abandon = every_but(kept).try_fold(jj(&["abandon"]), |abandon, other| abandon.operand(other.as_seen()))?;
				moves(kept)?.into_iter().chain([abandon]).collect()
			}
			(About::Twice { .. }, Fix::Keep(kept)) => {
				let change = every_but(kept).map(|version| version.as_seen()).collect::<String>();
				// what stands on top needs the edits, which the other one has as well
				let rebase = jj(&["rebase"]).option("--source", format!("{change}+")).option("--onto", at(kept));
				let abandon = jj(&["abandon"]).operand(change)?;
				moves(kept)?.into_iter().chain([rebase, abandon]).collect()
			}
			(About::Stranded(_), Fix::Rebase) => {
				let onto = self.onto.as_ref().ok_or(Failure::SolvedSince)?;
				let mine = self.versions.iter().map(Version::as_seen).collect::<Vec<_>>().join(" | ");
				let rebase = jj(&["rebase"]).option("--source", format!("roots({mine})"));
				let rebase = rebase.option("--onto", Repository::as_seen(&onto.hash));
				let old = self.leftovers.iter().map(|old| Repository::as_seen(&old.hash));
				// jj keeps every commit that i can change until i say so
				let abandon = old.clone().try_fold(jj(&["abandon"]), Invocation::operand)?;
				[rebase].into_iter().chain(old.len().gt(&0).then_some(abandon)).collect()
			}
			(_, Fix::Squash { from, into }) => {
				let squash = jj(&["squash", "--use-destination-message"]).option("--from", at(from));
				moves(into)?.into_iter().chain([squash.option("--into", at(into))]).collect()
			}
			(_, Fix::Separate) => {
				// in one go, because one version can stand on top of another
				let edit = jj(&["metaedit", "--update-change-id"]);
				let others = every_but(self.keeps_its_id());
				vec![others.into_iter().try_fold(edit, |edit, other| edit.operand(other.as_seen()))?]
			}
			(About::Bookmark(name), Fix::Delete) => {
				vec![jj(&["bookmark", "delete"]).operand(Repository::exactly(name))?]
			}
			(_, Fix::Rebase) => {
				let (here, there) = self.here_and_there().ok_or(Failure::MovedSince)?;
				// where the remote has other versions of what was there before, those stay behind
				let base = self.base.as_ref().map_or_else(|| there.as_seen(), |base| Target::Commit(base.clone()).revset());
				let mine = format!("roots({base}..{})", here.as_seen());
				vec![jj(&["rebase"]).option("--source", mine).option("--onto", there.as_seen())]
			}
			(_, Fix::Keep(_) | Fix::Delete) => return Err(Failure::SolvedSince),
		})
	}
}

impl Repository {
	/// what there is to decide about, or nothing once it is over
	pub async fn trouble(&self, about: &About) -> Result<Option<Trouble>, Failure> {
		let operation = self.latest_operation().await?;
		match about {
			About::Divergent(letters) => {
				let mut versions = self.versions(&operation, &Target::Change(letters.clone()).revset()).await?;
				versions.sort_by_key(Version::number);
				let hashes = versions.iter().map(|version| version.commit.hash.clone()).collect::<Vec<_>>();
				for bookmark in self.references(&operation).await?.branches {
					let others = bookmark.also_at.unwrap_or_default();
					// without another place it is in no conflict, or in one with its deletion
					if !others.is_empty() && others.iter().chain([&bookmark.commit]).all(|place| hashes.contains(place)) {
						let places = versions
							.iter_mut()
							.filter(|version| version.commit.hash == bookmark.commit || others.contains(&version.commit.hash));
						let name = bookmark.name.to_string_lossy().into_owned();
						places.for_each(|version| version.bookmarks.push(name.clone()));
					}
				}
				Ok((versions.len() > 1).then(|| Trouble::new(about.clone(), versions)))
			}
			About::Stranded(stranded) => self.stranded_trouble(&operation, stranded).await,
			About::Twice { change, commit } => {
				let versions = self.both(&operation, change, commit).await?;
				Ok((!versions.is_empty()).then(|| Trouble::new(about.clone(), versions)))
			}
			About::Bookmark(name) => {
				let references = self.references(&operation).await?;
				self.bookmark_trouble(&operation, name, &references).await
			}
		}
	}

	async fn bookmark_trouble(
		&self,
		operation: &str,
		name: &OsStr,
		references: &References,
	) -> Result<Option<Trouble>, Failure> {
		let bookmark = references.branches.iter().find(|bookmark| bookmark.name == name);
		let Some((first, others)) = bookmark.and_then(|bookmark| Some((&bookmark.commit, bookmark.also_at.as_ref()?)))
		else {
			return Ok(None);
		};
		let places = [first].into_iter().chain(others).map(|hash| Target::Commit(hash.clone()).revset());
		let mut versions = self.versions(operation, &places.collect::<Vec<_>>().join(" | ")).await?;
		for version in &mut versions {
			let there = references.remote_branches.iter();
			let there = there.filter(|there| there.is_tracked && there.commit == version.commit.hash);
			let there = there.filter_map(|there| references.place_of(there));
			let there = there.filter(|place| place.branch == References::full("refs/heads", name));
			version.remotes = there.map(|place| place.remote).collect();
		}
		versions.sort_by_key(|version| !version.remotes.is_empty());
		let mut trouble = Trouble::new(About::Bookmark(name.to_owned()), versions);
		trouble.is_deleted = others.is_empty();
		if let Some((here, there)) = trouble.here_and_there() {
			let theirs = format!("{}..{}", here.revset(), there.revset());
			trouble.theirs = self.changes_at(operation, &theirs).await?;
			let base = |folder: &Path| {
				Invocation::jj(Effect::Reads, folder, &["bookmark", "list"])
					.option("--at-operation", operation)
					.option("--template", "removed_targets.map(|commit| if(commit, commit.commit_id())).join(\" \")")
					.operand(Self::exactly(name))
			};
			let base = Self::read(self.git.runner(), base(self.folder())?).await?;
			trouble.base = Field::hash(&base);
		}
		Ok(Some(trouble))
	}

	pub(super) async fn changes_at(&self, operation: &str, revset: &str) -> Result<Vec<Commit>, Failure> {
		self.rows_at(String::from(operation), revset, &Commit::template("\"\""), 0, Self::LISTED, false).await
	}

	/// some commits with what a decision about them goes by, all from one state of the repository
	pub(super) async fn versions(&self, operation: &str, revset: &str) -> Result<Vec<Version>, Failure> {
		let more = |folder: &Path| {
			Invocation::jj(Effect::Reads, folder, &["log", "--no-graph"])
				.option("--at-operation", operation)
				.option("--revisions", revset)
				.option("--template", format!("{} ++ \"\\0\"", Self::template(&Version::TEMPLATE)))
		};
		let (commits, more) = future::zip(self.changes_at(operation, revset), self.ask(more)).await;
		let (mut commits, more) = (commits?, more?);
		let versions = Self::fields(&more, Version::TEMPLATE.len()).map(|fields| Version::parse(&fields, &mut commits));
		versions.collect::<Option<_>>().ok_or(Failure::Unreadable(Unreadable::Log))
	}

	/// carries out what i decided, but only where everything that i saw is still so
	pub(super) async fn repair(&self, agreed: &Trouble, fix: Fix, alone: &Arc<File>) -> Result<Done, Failure> {
		let now = self.trouble(&agreed.about).await?;
		if !now.is_some_and(|now| now.is_as_agreed(agreed)) {
			return Err(Failure::SolvedSince);
		}
		let before = self.latest_operation().await?;
		let seen = agreed.versions.iter().map(|version| &version.commit.hash[..]).collect::<Vec<_>>();
		for (place, command) in agreed.commands(fix, self.folder())?.into_iter().enumerate() {
			// only the first one can say that nothing was done
			let seen = if place == 0 { &seen[..] } else { &[] };
			self.run_as_seen(command, seen, alone).await?;
		}
		self.steps_since(before, None, agreed.title(fix), String::new()).await
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{About, Fix, Trouble},
		crate::{
			jj::{Action, Naming},
			sandbox::Sandbox,
			vcs::{Done, Failure},
		},
		std::{
			ffi::OsString,
			fs,
			path::{Path, PathBuf},
		},
	};

	impl Sandbox {
		pub fn jj_trouble(&self, folder: &Path, about: &About) -> Option<Trouble> {
			smol::block_on(self.open_jj(folder).trouble(about)).expect("an answer")
		}

		fn jj_repair(&self, folder: &Path, trouble: &Trouble, fix: Fix) -> Result<Done, Failure> {
			self.jj_apply(folder, Action::Repair(Box::new(trouble.clone()), fix))
		}

		/// a change that was written in two ways, each with edits and bookmarks of its own, and with one of mine on top
		/// of the second one
		fn jj_two_versions(&self) -> (PathBuf, About) {
			let (folder, _) = self.jj_clone();
			self.jj_commit(&folder, "first");
			let (one, letters) = (self.jj_id(&folder, "@-"), self.jj_change(&folder, "@-"));
			fs::write(folder.join("second"), "2").expect("written");
			self.jj(&folder, &["squash", "--message=second"]);
			self.jj(&folder, &["bookmark", "create", r#""a \"b\" c""#, "--revision=@-"]);
			self.jj_commit(&folder, "on top");
			self.jj(&folder, &["bookmark", "create", "older", "--revision", format!("commit_id({one})").leak()]);
			(folder, About::Divergent(letters))
		}

		/// a bookmark that was moved here and on the remote, with a name that a pattern would take for more
		pub fn jj_torn(&self) -> (PathBuf, About) {
			let (folder, elsewhere) = self.jj_clone();
			self.jj_commit(&folder, "mine");
			self.jj(&folder, &["bookmark", "set", "main", "--revision=@-"]);
			self.pushed_from(&elsewhere, "theirs", "theirs");
			self.jj(&folder, &["git", "fetch"]);
			(folder, About::Bookmark(OsString::from("main")))
		}
	}

	impl Trouble {
		fn subjects(&self) -> Vec<String> {
			self.versions.iter().map(|version| version.commit.words()).collect()
		}
	}

	#[test]
	fn repair_test_keeping_a_version_takes_the_bookmarks_along_and_is_one_step_back() {
		let sandbox = Sandbox::new();
		let (folder, about) = sandbox.jj_two_versions();
		let trouble = sandbox.jj_trouble(&folder, &about).expect("two versions");
		let place = |words: &str| trouble.subjects().iter().position(|subject| subject == words).expect("listed");
		let (first, second) = (place("first"), place("second"));
		assert_eq!(trouble.versions[second].bookmarks, ["a \"b\" c"]);
		assert_eq!([first, second].map(|place| trouble.versions[place].on_top), [0, 1]);
		let names = || sandbox.jj_references(&folder).branches;
		let before = names();
		let done = sandbox.jj_repair(&folder, &trouble, Fix::Keep(first)).expect("kept");
		assert_eq!(sandbox.jj_trouble(&folder, &about), None);
		let kept = &trouble.versions[first].commit.hash;
		let moved = names().into_iter().filter(|name| name.commit == *kept).map(|name| name.name);
		assert_eq!(moved.collect::<Vec<_>>(), ["a \"b\" c", "older"]);
		assert!(names().iter().all(|name| name.also_at.is_none()));
		// what was on top is still there
		assert_eq!(sandbox.jj_id(&folder, "subject(\"on top\")").len(), 40);
		sandbox.jj_apply(&folder, Action::Undo(done.back())).expect("undone");
		assert_eq!(names(), before);
		assert!(sandbox.jj_trouble(&folder, &about).expect("two again").is_as_agreed(&trouble));
	}

	#[test]
	fn repair_test_squash_brings_the_edits_of_one_into_the_other_and_separate_keeps_both() {
		let sandbox = Sandbox::new();
		let (folder, about) = sandbox.jj_two_versions();
		let trouble = sandbox.jj_trouble(&folder, &about).expect("two versions");
		let from = trouble.subjects().iter().position(|subject| subject == "second").expect("listed");
		let done = sandbox.jj_repair(&folder, &trouble, Fix::Squash { from, into: 1 - from }).expect("squashed");
		assert_eq!(sandbox.jj_trouble(&folder, &about), None);
		let about_first = "older";
		let files = sandbox.jj(&folder, &["file", "list", "--revision", about_first]).output;
		assert!(String::from_utf8_lossy(&files).contains("second"), "{files:?}");
		assert_eq!(sandbox.jj_references(&folder).branches.iter().filter(|name| name.also_at.is_some()).count(), 0);
		sandbox.jj_apply(&folder, Action::Undo(done.back())).expect("undone");
		let trouble = sandbox.jj_trouble(&folder, &about).expect("two again");
		sandbox.jj_repair(&folder, &trouble, Fix::Separate).expect("separated");
		assert_eq!(sandbox.jj_trouble(&folder, &about), None);
		for subject in ["first", "second"] {
			assert_eq!(
				sandbox.jj_id(&folder, &format!("subject(exact:{subject}) & visible_heads()::|subject(exact:{subject})")).len(),
				40
			);
		}
	}

	#[test]
	fn repair_test_what_changed_since_it_was_shown_is_refused() {
		let sandbox = Sandbox::new();
		let (folder, about) = sandbox.jj_two_versions();
		let trouble = sandbox.jj_trouble(&folder, &about).expect("two versions");
		// another change says nothing about this one, although it can make the letters longer that name it
		sandbox.jj(&folder, &["bookmark", "create", "elsewhere", "--revision=root()"]);
		assert!(sandbox.jj_trouble(&folder, &about).expect("still two").is_as_agreed(&trouble));
		sandbox.jj(&folder, &["bookmark", "create", "new", "--revision=older"]);
		let states = sandbox.jj_states(&folder);
		for fix in [Fix::Keep(0), Fix::Keep(1), Fix::Separate] {
			assert_eq!(sandbox.jj_repair(&folder, &trouble, fix), Err(Failure::SolvedSince));
		}
		assert_eq!(sandbox.jj_states(&folder), states);
	}

	#[test]
	fn allows_test_immutable_version_is_never_the_one_that_goes() {
		let sandbox = Sandbox::new();
		let (folder, about) = sandbox.jj_two_versions();
		sandbox.jj(&folder, &["config", "set", "--repo", "revset-aliases.\"immutable_heads()\"", "older"]);
		let trouble = sandbox.jj_trouble(&folder, &about).expect("two versions");
		let locked = trouble.versions.iter().position(|version| version.is_immutable()).expect("one of them");
		assert!(trouble.allows(Fix::Keep(locked)) && !trouble.allows(Fix::Keep(1 - locked)));
		assert!(!trouble.allows(Fix::Squash { from: locked, into: 1 - locked }));
		assert!(!trouble.allows(Fix::Squash { from: 1 - locked, into: locked }));
		assert_eq!(trouble.keeps_its_id(), locked);
		assert_eq!(sandbox.jj_repair(&folder, &trouble, Fix::Keep(1 - locked)), Err(Failure::RewrittenSince));
		sandbox.jj_repair(&folder, &trouble, Fix::Separate).expect("separated");
		assert_eq!(sandbox.jj_trouble(&folder, &about), None);
	}

	#[test]
	fn repair_test_current_change_as_the_version_that_goes_or_stays() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("current");
		fs::write(folder.join("edit"), "1").expect("written");
		sandbox.jj_divergent(&folder);
		let about = About::Divergent(sandbox.jj_change(&folder, "@"));
		let trouble = sandbox.jj_trouble(&folder, &about).expect("two versions");
		let current = sandbox.jj_id(&folder, "@");
		let place = trouble.versions.iter().position(|version| version.commit.hash == current).expect("listed");
		let done = sandbox.jj_repair(&folder, &trouble, Fix::Keep(1 - place)).expect("kept");
		assert_eq!(sandbox.jj_trouble(&folder, &about), None);
		sandbox.jj_apply(&folder, Action::Undo(done.back())).expect("undone");
		assert_eq!(sandbox.jj_id(&folder, "@"), current);
		// an edit that is saved on the way makes it another version, which was not the one on screen
		let trouble = sandbox.jj_trouble(&folder, &about).expect("two again");
		fs::write(folder.join("edit"), "2").expect("written");
		assert_eq!(sandbox.jj_repair(&folder, &trouble, Fix::Keep(0)), Err(Failure::SolvedSince));
		let trouble = sandbox.jj_trouble(&folder, &about).expect("two still");
		let current = sandbox.jj_id(&folder, "@");
		let place = trouble.versions.iter().position(|version| version.commit.hash == current).expect("listed");
		sandbox.jj_repair(&folder, &trouble, Fix::Keep(place)).expect("kept");
		assert_eq!(fs::read(folder.join("edit")).expect("there"), b"2");
	}

	#[test]
	fn repair_test_bookmark_in_conflict_goes_to_either_place_or_gets_the_work_of_both() {
		for (fix, expected) in [(Fix::Keep(0), "mine"), (Fix::Keep(1), "commit"), (Fix::Rebase, "mine")] {
			let sandbox = Sandbox::new();
			let (folder, about) = sandbox.jj_torn();
			let trouble = sandbox.jj_trouble(&folder, &about).expect("two places");
			assert_eq!(trouble.subjects(), ["mine", "commit"]);
			assert_eq!(trouble.versions[1].remotes, ["origin"]);
			assert_eq!(trouble.theirs.iter().map(|change| change.words()).collect::<Vec<_>>(), ["commit"]);
			assert!(!trouble.is_deleted && !trouble.allows(Fix::Delete));
			let done = sandbox.jj_repair(&folder, &trouble, fix).expect("solved");
			assert_eq!(sandbox.jj_trouble(&folder, &about), None, "{fix:?}");
			let subject =
				sandbox.jj(&folder, &["log", "--no-graph", "--revisions=main", "--template=description.first_line()"]);
			assert_eq!(String::from_utf8_lossy(&subject.output), expected);
			let below =
				sandbox.jj(&folder, &["log", "--no-graph", "--revisions=main- & subject(exact:commit)", "--template=\"+\""]);
			assert_eq!(below.output == b"+", fix == Fix::Rebase);
			sandbox.jj_apply(&folder, Action::Undo(done.back())).expect("undone");
			assert!(sandbox.jj_trouble(&folder, &about).expect("torn again").is_as_agreed(&trouble));
		}
	}

	#[test]
	fn repair_test_bookmark_deleted_here_and_moved_there() {
		let sandbox = Sandbox::new();
		let (folder, elsewhere) = sandbox.jj_clone();
		sandbox
			.jj_apply(
				&folder,
				Action::Name(Naming::Create {
					name: crate::jj::Named::Bookmark(OsString::from("aside")),
					target: crate::jj::Target::Current,
				}),
			)
			.expect("made");
		sandbox.jj(&folder, &["bookmark", "delete", "main"]);
		sandbox.pushed_from(&elsewhere, "theirs", "theirs");
		sandbox.jj(&folder, &["git", "fetch"]);
		let about = About::Bookmark(OsString::from("main"));
		let trouble = sandbox.jj_trouble(&folder, &about).expect("in conflict");
		assert!(trouble.is_deleted && trouble.allows(Fix::Delete) && !trouble.allows(Fix::Rebase));
		assert_eq!(trouble.subjects(), ["commit"]);
		let done = sandbox.jj_repair(&folder, &trouble, Fix::Delete).expect("deleted");
		assert_eq!(sandbox.jj_trouble(&folder, &about), None);
		assert!(sandbox.jj_references(&folder).branches.iter().all(|name| name.name != "main"));
		sandbox.jj_apply(&folder, Action::Undo(done.back())).expect("undone");
		let trouble = sandbox.jj_trouble(&folder, &about).expect("again");
		sandbox.jj_repair(&folder, &trouble, Fix::Keep(0)).expect("taken");
		assert!(sandbox.jj_references(&folder).branches.iter().any(|name| name.name == "main" && name.also_at.is_none()));
	}

	#[test]
	fn trouble_test_bookmark_with_three_places_lists_them_all_and_offers_no_rebase() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("three");
		// beside each other, because jj itself takes the newer one of two in a line
		for name in ["one", "two", "three", "four"] {
			sandbox.jj(&folder, &["new", if name == "one" { "@" } else { "subject(one)" }]);
			sandbox.jj_commit(&folder, name);
		}
		sandbox.jj(&folder, &["bookmark", "create", "torn", "--revision=subject(one)"]);
		let base =
			String::from_utf8(sandbox.jj(&folder, &["operation", "log", "--no-graph", "--limit=1", "--template=id"]).output)
				.expect("text");
		for name in ["two", "three", "four"] {
			let (at, revision) = (format!("--at-operation={base}"), format!("--revision=subject({name})"));
			sandbox.jj(&folder, &[at.leak(), "bookmark", "set", "--allow-backwards", "torn", revision.leak()]);
		}
		let about = About::Bookmark(OsString::from("torn"));
		let trouble = sandbox.jj_trouble(&folder, &about).expect("torn");
		let mut subjects = trouble.subjects();
		subjects.sort();
		assert_eq!(subjects, ["four", "three", "two"]);
		assert!(trouble.here_and_there().is_none() && !trouble.allows(Fix::Rebase));
		sandbox.jj_repair(&folder, &trouble, Fix::Keep(2)).expect("solved");
		assert_eq!(sandbox.jj_trouble(&folder, &about), None);
		assert_eq!(sandbox.jj_id(&folder, "torn"), trouble.versions[2].commit.hash);
	}
}
