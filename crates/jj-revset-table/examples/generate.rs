//! writes the table for one version of jj, only by running that jj:
//!
//! cargo run --example generate -- /path/to/jj
//!
//! the functions come from `jj help -k revsets`, but that page doesn't say what an argument takes, and neither does
//! jj's source in a form that could be read, so this makes a repository in which every kind of thing has a name of its
//! own, and puts each name into each argument
//!
//! "no error" isn't enough, because `bookmarks(any-text)` is fine for jj and just finds nothing, so a kind counts if
//! the function finds a change with it
//!
//! it needs jj 0.35 or newer, the first one with `jj tag set`

use {
	jj_revset_table::Kind,
	std::{
		env,
		error::Error,
		fs, io,
		path::{self, Path, PathBuf},
		process::{self, Command, Output},
	},
};

type Result<Value> = std::result::Result<Value, Box<dyn Error>>;

// what the help says about a function or an operator
#[derive(Debug, PartialEq)]
struct Entry {
	row: &'static str,
	form: String,
	description: String,
}

impl Entry {
	fn read(help: &str) -> Result<Vec<Self>> {
		let mut row = None;
		let mut entries = Vec::<Self>::new();
		let mut lines = help.lines().peekable();
		while let Some(line) = lines.next() {
			if line.starts_with("## ") || line.starts_with("### ") {
				row = match line.trim_start_matches('#').trim() {
					"Operators" => Some("operator"),
					"Functions" => Some("function"),
					"Built-in Aliases" => Some("alias"),
					_ => None,
				};
			}
			let (Some(row), Some((form, start))) = (row, Self::bullet(line)) else { continue };
			let mut paragraph = String::from(start);
			while let Some(line) = lines.next_if(|line| !line.trim().is_empty() && Self::bullet(line).is_none()) {
				paragraph.push(' ');
				paragraph.push_str(line.trim());
			}
			entries.push(Self { row, form: String::from(form), description: Self::first_sentence(paragraph.trim()) });
		}
		// a page in a new form must not end as an empty table
		for row in ["operator", "function", "alias"] {
			if !entries.iter().any(|entry| entry.row == row) {
				return Err(format!("the help has no {row} in a form that is known here").into());
			}
		}
		Ok(entries)
	}

	// operators are in a numbered list since jj 0.39, as in "2. * `x-`: Parents"
	fn bullet(line: &str) -> Option<(&str, &str)> {
		let (before, rest) = line.split_once("* `")?;
		before.chars().all(|letter| letter.is_ascii_digit() || " .".contains(letter)).then(|| rest.split_once("`:"))?
	}

	fn first_sentence(paragraph: &str) -> String {
		let text = Self::without_links(paragraph);
		let end = text
			.match_indices(". ")
			.map(|(index, _)| index)
			.find(|index| !text[..*index].ends_with("i.e") && !text[..*index].ends_with("e.g"));
		String::from(end.map_or(text.as_str(), |end| &text[..=end]))
	}

	// [text](address) and [text][name] become text, and [depth] stays as it is
	fn without_links(text: &str) -> String {
		let mut plain = String::new();
		let mut rest = text;
		while let Some((before, link)) = rest.split_once('[') {
			plain.push_str(before);
			let target = link.split_once(']').and_then(|(label, behind)| {
				let end = match behind.chars().next()? {
					'(' => behind.find(')')?,
					'[' => behind.find(']')?,
					_ => return None,
				};
				Some((label, &behind[end + 1..]))
			});
			match target {
				Some((label, behind)) => {
					plain.push_str(label);
					rest = behind;
				}
				None => {
					plain.push('[');
					rest = link;
				}
			}
		}
		plain + rest
	}
}

#[derive(Debug, PartialEq)]
struct Parameter<'form> {
	name: &'form str,
	label: Option<&'form str>,
	count: &'static str,
}

impl<'form> Parameter<'form> {
	// x, [depth], [[remote=]pattern] or revsets...
	fn read(form: &'form str) -> Vec<Self> {
		let inside = form.split_once('(').and_then(|(_, rest)| rest.strip_suffix(')')).unwrap_or_default();
		let mut parameters = Vec::new();
		for part in inside.split(',').map(str::trim).filter(|part| !part.is_empty()) {
			let (label, name) = match part.split_once('=') {
				Some((label, name)) => (Some(label.trim_matches('[')), name),
				None => (None, part),
			};
			let name = name.trim_matches(['[', ']']);
			let (name, count) = match name.strip_suffix("...") {
				Some(name) => (name, "repeated"),
				None if part.starts_with('[') => (name, "optional"),
				None => (name, "required"),
			};
			parameters.push(Self { name, label, count });
		}
		parameters
	}
}

// a practice repository, and a jj that knows nothing of the computer it runs on
struct Lab {
	program: PathBuf,
	folder: PathBuf,
	repository: PathBuf,
}

impl Drop for Lab {
	fn drop(&mut self) {
		if let Err(error) = fs::remove_dir_all(&self.folder) {
			eprintln!("{} is still there: {error}", self.folder.display());
		}
	}
}

impl Lab {
	fn new(program: &Path) -> Result<Self> {
		let folder = env::temp_dir().join(format!("jj-revset-table-{}", process::id()));
		let repository = folder.join("repository");
		let origin = folder.join("origin");
		// a bare name is looked up in PATH, and everything else would be relative to the practice repository
		let program = if program.components().count() > 1 { path::absolute(program)? } else { PathBuf::from(program) };
		fs::create_dir_all(&folder)?;
		let lab = Self { program, folder, repository };
		fs::write(
			lab.folder.join("jj.toml"),
			"user.name = \"zzcommittername\"\nuser.email = \"zzcommitter@example.com\"\n",
		)?;

		// the remotes are the store of another jj repository, so that a tag gets to them without running git
		lab.must(&lab.folder, &["git", "init", "--no-colocate", "origin"])?;
		fs::write(origin.join("zzfile"), "zzcontent\n")?;
		lab.must(&origin, &["describe", "--message", "zzdescription"])?;
		// the line goes again, for diff_lines_removed()
		lab.must(&origin, &["new", "--message", "zzdescription"])?;
		fs::write(origin.join("zzfile"), "")?;
		lab.must(&origin, &["metaedit", "--author", "zzauthorname <zzauthor@example.com>", "::@ ~ root()"])?;
		lab.must(&origin, &["bookmark", "create", "zzbookmark", "--revision", "@"])?;
		lab.must(&origin, &["tag", "set", "zztag", "--revision", "zzbookmark"])?;
		lab.must(&origin, &["git", "export"])?;

		lab.must(&lab.folder, &["git", "init", "--no-colocate", "repository"])?;
		let store = origin.join(".jj/repo/store/git");
		let store = store.to_str().ok_or("the folder for temporary files has a name that isn't valid text")?;
		for remote in ["zzremote", "zztracked"] {
			lab.must(&lab.repository, &["git", "remote", "add", remote, store])?;
		}
		lab.must(&lab.repository, &["git", "fetch", "--all-remotes"])?;
		// zzremote has everything untracked, zztracked everything tracked, whatever the default of this jj is
		// jj tracks tags since 0.44, and an older one has no function that asks for it
		for kind in ["bookmark", "tag"] {
			lab.run(&lab.repository, &[kind, "track", &format!("zz{kind}@zztracked")])?;
			lab.run(&lab.repository, &[kind, "untrack", &format!("zz{kind}@zzremote")])?;
		}
		// one on top, so that children() finds something too
		lab.must(&lab.repository, &["new", "zzbookmark"])?;
		// its author would be the committer otherwise, and author() would seem to take both
		lab.must(&lab.repository, &["metaedit", "--author", "zzauthorname <zzauthor@example.com>", "@"])?;
		Ok(lab)
	}

	fn run(&self, folder: &Path, arguments: &[&str]) -> io::Result<Output> {
		Command::new(&self.program)
			.args(arguments)
			.current_dir(folder)
			.env_clear()
			.env("PATH", env::var_os("PATH").unwrap_or_default())
			.env("HOME", &self.folder)
			.env("TMPDIR", &self.folder)
			.env("JJ_CONFIG", self.folder.join("jj.toml"))
			// jj runs git to fetch
			.env("GIT_CONFIG_GLOBAL", "/dev/null")
			.env("GIT_CONFIG_NOSYSTEM", "1")
			.output()
	}

	fn must(&self, folder: &Path, arguments: &[&str]) -> Result<String> {
		let output = self.run(folder, arguments)?;
		if !output.status.success() {
			return Err(format!("jj {arguments:?}: {}", String::from_utf8_lossy(&output.stderr)).into());
		}
		Ok(String::from(String::from_utf8(output.stdout)?.trim()))
	}

	fn log(&self, revset: &str, template: &str) -> io::Result<Output> {
		let arguments = ["log", "--ignore-working-copy", "--no-graph", "--revisions", revset, "--template", template];
		self.run(&self.repository, &arguments)
	}

	fn finds_something(&self, revset: &str) -> io::Result<bool> {
		let output = self.log(revset, "\"found\"")?;
		Ok(output.status.success() && !output.stdout.is_empty())
	}

	// all of them lead to the change with the bookmark, which has a parent, a child, the tag and a changed file
	fn names(&self) -> Result<Vec<(Kind, String)>> {
		let id = |template: &str| -> Result<String> {
			Ok(String::from_utf8(self.log("zzbookmark", template)?.stdout).map(|id| String::from(id.trim()))?)
		};
		let operation = ["op", "log", "--ignore-working-copy", "--no-graph", "--limit", "1", "--template", "id.short()"];
		Ok(vec![
			// an operator behind a function is an error in every pattern, and in the paths of files
			(Kind::Revset, String::from("visible_heads()-")),
			(Kind::Bookmark, String::from("zzbookmark")),
			(Kind::Tag, String::from("zztag")),
			(Kind::ChangeId, id("change_id")?),
			(Kind::CommitId, id("commit_id")?),
			// a function can look at tracked ones only, or at untracked ones
			(Kind::Remote, String::from("zzremote")),
			(Kind::Remote, String::from("zztracked")),
			(Kind::File, String::from("zzfile")),
			(Kind::Content, String::from("substring:zzcontent")),
			(Kind::Description, String::from("substring:zzdescription")),
			(Kind::AuthorName, String::from("zzauthorname")),
			(Kind::AuthorEmail, String::from("\"zzauthor@example.com\"")),
			(Kind::CommitterName, String::from("zzcommittername")),
			(Kind::CommitterEmail, String::from("\"zzcommitter@example.com\"")),
			(Kind::Date, String::from("after:\"2020-01-01\"")),
			(Kind::Operation, self.must(&self.repository, &operation)?),
			// a plain 1 could be the start of a commit id, and this is the same number
			(Kind::Number, String::from("0000000001")),
		])
	}

	// the kinds for each parameter, with none for those that nothing was found with
	fn kinds(&self, form: &str, parameters: &[Parameter], names: &[(Kind, String)]) -> Result<Vec<Vec<Kind>>> {
		let function = form.split('(').next().unwrap_or_default();
		let mut kinds = vec![Vec::new(); parameters.len()];
		if parameters.is_empty() {
			let output = self.log(&format!("{function}()"), "\"found\"")?;
			if !output.status.success() {
				return Err(format!("{form} is in the help, but: {}", String::from_utf8_lossy(&output.stderr)).into());
			}
			return Ok(kinds);
		}

		// what a parameter takes only shows if all the others that the function needs have something that fits
		let mut calls = vec![Vec::<&str>::new()];
		let required = parameters.iter().filter(|parameter| parameter.count != "optional").count();
		for _ in 0..required {
			calls = calls
				.iter()
				.flat_map(|call| names.iter().map(|(_, name)| [call.as_slice(), &[name]].concat()))
				.collect::<Vec<_>>();
		}
		let mut working = None;
		for call in calls {
			if required == 0 || self.finds_something(&format!("{function}({})", call.join(", ")))? {
				working = Some(call);
				break;
			}
		}
		let Some(mut call) = working else { return Ok(kinds) };

		for (index, parameter) in parameters.iter().enumerate() {
			let mut fitting = Vec::new();
			for (kind, name) in names {
				let mut attempt = call.clone();
				attempt.truncate(index.max(required));
				match attempt.get_mut(index) {
					Some(place) => *place = name,
					None => attempt.push(name),
				}
				if self.finds_something(&format!("{function}({})", attempt.join(", ")))? {
					fitting.push((*kind, name.as_str()));
				}
			}
			let Some((_, name)) = fitting.first() else { break };
			if let Some(label) = parameter.label {
				let named = format!("{label}={name}");
				let revset = format!("{function}({})", [&call[..required], &[&named]].concat().join(", "));
				if !self.finds_something(&revset)? {
					return Err(format!("{form} is in the help, but {revset} finds nothing").into());
				}
			}
			if index >= call.len() {
				call.push(name);
			}
			kinds[index] = Self::without_parts_of_revset(fitting.iter().map(|(kind, _)| *kind).collect::<Vec<_>>());
		}
		Ok(kinds)
	}

	// where an expression fits, so does each of these
	fn without_parts_of_revset(mut kinds: Vec<Kind>) -> Vec<Kind> {
		kinds.dedup();
		if kinds.contains(&Kind::Revset) {
			kinds.retain(|kind| !matches!(kind, Kind::Bookmark | Kind::Tag | Kind::ChangeId | Kind::CommitId));
		}
		kinds
	}
}

// what goes into the file, and what a person should look at
struct Generated {
	version: String,
	table: String,
	unknown: Vec<String>,
}

impl Generated {
	fn new(program: &Path) -> Result<Self> {
		let lab = Lab::new(program)?;
		let version = lab.must(&lab.repository, &["--version"])?;
		let version = version.strip_prefix("jj ").ok_or("this isn't jj")?;
		if !version.chars().all(|letter| letter.is_ascii_digit() || letter == '.') {
			return Err(format!("{version} isn't a release of jj").into());
		}
		let names = lab.names()?;
		let help = lab.must(&lab.repository, &["help", "--keyword", "revsets", "--color", "never"])?;
		let mut table = format!("# jj {version}, written by examples/generate.rs\n");
		let mut unknown = Vec::new();
		for Entry { row, form, description } in Entry::read(&help)? {
			table += &format!("{row}\t{form}\t{description}\n");
			if row == "operator" {
				continue;
			}
			let parameters = Parameter::read(&form);
			for (parameter, kinds) in parameters.iter().zip(lab.kinds(&form, &parameters, &names)?) {
				if kinds.is_empty() {
					unknown.push(format!("{} of {form}", parameter.name));
				}
				let kinds = kinds.into_iter().map(Kind::name).collect::<Vec<_>>().join(" ");
				let kinds = if kinds.is_empty() { "-" } else { &kinds };
				let Parameter { name, label, count } = parameter;
				table += &format!("argument\t{name}\t{count}\t{}\t{kinds}\n", label.unwrap_or("-"));
			}
		}
		Ok(Self { version: String::from(version), table, unknown })
	}

	fn write(&self, root: &Path) -> Result<()> {
		fs::write(root.join(format!("tables/{}.tsv", self.version)), &self.table)?;
		let mut files = fs::read_dir(root.join("tables"))?
			.map(|file| Ok(file?.path().file_stem().and_then(|name| name.to_str()).map(String::from)))
			.collect::<io::Result<Option<Vec<_>>>>()?
			.ok_or("a file in tables has a name that isn't valid text")?;
		files.sort();
		let list = files
			.iter()
			.map(|version| format!("\t(\"{version}\", include_str!(\"../tables/{version}.tsv\")),\n"))
			.collect::<String>();
		let code = format!(
			"// written by examples/generate.rs\n#[rustfmt::skip]\npub(crate) const TABLES: &[(&str, &str)] = &[\n{list}];\n"
		);
		Ok(fs::write(root.join("src/tables.rs"), code)?)
	}
}

fn main() -> Result<()> {
	let program = env::args_os().nth(1).ok_or("usage: cargo run --example generate -- /path/to/jj")?;
	let generated = Generated::new(Path::new(&program))?;
	generated.write(Path::new(env!("CARGO_MANIFEST_DIR")))?;
	for place in &generated.unknown {
		println!("no kind found for {place}");
	}
	Ok(())
}

#[cfg(test)]
mod tests {
	use {
		super::{Entry, Generated, Parameter},
		jj_revset_table::Table,
		std::{env, ffi::OsString, fs, path::Path},
	};

	fn parameter<'form>(name: &'form str, label: Option<&'form str>, count: &'static str) -> Parameter<'form> {
		Parameter { name, label, count }
	}

	#[test]
	fn read_test_parameters_of_all_forms() {
		let depth = [parameter("x", None, "required"), parameter("depth", None, "optional")];
		assert_eq!(Parameter::read("parents(x, [depth])"), depth);
		let remote = [parameter("name", None, "optional"), parameter("pattern", Some("remote"), "optional")];
		assert_eq!(Parameter::read("tags([name], [[remote=]pattern])"), remote);
		assert_eq!(Parameter::read("coalesce(revsets...)"), [parameter("revsets", None, "repeated")]);
		assert_eq!(Parameter::read("all()"), []);
	}

	#[test]
	fn read_test_entries_with_and_without_numbers() {
		let help = "\
# Revsets
* `not(x)`: Not in a section that counts.
## Operators
1. * `x-`: Parents of [the
     change](glossary.md#change) `x`, i.e. one. More.
   * `x+`: Children.
* `D-` ⇒ `{C,B}`

## Functions
* `first(x, [depth])`:
  Like `other(x, [depth])` at an [operation][]. More.

  * `inside`

### Built-in Aliases
* `trunk()`: No period

## Examples
* `late(x)`: Not in a section that counts.
";
		let entry =
			|row, form, description| Entry { row, form: String::from(form), description: String::from(description) };
		assert_eq!(
			Entry::read(help).unwrap(),
			[
				entry("operator", "x-", "Parents of the change `x`, i.e. one."),
				entry("operator", "x+", "Children."),
				entry("function", "first(x, [depth])", "Like `other(x, [depth])` at an operation."),
				entry("alias", "trunk()", "No period"),
			]
		);
	}

	#[test]
	fn read_test_a_page_in_another_form_is_an_error() {
		assert!(Entry::read("").is_err());
		assert!(Entry::read("## Functions\n* `all()`: Everything.\n").is_err());
	}

	// set JJ to the path of another one than the first in PATH
	#[test]
	#[ignore = "runs the installed jj for half a minute"]
	fn new_test_installed_jj_gives_the_stored_table() {
		let program = env::var_os("JJ").unwrap_or_else(|| OsString::from("jj"));
		let generated = Generated::new(Path::new(&program)).unwrap();
		assert_eq!(generated.unknown, Vec::<String>::new());
		assert!(Table::for_jj(&generated.version).unwrap().exact, "there is no table for jj {}", generated.version);
		let file = Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("tables/{}.tsv", generated.version));
		assert_eq!(generated.table, fs::read_to_string(file).unwrap());
	}
}
