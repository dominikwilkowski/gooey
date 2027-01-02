#[cfg(feature = "debug-screen")]
mod pretend;

use {
	super::{
		question::{Field, Question},
		session::Session,
	},
	crate::{
		command::Redacted,
		git::{Action, GoesWithRemote, Remote, Repository, SharedBranch},
		vcs::Failure,
	},
	gpui::{App, WeakEntity, Window},
	std::{
		ffi::{OsStr, OsString},
		os::unix::ffi::OsStrExt,
	},
};

/// what the menu of a remote and the one of its branches ask about, each after a look at what goes with it
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RemoteTask {
	Edit,
	Rename,
	Delete,
	/// a branch gets another name on the remote itself
	RenameBranch,
	DeleteBranch,
}

impl RemoteTask {
	/// reads what the question has to say, at the moment that it is asked
	async fn question(self, repository: Repository, name: OsString) -> Result<Question, Failure> {
		Ok(match self {
			Self::Edit => {
				let mut remotes = repository.remotes().await?.into_iter();
				let remote = remotes.find(|remote| remote.name == name);
				Question::edit_remote(remote.ok_or(Failure::RemoteSetElsewhere)?, Question::WITHOUT_PUSH)
			}
			Self::Rename => {
				let goes = repository.goes_with_remote(&name).await?;
				Question::rename_remote(&name, goes.no_undo_of_a_rename.as_ref())
			}
			Self::Delete => Question::delete_remote(&name, &repository.goes_with_remote(&name).await?),
			Self::RenameBranch => Question::rename_remote_branch(repository.shared_branch(&name).await?),
			Self::DeleteBranch => Question::delete_remote_branch(repository.shared_branch(&name).await?),
		})
	}
}

/// the questions about remotes and the branches on them
impl Question {
	/// how many names a sentence takes before it only counts the others
	const NAMED: usize = 3;

	pub fn add_remote() -> Self {
		Self {
			fields: vec![(Field::Name, String::new()), (Field::Address, String::new())],
			..Self::plain(
				"Add New Remote",
				"Adds a remote repository under the name you give it. Nothing is fetched from it yet.",
				"Add Remote",
				Action::AddRemote { name: OsString::new(), address: OsString::new() },
			)
		}
	}

	/// what the question about the addresses says of the one for pushes in git
	pub(super) const WITHOUT_PUSH: &'static str = " Without a push URL, pushes go to the same URL as fetches.";

	/// asks for the addresses of a remote, of which the one for pushes only shows where there is one of its own
	/// `of_push` is what there is to know where a push has a url of its own
	pub(super) fn edit_remote(remote: Remote, of_push: &'static str) -> Self {
		let first = |addresses: &[String]| addresses.first().cloned().unwrap_or_default();
		let (fetch, push) = (first(&remote.fetch), first(&remote.push));
		let marker = String::from_utf8_lossy(Redacted::MARKER);
		let hides = [&fetch, &push].iter().any(|shown| shown.contains(&*marker));
		let secret = hides.then(|| {
			format!(
				" \u{201c}{marker}\u{201d} stands for a password or token. It stays as long as you don't change that URL."
			)
		});
		let own = (!remote.push.is_empty()).then_some(of_push);
		let mut fields = vec![(Field::Address, fetch.clone())];
		fields.extend(own.map(|_| (Field::PushAddress, push.clone())));
		Self {
			fields,
			..Self::plain(
				"Edit Remote URLs",
				format!(
					"Changes where the remote \u{201c}{}\u{201d} points.{}{}",
					remote.name.display(),
					own.unwrap_or_default(),
					secret.unwrap_or_default()
				),
				"Save",
				Action::EditRemote { fetch: OsString::from(fetch), push: own.map(|_| OsString::from(push)), shown: remote },
			)
		}
	}

	fn rename_remote(name: &OsStr, no_undo: Option<&Failure>) -> Self {
		Self {
			fields: vec![(Field::Name, name.to_string_lossy().into_owned())],
			is_final: no_undo.is_some(),
			..Self::plain(
				"Rename Remote",
				format!("Renames the remote. Its remote branches here get the new name too.{}", Self::without_undo(no_undo)),
				"Rename",
				Action::RenameRemote { from: name.to_owned(), to: name.to_owned() },
			)
		}
	}

	/// asks before a remote goes from this repository, and names what goes with it
	fn delete_remote(name: &OsStr, goes: &GoesWithRemote) -> Self {
		let branches = match goes.branches.len() {
			0 => "",
			1 => " This remote branch is removed here too:",
			_ => " These remote branches are removed here too:",
		};
		let followers = Self::of_mine(
			&goes.followers,
			"tracks it or pushes to it, and loses that setting",
			"track it or push to it, and lose that setting",
		);
		let undo = match &goes.no_undo {
			None => String::from(" Undo brings back the remote, its settings and its remote branches."),
			no_undo => Self::without_undo(no_undo.as_ref()),
		};
		Self {
			items: Self::listed(&goes.branches),
			is_final: goes.no_undo.is_some(),
			..Self::plain(
				"Remove Remote",
				format!(
					"Removes the remote \u{201c}{}\u{201d} from this repository. Nothing changes on the remote itself.{followers}{undo}{branches}",
					name.display()
				),
				"Remove Remote",
				Action::RemoveRemote(name.to_owned()),
			)
		}
	}

	/// warns before a branch goes from its remote, and lists the commits that nothing else is known to hold
	fn delete_remote_branch(shown: SharedBranch) -> Self {
		let (remote, branch) = Self::parts(&shown);
		let (title, main, confirm) = match shown.on_main {
			true => (
				"Delete a Main Branch on the Remote?",
				" is or may be a main branch that others build on. It",
				"Delete Main Branch",
			),
			false => ("Delete Branch on the Remote?", "", "Delete Remote Branch"),
		};
		let followers = Self::of_mine(
			&shown.followers,
			"tracks it, and will be left tracking a branch that's gone",
			"track it, and will be left tracking a branch that's gone",
		);
		let more = match shown.is_partial {
			true => " This repository is a shallow clone or has a grafts file, so there may be commits Gooey can't list.",
			false => "",
		};
		let lost = match shown.only_there.len() {
			0 => "As far as the last fetch knows, all of its commits are on other branches or tags too.",
			1 => "As far as the last fetch knows, this commit isn't on any other branch or tag and will be lost with it:",
			_ => "As far as the last fetch knows, these commits aren't on any other branch or tag and will be lost with it:",
		};
		Self {
			items: shown.only_there.iter().map(Self::named).collect(),
			..Self::plain(
				title,
				format!(
					"\u{201c}{branch}\u{201d}{main} will be deleted from the remote \u{201c}{remote}\u{201d}, for everyone who uses it. Undo can't bring it back.{followers}{more}\n\n{lost}"
				),
				confirm,
				Action::DeleteRemoteBranch(shown),
			)
		}
	}

	/// warns before a branch gets another name on its remote, where every commit of it stays under the new name
	fn rename_remote_branch(shown: SharedBranch) -> Self {
		let (remote, branch) = Self::parts(&shown);
		let (title, main, confirm) = match shown.on_main {
			true => (
				"Rename a Main Branch on the Remote?",
				" is or may be a main branch that others build on. It",
				"Rename Main Branch",
			),
			false => ("Rename Branch on the Remote?", "", "Rename Remote Branch"),
		};
		let followers = Self::of_mine(&shown.followers, "will track the new name", "will track the new name");
		let text = format!(
			"\u{201c}{branch}\u{201d}{main} will be renamed on the remote \u{201c}{remote}\u{201d}, for everyone who uses it. Their branches keep tracking the old name, which will be gone. All commits stay, under the new name. This can't be undone.{followers}"
		);
		Self {
			fields: vec![(Field::Name, branch)],
			..Self::plain(title, text, confirm, Action::RenameRemoteBranch(shown, OsString::new()))
		}
	}

	/// the remote of a branch and the name that the branch has there
	fn parts(shown: &SharedBranch) -> (String, String) {
		let branch = Repository::short(shown.place.branch.as_bytes());
		let branch = String::from_utf8_lossy(branch).into_owned();
		(shown.place.remote.to_string_lossy().into_owned(), branch)
	}

	/// why nothing brings a remote back, for the end of a sentence about it
	fn without_undo(reason: Option<&Failure>) -> String {
		let reason = reason.map(|reason| format!(" This can't be undone. {reason}."));
		reason.unwrap_or_default()
	}

	fn listed(names: &[OsString]) -> Vec<String> {
		let names = names.iter();
		names.map(|name| name.to_string_lossy().into_owned()).collect()
	}

	/// a sentence about branches of mine, with what it says of a single one and of several
	fn of_mine(branches: &[OsString], one: &str, several: &str) -> String {
		let names = Self::names(branches);
		match branches.len() {
			0 => String::new(),
			1 => format!(" Your branch {names} {one}."),
			_ => format!(" Your branches {names} {several}."),
		}
	}

	/// some names as a sentence has them, however many there are
	fn names(names: &[OsString]) -> String {
		let mut listed =
			names.iter().take(Self::NAMED).map(|name| format!("\u{201c}{}\u{201d}", name.display())).collect::<Vec<_>>();
		let last = match names.len().saturating_sub(Self::NAMED) {
			0 => listed.pop().unwrap_or_default(),
			more => format!("{more} more"),
		};
		match listed.is_empty() {
			true => last,
			false => format!("{} and {last}", listed.join(", ")),
		}
	}
}

impl Session {
	/// asks one of the questions about a remote or a branch on it, once it was read what goes with it
	pub fn ask_about_remote(
		this: &WeakEntity<Self>,
		task: RemoteTask,
		name: OsString,
		window: &mut Window,
		cx: &mut App,
	) {
		let session = this.clone();
		let what = match task {
			RemoteTask::Edit => "Edit Remote URLs",
			RemoteTask::Rename => "Rename Remote",
			RemoteTask::Delete => "Remove Remote",
			RemoteTask::RenameBranch => "Rename Remote Branch",
			RemoteTask::DeleteBranch => "Delete Remote Branch",
		};
		let of_jj = session.read_with(cx, |session, _| session.repository.jj().is_some()).unwrap_or_default();
		// jj has the same dialog for the addresses, and asks about everything else without a look before
		let look = move |repository: Repository| async move {
			match task {
				RemoteTask::Edit if of_jj => {
					let mut remotes = repository.remotes().await?.into_iter();
					let remote = remotes.find(|remote| remote.name == name);
					Ok(Question::edit_remote_jj(remote.ok_or(Failure::RemoteSetElsewhere)?))
				}
				_ => task.question(repository, name).await,
			}
		};
		Self::look(this, what, window, cx, look, move |question, window, cx| Self::ask(&session, question, window, cx));
	}
}

#[cfg(test)]
mod tests {
	use {
		super::RemoteTask,
		crate::{
			git::Done,
			sandbox::Sandbox,
			ui::question::{Field, Question},
			vcs::Failure,
		},
		gpui_component::button::ButtonVariant,
		std::{ffi::OsString, path::Path},
	};

	impl RemoteTask {
		fn asks(self, sandbox: &Sandbox, folder: &Path, name: &str) -> Result<Question, Failure> {
			let question = self.question(sandbox.open(folder), OsString::from(name));
			smol::block_on(question)
		}
	}

	#[test]
	fn add_remote_test_needs_a_name_and_an_address_and_takes_both_as_they_are_typed() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("add", &[("file", b"1\n")]);
		let question = Question::add_remote();
		assert_eq!(question.variant(), ButtonVariant::Primary);
		for missing in [["", "../there.git"], ["there", " "], ["", ""]] {
			assert!(question.answered(&[], &missing).is_none(), "{missing:?}");
		}
		let add = question.answered(&[], &["there", " ../a folder/there.git "]);
		assert!(sandbox.apply(&folder, add.expect("an answer")).is_ok());
		assert_eq!(sandbox.text(&folder, &["config", "remote.there.url"]), "../a folder/there.git");
		// a name that looks like an option is one that git never sees as one
		let add = question.answered(&[], &["--mirror", "x"]);
		assert!(sandbox.apply(&folder, add.expect("an answer")).is_err());
	}

	#[test]
	fn edit_remote_test_password_never_shows_and_stays_while_only_the_push_address_changes() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("edit", &[("file", b"1\n")]);
		let secret = "https://me:hunter2hunter2@example.org/x.git";
		sandbox.git(&folder, &["remote", "add", "origin", "https://example.org/x"]);
		let ask = || RemoteTask::Edit.asks(&sandbox, &folder, "origin").expect("a question");
		// there is only one field where pushes go to the same place, and nothing is said about a secret
		let plain = ask();
		assert_eq!(plain.fields, [(Field::Address, String::from("https://example.org/x"))]);
		assert!(!plain.text.contains("password"), "{}", plain.text);
		assert!(plain.answered(&[], &["https://example.org/x"]).is_none());
		assert!(plain.answered(&[], &[""]).is_none());
		sandbox.set(&folder, "remote.origin.url", secret);
		sandbox.set(&folder, "remote.origin.pushurl", "../push.git");
		let question = ask();
		let [(Field::Address, fetch), (Field::PushAddress, push)] = &question.fields[..] else {
			panic!("{:?}", question.fields);
		};
		assert!(fetch.contains("[removed]") && !fetch.contains("hunter2"), "{fetch}");
		// the mark is explained, and nothing says that an undo is missing, because none is
		assert!(question.text.contains("stands for a password or token"), "{}", question.text);
		assert!(!question.text.contains("Undo"), "{}", question.text);
		assert!(question.answered(&[], &[fetch, push]).is_none());
		let edit = question.answered(&[], &[fetch, "../other.git"]);
		assert!(sandbox.apply(&folder, edit.expect("an answer")).is_ok());
		let set = |setting| sandbox.text(&folder, &["config", "--default", "", "--get", setting]);
		assert_eq!(set("remote.origin.url"), secret);
		assert_eq!(set("remote.origin.pushurl"), "../other.git");
		// without a push address a push goes to the other one
		let edit = ask().answered(&[], &[fetch, ""]);
		assert!(sandbox.apply(&folder, edit.expect("an answer")).is_ok());
		assert_eq!(set("remote.origin.url"), secret);
		assert_eq!(set("remote.origin.pushurl"), "");
	}

	#[test]
	fn question_test_remote_of_another_file_is_not_edited_and_a_branch_that_is_gone_not_asked_about() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("gone", &[("file", b"1\n")]);
		let edit = RemoteTask::Edit.asks(&sandbox, &folder, "elsewhere");
		assert_eq!(edit.err(), Some(Failure::RemoteSetElsewhere));
		for task in [RemoteTask::RenameBranch, RemoteTask::DeleteBranch] {
			let asked = task.asks(&sandbox, &folder, "origin/gone");
			assert_eq!(asked.err(), Some(Failure::NoSuchReference), "{task:?}");
		}
	}

	#[test]
	fn delete_remote_test_names_what_goes_and_says_before_where_nothing_brings_it_back() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_shared_topic("delete");
		let ask = || RemoteTask::Delete.asks(&sandbox, &folder, "origin").expect("a question");
		let question = ask();
		assert_eq!(question.items, ["origin/main", "origin/topic"]);
		let words = "Your branches \u{201c}main\u{201d} and \u{201c}topic\u{201d} track it or push to it";
		assert!(question.text.contains(words), "{}", question.text);
		let undo = "Undo brings back the remote, its settings and its remote branches.";
		assert!(question.text.contains(undo), "{}", question.text);
		assert_eq!(question.variant(), ButtonVariant::Primary);
		// a token in its address comes back like the rest
		sandbox.set(&folder, "remote.origin.url", "https://me:hunter2hunter2@example.org/x.git");
		let question = ask();
		assert!(question.text.contains(undo), "{}", question.text);
		assert!(!question.text.contains("hunter2"), "{}", question.text);
		assert_eq!(question.variant(), ButtonVariant::Primary);
		// with another place for its branches there is no way back
		sandbox.set(&folder, "remote.origin.fetch", "+refs/heads/*:refs/remotes/mirror/*");
		let question = ask();
		for said in ["This can't be undone", "are stored here under another name"] {
			assert!(question.text.contains(said), "{}", question.text);
		}
		assert!(!question.text.contains("Undo brings"), "{}", question.text);
		assert_eq!(question.variant(), ButtonVariant::Danger);
	}

	#[test]
	fn rename_remote_test_nothing_to_do_until_the_name_changes_and_its_branches_come_along() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_shared_topic("rename");
		let question = RemoteTask::Rename.asks(&sandbox, &folder, "origin");
		let question = question.expect("a question");
		assert_eq!(question.fields, [(Field::Name, String::from("origin"))]);
		assert_eq!(question.variant(), ButtonVariant::Primary);
		for same in ["origin", " origin ", ""] {
			assert!(question.answered(&[], &[same]).is_none(), "{same}");
		}
		let rename = question.answered(&[], &["upstream"]).expect("an answer");
		assert!(sandbox.apply(&folder, rename).is_ok());
		assert_eq!(sandbox.text(&folder, &["rev-parse", "--abbrev-ref", "topic@{upstream}"]), "upstream/topic");
	}

	#[test]
	fn delete_remote_branch_test_warns_of_the_commits_that_go_and_louder_for_a_main_branch() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_shared_topic("branch");
		let ask = |name: &str| {
			let question = RemoteTask::DeleteBranch.asks(&sandbox, &folder, name);
			question.expect("a question")
		};
		// my own branch still holds the commit
		let question = ask("origin/topic");
		assert_eq!(question.title, "Delete Branch on the Remote?");
		assert!(question.items.is_empty());
		assert!(question.text.contains("on other branches or tags too"));
		assert!(question.text.contains("\u{201c}topic\u{201d} tracks it"));
		sandbox.git(&folder, &["branch", "--quiet", "-D", "topic"]);
		let commit = sandbox.text(&folder, &["rev-parse", "--short=8", "origin/topic"]);
		let question = ask("origin/topic");
		let [lost] = &question.items[..] else {
			panic!("{:?}", question.items);
		};
		assert!(lost.starts_with(&commit), "{lost}");
		assert!(question.text.contains("this commit isn't on any other branch"));
		assert!(question.text.contains("for everyone who uses it"), "{}", question.text);
		let main = ask("origin/main");
		assert_eq!(main.title, "Delete a Main Branch on the Remote?");
		for question in [&question, &main] {
			// return says no yes to it
			assert_eq!(question.variant(), ButtonVariant::Danger);
			assert!(question.text.contains("Undo can't bring it back"));
		}
		// a remote whose default nobody knows gets the strong warning for each of its branches, and no false word
		sandbox.git(&folder, &["remote", "set-head", "origin", "--delete"]);
		let unknown = ask("origin/topic");
		assert_eq!(unknown.title, "Delete a Main Branch on the Remote?");
		let words = "\u{201c}topic\u{201d} is or may be a main branch";
		assert!(unknown.text.contains(words), "{}", unknown.text);
		sandbox.git(&folder, &["remote", "set-head", "origin", "main"]);
		let delete = question.answered(&[], &[]).expect("an answer");
		assert_eq!(sandbox.apply(&folder, delete), Ok(Done::Quietly));
		let there = sandbox.root().join("branch.git");
		let format = ["for-each-ref", "--format=%(refname)"];
		assert_eq!(sandbox.text(&there, &format), "refs/heads/main");
	}

	#[test]
	fn rename_remote_branch_test_new_name_is_followed_and_the_old_one_is_no_answer() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_shared_topic("again");
		let question = RemoteTask::RenameBranch.asks(&sandbox, &folder, "origin/topic");
		let question = question.expect("a question");
		assert_eq!(question.fields, [(Field::Name, String::from("topic"))]);
		assert_eq!(question.variant(), ButtonVariant::Danger);
		assert!(question.text.contains("will track the new name"));
		for same in ["topic", "", " "] {
			assert!(question.answered(&[], &[same]).is_none(), "{same:?}");
		}
		let rename = question.answered(&[], &["other"]).expect("an answer");
		assert_eq!(sandbox.apply(&folder, rename), Ok(Done::Quietly));
		assert_eq!(sandbox.text(&folder, &["rev-parse", "--abbrev-ref", "topic@{upstream}"]), "origin/other");
		let main = RemoteTask::RenameBranch.asks(&sandbox, &folder, "origin/main");
		let main = main.expect("a question");
		assert_eq!(main.title, "Rename a Main Branch on the Remote?");
	}

	#[test]
	fn names_test_a_few_are_named_and_the_others_counted() {
		let names = ["a", "b", "c", "d", "e"].map(OsString::from);
		for (count, words) in [
			(0, ""),
			(1, "\u{201c}a\u{201d}"),
			(3, "\u{201c}a\u{201d}, \u{201c}b\u{201d} and \u{201c}c\u{201d}"),
			(5, "\u{201c}a\u{201d}, \u{201c}b\u{201d}, \u{201c}c\u{201d} and 2 more"),
		] {
			assert_eq!(Question::names(&names[..count]), words);
		}
	}

	#[test]
	fn delete_remote_test_names_the_remote_branches_that_git_takes_along_and_no_others() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_shared_topic("mapped");
		// its branches are kept under another name here since a while
		sandbox.set(&folder, "remote.origin.fetch", "+refs/heads/*:refs/remotes/mirror/*");
		sandbox.git(&folder, &["fetch", "--quiet"]);
		let here = || {
			let format = ["for-each-ref", "--format=%(refname:lstrip=2)%(symref)", "refs/remotes"];
			let here = sandbox.text(&folder, &format);
			here.lines().map(String::from).collect::<Vec<_>>()
		};
		let before = here();
		let question = RemoteTask::Delete.asks(&sandbox, &folder, "origin");
		let question = question.expect("a question");
		let delete = question.answered(&[], &[]).expect("an answer");
		let deleted = sandbox.apply(&folder, delete);
		let after = here();
		let gone = before.iter().filter(|name| !after.contains(name));
		let gone = gone.filter(|name| !name.contains("HEAD")).cloned();
		assert_eq!(question.items, gone.collect::<Vec<_>>(), "{deleted:?}");
	}

	#[test]
	fn edit_remote_test_address_that_i_leave_alone_stays_as_it_is_to_the_last_byte() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("spaces", &[("file", b"1\n")]);
		// a folder can have a space at the end of its name
		sandbox.git(&folder, &["remote", "add", "origin", "../there "]);
		sandbox.set(&folder, "remote.origin.pushurl", "../push.git");
		let question = RemoteTask::Edit.asks(&sandbox, &folder, "origin");
		let question = question.expect("a question");
		let [(_, fetch), (_, push)] = &question.fields[..] else {
			panic!("{:?}", question.fields);
		};
		assert!(question.answered(&[], &[fetch, push]).is_none(), "nothing was changed");
		let edit = question.answered(&[], &[fetch, "../other.git"]);
		assert!(sandbox.apply(&folder, edit.expect("an answer")).is_ok());
		let set = sandbox.git(&folder, &["config", "remote.origin.url"]);
		assert_eq!(set.output, b"../there \n");
	}
}
