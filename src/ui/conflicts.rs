use {
	super::{
		Gooey, OpenInTerminal,
		changeset::Changeset,
		copied::CopiedLine,
		file_row::FileRow,
		history::When,
		off::Off,
		open_menu::{Hinted, OpenMenu},
		question::Question,
		session::{NowWaits, Session},
		stashes::Listed,
	},
	crate::{
		git::{Action, InProgress, Operation, Rebase, Replayed, Repository, Stopped, TerminalCommand},
		jj::Label,
		vcs::{Commit, Conflict, Failure, FileStatus, Head, References},
	},
	gpui::{
		App, Entity, FontWeight, IntoElement, ParentElement, SharedString, Styled, Text, WeakEntity, Window, div,
		prelude::*, px, uniform_list,
	},
	gpui_component::{
		ActiveTheme, Icon, Sizable,
		button::{Button, ButtonVariants},
		h_flex,
		scroll::ScrollableElement,
		v_flex,
	},
	gpui_kit_assets::IconName,
	jiff::tz::TimeZone,
	std::{collections::BTreeSet, ffi::OsStr, ops::Range},
};

/// where the lines of a side come from
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Source {
	/// a branch, whose lines can come from any of its commits
	Branch {
		/// what stands behind "since" where the branch left the lines as they were, such as "it split from topic"
		since: SharedString,
		/// the branch whose commits a rebase has put on top of this one so far
		replayed: Option<SharedString>,
	},
	/// one commit, a stash or a patch, whose lines are all its own
	Change,
}

/// one side of every conflict of a file, by its name
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Side {
	/// what happens to it, such as "Merging into"
	pub role: SharedString,
	pub name: SharedString,
	/// the hash, the author and the day, where the side is one commit
	pub detail: Option<SharedString>,
	/// what it is called within a sentence, such as "commit 6dddb023 from topic"
	pub in_words: SharedString,
	pub source: Source,
}

impl Side {
	/// what stands between the parts of the third line
	pub const BETWEEN: &'static str = " \u{b7} ";
	const NO_BRANCH: &'static str = "a branch Git didn't record";
	const NO_COMMIT: &'static str = "a commit Git didn't record";
	const NO_SOURCE: &'static str = "a source Git didn't record";
	const NO_CHANGE: &'static str = "A change jj didn't record";

	/// one that goes by its name everywhere
	fn named(role: &'static str, name: impl Into<SharedString>) -> Self {
		let name = name.into();
		Self { role: role.into(), in_words: name.clone(), name, detail: None, source: Source::Change }
	}

	/// a side of a conflict in jj, by what jj wrote beside it, where more than two also go by their numbers
	pub fn labeled(label: &Label, place: usize, count: usize) -> Self {
		// jj itself still says revision here and there, where everything else says change
		let remark = label.remark.replace("revision", "change");
		let mut letters = remark.chars();
		let remark = letters.next().map(|first| first.to_uppercase().chain(letters).collect::<String>());
		let number = format!("Side {}", place + 1);
		let role = match remark {
			Some(remark) if count > 2 => [number, remark].join(Self::BETWEEN),
			Some(remark) => remark,
			None => number,
		};
		let (name, detail, in_words) = match &label.change {
			Some((letters, hash)) => {
				let name = if label.words.is_empty() { "(no description set)" } else { &label.words[..] };
				let detail = [&letters[..], Commit::short(hash)].join(Self::BETWEEN);
				(String::from(name), Some(detail.into()), format!("change {letters}"))
			}
			None if label.words.is_empty() => (String::from(Self::NO_CHANGE), None, format!("side {}", place + 1)),
			None => (label.words.clone(), None, label.words.clone()),
		};
		Self { role: role.into(), name: name.into(), detail, in_words: in_words.into(), source: Source::Change }
	}

	/// makes it a branch, by what stands behind "since" where it left the lines as they were
	fn since(self, since: impl Into<SharedString>) -> Self {
		let source = Source::Branch { since: since.into(), replayed: None };
		Self { source, ..self }
	}

	/// the same with the branch whose commits a rebase puts on top of it
	fn with(mut self, branch: Option<SharedString>) -> Self {
		if let Source::Branch { replayed, .. } = &mut self.source {
			*replayed = branch;
		}
		self
	}

	/// the same with what else is in it
	fn holding(self, more: String) -> Self {
		let detail = self.detail.into_iter().map(String::from).chain([more]);
		let detail = detail.collect::<Vec<_>>().join(Self::BETWEEN);
		Self { detail: Some(detail.into()), ..self }
	}

	/// two branches, which have the same lines up to where they split
	fn split(here: Self, there: Self) -> [Self; 2] {
		let [here_since, there_since] = [&there, &here].map(|other| format!("it split from {}", other.in_words));
		[here.since(here_since), there.since(there_since)]
	}

	fn quoted(words: &str) -> String {
		format!("\u{201c}{words}\u{201d}")
	}

	/// what is checked out or rebased onto, which git calls ours, and then what comes in
	pub fn both(shown: &InProgress, head: &Head, references: &References, zone: &TimeZone) -> [Self; 2] {
		let names = Names { shown, head, references, zone };
		if shown.is_of_something_else() {
			let here = match &shown.operation {
				Operation::Rebase(rebase) => names.onto(rebase),
				_ => names.here("On"),
			};
			return [here.since(Self::NO_SOURCE), Self::named("From", Self::NO_SOURCE)];
		}
		// the words of the commit or the patch, which git prepared for the next commit
		let subject = shown.subject.as_deref().map(OsStr::to_string_lossy);
		match &shown.operation {
			Operation::Merge(merged) => {
				let merged = merged.iter();
				let written = [shown.label.as_deref(), shown.subject.as_deref()];
				let merged = merged.map(|commit| names.branch("Merging", commit, written));
				let mut merged = merged.collect::<Vec<_>>();
				// of several only the last can stop, and then the others are in what it is merged into
				let there = merged.pop();
				let there = there.unwrap_or_else(|| Self::named("Merging", Self::NO_BRANCH));
				let mut here = names.here("Merging into");
				if !merged.is_empty() {
					let before = merged.iter().map(|side| &side.in_words[..]);
					let before = before.collect::<Vec<_>>().join(" and ");
					here.in_words = format!("{} with {before}", here.in_words).into();
					here = here.holding(format!("with {before} merged in"));
				}
				Self::split(here, there)
			}
			Operation::Squash(squashed) => {
				let there = squashed.as_ref().map(|squashed| {
					let written = [squashed.name.as_deref(), None];
					names.branch("Squashing", &squashed.commit, written)
				});
				let there = there.unwrap_or_else(|| Self::named("Squashing", Self::NO_BRANCH));
				Self::split(names.here("Squashing into"), there)
			}
			Operation::Rebase(rebase) => names.rebase(rebase),
			Operation::CherryPick(pick) => {
				let here = names.here("Picking onto");
				if let Some(commit) = pick.known() {
					let there = names.commit("Commit", commit);
					return [here.since(String::from(shown.short(commit))), there];
				}
				let there = match subject {
					Some(subject) => Self {
						in_words: format!("commit {}", Self::quoted(&subject)).into(),
						..Self::named("Commit", String::from(subject))
					},
					None => Self::named("Commit", Self::NO_COMMIT),
				};
				[here.since(there.in_words.clone()), there]
			}
			Operation::Revert(revert) => {
				let role = "Before the commit";
				let (short, there) = match revert.known() {
					Some(commit) => (shown.short(commit), names.commit(role, commit)),
					None => (Self::NO_COMMIT, Self::named(role, Self::NO_COMMIT)),
				};
				let there = Self { in_words: format!("the state before {short}").into(), ..there };
				[names.here("Reverting on").since(String::from(short)), there]
			}
			Operation::Stash(None) => {
				let there = Self::named("Stash", "a stash Git didn't record");
				[names.here("Applying onto").since("the stash"), there]
			}
			Operation::Stash(Some(stash)) => {
				let listed = Listed::from(stash.clone());
				let name = Self::quoted(&listed.message);
				let there = Self {
					role: match listed.branch {
						Some(branch) => format!("Stashed on {branch}").into(),
						None => "Stash".into(),
					},
					detail: Some(When::day(stash.when, zone).into()),
					in_words: format!("the stash {name}").into(),
					..Self::named("Stash", listed.message)
				};
				[names.here("Applying onto").since(name), there]
			}
			Operation::Patches => {
				let there = match subject {
					Some(subject) => Self {
						in_words: format!("the patch {}", Self::quoted(&subject)).into(),
						..Self::named("Patch", String::from(subject))
					},
					None => Self::named("Patch", "a patch without a subject"),
				};
				[names.here("Applying onto").since(there.in_words.clone()), there]
			}
			Operation::Unknown => {
				let there = Self::named("From", Self::NO_SOURCE);
				[names.here("On").since(there.in_words.clone()), there]
			}
		}
	}
}

/// everything that the name of a side is looked up in
struct Names<'app> {
	shown: &'app InProgress,
	head: &'app Head,
	references: &'app References,
	zone: &'app TimeZone,
}

impl Names<'_> {
	/// what is checked out
	fn here(&self, role: &'static str) -> Side {
		match self.head {
			Head::Branch { .. } | Head::Unborn { .. } => Side::named(role, self.head.to_string()),
			Head::Detached { commit } | Head::Change { commit, .. } => self.commit(role, commit),
		}
	}

	/// a commit by its subject, or by its hash alone where git doesn't have it anymore
	fn commit(&self, role: &'static str, commit: &str) -> Side {
		let short = String::from(self.shown.short(commit));
		let in_words = SharedString::from(format!("commit {short}"));
		let Some(known) = self.shown.known(commit) else {
			return Side::named(role, in_words);
		};
		let subject = known.subject.to_string_lossy().into_owned();
		let author = known.author.to_string_lossy().into_owned();
		let detail = [short, author, When::day(known.authored, self.zone)];
		let detail = detail.into_iter().filter(|part| !part.is_empty());
		Side {
			detail: Some(detail.collect::<Vec<_>>().join(Side::BETWEEN).into()),
			in_words: in_words.clone(),
			..match subject.is_empty() {
				true => Side::named(role, in_words),
				false => Side::named(role, subject),
			}
		}
	}

	/// a commit by the branch or the tag at it, and otherwise by itself
	/// of several names it is the one in what git wrote down about this commit: the name as it was typed, or a
	/// sentence with the name in quotes, such as `Merge branch 'topic'`
	/// where neither helps, it is the branch that mine follows, because a pull only notes down a hash
	/// what was typed also names a branch that has moved on since, as a fetch does it
	fn branch(&self, role: &'static str, commit: &str, [typed, said]: [Option<&OsStr>; 2]) -> Side {
		let references = self.references;
		let rebased = match &self.shown.operation {
			Operation::Rebase(rebase) => rebase.branch.as_ref(),
			_ => None,
		};
		let mut mine = references.branches.iter();
		let upstream = mine.find(|branch| branch.is_head || Some(&branch.name) == rebased);
		let upstream = upstream.and_then(|branch| branch.upstream.as_ref());
		let mine = references.branches.iter().filter(|branch| !branch.is_head);
		let mine = mine.map(|branch| (&branch.name, &branch.commit));
		let theirs = references.remote_branches.iter();
		let theirs = theirs.map(|branch| (&branch.name, &branch.commit));
		let followed = mine.clone().chain(theirs.clone());
		let followed = followed.filter(|(name, _)| upstream.is_some_and(|upstream| upstream.name == **name));
		let tags = references.tags.iter();
		let tags = tags.map(|tag| (&tag.name, &tag.commit));
		let mut everywhere = followed.chain(mine).chain(theirs).chain(tags);
		let names = everywhere.clone();
		let names = names.filter(|(_, at)| *at == commit);
		let names = names.map(|(name, _)| name.to_string_lossy().into_owned());
		let names = names.collect::<Vec<_>>();
		let [typed, said] = [typed, said].map(|words| words.unwrap_or_default().to_string_lossy());
		let kinds = ["refs/heads/", "refs/remotes/", "refs/tags/"];
		let short = kinds.iter().find_map(|kind| typed.strip_prefix(kind));
		let short = short.unwrap_or(&typed);
		let is_typed = |name: &&String| *name == short;
		// a pull says `branch 'main' of` a place, which is how the branch is called there
		let is_pulled = |name: &&String| {
			let mut theirs = references.remote_branches.iter();
			let mut slashes = name.match_indices('/');
			said.contains("' of ")
				&& theirs.any(|branch| branch.name.to_string_lossy() == name.as_str())
				&& slashes.any(|(at, _)| said.contains(&format!("'{}'", &name[at + 1..])))
		};
		// git writes a full name down in full
		let is_said = |name: &&String| {
			let mut kinds = kinds.iter().chain(&[""]);
			kinds.any(|kind| said.contains(&format!("'{kind}{name}'")))
		};
		let meant = names.iter().find(is_typed);
		let meant = meant.or_else(|| names.iter().find(is_pulled));
		let meant = meant.or_else(|| names.iter().find(is_said));
		// a pull that names a tag leaves it on the remote, and a branch at its commit is not what was pulled
		let is_elsewhere = said.starts_with("Merge tag '");
		match meant.or(names.first().filter(|_| !is_elsewhere)) {
			Some(name) => Side::named(role, name.clone()),
			None if everywhere.any(|(name, _)| name.to_string_lossy() == short) => Side::named(role, String::from(short)),
			None => self.commit(role, commit),
		}
	}

	/// what is checked out during a rebase, which is the branch that it is onto with the commits made so far
	fn onto(&self, rebase: &Rebase) -> Side {
		let role = "Rebasing onto";
		let onto = rebase.onto.as_ref();
		let here = onto.map(|onto| self.branch(role, onto, [rebase.onto_name.as_deref(), None]));
		let here = here.unwrap_or_else(|| Side::named(role, Side::NO_BRANCH));
		if !matches!(self.head, Head::Detached { commit } if Some(commit) != onto) {
			return here;
		}
		here.holding(match &rebase.branch {
			Some(branch) => format!("with commits from {} on top", branch.display()),
			None => String::from("with the commits made so far on top"),
		})
	}

	/// what comes in during a rebase is a commit of the rebased branch, which is the other way around than in a
	/// merge
	fn rebase(&self, rebase: &Rebase) -> [Side; 2] {
		let here = self.onto(rebase);
		let branch = rebase.branch.as_ref();
		let branch = branch.map(|branch| branch.to_string_lossy().into_owned());
		let replayed = branch.clone().map(SharedString::from);
		// a merge that is made again brings in another branch
		if let Some(merged) = &rebase.merged {
			let written = [None, self.shown.subject.as_deref()];
			let there = self.branch("Merging", merged, written);
			let [here, there] = Side::split(here, there);
			return [here.with(replayed), there];
		}
		let there = match (&rebase.commit, &branch) {
			(Some(commit), Some(branch)) => {
				let there = self.commit("Commit", commit);
				Side {
					role: format!("Commit from {branch}").into(),
					in_words: format!("{} from {branch}", there.in_words).into(),
					..there
				}
			}
			(Some(commit), None) => self.commit("Commit", commit),
			(None, _) => Side::named("From", Side::NO_SOURCE),
		};
		let from = branch.as_deref().unwrap_or(&there.in_words);
		let here = here.since(format!("it split from {from}"));
		[here.with(replayed), there]
	}
}

/// what git waits with, in the words of the heading, the banner and the panel of the working copy
pub(super) struct Waits<'app> {
	session: &'app Entity<Session>,
	shown: &'app InProgress,
	/// what is checked out or rebased onto, and what comes in
	pub sides: [Side; 2],
}

impl<'app> Waits<'app> {
	/// how tall one file of the list is, and how many are in sight before the list scrolls
	const FILE: f32 = 40.;
	const FILES_IN_SIGHT: usize = 6;
	/// more files than fit into the line of their command, however short their names are
	const FILES_IN_LINE: usize = 100;

	pub fn of(session: &'app Entity<Session>, cx: &'app App) -> Option<Self> {
		let known = session.read(cx);
		let shown = known.waits()?;
		let head = &known.status.ready()?.head;
		let none = References::default();
		let references = known.references.ready().unwrap_or(&none);
		Some(Self { session, shown, sides: Side::both(shown, head, references, &TimeZone::system()) })
	}

	/// what stands in the heading in the place of the branch
	fn title(&self) -> String {
		let [here, there] = self.sides.each_ref().map(|side| &side.in_words);
		let at = |replayed: &Replayed| match replayed.known() {
			Some(commit) => format!(" {}", self.shown.short(commit)),
			None => String::new(),
		};
		let is_known = !self.shown.is_of_something_else();
		match &self.shown.operation {
			Operation::Merge(_) if is_known => format!("Merging {there} into {here}"),
			Operation::Squash(_) => format!("Squashing {there} into {here}"),
			Operation::Rebase(rebase) => {
				let place = match &rebase.commit {
					Some(commit) => format!(" at {}", self.shown.short(commit)),
					None => String::new(),
				};
				let steps = rebase.progress;
				let steps = steps.map(|(step, steps)| format!(" ({step} of {steps})"));
				format!("Rebase stopped{place}{}", steps.unwrap_or_default())
			}
			Operation::Patches => String::from("Applying patches"),
			Operation::CherryPick(pick) => format!("Cherry-picking{}", at(pick)),
			Operation::Revert(revert) => format!("Reverting{}", at(revert)),
			Operation::Stash(_) => String::from("Applying a stash"),
			Operation::Merge(_) | Operation::Unknown => String::from("Files in conflict"),
		}
	}

	/// what happened, which names the branches or the commit
	fn happened(&self) -> String {
		let [here, there] = self.sides.each_ref().map(|side| &side.in_words);
		let subject = self.shown.subject.as_deref();
		let commit = |commit: Option<&str>| {
			let hash = commit.map(|commit| self.shown.short(commit));
			let hash = hash.map_or(String::from("a commit"), |hash| format!("commit {hash}"));
			match subject {
				Some(subject) => format!("{hash} \u{201c}{}\u{201d}", subject.display()),
				None => hash,
			}
		};
		let is_known = !self.shown.is_of_something_else();
		match &self.shown.operation {
			Operation::Merge(_) if is_known => format!("Merging {there} into {here} stopped."),
			Operation::Squash(_) => format!("Squashing {there} into {here} stopped."),
			Operation::Rebase(rebase) => {
				let branch = rebase.branch.as_ref();
				let branch = branch.map(|branch| format!(" {}", branch.display()));
				let branch = branch.unwrap_or_default();
				let place = match &rebase.commit {
					Some(at) => format!(" at {}", commit(Some(at))),
					None => String::new(),
				};
				format!("Rebasing{branch} onto {here} stopped{place}.")
			}
			Operation::Patches => format!("Applying patches to {here} stopped."),
			Operation::CherryPick(pick) => {
				format!("Cherry-picking {} onto {here} stopped.", commit(pick.known()))
			}
			Operation::Revert(Replayed { commit: Some(commit), .. }) => {
				format!("Reverting commit {} on {here} stopped.", self.shown.short(commit))
			}
			Operation::Revert(_) => format!("Reverting a commit on {here} stopped."),
			Operation::Stash(stash) => {
				let [_, side] = &self.sides;
				let stash = match stash {
					Some(_) => Side::quoted(&side.name),
					None => String::from("a stash"),
				};
				format!("Applying {stash} to {here} stopped. The stash is still in the list.")
			}
			Operation::Merge(_) | Operation::Unknown => {
				String::from("Some files are in conflict. Git has no record of what caused it.")
			}
		}
	}

	/// why git waits
	fn reason(&self) -> String {
		String::from(match (self.shown.stopped, &self.shown.operation) {
			(Stopped::Conflict, _) => {
				let files = Changeset::counted(self.shown.files.len(), "file", "files");
				return format!("Git couldn't merge {files} on its own.");
			}
			(Stopped::Solved, _) => {
				"Every conflict is resolved, but the commit still has to be made. Anything you unstage won't be in it."
			}
			(Stopped::Empty, _) => "There's nothing left to commit. The same changes are already here.",
			(Stopped::EmptyMerge, _) => {
				"This merge changes no files, but without its commit the rebase would drop the commits it brings in."
			}
			(Stopped::NotStaged, Operation::Patches) => {
				"Git couldn't apply a patch, so none of it is staged. Make its changes by hand and stage them."
			}
			(Stopped::NotStaged, _) => "What you resolved isn't staged. Stage the files once they're right.",
			(Stopped::NotStarted, _) => "Git couldn't start on this commit. Maybe one of your files is in the way.",
			(Stopped::Uncommitted, _) => {
				"The changes are staged but not committed, maybe because a hook or signing refused the commit."
			}
			(Stopped::Edit, _) => "You can change this commit now.",
			(Stopped::NotReworded, _) => {
				"This commit still has its old message, because a hook or signing refused the new one."
			}
			(Stopped::Command, _) => "A command that the rebase was told to run has failed.",
			(Stopped::Paused, _) => "It's paused between two commits.",
		})
	}

	/// how much comes after the commit that git stopped at
	fn more(&self) -> Option<String> {
		match &self.shown.operation {
			// the heading has it too, and cuts it off in a narrow column
			Operation::Rebase(rebase) => {
				let (step, steps) = rebase.progress?;
				Some(format!("This is step {step} of {steps}."))
			}
			Operation::CherryPick(replayed) | Operation::Revert(replayed) => match replayed.waiting {
				0 => None,
				1 => Some(String::from("1 more commit to go after this one.")),
				waiting => Some(format!("{waiting} more commits to go after this one.")),
			},
			_ => None,
		}
	}

	/// what kind of conflict it is, with the names of the two sides instead of git's words for them
	fn kind(&self, conflict: Conflict) -> String {
		let [here, there] = self.sides.each_ref().map(|side| &side.in_words);
		match conflict {
			Conflict::BothModified => format!("Changed in {here} and in {there}"),
			Conflict::BothAdded => format!("Added in {here} and in {there}"),
			Conflict::BothDeleted => format!("Deleted or renamed in {here} and in {there}"),
			Conflict::AddedByUs => format!("Added in {here} only"),
			Conflict::AddedByThem => format!("Added in {there} only"),
			Conflict::DeletedByUs => format!("Deleted in {here}, changed in {there}"),
			Conflict::DeletedByThem => format!("Changed in {here}, deleted in {there}"),
		}
	}

	/// what stands above the command that goes on
	fn goes_on(&self) -> &'static str {
		let command = self.shown.resume();
		let leaves_out = command.is_some_and(|command| {
			let last = command.0.last().map(|word| word.as_os_str());
			last == Some(OsStr::new("--quit"))
		});
		match (self.shown.stopped, &self.shown.operation) {
			(Stopped::Conflict | Stopped::NotStaged, _) if leaves_out => {
				"Then keep what's staged and leave out the commits after it:"
			}
			_ if leaves_out => "Keep what's staged and leave out the commits after it:",
			(Stopped::Conflict | Stopped::NotStaged, Operation::Rebase(_) | Operation::Patches) => "Then continue:",
			(Stopped::Conflict | Stopped::NotStaged, _) => "Then commit here, or continue in Terminal:",
			(Stopped::Empty, _) => "Skip this commit and continue:",
			(Stopped::EmptyMerge, _) => "Make the commit:",
			(Stopped::NotStarted, _) => "Try it again:",
			(Stopped::Paused, _) | (_, Operation::Rebase(_) | Operation::Patches) => "Continue:",
			_ => "Commit here, or continue in Terminal:",
		}
	}

	/// what stands above the command that goes back
	fn goes_back(&self) -> &'static str {
		match self.shown.operation.has_an_abort() {
			true if self.shown.moved => "Or end it here and keep the commit made since:",
			true => "Or abort and go back to how it was before:",
			false => "Or abort, which also throws away everything that's staged:",
		}
	}

	/// the commands to solve it, to go on and to go back, each below what it does
	fn commands(&self) -> impl IntoElement + use<> {
		let shown = self.shown;
		let files = shown.files.iter().map(|(path, _)| path);
		let solve = TerminalCommand::solve(files.take(Self::FILES_IN_LINE)).to_string();
		let session = self.session.downgrade();
		let whole = move |cx: &App| {
			let command = session.read_with(cx, |session, _| {
				let files = session.waits()?.files.iter().map(|(path, _)| path);
				Some(TerminalCommand::solve(files).to_string())
			});
			SharedString::from(command.ok().flatten().unwrap_or_default())
		};
		let solve = (!shown.files.is_empty()).then(|| {
			(
				"Select a file to choose its lines, or edit the files until they're right, then tell Git they're resolved:",
				CopiedLine::new("solve", solve.into()).in_one_line(whole),
			)
		});
		let line = |id: &'static str, command: TerminalCommand| CopiedLine::new(id, command.to_string().into());
		let go_on = shown.resume();
		let go_on = go_on.map(|command| (self.goes_on(), line("go on", command)));
		let abort = (self.goes_back(), line("abort", shown.operation.abort()));
		let steps = solve.into_iter().chain(go_on).chain([abort]);
		v_flex().gap_3().children(steps.map(|(words, command)| v_flex().gap_1().child(words).child(command)))
	}

	fn files(&self, cx: &App) -> impl IntoElement + use<> {
		let session = self.session.clone();
		let count = self.shown.files.len();
		let rows = uniform_list("conflicts", count, move |range: Range<usize>, _, cx| {
			let Some(waits) = Waits::of(&session, cx) else {
				return Vec::new();
			};
			let files = waits.shown.files.iter().enumerate();
			let files = files.skip(range.start).take(range.len());
			let rows = files.map(|(place, (path, conflict))| {
				let kind = SharedString::from(waits.kind(*conflict));
				v_flex()
					.id(place)
					.h(px(Self::FILE))
					.px_2()
					.justify_center()
					// a narrow column cuts the line off
					.tooltip(OpenMenu::hint(kind.clone()))
					.child(
						div()
							.whitespace_nowrap()
							.overflow_hidden()
							.text_ellipsis_middle()
							.child(Text::new(("file", place).into(), FileRow::one_line(&path.to_string_lossy()))),
					)
					.child(
						div()
							.truncate()
							.text_xs()
							.text_color(cx.theme().muted_foreground)
							.child(Text::new(("kind", place).into(), kind)),
					)
			});
			rows.collect::<Vec<_>>()
		});
		let theme = cx.theme();
		div()
			.flex_none()
			.border_1()
			.border_color(theme.border)
			.rounded(theme.radius)
			.child(rows.h(px(Self::FILE * count.min(Self::FILES_IN_SIGHT) as f32)))
	}

	fn abort_button(&self, id: &'static str, cx: &App) -> Button {
		let session = self.session.downgrade();
		Button::new(id)
			.label("Abort")
			.small()
			.flex_none()
			.debug_selector(move || String::from(id))
			// what is asked for while something runs would be about a state that is over by then
			.off(self.session.read(cx).is_busy())
			.on_click(move |_, window, cx| Session::ask_to_abort(&session, window, cx))
	}

	/// what stands in the heading of the working copy, with its buttons
	pub fn heading(&self, cx: &App) -> impl IntoElement + use<> {
		let goes_on = matches!(self.shown.operation, Operation::Rebase(_)).then(|| {
			let session = self.session.downgrade();
			Button::new("continue")
				.label("Continue")
				.small()
				.flex_none()
				.debug_selector(|| String::from("continue"))
				.off(!self.shown.can_go_on() || self.session.read(cx).is_busy())
				.on_click(move |_, _, cx| Session::go_on(&session, cx))
		});
		let shows = self.session.clone();
		h_flex()
			.flex_1()
			.min_w_0()
			.gap_2()
			.child(
				h_flex().flex_1().min_w_0().child(
					Button::new("waits")
						.label(self.title())
						.small()
						.custom(Gooey::quiet(cx))
						.flex_shrink_1()
						.min_w_0()
						// the words stay in line with the branch that stands here at other times
						.px_1()
						.ml(px(-4.))
						.font_weight(FontWeight::MEDIUM)
						.hinted("Show how to continue or abort")
						.debug_selector(|| String::from("waits"))
						// the way back to the panel from the changes of a file
						.on_click(move |_, _, cx| shows.update(cx, |_, cx| cx.emit(NowWaits))),
				),
			)
			.child(self.abort_button("abort", cx))
			.children(goes_on)
	}

	/// what stands in the place of the commit area for as long as nothing can be committed, but not
	/// for a stash
	pub fn banner(&self, cx: &App) -> Option<impl IntoElement + use<>> {
		let files = self.shown.files.len();
		if files == 0 {
			return None;
		}
		let title = Changeset::counted(files, "Unresolved Conflict", "Unresolved Conflicts");
		let text = match &self.shown.operation {
			Operation::Stash(_) => return None,
			Operation::Rebase(_) => String::from("Resolve every conflict, then continue to finish the rebase."),
			Operation::Patches => String::from("Resolve every conflict, then continue in Terminal to apply the patches."),
			Operation::Unknown => String::from("Resolve every conflict first."),
			commits => {
				format!("Resolve every conflict, then commit to finish the {commits}.")
			}
		};
		let theme = cx.theme();
		Some(
			h_flex()
				.debug_selector(|| String::from("unresolved"))
				.flex_none()
				.items_start()
				.p_3()
				.gap_3()
				.border_b_1()
				.border_color(theme.border)
				.child(Icon::new(IconName::TriangleAlert).large().flex_none().text_color(theme.warning))
				.child(
					v_flex()
						.min_w_0()
						.child(div().font_weight(FontWeight::SEMIBOLD).child(title))
						.child(div().text_sm().text_color(theme.muted_foreground).child(text)),
				),
		)
	}

	/// what stands in the place of the diff during a conflict: what happened, the files, and how to get out of it
	pub fn panel(&self, cx: &App) -> impl IntoElement + use<> {
		let theme = cx.theme();
		let why = [Some(self.reason()), self.more()];
		let why = why.into_iter().flatten().collect::<Vec<_>>().join(" ");
		let files = (!self.shown.files.is_empty()).then(|| self.files(cx));
		let names = files.is_some().then(|| {
			div()
				.text_xs()
				.text_color(theme.muted_foreground)
				.child("Paths are relative to the repository's top folder, where Terminal opens.")
		});
		let terminal = Button::new("in-terminal")
			.label("Open in Terminal")
			.small()
			.debug_selector(|| String::from("in terminal"))
			.on_click(|_, window, cx| window.dispatch_action(Box::new(OpenInTerminal), cx));
		div()
			.id("conflict-panel")
			.debug_selector(|| String::from("conflict panel"))
			.size_full()
			.overflow_y_scrollbar()
			.child(
				v_flex()
					.p_4()
					.gap_4()
					.text_sm()
					.child(
						v_flex()
							.gap_1()
							.child(
								div()
									.text_base()
									.font_weight(FontWeight::SEMIBOLD)
									.child(Text::new("happened".into(), self.happened().into())),
							)
							.child(Text::new("why".into(), why.into())),
					)
					.children(files)
					.child(self.commands())
					.child(h_flex().gap_2().child(terminal).child(self.abort_button("abort-below", cx)))
					.children(names),
			)
	}
}

/// the ways out of what git waits with
impl Session {
	/// goes back to before what waits, and asks first where work goes with it
	/// git is asked at this moment, because something can have been changed since the last refresh
	pub fn ask_to_abort(this: &WeakEntity<Self>, window: &mut Window, cx: &mut App) {
		let shown = this.read_with(cx, |session, _| {
			let shown = session.waits().filter(|_| !session.is_busy());
			shown.map(|shown| shown.operation.clone())
		});
		let Ok(Some(shown)) = shown else {
			return;
		};
		let session = this.clone();
		let look = |repository: Repository| async move {
			// the status runs programs that the repository can have come to name since
			repository.check_programs().await?;
			let now = repository.in_progress(&repository.status().await?).await?;
			let now = now.filter(|now| now.operation == shown);
			let now = now.ok_or(Failure::NoLongerInProgress)?;
			let made = repository.lost_commits(&now).await?;
			Ok((now, made))
		};
		let then = move |(now, made): (InProgress, Vec<Commit>), window: &mut Window, cx: &mut App| {
			let question = Question::abort(&now, &made);
			Self::act_after(&session, Action::Abort(now), question, window, cx);
		};
		Self::look(this, "Abort", window, cx, look, then);
	}

	/// goes on with the rebase that waits
	fn go_on(this: &WeakEntity<Self>, cx: &mut App) {
		this
			.update(cx, |session, cx| {
				if let Some(shown) = session.waits().cloned() {
					session.act(Action::ContinueRebase(shown), cx);
				}
			})
			.ok();
	}
}

impl Question {
	/// asks before an abort takes work along that is in no commit of a branch, and names every commit and file
	fn abort(shown: &InProgress, made: &[Commit]) -> Option<Self> {
		if shown.moved {
			return None;
		}
		// a file in conflict can be among the others too
		let lost = shown.files.iter().map(|(path, _)| path).chain(&shown.lost);
		let lost = lost.map(|path| (FileStatus::by_name(path), path));
		let lost = lost.collect::<BTreeSet<_>>().into_iter();
		let lost = lost.map(|(_, path)| path.to_string_lossy().into_owned());
		let rebased = match &shown.operation {
			// it is not checked out while it is rebased
			Operation::Rebase(rebase) => rebase.branch.as_ref(),
			_ => None,
		};
		let branch = rebased.map(|branch| Side::quoted(&branch.to_string_lossy()));
		let branch = branch.unwrap_or_else(|| String::from(Question::HEAD));
		let commits = (!made.is_empty()).then(|| {
			format!(
				"These commits were made since then, for example by resolving a conflict, and won't be on {branch} anymore."
			)
		});
		// some of it can be from before the operation, such as a file that git ignores
		let files =
			(lost.len() > 0).then_some("What's in these files, staged or not, is lost for good, however old it is.");
		if commits.is_none() && files.is_none() {
			return None;
		}
		let start = shown
			.operation
			.has_an_abort()
			.then(|| format!("Everything goes back to where it was before the {} began.", shown.operation));
		let text = [start.as_deref(), commits.as_deref(), files].into_iter().flatten();
		let text = text.collect::<Vec<_>>().join(" ");
		let confirm = match &shown.operation {
			Operation::Merge(_) | Operation::Squash(_) => "Abort Merge",
			Operation::Rebase(_) => "Abort Rebase",
			Operation::Patches => "Abort Patches",
			Operation::CherryPick(_) => "Abort Cherry-Pick",
			Operation::Revert(_) => "Abort Revert",
			Operation::Stash(_) | Operation::Unknown => "Abort",
		};
		Some(Self {
			items: made.iter().map(Self::named).chain(lost).collect(),
			..Self::plain("Abort and Lose These Changes?", text, confirm, Action::Abort(shown.clone()))
		})
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{Question, Side, Source, Waits},
		crate::{
			command::{Effect, Invocation},
			git::{Action, Done, InProgress, Pick, Risk},
			sandbox::Sandbox,
			ui::session::Opened,
			vcs::{Commit, Conflict},
		},
		std::{
			ffi::OsString,
			fs,
			path::{Path, PathBuf},
		},
	};

	/// what the working copy says about what waits: the heading, what happened, why, and the kind of each conflict
	struct Said {
		title: String,
		happened: String,
		reason: String,
		more: Option<String>,
		kinds: Vec<String>,
		/// what stands above the command that goes on, and above the one that goes back
		commands: [&'static str; 2],
		sides: [Side; 2],
	}

	impl Said {
		fn about(sandbox: &Sandbox, folder: &Path) -> Self {
			let mut opened = Opened::new(sandbox, folder);
			opened.until(|session| session.waits().is_some());
			let session = opened.session.clone();
			opened.cx.update(|cx| {
				let waits = Waits::of(&session, cx).expect("it waits");
				let kinds = waits.shown.files.iter();
				let kinds = kinds.map(|(_, conflict)| waits.kind(*conflict)).collect();
				Self {
					title: waits.title(),
					happened: waits.happened(),
					reason: waits.reason(),
					more: waits.more(),
					kinds,
					commands: [waits.goes_on(), waits.goes_back()],
					sides: waits.sides,
				}
			})
		}
	}

	#[test]
	fn happened_test_merge_names_both_branches_and_the_one_that_was_meant_of_two_at_a_commit() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_two_sides("merge");
		sandbox.git(&folder, &["branch", "a-twin", "topic"]);
		sandbox.stops(&folder, &["merge", "topic"]);
		let said = Said::about(&sandbox, &folder);
		assert_eq!(said.title, "Merging topic into main");
		assert_eq!(said.happened, "Merging topic into main stopped.");
		assert_eq!(said.reason, "Git couldn't merge 1 file on its own.");
		assert_eq!(said.kinds, ["Changed in main and in topic"]);
	}

	#[test]
	fn title_test_commit_that_git_wrote_down_shorter_has_one_length_everywhere() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_two_sides("short");
		sandbox.stops(&folder, &["cherry-pick", "--no-commit", "topic~1"]);
		let hash = sandbox.text(&folder, &["rev-parse", "topic~1"]);
		let short = Commit::short(&hash);
		let said = Said::about(&sandbox, &folder);
		assert_eq!(said.title, format!("Cherry-picking {short}"));
		let start = format!("Cherry-picking commit {short} ");
		assert!(said.happened.starts_with(&start), "{}", said.happened);
		let [_, there] = &said.sides;
		assert_eq!(there.in_words, format!("commit {short}"));
	}

	#[test]
	fn more_test_rebase_says_at_which_step_it_stopped() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("steps", &[("file", b"base\n")]);
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "topic"]);
		for (file, content) in [("one", "1\n"), ("file", "mine\n"), ("three", "3\n")] {
			sandbox.commit(&folder, file, content);
		}
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		sandbox.commit(&folder, "file", "theirs\n");
		sandbox.git(&folder, &["checkout", "--quiet", "topic"]);
		sandbox.stops(&folder, &["rebase", "main"]);
		let said = Said::about(&sandbox, &folder);
		assert_eq!(said.more.as_deref(), Some("This is step 2 of 3."));
		sandbox.git(&folder, &["rebase", "--abort"]);
		// a merge has no steps
		sandbox.stops(&folder, &["merge", "main"]);
		assert_eq!(Said::about(&sandbox, &folder).more, None);
	}

	#[test]
	fn kind_test_file_that_i_deleted_and_they_changed_is_said_the_right_way_around_in_a_rebase() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("sides", &[("file", b"base\n"), ("kept", b"1\n")]);
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "topic"]);
		sandbox.git(&folder, &["rm", "--quiet", "file"]);
		sandbox.git(&folder, &["commit", "--quiet", "--message=mine"]);
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		sandbox.commit(&folder, "file", "theirs\n");
		sandbox.git(&folder, &["checkout", "--quiet", "topic"]);
		let mine = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		let short = Commit::short(&mine);
		// in a merge what is checked out is what git calls ours
		sandbox.stops(&folder, &["merge", "main"]);
		let said = Said::about(&sandbox, &folder);
		assert_eq!(said.kinds, ["Deleted in topic, changed in main"]);
		sandbox.git(&folder, &["merge", "--abort"]);
		sandbox.stops(&folder, &["rebase", "main"]);
		let said = Said::about(&sandbox, &folder);
		assert_eq!(said.title, format!("Rebase stopped at {short} (1 of 1)"));
		assert_eq!(said.happened, format!("Rebasing topic onto main stopped at commit {short} \u{201c}mine\u{201d}."));
		let kind = format!("Changed in main, deleted in commit {short} from topic");
		assert_eq!(said.kinds, [kind]);
	}

	#[test]
	fn happened_test_pick_revert_squash_and_stash_say_which_commit_and_never_the_word_of_git() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_two_sides("others");
		let picked = sandbox.text(&folder, &["rev-parse", "topic~1"]);
		let picked = Commit::short(&picked);
		sandbox.stops(&folder, &["cherry-pick", "topic~1", "topic"]);
		let said = Said::about(&sandbox, &folder);
		assert_eq!(said.title, format!("Cherry-picking {picked}"));
		assert_eq!(said.happened, format!("Cherry-picking commit {picked} \u{201c}commit\u{201d} onto main stopped."));
		assert_eq!(said.kinds, [format!("Changed in main and in commit {picked}")]);
		sandbox.git(&folder, &["cherry-pick", "--abort"]);
		sandbox.stops(&folder, &["merge", "--squash", "topic"]);
		let said = Said::about(&sandbox, &folder);
		assert_eq!(said.happened, "Squashing topic into main stopped.");
		sandbox.git(&folder, &["reset", "--quiet", "--merge"]);
		let reverted = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		let reverted = Commit::short(&reverted);
		sandbox.commit(&folder, "file", "later\n");
		sandbox.stops(&folder, &["revert", "HEAD~1"]);
		let said = Said::about(&sandbox, &folder);
		assert_eq!(said.happened, format!("Reverting commit {reverted} on main stopped."));
		assert_eq!(said.kinds, [format!("Changed in main and in the state before {reverted}")]);
		sandbox.git(&folder, &["revert", "--abort"]);
		fs::write(folder.join("file"), "put aside\n").expect("written");
		sandbox.git(&folder, &["stash", "push", "--quiet", "--message=an idea"]);
		sandbox.commit(&folder, "file", "since\n");
		sandbox.stops(&folder, &["stash", "apply"]);
		let said = Said::about(&sandbox, &folder);
		assert_eq!(said.happened, "Applying \u{201c}an idea\u{201d} to main stopped. The stash is still in the list.");
		assert_eq!(said.kinds, ["Changed in main and in the stash \u{201c}an idea\u{201d}"]);
	}

	#[test]
	fn reason_test_solved_merge_says_that_the_commit_is_missing() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_two_sides("solved");
		sandbox.stops(&folder, &["merge", "topic"]);
		fs::write(folder.join("file"), "both\n").expect("written");
		sandbox.git(&folder, &["add", "file"]);
		let said = Said::about(&sandbox, &folder);
		assert!(said.reason.starts_with("Every conflict is resolved"), "{}", said.reason);
		assert!(said.kinds.is_empty());
	}

	#[test]
	fn reason_test_every_stop_without_a_conflict_says_what_is_true_of_it_and_what_goes_on() {
		let sandbox = Sandbox::new();
		let two_sides = |name: &str, on: &'static str| {
			let folder = sandbox.with_two_sides(name);
			sandbox.git(&folder, &["checkout", "--quiet", on]);
			folder
		};
		let edit = sandbox.with_steps("edit", |tip| format!("edit {tip} words\n"));
		let command = sandbox.with_steps("command", |_| String::from("exec false\n"));
		let paused = sandbox.with_steps("break", |_| String::from("break\n"));
		let reworded = sandbox.with_steps("reword", |_| String::from("break\n"));
		let tip = sandbox.text(&reworded, &["rev-parse", "topic"]);
		let todo = reworded.join(".git/rebase-merge/git-rebase-todo");
		fs::write(todo, format!("reword {tip} words\n")).expect("written");
		Sandbox::with_hook(&reworded, "commit-msg", "exit 1");
		sandbox.stops(&reworded, &["rebase", "--continue"]);
		let empty = two_sides("empty", "topic");
		sandbox.stops(&empty, &["rebase", "main"]);
		let merge = sandbox.with_a_merge_to_make_again("empty merge");
		for folder in [&empty, &merge] {
			sandbox.git(folder, &["checkout", "--quiet", "HEAD", "--", "file"]);
		}
		let unstaged = two_sides("not staged", "topic");
		sandbox.stops(&unstaged, &["rebase", "main"]);
		sandbox.git(&unstaged, &["reset", "--quiet", "--", "file"]);
		let unstaged_merge = two_sides("not staged merge", "main");
		sandbox.stops(&unstaged_merge, &["merge", "topic"]);
		sandbox.git(&unstaged_merge, &["add", "file"]);
		sandbox.git(&unstaged_merge, &["reset", "--quiet", "--", "file"]);
		let patches = two_sides("patches", "main");
		let patch = ["format-patch", "--quiet", "-1", "--output=patch", "topic~1"];
		sandbox.git(&patches, &patch);
		sandbox.stops(&patches, &["am", "patch"]);
		let in_the_way = two_sides("in the way", "main~1");
		fs::write(in_the_way.join("second"), "mine\n").expect("written");
		sandbox.stops(&in_the_way, &["cherry-pick", "topic~1", "topic"]);
		let refused = two_sides("refused", "main");
		Sandbox::with_hook(&refused, "prepare-commit-msg", "exit 1");
		sandbox.stops(&refused, &["cherry-pick", "topic"]);
		let by_hand = two_sides("by hand", "main");
		sandbox.stops(&by_hand, &["cherry-pick", "topic~1", "topic"]);
		sandbox.git(&by_hand, &["add", "file"]);
		sandbox.git(&by_hand, &["commit", "--quiet", "--message=by hand"]);
		let not_staged = "What you resolved isn't staged. Stage the files once they're right.";
		let cases = [
			(edit, "Rebase stopped at", "You can change this commit now.", "Continue:"),
			(command, "Rebase stopped (", "A command that the rebase was told to run has failed.", "Continue:"),
			(paused, "Rebase stopped (", "It's paused between two commits.", "Continue:"),
			(
				reworded,
				"Rebase stopped at",
				"This commit still has its old message, because a hook or signing refused the new one.",
				"Continue:",
			),
			(
				empty,
				"Rebase stopped at",
				"There's nothing left to commit. The same changes are already here.",
				"Skip this commit and continue:",
			),
			(
				merge,
				"Rebase stopped at",
				"This merge changes no files, but without its commit the rebase would drop the commits it brings in.",
				"Make the commit:",
			),
			(unstaged, "Rebase stopped at", not_staged, "Then continue:"),
			(unstaged_merge, "Merging topic into main", not_staged, "Then commit here, or continue in Terminal:"),
			(
				patches,
				"Applying patches",
				"Git couldn't apply a patch, so none of it is staged. Make its changes by hand and stage them.",
				"Then continue:",
			),
			(
				in_the_way,
				"Cherry-picking ",
				"Git couldn't start on this commit. Maybe one of your files is in the way.",
				"Try it again:",
			),
			(
				refused,
				"Cherry-picking ",
				"The changes are staged but not committed, maybe because a hook or signing refused the commit.",
				"Commit here, or continue in Terminal:",
			),
			(by_hand, "Cherry-picking", "It's paused between two commits.", "Continue:"),
		];
		for (folder, title, reason, goes_on) in cases {
			let said = Said::about(&sandbox, &folder);
			assert!(said.title.starts_with(title), "{}", said.title);
			assert_eq!(said.reason, reason, "{folder:?}");
			assert_eq!(said.commands[0], goes_on, "{folder:?}");
			assert!(said.kinds.is_empty(), "{folder:?}");
		}
	}

	#[test]
	fn abort_test_file_that_was_staged_before_a_stash_is_never_said_to_come_back() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_two_sides("before");
		fs::write(folder.join("file"), "put aside\n").expect("written");
		sandbox.git(&folder, &["stash", "push", "--quiet"]);
		sandbox.commit(&folder, "file", "since\n");
		fs::write(folder.join("mine"), "mine\n").expect("written");
		sandbox.git(&folder, &["add", "mine"]);
		sandbox.stops(&folder, &["stash", "apply"]);
		let question = Question::abort(&sandbox.waiting(&folder), &[]).expect("a question");
		assert_eq!(question.items, ["file", "mine"]);
		assert_eq!(question.text, "What's in these files, staged or not, is lost for good, however old it is.");
		let said = Said::about(&sandbox, &folder);
		assert_eq!(said.commands[1], "Or abort, which also throws away everything that's staged:");
		// git's own way back keeps the promise
		sandbox.git(&folder, &["reset", "--quiet", "--merge"]);
		sandbox.stops(&folder, &["merge", "topic"]);
		let question = Question::abort(&sandbox.waiting(&folder), &[]).expect("a question");
		assert_eq!(
			question.text,
			"Everything goes back to where it was before the merge began. What's in these files, staged or not, is lost for good, however old it is."
		);
		let said = Said::about(&sandbox, &folder);
		assert_eq!(said.commands[1], "Or abort and go back to how it was before:");
	}

	#[test]
	fn goes_back_test_list_in_which_i_made_a_commit_only_ends_and_loses_nothing_to_ask_about() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_two_sides("by hand");
		sandbox.stops(&folder, &["cherry-pick", "topic~1", "topic"]);
		let said = Said::about(&sandbox, &folder);
		assert_eq!(said.commands[1], "Or abort and go back to how it was before:");
		sandbox.git(&folder, &["add", "file"]);
		sandbox.git(&folder, &["commit", "--quiet", "--message=by hand"]);
		let said = Said::about(&sandbox, &folder);
		assert_eq!(said.commands[1], "Or end it here and keep the commit made since:");
		// what is staged since stays too
		fs::write(folder.join("mine"), "mine\n").expect("written");
		sandbox.git(&folder, &["add", "mine"]);
		let start = sandbox.snapshot(&folder);
		let shown = sandbox.waiting(&folder);
		assert!(Question::abort(&shown, &[]).is_none());
		let ended = sandbox.apply(&folder, Action::Abort(shown));
		assert!(matches!(ended, Ok(Done::GitSays(_))), "{ended:?}");
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn abort_test_names_every_file_once_and_every_commit_and_asks_nothing_where_nothing_goes() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_two_sides("asks");
		sandbox.stops(&folder, &["merge", "topic"]);
		let mut shown = sandbox.waiting(&folder);
		shown.files.push((PathBuf::from("a\nb"), Conflict::BothAdded));
		shown.lost = ["file", "second", "ignored"].map(PathBuf::from).to_vec();
		let commit = Commit { hash: "0123456789abcdef".repeat(4), subject: OsString::from("solved"), ..Commit::default() };
		let question = Question::abort(&shown, &[commit]).expect("a question");
		assert!(question.text.contains("won't be on \0 anymore"), "{}", question.text);
		assert_eq!(question.items, ["01234567 solved", "a\nb", "file", "ignored", "second"]);
		assert!(question.text.contains("lost for good"), "{}", question.text);
		let abort = question.answered(&[], &[]);
		assert!(matches!(abort, Some(Action::Abort(aborted)) if aborted == shown));
		let nothing = InProgress { files: Vec::new(), lost: Vec::new(), ..shown };
		assert!(Question::abort(&nothing, &[]).is_none());
	}

	#[test]
	fn abort_test_files_stand_in_the_order_of_the_list_beside_them_whatever_their_case() {
		let sandbox = Sandbox::new();
		let start = ["Zebra", "apple", "Mango", "kiwi"].map(|name| (name, &b"start\n"[..]));
		let folder = sandbox.committed("order", &start);
		let commit = |content: &str| {
			for name in ["Zebra", "apple", "Mango"] {
				fs::write(folder.join(name), content).expect("written");
			}
			sandbox.git(&folder, &["commit", "--quiet", "--all", "--message=change"]);
		};
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "topic"]);
		commit("theirs\n");
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		commit("ours\n");
		sandbox.stops(&folder, &["merge", "topic"]);
		// staged on the way, so it goes with an abort although it is in no conflict
		fs::write(folder.join("kiwi"), "staged\n").expect("written");
		sandbox.git(&folder, &["add", "kiwi"]);
		let mut opened = Opened::new(&sandbox, &folder);
		opened.until(|session| session.waits().is_some());
		let (beside, shown) = opened.session.read_with(&opened.cx, |session, _| {
			let beside = session.files().iter().map(|file| file.path.clone());
			let shown = session.waits().cloned().expect("it waits");
			(beside.collect::<Vec<_>>(), shown)
		});
		assert_eq!(beside, ["apple", "kiwi", "Mango", "Zebra"].map(PathBuf::from));
		let panel = shown.files.iter().map(|(path, _)| path.as_path());
		assert_eq!(panel.collect::<Vec<_>>(), ["apple", "Mango", "Zebra"].map(Path::new));
		let question = Question::abort(&shown, &[]).expect("a question");
		assert_eq!(question.items, ["apple", "kiwi", "Mango", "Zebra"]);
	}

	#[test]
	fn abort_test_rebase_names_every_file_that_the_yes_gives_up_and_then_nothing_refuses() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_two_sides("every file");
		sandbox.git(&folder, &["checkout", "--quiet", "topic"]);
		let start = sandbox.snapshot(&folder);
		sandbox.stops(&folder, &["rebase", "main"]);
		fs::write(folder.join("new"), "nowhere else\n").expect("written");
		sandbox.git(&folder, &["add", "new"]);
		fs::remove_file(folder.join("other")).expect("removed");
		fs::create_dir(folder.join("other")).expect("a folder");
		fs::write(folder.join("other/notes"), "nowhere else\n").expect("written");
		let shown = sandbox.waiting(&folder);
		let question = Question::abort(&shown, &[]).expect("a question");
		assert_eq!(question.items, ["file", "new", "other", "other/notes"]);
		// no branch is checked out while a rebase waits, and the one that it is about still has a name
		let solved = Question::abort(&shown, &[Commit::default()]).expect("a question");
		assert!(solved.text.contains("won't be on \u{201c}topic\u{201d} anymore"), "{}", solved.text);
		let abort = question.answered(&[], &[]).expect("an answer");
		assert_eq!(sandbox.apply(&folder, abort), Ok(Done::Quietly));
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn title_test_mark_of_a_merge_that_names_no_commit_leaves_no_hole_in_the_words() {
		let sandbox = Sandbox::new();
		// a mark that lost its content with the power, and one that a stranger made up
		for mark in ["", "ref: refs/heads/evil\n"] {
			let folder = sandbox.with_two_sides(&format!("mark {}", mark.len()));
			fs::write(folder.join(".git/MERGE_HEAD"), mark).expect("written");
			let said = Said::about(&sandbox, &folder);
			assert!(!said.title.contains("  "), "{:?}", said.title);
			assert!(!said.happened.contains("  "), "{:?}", said.happened);
		}
	}

	#[test]
	fn title_test_merged_tag_with_words_of_its_own_is_called_by_its_name() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_two_sides("tag");
		sandbox.git(&folder, &["tag", "--annotate", "--message=words", "v1", "topic"]);
		sandbox.stops(&folder, &["merge", "v1"]);
		let said = Said::about(&sandbox, &folder);
		assert_eq!(said.title, "Merging v1 into main");
		assert_eq!(said.happened, "Merging v1 into main stopped.");
	}

	/// how a test comes into a conflict in the file: what is checked out, and the commands, of which the last stops
	type Stop = (&'static str, &'static [&'static [&'static str]]);

	impl Sandbox {
		/// two branches that both changed the file, where every commit has words of its own
		fn with_named_commits(&self) -> PathBuf {
			let folder = self.repository("named");
			let commit = |file: &str, content: &str, subject: &str| {
				fs::write(folder.join(file), content).expect("written");
				self.git(&folder, &["add", "--all"]);
				let commit = Invocation::git(Effect::Writes, &folder, &["commit", "--quiet"]);
				assert!(self.run(commit.option("--message", subject)).succeeded());
			};
			commit("file", "base\n", "Begin");
			self.git(&folder, &["checkout", "--quiet", "-b", "topic"]);
			commit("file", "of topic\n", "Add the topic");
			commit("file", "of topic, later\n", "Go on with the topic");
			commit("second", "2\n", "Leave the file alone");
			self.git(&folder, &["checkout", "--quiet", "main"]);
			commit("file", "of main\n", "Change main");
			commit("third", "3\n", "Leave the file alone too");
			folder
		}

		fn stopped_by(&self, (on, commands): Stop) -> PathBuf {
			let folder = self.with_named_commits();
			self.git(&folder, &["checkout", "--quiet", on]);
			let (stops, before) = commands.split_last().expect("a command");
			for command in before {
				self.git(&folder, command);
			}
			self.stops(&folder, stops);
			folder
		}

		/// the file where the words of a side say that it is, and in nothing but these words
		fn file_of(&self, folder: &Path, side: &Side) -> Vec<u8> {
			let hash = side.detail.as_ref().and_then(|detail| {
				let hash = detail.split(" \u{b7} ").next()?;
				hash.bytes().all(|digit| digit.is_ascii_hexdigit()).then_some(hash)
			});
			let detail = side.detail.as_ref().map(|detail| detail.as_str());
			let name = match (hash, side.role.as_str()) {
				_ if detail.is_some_and(|detail| detail.ends_with(" on top")) => "HEAD".into(),
				(Some(hash), "Before the commit") => format!("{hash}^"),
				(Some(hash), _) => String::from(hash),
				(None, "Patch") => format!(":/^{}", side.name),
				(None, role) if role.starts_with("Stash") => {
					let list = self.text(folder, &["stash", "list", "--format=%H %gs"]);
					let mut stashes = list.lines().filter(|line| line.ends_with(&side.name[..]));
					let stash = stashes.next().expect("a stash of this name");
					assert_eq!(stashes.next(), None);
					String::from(stash.split(' ').next().expect("a hash"))
				}
				(None, _) => side.name.to_string(),
			};
			let commit = Invocation::git(Effect::Reads, folder, &["rev-parse", "--verify"]);
			let commit = self.run(commit.operand(name.clone()).expect("a name"));
			assert!(commit.succeeded(), "{name} is no commit: {side:?}");
			let commit = String::from_utf8(commit.output).expect("a hash");
			let show = Invocation::git(Effect::Reads, folder, &["cat-file", "blob"]);
			let show = show.operand(format!("{}:file", commit.trim_end()));
			let show = self.run(show.expect("a name"));
			assert!(show.succeeded(), "{name} has no such file: {side:?}");
			show.output
		}
	}

	impl Side {
		fn texts(&self) -> Vec<String> {
			let since = match &self.source {
				Source::Branch { since, .. } => Some(since),
				Source::Change => None,
			};
			let texts = [&self.role, &self.name, &self.in_words].into_iter();
			let texts = texts.chain(&self.detail).chain(since);
			texts.map(|text| text.to_string()).collect()
		}
	}

	/// every way to come into a conflict, with the role and the name of both sides
	const STOPS: [(Stop, [[&str; 2]; 2]); 23] = [
		// as the app names a branch to git, with another one at the same commit
		(
			("main", &[&["branch", "a-twin", "topic"], &["merge", "refs/heads/topic"]]),
			[["Merging into", "main"], ["Merging", "topic"]],
		),
		(
			("main", &[&["branch", "a-twin", "topic"], &["merge", "--squash", "refs/heads/topic"]]),
			[["Squashing into", "main"], ["Squashing", "topic"]],
		),
		(("main", &[&["merge", "topic"]]), [["Merging into", "main"], ["Merging", "topic"]]),
		(("topic", &[&["merge", "main"]]), [["Merging into", "topic"], ["Merging", "main"]]),
		(("main", &[&["pull", "--no-rebase", ".", "topic"]]), [["Merging into", "main"], ["Merging", "topic"]]),
		(("main", &[&["merge", "topic~1"]]), [["Merging into", "main"], ["Merging", "Go on with the topic"]]),
		(
			("main", &[&["checkout", "--quiet", "--detach"], &["merge", "topic"]]),
			[["Merging into", "Leave the file alone too"], ["Merging", "topic"]],
		),
		(("main", &[&["merge", "--squash", "topic"]]), [["Squashing into", "main"], ["Squashing", "topic"]]),
		(
			("main", &[&["branch", "a-twin", "topic"], &["merge", "--squash", "topic"]]),
			[["Squashing into", "main"], ["Squashing", "topic"]],
		),
		(("topic", &[&["rebase", "main"]]), [["Rebasing onto", "main"], ["Commit from topic", "Add the topic"]]),
		(("topic", &[&["rebase", "--apply", "main"]]), [["Rebasing onto", "main"], ["Commit from topic", "Add the topic"]]),
		(
			("topic", &[&["branch", "a-twin", "main"], &["rebase", "main"]]),
			[["Rebasing onto", "main"], ["Commit from topic", "Add the topic"]],
		),
		(("topic", &[&["rebase", "main~1"]]), [["Rebasing onto", "Change main"], ["Commit from topic", "Add the topic"]]),
		(
			("topic", &[&["checkout", "--quiet", "--detach"], &["rebase", "main"]]),
			[["Rebasing onto", "main"], ["Commit", "Add the topic"]],
		),
		(("main", &[&["cherry-pick", "topic~1"]]), [["Picking onto", "main"], ["Commit", "Go on with the topic"]]),
		(("main", &[&["cherry-pick", "--no-commit", "topic~2"]]), [["Picking onto", "main"], ["Commit", "Add the topic"]]),
		(
			("main", &[&["cherry-pick", "--no-commit", "topic~2", "topic~1"]]),
			[["Picking onto", "main"], ["Commit", "Add the topic"]],
		),
		(
			("topic", &[&["revert", "--no-edit", "topic~2"]]),
			[["Reverting on", "topic"], ["Before the commit", "Add the topic"]],
		),
		(
			("topic", &[&["revert", "--no-commit", "topic~2"]]),
			[["Reverting on", "topic"], ["Before the commit", "Add the topic"]],
		),
		(
			(
				"main",
				&[
					&["checkout", "--quiet", "topic", "--", "file"],
					&["stash", "push", "--quiet", "--message=an idea"],
					&["checkout", "--quiet", "topic~2"],
					&["stash", "apply"],
				],
			),
			[["Applying onto", "Add the topic"], ["Stashed on main", "an idea"]],
		),
		(
			(
				"main",
				&[
					&["checkout", "--quiet", "topic", "--", "file"],
					&["stash", "push", "--quiet"],
					&["checkout", "--quiet", "topic~2"],
					&["stash", "pop"],
				],
			),
			[["Applying onto", "Add the topic"], ["Stash", "WIP on main: "]],
		),
		// one that was put aside on no branch
		(
			(
				"main",
				&[
					&["checkout", "--quiet", "--detach"],
					&["checkout", "--quiet", "topic", "--", "file"],
					&["stash", "push", "--quiet", "--message=an idea"],
					&["checkout", "--quiet", "topic~2"],
					&["stash", "apply"],
				],
			),
			[["Applying onto", "Add the topic"], ["Stash", "an idea"]],
		),
		(
			("main", &[&["format-patch", "--quiet", "-1", "--output=../patch", "topic~2"], &["am", "--3way", "../patch"]]),
			[["Applying onto", "main"], ["Patch", "Add the topic"]],
		),
	];

	#[test]
	fn sides_test_each_operation_puts_the_right_bytes_under_the_right_name() {
		for (stop, expected) in STOPS {
			let sandbox = Sandbox::new();
			let folder = sandbox.stopped_by(stop);
			let sides = Said::about(&sandbox, &folder).sides;
			for (side, [role, name]) in sides.iter().zip(expected) {
				assert_eq!(side.role, role, "{stop:?}");
				// only git's own words for a stash have a hash in them that no test can know
				let is_named = match name.ends_with(": ") {
					true => side.name.starts_with(name),
					false => side.name == name,
				};
				assert!(is_named, "{stop:?} {side:?}");
			}
			let repository = sandbox.open(&folder);
			let shown = smol::block_on(repository.conflicted(Path::new("file")));
			let shown = shown.expect("readable").expect("lines");
			for (side, pick) in sides.iter().zip([Pick::Here, Pick::There]) {
				let picks = vec![pick; shown.conflicts.len()];
				let written = shown.with(&picks).expect("a pick for each");
				let held = sandbox.file_of(&folder, side);
				assert_eq!(String::from_utf8_lossy(&written), String::from_utf8_lossy(&held), "{stop:?} {side:?}");
			}
		}
	}

	#[test]
	fn sides_test_no_text_says_yours_theirs_ours_or_other() {
		let check = |said: Said| {
			let texts = said.sides.iter().flat_map(Side::texts);
			let texts = texts.chain([said.title, said.happened, said.reason]);
			let texts = texts.chain(said.more).chain(said.kinds);
			let texts = texts.chain(said.commands.map(String::from));
			for text in texts {
				let mut words = text.split(|letter: char| !letter.is_alphanumeric());
				let word = words.find(|word| {
					let word = word.to_lowercase();
					let banned = ["you", "your", "yours", "our", "ours", "their", "theirs", "other", "head", "current"];
					banned.contains(&&word[..])
				});
				assert_eq!(word, None, "{text}");
				assert!(!text.trim().is_empty() && !text.contains("  "), "{text:?}");
			}
		};
		for (stop, _) in STOPS {
			let sandbox = Sandbox::new();
			let folder = sandbox.stopped_by(stop);
			check(Said::about(&sandbox, &folder));
		}
		// and where git's own files don't say what comes in
		let nothing: [(Stop, &[&str]); 4] = [
			(("main", &[&["merge", "topic"]]), &["MERGE_HEAD"]),
			(("main", &[&["merge", "--squash", "topic"]]), &["SQUASH_MSG"]),
			(("main", &[&["cherry-pick", "--no-commit", "topic~2"]]), &["MERGE_LABELS"]),
			(("topic", &[&["rebase", "main"]]), &["rebase-merge/onto"]),
		];
		for (stop, files) in nothing {
			let sandbox = Sandbox::new();
			let folder = sandbox.stopped_by(stop);
			for file in files {
				fs::write(folder.join(".git").join(file), "").expect("written");
			}
			check(Said::about(&sandbox, &folder));
		}
		// only the files in conflict are left
		let sandbox = Sandbox::new();
		let folder = sandbox.stopped_by(("main", &[&["merge", "topic"]]));
		for file in ["MERGE_HEAD", "MERGE_MSG"] {
			fs::remove_file(folder.join(".git").join(file)).expect("removed");
		}
		let said = Said::about(&sandbox, &folder);
		assert_eq!(said.title, "Files in conflict");
		check(said);
	}

	#[test]
	fn sides_test_words_of_a_replayed_commit_never_pick_the_branch_it_is_rebased_onto() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_named_commits();
		sandbox.git(&folder, &["branch", "z-twin", "main"]);
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "work", "main~2"]);
		fs::write(folder.join("file"), "of work\n").expect("written");
		let commit = ["commit", "--quiet", "--all", "--message=Take 'z-twin' along"];
		sandbox.git(&folder, &commit);
		// the app rebases onto a hash, which leaves no name behind
		let main = sandbox.text(&folder, &["rev-parse", "main"]);
		let rebase = Invocation::git(Effect::Writes, &folder, &["rebase"]);
		let rebase = rebase.operand(main).expect("a hash");
		assert!(!sandbox.run(rebase).succeeded());
		let [onto, commit] = Said::about(&sandbox, &folder).sides;
		assert_eq!(onto.name, "main");
		assert_eq!(commit.name, "Take 'z-twin' along");
	}

	#[test]
	fn sides_test_second_step_of_a_rebase_says_so() {
		for (detach, words, replayed) in
			[(false, "with commits from topic on top", Some("topic")), (true, "with the commits made so far on top", None)]
		{
			let sandbox = Sandbox::new();
			let folder = sandbox.with_named_commits();
			sandbox.git(&folder, &["checkout", "--quiet", "topic"]);
			if detach {
				sandbox.git(&folder, &["checkout", "--quiet", "--detach"]);
			}
			sandbox.stops(&folder, &["rebase", "main"]);
			let [main, _] = Said::about(&sandbox, &folder).sides;
			assert_eq!((&main.name[..], &main.detail), ("main", &None));
			fs::write(folder.join("file"), "of both\n").expect("written");
			sandbox.git(&folder, &["add", "file"]);
			sandbox.stops(&folder, &["-c", "core.editor=true", "rebase", "--continue"]);
			let sides = Said::about(&sandbox, &folder).sides;
			let [main, commit] = &sides;
			assert_eq!((&main.role[..], &main.name[..]), ("Rebasing onto", "main"));
			assert_eq!(main.detail.as_deref(), Some(words));
			let Source::Branch { replayed: made, .. } = &main.source else {
				panic!("{main:?}");
			};
			assert_eq!(made.as_deref(), replayed);
			assert_eq!(commit.name, "Go on with the topic");
			assert_eq!(sandbox.file_of(&folder, main), b"of both\n");
			assert_eq!(sandbox.file_of(&folder, commit), b"of topic, later\n");
		}
	}

	#[test]
	fn sides_test_words_within_a_sentence_and_behind_since() {
		let about = |stop: Stop| {
			let sandbox = Sandbox::new();
			let folder = sandbox.stopped_by(stop);
			let short = |name: &'static str| {
				let hash = sandbox.text(&folder, &["rev-parse", name]);
				String::from(Commit::short(&hash))
			};
			let hashes = ["topic~2", "main"].map(short);
			let said = Said::about(&sandbox, &folder);
			let since = said.sides.each_ref().map(|side| match &side.source {
				Source::Branch { since, .. } => since.to_string(),
				Source::Change => String::from("-"),
			});
			let words = said.sides.each_ref().map(|side| side.in_words.to_string());
			let details = said.sides.each_ref().map(|side| {
				let detail = side.detail.as_ref();
				detail.map(|detail| detail.to_string()).unwrap_or_default()
			});
			(hashes, words, since, details)
		};
		let own = |words: [&str; 2]| words.map(String::from);
		let (_, words, since, details) = about(("main", &[&["merge", "topic"]]));
		assert_eq!(words, ["main", "topic"]);
		assert_eq!(since, ["it split from topic", "it split from main"]);
		assert_eq!(details, ["", ""]);
		let (_, words, since, _) = about(("main", &[&["merge", "--squash", "topic"]]));
		assert_eq!(words, ["main", "topic"]);
		assert_eq!(since, ["it split from topic", "it split from main"]);
		let detached: Stop = ("main", &[&["checkout", "--quiet", "--detach"], &["merge", "topic"]]);
		let ([_, main], words, since, details) = about(detached);
		assert_eq!(words, [format!("commit {main}"), String::from("topic")]);
		assert_eq!(since[1], format!("it split from commit {main}"));
		assert!(details[0].starts_with(&format!("{main} \u{b7} ")), "{details:?}");
		let ([topic, _], words, since, details) = about(("topic", &[&["rebase", "main"]]));
		assert_eq!(words, [String::from("main"), format!("commit {topic} from topic")]);
		assert_eq!(since, own(["it split from topic", "-"]));
		// the hash, the author and the day
		assert_eq!(details[1].split(" \u{b7} ").count(), 3, "{details:?}");
		let ([topic, _], words, since, _) = about(("main", &[&["cherry-pick", "topic~2"]]));
		assert_eq!(words, [String::from("main"), format!("commit {topic}")]);
		assert_eq!(since, [topic, String::from("-")]);
		let revert: Stop = ("topic", &[&["revert", "--no-edit", "topic~2"]]);
		let ([topic, _], words, since, _) = about(revert);
		assert_eq!(words[1], format!("the state before {topic}"));
		assert_eq!(since, [topic, String::from("-")]);
		let stash: Stop = (
			"main",
			&[
				&["checkout", "--quiet", "topic", "--", "file"],
				&["stash", "push", "--quiet", "--message=an idea"],
				&["checkout", "--quiet", "topic~2"],
				&["stash", "apply"],
			],
		);
		let (_, words, since, details) = about(stash);
		assert_eq!(words[1], "the stash \u{201c}an idea\u{201d}");
		assert_eq!(since, own(["\u{201c}an idea\u{201d}", "-"]));
		// the day alone
		assert_eq!(details[1].split('/').count(), 3, "{details:?}");
	}

	#[test]
	fn sides_test_merge_step_of_a_rebase_and_the_last_of_three_merged_branches() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_a_merge_to_make_again("again");
		let sides = Said::about(&sandbox, &folder).sides;
		let [here, there] = &sides;
		assert_eq!((&here.role[..], &here.name[..]), ("Rebasing onto", "base"));
		assert_eq!(there.role, "Merging");
		assert!(matches!(there.source, Source::Branch { .. }));
		for (side, stage) in [(here, ":2:file"), (there, ":3:file")] {
			let staged = sandbox.git(&folder, &["cat-file", "blob", stage]).output;
			assert_eq!(sandbox.file_of(&folder, side), staged, "{side:?}");
		}
		let sandbox = Sandbox::new();
		let folder = sandbox.with_named_commits();
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "side", "main~2"]);
		sandbox.commit(&folder, "fourth", "4\n");
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		sandbox.stops(&folder, &["merge", "side", "topic"]);
		let said = Said::about(&sandbox, &folder);
		assert_eq!(said.title, "Merging topic into main with side");
		assert_eq!(said.happened, "Merging topic into main with side stopped.");
		let [here, there] = &said.sides;
		assert_eq!(here.name, "main");
		assert_eq!(here.detail.as_deref(), Some("with side merged in"));
		let staged = sandbox.git(&folder, &["cat-file", "blob", ":3:file"]);
		assert_eq!(sandbox.file_of(&folder, there), staged.output);
	}

	impl Sandbox {
		/// the side that comes in, once its name is checked against the bytes that git has for it
		/// no name is fine, a wrong one isn't
		fn incoming(&self, folder: &Path) -> Side {
			let [_, there] = Said::about(self, folder).sides;
			if !there.in_words.contains("Git didn't record") {
				let staged = Invocation::git(Effect::Reads, folder, &["show", ":3:file"]);
				let staged = String::from_utf8_lossy(&self.run(staged).output).into_owned();
				let named = self.file_of(folder, &there);
				assert_eq!(String::from_utf8_lossy(&named), staged, "{there:?}");
			}
			there
		}

		/// main is one commit ahead of its remote branch, which has one that isn't here, and a branch of mine with an
		/// earlier name stands at that one
		fn with_a_twin_of_the_remote_branch(&self) -> PathBuf {
			let (folder, elsewhere) = self.with_remote("pulled");
			self.commit(&elsewhere, "file", "of origin\n");
			self.git(&elsewhere, &["push", "--quiet"]);
			self.git(&folder, &["fetch", "--quiet"]);
			self.git(&folder, &["branch", "--quiet", "a-twin", "origin/main"]);
			self.commit(&folder, "file", "of main\n");
			folder
		}
	}

	#[test]
	fn sides_test_pulled_branch_is_not_called_by_a_branch_of_mine_at_the_same_commit() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_a_twin_of_the_remote_branch();
		sandbox.stops(&folder, &["pull", "--no-rebase"]);
		assert_eq!(sandbox.incoming(&folder).name, "origin/main");
	}

	#[test]
	fn sides_test_pull_that_rebases_is_not_onto_a_branch_of_mine_at_the_same_commit() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_a_twin_of_the_remote_branch();
		sandbox.stops(&folder, &["pull", "--rebase"]);
		let [onto, _] = Said::about(&sandbox, &folder).sides;
		assert_eq!(onto.name, "origin/main");
	}

	#[test]
	fn sides_test_rebase_of_the_app_is_onto_the_branch_that_was_picked_and_not_its_twin() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_named_commits();
		sandbox.git(&folder, &["branch", "a-twin", "main"]);
		sandbox.git(&folder, &["checkout", "--quiet", "topic"]);
		let onto = OsString::from("refs/heads/main");
		// it stops in a conflict, whatever it says about that
		drop(sandbox.apply(&folder, Action::Rebase(onto, Risk::NeverPushed)));
		let [onto, _] = Said::about(&sandbox, &folder).sides;
		assert_eq!((&onto.role[..], &onto.name[..]), ("Rebasing onto", "main"));
	}

	#[test]
	fn sides_test_merge_with_a_message_of_mine_names_the_branch_that_was_typed() {
		// the second message names a branch that is there too and wasn't merged
		for message in ["--message=Bring it in", "--message=Drop 'a-twin' for good"] {
			let sandbox = Sandbox::new();
			let folder = sandbox.with_named_commits();
			sandbox.git(&folder, &["branch", "a-twin", "topic"]);
			let merge = Invocation::git(Effect::Writes, &folder, &["merge", message]);
			let merge = sandbox.run(merge.operand("topic").expect("a name"));
			assert!(!merge.succeeded());
			assert_eq!(sandbox.incoming(&folder).name, "topic", "{message}");
		}
	}

	#[test]
	fn sides_test_what_i_begin_while_a_rebase_is_paused_is_not_the_commit_it_paused_at() {
		let begun: [&[&'static str]; 4] = [
			&["cherry-pick", "main"],
			&["cherry-pick", "--no-commit", "main"],
			&["revert", "--no-edit", "topic~2"],
			&["stash", "apply"],
		];
		for command in begun {
			let sandbox = Sandbox::new();
			let folder = sandbox.with_two_sides("paused");
			sandbox.git(&folder, &["checkout", "--quiet", "topic"]);
			fs::write(folder.join("file"), "put aside\n").expect("written");
			sandbox.git(&folder, &["stash", "push", "--quiet", "--message=an idea"]);
			sandbox.commit(&folder, "file", "since\n");
			let steps = ["rebase", "--force-rebase", "--exec=false", "topic~1"];
			sandbox.stops(&folder, &steps);
			let tip = sandbox.text(&folder, &["rev-parse", "topic"]);
			let todo = folder.join(".git/rebase-merge/git-rebase-todo");
			fs::write(todo, format!("edit {tip} words\n")).expect("written");
			let go_on = Invocation::git(Effect::Writes, &folder, &["rebase", "--continue"]);
			sandbox.run(go_on);
			assert!(folder.join(".git/rebase-merge/amend").exists());
			sandbox.stops(&folder, command);
			sandbox.incoming(&folder);
		}
	}

	#[test]
	fn sides_test_stash_on_top_of_a_merge_that_waits_is_not_the_merged_branch() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_named_commits();
		sandbox.git(&folder, &["checkout", "--quiet", "main~2"]);
		fs::write(folder.join("file"), "put aside\n").expect("written");
		sandbox.git(&folder, &["stash", "push", "--quiet", "--message=an idea"]);
		let merge = ["merge", "--quiet", "--no-commit", "--no-ff", "main"];
		sandbox.git(&folder, &merge);
		assert!(folder.join(".git/MERGE_HEAD").exists());
		sandbox.stops(&folder, &["stash", "apply"]);
		sandbox.incoming(&folder);
	}

	#[test]
	fn sides_test_older_stash_is_not_called_by_a_newer_one_that_holds_more() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_named_commits();
		fs::write(folder.join("file"), "put aside\n").expect("written");
		sandbox.git(&folder, &["stash", "push", "--quiet", "--message=the file"]);
		fs::write(folder.join("file"), "put aside\n").expect("written");
		fs::write(folder.join("third"), "more\n").expect("written");
		sandbox.git(&folder, &["stash", "push", "--quiet", "--message=the file and third"]);
		sandbox.commit(&folder, "file", "since\n");
		sandbox.stops(&folder, &["stash", "apply", "stash@{1}"]);
		// what only the newer one has isn't here
		assert_eq!(fs::read(folder.join("third")).expect("there"), b"3\n");
		assert_ne!(sandbox.incoming(&folder).name, "the file and third");
	}

	#[test]
	fn sides_test_squash_and_staged_pick_are_no_stash_that_holds_the_same_file() {
		for (command, expected) in [
			(&["merge", "--squash", "topic"][..], ["Squashing", "topic"]),
			(&["cherry-pick", "--no-commit", "topic~1"], ["Commit", "Go on with the topic"]),
		] {
			let sandbox = Sandbox::new();
			let folder = sandbox.with_named_commits();
			sandbox.git(&folder, &["checkout", "--quiet", "topic", "--", "file"]);
			sandbox.git(&folder, &["stash", "push", "--quiet", "--message=an idea"]);
			sandbox.stops(&folder, command);
			let there = sandbox.incoming(&folder);
			assert_eq!([&there.role[..], &there.name[..]], expected);
		}
	}

	#[test]
	fn sides_test_merge_of_three_that_a_rebase_makes_again_names_the_one_that_comes_in() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_named_commits();
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "side", "main~2"]);
		sandbox.commit(&folder, "file", "of side\n");
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "calm", "main~2"]);
		sandbox.commit(&folder, "calm", "calm\n");
		sandbox.stops(&folder, &["merge", "side", "topic"]);
		sandbox.commit(&folder, "file", "solved\n");
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "base", "main~2"]);
		sandbox.commit(&folder, "base", "base\n");
		sandbox.git(&folder, &["checkout", "--quiet", "calm"]);
		sandbox.stops(&folder, &["rebase", "--rebase-merges", "base"]);
		let there = sandbox.incoming(&folder);
		assert_eq!(there.role, "Merging");
	}

	#[test]
	fn sides_test_pulled_tag_is_not_called_a_commit_by_its_own_hash() {
		let sandbox = Sandbox::new();
		let origin = sandbox.with_named_commits();
		let tag = ["tag", "--annotate", "--message=words", "v1", "topic"];
		sandbox.git(&origin, &tag);
		let folder = sandbox.root().join("clone");
		let clone = ["clone", "--quiet", "--no-tags"];
		let clone = Invocation::git(Effect::Writes, sandbox.root(), &clone).operand(&origin);
		let clone = clone.and_then(|clone| clone.operand(&folder));
		assert!(sandbox.run(clone.expect("names")).succeeded());
		// git takes no tag along for a pull that names one
		sandbox.stops(&folder, &["pull", "--no-rebase", "origin", "v1"]);
		let there = sandbox.incoming(&folder);
		let known = ["v1", "Leave the file alone"];
		assert!(known.contains(&&there.name[..]), "{there:?}");
	}

	#[test]
	fn sides_test_stash_is_not_named_where_two_of_them_hold_the_same_file() {
		// what the older one, which is applied, and the newer one have in another file
		for others in [["more\n", "3\n"], ["3\n", "more\n"], ["more\n", "even more\n"]] {
			let sandbox = Sandbox::new();
			let folder = sandbox.with_named_commits();
			for (third, message) in others.into_iter().zip(["--message=older", "--message=newer"]) {
				fs::write(folder.join("file"), "put aside\n").expect("written");
				fs::write(folder.join("third"), third).expect("written");
				sandbox.git(&folder, &["stash", "push", "--quiet", message]);
			}
			sandbox.commit(&folder, "file", "since\n");
			sandbox.stops(&folder, &["stash", "apply", "stash@{1}"]);
			let said = Said::about(&sandbox, &folder);
			let [_, there] = &said.sides;
			assert_eq!(there.name, "a stash Git didn't record", "{others:?}");
			assert_eq!(said.happened, "Applying a stash to main stopped. The stash is still in the list.");
		}
	}

	#[test]
	fn sides_test_stash_on_top_of_a_solved_pick_or_merge_has_no_words_of_that() {
		for (before, title) in
			[(&["merge", "topic"][..], "Files in conflict"), (&["cherry-pick", "topic~1"], "Cherry-picking")]
		{
			let sandbox = Sandbox::new();
			let folder = sandbox.with_named_commits();
			fs::write(folder.join("third"), "put aside\n").expect("written");
			sandbox.git(&folder, &["stash", "push", "--quiet", "--message=an idea"]);
			sandbox.commit(&folder, "third", "since\n");
			sandbox.stops(&folder, before);
			sandbox.git(&folder, &["add", "file"]);
			sandbox.stops(&folder, &["stash", "apply"]);
			let said = Said::about(&sandbox, &folder);
			assert!(said.title.starts_with(title), "{}", said.title);
			assert_eq!(said.kinds, ["Changed in main and in a source Git didn't record"]);
			// nor does it say who wrote its lines
			let repository = sandbox.open(&folder);
			let shown = smol::block_on(repository.conflicted(Path::new("third")));
			let shown = shown.expect("readable").expect("lines");
			let credits = smol::block_on(repository.credits(&shown)).expect("readable");
			assert_eq!((credits.places, credits.holder), (vec![[None, None]], None));
		}
	}

	#[test]
	fn sides_test_pulled_branch_is_not_called_by_mine_of_the_same_name() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_a_twin_of_the_remote_branch();
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "work"]);
		sandbox.git(&folder, &["branch", "--quiet", "--force", "main", "origin/main"]);
		sandbox.stops(&folder, &["pull", "--no-rebase", "origin", "main"]);
		assert_eq!(sandbox.incoming(&folder).name, "origin/main");
	}

	#[test]
	fn sides_test_branch_that_moved_since_is_still_called_by_the_name_that_was_typed() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_named_commits();
		sandbox.stops(&folder, &["merge", "topic"]);
		sandbox.git(&folder, &["branch", "--force", "topic", "topic~1"]);
		let [_, there] = Said::about(&sandbox, &folder).sides;
		assert_eq!(there.name, "topic");
	}

	#[test]
	fn sides_test_pulled_branch_is_not_called_by_mine_that_ends_in_the_same_name() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_a_twin_of_the_remote_branch();
		sandbox.git(&folder, &["branch", "--quiet", "wip/main", "origin/main"]);
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "work"]);
		sandbox.stops(&folder, &["pull", "--no-rebase", "origin", "main"]);
		assert_eq!(sandbox.incoming(&folder).name, "origin/main");
	}
}
