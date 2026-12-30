use {
	super::{Done, Field, GitError, Repository, Warnings},
	crate::{
		command::{Effect, Invocation},
		undo::{Entry, OwnSetting, SectionSetting, State},
	},
	std::{ffi::OsStr, os::unix::ffi::OsStrExt},
};

/// what the config says, and the parts of the repository's own that the app writes back
impl Repository {
	/// the repository's own settings, and nothing of my own config
	/// each one comes after the scope it is from, which puts a zero byte in front of every name, and without one
	/// the activity log can't tell the name of the first setting from its value, where the name can say that the
	/// value is a secret
	const OWN_SETTINGS: [&'static str; 5] = ["config", "--local", "--show-scope", "--null", "--list"];
	/// the settings that git goes by, which are the repository's own, mine, and every file that either includes
	pub(super) const EVERY_SETTING: [&'static str; 4] = ["config", "--show-scope", "--null", "--list"];

	/// what the repository's own settings say, as git lists them
	pub(super) async fn own_settings(&self) -> Result<Vec<u8>, GitError> {
		let settings = Invocation::git(Effect::Reads, &self.folder, &Self::OWN_SETTINGS);
		Self::read(&self.runner, settings, Warnings::SpoilTheAnswer).await
	}

	/// every setting in what the options above print, as its name and its value
	/// the word for the scope that a setting is from has no dot, so it passes for the name of no setting
	pub(super) fn each_setting(listing: &[u8]) -> impl Iterator<Item = (&[u8], &[u8])> {
		let settings = listing.split(|byte| *byte == 0).filter(|setting| !setting.is_empty());
		// a setting without a value is a switch that is on, and git can only write it back with a value
		settings.map(|setting| Field::split_once(setting, b"\n").unwrap_or((setting, b"true")))
	}

	/// the settings under exactly this section, such as `branch.main` or `submodule.lib`, out of what the list of
	/// the repository's own settings gave, in the form the undo journal keeps
	pub(super) fn settings_of(section: &[u8], listed: &[u8]) -> Vec<SectionSetting> {
		let own = Self::each_setting(listed).filter_map(|(name, value)| {
			let last = name.strip_prefix(section)?.strip_prefix(b".").filter(|last| !last.contains(&b'.'))?;
			let last = String::from_utf8_lossy(last).into_owned();
			Some(SectionSetting::recorded(last, value))
		});
		own.collect()
	}

	/// gives a command that writes a setting its value, which the activity log hides where every other window hides it
	pub(super) fn with_value_of<Name: AsRef<[u8]>>(set: Invocation, setting: &OwnSetting<Name>) -> Invocation {
		let value = OsStr::from_bytes(&setting.value);
		match setting.shown().removed {
			true => set.secret(value),
			false => set.value(value),
		}
	}

	/// makes a section, which holds the first of these settings now, hold exactly the second
	pub(super) async fn put_section_back(
		&self,
		section: &[u8],
		now: &[SectionSetting],
		wanted: &[SectionSetting],
	) -> Result<(), GitError> {
		if now == wanted {
			return Ok(());
		}
		let git = |options: &[&'static str]| Invocation::git(Effect::Writes, &self.folder, options).as_spelled();
		// git refuses to remove a section that is not there
		if !now.is_empty() {
			let remove = git(&["config", "--local", "--remove-section"]);
			self.succeed(remove.operand(OsStr::from_bytes(section))?).await?;
		}
		for setting in wanted {
			let name = [section, b".", setting.name.as_bytes()].concat();
			let set = git(&["config", "--local", "--add"]).operand(OsStr::from_bytes(&name))?;
			self.succeed(Self::with_value_of(set, setting)).await?;
		}
		Ok(())
	}

	/// ends the undo of an action that wrote one section: what it holds now goes, and what it held before comes
	/// back
	pub(super) async fn undo_section(
		&self,
		entry: &Entry,
		after: &State,
		section: &[u8],
		found: &[SectionSetting],
		before: &[SectionSetting],
	) -> Result<Done, GitError> {
		self.journal().finish(entry.undoing(), after.clone())?;
		match self.put_section_back(section, found, before).await {
			Ok(()) => {
				self.journal().retire(entry.id)?;
				Ok(Done::Undone(entry.title.clone()))
			}
			Err(refusal) => {
				// nothing was taken out yet, as when somebody holds the lock of the settings
				if Self::settings_of(section, &self.own_settings().await?) == found {
					self.journal().finish(entry.clone(), after.clone())?;
				}
				Err(refusal)
			}
		}
	}
}

#[cfg(test)]
mod tests {
	use {
		crate::{
			git::Remote,
			sandbox::Sandbox,
			undo::{SectionSetting, State},
		},
		jiff::civil::Date,
		std::{ffi::OsString, fs},
	};

	#[test]
	fn own_settings_test_secret_in_the_first_setting_of_the_file_is_not_shown_in_the_activity_log() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("first setting");
		// a setting whose name says that its value is a secret, in front of everything else in the file
		let config = folder.join(".git/config");
		let settings = fs::read_to_string(&config).expect("readable");
		fs::write(&config, format!("[service]\n\tapiToken = HUNTER3\n{settings}")).expect("written");
		let address = sandbox.text(&folder, &["config", "--get", "remote.origin.url"]);
		assert_eq!(sandbox.runner().log().clear(Date::MAX), Ok(()));
		assert_eq!(
			smol::block_on(sandbox.open(&folder).remotes()),
			Ok(vec![Remote { name: OsString::from("origin"), fetch: vec![address], push: Vec::new() }])
		);
		// what a branch follows is read from the same list
		let main = smol::block_on(sandbox.open(&folder).branches(&[b"refs/heads/main"]));
		let Ok(State::Branches(main)) = main else { panic!("the state of a branch: {main:?}") };
		assert_eq!(
			main[0].settings,
			[
				SectionSetting::recorded(String::from("remote"), b"origin"),
				SectionSetting::recorded(String::from("merge"), b"refs/heads/main")
			]
		);
		assert!(!sandbox.log_shows(b"HUNTER3"), "it is shown in the activity log");
		assert!(sandbox.log_holds(b"service.apitoken"), "the list is logged");
	}
}
