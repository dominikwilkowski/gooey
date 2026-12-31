mod bundle;
mod version;

pub use version::Version;
use {
	crate::{
		activities::Work,
		command::{DownloadError, RunError},
	},
	bundle::Bundle,
	serde::Deserialize,
	std::{
		fmt::{self, Display, Formatter},
		io::{self, ErrorKind},
		path::{Path, PathBuf},
		time::Duration,
	},
};

/// why an update could not be found or installed
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UpdateError {
	Unreachable,
	/// github said something that is no list of releases
	Unreadable,
	NotUnpacked,
	/// someone else signed it, or it is another version than the release says
	Untrusted,
	/// the app was never moved after its download, and so runs from a folder that can't be written to
	NeverMoved,
	Disk(ErrorKind),
	Run(RunError),
}

impl From<DownloadError> for UpdateError {
	fn from(_: DownloadError) -> Self {
		Self::Unreachable
	}
}

impl From<io::Error> for UpdateError {
	fn from(error: io::Error) -> Self {
		Self::Disk(error.kind())
	}
}

impl From<RunError> for UpdateError {
	fn from(error: RunError) -> Self {
		Self::Run(error)
	}
}

impl Display for UpdateError {
	fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
		formatter.write_str(match self {
			Self::Unreachable => "Couldn't get that from GitHub. Are you online? The activity log shows what went wrong",
			Self::Unreadable => "GitHub sent something Gooey can't read. Try again later",
			Self::NotUnpacked => "Couldn't unpack the update. The activity log shows what went wrong",
			Self::Untrusted => "The update isn't signed like this Gooey or isn't the version it says, so it wasn't installed",
			Self::NeverMoved => "Move Gooey to your Applications folder and open it from there, then try again",
			Self::Disk(ErrorKind::PermissionDenied) => "You can't change the folder Gooey is in, so it can't update itself",
			Self::Disk(kind) => return write!(formatter, "Couldn't put the update in place: {kind}"),
			Self::Run(error) => return error.fmt(formatter),
		})
	}
}

impl std::error::Error for UpdateError {}

/// a release as github describes it, as far as it matters here
#[derive(Deserialize)]
struct Release {
	tag_name: String,
	#[serde(default)]
	prerelease: bool,
	assets: Vec<Asset>,
}

#[derive(Deserialize)]
struct Asset {
	name: String,
}

impl Release {
	/// the newest release that has something for this version: the next beta or the real thing for a beta, and
	/// only the real thing for everyone else
	/// a release is there for a while before its app is, which takes github an hour to build
	fn newest(releases: Vec<Self>, current: &Version) -> Option<Version> {
		let has_app = |release: &Self| release.assets.iter().any(|asset| asset.name == Updater::ARCHIVE);
		let releases = releases.into_iter().filter(has_app);
		let versions = releases.filter_map(|release| {
			let version = Version::parse(&release.tag_name)?;
			let is_final = version.is_final() && !release.prerelease;
			(is_final || !current.is_final()).then_some(version)
		});
		versions.filter(|version| version > current).max()
	}
}

/// a newer version that is there to get
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Update {
	pub version: Version,
	/// what it has to be signed as, and nothing where this app can't tell and so never replaces itself
	publisher: Option<String>,
}

impl Update {
	/// a made up one for the debug screen
	#[cfg(feature = "debug-screen")]
	pub fn pretend(version: Version, can_install: bool) -> Self {
		Self { version, publisher: can_install.then(|| String::from("nobody")) }
	}

	pub fn can_install(&self) -> bool {
		self.publisher.is_some()
	}

	/// where github says what is new and has the app to download
	pub fn page(&self) -> String {
		format!("{}/releases/tag/v{}", Updater::REPOSITORY, self.version)
	}

	fn archive(&self) -> String {
		format!("{}/releases/download/v{}/{}", Updater::REPOSITORY, self.version, Updater::ARCHIVE)
	}
}

/// finds newer versions of the app among its releases on github, and puts them in its place
#[derive(Debug)]
pub struct Updater {
	pub current: Version,
	/// none where the app runs without its bundle
	bundle: Option<Bundle>,
}

impl Updater {
	const REPOSITORY: &'static str = env!("CARGO_PKG_REPOSITORY");
	/// what the release workflow calls the app that it attaches
	const ARCHIVE: &'static str = "Gooey.zip";
	/// many times what the app takes, and a slow line has a while to bring it
	const LARGEST: usize = 300 * 1024 * 1024;
	const PATIENCE: Duration = Duration::from_secs(15 * 60);

	pub fn new() -> Option<Self> {
		Some(Self { current: Version::current()?, bundle: Bundle::current() })
	}

	pub fn has_bundle(&self) -> bool {
		self.bundle.is_some()
	}

	/// removes the app that an earlier update took the place of
	pub fn clean_up(&self) {
		if let Some(bundle) = &self.bundle {
			bundle.clean_up();
		}
	}

	pub async fn check(&self, work: &Work) -> Result<Option<Update>, UpdateError> {
		let name = Self::REPOSITORY.trim_start_matches("https://github.com/");
		let address = format!("https://api.github.com/repos/{name}/releases?per_page=100");
		let answer = work.runner().download(Self::folder(work), &address).await?;
		let releases = serde_json::from_slice::<Vec<Release>>(&answer).map_err(|_| UpdateError::Unreadable)?;
		let Some(version) = Release::newest(releases, &self.current) else {
			return Ok(None);
		};
		let publisher = match &self.bundle {
			Some(bundle) => bundle.publisher(work.runner()).await,
			None => None,
		};
		Ok(Some(Update { version, publisher }))
	}

	/// downloads an update and puts it in the place of this app, and says where that is
	pub async fn install(&self, update: &Update, work: &Work) -> Result<PathBuf, UpdateError> {
		let (Some(bundle), Some(publisher)) = (&self.bundle, &update.publisher) else {
			return Err(UpdateError::Untrusted);
		};
		let address = update.archive();
		let download = work.runner().fetch(Self::folder(work), &address, Self::LARGEST, Self::PATIENCE).await?;
		bundle.replace(work.runner(), &download.file(), publisher, &update.version).await?;
		Ok(bundle.path().to_path_buf())
	}

	/// a folder that is always there, because none of this is about a repository
	fn folder(work: &Work) -> &Path {
		work.runner().log().folder()
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{Release, Update, UpdateError, Updater, Version, bundle::Bundle},
		crate::{activities::Work, sandbox::Sandbox},
		std::fs,
	};

	impl Update {
		fn of(version: &str, publisher: Option<String>) -> Self {
			Self { version: Version::of(version), publisher }
		}
	}

	impl Updater {
		/// an app of this version beside the releases that a fake github has
		pub fn beside(sandbox: &Sandbox, current: &str, releases: &[(&str, &str)]) -> Self {
			Self::release(sandbox, releases);
			Self { current: Version::of(current), bundle: None }
		}

		/// the releases by their tag and the file that they have
		pub fn release(sandbox: &Sandbox, releases: &[(&str, &str)]) {
			fs::write(sandbox.root().join("releases"), Self::described(releases)).expect("written");
			// the address of the archive ends in its name, and no file is there until a test has one
			sandbox.set_curl(
				"root=$(dirname \"$0\")
while [ \"$1\" != --output ]; do shift; done
case \"$4\" in
	https://api.github.com/repos/dominikwilkowski/gooey/releases?*) cp \"$root/releases\" \"$2\" ;;
	https://github.com/dominikwilkowski/gooey/releases/download/v1.1.0/Gooey.zip) cp \"$root/released/Gooey.zip\" \"$2\" ;;
	*) exit 22 ;;
esac",
			);
		}

		fn described(releases: &[(&str, &str)]) -> String {
			let releases = releases.iter().map(|(tag, file)| {
				format!(
					r#"{{"tag_name": "{tag}", "prerelease": false, "assets": [{{"name": "{file}", "size": 4}}], "body": "-"}}"#
				)
			});
			format!("[{}]", releases.collect::<Vec<_>>().join(","))
		}

		/// an app of version 1.0.0 that takes the build of 1.1.0 for one of its own publisher, which is found
		/// before the check would ask for it
		pub fn installed(sandbox: &Sandbox) -> (Self, Update) {
			let (installed, released) = Bundle::pair(sandbox, "1.1.0");
			released.packed();
			let update = Update::of("1.1.0", Some(released.own_signature()));
			let updater = Self::beside(sandbox, "1.0.0", &[("v1.1.0", Self::ARCHIVE)]);
			(Self { bundle: Some(installed), ..updater }, update)
		}

		pub fn mark(&self) -> Option<String> {
			self.bundle.as_ref().map(Bundle::mark)
		}
	}

	#[test]
	fn newest_test_beta_hears_of_the_next_beta_and_everyone_else_only_of_the_real_thing() {
		let zip = Updater::ARCHIVE;
		let releases = [("v1.1.0-beta2", zip), ("v1.0.0", zip), ("v1.1.0-beta10", zip), ("v0.9.0", zip), ("nightly", zip)];
		for (current, expected) in [
			("0.9.0", Some("1.0.0")),
			("1.0.0", None),
			("1.0.0-beta1", Some("1.1.0-beta10")),
			("1.1.0-beta10", None),
			("2.0.0", None),
		] {
			let releases = serde_json::from_str::<Vec<Release>>(&Updater::described(&releases)).expect("releases");
			let newest = Release::newest(releases, &Version::of(current));
			assert_eq!(newest, expected.map(Version::of), "{current}");
		}
	}

	#[test]
	fn newest_test_release_without_the_app_or_marked_as_a_pre_release_is_passed_over() {
		let releases = r#"[
			{"tag_name": "v3.0.0", "prerelease": false, "assets": []},
			{"tag_name": "v2.0.0", "prerelease": true, "assets": [{"name": "Gooey.zip"}]},
			{"tag_name": "v1.1.0", "prerelease": false, "assets": [{"name": "notes.txt"}, {"name": "Gooey.zip"}]}
		]"#;
		let newest = |current: &str| {
			let releases = serde_json::from_str::<Vec<Release>>(releases).expect("releases");
			Release::newest(releases, &Version::of(current)).map(|version| version.to_string())
		};
		assert_eq!(newest("1.0.0").as_deref(), Some("1.1.0"));
		assert_eq!(newest("1.0.0-beta1").as_deref(), Some("2.0.0"));
	}

	#[test]
	fn check_test_app_without_a_publisher_hears_of_the_update_and_can_only_download_it() {
		let sandbox = Sandbox::new();
		let updater = Updater::beside(&sandbox, "1.0.0", &[("v1.1.0", Updater::ARCHIVE)]);
		let update = smol::block_on(updater.check(&Work::unseen(&sandbox))).expect("an answer").expect("an update");
		assert_eq!(update, Update::of("1.1.0", None));
		assert!(!update.can_install());
		assert_eq!(update.page(), "https://github.com/dominikwilkowski/gooey/releases/tag/v1.1.0");
		assert_eq!(smol::block_on(updater.install(&update, &Work::unseen(&sandbox))), Err(UpdateError::Untrusted));
	}

	#[test]
	fn check_test_no_release_no_answer_and_an_answer_that_is_none_are_told_apart() {
		let sandbox = Sandbox::new();
		let updater = Updater::beside(&sandbox, "1.0.0", &[]);
		assert_eq!(smol::block_on(updater.check(&Work::unseen(&sandbox))), Ok(None));
		fs::write(sandbox.root().join("releases"), r#"{"message": "limit"}"#).expect("written");
		assert_eq!(smol::block_on(updater.check(&Work::unseen(&sandbox))), Err(UpdateError::Unreadable));
		sandbox.set_curl("exit 6");
		assert_eq!(smol::block_on(updater.check(&Work::unseen(&sandbox))), Err(UpdateError::Unreachable));
	}

	#[test]
	fn install_test_app_is_replaced_and_no_download_stays() {
		let sandbox = Sandbox::new();
		let (updater, update) = Updater::installed(&sandbox);
		let place = smol::block_on(updater.install(&update, &Work::unseen(&sandbox))).expect("installed");
		assert_eq!(place, sandbox.root().join("installed/Gooey.app"));
		assert_eq!(updater.mark().as_deref(), Some("new"));
		assert_eq!(sandbox.left_behind(), 0);
	}

	#[test]
	fn install_test_download_that_fails_leaves_the_app_alone() {
		let sandbox = Sandbox::new();
		let (updater, update) = Updater::installed(&sandbox);
		sandbox.set_curl("exit 28");
		assert_eq!(smol::block_on(updater.install(&update, &Work::unseen(&sandbox))), Err(UpdateError::Unreachable));
		assert_eq!(updater.mark().as_deref(), Some("old"));
		assert_eq!(sandbox.left_behind(), 0);
	}
}
