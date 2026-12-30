use {
	rustix::fs::{Access, access},
	serde::{Deserialize, Serialize},
	std::{
		ffi::OsStr,
		fmt::{self, Display, Formatter},
		fs,
		io::ErrorKind,
		path::{Component, Path, PathBuf},
	},
};

/// why nothing new can be made in a folder
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unusable {
	Missing,
	/// a file stands under the name
	NotAFolder,
	NotWritable,
	/// the system would not say what is there, as below a folder that is closed to me
	Unreadable(ErrorKind),
}

impl Display for Unusable {
	fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
		match self {
			Self::Missing => formatter.write_str("This folder doesn't exist"),
			Self::NotAFolder => formatter.write_str("This is a file, not a folder"),
			Self::NotWritable => formatter.write_str("This folder isn't writable"),
			Self::Unreadable(kind) => write!(formatter, "Couldn't access this folder: {kind}"),
		}
	}
}

impl std::error::Error for Unusable {}

/// a folder in the one spelling that the app keeps for it: from the top of the disk, without anything that
/// changes nothing, and in letters that the settings file can hold
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "PathBuf")]
pub struct Folder(PathBuf);

impl Folder {
	/// the folder that a path means as i wrote or picked it, where `~` and a path that doesn't start at the top
	/// of the disk start at my home
	/// nothing for a path that is empty, that has no top to start from, or that the settings file could not hold
	pub fn written(written: &Path, home: &Path) -> Option<Self> {
		if written.as_os_str().is_empty() {
			return None;
		}
		// only the sign by itself stands for my home, and the home of somebody else is never guessed
		let below_home = written.strip_prefix("~").unwrap_or(written);
		// going through the parts drops what changes nothing: a slash at the end, two in a row, a dot
		// two dots stay, because the folder before them can be a link that leads somewhere else
		let clean = home.join(below_home).components().collect::<PathBuf>();
		// the settings are saved as text, and one name that is none would keep all of them from being saved
		(clean.is_absolute() && clean.to_str().is_some()).then_some(Self(clean))
	}

	/// the folder of a name right inside this one, and nothing for a name that is not the name of one folder
	pub fn child(&self, name: &OsStr) -> Option<Self> {
		let mut parts = Path::new(name).components();
		let is_one_name = matches!(
			(parts.next(), parts.next()),
			(Some(Component::Normal(part)), None) if part == name
		);
		(is_one_name && name.to_str().is_some()).then(|| Self(self.0.join(name)))
	}

	/// where a path is once the folder that it is, or that it stands in, went from one place to another
	/// nothing for a path elsewhere, and nothing for one that leaves the folder again through two dots
	pub fn carried(path: &Path, from: &Path, to: &Path) -> Option<PathBuf> {
		let inside = path.strip_prefix(from).ok()?;
		if inside.components().any(|part| part == Component::ParentDir) {
			return None;
		}
		// joining nothing would leave a slash at the end of the new place
		Some(if inside.as_os_str().is_empty() { to.to_path_buf() } else { to.join(inside) })
	}

	/// the same for a folder of the list, which is spelled the way the list spells the two places
	pub fn carried_along(&self, from: &Self, to: &Self) -> Option<Self> {
		Self::carried(&self.0, &from.0, &to.0).map(Self)
	}

	/// whether new folders can be made in this one, and if not, why
	/// it only looks, so a folder that is missing stays missing
	pub fn usable(&self) -> Result<(), Unusable> {
		let metadata = fs::metadata(&self.0).map_err(|error| match error.kind() {
			// below a file there is nothing
			ErrorKind::NotFound | ErrorKind::NotADirectory => Unusable::Missing,
			kind => Unusable::Unreadable(kind),
		})?;
		if !metadata.is_dir() {
			return Err(Unusable::NotAFolder);
		}
		// the system is asked, because the mode of a folder says nothing about a disk that is read-only
		access(&self.0, Access::WRITE_OK | Access::EXEC_OK).map_err(|_| Unusable::NotWritable)
	}

	/// whether the folder is gone, which a repository in the list is marked with
	/// a folder that can't be looked at is not known to be gone
	pub fn is_missing(&self) -> bool {
		matches!(self.usable(), Err(Unusable::Missing | Unusable::NotAFolder))
	}
}

impl TryFrom<PathBuf> for Folder {
	type Error = &'static str;

	/// a folder as the settings file holds it, where a hand may have written it in another spelling
	/// one that doesn't start at the top of the disk is refused, because it would start wherever the app runs
	fn try_from(saved: PathBuf) -> Result<Self, Self::Error> {
		Self::written(&saved, Path::new("")).ok_or("not a folder from the top of the disk")
	}
}

impl Display for Folder {
	fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
		self.0.display().fmt(formatter)
	}
}

impl AsRef<Path> for Folder {
	fn as_ref(&self) -> &Path {
		&self.0
	}
}

#[cfg(test)]
impl Folder {
	/// for tests that already have the one spelling of a folder
	pub fn of(path: impl AsRef<Path>) -> Self {
		Self(path.as_ref().to_path_buf())
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{Folder, Unusable},
		crate::sandbox::Sandbox,
		std::{
			ffi::{OsStr, OsString},
			fs::{self, Permissions},
			io::ErrorKind,
			os::unix::{
				ffi::OsStrExt,
				fs::{PermissionsExt, symlink},
			},
			path::Path,
		},
	};

	impl Folder {
		/// the letters that are kept for a path as it was written
		/// two paths count as equal where only their slashes and dots differ, and the settings file and the
		/// screen would still show them as two
		fn letters(written: &str, home: &Path) -> String {
			let folder = Self::written(Path::new(written), home).expect("a folder");
			String::from(folder.0.to_str().expect("letters"))
		}
	}

	#[test]
	fn written_test_every_spelling_of_a_folder_is_the_same_folder() {
		let home = Path::new("/Users/me");
		for spelling in [
			"~/Code/my repos",
			"~/Code/my repos/",
			"~/Code/my repos///",
			"~//Code/./my repos",
			"Code/my repos",
			"Code/my repos/",
			"./Code/my repos/.",
			"/Users/me/Code/my repos",
			"/Users/me/Code/my repos/",
			"//Users/me/./Code//my repos/",
		] {
			assert_eq!(Folder::letters(spelling, home), "/Users/me/Code/my repos");
		}
		for spelling in ["~", "~/", "~/.", ".", "./", "/Users/me", "/Users/me/"] {
			assert_eq!(Folder::letters(spelling, home), "/Users/me");
		}
		// a home that is written with a slash at its end is the same home
		assert_eq!(Folder::letters("~/Code", Path::new("/Users/me/")), "/Users/me/Code");
	}

	#[test]
	fn written_test_names_that_only_look_special_are_kept_as_names() {
		let home = Path::new("/Users/me");
		for (spelling, folder) in [
			// the home of somebody else is not known, so this is a name like any other
			("~bob/Code", "/Users/me/~bob/Code"),
			("/Volumes/disk/~/Code", "/Volumes/disk/~/Code"),
			("Code/~", "/Users/me/Code/~"),
			// a folder before two dots can be a link, and then the folder above it is another one
			("/Volumes/link/../Code", "/Volumes/link/../Code"),
			("../shared", "/Users/me/../shared"),
			("/Volumes/disk/...", "/Volumes/disk/..."),
			(
				"/ leading and trailing /-rf/line\nfeed/\u{fc}n\u{ef} c\u{f6}d\u{e9}",
				"/ leading and trailing /-rf/line\nfeed/\u{fc}n\u{ef} c\u{f6}d\u{e9}",
			),
			("/", "/"),
		] {
			assert_eq!(Folder::letters(spelling, home), folder);
		}
	}

	#[test]
	fn written_test_nothing_becomes_a_folder_that_the_settings_could_not_keep() {
		let home = Path::new("/Users/me");
		let not_text = Path::new(OsStr::from_bytes(b"/Volumes/disk/\xff"));
		// an empty field is no folder, and above all not my home
		assert_eq!(Folder::written(Path::new(""), home), None);
		assert_eq!(Folder::written(not_text, home), None);
		assert_eq!(Folder::written(Path::new("~/Code"), not_text), None);
		// without a home there is no top to start from, and the folder the app happens to run in is none
		for no_home in ["", "home", "."] {
			assert_eq!(Folder::written(Path::new("Code"), Path::new(no_home)), None);
			assert_eq!(Folder::written(Path::new("~/Code"), Path::new(no_home)), None);
			assert_eq!(Folder::written(Path::new("/Code"), Path::new(no_home)), Some(Folder::of("/Code")));
		}
	}

	#[test]
	fn try_from_test_saved_folder_in_another_spelling_or_without_a_top_is_never_taken_as_it_stands() {
		let saved = |json: &str| serde_json::from_str::<Folder>(json).ok();
		let kept = Some(Folder::of("/Users/me/Code/my repos"));
		for spelling in
			[r#""/Users/me/Code/my repos""#, r#""/Users/me/Code/my repos/""#, r#""//Users/me/./Code//my repos/.""#]
		{
			assert_eq!(saved(spelling), kept, "{spelling}");
		}
		// my home is not known while a file is read, and the folder the app runs in is never the top
		for spelling in [
			r#""""#,
			r#""Code/my repos""#,
			r#""./Code/my repos""#,
			r#""~/Code/my repos""#,
			r#""~""#,
			"null",
			"7",
			r#"["/Users/me/Code/my repos"]"#,
		] {
			assert_eq!(saved(spelling), None, "{spelling}");
		}
		// and what is written into the file is the folder as plain text, which a file from before also holds
		let written = serde_json::to_string(&Folder::of("/Users/me/Code/my repos"));
		assert_eq!(written.expect("text"), r#""/Users/me/Code/my repos""#);
	}

	#[test]
	fn child_test_only_the_name_of_one_folder_right_inside() {
		let parent = Folder::of("/Users/me/Code");
		for name in ["project", "-rf", "--bare", "~", " ", "...", ".hidden", "line\nfeed", "\u{fc}n\u{ef} c\u{f6}d\u{e9}"] {
			assert_eq!(parent.child(OsStr::new(name)), Some(Folder::of(Path::new("/Users/me/Code").join(name))), "{name:?}");
		}
		for name in
			["", ".", "..", "/", "a/b", "a/", "a/.", "a/..", "./a", "../a", "/a", "/Users/me/Code/a", "/Users/me/elsewhere"]
		{
			assert_eq!(parent.child(OsStr::new(name)), None, "{name:?}");
		}
		assert_eq!(parent.child(OsStr::from_bytes(b"not text \xff")), None);
	}

	#[test]
	fn carried_test_only_what_is_in_the_folder_goes_along_and_arrives_in_one_spelling() {
		let (from, to) = (Path::new("/code/outer"), Path::new("/Volumes/disk/-new"));
		for (path, arrived) in [
			("/code/outer", Some("/Volumes/disk/-new")),
			("/code/outer/", Some("/Volumes/disk/-new")),
			("/code/outer/inner", Some("/Volumes/disk/-new/inner")),
			("/code/outer/deep/line\nfeed/ \u{fc}", Some("/Volumes/disk/-new/deep/line\nfeed/ \u{fc}")),
			("/code/outer/...", Some("/Volumes/disk/-new/...")),
			// a name that starts with the same letters is another folder
			("/code/outer2", None),
			("/code/outer 2/inner", None),
			("/code/outer.git", None),
			("/code", None),
			("/", None),
			("code/outer/inner", None),
			("/elsewhere/code/outer/inner", None),
			("/Volumes/disk/-new/inner", None),
			// two dots lead out of the folder again, or to wherever a link before them leads
			("/code/outer/../other", None),
			("/code/outer/inner/../../other", None),
			("/code/outer/link/..", None),
		] {
			let carried = Folder::carried(Path::new(path), from, to);
			// compared letter by letter, because two paths count as equal where only a slash at the end differs
			assert_eq!(carried.as_deref().map(Path::as_os_str), arrived.map(OsStr::new), "{path:?}");
		}
		// a name that is no text goes along as it is
		let not_text = Path::new(OsStr::from_bytes(b"/code/outer/\xff"));
		assert_eq!(Folder::carried(not_text, from, to), Some(to.join(OsStr::from_bytes(b"\xff"))));
	}

	#[test]
	fn carried_along_test_folder_of_the_list_follows_in_the_spelling_of_the_list() {
		let (from, to) = (Folder::of("/code/outer"), Folder::of("/Volumes/disk/-new"));
		let carried = |folder: &str| {
			let carried = Folder::of(folder).carried_along(&from, &to);
			carried.map(|folder| folder.0.into_os_string())
		};
		for (folder, arrived) in [
			("/code/outer", Some("/Volumes/disk/-new")),
			("/code/outer/inner", Some("/Volumes/disk/-new/inner")),
			("/code/outer2", None),
			("/code/outer/../other", None),
		] {
			assert_eq!(carried(folder), arrived.map(OsString::from), "{folder}");
		}
	}

	#[test]
	fn usable_test_missing_folder_file_and_closed_folder_are_told_apart_and_nothing_is_made() {
		let sandbox = Sandbox::new();
		let path = sandbox.root().join("default folder");
		let folder = Folder::of(&path);
		assert_eq!(folder.usable(), Err(Unusable::Missing));
		assert!(path.symlink_metadata().is_err(), "looking at a missing folder made something in its place");
		fs::write(&path, "a file").expect("written");
		assert_eq!(folder.usable(), Err(Unusable::NotAFolder));
		assert_eq!(Folder::of(path.join("below a file")).usable(), Err(Unusable::Missing));
		assert_eq!(fs::read(&path).expect("readable"), b"a file");
		fs::remove_file(&path).expect("removed");
		fs::create_dir(&path).expect("created");
		assert_eq!(folder.usable(), Ok(()));
		let inside = Folder::of(path.join("inside"));
		fs::create_dir(&inside).expect("created");
		let mut closed = Vec::new();
		for mode in [0o500, 0o200, 0o000] {
			fs::set_permissions(&path, Permissions::from_mode(mode)).expect("a mode that can be set");
			closed.push((folder.usable(), inside.usable(), inside.is_missing()));
		}
		fs::set_permissions(&path, Permissions::from_mode(0o700)).expect("open again for cleanup");
		let unknown = Err(Unusable::Unreadable(ErrorKind::PermissionDenied));
		assert_eq!(
			closed,
			[
				// a folder that can only be read still shows what is in it
				(Err(Unusable::NotWritable), Ok(()), false),
				// writing a name into a folder also takes the right to go into it
				(Err(Unusable::NotWritable), unknown, false),
				// below a folder that is closed nobody can say what is there, which is not the same as gone
				(Err(Unusable::NotWritable), unknown, false),
			]
		);
		assert_eq!(fs::read_dir(&path).expect("readable").count(), 1);
	}

	#[test]
	fn usable_test_link_counts_as_what_it_leads_to() {
		let sandbox = Sandbox::new();
		let root = sandbox.root();
		fs::create_dir(root.join("real")).expect("created");
		fs::write(root.join("file"), "a file").expect("written");
		for (target, state) in
			[("real", Ok(())), ("file", Err(Unusable::NotAFolder)), ("a disk that is not plugged in", Err(Unusable::Missing))]
		{
			let link = root.join(format!("link to {target}"));
			symlink(root.join(target), &link).expect("linked");
			assert_eq!(Folder::of(&link).usable(), state, "{target}");
			assert!(link.is_symlink(), "the link itself stays what it is");
		}
		assert!(!root.join("a disk that is not plugged in").exists());
	}

	#[test]
	fn is_missing_test_only_a_folder_that_is_gone_is_marked() {
		let sandbox = Sandbox::new();
		let path = sandbox.repository("was here");
		let folder = Folder::of(&path);
		assert!(!folder.is_missing());
		// a repository that i can't write to is still there
		fs::set_permissions(&path, Permissions::from_mode(0o500)).expect("a mode that can be set");
		let read_only = folder.is_missing();
		fs::set_permissions(&path, Permissions::from_mode(0o700)).expect("open again for cleanup");
		assert!(!read_only);
		fs::rename(&path, sandbox.root().join("moved in the finder")).expect("moved");
		assert!(folder.is_missing());
		fs::write(&path, "a file took the name").expect("written");
		assert!(folder.is_missing());
		fs::remove_file(&path).expect("removed");
		fs::rename(sandbox.root().join("moved in the finder"), &path).expect("moved back");
		assert!(!folder.is_missing(), "a folder that is back is not missing");
	}
}
