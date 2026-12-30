use {
	super::{Commit, PatternFile, Repository},
	crate::{
		command::Redacted,
		undo::{BranchState, Entry, Journal, JournalError, Kind, State},
	},
	std::{collections::BTreeSet, iter, path::PathBuf},
};

/// one thing that an undo brings back
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Back {
	Words(String),
	/// a file by its path from the top of the repository, below the words that say what becomes of it
	File(PathBuf),
}

/// one action that can be undone, for the list of them
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Past {
	/// the number of the action, or that of the newest step of a change with several
	pub id: u64,
	/// what was done, in the words of the undo menu
	pub title: String,
	/// whether an undo can be expected to work, which it can't for an action that has no end
	pub has_ended: bool,
	/// whether its entry can be read, without which no undo can even clear it away
	pub is_readable: bool,
	pub back: Vec<Back>,
}

impl Past {
	const NOT_OVER: &'static str = "Still running, or Gooey quit before it finished";

	pub(super) fn of(journal: &Journal) -> Result<Vec<Self>, JournalError> {
		let expired = journal.expired()?;
		let expired = expired.into_iter().collect::<BTreeSet<_>>();
		let mut past = Vec::<Self>::new();
		// the first step of the change that the steps before belong to
		let mut first = None;
		// the steps before of a rebase that went on, which its last step takes along wherever they are
		let mut along = BTreeSet::new();
		for id in journal.ids()? {
			if expired.contains(&id) || along.contains(&id) {
				continue;
			}
			let entry = match journal.read(id) {
				Ok(entry) => entry,
				Err(error) => {
					first = None;
					past.push(Self {
						id,
						title: String::from("An action that can't be read"),
						has_ended: false,
						is_readable: false,
						back: vec![Back::Words(error.to_string())],
					});
					continue;
				}
			};
			let steps = journal.of_the_rebase(entry.goes_on_from);
			along.extend(steps.iter().map(|step| step.id));
			let has_ended = iter::once(&entry).chain(&steps).all(|step| step.after.is_some());
			let back = Self::back(&entry, &steps);
			let is_step = first.is_some_and(|first| id >= first);
			if let Some(whole) = past.last_mut().filter(|_| is_step) {
				whole.has_ended &= has_ended;
				whole.back.extend(back);
				continue;
			}
			first = entry.part_of.as_ref().map(|whole| whole.first);
			past.push(Self { id, title: String::from(entry.name()), has_ended, is_readable: true, back });
		}
		// the journal keeps what was typed, and the list shows it as the activity log would
		for past in &mut past {
			past.title = Entry::shown(&past.title).to_string();
			for back in &mut past.back {
				if let Back::Words(words) = back {
					*words = Entry::shown(words).to_string();
				}
			}
		}
		Ok(past)
	}

	/// what comes back, as far as the entry says it by itself, with the steps before it in the same rebase
	fn back(entry: &Entry, steps: &[Entry]) -> Vec<Back> {
		let Some(after) = &entry.after else {
			return vec![Back::Words(String::from(Self::NOT_OVER))];
		};
		let before = &entry.before;
		// the changes that a step brought back are the ones that an earlier step put aside, and are named there
		if entry.part_of.is_some() && entry.kind == Kind::Applied {
			return Self::written_over(entry, steps);
		}
		match (before, after) {
			(State::Index { file: Some((path, _)), .. }, State::Index { .. }) => {
				Self::files("These files are in conflict again", [Repository::path(path)].into())
			}
			(State::Index { staged, .. }, State::Index { staged: left, .. }) => {
				let changed = Self::changed(staged, left);
				let paths = changed.map(|path| Repository::path(&path.path)).collect();
				Self::files("These files are staged as they were before", paths)
			}
			(State::Head { branch, commit, along, .. }, State::Head { branch: left_branch, along: left_along, .. }) => {
				let commit = commit.as_deref().map(Commit::short);
				let name = branch.as_deref().map(Self::name);
				let words = match (name, commit) {
					// a pick, a revert or a merge that only staged something left the branch where it was
					_ if before.has_the_checkout_of(after) => String::from("The files and what's staged are as they were before"),
					(Some(name), Some(commit)) if branch == left_branch => {
						format!("{name} goes back to {commit}")
					}
					(Some(name), Some(commit)) => {
						format!("{name} is checked out again, at {commit}")
					}
					(Some(name), None) => format!("{name} goes back to having no commits"),
					(None, Some(commit)) => format!("Commit {commit} is checked out again"),
					(None, None) => String::from("Nothing is checked out, as before"),
				};
				let mut back = vec![Back::Words(words)];
				if let (Kind::Created, Some(made)) = (entry.kind, left_branch) {
					back.push(Back::Words(format!("Branch {} is deleted", Self::name(made))));
				}
				let along = along.iter().zip(left_along);
				back.extend(
					along.filter_map(|((name, commit), (_, left))| Self::branch(name, commit.as_deref(), left.as_deref())),
				);
				back.extend(Self::written_over(entry, steps));
				back
			}
			(State::Branches(branches), State::Branches(left)) => {
				let pairs = branches.iter().zip(left);
				let back = pairs.filter_map(|(branch, left)| {
					let moved = Self::branch(&branch.name, branch.commit.as_deref(), left.commit.as_deref());
					// what a branch follows is told only where nothing else became of it
					let follows = (entry.kind == Kind::Configured).then(|| Self::follows(branch));
					moved.or(follows)
				});
				back.collect()
			}
			(State::Tag { name, object }, State::Tag { .. }) => {
				let name = name.strip_prefix(b"refs/tags/").unwrap_or(name);
				let name = String::from_utf8_lossy(name);
				vec![Back::Words(match object {
					Some(_) => format!("Tag {name} comes back"),
					None => format!("Tag {name} is deleted"),
				})]
			}
			(State::WorkingCopy(_), State::WorkingCopy(_)) => Self::changes(entry, after),
			(State::Applied { stash, is_listed: was_listed, .. }, State::Applied { is_listed, .. }) => {
				// one that holds a single file of another stash was never in the list
				let mut back = match *was_listed && !is_listed {
					true => vec![Self::stash(&stash.words)],
					false => Vec::new(),
				};
				back.extend(Self::changes(entry, after));
				back
			}
			(State::Stashes { list, copies, gone, .. }, State::Stashes { list: left, .. }) => {
				let deleted = list.iter().filter(|stash| !left.contains(stash));
				let deleted = deleted.map(|stash| Self::stash(&stash.words));
				let put_aside = copies.iter().map(|copy| &copy.path).chain(gone);
				let put_aside = put_aside.map(|path| Repository::path(path)).collect();
				let mut back = deleted.collect::<Vec<_>>();
				back.extend(Self::files("The changes in these files come back", put_aside));
				back
			}
			(State::Files { .. }, State::Files { .. }) => {
				let left = after.files();
				let gone = before.files().into_iter();
				let gone = gone.filter(|file| !left.contains(file));
				Self::files("These files come back", gone.collect())
			}
			(State::Patterns { file, line, .. }, State::Patterns { .. }) => {
				let file = match file {
					PatternFile::Gitignore => ".gitignore",
					PatternFile::Exclude => ".git/info/exclude",
				};
				let line = String::from_utf8_lossy(line);
				vec![Back::Words(format!("{line} is removed from {file}"))]
			}
			(State::Settings(settings), State::Settings(left)) => {
				let changed = settings.iter().filter(|setting| !left.contains(setting));
				let words = changed.map(|(setting, values)| match values.last() {
					// a command that logs in can hold a password
					Some(value) => {
						format!("{setting} is {} again", Redacted::from_arguments(value))
					}
					None => format!("{setting} is no longer set"),
				});
				words.map(Back::Words).collect()
			}
			(State::Fetched(found), State::Fetched(left)) => {
				let left = left.iter().map(|(name, _)| name).collect::<BTreeSet<_>>();
				let gone = found.iter().filter(|(name, _)| !left.contains(name));
				gone.map(|(name, object)| Self::reference(name, object)).collect()
			}
			(
				State::Remotes { settings, references, .. },
				State::Remotes { settings: left_settings, references: left, .. },
			) => {
				let known = left_settings.iter().collect::<BTreeSet<_>>();
				let gone = settings.iter().filter(|setting| !known.contains(setting));
				let gone = gone.map(|setting| {
					let name = String::from_utf8_lossy(&setting.name);
					format!("{name} is {} again", setting.shown())
				});
				let names = settings.iter().map(|setting| &setting.name);
				let names = names.collect::<BTreeSet<_>>();
				let made = left_settings.iter();
				let made = made.filter(|setting| !names.contains(&setting.name));
				let made = made.map(|setting| format!("{} is no longer set", String::from_utf8_lossy(&setting.name)));
				let left = left.iter().flatten().collect::<BTreeSet<_>>();
				let references = references.iter().flatten();
				let references = references.filter(|reference| !left.contains(reference));
				let references = references.map(|reference| Self::reference(&reference.name, &reference.commit));
				gone.chain(made).map(Back::Words).chain(references).collect()
			}
			(State::Worktree { path, is_there, .. }, State::Worktree { .. }) => {
				let path = Repository::path(path);
				vec![Back::Words(match is_there {
					true => format!("The worktree at {} comes back", path.display()),
					false => format!("The worktree at {} is removed", path.display()),
				})]
			}
			(State::SubmoduleSettings { name, .. }, _) => {
				vec![Back::Words(format!("Submodule {} is no longer initialized", String::from_utf8_lossy(name)))]
			}
			(State::Submodule { path, checkout }, _) => {
				let path = Repository::path(path);
				let commit = match checkout.as_deref() {
					Some(State::Head { commit, .. }) => commit.as_deref(),
					_ => None,
				};
				vec![Back::Words(match commit {
					Some(commit) => {
						format!("{} is at {} again", path.display(), Commit::short(commit))
					}
					None => format!("{} is empty again", path.display()),
				})]
			}
			_ => Vec::new(),
		}
	}

	/// what becomes of a branch that was at one commit and was left at another one
	fn branch(branch: &[u8], commit: Option<&str>, left: Option<&str>) -> Option<Back> {
		let name = Self::name(branch);
		match (commit, left) {
			(Some(commit), None) => Some(Self::reference(branch, commit)),
			(None, Some(_)) => Some(Back::Words(format!("Branch {name} is deleted"))),
			(Some(commit), Some(left)) if commit != left => {
				let commit = Commit::short(commit);
				Some(Back::Words(format!("{name} goes back to {commit}")))
			}
			_ => None,
		}
	}

	fn follows(branch: &BranchState) -> Back {
		let name = Self::name(&branch.name);
		let setting = |name: &str| {
			let mut settings = branch.settings.iter();
			let found = settings.find(|setting| setting.name == name)?;
			// a remote can be an address, which can hold a password
			Some(Self::name(&found.shown().bytes))
		};
		Back::Words(match (setting("remote"), setting("merge")) {
			(Some(remote), Some(merge)) if remote == "." => format!("{name} tracks {merge} again"),
			(Some(remote), Some(merge)) => format!("{name} tracks {remote}/{merge} again"),
			_ => format!("{name} no longer tracks a branch"),
		})
	}

	fn written_over(entry: &Entry, steps: &[Entry]) -> Vec<Back> {
		let entries = iter::once(entry).chain(steps);
		let files = entries.filter_map(|entry| {
			let after = entry.after.as_ref()?;
			Some(entry.before.written_over_in(after))
		});
		Self::files("Files that Git overwrote get their old content back", files.flatten().collect())
	}

	/// a branch, a tag or another name that comes back
	fn reference(name: &[u8], commit: &str) -> Back {
		let kinds = [("Tag", &b"refs/tags/"[..]), ("Branch", b"refs/heads/"), ("Branch", b"refs/remotes/")];
		let (kind, name) = kinds
			.into_iter()
			.find_map(|(kind, under)| Some((kind, name.strip_prefix(under)?)))
			.unwrap_or(("Reference", name));
		let (name, commit) = (String::from_utf8_lossy(name), Commit::short(commit));
		Back::Words(format!("{kind} {name} comes back at {commit}"))
	}

	fn stash(words: &[u8]) -> Back {
		let words = String::from_utf8_lossy(words);
		Back::Words(format!("Stash \u{201c}{words}\u{201d} comes back"))
	}

	/// the files that are changed in another way before and after, as far as an undo writes them
	fn changes(entry: &Entry, left: &State) -> Vec<Back> {
		let changed = Self::changed(entry.before.copies(), left.copies());
		let mut changed = changed.map(|copy| Repository::path(&copy.path)).collect();
		// what a hook or an editor wrote beside the files of a discard while it ran stays as it is
		if let Some(own) = &entry.own {
			own.keep_named(&mut changed);
		}
		Self::files("These files are as they were before", changed)
	}

	/// what is only before or only after, looked up in sets because there can be very many
	fn changed<'state, Kept: Ord>(before: &'state [Kept], after: &'state [Kept]) -> impl Iterator<Item = &'state Kept> {
		let [before, after] = [before, after].map(|kept| kept.iter().collect::<BTreeSet<_>>());
		(&before ^ &after).into_iter()
	}

	fn files(words: &str, paths: BTreeSet<PathBuf>) -> Vec<Back> {
		let words = (!paths.is_empty()).then(|| Back::Words(String::from(words)));
		let files = paths.into_iter().map(Back::File);
		words.into_iter().chain(files).collect()
	}

	fn name(branch: &[u8]) -> String {
		String::from_utf8_lossy(Repository::short(branch)).into_owned()
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{Back, Past},
		crate::{
			git::{
				Action, AtStake, Commit, FetchFrom, Half, Hooks, Identity, IndexEntry, Lands, MergeCommit, NewBranch,
				NewPattern, NewTag, NewWorktree, OwnCommits, PatternFile, SignOff, Solution, StagedPath, TreeBranch, Upto,
			},
			sandbox::Sandbox,
			undo::{Journal, Kind, RemoteReference, State},
		},
		std::{
			ffi::OsString,
			fs,
			ops::Range,
			path::{Path, PathBuf},
			time::{Duration, Instant},
		},
	};

	fn words(words: &str) -> Back {
		Back::Words(String::from(words))
	}

	fn file(path: &str) -> Back {
		Back::File(PathBuf::from(path))
	}

	#[test]
	fn of_test_each_action_says_what_comes_back() {
		let sandbox = Sandbox::with_trash();
		let folder = sandbox.committed("says", &[("file", b"0\n"), ("other", b"0\n")]);
		let head = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		let head = Commit::short(&head);
		let done = |action: Action| {
			sandbox.apply(&folder, action).expect("done");
			let past = sandbox.open(&folder).past().expect("readable").swap_remove(0);
			assert!(past.has_ended);
			(past.title, past.back)
		};
		fs::write(folder.join("file"), "1\n").expect("written");
		assert_eq!(
			done(Action::StageAll),
			(String::from("Stage file"), vec![words("These files are staged as they were before"), file("file")])
		);
		assert_eq!(
			done(Action::Commit(String::from("one"), SignOff::No, Hooks::Run)).1,
			[words(&format!("main goes back to {head}"))]
		);
		let one = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		let one = Commit::short(&one);
		let topic = |name: &str, checks_out: bool| {
			Action::CreateBranch(NewBranch {
				name: OsString::from(name),
				start: OsString::from("main"),
				tracks: false,
				checks_out,
			})
		};
		assert_eq!(done(topic("side", false)).1, [words("Branch side is deleted")]);
		assert_eq!(
			done(Action::DeleteBranch(OsString::from("side"), OwnCommits::Keep)).1,
			[words(&format!("Branch side comes back at {one}"))]
		);
		assert_eq!(
			done(topic("topic", true)).1,
			[words(&format!("main is checked out again, at {one}")), words("Branch topic is deleted")]
		);
		assert_eq!(
			done(Action::Switch(OsString::from("main"))),
			(String::from("Check out main"), vec![words(&format!("topic is checked out again, at {one}"))])
		);
		fs::write(folder.join("file"), "2\n").expect("written");
		fs::write(folder.join("other"), "2\n").expect("written");
		assert_eq!(
			done(Action::Discard(vec![PathBuf::from("file")], Upto::Commit)).1,
			[words("These files are as they were before"), file("file")]
		);
		let save = Action::SaveStash { message: String::from("aside"), untracked: false, paths: Vec::new() };
		assert_eq!(done(save).1, [words("The changes in these files come back"), file("other")]);
		let stash = sandbox.text(&folder, &["rev-parse", "stash@{0}"]);
		assert_eq!(done(Action::DeleteStash(stash)).1, [words("Stash \u{201c}On main: aside\u{201d} comes back")]);
		fs::write(folder.join("new"), "mine\n").expect("written");
		let trash = ["new", "file"].map(PathBuf::from).to_vec();
		assert_eq!(
			done(Action::Trash(trash)),
			(String::from("Move 2 files to Trash"), vec![words("These files come back"), file("file"), file("new")])
		);
	}

	#[test]
	fn of_test_what_is_no_commit_and_no_file_says_the_state_from_before_and_not_the_one_after() {
		let sandbox = Sandbox::new();
		let folder = sandbox.holding_a_submodule("says");
		sandbox.git(&folder, &["submodule", "--quiet", "deinit", "--all"]);
		let (_, elsewhere) = sandbox.with_remote("company");
		sandbox.git(&elsewhere, &["push", "--quiet", "origin", "HEAD:gone"]);
		let theirs = sandbox.text(&elsewhere, &["rev-parse", "HEAD"]);
		let theirs = Commit::short(&theirs);
		let inner = sandbox.text(&folder, &["rev-parse", "HEAD:inner"]);
		let inner = Commit::short(&inner);
		let back = |action: Action| {
			let said = format!("{action:?}");
			sandbox.apply(&folder, action).expect(&said);
			let past = sandbox.open(&folder).past().expect("readable");
			let back = past[0].back.iter().map(|back| match back {
				Back::Words(words) => words.clone(),
				Back::File(file) => panic!("{said}: {}", file.display()),
			});
			back.collect::<Vec<_>>()
		};

		let tag = OsString::from("v1");
		let create = Action::CreateTag(NewTag { name: tag.clone(), revision: OsString::from("main"), message: None });
		assert_eq!(back(create), ["Tag v1 is deleted"]);
		assert_eq!(back(Action::DeleteTag(tag)), ["Tag v1 comes back"]);

		let address = sandbox.root().join("company.git");
		let remote = OsString::from("company");
		let add = Action::AddRemote { name: remote.clone(), address: address.clone().into_os_string() };
		assert_eq!(back(add), ["remote.company.fetch is no longer set", "remote.company.url is no longer set"]);
		let fetch = |prunes: bool| Action::Fetch(FetchFrom { remote: Some(remote.clone()), prunes });
		sandbox.apply(&folder, fetch(false)).expect("fetched");
		sandbox.git(&elsewhere, &["push", "--quiet", "origin", ":gone"]);
		assert_eq!(back(fetch(true)), [format!("Branch company/gone comes back at {theirs}")]);
		assert_eq!(
			back(Action::RemoveRemote(remote.clone())),
			[
				String::from("remote.company.fetch is +refs/heads/*:refs/remotes/company/* again"),
				format!("remote.company.url is {} again", address.display()),
				// the name that a remote has for its default branch goes with it and comes back with it
				format!("Branch company/HEAD comes back at {theirs}"),
				format!("Branch company/main comes back at {theirs}"),
			]
		);

		let tree = sandbox.root().join("tree");
		let create = Action::CreateWorktree(NewWorktree {
			folder: tree.clone(),
			branch: TreeBranch::New {
				name: OsString::from("topic"),
				start: OsString::from("refs/heads/main"),
				tracks: false,
			},
		});
		let at = tree.display();
		assert_eq!(back(create), [format!("The worktree at {at} is removed")]);
		assert_eq!(
			back(Action::RemoveWorktree(tree.clone(), AtStake::default())),
			[format!("The worktree at {at} comes back")]
		);

		let path = PathBuf::from("inner");
		assert_eq!(back(Action::InitializeSubmodule(path.clone())), ["Submodule inner is no longer initialized"]);
		// the first update only fills the folder, and the next one takes the submodule off a commit of its own
		let update = Action::UpdateSubmodule(path);
		sandbox.apply(&folder, update.clone()).expect("filled");
		sandbox.commit(&folder.join("inner"), "file", "mine\n");
		let mine = sandbox.text(&folder.join("inner"), &["rev-parse", "HEAD"]);
		let mine = Commit::short(&mine);
		assert_ne!(mine, inner);
		assert_eq!(back(update), [format!("inner is at {mine} again")]);

		let commit_as = |name: &str| {
			let identity = Identity { name: String::from(name), email: format!("{name}@example.invalid"), signing_key: None };
			let setup = smol::block_on(sandbox.open(&folder).identity_setup(Some(&identity)));
			back(Action::Configure(setup.expect("a setup")))
		};
		assert_eq!(commit_as("work"), ["user.name is no longer set", "user.email is no longer set"]);
		assert_eq!(commit_as("home"), ["user.name is work again", "user.email is work@example.invalid again"]);

		let ignore = |file: PatternFile| Action::Ignore(NewPattern::Extension(OsString::from("log")), file);
		assert_eq!(back(ignore(PatternFile::Gitignore)), ["*.log is removed from .gitignore"]);
		assert_eq!(back(ignore(PatternFile::Exclude)), ["*.log is removed from .git/info/exclude"]);
	}

	#[test]
	fn of_test_branches_that_moved_along_and_what_a_branch_followed_are_told() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("follows");
		let track = |followed: Option<&str>| {
			let track = Action::Track { branch: OsString::from("main"), followed: followed.map(OsString::from) };
			sandbox.apply(&folder, track).expect("tracks");
			sandbox.open(&folder).past().expect("readable").swap_remove(0).back
		};
		assert_eq!(track(None), [words("main tracks origin/main again")]);
		assert_eq!(track(Some("refs/remotes/origin/main")), [words("main no longer tracks a branch")]);
		let [old, new] = ["a", "b"].map(|letter| letter.repeat(40));
		let head = |commit: &str, along: [Option<&String>; 3]| State::Head {
			branch: Some(b"refs/heads/topic".to_vec()),
			commit: Some(String::from(commit)),
			index: None,
			copies: Vec::new(),
			along: ["moved", "gone", "made"]
				.map(|name| format!("refs/heads/{name}").into_bytes())
				.into_iter()
				.zip(along.map(Option::<&String>::cloned))
				.collect(),
		};
		let journal = Journal::new(&folder.join(".git"));
		let before = head(&old, [Some(&old), Some(&old), None]);
		let entry = journal.begin(Kind::Moved, String::from("Rebase"), before);
		let after = head(&new, [Some(&new), None, Some(&new)]);
		journal.finish(entry.expect("written"), after).expect("written");
		let past = sandbox.open(&folder).past().expect("readable");
		let old = Commit::short(&old);
		assert_eq!(
			past[0].back,
			[
				words(&format!("topic goes back to {old}")),
				words(&format!("moved goes back to {old}")),
				words(&format!("Branch gone comes back at {old}")),
				words("Branch made is deleted"),
			]
		);
	}

	#[test]
	fn of_test_resolved_file_is_in_conflict_again() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_two_sides("resolved");
		sandbox.stops(&folder, &["merge", "topic"]);
		let repository = sandbox.open(&folder);
		let shown = smol::block_on(repository.sides(Path::new("file")));
		let shown = shown.expect("readable").expect("two sides");
		let solution = Solution::Whole(shown, Half::Here);
		let resolve = Action::Resolve(Box::new(solution));
		sandbox.apply(&folder, resolve).expect("resolved");
		let past = repository.past().expect("readable").swap_remove(0);
		assert_eq!(past.title, "Resolve file");
		assert_eq!(past.back, [words("These files are in conflict again"), file("file")]);
	}

	#[test]
	fn of_test_very_many_staged_files_and_remote_branches_are_told_at_once() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("many", &[("file", b"0\n")]);
		let journal = Journal::new(&folder.join(".git"));
		let blob = "a".repeat(40);
		let staged = |numbers: Range<usize>| State::Index {
			staged: numbers
				.map(|number| StagedPath {
					path: format!("folder/{number:05}").into_bytes(),
					committed: None,
					entries: vec![IndexEntry { mode: String::from("100644"), blob: blob.clone(), stage: 0 }],
				})
				.collect(),
			commit: None,
			file: None,
		};
		let remote = |remote: &str| State::Remotes {
			names: vec![b"new".to_vec(), b"old".to_vec()],
			settings: Vec::new(),
			branches: Vec::new(),
			references: Some(
				(0..20_000)
					.map(|number| RemoteReference {
						name: format!("refs/remotes/{remote}/{number:05}").into_bytes(),
						commit: blob.clone(),
						points_at: Vec::new(),
					})
					.collect(),
			),
		};
		for (kind, before, after) in [
			(Kind::Staged, staged(0..20_000), staged(1..20_000)),
			(Kind::Staged, staged(1..20_000), staged(1..20_001)),
			(Kind::Renamed, remote("old"), remote("new")),
		] {
			let entry = journal.begin(kind, String::from("many"), before);
			journal.finish(entry.expect("written"), after).expect("written");
		}
		let began = Instant::now();
		let past = sandbox.open(&folder).past().expect("readable");
		// one look at every file for every other file takes far longer, on any mac
		assert!(began.elapsed() < Duration::from_secs(8), "{:?}", began.elapsed());
		let [renamed, second, first] = &past[..] else {
			panic!("{} actions", past.len());
		};
		assert_eq!(renamed.back.len(), 20_000);
		let staged = words("These files are staged as they were before");
		assert_eq!(second.back, [staged.clone(), file("folder/20000")]);
		assert_eq!(first.back, [staged, file("folder/00000")]);
	}

	#[test]
	fn of_test_switch_that_brought_changes_along_is_one_line_with_the_branch_and_the_files() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("one line");
		let head = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		fs::write(folder.join("mine"), "1\n").expect("written");
		sandbox.git(&folder, &["add", "mine"]);
		let switch = Action::WithStash {
			message: String::from("aside"),
			reapplies: true,
			then: Box::new(Action::Switch(OsString::from("other"))),
		};
		sandbox.apply(&folder, switch).expect("switched");
		let past = sandbox.open(&folder).past().expect("readable");
		let [past] = &past[..] else {
			panic!("{past:?}");
		};
		assert_eq!(past.title, "Check out other");
		assert_eq!(
			past.back,
			[
				words(&format!("main is checked out again, at {}", Commit::short(&head))),
				words("The changes in these files come back"),
				file("mine"),
			]
		);
		assert_eq!(sandbox.open(&folder).undoable().entries[0], past.id);
	}

	#[test]
	fn of_test_what_has_no_end_and_what_is_damaged_is_told_and_what_is_too_old_is_not_there() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("odd", &[("file", b"0\n")]);
		assert_eq!(sandbox.open(&folder).past(), Ok(Vec::new()));
		let journal = Journal::new(&folder.join(".git"));
		let begin = |title: &str| {
			let state = State::Branches(Vec::new());
			let entry = journal.begin(Kind::Created, String::from(title), state);
			entry.expect("written")
		};
		let (old, damaged, stopped) = (begin("old"), begin("damaged"), begin("stopped"));
		let entries = folder.join(".git/gooey/undo");
		let named = |id: u64| entries.join(format!("{id:020}.json"));
		// a day more than an entry lives
		let id = old.id - 15 * 24 * 60 * 60 * 1_000_000;
		fs::rename(named(old.id), named(id)).expect("older");
		fs::write(named(damaged.id), "{").expect("written");
		let past = sandbox.open(&folder).past().expect("readable");
		let told = past.iter().map(|past| (past.id, past.has_ended, &past.back[..]));
		assert_eq!(
			told.collect::<Vec<_>>(),
			[
				(stopped.id, false, &[words(Past::NOT_OVER)][..]),
				(damaged.id, false, &[words("An undo entry is damaged and can't be read")][..]),
			]
		);
	}

	#[test]
	fn of_test_file_that_a_hook_wrote_beside_a_discarded_one_is_not_said_to_come_back() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("beside", &[("file", b"0\n"), ("other", b"0\n")]);
		fs::write(folder.join("file"), "staged\n").expect("written");
		sandbox.git(&folder, &["add", "file"]);
		fs::write(folder.join("other"), "1\n").expect("written");
		// a hook that adds a line to the other changed file once, when the discard has written its own
		Sandbox::with_hook(
			&folder,
			"post-index-change",
			"grep -q staged file && exit 0\nrm \"$0\"\nprintf 'hook\\n' >> other",
		);
		let discard = Action::Discard(vec![PathBuf::from("file")], Upto::Commit);
		let discarded = sandbox.apply(&folder, discard);
		assert!(discarded.is_ok(), "{discarded:?}");
		assert_eq!(fs::read(folder.join("other")).expect("readable"), b"1\nhook\n");
		let past = sandbox.open(&folder).past().expect("readable");
		assert_eq!(past[0].back, [words("These files are as they were before"), file("file")]);
		sandbox.apply(&folder, Action::Undo(None)).expect("undone");
		assert_eq!(fs::read(folder.join("other")).expect("readable"), b"1\nhook\n");
	}

	#[test]
	fn of_test_setting_with_a_password_is_shown_with_the_mark_and_comes_back_in_full() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("shown with the mark");
		let address = "https://somebody:HUNTER2@example.com/some.git";
		sandbox.git(&folder, &["config", "branch.main.remote", address]);
		sandbox.git(&folder, &["branch", "other"]);
		sandbox.git(&folder, &["config", "branch.other.pushremote", address]);
		let head = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		let back = |action: Action| {
			sandbox.apply(&folder, action).expect("done");
			sandbox.open(&folder).past().expect("readable").swap_remove(0).back
		};
		// what a branch follows is said with the address that it is fetched from
		let stop = Action::Track { branch: OsString::from("main"), followed: None };
		assert_eq!(back(stop), [words("main tracks https://somebody:[removed]@example.com/some.git/main again")]);
		// a branch that goes takes its settings along, of which the list says nothing
		let delete = Action::DeleteBranch(OsString::from("other"), OwnCommits::GiveUp);
		let comes_back = format!("Branch other comes back at {}", Commit::short(&head));
		assert_eq!(back(delete), [words(&comes_back)]);
		for _ in 0..2 {
			sandbox.apply(&folder, Action::Undo(None)).expect("undone");
		}
		for setting in ["branch.main.remote", "branch.other.pushremote"] {
			assert_eq!(sandbox.text(&folder, &["config", setting]), address);
		}
	}

	#[test]
	fn of_test_pick_revert_and_squash_that_only_staged_do_not_say_that_the_branch_goes_back() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("only staged");
		sandbox.commit(&folder, "mine", "1\n");
		let (head, other) =
			(sandbox.text(&folder, &["rev-parse", "main"]), OsString::from(sandbox.text(&folder, &["rev-parse", "other"])));
		let start = sandbox.snapshot(&folder);
		for action in [
			Action::CherryPick(vec![other], Lands::Staged),
			Action::Revert(OsString::from("refs/heads/main"), Lands::Staged),
			Action::Merge(OsString::from("refs/heads/other"), MergeCommit::Never),
		] {
			let said = format!("{action:?}");
			sandbox.apply(&folder, action).expect("staged");
			assert_eq!(sandbox.text(&folder, &["rev-parse", "main"]), head);
			let back = sandbox.open(&folder).past().expect("readable").swap_remove(0).back;
			let moves = words(&format!("main goes back to {}", Commit::short(&head)));
			assert!(!back.contains(&moves), "{said}: main is there already, and only the staged file goes: {back:?}");
			sandbox.apply(&folder, Action::Undo(None)).expect("undone");
			assert_eq!(sandbox.snapshot(&folder), start, "{said}");
		}
	}

	#[test]
	fn reference_test_name_that_is_neither_a_tag_nor_a_branch_is_called_neither() {
		let commit = "a".repeat(40);
		assert_eq!(
			Past::reference(b"refs/notes/commits", &commit),
			words("Reference refs/notes/commits comes back at aaaaaaaa")
		);
	}
}
