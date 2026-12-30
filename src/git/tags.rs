use {
	super::{Done, GitError, Repository},
	crate::{
		command::{Effect, Invocation, InvocationError},
		undo::{Entry, JournalError, Kind, State},
	},
	std::{
		ffi::{OsStr, OsString},
		os::unix::ffi::{OsStrExt, OsStringExt},
	},
};

/// a tag to make
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewTag {
	pub name: OsString,
	/// the commit to tag, or a name for it, where a branch is named in full as in `refs/heads/topic`
	pub revision: OsString,
	/// words of its own for the tag, which make it more than a name for a commit
	pub message: Option<String>,
}

impl Repository {
	pub(super) async fn create_tag(&self, new: &NewTag) -> Result<Done, GitError> {
		let reference = self.new_tag_reference(&new.name).await?;
		// tagged by its hash, so that the word for the commit can't be read as anything else
		let commit = self.resolved(&new.revision).await?;
		let create = match new.message.as_deref().filter(|message| !message.trim().is_empty()) {
			// the words stay as they were written, with lines that start with a number sign
			// they make it a tag with words, and to say so in an option would turn off the setting that has
			// such tags signed
			Some(message) => {
				let options = ["tag", "--cleanup=whitespace", "--file=-"];
				Invocation::git(Effect::Writes, &self.folder, &options).input(message.as_bytes().to_vec())
			}
			// a tag without words is a name for a commit and has nothing that could be signed, where a setting
			// to sign every tag would have git ask for words
			None => Invocation::git(Effect::Writes, &self.folder, &["tag", "--no-sign"]),
		};
		let create = create.operand(&new.name)?.operand(commit)?;
		let title = format!("Create tag {}", new.name.display());
		let before = self.tag(&reference).await?;
		self.change(Kind::Created, title, before, self.succeed(create)).await?;
		Ok(Done::Quietly)
	}

	/// deletes a tag, whose object is kept for as long as the undo entry lives
	pub(super) async fn delete_tag(&self, name: &OsStr) -> Result<Done, GitError> {
		let reference = Self::tag_reference(name);
		// the tag must be there under exactly this name, and no pointer must be left without it
		self.can_go(&reference).await?;
		self.pack_names().await?;
		let delete = self.tag_deletion(name)?;
		let title = format!("Delete tag {}", name.display());
		let before = self.tag(&reference).await?;
		let entry = self.change(Kind::Deleted, title, before, self.succeed(delete)).await?;
		Ok(entry.map_or(Done::Quietly, Done::Deleted))
	}

	/// a tag as it is now, named in full, in the form the undo journal compares
	pub(super) async fn tag(&self, reference: &[u8]) -> Result<State, GitError> {
		Ok(State::Tag { name: reference.to_vec(), object: self.exact(reference).await? })
	}

	/// takes back an action that made or deleted a tag
	pub(super) async fn put_tag_back(&self, entry: &Entry, after: &State, now: &State) -> Result<Done, GitError> {
		let stale = || GitError::UndoStale(entry.title.clone());
		let (State::Tag { name, object: before }, State::Tag { object: left, .. }) = (&entry.before, after) else {
			return Err(GitError::Journal(JournalError::Damaged));
		};
		// a tag that was moved since, or a name that is taken again, would be lost or overwritten
		if now != after {
			return Err(stale());
		}
		let short = OsString::from_vec(name.strip_prefix(b"refs/tags/").unwrap_or(name).to_vec());
		let back = match (entry.kind, before, left) {
			(Kind::Created, None, Some(made)) => {
				// what goes for an undo goes through the same gate as what goes for an action
				self.can_go(name).await?;
				// a tag with words of its own is an object that nothing else holds
				self.point_pin_at(entry.id, made).await?;
				self.tag_deletion(&short)
			}
			(Kind::Deleted, Some(object), None) => {
				// without its object, or with its place taken, the tag can never come back
				if !self.holds(std::iter::once(object)).await? || self.is_taken_since(entry, name, None).await? {
					return Err(stale());
				}
				// the reference is written as it was, where git's own command would make a new tag of it, with a
				// signature if my settings ask for one, and it is only written where there is none
				let options = ["update-ref", "--no-deref"];
				let again = Invocation::git(Effect::Writes, &self.folder, &options)
					.as_spelled()
					.operand(OsStr::from_bytes(name))
					.and_then(|again| again.operand(object.as_str()));
				again.map(|again| again.value(""))
			}
			_ => return Err(GitError::Journal(JournalError::Damaged)),
		};
		self.succeed_among_names(back.map_err(|_| stale())?).await?;
		self.journal().retire(entry.id)?;
		Ok(Done::Undone(entry.title.clone()))
	}

	/// the name in full of a tag that is about to be made
	async fn new_tag_reference(&self, name: &OsStr) -> Result<Vec<u8>, GitError> {
		let reference = Self::tag_reference(name);
		// this command reads its words by their place, and the option before the name changes nothing for a name
		// that has a folder in front
		let check = Invocation::git(Effect::Reads, &self.folder, &["check-ref-format"]);
		let check = check.option("--allow-onelevel", OsStr::from_bytes(&reference));
		if self.optional(check).await?.is_none() {
			return Err(GitError::NotATagName);
		}
		if self.in_the_way(&reference, None).await?.is_empty() { Ok(reference) } else { Err(GitError::NameTaken) }
	}

	/// the command that deletes exactly this tag, and not one that differs only in how an accent is written
	fn tag_deletion(&self, name: &OsStr) -> Result<Invocation, InvocationError> {
		Invocation::git(Effect::Writes, &self.folder, &["tag", "--delete"]).as_spelled().operand(name)
	}

	fn tag_reference(name: &OsStr) -> Vec<u8> {
		[b"refs/tags/", name.as_bytes()].concat()
	}
}

#[cfg(test)]
mod tests {
	use {
		super::NewTag,
		crate::{
			git::{Action, Done, FetchFrom, GitError},
			sandbox::Sandbox,
		},
		std::{ffi::OsString, fs, path::Path},
	};

	impl Sandbox {
		fn new_tag(name: &str, revision: &str, message: Option<&str>) -> Action {
			Action::CreateTag(NewTag {
				name: OsString::from(name),
				revision: OsString::from(revision),
				message: message.map(String::from),
			})
		}

		/// every tag with what it points at
		fn tags(&self, folder: &Path) -> String {
			self.text(folder, &["for-each-ref", "--format=%(refname) %(objectname) %(objecttype)", "refs/tags"])
		}
	}

	#[test]
	fn create_tag_test_plain_tag_and_tag_with_a_message_point_at_the_commit_and_undo_leaves_no_trace() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("tags");
		let other = sandbox.text(&folder, &["rev-parse", "refs/heads/other"]);
		let start = sandbox.snapshot(&folder);
		for message in [None, Some(""), Some("  \n"), Some("version one\n\n# not a comment\n")] {
			let created = sandbox.apply(&folder, Sandbox::new_tag("v1.0", "refs/heads/other", message));
			assert_eq!(created, Ok(Done::Quietly), "{message:?}");
			assert_eq!(sandbox.text(&folder, &["rev-parse", "refs/tags/v1.0^{commit}"]), other, "{message:?}");
			let kind = sandbox.text(&folder, &["cat-file", "-t", "refs/tags/v1.0"]);
			let with_words = message.is_some_and(|message| !message.trim().is_empty());
			assert_eq!(kind, if with_words { "tag" } else { "commit" }, "{message:?}");
			if with_words {
				let words = sandbox.text(&folder, &["for-each-ref", "--format=%(contents)", "refs/tags/v1.0"]);
				assert_eq!(words, "version one\n\n# not a comment", "a message is kept as it was written");
			}
			let undone = sandbox.apply(&folder, Action::Undo(None));
			assert_eq!(undone, Ok(Done::Undone(String::from("Create tag v1.0"))), "{message:?}");
			assert_eq!(sandbox.tags(&folder), "", "{message:?}");
			assert_eq!(sandbox.snapshot(&folder), start, "{message:?}");
		}
	}

	#[test]
	fn create_tag_test_names_that_are_taken_or_that_git_would_read_as_something_else_make_nothing() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("names");
		sandbox.git(&folder, &["tag", "taken", "other"]);
		sandbox.git(&folder, &["tag", "release/one"]);
		sandbox.git(&folder, &["pack-refs", "--all"]);
		let tags = sandbox.tags(&folder);
		let branches = sandbox.text(&folder, &["for-each-ref", "refs/heads"]);
		let names = [
			"taken",
			"TAKEN",
			"Release/two",
			"release/ONE",
			"release",
			"release/one/more",
			"-x",
			"--force",
			"-d",
			"",
			"a b",
			"a..b",
			"x.lock",
			"line\nfeed",
			"a:b",
			"@{-1}",
			"tag^{}",
			"v1~1",
			"caf\\e9",
		];
		for name in names {
			for message in [None, Some("words")] {
				let refused = sandbox.apply(&folder, Sandbox::new_tag(name, "main", message));
				assert!(refused.is_err(), "{name:?}: {refused:?}");
				assert_eq!(sandbox.tags(&folder), tags, "{name:?}");
			}
		}
		for revision in ["--force", "-d", "", "nothing of that name", "main other", "main..other", "HEAD:file"] {
			let refused = sandbox.apply(&folder, Sandbox::new_tag("fine", revision, None));
			assert!(refused.is_err(), "{revision:?}: {refused:?}");
			assert_eq!(sandbox.tags(&folder), tags, "{revision:?}");
		}
		assert_eq!(sandbox.text(&folder, &["for-each-ref", "refs/heads"]), branches);
		assert_eq!(sandbox.undoable(&folder), Ok(None));
		// odd and still a plain name, also one that a branch has
		for name in ["+plus", "caf\u{e9}/\u{1f600}", "main", "feature/{a,b}", "v1.0-rc.1", "refs/tags"] {
			assert_eq!(sandbox.apply(&folder, Sandbox::new_tag(name, "main", None)), Ok(Done::Quietly), "{name:?}");
			assert!(matches!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(_))), "{name:?}");
			assert_eq!(sandbox.tags(&folder), tags, "{name:?}");
		}
	}

	#[test]
	fn create_tag_test_branch_named_in_full_is_tagged_where_a_tag_has_its_name() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("same name");
		// a tag named like the branch, on another commit, which git prefers wherever the short name is used
		sandbox.git(&folder, &["tag", "other", "main"]);
		let branch = sandbox.text(&folder, &["rev-parse", "refs/heads/other"]);
		assert_eq!(sandbox.apply(&folder, Sandbox::new_tag("new", "refs/heads/other", None)), Ok(Done::Quietly));
		assert_eq!(sandbox.text(&folder, &["rev-parse", "refs/tags/new"]), branch);
	}

	#[test]
	fn delete_tag_test_tag_comes_back_as_the_same_object_also_after_a_cleanup() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("delete");
		sandbox.git(&folder, &["checkout", "--quiet", "--detach", "other"]);
		sandbox.commit(&folder, "file", "only the tag holds this\n");
		sandbox.git(&folder, &["tag", "plain"]);
		sandbox.git(&folder, &["tag", "--annotate", "--message=words of its own", "with-words"]);
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		for name in ["plain", "with-words"] {
			let tags = sandbox.tags(&folder);
			let deleted = sandbox.apply(&folder, Action::DeleteTag(OsString::from(name)));
			assert!(matches!(deleted, Ok(Done::Deleted(_))), "{name}: {deleted:?}");
			assert!(!sandbox.tags(&folder).contains(name), "{name}");
			// nothing but the app holds the tag's words now, and after the second delete not even its commit
			if name == "with-words" {
				sandbox.git(&folder, &["tag", "--delete", "plain"]);
			}
			sandbox.git(&folder, &["reflog", "expire", "--expire=now", "--all"]);
			sandbox.git(&folder, &["gc", "--quiet", "--prune=now"]);
			let undone = sandbox.apply(&folder, Action::Undo(None));
			assert_eq!(undone, Ok(Done::Undone(format!("Delete tag {name}"))));
			if name == "with-words" {
				sandbox.git(&folder, &["tag", "plain", "with-words^{commit}"]);
			}
			assert_eq!(sandbox.tags(&folder), tags, "{name}");
		}
	}

	#[test]
	fn delete_tag_test_words_that_are_no_tag_delete_nothing() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("words");
		sandbox.git(&folder, &["tag", "v1"]);
		sandbox.git(&folder, &["tag", "other"]);
		let references = sandbox.text(&folder, &["for-each-ref"]);
		for name in
			["-d", "--all", "", "V1", "main", "refs/tags/v1", "v1 other", "*", "v*", "nothing of that name", "@{-1}"]
		{
			let refused = sandbox.apply(&folder, Action::DeleteTag(OsString::from(name)));
			assert!(refused.is_err(), "{name:?}: {refused:?}");
			assert_eq!(sandbox.text(&folder, &["for-each-ref"]), references, "{name:?}");
		}
		assert_eq!(sandbox.undoable(&folder), Ok(None));
		// a tag with the name of a branch goes, and the branch stays
		assert!(matches!(sandbox.apply(&folder, Action::DeleteTag(OsString::from("other"))), Ok(Done::Deleted(_))));
		assert_eq!(sandbox.text(&folder, &["for-each-ref", "--format=%(refname)", "refs/heads/other"]), "refs/heads/other");
	}

	#[test]
	fn delete_tag_test_tag_that_only_points_at_another_and_the_tag_it_points_at_both_stay() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("pointers");
		sandbox.git(&folder, &["tag", "v1"]);
		sandbox.git(&folder, &["symbolic-ref", "refs/tags/latest", "refs/tags/v1"]);
		let tags = sandbox.tags(&folder);
		let points_at = || sandbox.text(&folder, &["for-each-ref", "--format=%(symref)", "refs/tags/latest"]);
		for name in ["latest", "v1"] {
			let refused = sandbox.apply(&folder, Action::DeleteTag(OsString::from(name)));
			assert_eq!(refused, Err(GitError::PointerReference), "{name}");
			assert_eq!(sandbox.tags(&folder), tags, "{name}");
			assert_eq!(points_at(), "refs/tags/v1", "{name}");
		}
		// and the undo of a tag that a pointer was put on since leaves both where they are
		assert_eq!(sandbox.apply(&folder, Sandbox::new_tag("v2", "main", None)), Ok(Done::Quietly));
		sandbox.git(&folder, &["symbolic-ref", "refs/tags/newest", "refs/tags/v2"]);
		let tags = sandbox.tags(&folder);
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Err(GitError::PointerReference));
		assert_eq!(sandbox.tags(&folder), tags);
	}

	#[test]
	fn put_tag_back_test_undo_moves_and_hides_no_tag_that_was_made_since() {
		for (action, since) in [("create", "moved"), ("delete", "taken"), ("delete", "other letters")] {
			let sandbox = Sandbox::new();
			let folder = sandbox.with_other_branch("since");
			if action == "create" {
				assert_eq!(sandbox.apply(&folder, Sandbox::new_tag("v1", "main", None)), Ok(Done::Quietly));
			} else {
				sandbox.git(&folder, &["tag", "v1"]);
				assert!(matches!(sandbox.apply(&folder, Action::DeleteTag(OsString::from("v1"))), Ok(Done::Deleted(_))));
			}
			// in a terminal the tag is moved, or made anew, or made under a name this disk can't tell from it
			match since {
				"moved" => sandbox.git(&folder, &["tag", "--force", "v1", "other"]),
				"taken" => sandbox.git(&folder, &["tag", "v1", "other"]),
				_ => sandbox.git(&folder, &["tag", "V1", "other"]),
			};
			sandbox.git(&folder, &["pack-refs", "--all"]);
			let tags = sandbox.tags(&folder);
			let undone = sandbox.apply(&folder, Action::Undo(None));
			assert!(matches!(undone, Err(GitError::UndoStale(_))), "{action} {since}: {undone:?}");
			assert_eq!(sandbox.tags(&folder), tags, "{action} {since}");
		}
	}

	#[test]
	fn create_tag_test_plain_tag_is_made_where_my_settings_sign_every_tag() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("plain and signing");
		fs::write(sandbox.root().join("home/.gitconfig"), "[tag]\n\tgpgSign = true\n").expect("the config is written");
		let created = sandbox.apply(&folder, Sandbox::new_tag("v1", "main", None));
		assert_eq!(created, Ok(Done::Quietly));
		assert_eq!(sandbox.text(&folder, &["cat-file", "-t", "refs/tags/v1"]), "commit");
	}

	#[test]
	fn create_tag_test_tag_with_words_is_not_quietly_left_unsigned_where_my_settings_sign_them() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("words and signing");
		// no such key exists, so a tag that my settings ask to sign can't be made
		fs::write(
			sandbox.root().join("home/.gitconfig"),
			"[tag]\n\tforceSignAnnotated = true\n[gpg]\n\tformat = ssh\n[user]\n\tsigningKey = /no/such/key\n",
		)
		.expect("the config is written");
		let refused = sandbox.apply(&folder, Sandbox::new_tag("v1", "main", Some("words")));
		assert!(matches!(refused, Err(GitError::Refused(_))), "{refused:?}");
		assert_eq!(sandbox.tags(&folder), "");
	}

	#[test]
	fn put_tag_back_test_tag_that_a_fetch_brought_in_other_letters_is_not_taken_away_with_mine() {
		// my tag is in a file of its own, or in the list of git since a cleanup, and is taken away by an undo or
		// deleted
		for (packed, delete) in [(false, false), (true, false), (true, true)] {
			let told = format!("packed {packed}, deleted {delete}");
			let sandbox = Sandbox::new();
			let (folder, elsewhere) = sandbox.with_remote("other letters");
			assert_eq!(sandbox.apply(&folder, Sandbox::new_tag("v1", "main", None)), Ok(Done::Quietly));
			if packed {
				sandbox.git(&folder, &["pack-refs", "--all"]);
			}
			sandbox.commit(&elsewhere, "file", "theirs\n");
			sandbox.git(&elsewhere, &["tag", "V1"]);
			sandbox.git(&elsewhere, &["push", "--quiet", "--tags", "origin", "main"]);
			assert_eq!(sandbox.apply(&folder, Action::Fetch(FetchFrom::default())), Ok(Done::Quietly));
			let (start, before) = (sandbox.snapshot(&folder), sandbox.tags(&folder));
			let done = if delete {
				sandbox.apply(&folder, Action::DeleteTag(OsString::from("v1")))
			} else {
				sandbox.apply(&folder, Action::Undo(None))
			};
			let after = sandbox.tags(&folder);
			if packed {
				assert!(done.is_ok(), "{told}: {done:?}");
				let theirs = sandbox.text(&elsewhere, &["rev-parse", "V1"]);
				assert_eq!(after, format!("refs/tags/V1 {theirs} commit"), "{told}");
			} else {
				// git itself gave the file of my tag to the one of the remote, and an undo says that it can't go back
				assert!(matches!(done, Err(GitError::UndoStale(_))), "{told}: {done:?}");
				assert_eq!(after, before, "{told}");
			}
			assert_eq!(sandbox.snapshot(&folder), start, "{told}");
		}
	}

	#[test]
	fn delete_tag_test_accent_of_two_signs_goes_and_comes_back_while_its_twin_with_one_sign_stays() {
		let (mine, twin) = ("cafe\u{301}", "caf\u{e9}");
		for has_twin in [true, false] {
			let sandbox = Sandbox::new();
			let folder = sandbox.committed("twins", &[("file", b"1\n")]);
			sandbox.git(&folder, &["tag", "--message=of a server", "a"]);
			if has_twin {
				sandbox.git(&folder, &["tag", "--message=only here", "b"]);
			}
			// a clone of a server that is no mac has both in the one list of git
			sandbox.git(&folder, &["pack-refs", "--all"]);
			let packed = folder.join(".git/packed-refs");
			let names = fs::read_to_string(&packed).expect("readable");
			let names = names.replace("refs/tags/a\n", &format!("refs/tags/{mine}\n"));
			let names = names.replace("refs/tags/b\n", &format!("refs/tags/{twin}\n"));
			fs::write(&packed, names).expect("written");
			// git writes this into every new repository on a mac
			sandbox.git(&folder, &["config", "core.precomposeUnicode", "true"]);
			let start = sandbox.tags(&folder);
			assert_eq!(start.lines().count(), 1 + usize::from(has_twin), "{start}");
			let deleted = sandbox.apply(&folder, Action::DeleteTag(OsString::from(mine)));
			assert!(matches!(deleted, Ok(Done::Deleted(_))), "{deleted:?}");
			let left = start.lines().filter(|tag| !tag.contains(mine));
			assert_eq!(sandbox.tags(&folder), left.collect::<Vec<_>>().join("\n"));
			assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(format!("Delete tag {mine}"))));
			assert_eq!(sandbox.tags(&folder), start, "{has_twin}");
		}
	}

	#[test]
	fn put_tag_back_test_deleted_tag_comes_back_beside_one_that_a_fetch_brought_in_other_letters() {
		// theirs stands beside mine under the same name, or only in the same folder
		for (mine, theirs) in [("v1", "V1"), ("release/1", "Release/2")] {
			let sandbox = Sandbox::new();
			let (folder, elsewhere) = sandbox.with_remote("beside mine");
			// the words of my tag are nowhere else
			assert_eq!(sandbox.apply(&folder, Sandbox::new_tag(mine, "main", Some("only here"))), Ok(Done::Quietly));
			// as the cleanup of git leaves it, so that the fetch can bring theirs without touching mine
			sandbox.git(&folder, &["pack-refs", "--all"]);
			sandbox.commit(&elsewhere, "file", "theirs\n");
			assert_eq!(sandbox.apply(&elsewhere, Sandbox::new_tag(theirs, "main", None)), Ok(Done::Quietly));
			sandbox.git(&elsewhere, &["push", "--quiet", "--tags", "origin", "main"]);
			assert_eq!(sandbox.apply(&folder, Action::Fetch(FetchFrom::default())), Ok(Done::Quietly));
			let (start, tags) = (sandbox.snapshot(&folder), sandbox.tags(&folder));
			assert_eq!(tags.lines().count(), 2, "both are here: {tags}");
			let deleted = sandbox.apply(&folder, Action::DeleteTag(OsString::from(mine)));
			assert!(matches!(deleted, Ok(Done::Deleted(_))), "{deleted:?}");
			// nothing happened since, so the undo that was offered has to work
			let undone = sandbox.apply(&folder, Action::Undo(None));
			assert_eq!(undone, Ok(Done::Undone(format!("Delete tag {mine}"))), "{mine}");
			sandbox.git(&folder, &["pack-refs", "--all"]);
			assert_eq!(sandbox.tags(&folder), tags, "{mine}");
			assert_eq!(sandbox.snapshot(&folder), start, "{mine}");
		}
	}

	#[test]
	fn put_tag_back_test_undo_that_was_cut_off_never_gives_the_twin_another_object() {
		// the app is killed when git has written the tag again and before its name is in the one list
		let sandbox = Sandbox::with_program(
			"case \"$*\" in *' refs/tags/cafe'*) git \"$@\"; : > ../dead; exec sleep 20;; esac\nexec git \"$@\"",
		);
		let folder = sandbox.committed("cut off beside a twin", &[("file", b"1\n")]);
		sandbox.git(&folder, &["tag", "--message=of a server", "a"]);
		sandbox.git(&folder, &["tag", "--message=only here", "b"]);
		sandbox.git(&folder, &["pack-refs", "--all"]);
		let packed = folder.join(".git/packed-refs");
		let names = fs::read_to_string(&packed).expect("readable");
		let names = names.replace("refs/tags/a\n", "refs/tags/cafe\u{301}\n");
		let names = names.replace("refs/tags/b\n", "refs/tags/caf\u{e9}\n");
		fs::write(&packed, names).expect("written");
		// git writes this into every new repository on a mac
		sandbox.git(&folder, &["config", "core.precomposeUnicode", "true"]);
		let twin = || {
			let tags = sandbox.tags(&folder);
			let mut lines = tags.lines();
			lines.find(|line| line.starts_with("refs/tags/caf\u{e9} ")).map(String::from)
		};
		let start = twin();
		assert!(start.is_some());
		let deleted = sandbox.apply(&folder, Action::DeleteTag(OsString::from("cafe\u{301}")));
		assert!(matches!(deleted, Ok(Done::Deleted(_))), "{deleted:?}");
		sandbox.cut_off(&folder, Action::Undo(None));
		let again = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(twin(), start, "after {again:?} nothing holds the words of the other tag");
	}

	#[test]
	fn put_tag_back_test_undo_that_was_cut_off_after_the_tag_was_back_is_ended_by_the_next_one() {
		// a name with an accent of two signs is listed with one sign for as long as it has a file of its own
		for name in ["v1", "cafe\u{301}"] {
			let sandbox = Sandbox::with_program(
				"case \"$*\" in update-ref*' refs/tags/'*) git \"$@\"; : > ../dead; exec sleep 20;; esac\nexec git \"$@\"",
			);
			let folder = sandbox.committed("cut off alone", &[("file", b"1\n")]);
			sandbox.git(&folder, &["tag", "--message=only here", "a"]);
			sandbox.git(&folder, &["pack-refs", "--all"]);
			let packed = folder.join(".git/packed-refs");
			let names = fs::read_to_string(&packed).expect("readable");
			let names = names.replace("refs/tags/a\n", &format!("refs/tags/{name}\n"));
			fs::write(&packed, names).expect("written");
			// git writes this into every new repository on a mac
			sandbox.git(&folder, &["config", "core.precomposeUnicode", "true"]);
			let start = sandbox.tags(&folder);
			let deleted = sandbox.apply(&folder, Action::DeleteTag(OsString::from(name)));
			assert!(matches!(deleted, Ok(Done::Deleted(_))), "{deleted:?}");
			sandbox.cut_off(&folder, Action::Undo(None));
			assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(format!("Delete tag {name}"))));
			assert_eq!(sandbox.tags(&folder), start, "{name}");
		}
	}
}
