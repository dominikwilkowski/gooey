use {
	super::{UpdateError, Version},
	crate::command::{Invocation, Runner},
	rustix::fs::{CWD, RenameFlags, renameat_with},
	std::{
		env, fs, io,
		path::{Path, PathBuf},
	},
};

/// the app on the disk that runs right now, which an update takes the place of
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Bundle(PathBuf);

impl Bundle {
	/// the name of the app in the archive of a release, whatever i call mine
	const NAME: &'static str = "Gooey.app";

	/// none where the app runs without its bundle, as from cargo
	pub fn current() -> Option<Self> {
		Self::around(&env::current_exe().ok()?)
	}

	fn around(program: &Path) -> Option<Self> {
		let contents = program.parent().filter(|folder| folder.ends_with("Contents/MacOS"))?.parent()?;
		let bundle = contents.parent()?;
		(bundle.extension()? == "app").then(|| Self(bundle.to_path_buf()))
	}

	pub fn path(&self) -> &Path {
		&self.0
	}

	/// the hidden folder beside the app that an update is unpacked in, so that both are on one disk and only
	/// have to change places
	fn staging(&self) -> PathBuf {
		let name = self.0.file_stem().unwrap_or_default().display();
		self.0.with_file_name(format!(".{name}-update"))
	}

	/// removes what an update left behind, which is the app that it took the place of
	pub fn clean_up(&self) {
		// where that fails the next update says so
		fs::remove_dir_all(self.staging()).ok();
	}

	/// what an app has to be signed as to count as this one, and nothing where nobody but this mac signed it, as
	/// with one that was built here
	pub async fn publisher(&self, runner: &Runner) -> Option<String> {
		let asked = Invocation::signature_of(runner.log().folder(), &self.0);
		let outcome = runner.run(asked).await.ok().filter(|outcome| outcome.succeeded())?;
		let words = String::from_utf8_lossy(&outcome.output);
		let publisher = words.lines().find_map(|line| line.strip_prefix("designated => "))?;
		publisher.contains("anchor apple").then(|| String::from(publisher))
	}

	/// puts the app of an archive in the place of this one, if the same publisher signed it and it is the version
	/// that it was said to be, and not an older one with all its bugs
	pub async fn replace(
		&self,
		runner: &Runner,
		archive: &Path,
		publisher: &str,
		version: &Version,
	) -> Result<(), UpdateError> {
		// macos runs an app that was never moved after its download from a folder that nobody can write to
		if self.0.iter().any(|part| part == "AppTranslocation") {
			return Err(UpdateError::NeverMoved);
		}
		self.clean_up();
		let staging = self.staging();
		fs::create_dir(&staging)?;
		let replaced = self.swap(runner, archive, publisher, version).await;
		if replaced.is_err() {
			self.clean_up();
		}
		replaced
	}

	async fn swap(&self, runner: &Runner, archive: &Path, publisher: &str, version: &Version) -> Result<(), UpdateError> {
		let (staging, folder) = (self.staging(), runner.log().folder());
		let new = staging.join(Self::NAME);
		let unpacked = runner.run(Invocation::unzip(folder, archive, &staging)).await?;
		if !unpacked.succeeded() || !fs::symlink_metadata(&new).is_ok_and(|new| new.is_dir()) {
			return Err(UpdateError::NotUnpacked);
		}
		let wanted = format!("=({publisher}) and info[CFBundleShortVersionString] = \"{version}\"");
		if !runner.run(Invocation::is_signed_as(folder, &new, &wanted)).await?.succeeded() {
			return Err(UpdateError::Untrusted);
		}
		// both at once, so there is an app at any moment, and the old one stays until the next start, because it
		// still runs
		renameat_with(CWD, &new, CWD, &self.0, RenameFlags::EXCHANGE).map_err(io::Error::from)?;
		Ok(())
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{Bundle, UpdateError, Version},
		crate::sandbox::Sandbox,
		std::{
			fs,
			path::{Path, PathBuf},
			process::Command,
		},
	};

	impl Bundle {
		/// an app that only this mac signed, with a program that says nothing but holds a mark
		pub fn built(folder: &Path, version: &str, mark: &str) -> Self {
			let bundle = folder.join(Self::NAME);
			let programs = bundle.join("Contents/MacOS");
			fs::create_dir_all(&programs).expect("a new folder");
			fs::copy("/usr/bin/true", programs.join("Gooey")).expect("a program");
			fs::create_dir(bundle.join("Contents/Resources")).expect("a new folder");
			fs::write(bundle.join("Contents/Resources/mark"), mark).expect("written");
			let info = [
				("CFBundleIdentifier", "com.example.gooey"),
				("CFBundleExecutable", "Gooey"),
				("CFBundlePackageType", "APPL"),
				("CFBundleShortVersionString", version),
			];
			let info = info.map(|(name, value)| format!("<key>{name}</key><string>{value}</string>")).concat();
			let info = format!("<?xml version=\"1.0\"?><plist version=\"1.0\"><dict>{info}</dict></plist>");
			fs::write(bundle.join("Contents/Info.plist"), info).expect("written");
			Self::must(Command::new("/usr/bin/codesign").args(["--force", "--sign", "-"]).arg(&bundle));
			Self(bundle)
		}

		fn must(command: &mut Command) -> String {
			let outcome = command.output().expect("a program of macos");
			assert!(outcome.status.success(), "{}", String::from_utf8_lossy(&outcome.stderr));
			String::from_utf8(outcome.stdout).expect("text")
		}

		/// packed as the release does it
		pub fn packed(&self) -> PathBuf {
			let archive = self.0.with_extension("zip");
			let mut pack = Command::new("/usr/bin/ditto");
			Self::must(pack.args(["-c", "-k", "--keepParent"]).arg(&self.0).arg(&archive));
			archive
		}

		/// what only this very build is signed as, which stands in for a publisher that no test has
		pub fn own_signature(&self) -> String {
			let said = Self::must(Command::new("/usr/bin/codesign").args(["-d", "-r-"]).arg(&self.0));
			let (_, signature) = said.trim().split_once("designated => ").expect("a signature");
			String::from(signature)
		}

		pub fn mark(&self) -> String {
			fs::read_to_string(self.0.join("Contents/Resources/mark")).expect("a mark")
		}

		pub fn has_staging(&self) -> bool {
			self.staging().exists()
		}

		/// two apps in folders of their own, the one that runs and the one of a release
		pub fn pair(sandbox: &Sandbox, version: &str) -> (Self, Self) {
			let folders = ["installed", "released"].map(|name| sandbox.root().join(name));
			(Self::built(&folders[0], "1.0.0", "old"), Self::built(&folders[1], version, "new"))
		}
	}

	#[test]
	fn around_test_only_a_program_in_a_bundle_has_one() {
		let program = Path::new("/Applications/My Gooey.app/Contents/MacOS/Gooey");
		let bundle = Bundle::around(program).expect("a bundle");
		assert_eq!(bundle.path(), Path::new("/Applications/My Gooey.app"));
		assert_eq!(bundle.staging(), Path::new("/Applications/.My Gooey-update"));
		for program in [
			"/me/gooey/target/debug/gooey",
			"/Applications/Gooey/Contents/MacOS/Gooey",
			"/Applications/Gooey.app/Contents/Resources/Gooey",
			"/gooey",
		] {
			assert_eq!(Bundle::around(Path::new(program)), None, "{program}");
		}
	}

	#[test]
	fn publisher_test_app_of_apple_has_one_and_one_that_was_built_here_has_none() {
		let sandbox = Sandbox::new();
		let publisher = |bundle: &Bundle| smol::block_on(bundle.publisher(sandbox.runner()));
		let calculator = publisher(&Bundle(PathBuf::from("/System/Applications/Calculator.app")));
		assert!(calculator.is_some_and(|publisher| publisher.contains("com.apple.calculator")));
		assert_eq!(publisher(&Bundle::built(sandbox.root(), "1.0.0", "mine")), None);
	}

	#[test]
	fn replace_test_new_app_takes_the_place_of_the_old_one_which_stays_until_it_is_cleaned_up() {
		let sandbox = Sandbox::new();
		let (installed, released) = Bundle::pair(&sandbox, "1.1.0-beta2");
		// what an earlier update left behind is no trouble
		fs::create_dir_all(installed.staging().join("Gooey.app/left")).expect("a folder");
		let version = Version::of("1.1.0-beta2");
		let (archive, publisher) = (released.packed(), released.own_signature());
		let replaced = smol::block_on(installed.replace(sandbox.runner(), &archive, &publisher, &version));
		assert_eq!(replaced, Ok(()));
		assert_eq!(installed.mark(), "new");
		assert_eq!(Bundle(installed.staging().join(Bundle::NAME)).mark(), "old");
		installed.clean_up();
		assert!(!installed.has_staging());
		assert_eq!(installed.mark(), "new");
	}

	#[test]
	fn replace_test_app_of_someone_else_of_another_version_or_changed_later_is_thrown_away() {
		let sandbox = Sandbox::new();
		let (installed, released) = Bundle::pair(&sandbox, "1.1.0");
		let replace = |publisher: &str, version: &str| {
			let (archive, version) = (released.packed(), Version::of(version));
			let replaced = smol::block_on(installed.replace(sandbox.runner(), &archive, publisher, &version));
			assert_eq!(installed.mark(), "old");
			assert!(!installed.has_staging());
			replaced
		};
		let publisher = released.own_signature();
		assert_eq!(replace(&installed.own_signature(), "1.1.0"), Err(UpdateError::Untrusted));
		assert_eq!(replace(&publisher, "1.2.0"), Err(UpdateError::Untrusted));
		fs::write(released.path().join("Contents/Resources/mark"), "changed").expect("written");
		assert_eq!(replace(&publisher, "1.1.0"), Err(UpdateError::Untrusted));
	}

	#[test]
	fn replace_test_what_is_no_archive_or_has_no_app_in_it_changes_nothing() {
		let sandbox = Sandbox::new();
		let (installed, released) = Bundle::pair(&sandbox, "1.1.0");
		let publisher = released.own_signature();
		let broken = sandbox.root().join("broken.zip");
		fs::write(&broken, "no archive").expect("written");
		let renamed = Bundle(released.path().with_file_name("Other.app"));
		fs::rename(released.path(), renamed.path()).expect("renamed");
		for archive in [broken, renamed.packed()] {
			let version = Version::of("1.1.0");
			let replaced = smol::block_on(installed.replace(sandbox.runner(), &archive, &publisher, &version));
			assert_eq!(replaced, Err(UpdateError::NotUnpacked), "{archive:?}");
			assert_eq!(installed.mark(), "old");
			assert!(!installed.has_staging());
		}
	}

	#[test]
	fn replace_test_app_that_macos_runs_from_a_folder_of_its_own_says_so() {
		let sandbox = Sandbox::new();
		let bundle = Bundle(sandbox.root().join("AppTranslocation/1/d/Gooey.app"));
		let version = Version::of("1.1.0");
		let replaced = smol::block_on(bundle.replace(sandbox.runner(), Path::new("/none"), "", &version));
		assert_eq!(replaced, Err(UpdateError::NeverMoved));
	}
}
