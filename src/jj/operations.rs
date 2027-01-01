use {
	super::Repository,
	crate::{
		command::{Effect, Invocation},
		undo::Entry,
		vcs::{Commit, Failure, Field, Unreadable},
	},
	smol::future,
	std::path::Path,
};

/// one entry of the operation log, where jj writes down everything that changes the repository
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Operation {
	pub id: String,
	/// more than one where two were written at the same time, and none for the first one of all
	pub parents: Vec<String>,
	/// whether it only took the files on the disk into the current change
	pub is_save: bool,
	/// the name of the workspace as jj writes it, with its sign, and nothing for what made the first one
	pub workspace: String,
	pub description: String,
	/// what was typed or run
	pub command: String,
}

/// what one undo takes back, or the redo of it
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Step {
	pub title: String,
	/// the newest operation when this was worked out, without which it would take back something else
	pub seen: String,
	/// the operation whose state comes back
	pub to: String,
}

impl Operation {
	const TEMPLATE: [&'static str; 6] = [
		"self.id()",
		"parents.map(|parent| parent.id()).join(\",\")",
		"if(self.snapshot(), \"+\", \"-\")",
		"self.workspace_name()",
		"self.description()",
		"self.attributes()",
	];

	fn parse(fields: &[&[u8]]) -> Option<Self> {
		let [id, parents, is_save, workspace, description, command] = fields else {
			return None;
		};
		let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
		let parents = parents.split(|byte| *byte == b',').filter(|parent| !parent.is_empty());
		Some(Self {
			id: Field::hash(id)?,
			parents: parents.map(Field::hash).collect::<Option<_>>()?,
			is_save: *is_save == b"+",
			workspace: text(workspace),
			description: text(description),
			command: text(command),
		})
	}

	/// the operation whose state this one brought back whole, for an undo, a redo and a restore
	fn brought_back(&self) -> Option<&str> {
		// the description is the same where only a part came back
		if self.command.contains("--what") {
			return None;
		}
		let did = ["undo: ", "redo: "].iter().find_map(|did| self.description.strip_prefix(did));
		did.unwrap_or(&self.description).strip_prefix("restore to operation ")
	}

	/// what it did in the words of jj, with the start of each id
	pub fn title(&self) -> String {
		if self.is_save {
			return String::from("File edits");
		}
		let words = self.description.lines().next().unwrap_or_default().split(' ').map(|word| match word.len() {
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

impl Step {
	/// what an undo takes back, by the operations so far with the newest first
	/// nothing where that lies further back than these go, and no step where there is none to take back
	fn of(operations: &[Operation], workspace: &str) -> Option<Option<Self>> {
		let newest = operations.first()?;
		// what an undo left behind is the state of an older operation, and the next undo goes on from there
		let mut step = 0;
		loop {
			step += match operations[step].brought_back() {
				Some(earlier) => 1 + operations[step + 1..].iter().position(|operation| operation.id == earlier)?,
				None if Self::came_back(&operations[step..]) => 1,
				None => break,
			};
		}
		let (mut oldest, mut earlier) = (&operations[step], operations[step + 1..].iter());
		let title = oldest.title();
		// each pause while i edit leaves a save behind, and nobody knows one from the next
		while oldest.is_save && !oldest.parents.iter().all(|parent| Repository::is_root(parent)) {
			let before = earlier.next()?;
			if !before.is_save || before.workspace != oldest.workspace || oldest.parents != [before.id.as_str()] {
				break;
			}
			oldest = before;
		}
		// jj refuses the same: what another workspace did, and what two did at the same time
		Some(match &oldest.parents[..] {
			[to] if !Repository::is_root(to) && oldest.workspace == workspace => {
				Some(Self { title, seen: newest.id.clone(), to: to.clone() })
			}
			_ => None,
		})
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

	/// what is as it was after this step was taken back, because jj never changes it back
	pub fn leaves(&self) -> Option<&'static str> {
		match &self.title {
			title if title.starts_with("Push ") => Some("The remote still has it"),
			title if title.split(' ').skip(1).take(2).eq(["git", "remote"]) => {
				Some("The remotes in Git's config are still the same")
			}
			_ => None,
		}
	}
}

impl Repository {
	/// how many operations are read at first to find the step that an undo takes back
	const OPERATIONS: usize = 200;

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

	/// what an undo takes back in one state of the repository
	pub(super) async fn step(&self, at: &str) -> Result<Option<Step>, Failure> {
		let name = ["workspace", "list", "--template=if(current_workspace, name ++ \"@\")"];
		let name = self.ask(|folder| Invocation::jj(Effect::Reads, folder, &name).option("--at-operation", at));
		let mut count = Self::OPERATIONS;
		let (name, operations) = future::zip(name, self.operations(at, count)).await;
		let (name, mut operations) = (String::from_utf8_lossy(&name?).into_owned(), operations?);
		loop {
			match Step::of(&operations, &name) {
				Some(step) => return Ok(step),
				None if operations.len() < count => return Ok(None),
				None => count *= 10,
			}
			operations = self.operations(at, count).await?;
		}
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{Operation, Step},
		crate::{sandbox::Sandbox, vcs::Commit},
		std::{fs, path::Path},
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
				is_save: false,
				workspace: String::new(),
				description: String::from("add workspace 'default'"),
				command: String::new(),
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
				is_save: description == Self::SAVE,
				workspace: String::from("default@"),
				description: String::from(description),
				command: String::from("args: jj"),
			};
			all.insert(0, next);
		}
	}

	impl Step {
		/// what an undo takes back and the number of the operation it goes back to
		fn named(operations: &[Operation]) -> Option<(String, usize)> {
			let step = Self::of(operations, "default@").expect("it goes back far enough")?;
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
		assert_eq!(Step::of(&operations, "default@"), None);
		// nor does one look further than what was read
		let saves = Operation::all(&[Operation::SAVE; 5]);
		assert_eq!(Step::of(&saves[..3], "default@"), None);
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
}
