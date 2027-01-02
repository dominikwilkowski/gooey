use {
	super::Repository,
	crate::{
		command::{Effect, Invocation},
		jj::Named,
		vcs::{
			Branch, Failure, Field, Gone, Immutable, Place, References, RemoteBranch, Tag, Unreadable, Upstream, Workspace,
		},
	},
	smol::future,
	std::{
		ffi::{OsStr, OsString},
		path::{Path, PathBuf},
	},
};

/// one line of what jj lists, which is a bookmark or a tag, here or on a remote
struct Listed<'output> {
	name: &'output str,
	/// empty for one that is here
	remote: &'output str,
	/// every place that it has, which are several in a conflict, and none where it was deleted here
	commits: Vec<String>,
	is_conflicted: bool,
	/// whether one on a remote goes along with the one here, also where that was deleted
	is_tracked: bool,
	/// whether the current change stands on top of it
	is_below: bool,
	immutable: Option<Immutable>,
	/// how far a bookmark of a remote is ahead of the one here that follows it, and how far behind
	ahead_behind: Option<(usize, usize)>,
	/// two for the bookmark of a remote that the settings call the trunk, as they do in a clone, and one for any that
	/// only stands at the same commit
	trunk: usize,
	behind: usize,
}

impl<'output> Listed<'output> {
	const TEMPLATE: [&'static str; 9] = [
		// without the quotes that jj puts around a name with a sign of its languages in it
		"stringify(name)",
		"if(remote, stringify(remote))",
		"added_targets.map(|commit| if(commit, commit.commit_id())).join(\" \")",
		"if(conflict, \"+\", \"-\")",
		"if(remote && tracking_present, tracking_ahead_count.lower() ++ \" \" ++ tracking_behind_count.lower())",
		"if(tracked, \"+\", \"-\")",
		"if(!remote && normal_target, if(normal_target.contained_in(\"::@\"), \"+\", \"-\"), \"-\")",
		// the trunk can be anything, and mostly names one bookmark or takes the first that is there of some
		"if(remote && normal_target, if(normal_target.contained_in(\"trunk()\"), \
		 if(stringify(name ++ \"@\" ++ remote) == config(\"revset-aliases.'trunk()'\").as_string(), \"2\", \"1\")))",
		// an empty change without a word is only there for the next edit
		// it is not counted for one that nobody can move, such as the main one, because it has to walk the commits
		"if(!remote && normal_target, if(!normal_target.immutable() && normal_target.contained_in(\"::@\"), \
		 revset(normal_target.commit_id() ++ \"..@ ~ (@ & empty() & description(exact:''))\").len()))",
	];

	/// what stands above, and why the commit can't be changed
	fn template() -> String {
		let immutable = Immutable::TEMPLATE.replace("self.", "normal_target.");
		let immutable = format!("if(normal_target, {immutable}, \"-\")");
		Repository::template(&[&Self::TEMPLATE[..], &[&immutable]].concat())
	}

	fn parse(fields: &[&'output [u8]]) -> Option<Self> {
		let [name, remote, commits, conflict, counts, tracked, below, trunk, behind, immutable] = fields else {
			return None;
		};
		let counts = Field::split_once(counts, b" ");
		let commits = commits.split(|byte| *byte == b' ').filter(|commit| !commit.is_empty());
		Some(Self {
			name: str::from_utf8(name).ok()?,
			remote: str::from_utf8(remote).ok()?,
			commits: commits.map(Field::hash).collect::<Option<_>>()?,
			is_conflicted: *conflict == b"+",
			is_tracked: *tracked == b"+",
			is_below: *below == b"+",
			immutable: Immutable::parse(immutable)?,
			ahead_behind: counts.and_then(|(ahead, behind)| Some((Field::number(ahead)?, Field::number(behind)?))),
			trunk: Field::number(trunk).unwrap_or(0),
			behind: Field::number(behind).unwrap_or(0),
		})
	}

	/// the remotes whose name goes along with the one here
	fn tracked(there: &[&Self], name: &str) -> Vec<OsString> {
		let there = there.iter().filter(|there| there.name == name && there.is_tracked && !there.commits.is_empty());
		there.map(|there| OsString::from(there.remote)).collect()
	}

	/// the name with its remote in front, as the lists show it
	fn in_full(&self) -> OsString {
		OsString::from(format!("{}/{}", self.remote, self.name))
	}
}

impl References {
	/// the remote that a push goes to where nothing else is said
	const ORIGIN: &'static str = "origin";
	/// the names that the trunk of jj goes by where no setting says which one it is, and the order it takes them in
	pub(super) const TRUNKS: [&'static str; 3] = ["main", "master", "trunk"];

	/// puts the bookmarks in, of which jj lists each one here and on every remote
	fn add_bookmarks(&mut self, listed: &[Listed]) {
		let (there, here) = listed.iter().partition::<Vec<_>, _>(|bookmark| !bookmark.remote.is_empty());
		for bookmark in here {
			let Some((commit, others)) = bookmark.commits.split_first() else {
				// one that is in conflict with its deletion is none that only its remote has
				if !bookmark.is_conflicted {
					let remotes = Listed::tracked(&there, bookmark.name);
					self.gone.push(Gone { name: Named::Bookmark(OsString::from(bookmark.name)), remotes });
				}
				continue;
			};
			let mut followed = there.iter().filter(|there| {
				let is_there = !there.commits.is_empty() && there.ahead_behind.is_some();
				is_there && there.name == bookmark.name
			});
			let origin = followed.clone().find(|there| there.remote == Self::ORIGIN);
			let followed = origin.or_else(|| followed.next());
			self.branches.push(Branch {
				name: OsString::from(bookmark.name),
				commit: commit.clone(),
				upstream: followed.map(|there| Upstream {
					name: there.in_full(),
					// jj counts from the remote, and the lists from here
					ahead_behind: there.ahead_behind.map(|(ahead, behind)| (behind, ahead)),
				}),
				follows: followed.map(|there| Place {
					remote: OsString::from(there.remote),
					branch: Self::full("refs/heads", OsStr::new(there.name)),
				}),
				is_head: false,
				immutable: bookmark.immutable,
				also_at: bookmark.is_conflicted.then(|| others.to_vec()),
				behind: bookmark.behind,
				is_below: bookmark.is_below,
			});
		}
		let default = there.iter().filter(|bookmark| bookmark.trunk > 0).max_by_key(|bookmark| {
			let place = Self::TRUNKS.iter().rev().position(|trunk| *trunk == bookmark.name);
			(bookmark.trunk, place, bookmark.remote == Self::ORIGIN)
		});
		self.defaults.extend(default.map(|default| default.in_full()));
		self.remote_branches.extend(there.iter().filter_map(|bookmark| {
			let commit = bookmark.commits.first()?.clone();
			let (immutable, is_tracked) = (bookmark.immutable, bookmark.is_tracked);
			Some(RemoteBranch { name: bookmark.in_full(), commit, immutable, is_tracked })
		}));
		// my own settings of jj can name another order
		self.branches.sort_by(|one, other| one.name.cmp(&other.name));
		self.remote_branches.sort_by(|one, other| one.name.cmp(&other.name));
	}

	fn add_tags(&mut self, listed: &[Listed]) {
		let (there, here) = listed.iter().partition::<Vec<_>, _>(|tag| !tag.remote.is_empty());
		for tag in here {
			let (name, remotes) = (OsString::from(tag.name), Listed::tracked(&there, tag.name));
			match tag.commits.first() {
				Some(commit) => {
					let (object, commit, immutable) = (commit.clone(), commit.clone(), tag.immutable);
					self.tags.push(Tag { name, object, commit, immutable, remotes });
				}
				None => self.gone.push(Gone { name: Named::Tag(name), remotes }),
			}
		}
		self.tags.sort_by(|one, other| one.name.cmp(&other.name));
	}
}

impl Workspace {
	const TEMPLATE: [&'static str; 4] =
		["stringify(name)", "if(root, root)", "target.commit_id()", "if(current_workspace, \"+\", \"-\")"];

	fn parse(fields: &[&[u8]]) -> Option<Self> {
		let [name, folder, commit, is_current] = fields else {
			return None;
		};
		Some(Self {
			name: Field::name(name)?,
			folder: Field::name(folder).map(PathBuf::from),
			commit: Field::hash(commit)?,
			is_current: *is_current == b"+",
		})
	}
}

impl Repository {
	/// every bookmark, tag, remote and workspace in one state of the repository
	pub(super) async fn references(&self, operation: &str) -> Result<References, Failure> {
		let (named, workspaces) = (Listed::template(), Self::template(&Workspace::TEMPLATE));
		let bookmarks = self.list(operation, &["bookmark", "list", "--all-remotes"], &named);
		let tags = self.list(operation, &["tag", "list", "--all-remotes"], &named);
		let workspaces = self.list(operation, &["workspace", "list"], &workspaces);
		let ((bookmarks, tags), (workspaces, remotes)) =
			future::zip(future::zip(bookmarks, tags), future::zip(workspaces, self.git.remote_references())).await;
		let (bookmarks, tags, workspaces) = (bookmarks?, tags?, workspaces?);
		let unreadable = || Failure::Unreadable(Unreadable::References);
		let names = |output| {
			let listed = Self::fields(output, Listed::TEMPLATE.len() + 1).map(|fields| Listed::parse(&fields));
			// what jj calls the remote of git is its own copy of the names here
			let listed = listed.filter(|listed| listed.as_ref().is_none_or(|listed| listed.remote != "git"));
			listed.collect::<Option<Vec<_>>>().ok_or_else(unreadable)
		};
		let mut references = remotes?;
		references.add_bookmarks(&names(&bookmarks)?);
		references.add_tags(&names(&tags)?);
		let workspaces = Self::fields(&workspaces, Workspace::TEMPLATE.len()).map(|fields| Workspace::parse(&fields));
		references.workspaces = workspaces.collect::<Option<_>>().ok_or_else(unreadable)?;
		Ok(references)
	}

	/// what a list of jj says in one state of the repository, where a zero byte stands behind every part
	pub(super) async fn list(&self, operation: &str, list: &[&'static str], parts: &str) -> Result<Vec<u8>, Failure> {
		let template = format!("{parts} ++ \"\\0\"");
		let list = |folder: &Path| {
			Invocation::jj(Effect::Reads, folder, list).option("--at-operation", operation).option("--template", template)
		};
		self.ask(list).await
	}

	/// such a list again in its lines, each with so many parts
	pub(super) fn fields(output: &[u8], count: usize) -> impl Iterator<Item = Vec<&[u8]>> {
		let mut fields = output.split(|byte| *byte == 0).collect::<Vec<_>>();
		// behind the last zero byte comes nothing
		fields.pop();
		let lines = fields.chunks(count).map(<[_]>::to_vec).collect::<Vec<_>>();
		lines.into_iter()
	}
}

#[cfg(test)]
mod tests {
	use {
		crate::{
			command::{Effect, Invocation},
			sandbox::Sandbox,
			vcs::{Branch, Immutable, Place, References, Upstream, Workspace},
		},
		std::{
			ffi::{OsStr, OsString},
			fs,
			path::{Path, PathBuf},
		},
	};

	impl Sandbox {
		pub fn jj_references(&self, folder: &Path) -> References {
			let repository = self.open_jj(folder);
			let operation = smol::block_on(repository.latest_operation()).expect("a state");
			smol::block_on(repository.references(&operation)).expect("names")
		}

		/// a clone that jj made of a remote with one commit, and a clone of git beside it that pushes more there
		pub fn jj_clone(&self) -> (PathBuf, PathBuf) {
			let (_, elsewhere) = self.with_remote("names");
			// another branch at the very same commit, which comes first in every list
			self.git(&elsewhere, &["push", "--quiet", "origin", "main:alike", "main:theirs", "main:topic"]);
			self.jj_repository("settings");
			let folder = self.root().join("clone");
			let clone = Invocation::jj(Effect::Writes, self.root(), &["git", "clone", "--colocate"]);
			let clone = clone.operand(self.root().join("names.git")).and_then(|clone| clone.operand(&folder));
			let cloned = self.run(clone.expect("names"));
			assert!(cloned.succeeded(), "{}", String::from_utf8_lossy(&cloned.errors));
			(folder, elsewhere)
		}
	}

	impl References {
		fn bookmark(&self, name: &str) -> &Branch {
			self.branches.iter().find(|branch| branch.name == name).expect("a bookmark")
		}
	}

	#[test]
	fn names_test_default_is_what_the_trunk_says_and_not_another_one_at_the_same_commit() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.jj_clone();
		let references = sandbox.jj_references(&folder);
		assert_eq!(references.defaults, ["origin/main"]);
		let remote =
			references.remote_branches.iter().map(|branch| (branch.name.to_str().unwrap_or_default(), branch.immutable));
		// all of them stand at the commit that the trunk is at
		let theirs = ["origin/alike", "origin/main", "origin/theirs", "origin/topic"];
		let theirs = theirs.map(|name| (name, Some(Immutable::InTrunk)));
		// none of the remote that jj calls git
		assert_eq!(remote.collect::<Vec<_>>(), theirs);
		assert_eq!(references.remotes, ["origin"]);
		sandbox.jj(&folder, &["config", "set", "--repo", "revset-aliases.\"trunk()\"", "theirs@origin"]);
		assert_eq!(sandbox.jj_references(&folder).defaults, ["origin/theirs"]);
		// without a setting jj looks for the usual names
		sandbox.jj(&folder, &["config", "unset", "--repo", "revset-aliases.\"trunk()\""]);
		assert_eq!(sandbox.jj_references(&folder).defaults, ["origin/main"]);
		// one that is gone is none, and everything else is still there
		sandbox.jj(&folder, &["config", "set", "--repo", "revset-aliases.\"trunk()\"", "gone@origin"]);
		let references = sandbox.jj_references(&folder);
		assert_eq!((references.defaults.len(), references.remote_branches.len()), (0, 4));
	}

	#[test]
	fn names_test_bookmark_knows_how_far_it_is_from_its_remote_and_from_the_current_change() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.jj_clone();
		sandbox.jj(&folder, &["bookmark", "track", "topic@origin"]);
		sandbox.jj(&folder, &["new", "topic"]);
		sandbox.jj_commit(&folder, "pushed");
		sandbox.jj(&folder, &["bookmark", "move", "topic", "--to=@-"]);
		sandbox.jj(&folder, &["git", "push", "--bookmark=topic"]);
		// what is pushed gets other words, and two more commits come on top
		sandbox.jj(&folder, &["describe", "@-", "--message=other words"]);
		sandbox.jj_commit(&folder, "two");
		sandbox.jj_commit(&folder, "three");
		sandbox.jj(&folder, &["bookmark", "move", "topic", "--to=@-"]);
		sandbox.jj(&folder, &["bookmark", "create", "mine", "--revision=@--"]);
		let references = sandbox.jj_references(&folder);
		let topic = references.bookmark("topic");
		assert_eq!(topic.commit, sandbox.jj_id(&folder, "topic"));
		assert_eq!(topic.upstream, Some(Upstream { name: "origin/topic".into(), ahead_behind: Some((3, 1)) }));
		assert_eq!(topic.follows, Some(Place { remote: "origin".into(), branch: "refs/heads/topic".into() }));
		// an empty change without a word is nothing that it is behind of
		assert_eq!((topic.behind, topic.immutable, topic.is_head, &topic.also_at), (0, None, false, &None));
		let mine = references.bookmark("mine");
		assert_eq!((mine.behind, &mine.upstream, &mine.follows), (1, &None, &None));
		let main = references.bookmark("main");
		assert_eq!((main.behind, main.immutable), (0, Some(Immutable::InTrunk)));
		fs::write(folder.join("edit"), "1").expect("a file");
		sandbox.jj(&folder, &["status"]);
		let references = sandbox.jj_references(&folder);
		assert_eq!((references.bookmark("topic").behind, references.bookmark("mine").behind), (1, 2));
		// one that is only on the remote is none of mine
		assert!(references.branches.iter().all(|branch| branch.name != "theirs"));
		// and neither is one that i deleted
		sandbox.jj(&folder, &["bookmark", "delete", "topic"]);
		let names = sandbox.jj_references(&folder).branches.into_iter().map(|branch| branch.name);
		assert_eq!(names.collect::<Vec<_>>(), ["main", "mine"]);
	}

	#[test]
	fn names_test_bookmark_in_conflict_is_at_both_places() {
		let sandbox = Sandbox::new();
		let (folder, elsewhere) = sandbox.jj_clone();
		sandbox.jj_commit(&folder, "here");
		sandbox.jj(&folder, &["bookmark", "move", "main", "--to=@-"]);
		sandbox.commit(&elsewhere, "there", "1\n");
		sandbox.git(&elsewhere, &["push", "--quiet", "origin", "main"]);
		sandbox.jj(&folder, &["git", "fetch"]);
		let references = sandbox.jj_references(&folder);
		let main = references.bookmark("main");
		let mut places = vec![main.commit.clone()];
		places.extend(main.also_at.clone().expect("a conflict"));
		places.sort();
		let mut expected = vec![sandbox.jj_id(&folder, "@-"), sandbox.jj_id(&folder, "main@origin")];
		expected.sort();
		assert_eq!(places, expected);
	}

	#[test]
	fn names_test_deleted_here_and_moved_there_is_a_conflict_with_one_place() {
		let sandbox = Sandbox::new();
		let (folder, elsewhere) = sandbox.jj_clone();
		sandbox.jj(&folder, &["bookmark", "delete", "main"]);
		sandbox.commit(&elsewhere, "there", "1\n");
		sandbox.git(&elsewhere, &["push", "--quiet", "origin", "main"]);
		sandbox.jj(&folder, &["git", "fetch"]);
		let references = sandbox.jj_references(&folder);
		let main = references.bookmark("main");
		assert_eq!((&main.commit, &main.also_at), (&sandbox.jj_id(&folder, "main@origin"), &Some(Vec::new())));
	}

	#[test]
	fn names_test_odd_names_tags_and_workspaces_are_listed_as_they_are() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("odd");
		sandbox.jj_commit(&folder, "one");
		for name in ["\"with space\"", "a/b", "\"quo\\\"te\"", "\u{fc}"] {
			let create = Invocation::jj(Effect::Writes, &folder, &["bookmark", "create", "--revision=@-"]);
			assert!(sandbox.run(create.operand(name).expect("a name")).succeeded(), "{name}");
		}
		sandbox.jj(&folder, &["tag", "set", "v1", "--revision=@-"]);
		sandbox.jj(&folder, &["workspace", "add", "--name=second one", "../second one"]);
		let references = sandbox.jj_references(&folder);
		let names = references.branches.iter().map(|branch| &*branch.name).collect::<Vec<_>>();
		assert_eq!(names, ["a/b", "quo\"te", "with space", "\u{fc}"].map(OsStr::new));
		let tags = references.tags.iter().map(|tag| (&*tag.name, &tag.commit, tag.immutable)).collect::<Vec<_>>();
		assert_eq!(tags, [(OsStr::new("v1"), &sandbox.jj_id(&folder, "v1"), Some(Immutable::BySettings))]);
		let top = folder.canonicalize().expect("a folder");
		let workspace = |name: &str, folder: PathBuf, revset: &str| Workspace {
			name: OsString::from(name),
			folder: Some(folder),
			commit: sandbox.jj_id(&top, revset),
			is_current: revset == "@",
		};
		let second = top.with_file_name("second one");
		let expected = [workspace("default", top.clone(), "@"), workspace("second one", second, "\"second one\"@")];
		assert_eq!(references.workspaces, expected);
	}
}
