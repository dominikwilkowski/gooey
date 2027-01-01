use {
	crate::command::Runner,
	std::{
		env,
		fs::{self, DirBuilder, Permissions},
		io::{self, ErrorKind},
		os::unix::fs::{DirBuilderExt, PermissionsExt},
		path::{Path, PathBuf},
		process,
	},
};

/// a home of its own for the app with its debug screen, so that nothing that is tried out there reaches my settings,
/// my git config, my list of repositories or my trash
pub struct Home;

impl Home {
	/// what would lead git, gh, jj or ssh back to my own things
	const LEADS_AWAY: [&str; 7] =
		["JJ_CONFIG", "SSH_AUTH_SOCK", "GH_TOKEN", "GITHUB_TOKEN", "GH_CONFIG_DIR", "XDG_CONFIG_HOME", "GNUPGHOME"];
	/// a commit needs a name, my keychain has no business here, and the practice repositories have submodules and
	/// remotes in folders beside them
	const CONFIG: &str = "[user]\n\tname = Debra Bugg\n\temail = debra@example.com\n[init]\n\tdefaultBranch = main\n[credential]\n\thelper =\n[protocol \"file\"]\n\tallow = always\n[maintenance]\n\tauto = false\n";
	/// jj reads no name from the config of git
	const JJ_CONFIG: &str = "[user]\nname = \"Debra Bugg\"\nemail = \"debra@example.com\"\n";
	const TRASH: &str = "#!/bin/sh\n[ \"$1\" = --stopOnError ] || exit 9\nshift\ninto=$(mktemp -d \"$(dirname \"$0\")/trashed/XXXXXX\") || exit 1\nmv \"$@\" \"$into/\"\n";

	/// makes a new home and moves in, and gives back what the runner of the app needs for it
	/// without one the app must not start, because it would use the real one
	pub fn move_in() -> impl FnOnce(Runner) -> Runner {
		let home = Self::make(&env::temp_dir()).expect("the debug screen needs a home of its own");
		eprintln!("The debug screen lives in {}", home.display());
		// SAFETY: this is the first thing that main does, so no other thread can read the environment meanwhile
		unsafe {
			env::set_var("HOME", &home);
			for name in Self::LEADS_AWAY {
				env::remove_var(name);
			}
		}
		let trash = home.join("trash");
		move |runner| runner.with_trash(trash)
	}

	/// a new folder on every start, which macos clears away by itself after a few days
	pub fn make(parent: &Path) -> io::Result<PathBuf> {
		// a temporary folder is behind a link, and git reports the real path
		let parent = parent.canonicalize()?;
		let mut place = 0;
		let home = loop {
			let home = parent.join(format!("gooey-debug-{}-{place}", process::id()));
			match DirBuilder::new().mode(0o700).create(&home) {
				Ok(()) => break home,
				Err(error) if error.kind() == ErrorKind::AlreadyExists => place += 1,
				Err(error) => return Err(error),
			}
		};
		fs::create_dir(home.join("trashed"))?;
		fs::write(home.join(".gitconfig"), Self::CONFIG)?;
		fs::write(home.join(".jjconfig.toml"), Self::JJ_CONFIG)?;
		let trash = home.join("trash");
		fs::write(&trash, Self::TRASH)?;
		fs::set_permissions(trash, Permissions::from_mode(0o755))?;
		Ok(home)
	}
}

#[cfg(test)]
mod tests {
	use {
		super::Home,
		crate::sandbox::Sandbox,
		std::{fs, process::Command},
	};

	#[test]
	fn make_test_every_start_gets_a_home_of_its_own() {
		let sandbox = Sandbox::new();
		let [one, other] = [0, 1].map(|_| Home::make(sandbox.root()).expect("a home"));
		assert_ne!(one, other);
		assert!(one.starts_with(sandbox.root()) && other.starts_with(sandbox.root()));
	}

	#[test]
	fn make_test_trash_keeps_two_files_of_the_same_name() {
		let sandbox = Sandbox::new();
		let home = Home::make(sandbox.root()).expect("a home");
		for words in ["one", "other"] {
			let file = sandbox.root().join("file");
			fs::write(&file, words).expect("a file");
			let moved = Command::new(home.join("trash")).arg("--stopOnError").arg(&file).status().expect("the script runs");
			assert!(moved.success() && !file.exists());
		}
		let trashed = fs::read_dir(home.join("trashed")).expect("a folder");
		let kept = trashed.map(|folder| fs::read_to_string(folder.expect("an entry").path().join("file")).expect("a file"));
		let mut kept = kept.collect::<Vec<_>>();
		kept.sort();
		assert_eq!(kept, ["one", "other"]);
	}
}
