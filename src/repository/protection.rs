use std::{
	ffi::{CString, c_char, c_int, c_uint, c_void},
	io::{self, ErrorKind},
	os::unix::ffi::OsStrExt,
	path::Path,
};

// what the system itself offers for the two things below, which neither the standard library nor rustix
// passes on, and the only calls in the app that the compiler can't check
unsafe extern "C" {
	fn acl_get_link_np(path: *const c_char, kind: c_int) -> *mut c_void;
	fn acl_free(list: *mut c_void) -> c_int;
	fn lchflags(path: *const c_char, flags: c_uint) -> c_int;
}

/// what the disk keeps for a file, a folder or a link beside its mode to keep somebody out of it or to keep
/// it as it is: a list of who may do what with it, and marks such as the lock of the finder
pub(super) struct Protection;

impl Protection {
	/// the one kind of list that a mac keeps
	const EXTENDED: c_int = 0x100;

	/// whether a file, a folder or a link itself has a list of who may do what with it
	/// what is not there has none
	pub(super) fn has_access_list(path: &Path) -> io::Result<bool> {
		let name = CString::new(path.as_os_str().as_bytes())?;
		// safety: the name ends in a zero byte and outlives the call, which only reads it
		let list = unsafe { acl_get_link_np(name.as_ptr(), Self::EXTENDED) };
		if list.is_null() {
			let refusal = io::Error::last_os_error();
			// this is how the system says that there is no list
			return if refusal.kind() == ErrorKind::NotFound { Ok(false) } else { Err(refusal) };
		}
		// safety: the list came from the call above, is not null and is given back exactly once
		unsafe { acl_free(list) };
		Ok(true)
	}

	/// takes every mark off a file, a folder or a link itself, so that it can be changed and removed again
	pub(super) fn unlock(path: &Path) -> io::Result<()> {
		let name = CString::new(path.as_os_str().as_bytes())?;
		// safety: the name ends in a zero byte and outlives the call, which only reads it
		if unsafe { lchflags(name.as_ptr(), 0) } == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
	}
}

#[cfg(test)]
mod tests {
	use {
		super::Protection,
		crate::sandbox::Sandbox,
		std::{
			ffi::OsStr,
			fs,
			io::ErrorKind,
			os::unix::{ffi::OsStrExt, fs::symlink},
			path::{Path, PathBuf},
			process::Command,
		},
	};

	impl Sandbox {
		/// a folder, a file in it and a link to the file, each under a name that a program could misread
		fn protected(&self) -> [PathBuf; 3] {
			let folder = self.root().join("-folder with \u{fc}n\u{ef}c\u{f6}d\u{e9}\nand a line feed ");
			fs::create_dir(&folder).expect("a new folder");
			let file = folder.join("--file");
			fs::write(&file, "1\n").expect("written");
			let link = folder.join("-link");
			symlink("--file", &link).expect("linked");
			[folder, file, link]
		}

		/// has a tool of the system change what it keeps for a path itself, and never for what a link leads to
		fn kept_by_the_system(tool: &str, change: &[&str], path: &Path) {
			let changed = Command::new(tool).arg("-h").args(change).arg(path).status();
			assert!(changed.expect("the tool runs").success(), "{tool} {change:?} {path:?}");
		}
	}

	#[test]
	fn has_access_list_test_only_what_has_a_list_itself_is_said_to_have_one() {
		let sandbox = Sandbox::new();
		let paths = sandbox.protected();
		let rule = ["+a", "everyone deny delete"];
		for path in &paths {
			assert!(matches!(Protection::has_access_list(path), Ok(false)));
		}
		// the one on the link is its own, and the file that the link leads to has none because of it
		for (number, path) in paths.iter().enumerate().rev() {
			Sandbox::kept_by_the_system("/bin/chmod", &rule, path);
			let have = paths.iter().map(|path| Protection::has_access_list(path).ok());
			let expected = (0..3).map(|other| Some(other >= number));
			assert_eq!(have.collect::<Vec<_>>(), expected.collect::<Vec<_>>());
		}
		// a mode that closes something is no list
		for path in &paths[..2] {
			Sandbox::kept_by_the_system("/bin/chmod", &["-N"], path);
			Sandbox::kept_by_the_system("/bin/chmod", &["000"], path);
			assert!(matches!(Protection::has_access_list(path), Ok(false)));
			Sandbox::kept_by_the_system("/bin/chmod", &["700"], path);
		}
		assert!(matches!(Protection::has_access_list(&sandbox.root().join("gone")), Ok(false)));
		// a name that the system could not take is no answer
		let cut_short = Path::new(OsStr::from_bytes(b"/tmp/cut\0short"));
		let asked = Protection::has_access_list(cut_short);
		assert_eq!(asked.map_err(|refusal| refusal.kind()), Err(ErrorKind::InvalidInput));
	}

	#[test]
	fn unlock_test_what_was_locked_can_go_and_nothing_that_a_link_leads_to_is_touched() {
		let sandbox = Sandbox::new();
		let [folder, file, link] = sandbox.protected();
		for path in [&link, &file, &folder] {
			Sandbox::kept_by_the_system("/usr/bin/chflags", &["uchg"], path);
		}
		let denied = |removed: std::io::Result<()>| removed.map_err(|refusal| refusal.kind());
		assert_eq!(denied(fs::remove_file(&link)), Err(ErrorKind::PermissionDenied));
		// the lock of the link goes, and the file that it leads to keeps its own
		assert!(Protection::unlock(&link).is_ok());
		assert_eq!(denied(fs::write(&file, "2\n")), Err(ErrorKind::PermissionDenied));
		assert!(Protection::unlock(&folder).is_ok());
		assert_eq!(denied(fs::remove_file(&link)), Ok(()));
		assert_eq!(denied(fs::remove_file(&file)), Err(ErrorKind::PermissionDenied));
		assert!(Protection::unlock(&file).is_ok());
		assert_eq!(denied(fs::remove_file(&file)), Ok(()));
		assert_eq!(denied(fs::remove_dir(&folder)), Ok(()));
		let gone = Protection::unlock(&folder);
		assert_eq!(gone.map_err(|refusal| refusal.kind()), Err(ErrorKind::NotFound));
	}
}
