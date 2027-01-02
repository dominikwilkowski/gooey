use super::{Body, Field, FileDiff, LineKind};

/// how many lines were added and how many removed
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LineCounts {
	pub added: usize,
	pub removed: usize,
}

impl LineCounts {
	pub const SQUARES: usize = 5;

	/// nothing where one of the files is too large to show, because its lines were not counted
	pub fn of(files: &[FileDiff]) -> Option<Self> {
		if files.iter().any(|file| file.body == Body::TooLarge) {
			return None;
		}
		let hunks = files.iter().filter_map(|file| match &file.body {
			Body::Text(hunks) => Some(hunks),
			Body::Binary | Body::Conflict(_) | Body::TooLarge => None,
		});
		let lines = hunks.flatten().flat_map(|hunk| &hunk.lines);
		Some(lines.fold(Self::default(), |counts, line| match line.kind {
			LineKind::Added => Self { added: counts.added + 1, ..counts },
			LineKind::Removed => Self { removed: counts.removed + 1, ..counts },
			_ => counts,
		}))
	}

	/// reads what git prints for `--numstat`: both counts and the name of a file in each line
	pub(crate) fn parse(output: &[u8]) -> Option<Self> {
		let mut counts = Self::default();
		// a name with the end of a line in it is always quoted
		for file in output.split(|byte| *byte == b'\n').filter(|line| !line.is_empty()) {
			let mut fields = file.splitn(3, |byte| *byte == b'\t');
			// a file without lines has a dash in place of each
			let mut count = || fields.next().and_then(|count| if count == b"-" { Some(0) } else { Field::number(count) });
			counts.added += count()?;
			counts.removed += count()?;
			fields.next()?;
		}
		Some(counts)
	}

	/// how many of the squares are for added lines and how many for removed ones, where the rest stay empty
	/// a few lines have a square each, and more of them share all squares, of which each kind has at least one
	pub fn squares(self) -> [usize; 2] {
		let all = self.added + self.removed;
		if all <= Self::SQUARES {
			return [self.added, self.removed];
		}
		let fewest = usize::from(self.added > 0);
		let most = Self::SQUARES - usize::from(self.removed > 0);
		let added = (self.added * Self::SQUARES + all / 2) / all;
		let added = added.clamp(fewest, most);
		[added, Self::SQUARES - added]
	}
}

#[cfg(test)]
mod tests {
	use {
		super::LineCounts,
		crate::{
			command::{Effect, Invocation},
			git::Side,
			sandbox::Sandbox,
		},
		std::{ffi::OsStr, fs},
	};

	#[test]
	fn working_lines_test_as_many_as_the_diffs_have_in_both_tools() {
		let sandbox = Sandbox::new();
		let before = [("file", &b"1\n2\n3\n"[..]), ("moved", b"a\nb\nc\nd\n"), ("gone", b"1\n2\n"), ("image", b"\0\x01")];
		let folder = sandbox.committed("lines", &before);
		let change = || {
			fs::write(folder.join("file"), "1\nnew\n3\nlast").expect("written");
			fs::rename(folder.join("moved"), folder.join("odd\tname\nhere")).expect("renamed");
			fs::remove_file(folder.join("gone")).expect("removed");
			fs::write(folder.join("image"), b"\0\x02\n\n").expect("written");
		};
		change();
		let repository = sandbox.open(&folder);
		assert_eq!(smol::block_on(repository.staged_lines()), Ok(LineCounts::default()));
		sandbox.git(&folder, &["add", "--all"]);
		// what isn't staged is no part of the next commit
		fs::write(folder.join("file"), "1\n2\n3\n4\n5\n6\n").expect("written");
		let staged = smol::block_on(repository.staged_lines()).expect("counts");
		assert_eq!(staged, LineCounts { added: 2, removed: 3 });
		let diff = smol::block_on(repository.diff(Side::Staged, &[])).expect("a diff");
		assert_eq!(LineCounts::of(&diff), Some(staged));
		sandbox.git(&folder, &["reset", "--quiet", "--hard"]);
		sandbox.jj(&folder, &["git", "init", "--colocate"]);
		change();
		sandbox.jj(&folder, &["status"]);
		let repository = sandbox.open_jj(&folder);
		let changed = smol::block_on(repository.changed_lines()).expect("counts");
		assert_eq!(changed, staged);
		let current = sandbox.jj_id(&folder, "@");
		let diff = smol::block_on(repository.changes_of(OsStr::new(&current), &[])).expect("a diff");
		assert_eq!(LineCounts::of(&diff), Some(changed));
	}

	#[test]
	fn staged_lines_test_file_in_conflict_counts_for_nothing_beside_what_is_staged() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("conflict", &[("file", b"1\n")]);
		sandbox.git(&folder, &["branch", "topic"]);
		sandbox.commit(&folder, "file", "ours\n");
		sandbox.git(&folder, &["switch", "--quiet", "topic"]);
		sandbox.commit(&folder, "file", "theirs\n");
		sandbox.commit(&folder, "clean", "1\n2\n");
		// it ends with an error because of the conflict
		sandbox.run(Invocation::git(Effect::Writes, &folder, &["merge", "main"]));
		let staged = || smol::block_on(sandbox.open(&folder).staged_lines());
		assert_eq!(staged(), Ok(LineCounts::default()));
		fs::write(folder.join("new"), "1\n2\n3\n").expect("written");
		sandbox.git(&folder, &["add", "new"]);
		assert_eq!(staged(), Ok(LineCounts { added: 3, removed: 0 }));
	}

	#[test]
	fn squares_test_few_lines_have_one_each_and_no_kind_ever_vanishes() {
		let cases = [
			([0, 0], [0, 0]),
			([2, 0], [2, 0]),
			([1, 4], [1, 4]),
			([10, 0], [5, 0]),
			([0, 6], [0, 5]),
			([111, 27], [4, 1]),
			([8, 52], [1, 4]),
			([1, 9_999], [1, 4]),
			([9_999, 1], [4, 1]),
		];
		for ([added, removed], expected) in cases {
			assert_eq!(LineCounts { added, removed }.squares(), expected, "+{added} -{removed}");
		}
	}

	#[test]
	fn parse_test_files_without_lines_and_renamed_ones() {
		let output = b"2\t1\tfile\n-\t-\timage.png\n3\t0\t{old => new}/file\n0\t4\t\"tab\\tin it\"\n";
		assert_eq!(LineCounts::parse(output), Some(LineCounts { added: 5, removed: 5 }));
		assert_eq!(LineCounts::parse(b""), Some(LineCounts::default()));
		assert_eq!(LineCounts::parse(b"2\tfile\n"), None);
		assert_eq!(LineCounts::parse(b"2\t1\n"), None);
	}
}
