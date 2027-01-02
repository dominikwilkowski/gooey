use {
	super::Repository,
	crate::{
		command::{Effect, Invocation},
		undo::Entry,
		vcs::{Back, Commit, Failure, Field, Past, Unreadable},
	},
	smol::future,
	std::{
		collections::BTreeMap,
		ffi::OsStr,
		os::unix::ffi::OsStrExt,
		path::{Path, PathBuf},
		sync::{MutexGuard, PoisonError},
		time::{Duration, UNIX_EPOCH},
	},
};

/// one entry of the operation log, where jj writes down everything that changes the repository
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Operation {
	pub id: String,
	/// more than one where two were written at the same time, and none for the first one of all
	pub parents: Vec<String>,
	/// in seconds since 1970
	pub ended: u64,
	/// whether it only took the files on the disk into the current change
	pub is_save: bool,
	/// the name of the workspace as jj writes it, with its sign, and nothing for what made the first one
	pub workspace: String,
	pub description: String,
	/// what was typed or run
	pub command: String,
	pub moves: Moves,
}

/// what an operation moved: something here, what jj knows of a remote, or both
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Moves {
	Here,
	Remote,
	/// an undo that leaves the remotes as they are would have a bookmark here be behind what the remote is known to
	/// have, as if its changes were dropped
	Both,
}

/// what one undo takes back, or the redo of it
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Step {
	pub title: String,
	/// what is as it was after it was taken back, which is to be said then
	pub leaves: Option<&'static str>,
	/// the newest operation when this was worked out, without which it would take back something else
	pub seen: String,
	/// the operation whose state comes back
	pub to: String,
	/// whether what jj knows of the remotes stays as it is, because something was pushed since
	/// the remote has it by now, and a state from before that would have the next fetch delete a bookmark here that the
	/// push deleted there
	pub keeps_remotes: bool,
}

impl Moves {
	fn of(description: &str) -> Self {
		let words = description.split(' ').collect::<Vec<_>>();
		match words[..] {
			["fetch", "from", "git", ..] => Self::Both,
			["track" | "untrack", "remote", ..] | [_, "git", "remote", ..] => Self::Remote,
			_ => Self::Here,
		}
	}
}

impl Operation {
	const TEMPLATE: [&'static str; 7] = [
		"self.id()",
		"parents.map(|parent| parent.id()).join(\",\")",
		"self.time().end().format(\"%s\")",
		"if(self.snapshot(), \"+\", \"-\")",
		"self.workspace_name()",
		"self.description()",
		"self.attributes()",
	];

	fn parse(fields: &[&[u8]]) -> Option<Self> {
		let [id, parents, ended, is_save, workspace, description, command] = fields else {
			return None;
		};
		let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
		let parents = parents.split(|byte| *byte == b',').filter(|parent| !parent.is_empty());
		let description = text(description);
		Some(Self {
			id: Field::hash(id)?,
			parents: parents.map(Field::hash).collect::<Option<_>>()?,
			ended: Field::number(ended)?.try_into().ok()?,
			is_save: *is_save == b"+",
			workspace: text(workspace),
			moves: Moves::of(&description),
			description,
			command: text(command),
		})
	}

	/// the operation whose state this one brought back whole, for an undo, a redo and a restore
	fn brought_back(&self) -> Option<&str> {
		// the description is the same where only a part came back, and all but the remotes is as much as an undo does
		if self.command.contains("--what") && !self.command.contains("--what=repo") {
			return None;
		}
		let did = ["undo: ", "redo: "].iter().find_map(|did| self.description.strip_prefix(did));
		did.unwrap_or(&self.description).strip_prefix("restore to operation ")
	}

	/// what it did in the words of jj, with the start of each id
	pub fn title(&self) -> String {
		Self::in_words(self.is_save, &self.description)
	}

	pub(super) fn in_words(is_save: bool, description: &str) -> String {
		if is_save {
			return String::from("File edits");
		}
		let words = description.lines().next().unwrap_or_default().split(' ').map(|word| match word.len() {
			40.. if Field::hash(word.as_bytes()).is_some() => Commit::short(word),
			_ => word,
		});
		let words = words.collect::<Vec<_>>().join(" ");
		let mut letters = words.chars();
		let title = letters.next().map(|first| first.to_uppercase().chain(letters).collect::<String>());
		// the address of a remote can have a password in it
		Entry::shown(&title.unwrap_or_default()).to_string()
	}
}

impl Operation {
	/// how many of these belong to one action with the first one, and nothing where it takes more than these to tell
	/// each pause while i edit leaves a save behind, and nobody knows one from the next
	fn together(operations: &[Self]) -> Option<usize> {
		let mut count = 1;
		loop {
			let oldest = operations.get(count - 1)?;
			// jj adds a workspace first and then its change, and one without the other is nothing to go back to
			if oldest.description.starts_with("create initial working-copy commit in workspace ")
				&& operations.get(count)?.description.starts_with("add workspace ")
			{
				return Some(count + 1);
			}
			if !oldest.is_save || oldest.parents.iter().all(|parent| Repository::is_root(parent)) {
				return Some(count);
			}
			let before = operations.get(count)?;
			if !before.is_save || before.workspace != oldest.workspace || oldest.parents != [before.id.as_str()] {
				return Some(count);
			}
			count += 1;
		}
	}

	/// the operation that an undo of this one goes back to, which is none for the one that made the repository, and
	/// for two that were done at the same time
	pub(super) fn before(&self) -> Option<&str> {
		match &self.parents[..] {
			[before] if !Repository::is_root(before) => Some(before),
			_ => None,
		}
	}

	/// whether i had jj track or no longer track files by their names, which leaves them on the disk
	pub(super) fn tracks_by_name(&self) -> bool {
		self.tracks() || self.description == "untrack paths"
	}

	pub(super) fn tracks(&self) -> bool {
		self.description == "track paths"
	}

	/// what led to the newest state and to the one at another operation since they were the same, each with the newest
	/// first and with the last one that both have at its end, and nothing where these don't go back that far
	/// what an undo took back led to neither of them
	pub(super) fn apart<'log>(operations: &'log [Self], to: &str) -> Option<[Vec<&'log Self>; 2]> {
		let place = |id: &str| operations.iter().position(|operation| operation.id == id);
		let led_to = |mut at: usize| {
			let mut led = Vec::new();
			while let Some(operation) = operations.get(at) {
				match operation.brought_back() {
					Some(earlier) => at = place(earlier)?,
					None => {
						led.push(at);
						at += 1;
					}
				}
			}
			Some(led)
		};
		let (now, then) = (led_to(0)?, led_to(place(to)?)?);
		let both = now.iter().find(|at| then.contains(at))?;
		Some([&now, &then].map(|led| led.iter().take_while(|at| *at <= both).map(|at| &operations[*at]).collect()))
	}

	/// whether it was done in the workspace with this name, where an old jj never wrote it down
	/// jj takes nothing back that was done in another one, whose files would no longer fit to its change
	fn is_of(&self, workspace: &str) -> bool {
		self.workspace.is_empty() || self.workspace == workspace
	}

	/// the step that takes back what was done just now, on top of everything else
	pub(super) fn taken_back(self) -> Option<Step> {
		let to = self.before().map(String::from)?;
		Some(Step { title: self.title(), leaves: self.leaves(), to, keeps_remotes: self.only_pushed(), seen: self.id })
	}

	/// the remote that it pushed to
	fn pushed_to(&self) -> Option<&str> {
		self.description.strip_prefix("push ")?.rsplit_once(" to git remote ").map(|(_, remote)| remote)
	}

	/// whether only the bookmarks before and after it tell what it moved
	/// a fetch of git in the terminal looks like a commit of git there, and a bookmark can be here before it is tracked
	fn has_to_be_asked(&self) -> bool {
		self.description == "import git refs" || self.is_track()
	}

	fn is_track(&self) -> bool {
		self.description.starts_with("track remote bookmark")
	}

	/// whether nothing here changed but what jj knows of a remote, so that there is nothing to take back
	/// a push can also make the bookmark that it pushes
	fn only_pushed(&self) -> bool {
		// jj puts quotes around a word with a sign in it
		let makes = |word: &str| {
			let option = word.trim_start_matches(['\'', '"']).split('=').next();
			option.is_some_and(|option| ["--named", "--change"].contains(&option) || option.starts_with("-c"))
		};
		self.pushed_to().is_some() && !self.command.split_whitespace().any(makes)
	}

	/// what is as it was once this is taken back, because jj never changes it back
	fn leaves(&self) -> Option<&'static str> {
		// add, remove and rename
		let is_about_a_remote = self.description.split(' ').skip(1).take(2).eq(["git", "remote"]);
		match self.pushed_to() {
			Some(_) => Some("The remote still has it"),
			None => is_about_a_remote.then_some("The remotes in Git's config are still the same"),
		}
	}
}

impl Step {
	/// what an undo takes back, by the operations so far with the newest first
	/// nothing where that lies further back than these go, and no step where there is none to take back
	/// an action of several commands that was made here goes back as one
	fn of(operations: &[Operation], workspace: &str, made: &[Self]) -> Option<Option<Self>> {
		let seen = operations.first()?.id.clone();
		// what an undo left behind is the state of an older operation, and the next undo goes on from there
		let mut step = 0;
		loop {
			let newest = operations.get(step)?;
			step += match newest.brought_back() {
				Some(earlier) => 1 + operations[step + 1..].iter().position(|operation| operation.id == earlier)?,
				None if newest.only_pushed() || Self::came_back(&operations[step..]) => 1,
				// what jj knows of a remote stays as it is below a push, so that there is nothing to take back either
				None if newest.moves == Moves::Remote && operations[..step].iter().any(Operation::only_pushed) => 1,
				None => break,
			};
		}
		let newest = &operations[step];
		let count_to = |id: &str| operations[step..].iter().position(|operation| operation.id == id);
		let made = made.iter().filter(|made| made.seen == newest.id);
		if let Some((made, count)) = made.filter_map(|made| Some((made, count_to(&made.to)?))).next() {
			let keeps_remotes = made.keeps_remotes || operations[..step].iter().any(Operation::only_pushed);
			let brought = operations[step..step + count].iter().any(|operation| operation.moves == Moves::Both);
			return Some((!(keeps_remotes && brought)).then(|| Self { seen, keeps_remotes, ..made.clone() }));
		}
		let count = Operation::together(&operations[step..])?;
		let oldest = &operations[step + count - 1];
		let keeps_remotes = operations[..step + count].iter().any(Operation::only_pushed);
		let to = oldest.before().filter(|_| oldest.is_of(workspace) && !(keeps_remotes && newest.moves == Moves::Both));
		Some(to.map(|to| Self {
			title: newest.title(),
			leaves: newest.leaves(),
			seen,
			to: String::from(to),
			keeps_remotes,
		}))
	}

	/// whether the newest operation only took from git again what an undo had taken out of jj before, such as a remote
	/// every undo brings another one of these, and would otherwise find nothing else to take back
	fn came_back(operations: &[Operation]) -> bool {
		let [again, undo, before, ..] = operations else {
			return false;
		};
		let is_import = |operation: &Operation| operation.description == "import git refs";
		is_import(again) && undo.brought_back().is_some() && is_import(before)
	}
}

impl Past {
	/// the actions that these operations were, the newest first, where the oldest ones may be missing
	/// those of another workspace only show here, and what came before them can't go back without them
	fn of_operations(operations: &[Operation], workspace: &str, has_more: bool) -> Vec<Self> {
		let mut past = Vec::new();
		let (mut rest, mut leaves) = (operations, None);
		// going back to before two that were done at the same time would mean to choose one of them
		let mut is_one_line = true;
		let (mut only_pushed, mut keeps_remotes, mut has_fetched) = (true, false, false);
		// the root is nothing that was done
		while let Some(newest) = rest.first().filter(|newest| !newest.parents.is_empty()) {
			// a part of the saves would be another action once the rest of them is read
			let Some(count) = Operation::together(rest).or((!has_more).then_some(rest.len())) else {
				break;
			};
			let (action, older) = rest.split_at(count);
			let oldest = &action[count - 1];
			rest = older;
			leaves = leaves.or(newest.leaves());
			only_pushed &= newest.only_pushed() || (keeps_remotes && newest.moves == Moves::Remote);
			keeps_remotes |= newest.only_pushed();
			has_fetched |= newest.moves == Moves::Both;
			is_one_line &= oldest.before().is_some() && oldest.is_of(workspace);
			let title = newest.title();
			let step =
				oldest.before().filter(|_| is_one_line && !only_pushed && !(keeps_remotes && has_fetched)).map(|to| Step {
					title: match past.len() {
						0 => title.clone(),
						newer => format!("{} actions, down to {title}", newer + 1),
					},
					leaves,
					seen: operations[0].id.clone(),
					to: String::from(to),
					keeps_remotes,
				});
			// a save has the command that it came before, which has a row of its own
			let command = newest.command.strip_prefix("args: ").filter(|_| !newest.is_save);
			let command = command.map(|command| Entry::shown(command).to_string());
			let remote = newest.pushed_to().map(|remote| format!("{remote} keeps it, whatever you undo"));
			let elsewhere = (!oldest.is_of(workspace)).then(|| format!("Done in the workspace {}", oldest.workspace));
			let words = remote.into_iter().chain(elsewhere).map(Back::Words);
			past.push(Self {
				id: u64::from_str_radix(oldest.id.get(..16).unwrap_or(&oldest.id), 16).unwrap_or_default(),
				began: UNIX_EPOCH + Duration::from_secs(newest.ended),
				title,
				has_ended: step.is_some(),
				is_readable: step.is_some(),
				back: command.map(Back::Command).into_iter().chain(words).collect(),
				step,
			});
		}
		past
	}
}

impl Repository {
	/// how many operations are read at first, to list them and to find the step that an undo takes back
	pub const OPERATIONS: usize = 200;

	/// the newest operations in one state of the repository, the newest first
	pub async fn operations(&self, at: &str, count: usize) -> Result<Vec<Operation>, Failure> {
		let template = format!("{} ++ \"\\0\"", Self::template(&Operation::TEMPLATE));
		let log = |folder: &Path| {
			Invocation::jj(Effect::Reads, folder, &["operation", "log", "--no-graph"])
				.option("--at-operation", at)
				.option("--limit", count.to_string())
				.option("--template", template)
		};
		let output = self.ask(log).await?;
		let operations = Self::fields(&output, Operation::TEMPLATE.len()).map(|fields| Operation::parse(&fields));
		operations.collect::<Option<_>>().ok_or(Failure::Unreadable(Unreadable::Log))
	}

	/// the same, where each one also knows what it moved
	/// that only matters below a push, and jj has to be asked for every one of them, so it is kept
	async fn operations_that_moved(&self, at: &str, count: usize) -> Result<Vec<Operation>, Failure> {
		let mut operations = self.operations(at, count).await?;
		let push = operations.iter().position(Operation::only_pushed).unwrap_or(operations.len());
		for operation in operations[push..].iter_mut().filter(|operation| operation.has_to_be_asked()) {
			let Some(before) = operation.before() else {
				continue;
			};
			let known = self.moves().get(&operation.id).copied();
			let moves = match known {
				Some(moves) => moves,
				None => self.moved_by(operation, before).await?,
			};
			self.moves().insert(operation.id.clone(), moves);
			operation.moves = moves;
		}
		Ok(operations)
	}

	async fn moved_by(&self, operation: &Operation, before: &str) -> Result<Moves, Failure> {
		let targets = |which: &str| format!("{which}_targets.map(|target| target.commit_id()).join(\",\")");
		let parts = [String::from("if(remote, remote)"), String::from("name"), targets("added"), targets("removed")];
		let template = Self::template(&parts.each_ref().map(|part| &**part));
		let list = |at: &str| {
			let (at, template) = (String::from(at), template.clone());
			self.ask(move |folder| {
				let list = Invocation::jj(Effect::Reads, folder, &["bookmark", "list", "--all-remotes"]);
				list.option("--at-operation", at).option("--template", format!("{template} ++ \"\\0\""))
			})
		};
		let (before, after) = future::zip(list(before), list(&operation.id)).await;
		let (before, after) = (before?, after?);
		let differ = |is_wanted: fn(&[u8]) -> bool| {
			let of = |listed| Self::fields(listed, 4).filter(move |fields| is_wanted(fields[0]));
			!of(&before).eq(of(&after))
		};
		// what git has here is no remote
		let is_about_a_remote = operation.is_track() || differ(|remote| !remote.is_empty() && remote != b"git");
		Ok(match (is_about_a_remote, differ(<[u8]>::is_empty)) {
			(true, true) => Moves::Both,
			(true, false) => Moves::Remote,
			(false, _) => Moves::Here,
		})
	}

	fn moves(&self) -> MutexGuard<'_, BTreeMap<String, Moves>> {
		self.moves.lock().unwrap_or_else(PoisonError::into_inner)
	}

	/// the name of this workspace as an operation has it
	async fn workspace(&self, at: &str) -> Result<String, Failure> {
		let name = ["workspace", "list", "--template=if(current_workspace, name ++ \"@\")"];
		let name = self.ask(|folder| Invocation::jj(Effect::Reads, folder, &name).option("--at-operation", at));
		Ok(String::from_utf8_lossy(&name.await?).into_owned())
	}

	/// the newest actions in the operation log, and whether there are more
	pub async fn past(&self, mut count: usize) -> Result<(Vec<Past>, bool), Failure> {
		let latest = self.latest_operation().await?;
		let workspace = self.workspace(&latest).await?;
		loop {
			let operations = self.operations_that_moved(&latest, count).await?;
			let has_more = operations.len() == count;
			let past = Past::of_operations(&operations, &workspace, has_more);
			// so many saves in a row can be one action that no end is in sight
			if !past.is_empty() || !has_more {
				return Ok((past, has_more));
			}
			count *= 10;
		}
	}

	/// the files on the disk that change when the state at an operation comes back, in words and below them the files
	pub async fn files_to_go_back(&self, to: &str) -> Result<Vec<Back>, Failure> {
		let current = ["log", "--no-graph", "--revisions=@", "--template=commit_id"];
		let current = self.ask(|folder| Invocation::jj(Effect::Reads, folder, &current).option("--at-operation", to));
		let to = Self::revset(Some(OsStr::from_bytes(&current.await?)))?;
		let parts = ["self.status_char()", "self.source().path()", "self.target().path()"];
		let template = format!("{} ++ \"\\0\"", Self::template(&parts));
		let diff = |folder: &Path| {
			Invocation::jj(Effect::Reads, folder, &["diff", "--from=@"]).option("--to", to).option("--template", template)
		};
		let mut found = BTreeMap::<_, Vec<_>>::new();
		for file in Self::fields(&self.ask(diff).await?, parts.len()) {
			let [state, old, new] = file[..] else {
				return Err(Failure::Unreadable(Unreadable::Files));
			};
			let [old, new] = [old, new].map(|path| Back::File(PathBuf::from(OsStr::from_bytes(path))));
			let (deleted, changed, back) =
				("These files are deleted", "These files go back to what they were", "These files come back");
			match state {
				b"D" => found.entry(deleted).or_default().push(old),
				b"A" | b"C" => found.entry(back).or_default().push(new),
				b"R" => {
					found.entry(deleted).or_default().push(old);
					found.entry(back).or_default().push(new);
				}
				_ => found.entry(changed).or_default().push(new),
			}
		}
		let found = found.into_iter().map(|(words, files)| [vec![Back::Words(String::from(words))], files].concat());
		Ok(found.flatten().collect())
	}

	pub(super) fn made(&self) -> MutexGuard<'_, Vec<Step>> {
		self.made.lock().unwrap_or_else(PoisonError::into_inner)
	}

	/// what an undo takes back in one state of the repository
	pub(super) async fn step(&self, at: &str) -> Result<Option<Step>, Failure> {
		let mut count = Self::OPERATIONS;
		let (workspace, operations) = future::zip(self.workspace(at), self.operations_that_moved(at, count)).await;
		let (workspace, mut operations) = (workspace?, operations?);
		loop {
			match Step::of(&operations, &workspace, &self.made()) {
				Some(step) => return Ok(step),
				None if operations.len() < count => return Ok(None),
				None => count *= 10,
			}
			operations = self.operations_that_moved(at, count).await?;
		}
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{Moves, Operation, Step},
		crate::{
			jj::Action,
			sandbox::Sandbox,
			vcs::{Back, Commit, Done, Past},
		},
		smol::channel,
		std::{
			fs,
			path::{Path, PathBuf},
			time::Duration,
		},
	};

	impl Operation {
		const SAVE: &'static str = "snapshot working copy";

		fn numbered(number: usize) -> String {
			format!("{number:040x}")
		}

		fn back_to(number: usize) -> String {
			format!("restore to operation {}", Self::numbered(number))
		}

		/// operations in a row with the newest first, which are numbered from 2 behind the one that made the repository
		fn all(descriptions: &[&str]) -> Vec<Self> {
			let first = Self {
				id: Self::numbered(1),
				parents: vec![Self::numbered(0)],
				ended: 1,
				is_save: false,
				workspace: String::new(),
				description: String::from("add workspace 'default'"),
				command: String::new(),
				moves: Moves::Here,
			};
			let mut all = vec![first];
			for description in descriptions {
				Self::add(&mut all, description);
			}
			all
		}

		fn add(all: &mut Vec<Self>, description: &str) {
			let next = Self {
				id: Self::numbered(all.len() + 1),
				parents: vec![all[0].id.clone()],
				ended: 1,
				is_save: description == Self::SAVE,
				workspace: String::from("default@"),
				description: String::from(description),
				command: String::from("args: jj"),
				moves: Moves::of(description),
			};
			all.insert(0, next);
		}
	}

	impl Step {
		/// what an undo takes back and the number of the operation it goes back to
		fn named(operations: &[Operation]) -> Option<(String, usize)> {
			let step = Self::of(operations, "default@", &[]).expect("it goes back far enough")?;
			assert_eq!(step.seen, operations[0].id);
			Some((step.title, usize::from_str_radix(&step.to, 16).expect("a number")))
		}

		/// the titles of one undo after the other, until there is none to take back
		fn all(operations: &mut Vec<Operation>) -> Vec<String> {
			let mut titles = Vec::new();
			while let Some((title, to)) = Self::named(operations) {
				assert!(titles.len() < 20, "it goes round in circles: {titles:?}");
				Operation::add(operations, &Operation::back_to(to));
				titles.push(title);
			}
			titles
		}
	}

	#[test]
	fn of_test_saves_in_a_row_are_one_step_and_the_rebase_before_them_is_the_next() {
		let save = Operation::SAVE;
		let mut operations = Operation::all(&["new empty commit", "rebase", save, save, save]);
		assert_eq!(Step::named(&operations), Some((String::from("File edits"), 3)));
		assert_eq!(Step::all(&mut operations), ["File edits", "Rebase", "New empty commit"]);
	}

	#[test]
	fn of_test_undo_after_undo_goes_further_back_and_never_forth() {
		let mut operations = Operation::all(&["one", "two", "three", "four"]);
		assert_eq!(Step::all(&mut operations), ["Four", "Three", "Two", "One"]);
		assert_eq!(Step::all(&mut operations), <[&str; 0]>::default());
	}

	#[test]
	fn of_test_new_work_after_an_undo_leaves_out_what_was_undone() {
		let mut operations = Operation::all(&["one", "two", &Operation::back_to(2), "three"]);
		assert_eq!(Step::all(&mut operations), ["Three", "One"]);
	}

	#[test]
	fn of_test_undo_and_redo_of_terminal_count_like_mine() {
		let undo = |number| format!("undo: {}", Operation::back_to(number));
		let redo = |number| format!("redo: {}", Operation::back_to(number));
		let mut undone = Operation::all(&["one", "two", "three", &undo(3), &undo(2)]);
		assert_eq!(Step::all(&mut undone), ["One"]);
		let mut redone = Operation::all(&["one", "two", "three", &undo(3), &undo(2), &redo(3)]);
		assert_eq!(Step::all(&mut redone), ["Two", "One"]);
	}

	#[test]
	fn of_test_restore_of_a_part_is_no_state_to_go_to() {
		for command in ["args: jj op restore --what repo @--", "args: jj op restore '--what=remote-tracking' @--"] {
			let mut operations = Operation::all(&["one", "two", &Operation::back_to(2)]);
			operations[0].command = String::from(command);
			let title = format!("Restore to operation {}", Commit::short(&Operation::numbered(2)));
			assert_eq!(Step::named(&operations), Some((title.clone(), 3)), "{command}");
			assert_eq!(Step::all(&mut operations), [&title[..], "Two", "One"], "{command}");
		}
	}

	#[test]
	fn of_test_oldest_operation_has_no_step() {
		assert_eq!(Step::named(&Operation::all(&[])), None);
		// the first of all can be gone, and then a save is the oldest
		let mut operations = Operation::all(&[Operation::SAVE, Operation::SAVE]);
		operations.pop();
		operations[1].parents = vec![Operation::numbered(0)];
		assert_eq!(Step::named(&operations), None);
	}

	#[test]
	fn of_test_undo_that_names_an_abandoned_operation_has_no_step() {
		let operations = Operation::all(&["one", "two", &Operation::back_to(99)]);
		assert_eq!(Step::of(&operations, "default@", &[]), None);
		// nor does one look further than what was read
		let saves = Operation::all(&[Operation::SAVE; 5]);
		assert_eq!(Step::of(&saves[..3], "default@", &[]), None);
	}

	#[test]
	fn of_test_what_git_gives_back_after_each_undo_does_not_stand_in_the_way() {
		let import = "import git refs";
		let mut operations = Operation::all(&["one", "two", "add git remote origin"]);
		let mut titles = Vec::new();
		while let Some((title, to)) = Step::named(&operations) {
			assert!(titles.len() < 20, "it goes round in circles: {titles:?}");
			Operation::add(&mut operations, &Operation::back_to(to));
			Operation::add(&mut operations, import);
			titles.push(title);
		}
		// the first one can be a tag that was made with git since, so it has its turn
		assert_eq!(titles, ["Add git remote origin", "Import git refs", "Two", "One"]);
	}

	#[test]
	fn of_test_save_of_another_workspace_ends_the_run() {
		let mut operations = Operation::all(&["one", Operation::SAVE, Operation::SAVE, Operation::SAVE]);
		operations[1].workspace = String::from("second@");
		assert_eq!(Step::named(&operations), Some((String::from("File edits"), 4)));
		// what the other one did is not mine to take back, and jj says the same
		assert_eq!(Step::named(&operations[1..]), None);
	}

	#[test]
	fn of_test_merge_of_operations_ends_it() {
		let mut operations = Operation::all(&["one", "two", Operation::SAVE, Operation::SAVE]);
		operations[1].parents.push(Operation::numbered(2));
		assert_eq!(Step::named(&operations), None);
		operations[1].is_save = false;
		assert_eq!(Step::named(&operations), Some((String::from("File edits"), 4)));
		assert_eq!(Step::named(&operations[1..]), None);
	}

	impl Past {
		/// the title of each action, with the title of its step and the number of the operation that one goes back to
		fn named(operations: &[Operation], has_more: bool) -> Vec<(String, Option<(String, usize)>)> {
			let past = Self::of_operations(operations, "default@", has_more).into_iter();
			let named = past.map(|past| {
				let step = past.step.map(|step| {
					assert_eq!(step.seen, operations[0].id);
					(step.title, usize::from_str_radix(&step.to, 16).expect("a number"))
				});
				assert_eq!((past.has_ended, past.is_readable), (step.is_some(), step.is_some()));
				(past.title, step)
			});
			named.collect()
		}
	}

	#[test]
	fn past_test_saves_in_a_row_are_one_row_also_over_two_pages() {
		let save = Operation::SAVE;
		let operations = Operation::all(&["one", save, save, save, "two", save]);
		let row = |title: &str, step: &str, to| (String::from(title), Some((String::from(step), to)));
		let whole = [
			row("File edits", "File edits", 6),
			row("Two", "2 actions, down to Two", 5),
			row("File edits", "3 actions, down to File edits", 2),
			row("One", "4 actions, down to One", 1),
			(String::from("Add workspace 'default'"), None),
		];
		assert_eq!(Past::named(&operations, false), whole);
		// a page that ends among the saves leaves them to the next one
		for count in 3..5 {
			assert_eq!(Past::named(&operations[..count], true), whole[..2], "{count}");
		}
		assert_eq!(Past::named(&operations[..6], true), whole[..4]);
		assert_eq!(Past::named(&operations[2..4], true), []);
	}

	#[test]
	fn past_test_new_save_keeps_the_id_of_the_row() {
		let save = Operation::SAVE;
		// the numbers here are too small for the start of an id, which is what a row goes by
		let long = |mut operations: Vec<Operation>| {
			for operation in &mut operations {
				operation.id = operation.id.chars().rev().collect();
				operation.parents = operation.parents.iter().map(|parent| parent.chars().rev().collect()).collect();
			}
			Past::of_operations(&operations, "default@", false).into_iter().map(|past| past.id).collect::<Vec<_>>()
		};
		let (before, after) = (long(Operation::all(&["one", save])), long(Operation::all(&["one", save, save])));
		assert_eq!(before, after);
		assert_eq!(before.len(), 3);
		assert!(before[0] != before[1] && before[1] != before[2], "{before:?}");
	}

	#[test]
	fn past_test_oldest_operation_and_what_is_below_a_merge_have_no_button() {
		let mut operations = Operation::all(&["one", "two", "three"]);
		operations[1].parents.push(Operation::numbered(2));
		let can_go = Past::named(&operations, false).into_iter().map(|(title, step)| (title, step.is_some()));
		let expected = [("Three", true), ("Two", false), ("One", false), ("Add workspace 'default'", false)];
		assert_eq!(can_go.collect::<Vec<_>>(), expected.map(|(title, can_go)| (String::from(title), can_go)));
	}

	#[test]
	fn past_test_work_of_another_workspace_has_no_button_and_nothing_below_it_has() {
		let mut operations = Operation::all(&["one", Operation::SAVE, "two"]);
		operations[1].workspace = String::from("second@");
		let past = Past::of_operations(&operations, "default@", false);
		assert_eq!(past.iter().map(|past| past.step.is_some()).collect::<Vec<_>>(), [true, false, false, false]);
		// and a save doesn't claim the command that it came before
		assert_eq!(past[1].back, [Back::Words(String::from("Done in the workspace second@"))]);
		// what an old jj did names none
		operations[1].workspace = String::new();
		assert!(Past::of_operations(&operations, "default@", false)[1].step.is_some());
	}

	#[test]
	fn past_test_push_stays_on_its_remote_and_no_password_shows_in_a_command() {
		let mut operations = Operation::all(&["one", "push bookmark main to git remote origin", "two"]);
		operations[0].command = String::from("args: jj git remote add it https://me:hunter2@example.invalid/it");
		let past = Past::of_operations(&operations, "default@", false);
		let Back::Command(command) = &past[0].back[0] else { panic!("no command: {:?}", past[0].back) };
		assert!(command.starts_with("jj git remote add it https://") && !command.contains("hunter2"), "{command}");
		assert_eq!(past[1].back[1..], [Back::Words(String::from("origin keeps it, whatever you undo"))]);
		// also where the push goes along with something newer or older
		let leaves = past.iter().map(|past| past.step.as_ref().and_then(|step| step.leaves).is_some());
		assert_eq!(leaves.collect::<Vec<_>>(), [false, true, true, false]);
		// there is nothing to go back to where it is the newest one
		let past = Past::of_operations(&operations[1..], "default@", false);
		assert_eq!(past.iter().map(|past| past.step.is_some()).collect::<Vec<_>>(), [false, true, false]);
		let titles = |operations: &[Operation]| Step::of(operations, "default@", &[]).flatten().map(|step| step.title);
		assert_eq!(titles(&operations[1..]), Some(String::from("One")));
	}

	#[test]
	fn past_test_undo_to_here_and_back_again_ends_where_it_began() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("there");
		for name in ["one", "two"] {
			sandbox.jj_commit(&folder, name);
		}
		fs::write(folder.join("one.txt"), "other").expect("a file");
		let (jj, (_stop, stopped)) = (sandbox.open_jj(&folder), channel::bounded(1));
		smol::block_on(async {
			jj.reading(false).await;
			let (past, has_more) = jj.past(200).await.expect("a log");
			let titles = past.iter().map(|past| past.title.split(' ').next().expect("a word")).collect::<Vec<_>>();
			assert_eq!(titles, ["File", "Commit", "File", "Commit", "File", "Add"]);
			assert!(!has_more);
			assert!(past.iter().all(|past| past.began.elapsed().expect("it was before") < Duration::from_secs(600)));
			let step = past[2].step.clone().expect("a step");
			let words = |words: &str| Back::Words(String::from(words));
			let file = |name: &str| Back::File(PathBuf::from(name));
			assert_eq!(
				jj.files_to_go_back(&step.to).await,
				Ok(vec![
					words("These files are deleted"),
					file("two.txt"),
					words("These files go back to what they were"),
					file("one.txt"),
				])
			);
			let Ok(Done::SteppedBack(back)) = jj.apply(Action::Undo(step), &stopped).await else { panic!("not undone") };
			assert_eq!(back.title, "3 actions, down to File edits");
			assert!(!folder.join("two.txt").exists());
			assert_eq!(fs::read_to_string(folder.join("one.txt")).expect("a file"), "one");
			// the undo is the newest row now, and its button leads to the same place as the card
			let (past, _) = jj.past(200).await.expect("a log");
			let undo = past[0].step.clone().expect("a step");
			assert_eq!((&undo.seen, &undo.to), (&back.seen, &back.to));
			assert_eq!(
				jj.files_to_go_back(&undo.to).await,
				Ok(vec![
					words("These files come back"),
					file("two.txt"),
					words("These files go back to what they were"),
					file("one.txt"),
				])
			);
			jj.apply(Action::Undo(undo), &stopped).await.expect("back again");
		});
		assert!(folder.join("two.txt").exists());
		assert_eq!(fs::read_to_string(folder.join("one.txt")).expect("a file"), "other");
	}

	#[test]
	fn title_test_ids_are_short_and_no_password_shows() {
		let title = |description: &str| Operation::all(&[description])[0].title();
		let id = "32a614b1c5d6e7f8a9b0c1d2e3f4a5b6c7d8e9f0";
		assert_eq!(title(&format!("describe commit {id}")), format!("Describe commit {}", Commit::short(id)));
		assert_eq!(title("push bookmark main to git remote origin"), "Push bookmark main to git remote origin");
		assert_eq!(title(""), "");
		let shown = title("fetch from https://me:hunter2@example.invalid/it");
		assert!(shown.starts_with("Fetch from https://") && !shown.contains("hunter2"), "{shown}");
	}

	#[test]
	fn step_test_workspace_with_an_odd_name_undoes_its_own_work_and_not_that_of_another() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("first");
		sandbox.jj(&folder, &["workspace", "add", "--name=second \"one", "../second"]);
		let second = sandbox.root().join("second");
		fs::write(second.join("edit"), "1").expect("a file");
		sandbox.jj(&second, &["util", "snapshot"]);
		let titles = |folder: &Path| {
			let repository = sandbox.open_jj(folder);
			smol::block_on(async {
				let latest = repository.latest_operation().await.expect("an operation");
				repository.step(&latest).await.expect("it can be read").map(|step| step.title)
			})
		};
		assert_eq!((titles(&second), titles(&folder)), (Some(String::from("File edits")), None));
	}

	#[test]
	fn of_test_what_jj_knows_of_a_remote_is_passed_over_below_a_push_and_taken_back_above_it() {
		for knows in [
			"track remote tag v1@origin",
			"untrack remote bookmark main@origin",
			"add git remote second",
			"rename git remote second to third",
		] {
			let mut operations = Operation::all(&["one", knows, "push tag v1 to git remote origin"]);
			assert_eq!(Step::all(&mut operations), ["One"], "{knows}");
			let mut operations = Operation::all(&["push tag v1 to git remote origin", "one", knows]);
			assert_eq!(Step::all(&mut operations).len(), 2, "{knows}");
		}
	}
}
