use {
	super::{Done, Failure, Repository},
	crate::undo::{Entry, Kind, State, Whole},
};

/// takes back more than one entry of the journal in one go
impl Repository {
	/// takes back a change that had several steps, from the newest one that is left of it
	/// a step is refused by the same checks as an action of its own, and none is left behind without a word
	pub(super) async fn undo_whole(&self, whole: &Whole, newest: &Entry, now: &State) -> Result<Done, Failure> {
		// a step that can't even be read stops the undo before anything moves
		let steps = self.journal().steps_before(newest)?;
		let checkout = self.head().await?;
		// a refusal names the step and not the whole, because the next undo is about another step
		if let Err(refusal) = self.undo_entry(newest, now).await {
			// changes that came back and were edited since can't be taken out anymore, and then the steps before
			// them can only be taken back by themselves
			// where that can't be written down, the next undo goes on with the steps that are left
			let ids = self.journal().ids();
			if ids.is_ok_and(|ids| !ids.contains(&newest.id)) {
				self.journal().split(whole.first).ok();
			}
			return Err(refusal);
		}
		let mut last = &newest.title;
		for step in &steps {
			let back = async {
				// the step before can have brought files in which the settings name a program
				self.check_programs().await?;
				let now = self.current(&step.before).await?;
				self.undo_entry(step, &now).await
			};
			// each is a long chain of steps, kept off the stack
			if let Err(refusal) = Box::pin(back).await {
				let was_applied = matches!(newest.before, State::Applied { .. });
				// the index is not compared, because a stash that is applied stages the files that were new
				let head = self.head().await;
				if was_applied
					&& head.is_ok_and(|head| head.has_the_checkout_of(&checkout))
					&& Box::pin(self.brought_back(whole, &steps, step)).await.is_ok()
				{
					return Err(refusal);
				}
				return Err(Failure::UndoneUpTo {
					actions: 1,
					last: last.clone(),
					here_only: false,
					refusal: Box::new(self.with_the_stash(&steps, refusal).await),
				});
			}
			last = &step.title;
		}
		Ok(Done::Undone(whole.title.clone()))
	}

	/// brings the changes back into the files after an undo took them out and got no further, so that the
	/// repository is as the change left it and the undo can be tried again
	async fn brought_back(&self, whole: &Whole, steps: &[Entry], refused: &Entry) -> Result<(), Failure> {
		self.check_programs().await?;
		let (stash, _) = Self::put_aside(steps).ok_or(Failure::NoSuchStash)?;
		// not through the list of actions, which takes more of the stack than is left this far into an undo
		Box::pin(self.apply_stash(&stash, false, true)).await?;
		// a step that was given up for good leaves nothing to join, and where joining fails, the changes are back all
		// the same and each step can still be taken back by itself
		let ids = self.journal().ids();
		if ids.is_ok_and(|ids| ids.contains(&refused.id)) {
			self.journal().join(whole.first, whole.title.clone()).ok();
		}
		Ok(())
	}

	/// a refusal with the name of the stash that holds the changes, where it is still in the list
	async fn with_the_stash(&self, steps: &[Entry], refusal: Failure) -> Failure {
		match Self::put_aside(steps) {
			Some((commit, message)) if !self.is_no_stash(&commit).await => {
				Failure::StashKept { message, cause: Box::new(refusal) }
			}
			_ => refusal,
		}
	}

	/// whether a stash left the list, of which a list that can't be read says nothing
	pub(super) async fn is_no_stash(&self, commit: &str) -> bool {
		let stashes = self.stashes().await;
		stashes.is_ok_and(|stashes| stashes.iter().all(|stash| stash.commit != commit))
	}

	/// the commit of the stash that the first step of a change made, and the words that it was given
	pub(super) fn put_aside(steps: &[Entry]) -> Option<(String, String)> {
		let save = steps.last()?;
		let (State::Stashes { list: before, .. }, Some(State::Stashes { list, .. })) = (&save.before, &save.after) else {
			return None;
		};
		// a stash that somebody made in the same moment would pass for the one of the change
		let (made, _) = list.split_first().filter(|(_, rest)| rest == before)?;
		let words = String::from_utf8_lossy(&made.words);
		// git puts the branch in front of the words, and the name of a branch has no colon
		let message = words.split_once(": ").map_or(&*words, |(_, message)| message);
		Some((made.commit.clone(), String::from(message)))
	}

	/// takes back the newest actions one after the other, given their numbers as the list showed them, and stops at
	/// the first that is refused
	pub(super) async fn undo_to(&self, shown: &[u64]) -> Result<Done, Failure> {
		let (mut undone, mut here_only) = (Vec::new(), false);
		let mut nothing_left = None;
		for id in shown {
			let back = async {
				self.check_programs().await?;
				// a change with several steps is a long chain by itself, kept off the stack
				Box::pin(self.undo(Some(*id))).await
			};
			match back.await {
				// only worth a word where there was nothing else to take back
				Ok(done @ Done::NothingLeft { .. }) => nothing_left = Some(done),
				Ok(done) => {
					here_only |= matches!(done, Done::UndoneHereOnly(_));
					undone.push(done);
				}
				// it was taken back elsewhere
				Err(Failure::NotTheLastAction) if !self.journal().ids()?.contains(id) => {}
				Err(refusal) => {
					let actions = undone.len();
					return Err(match Self::last_of(&undone) {
						Some(last) => Failure::UndoneUpTo { actions, last, here_only, refusal: Box::new(refusal) },
						None => refusal,
					});
				}
			}
		}
		if undone.len() < 2 {
			let done = undone.pop().or(nothing_left);
			return done.ok_or(Failure::NotTheLastAction);
		}
		Ok(Done::UndoneTo { actions: undone.len(), last: Self::last_of(&undone).unwrap_or_default(), here_only })
	}

	/// what there is to say after i stopped an undo, given the numbers of the actions that it was about, the newest
	/// first, and how many actions it takes back at most, because the steps of a rebase have an entry each
	/// the journal knows how far it got, because an entry is retired in the last step of its undo
	pub async fn undo_stopped(&self, actions: &[u64], at_most: usize) -> Failure {
		let journal = self.journal();
		let left = journal.ids().unwrap_or_default();
		let (mut undone, mut here_only) = (Vec::new(), false);
		let mut stopped = Failure::Stopped;
		let entries = actions.iter().filter_map(|id| journal.kept_entry(*id));
		for (entry, _) in entries.take(at_most) {
			let first = entry.part_of.as_ref().map_or(entry.id, |whole| whole.first);
			if left.contains(&first) {
				// by now the changes can be out of the files, and then only the stash has them
				let first = journal.read(first).ok();
				if let Some(save) = first.filter(|first| first.kind == Kind::Stashed) {
					stopped = self.with_the_stash(&[save], stopped).await;
				}
				break;
			}
			if let (Kind::Committed | Kind::Amended, Some(State::Head { commit, .. })) = (entry.kind, &entry.after)
				&& let Some(made) = commit
			{
				here_only |= self.is_on_a_remote(made).await.unwrap_or_default();
			}
			undone.push(entry);
		}
		match undone.last() {
			Some(last) => Failure::UndoneUpTo {
				actions: undone.len(),
				last: String::from(last.name()),
				here_only,
				refusal: Box::new(stopped),
			},
			None => stopped,
		}
	}

	/// the name of the action that was taken back last
	fn last_of(undone: &[Done]) -> Option<String> {
		match undone.last()? {
			Done::Undone(title) | Done::UndoneHereOnly(title) => Some(title.clone()),
			_ => None,
		}
	}
}

#[cfg(test)]
mod tests {
	use {
		crate::{
			command::{Effect, Invocation},
			git::{Action, Done, Failure, Hooks, NewBranch, PullFrom, SignOff, Undoable, Upto},
			sandbox::{Sandbox, Snapshot},
			undo::Journal,
		},
		std::{
			ffi::OsString,
			fs,
			path::{Path, PathBuf},
		},
	};

	fn with_stash(then: Action) -> Action {
		Action::WithStash { message: String::from("put aside"), reapplies: true, then: Box::new(then) }
	}

	fn switch() -> Action {
		with_stash(Action::Switch(OsString::from("other")))
	}

	/// main and other apart in `file`, with changes on main that are partly staged, a file that is staged as new,
	/// one that is staged as deleted, and one that git doesn't track
	fn with_changes(sandbox: &Sandbox, name: &str) -> PathBuf {
		let files: [(&str, &[u8]); 3] = [("file", b"1\n"), ("beside", b"1\n"), ("old", b"1\n")];
		let folder = sandbox.committed(name, &files);
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "other"]);
		sandbox.commit(&folder, "file", "2\n");
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		change(sandbox, &folder);
		sandbox.git(&folder, &["rm", "--quiet", "old"]);
		folder
	}

	fn change(sandbox: &Sandbox, folder: &Path) {
		fs::write(folder.join("beside"), "staged\n").expect("written");
		fs::write(folder.join("new"), "staged as new\n").expect("written");
		sandbox.git(folder, &["add", "beside", "new"]);
		fs::write(folder.join("beside"), "staged\nand not staged\n").expect("written");
		fs::write(folder.join("unknown"), "not known to git\n").expect("written");
	}

	fn state(sandbox: &Sandbox, folder: &Path) -> (Snapshot, String) {
		(sandbox.snapshot(folder), stashes(sandbox, folder))
	}

	fn stashes(sandbox: &Sandbox, folder: &Path) -> String {
		sandbox.text(folder, &["stash", "list", "--format=%gs"])
	}

	fn undone(title: &str) -> Result<Done, Failure> {
		Ok(Done::Undone(String::from(title)))
	}

	fn commit(message: &str) -> Action {
		Action::Commit(String::from(message), SignOff::No, Hooks::Run)
	}

	#[test]
	fn undo_whole_test_every_change_that_moves_the_files_goes_back_with_what_was_staged() {
		let sandbox = Sandbox::new();
		let (folder, elsewhere) = sandbox.with_remote("every");
		sandbox.commit(&folder, "beside", "1\n");
		sandbox.git(&folder, &["push", "--quiet"]);
		sandbox.git(&elsewhere, &["pull", "--quiet"]);
		sandbox.pushed_from(&elsewhere, "file", "theirs\n");
		sandbox.git(&folder, &["branch", "other", "main~1"]);
		let old = sandbox.text(&folder, &["rev-parse", "main~1"]);
		change(&sandbox, &folder);
		// the file that the stash holds is not in the older commit
		sandbox.git(&folder, &["checkout", "--quiet", "HEAD", "--", "beside"]);
		fs::write(folder.join("untouched"), "staged\n").expect("written");
		sandbox.git(&folder, &["add", "untouched"]);
		fs::write(folder.join("untouched"), "staged\nand not staged\n").expect("written");
		let start = state(&sandbox, &folder);
		let new = Action::CreateBranch(NewBranch {
			name: OsString::from("topic"),
			start: OsString::from("other"),
			tracks: false,
			checks_out: true,
		});
		for (then, title) in [
			(Action::Switch(OsString::from("other")), "Check out other"),
			(Action::CheckOut(OsString::from(&old)), "Check out"),
			(new, "Create branch topic"),
			(Action::Pull(PullFrom::default()), "Pull"),
		] {
			let done = sandbox.apply(&folder, with_stash(then));
			assert!(done.is_ok(), "{title}: {done:?}");
			assert_ne!(state(&sandbox, &folder), start, "{title}");
			let shown = sandbox.open(&folder).undoable().title.expect("a title");
			assert!(shown.starts_with(title), "{shown}");
			assert_eq!(sandbox.apply(&folder, Action::Undo(None)), undone(&shown));
			assert_eq!(state(&sandbox, &folder), start, "{title}");
			assert_eq!(sandbox.undoable(&folder), Ok(None), "{title}");
		}
		assert_eq!(sandbox.text(&folder, &["branch", "--list", "topic"]), "");
	}

	#[test]
	fn undo_whole_test_branch_that_is_in_use_elsewhere_leaves_everything_as_it_is_until_it_is_free() {
		let sandbox = Sandbox::new();
		let folder = with_changes(&sandbox, "in use");
		let start = state(&sandbox, &folder);
		sandbox.apply(&folder, switch()).expect("switched");
		let tree = sandbox.linked_tree(&folder, "tree", "main");
		let before = state(&sandbox, &folder);
		for _ in 0..2 {
			let refused = sandbox.apply(&folder, Action::Undo(None));
			// git's own words, and not a word about something that was undone, because nothing is
			assert!(matches!(refused, Err(Failure::Refused(_))), "{refused:?}");
			assert_eq!(state(&sandbox, &folder), before);
			let undoable = sandbox.open(&folder).undoable();
			assert_eq!(undoable.title.as_deref(), Some("Check out other"));
		}
		let remove = Invocation::git(Effect::Writes, &folder, &["worktree", "remove"]);
		assert!(sandbox.run(remove.operand(&tree).expect("a name")).succeeded());
		let done = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(done, undone("Check out other"));
		assert_eq!(state(&sandbox, &folder), start);
	}

	#[test]
	fn undo_whole_test_branch_that_moved_since_leaves_everything_as_it_is() {
		let sandbox = Sandbox::new();
		let folder = with_changes(&sandbox, "moved");
		sandbox.apply(&folder, switch()).expect("switched");
		sandbox.git(&folder, &["branch", "--quiet", "--force", "main", "other"]);
		let before = state(&sandbox, &folder);
		let refused = sandbox.apply(&folder, Action::Undo(None));
		let stale = Failure::UndoStale(String::from("Check out other"));
		assert_eq!(refused, Err(stale));
		assert_eq!(state(&sandbox, &folder), before);
	}

	#[test]
	fn undo_whole_test_file_that_came_along_and_was_edited_since_is_not_written_over() {
		let sandbox = Sandbox::new();
		let folder = with_changes(&sandbox, "edited");
		sandbox.apply(&folder, switch()).expect("switched");
		fs::write(folder.join("beside"), "edited since\n").expect("written");
		let before = state(&sandbox, &folder);
		// each refusal is about another step, and the same words twice would look as if the second did nothing
		for title in ["Apply stash", "Check out other", "Stash"] {
			let refused = sandbox.apply(&folder, Action::Undo(None));
			assert_eq!(refused, Err(Failure::UndoStale(String::from(title))));
			assert_eq!(state(&sandbox, &folder), before);
		}
	}

	#[test]
	fn undo_whole_test_switch_goes_back_by_itself_where_only_a_file_that_came_along_was_edited() {
		let sandbox = Sandbox::new();
		let folder = with_changes(&sandbox, "by itself");
		sandbox.git(&folder, &["reset", "--quiet", "--hard"]);
		fs::write(folder.join("beside"), "came along\n").expect("written");
		sandbox.apply(&folder, switch()).expect("switched");
		fs::write(folder.join("beside"), "edited since\n").expect("written");
		let refused = sandbox.apply(&folder, Action::Undo(None));
		let stale = Failure::UndoStale(String::from("Apply stash"));
		assert_eq!(refused, Err(stale));
		let done = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(done, undone("Check out other"));
		let text = |command: &[&'static str]| sandbox.text(&folder, command);
		assert_eq!(text(&["branch", "--show-current"]), "main");
		let beside = fs::read(folder.join("beside")).expect("readable");
		assert_eq!(beside, b"edited since\n");
	}

	#[test]
	fn undo_whole_test_stash_that_was_made_elsewhere_since_ends_it_and_the_words_say_where_mine_are() {
		let sandbox = Sandbox::new();
		let folder = with_changes(&sandbox, "another stash");
		let clean = sandbox.text(&folder, &["rev-parse", "main"]);
		sandbox.git(&folder, &["branch", "third", "main"]);
		let tree = sandbox.linked_tree(&folder, "tree", "third");
		sandbox.apply(&folder, switch()).expect("switched");
		// all working trees of a repository share one list of stashes
		fs::write(tree.join("file"), "elsewhere\n").expect("written");
		sandbox.git(&tree, &["stash", "push", "--quiet", "--message", "later"]);
		let refused = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(
			refused,
			Err(Failure::UndoneUpTo {
				actions: 1,
				last: String::from("Check out other"),
				here_only: false,
				refusal: Box::new(Failure::StashKept {
					message: String::from("put aside"),
					cause: Box::new(Failure::UndoStale(String::from("Stash"))),
				}),
			})
		);
		let text = |command: &[&'static str]| sandbox.text(&folder, command);
		assert_eq!(text(&["rev-parse", "HEAD"]), clean);
		assert_eq!(text(&["branch", "--show-current"]), "main");
		assert_eq!(text(&["show", "stash@{0}^2:beside"]), "staged");
		assert_eq!(text(&["show", "stash@{0}:beside"]), "staged\nand not staged");
		assert_eq!(stashes(&sandbox, &folder), "On main: put aside\nOn third: later");
	}

	#[test]
	fn undo_whole_test_app_that_ended_between_two_steps_goes_on_with_the_ones_that_are_left() {
		let sandbox = Sandbox::new();
		let folder = with_changes(&sandbox, "killed");
		let start = state(&sandbox, &folder);
		sandbox.apply(&folder, switch()).expect("switched");
		let repository = sandbox.open(&folder);
		let journal = Journal::new(&folder.join(".git"));
		let ids = journal.ids().expect("readable");
		assert_eq!(ids.len(), 3);
		let newest = journal.read(ids[0]).expect("an entry");
		smol::block_on(async {
			let now = repository.current(&newest.before).await.expect("a state");
			repository.undo_entry(&newest, &now).await.expect("undone");
		});
		assert_eq!(stashes(&sandbox, &folder), "On main: put aside");
		let done = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(done, undone("Check out other"));
		assert_eq!(state(&sandbox, &folder), start);
	}

	#[test]
	fn undo_whole_test_app_that_ended_before_the_steps_were_joined_has_each_of_them_to_take_back() {
		let sandbox = Sandbox::new();
		let folder = with_changes(&sandbox, "not joined");
		let start = state(&sandbox, &folder);
		sandbox.apply(&folder, switch()).expect("switched");
		let journal = Journal::new(&folder.join(".git"));
		let first = *journal.ids().expect("readable").last().expect("a step");
		journal.split(first).expect("written");
		for title in ["Apply stash", "Check out other", "Stash"] {
			let done = sandbox.apply(&folder, Action::Undo(None));
			assert_eq!(done, undone(title));
		}
		assert_eq!(state(&sandbox, &folder), start);
	}

	#[test]
	fn undo_to_test_newest_actions_go_one_by_one_and_the_ones_before_them_stay() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("down to", &[("file", b"0\n")]);
		let mut states = Vec::new();
		for message in ["one", "two", "three"] {
			fs::write(folder.join("file"), message).expect("written");
			sandbox.apply(&folder, Action::StageAll).expect("staged");
			states.push(sandbox.snapshot(&folder));
			sandbox.apply(&folder, commit(message)).expect("made");
		}
		let listed = sandbox.open(&folder).past().expect("readable");
		let titles = listed.iter().map(|past| past.title.as_str());
		assert_eq!(
			titles.collect::<Vec<_>>(),
			[
				"Commit \u{201c}three\u{201d}",
				"Stage file",
				"Commit \u{201c}two\u{201d}",
				"Stage file",
				"Commit \u{201c}one\u{201d}",
				"Stage file",
			]
		);
		let ids = listed.iter().map(|past| past.id).collect::<Vec<_>>();
		// one that was taken back elsewhere meanwhile is passed over
		sandbox.apply(&folder, Action::Undo(None)).expect("undone");
		let done = sandbox.apply(&folder, Action::UndoTo(ids[..3].to_vec()));
		let done = done.expect("undone").to_string();
		assert_eq!(done, "Undone: 2 actions, down to Commit \u{201c}two\u{201d}");
		assert_eq!(sandbox.snapshot(&folder).head, states[1].head);
		assert_eq!(sandbox.snapshot(&folder).index, states[1].index);
		let left = sandbox.open(&folder).past().expect("readable");
		assert_eq!(left, listed[3..]);
	}

	#[test]
	fn undo_to_test_action_that_never_happened_is_passed_over_on_the_way_to_the_picked_one() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("died", &[("file", b"0\n")]);
		let start = sandbox.snapshot(&folder);
		fs::write(folder.join("file"), "1\n").expect("written");
		sandbox.apply(&folder, Action::StageAll).expect("staged");
		let repository = sandbox.open(&folder);
		sandbox.died_before(&folder, "Check out other");
		let ids = repository.past().expect("readable").into_iter();
		let ids = ids.map(|past| past.id).collect::<Vec<_>>();
		assert_eq!(ids.len(), 2);
		let done = sandbox.apply(&folder, Action::UndoTo(ids));
		assert_eq!(done, Ok(Done::Undone(String::from("Stage file"))));
		assert_eq!(sandbox.snapshot(&folder).index, start.index);
		// picked by itself it is all there is to say
		let alone = sandbox.died_before(&folder, "Check out other");
		let done = sandbox.apply(&folder, Action::UndoTo(vec![alone]));
		assert_eq!(done, Ok(Done::never_happened("Check out other")));
		assert_eq!(repository.undoable(), Undoable::default());
	}

	#[test]
	fn undo_to_test_first_refusal_stops_it_and_says_what_was_undone_by_then() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("stops", &[("file", b"0\n")]);
		fs::write(folder.join("file"), "mine\n").expect("written");
		let discard = Action::Discard(vec![PathBuf::from("file")], Upto::Commit);
		sandbox.apply(&folder, discard).expect("discarded");
		let topic = Action::CreateBranch(NewBranch {
			name: OsString::from("topic"),
			start: OsString::from("main"),
			tracks: false,
			checks_out: false,
		});
		sandbox.apply(&folder, topic).expect("made");
		fs::write(folder.join("file"), "written since\n").expect("written");
		let ids = sandbox.open(&folder).past().expect("readable").into_iter().map(|past| past.id);
		let refused = sandbox.apply(&folder, Action::UndoTo(ids.collect()));
		let stale = Failure::UndoStale(String::from("Discard changes in file"));
		let words = format!("\u{201c}Create branch topic\u{201d} was undone, and then Undo stopped. {stale}");
		assert_eq!(refused.map_err(|error| error.to_string()), Err(words));
		assert_eq!(sandbox.text(&folder, &["branch", "--list", "topic"]), "");
		let file = fs::read(folder.join("file")).expect("readable");
		assert_eq!(file, b"written since\n");
	}

	#[test]
	fn undo_to_test_something_that_was_done_since_the_list_was_shown_is_not_taken_back() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("since", &[("file", b"0\n")]);
		fs::write(folder.join("file"), "1\n").expect("written");
		sandbox.apply(&folder, Action::StageAll).expect("staged");
		let ids = sandbox.open(&folder).past().expect("readable").into_iter().map(|past| past.id);
		let ids = ids.collect::<Vec<_>>();
		sandbox.apply(&folder, commit("since")).expect("made");
		let start = sandbox.snapshot(&folder);
		let refused = sandbox.apply(&folder, Action::UndoTo(ids));
		assert_eq!(refused, Err(Failure::NotTheLastAction));
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn undo_to_test_switch_that_git_refuses_to_take_back_after_a_newer_action_was_undone() {
		let sandbox = Sandbox::new();
		let folder = with_changes(&sandbox, "refused later");
		sandbox.apply(&folder, switch()).expect("switched");
		let before = state(&sandbox, &folder);
		let extra = Action::CreateBranch(NewBranch {
			name: OsString::from("extra"),
			start: OsString::from("main"),
			tracks: false,
			checks_out: false,
		});
		sandbox.apply(&folder, extra).expect("made");
		sandbox.linked_tree(&folder, "tree", "main");
		let ids = sandbox.open(&folder).past().expect("readable").into_iter().map(|past| past.id);
		let refused = sandbox.apply(&folder, Action::UndoTo(ids.collect()));
		let Err(Failure::UndoneUpTo { actions: 1, last, here_only: false, refusal }) = refused else {
			panic!("{refused:?}");
		};
		assert_eq!(last, "Create branch extra");
		// git's own words
		assert!(matches!(*refusal, Failure::Refused(_)), "{refusal:?}");
		assert_eq!(state(&sandbox, &folder), before);
		assert_eq!(sandbox.text(&folder, &["branch", "--list", "extra"]), "");
		assert_eq!(sandbox.open(&folder).undoable().title.as_deref(), Some("Check out other"));
	}

	/// main and other apart in `file`, which is changed in a way that fits other nowhere
	fn with_a_conflict(sandbox: &Sandbox, name: &str) -> PathBuf {
		let folder = sandbox.with_other_branch(name);
		fs::write(folder.join("file"), "mine\n").expect("written");
		let done = sandbox.apply(&folder, switch());
		let is_in_conflict = matches!(&done, Err(Failure::StashKept { cause, .. }) if **cause == Failure::BackInConflict);
		assert!(is_in_conflict, "{done:?}");
		folder
	}

	#[test]
	fn undo_whole_test_stash_that_was_dropped_after_a_conflict_does_not_take_the_changes_with_it() {
		let sandbox = Sandbox::new();
		let folder = with_a_conflict(&sandbox, "dropped");
		// the files hold both versions, so the stash looks like a leftover
		sandbox.git(&folder, &["stash", "drop", "--quiet"]);
		let undone = sandbox.apply(&folder, Action::Undo(None));
		let file = fs::read_to_string(folder.join("file")).expect("readable");
		let stash = Invocation::git(Effect::Reads, &folder, &["show", "stash@{0}:file"]);
		let stash = String::from_utf8_lossy(&sandbox.run(stash).output).into_owned();
		assert!(
			file.contains("mine\n") || stash == "mine\n",
			"my changes are in no file and in no stash: {}, the file holds {file:?}",
			undone.map_or_else(|error| error.to_string(), |done| done.to_string())
		);
	}

	#[test]
	fn undo_whole_test_pull_that_was_aborted_and_cleaned_up_by_hand_goes_from_the_list() {
		let sandbox = Sandbox::new();
		let (folder, elsewhere) = sandbox.with_remote("void");
		fs::write(elsewhere.join("env"), "theirs\n").expect("written");
		sandbox.pushed_from(&elsewhere, "file", "theirs\n");
		sandbox.commit(&folder, "file", "mine\n");
		sandbox.set(&folder, "pull.rebase", "false");
		Sandbox::ignoring(&folder, "env\n");
		fs::write(folder.join("env"), "secret\n").expect("written");
		fs::write(folder.join("untouched"), "changed\n").expect("written");
		let start = state(&sandbox, &folder);
		let stopped = sandbox.apply(&folder, with_stash(Action::Pull(PullFrom::default())));
		assert!(matches!(stopped, Err(Failure::WroteOver { .. })), "{stopped:?}");
		sandbox.git(&folder, &["merge", "--abort"]);
		fs::write(folder.join("env"), "secret\n").expect("written");
		let ids = sandbox.open(&folder).past().expect("readable").into_iter().map(|past| past.id);
		let ids = ids.collect::<Vec<_>>();
		assert_eq!(ids.len(), 1);
		let done = sandbox.apply(&folder, Action::UndoTo(ids));
		assert_eq!(state(&sandbox, &folder), start, "{done:?}");
	}

	#[test]
	fn split_test_leftover_of_a_kill_while_the_steps_were_joined_does_not_hide_why_undo_refuses() {
		let sandbox = Sandbox::new();
		let folder = with_changes(&sandbox, "leftover");
		sandbox.apply(&folder, switch()).expect("switched");
		let journal = Journal::new(&folder.join(".git"));
		let ids = journal.ids().expect("readable");
		// the newest is joined first, and the app was killed while it wrote the next one
		let mut second = journal.read(ids[1]).expect("an entry");
		second.part_of = None;
		let file = |kind: &str| folder.join(format!(".git/gooey/undo/{:020}.{kind}", ids[1]));
		let json = serde_json::to_vec(&second).expect("json");
		fs::write(file("json"), &json).expect("written");
		fs::write(file("unfinished"), &json[..json.len() / 2]).expect("written");
		fs::write(folder.join("beside"), "edited since\n").expect("written");
		let refused = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(refused, Err(Failure::UndoStale(String::from("Apply stash"))));
	}

	#[test]
	fn undo_to_test_commit_that_was_pushed_is_said_also_where_a_later_step_is_refused() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("pushed");
		fs::write(folder.join("untouched"), "mine\n").expect("written");
		let discard = Action::Discard(vec![PathBuf::from("untouched")], Upto::Commit);
		sandbox.apply(&folder, discard).expect("discarded");
		fs::write(folder.join("file"), "2\n").expect("written");
		sandbox.apply(&folder, Action::StageAll).expect("staged");
		sandbox.apply(&folder, commit("pushed")).expect("made");
		sandbox.git(&folder, &["push", "--quiet"]);
		// the discard is refused, because the file was written since
		fs::write(folder.join("untouched"), "since\n").expect("written");
		let ids = sandbox.open(&folder).past().expect("readable").into_iter().map(|past| past.id);
		let refused = sandbox.apply(&folder, Action::UndoTo(ids.collect()));
		let words = refused.expect_err("the discard can't be undone").to_string();
		assert!(words.contains("The remote still has the commits that were already pushed"), "{words}");
	}
}
