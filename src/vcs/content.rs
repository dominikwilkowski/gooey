use {
	super::FileDiff,
	std::path::{Path, PathBuf},
};

/// what stands under a name in a commit or in the working copy
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Content {
	File(Vec<u8>),
	/// the path that a link points to, which is never followed
	Link(Vec<u8>),
	/// the commit of another repository
	Submodule(String),
	TooLarge,
}

/// where one version of a changed file is
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Version {
	/// in git under this hash
	Stored(String),
	/// in the working tree, with the hash that it had when git looked at it last, and none where git never does
	OnDisk { path: PathBuf, hash: Option<String> },
}

/// what a diff compares, where one side is missing for a file that is new or deleted
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Versions {
	pub old: Option<Version>,
	pub new: Option<Version>,
}

/// one version of a file as it was read
#[derive(Debug, PartialEq, Eq)]
pub enum VersionContent {
	Bytes(Vec<u8>),
	/// more bytes than were asked for at most, of which none was read
	TooLarge(u64),
}

impl Versions {
	/// both versions as git has them, and nothing where the content is the same or the file is in conflict
	pub fn stored(diff: &FileDiff) -> Option<Self> {
		let blobs = diff.blobs.clone()?;
		Some(Self { old: blobs.old.map(Version::Stored), new: blobs.new.map(Version::Stored) })
	}

	/// the versions of a change that is not staged, whose new one git does not have
	pub fn unstaged(diff: &FileDiff, path: &Path) -> Option<Self> {
		let on_disk = |hash| Version::OnDisk { path: path.to_path_buf(), hash };
		match (diff.blobs.clone(), &diff.new_path) {
			(Some(blobs), _) => {
				Some(Self { old: blobs.old.map(Version::Stored), new: blobs.new.map(|hash| on_disk(Some(hash))) })
			}
			// a file that git doesn't track has no names in its diff
			(None, None) => Some(Self { old: None, new: Some(on_disk(None)) }),
			(None, Some(_)) => None,
		}
	}

	/// whether versions that are equal to these hold the same bytes
	pub fn are_certain(&self) -> bool {
		!matches!(self.new, Some(Version::OnDisk { hash: None, .. }))
	}
}
