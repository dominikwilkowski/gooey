use {
	super::Field,
	serde::{Deserialize, Serialize},
	std::collections::BTreeMap,
};

/// what the index holds for one path at one stage, where stages above zero are the sides of a conflict
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct IndexEntry {
	/// the file mode as git writes it, such as 100644 for a file and 120000 for a link
	pub mode: String,
	pub blob: String,
	pub stage: u8,
}

/// everything the index holds for one path, which is nothing for a path git doesn't know
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct IndexPath {
	/// the path as bytes, because a file name need not be valid text
	pub path: Vec<u8>,
	pub entries: Vec<IndexEntry>,
}

/// one path whose index entries differ from the commit that is checked out, which is what "staged" means
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct StagedPath {
	/// the path as the index spells it, which need not be how a folder on this disk spells it
	pub path: Vec<u8>,
	/// what the commit holds at the path: nothing for a new file, and not known for a file in conflict
	pub committed: Option<IndexEntry>,
	/// what the index holds: nothing for a staged deletion, several entries for a file in conflict
	pub entries: Vec<IndexEntry>,
}

impl StagedPath {
	/// compares the index with a commit, every path for itself, so a renamed file is one path gone and one new
	/// a repository can tell git to pass over a submodule, which must not hide that something is staged for it
	pub const LIST: [&'static str; 7] =
		["diff-index", "--cached", "--raw", "-z", "--no-renames", "--no-abbrev", "--ignore-submodules=none"];
	pub const CONFLICTS: [&'static str; 3] = ["ls-files", "--unmerged", "-z"];

	/// reads what the two commands above printed, into paths in the order of their names
	pub fn parse(changed: &[u8], conflicts: &[u8]) -> Option<Vec<Self>> {
		let mut staged = BTreeMap::new();
		let mut records = changed.split(|byte| *byte == 0);
		while let Some(record) = records.next().filter(|record| !record.is_empty()) {
			let path = records.next().filter(|path| !path.is_empty())?;
			let fields = record.strip_prefix(b":")?.split(|byte| *byte == b' ').collect::<Vec<_>>();
			let [old_mode, new_mode, old_hash, new_hash, _status] = fields[..] else {
				return None;
			};
			// a mode of zeros stands for "nothing there"
			let side = |mode: &[u8], hash: &[u8]| {
				let entry = IndexEntry { mode: Field::mode(mode)?, blob: Field::hash(hash)?, stage: 0 };
				Some(Some(entry).filter(|entry| entry.mode != "000000"))
			};
			let (committed, entry) = (side(old_mode, old_hash)?, side(new_mode, new_hash)?);
			staged.insert(path.to_vec(), Self { path: path.to_vec(), committed, entries: Vec::from_iter(entry) });
		}
		// for a file in conflict the comparison has no entries, and the index has up to three
		for conflict in IndexPath::parse(conflicts)? {
			let path = Self { path: conflict.path.clone(), committed: None, entries: conflict.entries };
			staged.insert(conflict.path, path);
		}
		Some(staged.into_values().collect())
	}
}

impl IndexEntry {
	/// the mode of a link, whose blob is the path it points to
	pub const LINK: &'static str = "120000";
	/// the mode of a submodule, whose hash names a commit in another repository
	pub const SUBMODULE: &'static str = "160000";
}

impl IndexPath {
	/// everything the index holds, where a submodule shows by its mode
	pub const LIST: [&'static str; 3] = ["ls-files", "--stage", "-z"];
	pub const WRITE: [&'static str; 3] = ["update-index", "-z", "--index-info"];

	/// reads what `git ls-files --stage -z` or `--unmerged -z` printed: every path with all of its entries
	pub fn parse(output: &[u8]) -> Option<Vec<Self>> {
		let mut paths = Vec::<Self>::new();
		for record in output.split(|byte| *byte == 0).filter(|record| !record.is_empty()) {
			let (entry, path) = Field::split_once(record, b"\t")?;
			let fields = entry.split(|byte| *byte == b' ').collect::<Vec<_>>();
			let [mode, blob, stage] = fields[..] else {
				return None;
			};
			let stage = u8::try_from(Field::number(stage)?).ok().filter(|stage| *stage <= 3)?;
			let entry = IndexEntry { mode: Field::mode(mode)?, blob: Field::hash(blob)?, stage };
			// git prints the stages of one path one after the other
			match paths.last_mut() {
				Some(last) if last.path == path => last.entries.push(entry),
				_ => paths.push(Self { path: path.to_vec(), entries: vec![entry] }),
			}
		}
		Some(paths)
	}

	/// the lines that make `git update-index -z --index-info` give some paths exactly their entries, where a path
	/// without entries leaves the index
	/// every removal comes first, because a file can't be put where a folder of that name still has entries
	pub fn replace(wanted: &[Self], hash_length: usize) -> Vec<u8> {
		let mut lines = Vec::new();
		// a mode of zero removes every stage of a path
		for path in wanted {
			lines.extend_from_slice(format!("0 {}\t", "0".repeat(hash_length)).as_bytes());
			lines.extend_from_slice(&path.path);
			lines.push(0);
		}
		for (path, entry) in wanted.iter().flat_map(|path| path.entries.iter().map(move |entry| (path, entry))) {
			lines.extend_from_slice(format!("{} {} {}\t", entry.mode, entry.blob, entry.stage).as_bytes());
			lines.extend_from_slice(&path.path);
			lines.push(0);
		}
		lines
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{IndexEntry, IndexPath, StagedPath},
		crate::{
			command::{Effect, Invocation},
			sandbox::{Random, Sandbox},
		},
		std::{ffi::OsStr, fs, os::unix::ffi::OsStrExt, path::Path},
	};

	impl IndexPath {
		fn path(&self) -> &Path {
			Path::new(OsStr::from_bytes(&self.path))
		}
	}

	impl Sandbox {
		/// what the index holds at exactly the asked paths, where a path without entries has none
		fn index(&self, folder: &Path, paths: &[&Path]) -> Vec<IndexPath> {
			let listed = self.listed(folder, paths);
			let asked = paths.iter().map(|path| {
				let path = path.as_os_str().as_bytes().to_vec();
				let found = listed.iter().find(|listed| listed.path == path).cloned();
				found.unwrap_or(IndexPath { path, entries: Vec::new() })
			});
			asked.collect()
		}

		fn listed(&self, folder: &Path, paths: &[&Path]) -> Vec<IndexPath> {
			let list = Invocation::git(Effect::Reads, folder, &IndexPath::LIST).paths(paths);
			IndexPath::parse(&self.run(list).output).expect("readable index entries")
		}

		fn write_index(&self, folder: &Path, path: &IndexPath, hash_length: usize) {
			let lines = IndexPath::replace(std::slice::from_ref(path), hash_length);
			let written = self.run(Invocation::git(Effect::Writes, folder, &IndexPath::WRITE).input(lines));
			assert!(written.succeeded(), "{}", String::from_utf8_lossy(&written.errors));
		}
	}

	#[test]
	fn parse_test_tracked_untracked_and_oddly_named_paths() {
		let sandbox = Sandbox::new();
		let repository = sandbox.repository("index");
		let names = ["plain", "with space", "-dash", "tab\there", "line\nbreak", "ünï cödé", "sub/dir/file"];
		fs::create_dir_all(repository.join("sub/dir")).expect("folders");
		for name in names {
			fs::write(repository.join(name), name).expect("write");
		}
		sandbox.git(&repository, &["add", "--all"]);
		fs::write(repository.join("untracked"), "new").expect("write");
		let asked = names.iter().chain(&["untracked", "missing"]).map(Path::new).collect::<Vec<_>>();
		let index = sandbox.index(&repository, &asked);
		assert_eq!(index.iter().map(IndexPath::path).collect::<Vec<_>>(), asked);
		for path in &index[..names.len()] {
			let blob = sandbox.run(Invocation::git(Effect::Reads, &repository, &["hash-object"]).paths([path.path()])).output;
			let expected = IndexEntry {
				mode: String::from("100644"),
				blob: String::from_utf8_lossy(&blob).trim_end().to_owned(),
				stage: 0,
			};
			assert_eq!(path.entries, [expected], "{:?}", path.path());
		}
		assert!(index[names.len()..].iter().all(|path| path.entries.is_empty()));
	}

	#[test]
	fn parse_test_conflict_stages_modes_and_links() {
		let sandbox = Sandbox::new();
		let repository = sandbox.repository("stages");
		sandbox.commit(&repository, "file", "base\n");
		sandbox.git(&repository, &["switch", "--quiet", "--create", "other"]);
		sandbox.commit(&repository, "file", "theirs\n");
		sandbox.git(&repository, &["switch", "--quiet", "main"]);
		sandbox.commit(&repository, "file", "ours\n");
		sandbox.run(Invocation::git(Effect::Writes, &repository, &["merge", "other"]));
		std::os::unix::fs::symlink("file", repository.join("link")).expect("symlink");
		fs::write(repository.join("tool"), "#!/bin/sh\n").expect("write");
		fs::set_permissions(repository.join("tool"), std::os::unix::fs::PermissionsExt::from_mode(0o755)).expect("chmod");
		sandbox.git(&repository, &["add", "link", "tool"]);
		let index = sandbox.index(&repository, &[Path::new("file"), Path::new("link"), Path::new("tool")]);
		assert_eq!(index[0].entries.iter().map(|entry| entry.stage).collect::<Vec<_>>(), [1, 2, 3]);
		assert_eq!((index[1].entries[0].mode.as_str(), index[2].entries[0].mode.as_str()), ("120000", "100755"));
	}

	#[test]
	fn write_test_entries_come_back_exactly_including_a_conflict_and_a_removal() {
		for format in ["sha1", "sha256"] {
			let sandbox = Sandbox::new();
			let repository = sandbox.root().join(format);
			fs::create_dir(&repository).expect("folder");
			let object_format = if format == "sha1" { "--object-format=sha1" } else { "--object-format=sha256" };
			sandbox.git(&repository, &["init", "--quiet", "--initial-branch=main", object_format]);
			sandbox.commit(&repository, "file", "base\n");
			sandbox.git(&repository, &["switch", "--quiet", "--create", "other"]);
			sandbox.commit(&repository, "file", "theirs\n");
			sandbox.git(&repository, &["switch", "--quiet", "main"]);
			sandbox.commit(&repository, "file", "ours\n");
			sandbox.run(Invocation::git(Effect::Writes, &repository, &["merge", "other"]));
			let file = [Path::new("file")];
			let conflict = sandbox.index(&repository, &file).remove(0);
			let hash_length = conflict.entries[0].blob.len();
			assert_eq!((conflict.entries.len(), hash_length), (3, if format == "sha1" { 40 } else { 64 }));

			// resolving the conflict and putting it back is what undoing a stage of this file has to do
			sandbox.git(&repository, &["add", "file"]);
			let resolved = sandbox.index(&repository, &file).remove(0);
			assert_eq!(resolved.entries.len(), 1);
			sandbox.write_index(&repository, &conflict, hash_length);
			assert_eq!(sandbox.index(&repository, &file), std::slice::from_ref(&conflict));
			sandbox.write_index(&repository, &resolved, hash_length);
			assert_eq!(sandbox.index(&repository, &file), [resolved]);

			let removed = IndexPath { path: conflict.path.clone(), entries: Vec::new() };
			sandbox.write_index(&repository, &removed, hash_length);
			assert_eq!(sandbox.index(&repository, &file), [removed]);
		}
	}

	#[test]
	fn write_test_name_that_is_not_valid_text_or_looks_like_another_record() {
		let sandbox = Sandbox::new();
		let repository = sandbox.repository("names");
		sandbox.commit(&repository, "file", "content\n");
		let entry = sandbox.index(&repository, &[Path::new("file")]).remove(0).entries;
		let hash_length = entry[0].blob.len();
		for name in [&b"caf\xE9 \xFF\xFE"[..], b"line\nbreak", b"tab\tname", b"100644 abc 0\tfake", b"-dash", b" space "] {
			let path = IndexPath { path: name.to_vec(), entries: entry.clone() };
			sandbox.write_index(&repository, &path, hash_length);
			assert_eq!(sandbox.index(&repository, &[path.path()]), [path]);
		}
	}

	#[test]
	fn parse_test_folder_that_took_the_name_of_a_deleted_file_is_listed_with_what_is_in_it() {
		let sandbox = Sandbox::new();
		let repository = sandbox.repository("replaced");
		sandbox.commit(&repository, "name", "old content\n");
		fs::remove_file(repository.join("name")).expect("remove");
		fs::create_dir(repository.join("name")).expect("folder");
		fs::write(repository.join("name/inside"), "something else\n").expect("write");
		sandbox.git(&repository, &["add", "--all"]);
		// asked about the deleted file, git answers with the file inside the folder of that name,
		// and a change of the path replaces that file, so it has to be known
		let listed = sandbox.listed(&repository, &[Path::new("name")]);
		assert_eq!(listed.iter().map(|path| &path.path[..]).collect::<Vec<_>>(), [b"name/inside"]);
		assert_eq!(listed[0].entries.len(), 1);
	}

	#[test]
	fn replace_test_file_goes_back_where_a_folder_of_its_name_has_entries() {
		let sandbox = Sandbox::new();
		let repository = sandbox.repository("back");
		sandbox.commit(&repository, "name", "old content\n");
		let file = sandbox.listed(&repository, &[Path::new("name")]);
		fs::remove_file(repository.join("name")).expect("remove");
		fs::create_dir(repository.join("name")).expect("folder");
		fs::write(repository.join("name/inside"), "something else\n").expect("write");
		sandbox.git(&repository, &["add", "--all"]);
		let folder = sandbox.listed(&repository, &[Path::new("name")]);
		let hash_length = file[0].entries[0].blob.len();
		for (gone, wanted) in [(&folder, &file), (&file, &folder), (&folder, &file)] {
			// what leaves the index is named without entries, next to what comes in its place
			let leaving = gone.iter().map(|path| IndexPath { path: path.path.clone(), entries: Vec::new() });
			let all = leaving.chain(wanted.iter().cloned()).collect::<Vec<_>>();
			let lines = IndexPath::replace(&all, hash_length);
			let written = sandbox.run(Invocation::git(Effect::Writes, &repository, &IndexPath::WRITE).input(lines));
			assert!(written.succeeded(), "{}", String::from_utf8_lossy(&written.errors));
			assert_eq!(&sandbox.listed(&repository, &[Path::new("name")]), wanted);
		}
	}

	#[test]
	fn parse_test_everything_staged_is_listed_under_the_name_the_index_has() {
		let sandbox = Sandbox::new();
		let repository = sandbox.repository("staged");
		for name in ["kept", "changed", "gone", "old name", "tool", "mine"] {
			fs::write(repository.join(name), format!("{name}\nlong enough to be found again\n")).expect("write");
		}
		sandbox.git(&repository, &["add", "--all"]);
		sandbox.git(&repository, &["commit", "--quiet", "--message=start"]);
		sandbox.git(&repository, &["checkout", "--quiet", "-b", "other"]);
		sandbox.commit(&repository, "mine", "theirs\n");
		sandbox.git(&repository, &["checkout", "--quiet", "main"]);
		sandbox.commit(&repository, "mine", "ours\n");
		assert!(!sandbox.run(Invocation::git(Effect::Writes, &repository, &["merge", "other"])).succeeded());
		fs::write(repository.join("changed"), "2\n").expect("write");
		fs::remove_file(repository.join("gone")).expect("remove");
		fs::rename(repository.join("old name"), repository.join("new name")).expect("rename");
		fs::write(repository.join("line\nbreak \u{e9}"), "new\n").expect("write");
		for name in ["changed", "gone", "old name", "new name", "line\nbreak \u{e9}"] {
			let add = Invocation::git(Effect::Writes, &repository, &["add"]).paths([name]);
			assert!(sandbox.run(add).succeeded());
		}
		sandbox.git(&repository, &["update-index", "--chmod=+x", "tool"]);
		let head = sandbox.text(&repository, &["rev-parse", "HEAD"]);
		let list = Invocation::git(Effect::Reads, &repository, &StagedPath::LIST).operand(&head).expect("a name");
		let conflicts = Invocation::git(Effect::Reads, &repository, &StagedPath::CONFLICTS);
		let staged = StagedPath::parse(&sandbox.run(list).output, &sandbox.run(conflicts).output).expect("readable");
		let shape = |path: &StagedPath| {
			let modes = path.entries.iter().map(|entry| (entry.mode.clone(), entry.stage)).collect::<Vec<_>>();
			(String::from_utf8_lossy(&path.path).into_owned(), path.committed.is_some(), modes)
		};
		let expected = [
			(String::from("changed"), true, vec![(String::from("100644"), 0)]),
			(String::from("gone"), true, Vec::new()),
			(String::from("line\nbreak \u{e9}"), false, vec![(String::from("100644"), 0)]),
			(
				String::from("mine"),
				false,
				vec![1, 2, 3].into_iter().map(|stage| (String::from("100644"), stage)).collect::<Vec<_>>(),
			),
			(String::from("new name"), false, vec![(String::from("100644"), 0)]),
			(String::from("old name"), true, Vec::new()),
			(String::from("tool"), true, vec![(String::from("100755"), 0)]),
		];
		assert_eq!(staged.iter().map(shape).collect::<Vec<_>>(), expected);
		let changed = staged.iter().find(|path| path.path == b"changed").expect("listed");
		assert_eq!(sandbox.text(&repository, &["rev-parse", ":changed"]), changed.entries[0].blob);
		assert_eq!(changed.committed.as_ref().map(|entry| entry.blob.len()), Some(head.len()));
	}

	#[test]
	fn parse_test_damaged_list_of_staged_paths_is_refused() {
		let good = b":100644 100644 abc123 def456 M\0file\0";
		assert!(StagedPath::parse(good, b"").is_some());
		let damaged: [&[u8]; 6] = [
			b"100644 100644 abc123 def456 M\0file\0",
			b":100644 100644 abc123 def456 M\0",
			b":100644 100644 abc123 def456\0file\0",
			b":1006 100644 abc123 def456 M\0file\0",
			b":100644 100644 nothex def456 M\0file\0",
			b":100644 100644 abc123 def456 M extra\0file\0",
		];
		for output in damaged {
			assert_eq!(StagedPath::parse(output, b""), None, "{:?}", String::from_utf8_lossy(output));
		}
		assert_eq!(StagedPath::parse(good, b"100644 abc123 7\tfile\0"), None);
	}

	#[test]
	fn parse_test_malformed_and_random_output_never_panics() {
		for output in [
			&b"100644 abc123 0 file\0"[..],
			b"100644 abc123\tfile\0",
			b"100644 abc123 4\tfile\0",
			b"100644 abc123 x\tfile\0",
			b"1006 abc123 0\tfile\0",
			b"100644 nothex 0\tfile\0",
			b"100644 abc123 0 extra\tfile\0",
		] {
			assert_eq!(IndexPath::parse(output), None, "{:?}", String::from_utf8_lossy(output));
		}
		let records: [&[u8]; 2] = [b"100644 abc123 1\tfile", b"100644 def456 2\tfile"];
		let real = &records.join(&0)[..];
		assert!(IndexPath::parse(real).is_some());
		let mut random = Random(31);
		for _ in 0..5000 {
			let mut damaged = real.to_vec();
			let position = random.next() as usize % damaged.len();
			damaged[position] = random.next() as u8;
			IndexPath::parse(&damaged);
			let length = random.next() as usize % 60;
			IndexPath::parse(&random.bytes(b"1006440123 abcdef\t\0file", length));
		}
	}
}
