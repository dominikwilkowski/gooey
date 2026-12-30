use {
	super::Runner,
	std::{
		fs::{self, OpenOptions},
		hash::{DefaultHasher, Hash, Hasher},
		io::Write,
		os::unix::fs::OpenOptionsExt,
		path::{Path, PathBuf},
		time::Duration,
	},
};

/// what the app keeps between two runs although it can be fetched again
#[derive(Clone, Copy)]
pub(crate) enum Cached {
	Avatars,
	/// what github says about the signatures of commits
	Signatures,
}

impl Cached {
	const DAY: Duration = Duration::from_secs(24 * 60 * 60);

	fn folder(self) -> &'static str {
		match self {
			Self::Avatars => "avatars",
			Self::Signatures => "signatures",
		}
	}

	/// how long one holds at most, and after that it leaves the disk
	pub(crate) fn lasts(self) -> Duration {
		match self {
			// nobody asks for a picture that is missing in that time either
			Self::Avatars => 30 * Self::DAY,
			// github never takes back a yes, so a year only keeps the cache from growing for good
			Self::Signatures => 365 * Self::DAY,
		}
	}
}

impl Runner {
	/// where one kind of what can be fetched again is kept
	fn cache(&self, kind: Cached) -> Option<PathBuf> {
		Some(self.home()?.join("Library/Caches/Gooey").join(kind.folder()))
	}

	/// the file for one of them, by what it is about
	pub(crate) fn cached(&self, kind: Cached, about: impl Hash) -> Option<PathBuf> {
		// another version of rust can come to other names, and then it is only fetched again
		let mut hasher = DefaultHasher::new();
		about.hash(&mut hasher);
		Some(self.cache(kind)?.join(format!("{:016x}", hasher.finish())))
	}

	/// whether a file was written so recently that it still holds
	pub(crate) fn is_fresh(file: &Path, lasts: Duration) -> bool {
		let written = fs::metadata(file).and_then(|about| about.modified());
		let age = written.ok().and_then(|written| written.elapsed().ok());
		age.is_some_and(|age| age < lasts)
	}

	/// removes what is too old to be used again, and what a crash left of a file
	pub(super) fn clear_caches(&self) {
		for kind in [Cached::Avatars, Cached::Signatures] {
			let files = self.cache(kind).and_then(|folder| fs::read_dir(folder).ok());
			for file in files.into_iter().flatten().flatten() {
				let file = file.path();
				if file.extension().is_some() || !Self::is_fresh(&file, kind.lasts()) {
					fs::remove_file(file).ok();
				}
			}
		}
	}

	/// what can't be kept is only fetched again after the next start
	/// a file gets its name once it is whole, because half of one would be used for as long as a whole one
	pub(crate) fn keep(file: &Path, content: &[u8]) {
		let half = file.with_extension("half");
		// a link of this name would lead the content into another file, so nothing that is there already is written to
		fs::remove_file(&half).ok();
		let kept = file
			.parent()
			.map_or(Ok(()), fs::create_dir_all)
			.and_then(|()| {
				let mut new = OpenOptions::new();
				new.write(true).create_new(true).mode(0o600).open(&half)
			})
			.and_then(|mut half| half.write_all(content))
			.and_then(|()| fs::rename(&half, file));
		kept.ok();
	}
}

#[cfg(test)]
mod tests {
	use {
		crate::sandbox::Sandbox,
		std::{fs, os::unix::fs::symlink},
	};

	const ADDRESS: &str = "https://a.example/u/1?s=80";

	#[test]
	fn clear_caches_test_half_a_picture_goes_and_a_picture_that_still_lasts_stays() {
		let sandbox = Sandbox::new();
		// with no folder there it is no trouble
		sandbox.runner().clear_caches();
		sandbox.set_avatars("printf PIXELS > \"$2\"");
		assert!(sandbox.avatar(ADDRESS).is_some());
		let kept = sandbox.kept_avatars();
		fs::write(kept[0].with_extension("half"), "PIX").expect("written");
		sandbox.runner().clear_caches();
		assert_eq!(sandbox.kept_avatars(), kept);
		assert!(sandbox.avatar(ADDRESS).is_some());
		assert_eq!(sandbox.asked(), [ADDRESS]);
	}

	#[test]
	fn keep_test_link_in_the_cache_leads_no_picture_into_another_file() {
		let sandbox = Sandbox::new();
		sandbox.set_avatars("printf PIXELS > \"$2\"");
		assert!(sandbox.avatar(ADDRESS).is_some());
		let kept = sandbox.kept_avatars().remove(0);
		fs::remove_file(&kept).expect("removed");
		let mine = sandbox.root().join("mine");
		fs::write(&mine, "my work").expect("written");
		symlink(&mine, kept.with_extension("half")).expect("a link");
		sandbox.avatar(ADDRESS);
		assert_eq!(fs::read_to_string(&mine).expect("read"), "my work");
	}
}
