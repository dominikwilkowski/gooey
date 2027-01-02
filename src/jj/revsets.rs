use {
	super::Repository,
	crate::{
		command::{Effect, Invocation},
		git::{self, Warnings},
		vcs::{Commit, Failure, Tool, Unreadable},
	},
	serde::Deserialize,
	serde_json::Value,
	std::{
		cmp::Reverse,
		ffi::OsStr,
		os::unix::ffi::OsStrExt,
		path::{Path, PathBuf},
	},
};

/// a revset with a name, which jj keeps as an alias in its settings, where it works in the terminal too
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Revset {
	/// none for the default log, which jj brings along
	pub name: Option<String>,
	pub text: String,
	/// whether it is from the file with my own settings that jj writes to, which can read several
	pub is_mine: bool,
}

/// what the settings of jj say about revsets
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Revsets {
	/// the default log and then the others by their names
	pub all: Vec<Revset>,
	/// every alias and what it stands for, also the ones that take something
	aliases: Vec<(String, String)>,
	/// what the log shows where nobody says what
	log: String,
	/// whether my own settings decide that, and not the ones of this repository
	pub log_is_mine: bool,
}

/// one setting as jj lists it
#[derive(Deserialize)]
struct Setting {
	name: String,
	value: Value,
	path: Option<PathBuf>,
	source: String,
}

impl Setting {
	/// the name of an alias, which has quotes around it where it is no plain word, and nothing for a table in the table
	fn alias(&self) -> Option<String> {
		let name = self.name.strip_prefix("revset-aliases.")?;
		if name.starts_with('"') {
			return serde_json::from_str(name).ok();
		}
		match name.strip_prefix('\'') {
			Some(name) => name.strip_suffix('\'').map(String::from),
			None => (!name.contains('.')).then(|| String::from(name)),
		}
	}
}

impl Revset {
	/// what the default log is called, which has no name of its own
	pub const DEFAULT_LOG: &'static str = "Default Log";

	pub fn label(&self) -> &str {
		self.name.as_deref().unwrap_or(Self::DEFAULT_LOG)
	}
}

impl Revsets {
	/// what jj calls the revset of its own log
	const BUILT_IN: &'static str = "builtin_log()";

	fn parse(listed: &[u8], mine: &Path) -> Option<Self> {
		let lines = listed.split(|byte| *byte == b'\n').filter(|line| !line.is_empty());
		let settings = lines.map(|line| serde_json::from_slice::<Setting>(line).ok()).collect::<Option<Vec<_>>>()?;
		let is_mine = |setting: &Setting| setting.path.as_deref() == Some(mine);
		let mut log = None;
		let (mut all, mut aliases) = (Vec::new(), Vec::new());
		for setting in settings {
			// jj itself refuses an alias that is no text
			let Some(text) = setting.value.as_str().map(|text| String::from(text.trim())) else {
				continue;
			};
			if setting.name == "revsets.log" {
				log = Some((text, is_mine(&setting) || setting.source == "default"));
			} else if let Some(alias) = setting.alias() {
				let name = (alias != Self::BUILT_IN).then_some(alias.clone());
				if name.as_ref().is_none_or(|name| Self::is_name(name)) {
					all.push(Revset { name, text: text.clone(), is_mine: is_mine(&setting) });
				}
				aliases.push((alias, text));
			}
		}
		all.sort_by_key(|revset| revset.name.as_ref().map(|name| (name.to_lowercase(), name.clone())));
		let (log, log_is_mine) = log?;
		Some(Self { all, aliases, log, log_is_mine })
	}

	/// whether jj takes this for the name of a revset, as it takes no other word without quotes
	/// one with parentheses would be a function, and some of those decide what can't be changed
	pub fn is_name(name: &str) -> bool {
		let is_sign = |sign: char| sign.is_ascii_alphanumeric() || sign == '_';
		name.split(['-', '.', '+']).all(|part| !part.is_empty() && part.chars().all(is_sign))
	}

	pub fn find(&self, name: Option<&str>) -> Option<&Revset> {
		self.all.iter().find(|revset| revset.name.as_deref() == name)
	}

	/// whether this is the one that the log shows by itself
	pub fn is_default(&self, revset: &Revset) -> bool {
		self.log == revset.name.as_deref().unwrap_or(Self::BUILT_IN)
	}

	pub fn default(&self) -> Option<&Revset> {
		self.all.iter().find(|revset| self.is_default(revset))
	}

	/// what the log shows where that is none of the revsets but a text of its own, which another default would replace
	pub fn log_of_its_own(&self) -> Option<&str> {
		self.default().is_none().then_some(&self.log)
	}

	/// the functions that somebody made, by their names with the parentheses
	pub fn functions(&self) -> impl Iterator<Item = &str> {
		self.aliases.iter().map(|(alias, _)| &**alias).filter(|alias| alias.ends_with(')'))
	}

	/// what else uses a revset and breaks without it
	pub fn users_of(&self, name: &str) -> Vec<&str> {
		// what stands in quotes is a text or a bookmark and never a revset
		let unquoted = |text: &str| {
			let (mut within, mut is_escaped) = (None, false);
			let signs = text.chars().map(|sign| match within {
				Some(quote) => {
					if sign == quote && !is_escaped {
						within = None;
					}
					is_escaped = sign == '\\' && quote == '"' && !is_escaped;
					' '
				}
				None if matches!(sign, '"' | '\'') => {
					within = Some(sign);
					' '
				}
				None => sign,
			});
			signs.collect::<String>()
		};
		let uses = |text: &str| {
			let text = unquoted(text);
			let mut words = text.split("..").flat_map(|part| {
				part.split(|sign: char| !(sign.is_ascii_alphanumeric() || matches!(sign, '_' | '-' | '.' | '+' | '/')))
			});
			// with a sign behind it a name stands for the parents or the children
			words.any(|word| word.trim_end_matches(['-', '+']) == name)
		};
		let aliases = self.aliases.iter().filter(|(alias, text)| alias != name && uses(text));
		let users = aliases.map(|(alias, _)| if alias == Self::BUILT_IN { Revset::DEFAULT_LOG } else { alias });
		users.chain(self.log_of_its_own().filter(|log| uses(log)).map(|_| "jj log")).collect()
	}
}

impl Repository {
	/// how many changes of a revset show before it is saved
	pub const SHOWN: usize = 100;
	const LOG: &'static str = "revsets.log";

	/// where the settings of jj keep the revset with a name
	fn setting(name: Option<&str>) -> String {
		format!("revset-aliases.{}", Invocation::quoted(name.unwrap_or(Revsets::BUILT_IN)))
	}

	/// a text as the settings of jj hold it, which would otherwise take some texts for a number or a list
	fn in_settings(text: &str) -> String {
		// what a text of this format escapes is the same in both, but for one sign
		Value::from(text).to_string().replace('\u{7f}', "\\u007f")
	}

	pub async fn revsets(&self) -> Result<Revsets, Failure> {
		const LISTED: &str = "--template=if(name.starts_with(\"revset-aliases.\") || name == \"revsets.log\", json(self) \
			 ++ \"\\n\")";
		let list = ["config", "list", "--include-defaults", LISTED];
		let listed = self.ask(|folder| Invocation::jj(Effect::Reads, folder, &list)).await?;
		// the first one of several is the one that it writes to, and there can be none yet
		let mine = self.ask(|folder| Invocation::jj(Effect::Reads, folder, &["config", "path", "--user"])).await;
		let mine = mine.unwrap_or_default();
		let mine = mine.split(|byte| *byte == b'\n').next().unwrap_or_default();
		Revsets::parse(&listed, Path::new(OsStr::from_bytes(mine))).ok_or(Failure::Unreadable(Unreadable::Config))
	}

	/// which jj it is that has the last word
	pub async fn version(&self) -> Result<String, Failure> {
		let runner = self.git.runner();
		Ok(runner.release_of(Tool::Jj, &runner.jj()).await.map_err(Failure::Jj)?.to_string())
	}

	/// asks jj whether it takes a revset, which answers with what it warns about
	/// it is asked as if the revset had its name already, because one that leads back to itself breaks only then
	pub async fn check_revset(&self, name: Option<&str>, text: &str) -> Result<String, Failure> {
		let setting = format!("{}={}", Self::setting(name), Self::in_settings(text));
		let check = Invocation::jj(Effect::Reads, self.folder(), &["log", "--no-graph", "--limit=0", "--template="]);
		let check = check.option("--config", setting).option("--revisions", text);
		let outcome = self.git.runner().run(check).await.map_err(Failure::Run)?;
		match outcome.succeeded() {
			true => Ok(String::from(String::from_utf8_lossy(&outcome.errors).trim())),
			false => Err(Failure::Refused(outcome)),
		}
	}

	/// the changes that somebody may want to name, the latest first
	pub async fn nameable(&self) -> Result<Vec<Commit>, Failure> {
		let mut changes = self.changes("all() ~ root()", 1000).await?;
		changes.sort_by_key(|change| Reverse(change.authored));
		Ok(changes)
	}

	/// the first changes that a revset finds, and how many there are
	pub async fn found_by(&self, text: &str) -> Result<(Vec<Commit>, usize), Failure> {
		let changes = self.changes(text, Self::SHOWN).await?;
		if changes.len() < Self::SHOWN {
			let count = changes.len();
			return Ok((changes, count));
		}
		let count = |folder: &Path| Invocation::jj(Effect::Reads, folder, &["log", "--count"]).option("--revisions", text);
		let count = String::from_utf8_lossy(&self.ask(count).await?).trim().parse::<usize>();
		Ok((changes, count.map_err(|_| Failure::Unreadable(Unreadable::Log))?))
	}

	/// writes or removes one of my own settings of jj, none of which changes anything in a repository
	async fn configure(&self, setting: &str, text: Option<&str>) -> Result<(), Failure> {
		let options: &[_] = if text.is_some() { &["config", "set", "--user"] } else { &["config", "unset", "--user"] };
		let mut configure = Invocation::jj(Effect::Writes, self.folder(), options).operand(setting)?;
		if let Some(text) = text {
			configure = configure.operand(Self::in_settings(text))?;
		}
		git::Repository::read(self.git.runner(), configure, Warnings::AreBesideThePoint).await.map(drop)
	}

	/// saves a revset under a name, or the default log without one, in place of another one where that was edited
	/// jj has the last word about what is in it
	pub async fn save_revset(&self, before: Option<&Revset>, name: Option<&str>, text: &str) -> Result<Revsets, Failure> {
		self.check_revset(name, text).await?;
		let known = self.revsets().await?;
		let old = before.and_then(|before| before.name.as_deref());
		// another window or the terminal can have been faster
		let is_as_shown = before.is_none_or(|before| known.find(old) == Some(before));
		let is_renamed = before.is_none() || name != old;
		if !is_as_shown || name.is_some_and(|name| !Revsets::is_name(name)) || is_renamed && known.find(name).is_some() {
			return Err(Failure::RevsetChangedSince);
		}
		self.configure(&Self::setting(name), Some(text)).await?;
		if let (Some(before), Some(name), true) = (before, name, is_renamed) {
			// the log would show nothing but an error without the one that it names
			if known.is_default(before) {
				self.configure(Self::LOG, Some(name)).await?;
			}
			self.configure(&Self::setting(old), None).await?;
		}
		let known = self.revsets().await?;
		// another file of my settings can have the last word, or a part that is only for some repositories
		match known.find(name).is_some_and(|saved| saved.text == text.trim()) {
			true => Ok(known),
			false => Err(Failure::RevsetSetElsewhere),
		}
	}

	/// has the log show another revset by itself, or what jj brings along
	pub async fn make_default(&self, name: Option<&str>) -> Result<Revsets, Failure> {
		let known = self.revsets().await?;
		let revset = known.find(name).ok_or(Failure::RevsetChangedSince)?;
		if !known.is_default(revset) {
			self.configure(Self::LOG, name).await?;
		}
		let known = self.revsets().await?;
		match known.default().is_some_and(|default| default.name.as_deref() == name) {
			true => Ok(known),
			false => Err(Failure::RevsetSetElsewhere),
		}
	}

	/// removes one of my revsets, or for the default log what i made of it
	pub async fn remove_revset(&self, revset: &Revset) -> Result<Revsets, Failure> {
		let known = self.revsets().await?;
		let name = revset.name.as_deref();
		if known.find(name) != Some(revset) {
			return Err(Failure::RevsetChangedSince);
		}
		// it can have become the default since the question
		if name.is_some() && known.is_default(revset) {
			self.configure(Self::LOG, None).await?;
		}
		self.configure(&Self::setting(name), None).await?;
		self.revsets().await
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{Repository, Revset, Revsets},
		crate::{
			sandbox::Sandbox,
			vcs::{Commit, Edge, Failure},
		},
		smol::block_on,
		std::{fs, path::Path},
	};

	impl Revsets {
		fn names(&self) -> Vec<&str> {
			self.all.iter().map(|revset| revset.name.as_deref().unwrap_or("-")).collect()
		}

		fn of(aliases: &[(&str, &str)], log: &str) -> Self {
			let line = |name: &str, text: &str| {
				format!("{}\n", serde_json::json!({ "name": name, "value": text, "source": "user", "path": "/mine" }))
			};
			let aliases = aliases.iter().map(|(name, text)| line(&format!("revset-aliases.{name}"), text));
			let listed = aliases.chain([line("revsets.log", log)]).collect::<String>();
			Self::parse(listed.as_bytes(), Path::new("/mine")).expect("settings")
		}
	}

	impl Repository {
		fn saved(&self, name: &str, text: &str) -> Result<Revsets, Failure> {
			block_on(self.save_revset(None, Some(name), text))
		}
	}

	#[test]
	fn parse_test_functions_odd_names_and_what_is_no_text_are_no_rows() {
		let aliases = [
			("\"builtin_log()\"", "@"),
			("Zed", "@"),
			("alpha", "@"),
			("\"a.b\"", "@"),
			("'f(x)'", "x"),
			("\"grep:x\"", "x"),
			("\"odd name\"", "@"),
			("deep.er", "@"),
		];
		let revsets = Revsets::of(&aliases, "alpha");
		assert_eq!(revsets.names(), ["-", "a.b", "alpha", "Zed"]);
		assert_eq!(revsets.functions().collect::<Vec<_>>(), ["builtin_log()", "f(x)"]);
		assert_eq!(revsets.default().and_then(|revset| revset.name.as_deref()), Some("alpha"));
		let number = b"{\"name\":\"revset-aliases.n\",\"value\":1,\"source\":\"user\"}\n\
			{\"name\":\"revsets.log\",\"value\":\"all()\",\"source\":\"repo\"}";
		let revsets = Revsets::parse(number, Path::new("/mine")).expect("settings");
		assert_eq!((revsets.names().len(), revsets.log_of_its_own()), (0, Some("all()")));
		assert!(!revsets.log_is_mine);
		assert_eq!(Revsets::parse(b"no json", Path::new("/mine")), None);
		assert_eq!(Revsets::parse(b"", Path::new("/mine")), None);
	}

	#[test]
	fn is_name_test_only_what_jj_takes_as_it_is() {
		for name in ["a", "team", "a-b", "a.b+c", "_1", "1a"] {
			assert!(Revsets::is_name(name), "{name}");
		}
		for name in ["", "-a", "a-", "a..b", "a b", "a@b", "immutable_heads()", "a:b", "a/b", "gr\u{fc}n", "a\"", "@"] {
			assert!(!Revsets::is_name(name), "{name}");
		}
	}

	#[test]
	fn users_of_test_whole_words_wherever_they_stand() {
		let aliases = [
			("team", "@"),
			("one", "team- | @"),
			("quoted", "description(\"a \\\" team \") | 'team'"),
			("two", "trunk()..team"),
			("three", "teams | team/x | a-team"),
			("\"f(x)\"", "x&team"),
		];
		assert_eq!(Revsets::of(&aliases, "one").users_of("team"), ["one", "two", "f(x)"]);
		assert_eq!(Revsets::of(&aliases, "team | @").users_of("team"), ["one", "two", "f(x)", "jj log"]);
		assert_eq!(Revsets::of(&aliases, "one").users_of("one"), [""; 0]);
	}

	#[test]
	fn save_revset_test_any_text_comes_back_as_it_was_typed_and_adds_no_operation() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("texts");
		sandbox.jj_commit(&folder, "one");
		let repository = sandbox.open_jj(&folder);
		let states = sandbox.jj_states(&folder);
		let texts = ["@", "description(\"a \\\"b\\\" \\\\ c\") | root()", "'x' | @", "description(glob:\"\u{fc}*\")"];
		sandbox.jj(&folder, &["bookmark", "create", "x", "--revision=@-"]);
		for (place, text) in texts.into_iter().enumerate() {
			let revsets = repository.saved(&format!("name{place}"), text).expect("saved");
			let expected = Revset { name: Some(format!("name{place}")), text: String::from(text), is_mine: true };
			assert_eq!(revsets.find(expected.name.as_deref()), Some(&expected));
		}
		assert_eq!(sandbox.jj_states(&folder), states + 1);
		// it works in the terminal as what it is
		assert_eq!(sandbox.jj_id(&folder, "name0"), sandbox.jj_id(&folder, "@"));
	}

	#[test]
	fn save_revset_test_what_jj_refuses_or_what_is_there_already_changes_nothing() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("refused");
		let repository = sandbox.open_jj(&folder);
		repository.saved("mine", "@").expect("saved");
		let config = || fs::read_to_string(Sandbox::jj_config(sandbox.root())).expect("a config");
		let before = config();
		for (name, text) in [("new", "mine("), ("new", "nosuch"), ("new", "new | @"), ("new", ""), ("new", "--help")] {
			let refused = repository.saved(name, text);
			assert!(matches!(refused, Err(Failure::Refused(_))), "{name} {text}: {refused:?}");
		}
		// an alias of a function would change what jj takes for locked
		for name in ["mine", "immutable_heads()", "a b"] {
			assert_eq!(repository.saved(name, "root()"), Err(Failure::RevsetChangedSince), "{name}");
		}
		// another window has changed it meanwhile
		let shown = Revset { name: Some(String::from("mine")), text: String::from("root()"), is_mine: true };
		for name in ["mine", "other"] {
			let refused = block_on(repository.save_revset(Some(&shown), Some(name), "all()"));
			assert_eq!(refused, Err(Failure::RevsetChangedSince));
		}
		assert_eq!(block_on(repository.remove_revset(&shown)), Err(Failure::RevsetChangedSince));
		assert_eq!(config(), before);
	}

	#[test]
	fn save_revset_test_place_that_has_the_last_word_is_told_and_another_file_is_not_mine() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("elsewhere");
		let repository = sandbox.open_jj(&folder);
		let mine = repository.saved("mine", "@").expect("saved").find(Some("mine")).cloned().expect("mine");
		let file = Sandbox::jj_config(sandbox.root());
		let scope = "[[--scope]]\n--when.commands = [\"log\", \"config\"]\n[--scope.revset-aliases]\nmine = \"root()\"\n";
		fs::write(&file, format!("{}\n{scope}", fs::read_to_string(&file).expect("a config"))).expect("written");
		let shown = Revset { text: String::from("root()"), ..mine };
		let saved = block_on(repository.save_revset(Some(&shown), Some("mine"), "@-"));
		assert_eq!(saved, Err(Failure::RevsetSetElsewhere));
		let listed = b"{\"name\":\"revset-aliases.a\",\"value\":\"@\",\"source\":\"user\",\"path\":\"/conf.d/a.toml\"}\n\
			{\"name\":\"revsets.log\",\"value\":\"a\",\"source\":\"user\",\"path\":\"/conf.d/a.toml\"}";
		let revsets = Revsets::parse(listed, Path::new("/mine")).expect("settings");
		assert!(!revsets.log_is_mine && revsets.all.iter().all(|revset| !revset.is_mine));
	}

	#[test]
	fn save_revset_test_renamed_default_stays_the_default_and_its_removal_leaves_a_log() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("renamed");
		let repository = sandbox.open_jj(&folder);
		repository.saved("old", "@").expect("saved");
		let revsets = block_on(repository.make_default(Some("old"))).expect("the default");
		let old = revsets.default().cloned().expect("a default");
		assert_eq!(old.name.as_deref(), Some("old"));
		let revsets = block_on(repository.save_revset(Some(&old), Some("new"), "root()")).expect("renamed");
		assert_eq!(revsets.names(), ["-", "new"]);
		let new = revsets.default().cloned().expect("a default");
		assert_eq!((new.name.as_deref(), &*new.text), (Some("new"), "root()"));
		let revsets = block_on(repository.remove_revset(&new)).expect("removed");
		assert_eq!((revsets.names(), revsets.default().map(|revset| revset.name.clone())), (vec!["-"], Some(None)));
	}

	#[test]
	fn save_revset_test_default_log_can_be_changed_and_reset() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("changed");
		sandbox.jj_commit(&folder, "one");
		let repository = sandbox.open_jj(&folder);
		let built_in = block_on(repository.revsets()).expect("revsets").default().cloned().expect("a default");
		assert!(!built_in.is_mine);
		let revsets = block_on(repository.save_revset(Some(&built_in), None, "root()")).expect("saved");
		let changed = revsets.default().cloned().expect("a default");
		assert_eq!((changed.name.clone(), &*changed.text, changed.is_mine), (None, "root()", true));
		assert_eq!(block_on(repository.history(0, 9)).expect("a history").len(), 1);
		let revsets = block_on(repository.remove_revset(&changed)).expect("reset");
		assert_eq!(revsets.default(), Some(&built_in));
	}

	#[test]
	fn check_revset_test_deprecated_function_is_a_warning_and_no_refusal() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("warned");
		let repository = sandbox.open_jj(&folder);
		let warned = block_on(repository.check_revset(Some("x"), "diff_contains(\"x\")")).expect("taken");
		assert!(warned.contains("deprecated"), "{warned}");
		assert_eq!(block_on(repository.check_revset(None, "@")), Ok(String::new()));
	}

	#[test]
	fn found_by_test_count_goes_beyond_what_is_shown() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("count");
		sandbox.jj_commit(&folder, "one");
		let repository = sandbox.open_jj(&folder);
		let (changes, count) = block_on(repository.found_by("all()")).expect("changes");
		assert_eq!((changes.iter().map(Commit::words).count(), count), (3, 3));
		assert_eq!(block_on(repository.found_by("none()")), Ok((Vec::new(), 0)));
		// the root has no time and nobody looks for it
		let nameable = block_on(repository.nameable()).expect("changes");
		assert_eq!(nameable.iter().map(Commit::words).collect::<Vec<_>>(), ["(empty) (no description set)", "one"]);
		for _ in 0..Repository::SHOWN {
			sandbox.jj(&folder, &["new", "--no-edit"]);
		}
		let (changes, count) = block_on(repository.found_by("all()")).expect("changes");
		assert_eq!((changes.len(), count), (Repository::SHOWN, 3 + Repository::SHOWN));
	}
	#[test]
	fn graph_test_any_revset_comes_in_pages_with_the_lines_over_what_it_leaves_out() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("pages");
		for name in ["one", "two", "three"] {
			sandbox.jj_commit(&folder, name);
		}
		let repository = sandbox.open_jj(&folder);
		repository.saved("ends", "@- | root()").expect("saved");
		for text in ["ends", "@- | root()", "  @- |\troot() "] {
			let ends = block_on(repository.graph(text, 0, 9)).expect("changes");
			assert_eq!(ends.iter().map(Commit::words).collect::<Vec<_>>(), ["three", "root()"]);
			let root = ends[1].hash.clone();
			assert_eq!(ends[0].edges, [Edge::Indirect(root)], "{text}");
		}
		let words = |skip: usize, count: usize| {
			let page = block_on(repository.graph("::@-", skip, count)).expect("changes");
			page.iter().map(Commit::words).collect::<Vec<_>>()
		};
		assert_eq!((words(0, 2), words(2, 2)), (vec!["three".into(), "two".into()], vec!["one".into(), "root()".into()]));
	}
}
