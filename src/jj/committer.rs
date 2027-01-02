use {
	super::Repository,
	crate::{
		command::{Effect, Invocation},
		vcs::Failure,
	},
	std::{collections::HashMap, path::Path},
};

/// a setting of jj as it counts in one repository, and which of its files has it
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Configured {
	pub value: String,
	source: String,
}

impl Configured {
	/// where it is from, in words
	pub fn origin(this: Option<&Self>) -> &'static str {
		match this.map(|this| this.source.as_str()) {
			None => "Not in any jj settings",
			Some("user") => "From your jj settings",
			Some("repo") => "Set for this repository",
			Some("workspace") => "Set for this workspace",
			Some(_) => "From the environment that Gooey runs in",
		}
	}
}

/// who the commits of a repository are from and what signs them, by the settings of jj
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Committer {
	pub name: Option<Configured>,
	pub email: Option<Configured>,
	behavior: Option<Configured>,
	backend: Option<Configured>,
	key: Option<Configured>,
	/// what is signed once it is pushed, as a revset
	on_push: Option<Configured>,
}

impl Committer {
	/// what jj signs, in words, and the setting that says so
	pub fn signing(&self) -> (String, Option<&Configured>) {
		let value = |setting: &Option<Configured>| setting.as_ref().map(|setting| setting.value.clone());
		let with = match value(&self.backend).as_deref() {
			None | Some("none") => return (String::from("Nothing is signed"), self.backend.as_ref()),
			Some(backend) => match (value(&self.key), backend) {
				(Some(key), _) => key,
				(None, "ssh") => String::from("SSH, but no key is chosen"),
				(None, _) => format!("the {backend} key of your email"),
			},
		};
		let signs_on_push = value(&self.on_push).is_some_and(|revset| revset != "none()");
		let words = match value(&self.behavior).as_deref() {
			Some("own") => format!("Your changes are signed with {with}"),
			Some("force") => format!("Every change you rewrite is signed with {with}"),
			_ if signs_on_push => format!("Changes are signed with {with} when you push them"),
			Some("drop") => return (String::from("Signatures are dropped"), self.behavior.as_ref()),
			_ => return (String::from("Only changes that were signed before are signed again"), self.behavior.as_ref()),
		};
		let decides = if words.ends_with("push them") { &self.on_push } else { &self.behavior };
		(words, decides.as_ref())
	}
}

impl Repository {
	/// reads all of it at once, because jj takes one name at a time
	pub async fn committer(&self) -> Result<Committer, Failure> {
		let template = format!("{} ++ \"\\0\"", Self::template(&["name", "source", "value.as_string()"]));
		let asked =
			|folder: &Path| Invocation::jj(Effect::Reads, folder, &["config", "list"]).option("--template", template);
		let listed = self.ask(asked).await?;
		let listed = String::from_utf8_lossy(&listed);
		let parts = listed.split('\0').collect::<Vec<_>>();
		let settings =
			parts.as_chunks::<3>().0.iter().map(|[name, source, value]| {
				(*name, Configured { value: String::from(*value), source: String::from(*source) })
			});
		let mut settings = settings.collect::<HashMap<_, _>>();
		Ok(Committer {
			name: settings.remove("user.name"),
			email: settings.remove("user.email"),
			behavior: settings.remove("signing.behavior"),
			backend: settings.remove("signing.backend"),
			key: settings.remove("signing.key"),
			on_push: settings.remove("revsets.git-sign-on-push"),
		})
	}
}

#[cfg(test)]
mod tests {
	use {super::Configured, crate::sandbox::Sandbox};

	#[test]
	fn committer_test_repository_wins_over_my_own_settings_and_says_so() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.jj_clone();
		let read = || smol::block_on(sandbox.open_jj(&folder).committer()).expect("settings");
		let before = read();
		assert!(before.name.is_some());
		assert_eq!(before.signing(), (String::from("Nothing is signed"), None));
		// every sign that could end a value
		let name = "A \"quoted\" \u{fc} | name";
		sandbox.jj(&folder, &["config", "set", "--repo", "user.name", name]);
		let after = read();
		assert_eq!(after.name.as_ref().map(|name| name.value.as_str()), Some(name));
		assert_eq!(Configured::origin(after.name.as_ref()), "Set for this repository");
		assert_eq!(after.email, before.email);
		sandbox.jj(&folder, &["config", "set", "--repo", "signing.key", "~/.ssh/work.pub"]);
		for (setting, value, words) in [
			("signing.backend", "ssh", "Only changes that were signed before are signed again"),
			("revsets.git-sign-on-push", "mine()", "Changes are signed with ~/.ssh/work.pub when you push them"),
			("signing.behavior", "own", "Your changes are signed with ~/.ssh/work.pub"),
		] {
			sandbox.jj(&folder, &["config", "set", "--repo", setting, value]);
			assert_eq!(read().signing().0, words);
		}
	}
}
