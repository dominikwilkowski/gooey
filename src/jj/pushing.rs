use {
	super::{Named, Repository, Target},
	crate::{
		command::{Effect, Invocation},
		vcs::{Commit, Failure, Field, Unreadable},
	},
	smol::channel::Receiver,
	std::{
		ffi::{OsStr, OsString},
		fs::File,
		path::Path,
		sync::Arc,
	},
};

/// one bookmark on its way to a remote
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Push {
	pub remote: OsString,
	pub bookmark: OsString,
	pub how: How,
}

/// what happens to the bookmark before it is pushed
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum How {
	AsItIs,
	MoveTo(Target),
	/// it begins at this change
	New(Target),
}

/// what a push brings to a remote
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Outgoing {
	/// the newest first, as in the history
	pub changes: Vec<Commit>,
	/// how many commits the bookmark of the remote doesn't lead to anymore afterwards
	pub replaces: usize,
}

/// what there is to choose from before a push of a change
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Offer {
	/// the change that a bookmark is moved to
	pub change: Commit,
	/// the closest bookmarks at or below it, the ones that nobody can move too, with how many changes it is away
	pub closest: Vec<(OsString, usize)>,
	/// what jj calls a new bookmark for the change, by my own setting
	pub name: String,
}

impl Push {
	/// the commit that the bookmark stands at once it is pushed
	fn revset(&self) -> String {
		match &self.how {
			How::AsItIs => format!("bookmarks({})", Repository::exactly(&self.bookmark)),
			How::MoveTo(target) | How::New(target) => target.revset(),
		}
	}
}

impl Repository {
	/// how many changes of a push are listed, because the first one of a repository can bring all that there is
	pub const LISTED: usize = 1000;
	/// the current change, or the one below it while the current one is only there for the next edit
	pub(super) const CURRENT: &'static str =
		"coalesce(@ ~ (empty() & description(exact:\"\") & ~merges() & ~root()), @- ~ root(), @)";

	/// a name as jj takes it where it would read a pattern
	pub(super) fn exactly(name: &OsStr) -> String {
		format!("exact:{}", Invocation::quoted(&name.to_string_lossy()))
	}

	/// what can be pushed of a change, and of the current one where none is named, or of the one below it while the
	/// current one is only there for the next edit
	pub async fn offer(&self, change: Option<&Target>) -> Result<Offer, Failure> {
		let change = change.map_or_else(|| String::from(Self::CURRENT), Target::revset);
		let change = self.changes(&change, 1).await?.pop().ok_or(Failure::RewrittenSince)?;
		let here = format!("commit_id({})", change.hash);
		let template = format!(
			"local_bookmarks.filter(|bookmark| !bookmark.conflict()).map(|bookmark| stringify(bookmark.name()) ++ \"\\0\" ++ \
			 revset(commit_id ++ \"..{}\").len() ++ \"\\0\").join(\"\")",
			change.hash
		);
		let closest = format!("heads(::{here} & bookmarks())");
		let log = |folder: &Path| {
			let log = Invocation::jj(Effect::Reads, folder, &["log", "--no-graph"]);
			log.option("--revisions", closest).option("--template", template)
		};
		let listed = self.ask(log).await?;
		let closest = Self::fields(&listed, 2).map(|fields| {
			let [name, count] = fields[..] else {
				return None;
			};
			Some((Field::name(name)?, Field::number(count)?))
		});
		let mut closest = closest.collect::<Option<Vec<_>>>().ok_or(Failure::Unreadable(Unreadable::References))?;
		closest.sort_by(|(one, near), (other, far)| (near, one).cmp(&(far, other)));
		let named =
			self.ask(|folder| Invocation::jj(Effect::Reads, folder, &["config", "get", "templates.git_push_bookmark"]));
		let named = String::from_utf8(named.await?).map_err(|_| Failure::Unreadable(Unreadable::References))?;
		let log = |folder: &Path| {
			let log = Invocation::jj(Effect::Reads, folder, &["log", "--no-graph"]);
			log.option("--revisions", here).option("--template", String::from(named.trim()))
		};
		// a template of mine that doesn't work leaves the name to me, and every other bookmark can still be pushed
		let name = self.ask(log).await.map(|name| String::from_utf8_lossy(&name).into_owned()).unwrap_or_default();
		Ok(Offer { change, closest, name })
	}

	/// what a push would bring, as far as the last fetch knows
	pub async fn outgoing(&self, push: &Push) -> Result<Outgoing, Failure> {
		let (remote, to) = (Self::exactly(&push.remote), push.revset());
		let changes = format!("remote_bookmarks(remote={remote})..({to})");
		let there = format!("remote_bookmarks({}, remote={remote})", Self::exactly(&push.bookmark));
		let changes = self.changes(&changes, Self::LISTED).await?;
		let replaces = self.changes(&format!("({to})..{there}"), Self::LISTED).await?.len();
		Ok(Outgoing { changes, replaces })
	}

	/// undoes the operations behind this one after a remote refused to go along, unless something else happened since
	/// what i wrote into a file meanwhile stays, because the files are left alone
	pub(super) async fn take_back(&self, before: &str, seen: &str, alone: &Arc<File>) {
		if self.latest_operation().await.is_ok_and(|now| now == seen) {
			let back = ["operation", "restore", "--ignore-working-copy"];
			if let Ok(back) = Invocation::jj(Effect::Writes, self.folder(), &back).operand(before) {
				self.run_quietly(back, alone).await.ok();
			}
		}
	}

	pub(super) async fn is_nowhere(&self, revset: String) -> Result<bool, Failure> {
		let log = |folder: &Path| Invocation::jj(Effect::Reads, folder, &["log", "--no-graph", "--template=commit_id"]);
		Ok(self.ask(|folder| log(folder).option("--revisions", revset)).await?.is_empty())
	}

	/// moves the bookmark or makes it, and has the remote take it over
	pub(super) async fn push(&self, push: &Push, alone: &Arc<File>, stopped: &Receiver<()>) -> Result<(), Failure> {
		let bookmark = Self::exactly(&push.bookmark);
		let asked = |command: &[&'static str]| Invocation::jj(Effect::Writes, self.folder(), command);
		let to_remote = asked(&["git", "push"]).option("--remote", Self::exactly(&push.remote));
		// one that was deleted here would be deleted there too, and for one that never was jj says that all went well
		if !matches!(push.how, How::New(_)) {
			let here = format!("bookmarks({bookmark})");
			if self.is_nowhere(here.clone()).await? {
				return Err(Failure::NameGone);
			}
			// a fetch can have moved it while this waited, and jj takes it back from there with no more than a warning
			if let How::MoveTo(target) = &push.how
				&& !self.is_nowhere(format!("{here} ~ ::{}", target.revset())).await?
			{
				return Err(Failure::MovedSince);
			}
		}
		let name = Named::Bookmark(push.bookmark.clone());
		// jj makes no new bookmark on a remote that it isn't told to track there
		if !matches!(push.how, How::New(_)) && self.is_nowhere(name.on(&push.remote)).await? {
			self.track(&name, &push.remote, true, alone).await?;
		}
		let mut moved = None;
		let to_remote = match &push.how {
			How::AsItIs => to_remote.option("--bookmark", bookmark),
			How::MoveTo(target) => {
				self.check_that_it_is_one(target).await?;
				let moves = asked(&["bookmark", "move"]).option("--to", target.revset()).operand(bookmark.clone())?;
				let before = self.latest_operation().await?;
				self.run_quietly(moves, alone).await?;
				moved = self.operations("@", 1).await?.pop().filter(|newest| newest.id != before);
				to_remote.option("--bookmark", bookmark)
			}
			How::New(target) => {
				self.check_that_it_is_one(target).await?;
				let name = Invocation::quoted(&push.bookmark.to_string_lossy());
				to_remote.option("--named", format!("{name}={}", target.revset()))
			}
		};
		match self.push_to(to_remote, &push.remote, alone, stopped).await {
			// it can have landed by then
			Err(Failure::Stopped) => Err(Failure::Stopped),
			Err(refused) => {
				// a push that did nothing leaves the bookmark where it was
				if let Some(moved) = moved
					&& let [before] = &moved.parents[..]
				{
					self.take_back(before, &moved.id, alone).await;
				}
				Err(refused)
			}
			Ok(()) => Ok(()),
		}
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{How, Offer, Outgoing, Push},
		crate::{
			jj::{Action, Named, Naming, Target},
			sandbox::Sandbox,
			vcs::{Commit, Done, Failure},
		},
		smol::channel,
		std::{
			ffi::{OsStr, OsString},
			fs,
			path::Path,
			thread,
			time::{Duration, Instant},
		},
	};

	impl Push {
		fn of(bookmark: &str, how: How) -> Self {
			Self { remote: OsString::from("origin"), bookmark: OsString::from(bookmark), how }
		}
	}

	impl Sandbox {
		fn jj_offer(&self, folder: &Path) -> Offer {
			smol::block_on(self.open_jj(folder).offer(None)).expect("an offer")
		}

		fn jj_outgoing(&self, folder: &Path, push: &Push) -> Outgoing {
			smol::block_on(self.open_jj(folder).outgoing(push)).expect("a list")
		}

		/// where a bookmark stands on the remote itself
		pub fn on_remote(&self, name: &str) -> String {
			let remote = self.root().join("names.git");
			let listed = self.text(&remote, &["for-each-ref", "--format=%(refname:short) %(objectname)", "refs/heads"]);
			let listed = listed.lines().filter_map(|line| line.split_once(' '));
			listed.filter(|(known, _)| *known == name).map(|(_, commit)| String::from(commit)).collect()
		}

		fn jj_push(&self, folder: &Path, push: Push) -> Result<Done, Failure> {
			self.jj_apply(folder, Action::Push(push))
		}
	}

	impl Outgoing {
		fn subjects(&self) -> Vec<&OsStr> {
			self.changes.iter().map(|change| &*change.subject).collect()
		}
	}

	#[test]
	fn push_test_bookmark_moves_up_and_lands() {
		let sandbox = Sandbox::new();
		let (folder, elsewhere) = sandbox.jj_clone();
		for name in ["one", "two"] {
			sandbox.jj_commit(&folder, name);
		}
		let (two, states) = (sandbox.jj_change(&folder, "@-"), sandbox.jj_states(&folder));
		let offer = sandbox.jj_offer(&folder);
		assert_eq!(offer.change.change(), Some(&*two));
		// one that others build on, which nobody can move by rewriting it
		assert_eq!(offer.closest, [(OsString::from("main"), 2)]);
		let stays = Push::of("main", How::AsItIs);
		assert_eq!(sandbox.jj_outgoing(&folder, &stays), Outgoing::default());
		let push = Push::of("main", How::MoveTo(Target::Change(two)));
		let outgoing = sandbox.jj_outgoing(&folder, &push);
		assert_eq!((outgoing.subjects(), outgoing.replaces), (vec![OsStr::new("two"), OsStr::new("one")], 0));
		assert_eq!(sandbox.jj_push(&folder, push.clone()), Ok(Done::Pushed));
		sandbox.git(&elsewhere, &["fetch", "--quiet"]);
		assert_eq!(sandbox.text(&elsewhere, &["rev-parse", "origin/main"]), sandbox.jj_id(&folder, "main"));
		assert_eq!(sandbox.jj_outgoing(&folder, &push), Outgoing::default());
		// one for the bookmark and one for the push
		assert_eq!(sandbox.jj_states(&folder), states + 2);
		assert_eq!(sandbox.jj_offer(&folder).closest, [(OsString::from("main"), 0)]);
	}

	#[test]
	fn offer_test_current_change_counts_as_soon_as_there_is_something_in_it() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("offer");
		let offered = || sandbox.jj_offer(&folder).change.hash;
		// with nothing below it there is only this
		assert_eq!(offered(), sandbox.jj_id(&folder, "@"));
		sandbox.jj_commit(&folder, "one");
		assert_eq!(offered(), sandbox.jj_id(&folder, "@-"));
		sandbox.jj(&folder, &["describe", "--message=words"]);
		assert_eq!(offered(), sandbox.jj_id(&folder, "@"));
		sandbox.jj(&folder, &["describe", "--message="]);
		fs::write(folder.join("file"), "1").expect("a file");
		sandbox.jj(&folder, &["status"]);
		assert_eq!(offered(), sandbox.jj_id(&folder, "@"));
	}

	#[test]
	fn offer_test_change_without_any_bookmark_has_the_name_that_jj_would_give() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("name");
		sandbox.jj_commit(&folder, "one");
		let offer = sandbox.jj_offer(&folder);
		let letters = offer.change.change().expect("a change");
		assert_eq!((offer.closest, offer.name), (Vec::new(), format!("push-{}", &letters[..12])));
		sandbox.jj(
			&folder,
			&["config", "set", "--repo", "templates.git_push_bookmark", "'\"me/\" ++ description.first_line()'"],
		);
		assert_eq!(sandbox.jj_offer(&folder).name, "me/one");
	}

	#[test]
	fn push_test_name_with_a_quote_or_a_star_names_only_itself() {
		let sandbox = Sandbox::new();
		let (folder, elsewhere) = sandbox.jj_clone();
		sandbox.jj_commit(&folder, "one");
		let one = Target::Change(sandbox.jj_change(&folder, "@-"));
		for name in ["a\"b", "\u{f6}|&", "feat/x"] {
			let push = Push::of(name, How::New(one.clone()));
			assert_eq!(sandbox.jj_push(&folder, push), Ok(Done::Pushed), "{name}");
			sandbox.git(&elsewhere, &["fetch", "--quiet", "--prune"]);
			let there = format!("refs/remotes/origin/{name}");
			let there = sandbox.text(&elsewhere, &["for-each-ref", "--format=%(objectname)", there.leak()]);
			assert_eq!(there, sandbox.jj_id(&folder, "@-"), "{name}");
		}
		assert_eq!(sandbox.jj_push(&folder, Push::of("feat*", How::AsItIs)), Err(Failure::NameGone));
	}

	#[test]
	fn push_test_bookmark_that_was_deleted_meanwhile_stays_on_the_remote() {
		let sandbox = Sandbox::new();
		let (folder, elsewhere) = sandbox.jj_clone();
		sandbox.jj_commit(&folder, "one");
		sandbox.jj(&folder, &["bookmark", "delete", "main"]);
		let one = Target::Change(sandbox.jj_change(&folder, "@-"));
		for how in [How::AsItIs, How::MoveTo(one)] {
			assert_eq!(sandbox.jj_push(&folder, Push::of("main", how)), Err(Failure::NameGone));
		}
		sandbox.git(&elsewhere, &["fetch", "--quiet", "--prune"]);
		assert!(!sandbox.text(&elsewhere, &["for-each-ref", "refs/remotes/origin/main"]).is_empty());
	}

	#[test]
	fn push_test_change_without_a_description_is_refused_in_the_words_of_jj_and_the_bookmark_is_back() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.jj_clone();
		fs::write(folder.join("file"), "1").expect("a file");
		sandbox.jj(&folder, &["new"]);
		let (main, change) = (sandbox.jj_id(&folder, "main"), Target::Change(sandbox.jj_change(&folder, "@-")));
		for push in [Push::of("main", How::MoveTo(change.clone())), Push::of("new", How::New(change))] {
			let refused = sandbox.jj_push(&folder, push).expect_err("it has no description");
			assert!(refused.to_string().contains("no description"), "{refused}");
			assert_eq!(sandbox.jj_id(&folder, "main"), main);
		}
		let references = sandbox.jj_references(&folder);
		assert!(references.branches.iter().all(|branch| branch.name != "new"));
	}

	#[test]
	fn push_test_bookmark_that_a_fetch_moved_up_meanwhile_keeps_what_others_did() {
		let sandbox = Sandbox::new();
		let (folder, elsewhere) = sandbox.jj_clone();
		sandbox.jj_commit(&folder, "mine");
		let mine = Target::Change(sandbox.jj_change(&folder, "@-"));
		let push = Push::of("main", How::MoveTo(mine));
		assert_eq!(sandbox.jj_offer(&folder).closest, [(OsString::from("main"), 1)]);
		sandbox.commit(&elsewhere, "theirs", "1");
		sandbox.git(&elsewhere, &["push", "--quiet"]);
		sandbox.jj(&folder, &["git", "fetch"]);
		let theirs = sandbox.jj_id(&folder, "main");
		assert_eq!(sandbox.jj_push(&folder, push), Err(Failure::MovedSince));
		assert_eq!((sandbox.jj_id(&folder, "main"), sandbox.on_remote("main")), (theirs.clone(), theirs));
	}

	#[test]
	fn push_test_edit_made_while_a_push_is_refused_stays_in_the_file() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.jj_clone();
		sandbox.jj_commit(&folder, "one");
		let (notes, main) = (folder.join("notes"), sandbox.jj_id(&folder, "main"));
		fs::write(&notes, "before").expect("a file");
		let edits = format!("printf typed > '{}'\nexit 1", notes.display());
		Sandbox::write_script(&sandbox.root().join("names.git/hooks/pre-receive"), &edits);
		let one = Target::Change(sandbox.jj_change(&folder, "@-"));
		let refused = sandbox.jj_push(&folder, Push::of("main", How::MoveTo(one))).expect_err("the hook says no");
		assert!(refused.is_from_tool(), "{refused}");
		assert_eq!(fs::read_to_string(&notes).expect("the file"), "typed");
		assert_eq!(sandbox.jj_id(&folder, "main"), main);
		sandbox.jj(&folder, &["status"]);
		assert_eq!(fs::read_to_string(&notes).expect("the file"), "typed");
	}

	#[test]
	fn offer_test_naming_template_that_does_not_work_leaves_the_rest() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.jj_clone();
		sandbox.jj_commit(&folder, "one");
		sandbox.jj(&folder, &["config", "set", "--repo", "templates.git_push_bookmark", "nonsense("]);
		let offer = sandbox.jj_offer(&folder);
		assert_eq!((offer.name.as_str(), offer.closest), ("", vec![(OsString::from("main"), 1)]));
	}

	#[test]
	fn push_test_remote_that_moved_since_is_refused_and_says_so() {
		let sandbox = Sandbox::new();
		let (folder, elsewhere) = sandbox.jj_clone();
		sandbox.jj_commit(&folder, "one");
		let (main, one) = (sandbox.jj_id(&folder, "main"), sandbox.jj_change(&folder, "@-"));
		let theirs = sandbox.pushed_from(&elsewhere, "theirs", "1\n");
		let refused = sandbox.jj_push(&folder, Push::of("main", How::MoveTo(Target::Change(one)))).expect_err("it moved");
		assert!(refused.to_string().contains("stale info"), "{refused}");
		assert_eq!(sandbox.jj_id(&folder, "main"), main);
		sandbox.git(&elsewhere, &["fetch", "--quiet"]);
		assert_eq!(sandbox.text(&elsewhere, &["rev-parse", "origin/main"]), theirs);
	}

	#[test]
	fn outgoing_test_rewritten_bookmark_replaces_what_the_remote_has() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.jj_clone();
		sandbox.jj_commit(&folder, "one");
		let one = Target::Change(sandbox.jj_change(&folder, "@-"));
		assert_eq!(sandbox.jj_push(&folder, Push::of("side", How::New(one))), Ok(Done::Pushed));
		sandbox.jj(&folder, &["describe", "@-", "--message=better"]);
		let outgoing = sandbox.jj_outgoing(&folder, &Push::of("side", How::AsItIs));
		assert_eq!((outgoing.subjects(), outgoing.replaces), (vec![OsStr::new("better")], 1));
	}

	#[test]
	fn push_test_stop_after_it_landed_fetches_and_shows_it() {
		// the git of the push has done its work and doesn't come back
		let sandbox = Sandbox::with_program(
			"case \"$*\" in *' push '*) git \"$@\"; echo > ../landed; exec sleep 600;; esac\nexec git \"$@\"",
		);
		let (folder, _) = sandbox.jj_clone();
		sandbox.jj_commit(&folder, "one");
		let (one, landed) = (Target::Change(sandbox.jj_change(&folder, "@-")), sandbox.root().join("landed"));
		let (stop, stopped) = channel::bounded(1);
		let repository = sandbox.open_jj(&folder);
		thread::scope(|threads| {
			let push = Action::Push(Push::of("main", How::MoveTo(one)));
			let pushing = threads.spawn(|| smol::block_on(repository.apply(push, &stopped)));
			let began = Instant::now();
			while !landed.exists() {
				assert!(began.elapsed() < Duration::from_secs(120), "never pushed");
				thread::sleep(Duration::from_millis(20));
			}
			stop.try_send(()).expect("room for one");
			assert_eq!(pushing.join().expect("an end"), Err(Failure::Stopped));
		});
		assert_eq!(sandbox.jj_id(&folder, "main@origin"), sandbox.jj_id(&folder, "@-"));
		assert_eq!(sandbox.jj_id(&folder, "main"), sandbox.jj_id(&folder, "@-"));
	}

	#[test]
	fn offer_test_list_of_the_history_goes_on_where_it_was() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.jj_clone();
		for name in ["one", "two", "three"] {
			sandbox.jj_commit(&folder, name);
		}
		let repository = sandbox.open_jj(&folder);
		let first = smol::block_on(repository.history(0, 2)).expect("a history");
		// somebody makes a change while the rest waits to be read
		sandbox.jj(&folder, &["new", "--message=later"]);
		smol::block_on(repository.offer(None)).expect("an offer");
		let next = smol::block_on(repository.history(2, 1)).expect("a history");
		let subjects = |commits: &[Commit]| commits.iter().map(|commit| commit.subject.clone()).collect::<Vec<_>>();
		assert_eq!((subjects(&first), subjects(&next)), (vec!["".into(), "three".into()], vec!["two".into()]));
	}

	#[test]
	fn step_test_undo_gets_past_the_first_push_of_a_bookmark() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.jj_clone();
		sandbox.jj_commit(&folder, "mine");
		let create = Naming::Create { name: Named::Bookmark(OsString::from("new")), target: Target::Latest };
		sandbox.jj_apply(&folder, Action::Name(create)).expect("created");
		sandbox.jj_push(&folder, Push::of("new", How::AsItIs)).expect("pushed");
		let (past, _) = smol::block_on(sandbox.open_jj(&folder).past(200)).expect("a log");
		assert_eq!(past[..3].iter().map(|past| past.step.is_some()).collect::<Vec<_>>(), [false, false, true]);
		for starts_with in ["Create bookmark new", "Commit"] {
			let step = sandbox.jj_step(&folder);
			assert!(step.title.starts_with(starts_with) && step.keeps_remotes, "{step:?}");
			sandbox.jj_apply(&folder, Action::Undo(step)).expect("undone");
		}
		assert!(!sandbox.on_remote("new").is_empty());
	}

	#[test]
	fn step_test_no_undo_of_a_fetch_past_a_push_leaves_a_bookmark_behind_its_remote() {
		// what git fetches in the terminal comes in like a commit that it makes there
		for (is_git, starts_with) in [(false, "Fetch"), (true, "Import git refs")] {
			let sandbox = Sandbox::new();
			let (folder, elsewhere) = sandbox.jj_clone();
			sandbox.pushed_from(&elsewhere, "theirs", "1\n");
			match is_git {
				true => drop(sandbox.git(&folder, &["fetch", "--quiet"])),
				false => {
					let fetch = Action::Fetch(vec![OsString::from("origin")]);
					sandbox.jj_apply(&folder, fetch).expect("fetched");
				}
			}
			// with nothing pushed since it goes back whole
			assert!(sandbox.jj_step(&folder).title.starts_with(starts_with));
			let fetched = sandbox.jj_id(&folder, "main");
			sandbox.jj_commit(&folder, "mine");
			sandbox.jj(&folder, &["bookmark", "create", "new", "--revision=@-"]);
			sandbox.jj_push(&folder, Push::of("new", How::AsItIs)).expect("pushed");
			let button = || smol::block_on(sandbox.open_jj(&folder).reading(false)).undoable.step;
			let mut titles = Vec::new();
			while let Some(step) = button() {
				titles.push(step.title.clone());
				assert!(titles.len() < 9, "{titles:?}");
				sandbox.jj_apply(&folder, Action::Undo(step)).expect("undone");
			}
			assert!(!titles.is_empty() && titles.iter().all(|title| !title.starts_with(starts_with)), "{titles:?}");
			assert_eq!(sandbox.jj_id(&folder, "main"), fetched);
			let (past, _) = smol::block_on(sandbox.open_jj(&folder).past(200)).expect("a log");
			let fetch = past.iter().position(|past| past.title.starts_with(starts_with)).expect("the fetch");
			assert!(past[fetch..].iter().all(|past| past.step.is_none()));
		}
	}

	#[test]
	fn step_test_track_that_brought_its_bookmark_is_never_undone_past_a_push() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.jj_clone();
		// the same one all the way, as a window has it, because it knows what was done in it
		let repository = sandbox.open_jj(&folder);
		let (_stop, stopped) = channel::bounded(1);
		let track = Naming::Track { name: OsString::from("theirs"), remote: OsString::from("origin"), tracks: true };
		smol::block_on(repository.apply(Action::Name(track), &stopped)).expect("tracked");
		let theirs = sandbox.jj_id(&folder, "theirs");
		sandbox.jj_commit(&folder, "mine");
		sandbox.jj(&folder, &["bookmark", "create", "new", "--revision=@-"]);
		sandbox.jj_push(&folder, Push::of("new", How::AsItIs)).expect("pushed");
		let button = || smol::block_on(repository.reading(false)).undoable.step;
		let mut titles = Vec::new();
		while let Some(step) = button() {
			titles.push(step.title.clone());
			assert!(titles.len() < 9, "{titles:?}");
			smol::block_on(repository.apply(Action::Undo(step), &stopped)).expect("undone");
		}
		assert!(!titles.is_empty() && titles.iter().all(|title| !title.starts_with("Track")), "{titles:?}");
		// without it here jj would take it for one that i deleted, and the next push would delete it there
		assert_eq!(sandbox.jj_id(&folder, "theirs"), theirs);
	}
}
