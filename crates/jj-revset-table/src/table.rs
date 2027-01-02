use {crate::tables::TABLES, std::sync::LazyLock};

/// a kind of name that fits into an argument
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
#[non_exhaustive]
pub enum Kind {
	/// whatever can name changes: a bookmark, a tag, a change id, a commit id, `@`, a function or a whole expression
	Revset,
	/// the name of a bookmark
	Bookmark,
	/// the name of a tag
	Tag,
	/// a change id, or the start of one
	ChangeId,
	/// a commit id, or the start of one
	CommitId,
	/// the name of a remote
	Remote,
	/// the path of a file or folder
	File,
	/// text in the lines of a file
	Content,
	/// text in the description of a change
	Description,
	/// the name of an author
	AuthorName,
	/// the email address of an author
	AuthorEmail,
	/// the name of a committer
	CommitterName,
	/// the email address of a committer
	CommitterEmail,
	/// a date with `after:` or `before:`
	Date,
	/// the id of an operation
	Operation,
	/// a whole number
	Number,
}

impl Kind {
	/// every kind there is
	pub const ALL: [Self; 16] = [
		Self::Revset,
		Self::Bookmark,
		Self::Tag,
		Self::ChangeId,
		Self::CommitId,
		Self::Remote,
		Self::File,
		Self::Content,
		Self::Description,
		Self::AuthorName,
		Self::AuthorEmail,
		Self::CommitterName,
		Self::CommitterEmail,
		Self::Date,
		Self::Operation,
		Self::Number,
	];

	/// the word for it in the table files
	pub fn name(self) -> &'static str {
		match self {
			Self::Revset => "revset",
			Self::Bookmark => "bookmark",
			Self::Tag => "tag",
			Self::ChangeId => "change-id",
			Self::CommitId => "commit-id",
			Self::Remote => "remote",
			Self::File => "file",
			Self::Content => "content",
			Self::Description => "description",
			Self::AuthorName => "author-name",
			Self::AuthorEmail => "author-email",
			Self::CommitterName => "committer-name",
			Self::CommitterEmail => "committer-email",
			Self::Date => "date",
			Self::Operation => "operation",
			Self::Number => "number",
		}
	}
}

/// one argument of a function
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub struct Argument {
	/// what jj's help calls it, which isn't always what can be typed, for that see `label`
	pub name: &'static str,
	/// the `remote` of `remote=`, for an argument that can be given by name
	pub label: Option<&'static str>,
	/// whether the function also works without it
	pub optional: bool,
	/// whether any number of them can follow, as in `coalesce(revsets...)`
	pub repeated: bool,
	/// the kinds of names that fit, empty if the generator couldn't find out
	pub kinds: Vec<Kind>,
}

/// a function that `jj help -k revsets` lists
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub struct Function {
	/// the name without the parentheses
	pub name: &'static str,
	/// as in jj's help, for example `parents(x, [depth])`
	pub signature: &'static str,
	/// the first sentence of jj's help, with the backticks that it has there
	pub description: &'static str,
	/// whether it's an alias of jj's default settings, such as `trunk()`, so the settings of a user can change it
	pub alias: bool,
	/// the arguments in order
	pub arguments: Vec<Argument>,
}

/// an operator that `jj help -k revsets` lists
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub struct Operator {
	/// with `x` and `y` for what it stands between, for example `x::y`
	pub form: &'static str,
	/// the first sentence of jj's help, with the backticks that it has there
	pub description: &'static str,
}

/// what [`Table::for_jj`] found
#[derive(Clone, Copy, Debug)]
#[non_exhaustive]
pub struct Found {
	/// the table to use
	pub table: &'static Table,
	/// false if this version of jj has no table of its own, and `table` is the one of the nearest older version
	pub exact: bool,
}

/// the functions and operators of one version of jj
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub struct Table {
	/// the version of jj, for example `0.48.0`
	pub version: &'static str,
	/// in the order of jj's help
	pub functions: Vec<Function>,
	/// in the order of jj's help, so the strongest one comes first
	pub operators: Vec<Operator>,
}

impl Table {
	/// the tables of all versions there are, the oldest first
	pub fn all() -> &'static [Self] {
		static ALL: LazyLock<Vec<Table>> = LazyLock::new(|| {
			let mut tables = TABLES.iter().map(|(version, text)| Table::parse(version, text)).collect::<Vec<_>>();
			tables.sort_by_key(|table| Table::numbers(table.version));
			tables
		});
		&ALL
	}

	/// the table for a version of jj such as `0.48.0`, or else the one of the nearest older version
	///
	/// none if the version is older than all tables, or if it isn't one
	pub fn for_jj(version: &str) -> Option<Found> {
		let wanted = Self::numbers(version)?;
		let table = Self::all().iter().rfind(|table| Self::numbers(table.version) <= Some(wanted))?;
		Some(Found { table, exact: table.version == version })
	}

	/// the function with this name
	pub fn function(&self, name: &str) -> Option<&Function> {
		self.functions.iter().find(|function| function.name == name)
	}

	// a jj that somebody built from its source adds the commit, as in 0.48.0-1a2b3c
	fn numbers(version: &str) -> Option<[u64; 3]> {
		let release = version.split(['-', '+']).next()?;
		let numbers = release.split('.').map(|number| number.parse::<u64>().ok()).collect::<Option<Vec<_>>>()?;
		numbers.try_into().ok()
	}

	// the files are compiled in and the tests read all of them, so a broken one never gets to a user
	fn parse(version: &'static str, text: &'static str) -> Self {
		let mut table = Self { version, functions: Vec::new(), operators: Vec::new() };
		for line in text.lines().filter(|line| !line.starts_with('#')) {
			match *line.split('\t').collect::<Vec<_>>() {
				[row @ ("function" | "alias"), signature, description] => table.functions.push(Function {
					name: signature.split('(').next().unwrap_or(signature),
					signature,
					description,
					alias: row == "alias",
					arguments: Vec::new(),
				}),
				["argument", name, count, label, kinds] => {
					let function = table.functions.last_mut().expect("an argument comes after its function");
					function.arguments.push(Argument {
						name,
						label: (label != "-").then_some(label),
						optional: count == "optional",
						repeated: count == "repeated",
						kinds: Kind::ALL
							.into_iter()
							.filter(|kind| kinds.split(' ').any(|name| name == kind.name()))
							.collect::<Vec<_>>(),
					});
				}
				["operator", form, description] => table.operators.push(Operator { form, description }),
				_ => panic!("the table of jj {version} has a line that can't be read: {line}"),
			}
		}
		table
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{Argument, Kind, Table},
		crate::tables::TABLES,
		std::{
			collections::{BTreeSet, HashSet},
			fs,
			path::Path,
		},
	};

	fn table() -> &'static Table {
		Table::for_jj("0.48.0").unwrap().table
	}

	fn kinds(function: &str) -> Vec<Vec<Kind>> {
		let arguments = &table().function(function).unwrap().arguments;
		arguments.iter().map(|argument| argument.kinds.clone()).collect::<Vec<_>>()
	}

	#[test]
	fn all_test_every_file_is_compiled_in_and_whole() {
		let folder = Path::new(env!("CARGO_MANIFEST_DIR")).join("tables");
		let files = fs::read_dir(folder)
			.unwrap()
			.map(|file| file.unwrap().file_name().into_string().unwrap())
			.collect::<BTreeSet<_>>();
		let compiled = TABLES.iter().map(|(version, _)| format!("{version}.tsv")).collect::<BTreeSet<_>>();
		assert_eq!(files, compiled);

		assert!(Table::all().is_sorted_by_key(|table| Table::numbers(table.version)));
		for table in Table::all() {
			assert!(Table::numbers(table.version).is_some(), "{}", table.version);
			assert!(!table.functions.is_empty() && !table.operators.is_empty(), "{}", table.version);
			let names = table.functions.iter().map(|function| function.name).collect::<HashSet<_>>();
			assert_eq!(names.len(), table.functions.len(), "{}", table.version);
		}
	}

	#[test]
	fn all_test_every_kind_name_in_the_files_is_known() {
		let known = Kind::ALL.map(Kind::name);
		for (version, text) in TABLES {
			for line in text.lines().filter(|line| line.starts_with("argument\t")) {
				let kinds = line.split('\t').next_back().unwrap();
				assert!(kinds == "-" || kinds.split(' ').all(|kind| known.contains(&kind)), "{version}: {line}");
			}
		}
	}

	#[test]
	fn for_jj_test_newer_older_and_odd_versions() {
		let exact = Table::for_jj("0.48.0").unwrap();
		assert!(exact.exact);
		assert_eq!(exact.table.version, "0.48.0");

		let newest = Table::all().last().unwrap();
		for version in ["999.0.0", "999.0.0-1a2b3c"] {
			let newer = Table::for_jj(version).unwrap();
			assert!(!newer.exact);
			assert_eq!(newer.table.version, newest.version);
		}

		let built = Table::for_jj("0.48.0-1a2b3c").unwrap();
		assert!(!built.exact);
		assert_eq!(built.table.version, "0.48.0");

		for version in ["0.0.1", "", "jj", "0.48", "0.48.0.1", "0.x.0"] {
			assert!(Table::for_jj(version).is_none(), "{version}");
		}
	}

	#[test]
	fn function_test_arguments_of_all_forms() {
		let remote_bookmarks = table().function("remote_bookmarks").unwrap();
		assert_eq!(remote_bookmarks.signature, "remote_bookmarks([name_pattern], [[remote=]remote_pattern])");
		assert_eq!(remote_bookmarks.description, "All remote bookmarks targets across all remotes.");
		assert_eq!(
			remote_bookmarks.arguments,
			[
				Argument { name: "name_pattern", label: None, optional: true, repeated: false, kinds: vec![Kind::Bookmark] },
				Argument {
					name: "remote_pattern",
					label: Some("remote"),
					optional: true,
					repeated: false,
					kinds: vec![Kind::Remote],
				},
			]
		);
		let coalesce = &table().function("coalesce").unwrap().arguments;
		assert_eq!(coalesce.len(), 1);
		assert!(coalesce[0].repeated && !coalesce[0].optional);
		assert!(!table().function("parents").unwrap().arguments[0].optional);
		assert!(table().function("all").unwrap().arguments.is_empty());
		assert!(table().function("trunk").unwrap().alias && !remote_bookmarks.alias);
		assert!(table().function("nosuch").is_none());
	}

	#[test]
	fn function_test_kinds_of_0_48_0() {
		assert_eq!(kinds("heads"), [[Kind::Revset]]);
		assert_eq!(kinds("parents"), [[Kind::Revset], [Kind::Number]]);
		assert_eq!(kinds("exactly"), [[Kind::Revset], [Kind::Number]]);
		assert_eq!(kinds("reachable"), [[Kind::Revset], [Kind::Revset]]);
		assert_eq!(kinds("at_operation"), [[Kind::Operation], [Kind::Revset]]);
		assert_eq!(kinds("tags"), [[Kind::Tag]]);
		assert_eq!(kinds("untracked_remote_tags"), [[Kind::Tag], [Kind::Remote]]);
		assert_eq!(kinds("change_id"), [[Kind::ChangeId]]);
		assert_eq!(kinds("commit_id"), [[Kind::CommitId]]);
		assert_eq!(kinds("author"), [[Kind::AuthorName, Kind::AuthorEmail]]);
		assert_eq!(kinds("committer_email"), [[Kind::CommitterEmail]]);
		assert_eq!(kinds("author_date"), [[Kind::Date]]);
		assert_eq!(kinds("diff_lines"), [[Kind::Content], [Kind::File]]);
	}

	#[test]
	fn operators_test_forms_in_the_order_of_the_help() {
		let forms = table().operators.iter().map(|operator| operator.form).collect::<Vec<_>>();
		assert_eq!(
			forms,
			[
				"f(x)", "x-", "x+", "p:x", "x::", "x..", "::x", "..x", "x::y", "x..y", "::", "..", "~x", "x & y", "x ~ y",
				"x | y"
			]
		);
		assert_eq!(table().operators[1].description, "Parents of `x`, can be empty.");
	}
}
