use {
	super::Repository,
	crate::{
		command::{Effect, Invocation},
		query::Query,
		vcs::{ChangeId, Commit, Edge, Failure, Field, Immutable, Revision, Search, Unreadable, Waiting},
	},
	std::{
		collections::HashMap,
		ffi::{OsStr, OsString},
		os::unix::ffi::OsStringExt,
		path::Path,
		sync::PoisonError,
	},
};

/// the list that is being read, which a repository keeps between the parts of it
#[derive(Debug)]
pub(super) struct Listed {
	revset: String,
	/// the state of the repository that the first part was read in
	operation: String,
}

impl Immutable {
	/// what the rules say that jj comes with, and my own settings can have others
	pub(super) const TEMPLATE: &'static str = "if(self.immutable(), if(self.contained_in(\"::trunk()\"), \"trunk\", \
		 if(self.contained_in(\"::untracked_remote_bookmarks()\"), \"theirs\", \"settings\")), \"-\")";

	pub(super) fn parse(reason: &[u8]) -> Option<Option<Self>> {
		match reason {
			b"-" => Some(None),
			b"trunk" => Some(Some(Self::InTrunk)),
			b"theirs" => Some(Some(Self::Theirs)),
			b"settings" => Some(Some(Self::BySettings)),
			_ => None,
		}
	}
}

impl ChangeId {
	pub(super) const TEMPLATE: [&'static str; 3] = [
		"self.change_id()",
		"self.change_id().shortest().prefix().len()",
		"if(self.divergent() || self.hidden(), self.change_offset())",
	];

	pub(super) fn parse([letters, unique, offset]: [&[u8]; 3]) -> Option<Self> {
		Some(Self {
			letters: str::from_utf8(letters).ok().filter(|letters| Repository::is_change(letters))?.into(),
			unique: Field::number(unique)?,
			offset: Field::number(offset),
		})
	}
}

impl Revision {
	pub(super) const TEMPLATE: [&'static str; 8] = [
		ChangeId::TEMPLATE[0],
		ChangeId::TEMPLATE[1],
		ChangeId::TEMPLATE[2],
		Immutable::TEMPLATE,
		"if(self.empty(), \"+\", \"-\")",
		"if(self.conflict(), \"+\", \"-\")",
		"if(self.hidden(), \"+\", \"-\")",
		"if(self.contained_in(\"::@\"), \"+\", \"-\")",
	];

	pub(super) fn parse(fields: &[&[u8]]) -> Option<Self> {
		let [letters, unique, offset, immutable, empty, conflict, hidden, below] = fields else {
			return None;
		};
		let is = |flag: &[u8]| match flag {
			b"+" => Some(true),
			b"-" => Some(false),
			_ => None,
		};
		Some(Self {
			change: ChangeId::parse([letters, unique, offset])?,
			immutable: Immutable::parse(immutable)?,
			is_empty: is(empty)?,
			is_conflicted: is(conflict)?,
			is_hidden: is(hidden)?,
			is_below: is(below)?,
		})
	}
}

impl Commit {
	/// one line per commit with a zero byte between its parts and one in front, which is where the graph ends that jj
	/// draws beside it
	/// the parents come first and are put in by each list
	const TEMPLATE: [&'static str; 4] = [
		"author.name()",
		"author.email()",
		"description.first_line()",
		// the first commit of all was made by nobody
		"if(root, \"\", author.timestamp().format(\"%s\"))",
	];

	pub(super) fn template(parents: &str) -> String {
		let fields = [&["commit_id", parents], &Self::TEMPLATE[..], &Revision::TEMPLATE].concat();
		format!("\"\\0\" ++ {} ++ \"\\n\"", Repository::template(&fields))
	}

	/// the commits among the lines of a log, where a line that only has a piece of the graph is none
	fn parse_log(output: &[u8]) -> Option<Vec<Self>> {
		let lines = output.split(|byte| *byte == b'\n');
		let commits = lines.filter_map(|line| Field::split_once(line, b"\0"));
		commits.map(|(_, commit)| Self::parse_row(commit)).collect()
	}

	fn parse_row(row: &[u8]) -> Option<Self> {
		let fields = row.split(|byte| *byte == 0).collect::<Vec<_>>();
		let [hash, parents, author, email, subject, authored, ref revision @ ..] = fields[..] else {
			return None;
		};
		let parents = parents.split(|byte| *byte == b' ').filter(|parent| !parent.is_empty());
		let edges = parents.map(|parent| match parent {
			[b'+', hash @ ..] => Field::hash(hash).map(Edge::Direct),
			[b'-', hash @ ..] => Field::hash(hash).map(|_| Edge::Missing),
			_ => None,
		});
		Some(Self {
			hash: Field::hash(hash)?,
			edges: edges.collect::<Option<_>>()?,
			author: OsString::from_vec(author.to_vec()),
			email: OsString::from_vec(email.to_vec()),
			subject: OsString::from_vec(subject.to_vec()),
			authored: Field::seconds(authored),
			revision: Some(Box::new(Revision::parse(revision)?)),
		})
	}

	/// puts the next commits of the list in the place of the parents that it leaves out
	fn lead_over(&mut self, next: &[String]) {
		let next = next.iter().map(|hash| Edge::Indirect(hash.clone()));
		let next = next.filter(|edge| !self.edges.iter().any(|known| known.target() == edge.target()));
		let next = next.collect::<Vec<_>>();
		let next = if next.is_empty() { vec![Edge::Missing] } else { next };
		let Some(place) = self.edges.iter().position(|edge| *edge == Edge::Missing) else {
			return;
		};
		self.edges.retain(|edge| *edge != Edge::Missing);
		self.edges.splice(place..place, next);
	}
}

impl Repository {
	/// how many commits with a gap below them are asked about at once, because each one makes the command longer
	const GAPS: usize = 100;
	/// how many files a search for a part of a path that no file has goes on with, as in git
	const SIMILAR_FILES: usize = 50;

	/// the letters that jj writes a change id with, so that nobody takes it for a commit id
	pub(super) fn is_change(letters: &str) -> bool {
		!letters.is_empty() && letters.bytes().all(|letter| (b'k'..=b'z').contains(&letter))
	}

	/// a part of what `jj log` lists, in the same order
	pub async fn history(&self, skip: usize, count: usize) -> Result<Vec<Commit>, Failure> {
		let asked = |folder: &Path| Invocation::jj(Effect::Reads, folder, &["config", "get", "revsets.log"]);
		let log = self.ask(asked).await?;
		let log = str::from_utf8(&log).map_err(|_| Failure::Unreadable(Unreadable::Log))?;
		self.graph(log.trim(), skip, count).await
	}

	/// a part of the history that leads to some bookmarks or tags alone, each by its full name in git, where a name that
	/// is gone leads nowhere
	pub async fn history_of(&self, names: &[&OsStr], skip: usize, count: usize) -> Result<Vec<Commit>, Failure> {
		let names = names.iter().filter_map(|name| Self::named(name.to_str()?)).collect::<Vec<_>>();
		if names.is_empty() {
			return Ok(Vec::new());
		}
		self.graph(&format!("::({})", names.join(" | ")), skip, count).await
	}

	/// what a full name of git stands for in jj
	fn named(name: &str) -> Option<String> {
		let exact = |name: &str| format!("exact:{}", Invocation::quoted(name));
		if let Some(bookmark) = name.strip_prefix("refs/heads/") {
			return Some(format!("bookmarks({})", exact(bookmark)));
		}
		if let Some(tag) = name.strip_prefix("refs/tags/") {
			return Some(format!("tags({})", exact(tag)));
		}
		let (remote, bookmark) = name.strip_prefix("refs/remotes/")?.split_once('/')?;
		Some(format!("remote_bookmarks({}, remote={})", exact(bookmark), exact(remote)))
	}

	/// a part of the commits whose commit id begins with these digits, or whose change id begins with these letters
	pub async fn beginning_with(&self, id: &str, skip: usize, count: usize) -> Result<Vec<Commit>, Failure> {
		let id = id.to_ascii_lowercase();
		// the one of several versions that a number behind the change names
		if let Some((change, offset)) = id.split_once('/') {
			let is_one = Self::is_change(change) && !offset.is_empty() && offset.bytes().all(|digit| digit.is_ascii_digit());
			return if is_one { self.found(&format!("present({id})"), skip, count).await } else { Ok(Vec::new()) };
		}
		if Self::is_change(&id) {
			let plain = Commit::template("\"\"");
			match self.rows(&format!("change_id({id})"), &plain, skip, count, false).await {
				// this is how jj says that several begin with them
				Err(Failure::Refused(_)) => {}
				found => return found,
			}
			let those = format!("if(stringify(change_id).starts_with({}), {plain})", Invocation::quoted(&id));
			return self.rows("all()", &those, skip, count, true).await;
		}
		// jj refuses digits that several commits begin with, and git names them all
		let named = self.git.beginning_with(&id, 0, usize::MAX).await?;
		if named.is_empty() {
			return Ok(Vec::new());
		}
		let named = named.iter().map(|commit| format!("commit_id({})", commit.hash)).collect::<Vec<_>>();
		self.found(&named.join(" | "), skip, count).await
	}

	/// a part of the commits that a search finds
	pub async fn search(&self, search: &Search, skip: usize, count: usize) -> Result<Vec<Commit>, Failure> {
		let revset = match search {
			Search::File(path) => Self::changing(&[path]),
			Search::Path(words) => {
				// a part of a name or of a folder, in which every sign is one that was typed
				let mut part = String::from("**/*");
				for sign in words.chars() {
					if matches!(sign, '*' | '?' | '[' | ']' | '{' | '}' | '\\') {
						part.push('\\');
					}
					part.push(sign);
				}
				part.push('*');
				let part = Invocation::quoted(&part);
				format!("coalesce({}, files(root-prefix-glob-i:{part}))", Self::changing(&[Path::new(words)]))
			}
			Search::Message(_) | Search::Author(_) | Search::Committer(_) => {
				return self.saying(search, false, skip, count).await;
			}
		};
		self.found(&revset, skip, count).await
	}

	/// a part of the commits that come near a search, for one that finds nothing, by the same rules as in git
	pub async fn similar(&self, search: &Search, skip: usize, count: usize) -> Result<Vec<Commit>, Failure> {
		let words = match search {
			Search::File(_) => return Ok(Vec::new()),
			Search::Path(words) => words,
			Search::Message(_) | Search::Author(_) | Search::Committer(_) => {
				return self.saying(search, true, skip, count).await;
			}
		};
		let files = self.files_of(None).await?;
		let names = files.iter().map(|file| file.to_string_lossy()).collect::<Vec<_>>();
		let closest = Query::new(words).closest_files(names.iter().map(AsRef::as_ref));
		let closest = closest.into_iter().take(Self::SIMILAR_FILES).map(|place| &*files[place]).collect::<Vec<_>>();
		if closest.is_empty() {
			return Ok(Vec::new());
		}
		self.found(&Self::changing(&closest), skip, count).await
	}

	/// the commits below the current change that changed one of these files
	fn changing(files: &[&Path]) -> String {
		let files = files.iter().map(|file| Self::fileset(file));
		format!("(::@ & files({}))", files.collect::<Vec<_>>().join(" | "))
	}

	/// a part of the commits with some words in the message or in the name or the address of a person
	async fn saying(&self, search: &Search, forgives: bool, skip: usize, count: usize) -> Result<Vec<Commit>, Failure> {
		let (place, words) = match search {
			Search::Message(words) => ("description", words),
			Search::Author(words) => ("author", words),
			Search::Committer(words) => ("committer", words),
			Search::File(_) | Search::Path(_) => return Ok(Vec::new()),
		};
		let query = Query::new(words);
		if query.is_empty() || forgives && !query.forgives() {
			return Ok(Vec::new());
		}
		let (texts, are_patterns) = query.texts(forgives);
		let kind = if are_patterns { "regex-i" } else { "substring-i" };
		let texts = texts.iter().map(|text| format!("{place}({kind}:{})", Invocation::quoted(text)));
		self.found(&texts.collect::<Vec<_>>().join(" & "), skip, count).await
	}

	/// every commit that waits to be pushed, which are the ones that a bookmark here leads to and none of a remote
	/// none waits to be pulled, because a fetch moves the bookmarks here along
	pub async fn waiting(&self) -> Result<HashMap<String, Waiting>, Failure> {
		let log = ["log", "--no-graph", "--revisions=remote_bookmarks()..bookmarks()", "--template=commit_id ++ \"\\n\""];
		let listed = self.ask(|folder| Invocation::jj(Effect::Reads, folder, &log)).await?;
		let lines = listed.split(|byte| *byte == b'\n').filter(|line| !line.is_empty());
		let waiting = lines.map(|hash| Some((Field::hash(hash)?, Waiting::ToPush)));
		waiting.collect::<Option<_>>().ok_or(Failure::Unreadable(Unreadable::Log))
	}

	/// a part of the commits that a revset stands for, with the lines between them
	pub async fn graph(&self, revset: &str, skip: usize, count: usize) -> Result<Vec<Commit>, Failure> {
		let is_listed = Invocation::quoted(revset);
		let parents = format!(
			"parents.map(|parent| if(parent.contained_in({is_listed}), \"+\", \"-\") ++ parent.commit_id()).join(\" \")"
		);
		let mut commits = self.rows(revset, &Commit::template(&parents), skip, count, false).await?;
		let mut gaps = commits.iter_mut().filter(|commit| commit.edges.contains(&Edge::Missing)).collect::<Vec<_>>();
		for gaps in gaps.chunks_mut(Self::GAPS) {
			let above = gaps.iter().map(|commit| commit.hash.as_str()).collect::<Vec<_>>();
			let mut next = self.below(&above, revset).await?;
			for commit in gaps {
				commit.lead_over(&next.remove(&commit.hash).unwrap_or_default());
			}
		}
		Ok(commits)
	}

	/// the next commits of a list below each of some others in it, as jj draws them: one that another line leads to
	/// already is none
	async fn below(&self, above: &[&str], revset: &str) -> Result<HashMap<String, Vec<String>>, Failure> {
		let next = above.iter().map(|hash| format!("heads(::commit_id({hash})- & ({revset}))")).collect::<Vec<_>>();
		let flags = next.iter().map(|next| format!("if(self.contained_in({}), \"+\", \"-\")", Invocation::quoted(next)));
		let template = format!("commit_id ++ \"\\0\" ++ {} ++ \"\\n\"", flags.collect::<Vec<_>>().join(" ++ "));
		let operation = self.operation(revset, false).await?;
		let log = |folder: &Path| {
			Invocation::jj(Effect::Reads, folder, &["log", "--no-graph"])
				.option("--at-operation", operation)
				.option("--revisions", next.join(" | "))
				.option("--template", template)
		};
		let output = self.ask(log).await?;
		let mut found = HashMap::<_, Vec<_>>::new();
		for line in output.split(|byte| *byte == b'\n').filter(|line| !line.is_empty()) {
			let parts = Field::split_once(line, b"\0").filter(|(_, flags)| flags.len() == above.len());
			let parts = parts.and_then(|(hash, flags)| Some((Field::hash(hash)?, flags)));
			let (hash, flags) = parts.ok_or(Failure::Unreadable(Unreadable::Log))?;
			for (above, _) in above.iter().zip(flags).filter(|(_, flag)| **flag == b'+') {
				found.entry(String::from(*above)).or_default().push(hash.clone());
			}
		}
		Ok(found)
	}

	/// a part of the commits that a search finds, which don't follow each other, so there are no lines between them
	async fn found(&self, revset: &str, skip: usize, count: usize) -> Result<Vec<Commit>, Failure> {
		self.rows(revset, &Commit::template("\"\""), skip, count, false).await
	}

	/// the first commits that a revset stands for, which are no list that goes on
	pub(super) async fn changes(&self, revset: &str, count: usize) -> Result<Vec<Commit>, Failure> {
		self.rows_at(self.latest_operation().await?, revset, &Commit::template("\"\""), 0, count, false).await
	}

	/// a part of a list
	async fn rows(
		&self,
		revset: &str,
		template: &str,
		skip: usize,
		count: usize,
		picks: bool,
	) -> Result<Vec<Commit>, Failure> {
		self.rows_at(self.operation(revset, skip == 0).await?, revset, template, skip, count, picks).await
	}

	/// jj can't leave out the first ones, and is fast enough to read them again
	/// where the template picks some of the commits, jj counts all of them, and can't be told how many are enough
	pub(super) async fn rows_at(
		&self,
		operation: String,
		revset: &str,
		template: &str,
		skip: usize,
		count: usize,
		picks: bool,
	) -> Result<Vec<Commit>, Failure> {
		let limit = if picks { usize::MAX } else { skip.saturating_add(count) };
		let log = |folder: &Path| {
			// drawn with the graph, because only then jj keeps the commits of a branch together
			// my own settings can break a long line in two
			Invocation::jj(Effect::Reads, folder, &["log", "--config=ui.log-word-wrap=false"])
				.option("--at-operation", operation)
				.option("--revisions", revset)
				.option("--limit", limit.to_string())
				.option("--template", template)
		};
		let commits = Commit::parse_log(&self.ask(log).await?).ok_or(Failure::Unreadable(Unreadable::Log))?;
		Ok(commits.into_iter().skip(skip).take(count).collect())
	}

	/// the state that the repository is in now
	pub(super) async fn latest_operation(&self) -> Result<String, Failure> {
		let latest = ["operation", "log", "--no-graph", "--limit=1", "--template=id"];
		let latest = self.ask(|folder| Invocation::jj(Effect::Reads, folder, &latest)).await?;
		Field::hash(&latest).ok_or(Failure::Unreadable(Unreadable::Log))
	}

	/// the state of the repository that a list is read in
	/// it is looked up for the first part, and every part after it goes by the same one: a commit that is made between
	/// two parts would otherwise push the rows down and show one twice
	async fn operation(&self, revset: &str, is_first: bool) -> Result<String, Failure> {
		// a lock that another thread died with still holds what that thread wrote last
		let known = || self.listed.lock().unwrap_or_else(PoisonError::into_inner);
		if !is_first {
			let known = known();
			// another list can have been read since
			if let Some(listed) = known.as_ref().filter(|listed| listed.revset == revset) {
				return Ok(listed.operation.clone());
			}
		}
		let operation = self.latest_operation().await?;
		*known() = Some(Listed { revset: String::from(revset), operation: operation.clone() });
		Ok(operation)
	}
}

#[cfg(test)]
mod tests {
	use {
		crate::{
			command::{Effect, Invocation},
			jj::Repository,
			sandbox::{Random, Sandbox},
			vcs::{Commit, Edge, Failure, Immutable, Search, Waiting},
		},
		std::{
			collections::HashMap,
			ffi::OsStr,
			fs,
			path::{Path, PathBuf},
			slice::from_ref,
		},
	};

	impl Sandbox {
		pub fn open_jj(&self, folder: &Path) -> Repository {
			smol::block_on(Repository::open(folder, self.runner().clone(), &[])).expect("a repository")
		}

		/// writes the current change in two ways at once, as two computers do
		pub fn jj_divergent(&self, folder: &Path) {
			self.jj(folder, &["describe", "--message=here"]);
			self.jj(folder, &["describe", "--message=there", "--at-operation=@-"]);
		}

		/// the commits that jj itself draws without being told which, in its order
		fn drawn(&self, folder: &Path) -> Vec<String> {
			let log = Invocation::jj(Effect::Reads, folder, &["log", "--template=commit_id ++ \"\\n\""]);
			let drawn = String::from_utf8(self.run(log).output).expect("a graph");
			let is_hash = |word: &&str| word.len() == 40 && word.bytes().all(|byte| byte.is_ascii_hexdigit());
			drawn.split_whitespace().filter(is_hash).map(String::from).collect()
		}

		fn shows(&self, folder: &Path, revset: &str) {
			let set = Invocation::jj(Effect::Writes, folder, &["config", "set", "--repo", "revsets.log"]);
			assert!(self.run(set.operand(revset).expect("a revset")).succeeded());
		}
	}

	impl Repository {
		fn listed(&self) -> Vec<Commit> {
			smol::block_on(self.history(0, 100)).expect("a history")
		}

		fn subjects(&self, search: &Search) -> Vec<String> {
			Commit::subjects(&smol::block_on(self.search(search, 0, 100)).expect("an answer"))
		}
	}

	impl Commit {
		fn hashes(commits: &[Self]) -> Vec<String> {
			commits.iter().map(|commit| commit.hash.clone()).collect()
		}

		fn subjects(commits: &[Self]) -> Vec<String> {
			commits.iter().map(|commit| commit.subject.to_string_lossy().into_owned()).collect()
		}
	}

	#[test]
	fn history_test_is_what_jj_log_lists_in_its_order_with_a_default_of_my_own_too() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("order");
		for message in ["a", "b", "c"] {
			sandbox.jj_commit(&folder, message);
		}
		// two branches whose commits were made in turns, which jj draws one after the other
		sandbox.jj(&folder, &["new", "--message=left", "subject(a)"]);
		sandbox.jj(&folder, &["new", "--message=right", "subject(b)"]);
		sandbox.jj(&folder, &["new", "--message=more left", "subject(left)"]);
		let repository = sandbox.open_jj(&folder);
		let listed = repository.listed();
		assert_eq!(Commit::hashes(&listed), sandbox.drawn(&folder));
		assert_eq!(listed.len(), 7);
		let parts = [(0, 2), (2, 3), (5, 100), (7, 5)];
		let parts = parts.map(|(skip, count)| smol::block_on(repository.history(skip, count)).expect("a part"));
		assert_eq!(parts.concat(), listed);
		sandbox.shows(&folder, "::subject(glob:\"*left\") ~ root()");
		let listed = repository.listed();
		assert_eq!(Commit::hashes(&listed), sandbox.drawn(&folder));
		assert_eq!(Commit::subjects(&listed), ["more left", "left", "a"]);
	}

	#[test]
	fn history_test_commit_has_its_names_its_change_and_its_marks() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("marks");
		sandbox.jj_commit(&folder, "one \"two\" \\ \u{fc}");
		fs::write(folder.join("new"), "new").expect("written");
		sandbox.jj(&folder, &["util", "snapshot"]);
		let listed = sandbox.open_jj(&folder).listed();
		let [current, one, root] = &listed[..] else { panic!("{listed:?}") };
		assert_eq!(one.subject, "one \"two\" \\ \u{fc}");
		assert_eq!(
			(one.author.as_os_str(), one.email.as_os_str()),
			("Test Author".as_ref(), "author@example.invalid".as_ref())
		);
		assert!(one.authored.is_some_and(|authored| authored > 1_700_000_000));
		assert_eq!(current.edges, [Edge::Direct(one.hash.clone())]);
		let revision = |commit: &Commit| commit.revision.clone().expect("only jj has one");
		assert!(!revision(current).is_empty && revision(current).immutable.is_none() && current.subject.is_empty());
		let change = revision(one).change;
		assert_eq!((change.letters.len(), change.offset), (32, None));
		assert!((1..=32).contains(&change.unique));
		// the first commit of all is one that git has never heard of
		assert_eq!((root.hash.as_str(), root.edges.len(), root.authored), (&*"0".repeat(40), 0, None));
		assert!(revision(root).immutable == Some(Immutable::InTrunk) && revision(root).is_empty);
		let entries = sandbox.entries();
		assert!(!entries.iter().any(|entry| entry.command.starts_with("git") && entry.command.contains(&root.hash)));
	}

	#[test]
	fn history_test_lock_says_whose_rule_it_is() {
		let sandbox = Sandbox::new();
		let (folder, elsewhere) = sandbox.jj_clone();
		sandbox.git(&elsewhere, &["checkout", "--quiet", "-b", "theirs"]);
		sandbox.commit(&elsewhere, "on theirs", "1\n");
		sandbox.git(&elsewhere, &["push", "--quiet", "origin", "theirs"]);
		sandbox.jj(&folder, &["git", "fetch"]);
		sandbox.jj_commit(&folder, "tagged");
		sandbox.jj(&folder, &["tag", "set", "v1", "--revision=@-"]);
		sandbox.shows(&folder, "all()");
		let listed = sandbox.open_jj(&folder).listed();
		let reason = |revset: &str| {
			let hash = sandbox.jj_id(&folder, revset);
			let commit = listed.iter().find(|commit| commit.hash == hash).expect("listed");
			commit.revision.as_ref().expect("a revision").immutable
		};
		assert_eq!(reason("main@origin"), Some(Immutable::InTrunk));
		assert_eq!(reason("theirs@origin"), Some(Immutable::Theirs));
		assert_eq!(reason("v1"), Some(Immutable::BySettings));
		assert_eq!(reason("@"), None);
	}

	#[test]
	fn beginning_with_test_number_behind_a_change_names_one_of_its_versions() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("versions");
		sandbox.jj_commit(&folder, "first");
		sandbox.jj_divergent(&folder);
		let repository = sandbox.open_jj(&folder);
		let of = |id: &str| smol::block_on(repository.beginning_with(id, 0, 100)).expect("an answer");
		let listed = repository.listed();
		let versions = listed.iter().filter(|commit| commit.revision.as_ref().is_some_and(|known| known.is_divergent()));
		let versions = versions.collect::<Vec<_>>();
		assert_eq!(versions.len(), 2);
		for version in versions {
			let change = &version.revision.as_ref().expect("a revision").change;
			assert_eq!(Commit::hashes(&of(&change.short().to_string())), from_ref(&version.hash));
			assert_eq!(of(&change.letters).len(), 2);
		}
		// one that was replaced is found by its commit, and is no second version
		let old = sandbox.jj_id(&folder, "@-");
		sandbox.jj(&folder, &["describe", "@-", "--message=new"]);
		let [replaced] = &of(&old)[..] else { panic!("one commit") };
		assert!(replaced.revision.as_ref().is_some_and(|known| known.is_hidden && !known.is_divergent()));
		for nothing in ["kkkkkkkk/0", "abc/0", "/0", "k/", "k/0 | all()"] {
			assert_eq!(of(nothing), [], "{nothing:?}");
		}
	}

	#[test]
	fn history_test_later_part_goes_on_in_the_list_that_the_first_one_was_of() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("parts");
		for message in ["a", "b", "c"] {
			sandbox.jj_commit(&folder, message);
		}
		let repository = sandbox.open_jj(&folder);
		let whole = repository.listed();
		let first = smol::block_on(repository.history(0, 2)).expect("a part");
		sandbox.jj_commit(&folder, "meanwhile");
		sandbox.jj(&folder, &["abandon", "subject(a)"]);
		let second = smol::block_on(repository.clone().history(2, 100)).expect("a part");
		assert_eq!([first, second].concat(), whole);
		let anew = repository.listed();
		assert_eq!(Commit::subjects(&anew), ["", "meanwhile", "c", "b", ""]);
	}

	#[test]
	fn history_test_gap_leads_to_the_commit_that_jj_draws_it_to() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("gaps");
		for message in ["a", "b", "c", "d", "e"] {
			sandbox.jj_commit(&folder, message);
		}
		sandbox.jj(&folder, &["new", "--message=side", "subject(b)"]);
		sandbox.jj(&folder, &["new", "--message=two gaps", "subject(d)", "subject(side)"]);
		sandbox.jj(&folder, &["new", "--message=half", "subject(e)", "subject(side)"]);
		let id = |subject: &str| sandbox.jj_id(&folder, &format!("subject(\"{subject}\")"));
		let edges = |log: &str| {
			sandbox.shows(&folder, log);
			let listed = sandbox.open_jj(&folder).listed();
			assert_eq!(Commit::hashes(&listed), sandbox.drawn(&folder), "{log}");
			listed.into_iter().map(|commit| (commit.subject.into_string().expect("text"), commit.edges)).collect::<Vec<_>>()
		};
		let (direct, over) = (|name: &str| Edge::Direct(id(name)), |name: &str| Edge::Indirect(id(name)));
		let named = |name: &str, edges: &[Edge]| (String::from(name), edges.to_vec());
		let list = edges("subject(a) | subject(e) | subject(side)");
		assert!(list.contains(&named("e", &[over("a")])) && list.contains(&named("side", &[over("a")])), "{list:?}");
		// what is below is not in the list
		assert!(list.contains(&named("a", &[Edge::Missing])));
		// each side of a merge leads over a gap of its own, and where both end at one commit, there is one line
		let list = edges("subject(\"two gaps\") | subject(c) | subject(b)");
		assert!(list.contains(&named("two gaps", &[over("c")])), "{list:?}");
		let list = edges("subject(\"two gaps\") | subject(c) | subject(side)");
		assert!(list.contains(&named("two gaps", &[over("c"), direct("side")])), "{list:?}");
		let list = edges("subject(\"two gaps\") | subject(a)");
		assert!(list.contains(&named("two gaps", &[over("a")])), "{list:?}");
		// the other side only comes to what the first one leads to
		let list = edges("subject(half) | subject(e) | subject(a)");
		assert!(list.contains(&named("half", &[direct("e"), Edge::Missing])), "{list:?}");
	}

	#[test]
	fn history_of_test_bookmark_or_tag_leads_to_its_commits_and_a_name_that_is_gone_to_none() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("names");
		sandbox.jj_commit(&folder, "a");
		sandbox.jj(&folder, &["bookmark", "create", "\"odd/\\\"name\\\"|all()\"", "--revision=subject(a)"]);
		sandbox.jj_commit(&folder, "b");
		sandbox.jj(&folder, &["tag", "set", "v1", "--revision=subject(b)"]);
		let repository = sandbox.open_jj(&folder);
		let of = |names: &[&str]| {
			let names = names.iter().map(OsStr::new).collect::<Vec<_>>();
			Commit::subjects(&smol::block_on(repository.history_of(&names, 0, 100)).expect("a history"))
		};
		assert_eq!(of(&["refs/heads/odd/\"name\"|all()"]), ["a", ""]);
		assert_eq!(of(&["refs/tags/v1", "refs/heads/gone"]), ["b", "a", ""]);
		for gone in [&[][..], &["refs/heads/gone"], &["refs/remotes/origin/main"], &["HEAD"], &["refs/remotes/odd"]] {
			assert_eq!(of(gone), [""; 0], "{gone:?}");
		}
	}

	#[test]
	fn beginning_with_test_digits_name_commits_and_letters_name_changes_also_where_several_begin_with_them() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("ids");
		for number in 0..20 {
			sandbox.jj_commit(&folder, &number.to_string());
		}
		let repository = sandbox.open_jj(&folder);
		let listed = repository.listed();
		let of = |id: &str| smol::block_on(repository.beginning_with(id, 0, 100)).expect("an answer");
		let mut shared = false;
		for commit in &listed[..21] {
			let change = &commit.revision.as_ref().expect("a revision").change.letters;
			assert_eq!(Commit::hashes(&of(&commit.hash[..8].to_uppercase())), from_ref(&commit.hash));
			assert_eq!(Commit::hashes(&of(change)), from_ref(&commit.hash));
			let begins =
				|other: &&Commit| other.revision.as_ref().is_some_and(|other| other.change.letters[..1] == change[..1]);
			let expected = listed.iter().filter(begins).cloned().collect::<Vec<_>>();
			shared |= expected.len() > 1;
			assert_eq!(Commit::hashes(&of(&change[..1])), Commit::hashes(&expected), "{change}");
			let second = smol::block_on(repository.beginning_with(&change[..1], 1, 1)).expect("a part");
			assert_eq!(Commit::hashes(&second), Commit::hashes(&expected[1..expected.len().min(2)]));
		}
		assert!(shared, "of 21 changes two begin with the same of 16 letters");
		for nothing in ["", "-", "ffffffffffff", "all()", "kkkkkkkkkkkkkkkk", "abcz", "@"] {
			assert_eq!(of(nothing), [], "{nothing:?}");
		}
	}

	#[test]
	fn search_test_words_are_only_words_whatever_signs_they_have() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("words");
		let messages = ["say \"hi\" | all()", "back\\slash", "50% (half)", "<tag> caf\u{e9}", "plain words here"];
		for message in messages {
			let commit = Invocation::jj(Effect::Writes, &folder, &["commit"]).option("--message", message);
			assert!(sandbox.run(commit).succeeded());
		}
		let repository = sandbox.open_jj(&folder);
		let message = |words: &str| repository.subjects(&Search::Message(String::from(words)));
		for (words, expected) in [
			("\"HI\"", &messages[..1]),
			("| all()", &messages[..1]),
			("back\\slash", &messages[1..2]),
			("(half) 50%", &messages[2..3]),
			("<TAG>", &messages[3..4]),
			("cafe\u{301}", &messages[3..4]),
			("here plain", &messages[4..]),
			("here gone", &[]),
			("  ", &[]),
			("*", &[]),
		] {
			assert_eq!(message(words), expected, "{words:?}");
		}
		for person in [Search::Author(String::from("test EXAMPLE")), Search::Committer(String::from("author@"))] {
			assert_eq!(repository.subjects(&person).len(), 6, "{person:?}");
		}
		assert_eq!(repository.subjects(&Search::Author(String::from("nobody"))), [""; 0]);
		let similar = |words: &str| {
			let search = Search::Message(String::from(words));
			Commit::subjects(&smol::block_on(repository.similar(&search, 0, 100)).expect("an answer"))
		};
		assert_eq!(similar("plian"), messages[4..]);
		assert_eq!(similar("<atg>"), messages[3..4]);
		assert_eq!(similar("abc"), [""; 0]);
	}

	#[test]
	fn search_test_file_goes_by_its_whole_path_and_a_part_of_one_by_every_sign_of_it() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("files");
		fs::create_dir_all(folder.join("src/Deep")).expect("a folder");
		let files = ["read.me", "src/read.me", "src/Deep/a [1]*.rs", "src/Deep/a 1.rs", "{x,y}\\\"z\""];
		for file in files {
			fs::write(folder.join(file), file).expect("written");
			let commit = Invocation::jj(Effect::Writes, &folder, &["commit"]).option("--message", file);
			assert!(sandbox.run(commit).succeeded());
		}
		let repository = sandbox.open_jj(&folder);
		let path = |words: &str| repository.subjects(&Search::Path(String::from(words)));
		for file in files {
			assert_eq!(repository.subjects(&Search::File(PathBuf::from(file))), [file]);
			assert_eq!(path(file), [file]);
		}
		assert_eq!(repository.subjects(&Search::File(PathBuf::from("src"))), [""; 0]);
		assert_eq!(path("READ"), [files[1], files[0]]);
		assert_eq!(path("rc/deep"), [files[3], files[2]]);
		assert_eq!(path("[1]*"), [files[2]]);
		assert_eq!(path("{x,y}\\"), [files[4]]);
		assert_eq!(path("**"), [""; 0]);
		let similar = |words: &str| {
			let search = Search::Path(String::from(words));
			Commit::subjects(&smol::block_on(repository.similar(&search, 0, 100)).expect("an answer"))
		};
		assert_eq!(similar("raed.me"), [files[1], files[0]]);
		assert_eq!(similar("nothing like it"), [""; 0]);
	}

	#[test]
	fn parse_log_test_damaged_and_random_output_never_panics() {
		let row = "\0abc123\0+def456 -789abc\0Name\0mail\0subject\x001700000000\0kxyz\x002\0\0trunk\0-\0-\0-\0+";
		let good = format!("@    {row}\n|\\\n| ~  (elided revisions)\n");
		let parsed = Commit::parse_log(good.as_bytes()).expect("a commit");
		assert_eq!(parsed.len(), 1);
		assert_eq!(parsed[0].edges, [Edge::Direct(String::from("def456")), Edge::Missing]);
		let damages = [
			("abc123", "xyz"),
			("+def", "def"),
			("kxyz", "abcd"),
			("\x002\0", "\0\0"),
			("trunk", "+"),
			("-\0-\0-", "-\0-"),
			("-\0-\0-", "-\0-\0?"),
		];
		for (from, to) in damages {
			let damaged = row.replacen(from, to, 1);
			assert_eq!(Commit::parse_log(damaged.as_bytes()), None, "{damaged:?}");
		}
		let mut random = Random(77);
		for _ in 0..5000 {
			let length = random.next() as usize % 60;
			Commit::parse_log(&random.bytes(b"\0\0\0\n+- akz019", length));
		}
	}

	#[test]
	fn history_test_log_that_jj_can_not_read_is_its_own_refusal() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("broken");
		sandbox.shows(&folder, "gone()");
		let refused = smol::block_on(sandbox.open_jj(&folder).history(0, 10)).expect_err("no such function");
		assert!(matches!(refused, Failure::Refused(_)) && refused.to_string().contains("gone"), "{refused}");
	}

	#[test]
	fn waiting_test_only_what_a_bookmark_here_leads_to_and_no_remote_has() {
		let sandbox = Sandbox::new();
		let origin = sandbox.jj_repository("origin");
		sandbox.jj_commit(&origin, "pushed");
		sandbox.jj(&origin, &["bookmark", "create", "main", "--revision=@-"]);
		sandbox.jj(sandbox.root(), &["git", "clone", "--colocate", "origin/.git", "clone"]);
		let folder = sandbox.root().join("clone");
		sandbox.jj_commit(&folder, "first");
		sandbox.jj_commit(&folder, "second");
		let repository = sandbox.open_jj(&folder);
		let waiting = || smol::block_on(repository.waiting()).expect("an answer");
		assert!(waiting().is_empty());
		sandbox.jj(&folder, &["bookmark", "move", "main", "--to=subject(first)"]);
		assert_eq!(waiting(), HashMap::from([(sandbox.jj_id(&folder, "subject(first)"), Waiting::ToPush)]));
	}
}
