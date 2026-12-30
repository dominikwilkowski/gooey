use {
	super::{GitHub, Unanswered},
	crate::command::{Cached, Invocation, Runner},
	serde::{Deserialize, Serialize},
	std::{
		fmt::{self, Display, Formatter},
		fs,
		path::Path,
		time::Duration,
	},
};

/// what github itself says about the signature of a commit
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Verification {
	verified: bool,
	/// its word for why, such as `valid`, `unknown_key` or `unsigned`
	reason: String,
}

impl Display for Verification {
	fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
		if self.verified {
			return formatter.write_str("Verified on GitHub");
		}
		// only the letters of the word are shown, because it comes from elsewhere
		let reason = self.reason.replace(|sign: char| !sign.is_ascii_alphanumeric(), " ");
		write!(formatter, "Not verified on GitHub ({})", reason.trim())
	}
}

/// an answer as the cache holds it, with what it is about, because the name of its file only stands for that
#[derive(Serialize, Deserialize)]
struct Kept {
	repository: String,
	commit: String,
	said: Verification,
}

impl Verification {
	/// a key or an email that somebody adds on github turns this around
	const UNVERIFIED_LASTS: Duration = Duration::from_secs(24 * 60 * 60);
	/// what github says while its own check is out of order, which is no answer about the commit
	const NO_ANSWER: [&'static str; 2] = ["gpgverify_error", "gpgverify_unavailable"];

	/// a file that is missing, damaged, too old or about something else holds nothing, and that is no error
	fn kept(file: &Path, repository: &str, commit: &str) -> Option<Self> {
		let kept = serde_json::from_slice::<Kept>(&fs::read(file).ok()?).ok()?;
		let lasts = match kept.said.verified {
			true => Cached::Signatures.lasts(),
			false => Self::UNVERIFIED_LASTS,
		};
		let is_it = kept.repository == repository && kept.commit == commit;
		(is_it && Runner::is_fresh(file, lasts)).then_some(kept.said)
	}
}

impl GitHub {
	const VERIFICATION: &'static str = ".commit.verification | {verified, reason}";

	/// what github says about the signature of one commit of a repository there, which is named as it names it:
	/// `owner/name`
	/// it is asked once, and what it said is kept between two runs of the app
	/// no answer is kept, whether github doesn't have the commit yet, there is no network or nobody is logged in
	pub async fn verification(&self, repository: &str, commit: &str) -> Result<Verification, Unanswered> {
		let file = self.runner.cached(Cached::Signatures, (repository, commit));
		let kept = file.as_deref();
		if let Some(kept) = kept.and_then(|file| Verification::kept(file, repository, commit)) {
			return Ok(kept);
		}
		let address = format!("repos/{repository}/commits/{commit}");
		let asked = Invocation::github(Self::VERIFICATION, &address);
		let said = Self::parse::<Verification>(&self.ask(asked).await?)?;
		if let Some(file) = file
			&& !Verification::NO_ANSWER.contains(&said.reason.as_str())
		{
			let kept = Kept { repository: String::from(repository), commit: String::from(commit), said: said.clone() };
			// what can't be kept is only asked again
			if let Ok(kept) = serde_json::to_vec(&kept) {
				Runner::keep(&file, &kept);
			}
		}
		Ok(said)
	}
}

#[cfg(test)]
mod tests {
	use {
		super::GitHub,
		crate::sandbox::Sandbox,
		std::{
			fs::{self, File, Permissions},
			os::unix::fs::PermissionsExt,
			path::{Path, PathBuf},
			slice,
			time::{Duration, SystemTime},
		},
	};

	/// github behind a fake gh that counts how often it is asked, and starts anew for every question
	struct Hosted {
		sandbox: Sandbox,
		programs: PathBuf,
	}

	impl Hosted {
		fn new() -> Self {
			let sandbox = Sandbox::new();
			let programs =
				sandbox.programs(Some("echo \"$8\" >> asked; [ -e refuses ] && { cat refuses >&2; exit 1; }; cat answer"));
			Self { sandbox, programs }
		}

		fn write(&self, name: &str, words: &str) {
			fs::write(self.sandbox.root().join(name), words).expect("written");
		}

		/// what a run of the app says that has never heard of the commit
		fn says(&self, repository: &str, commit: &str) -> Option<String> {
			let github = GitHub::new(self.sandbox.searching(&self.programs));
			let said = smol::block_on(github.verification(repository, commit));
			said.ok().map(|said| said.to_string())
		}

		fn asked(&self) -> usize {
			let asked = fs::read_to_string(self.sandbox.root().join("asked"));
			asked.unwrap_or_default().lines().count()
		}

		fn cache(&self) -> PathBuf {
			let caches = self.sandbox.root().join("home/Library/Caches/Gooey");
			caches.join("signatures")
		}

		fn kept(&self) -> Vec<PathBuf> {
			let files = fs::read_dir(self.cache()).into_iter().flatten();
			files.map(|file| file.expect("a file").path()).collect()
		}

		fn is_days_old(file: &Path, days: u64) {
			let file = File::options().write(true).open(file).expect("a file");
			let written = SystemTime::now() - Duration::from_secs(days * 24 * 60 * 60);
			file.set_modified(written).expect("a date");
		}
	}

	const VALID: &str = r#"{"verified":true,"reason":"valid"}"#;
	const UNKNOWN: &str = r#"{"verified":false,"reason":"unknown_key"}"#;

	#[test]
	fn verification_test_github_is_asked_once_for_each_commit_of_each_repository_also_after_a_restart() {
		let hosted = Hosted::new();
		hosted.write("answer", VALID);
		let verified = Some(String::from("Verified on GitHub"));
		for _ in 0..3 {
			assert_eq!(hosted.says("owner/name", "abc"), verified);
		}
		assert_eq!(hosted.asked(), 1);
		// the same commit in a fork is another question, and so is another commit
		hosted.write("answer", UNKNOWN);
		let unverified = Some(String::from("Not verified on GitHub (unknown key)"));
		for _ in 0..2 {
			assert_eq!(hosted.says("fork/name", "abc"), unverified);
			assert_eq!(hosted.says("owner/name", "def"), unverified);
			assert_eq!(hosted.says("owner/name", "abc"), verified);
		}
		assert_eq!(hosted.asked(), 3);
		for file in hosted.kept() {
			let mode = fs::metadata(&file).expect("a file").permissions().mode();
			assert_eq!(mode & 0o777, 0o600);
		}
	}

	#[test]
	fn verification_test_no_comes_from_github_again_after_a_day_and_yes_after_a_year() {
		for (answer, still, over) in [(VALID, 364, 366), (UNKNOWN, 0, 2)] {
			let hosted = Hosted::new();
			hosted.write("answer", answer);
			let said = hosted.says("owner/name", "abc");
			let kept = hosted.kept();
			assert_eq!(kept.len(), 1, "{answer}");
			for (days, asked) in [(still, 1), (over, 2)] {
				Hosted::is_days_old(&kept[0], days);
				assert_eq!(hosted.says("owner/name", "abc"), said, "{answer}");
				assert_eq!(hosted.asked(), asked, "{answer}, {days} days");
			}
			// and asked again it lasts again
			assert_eq!(hosted.says("owner/name", "abc"), said);
			assert_eq!(hosted.asked(), 2);
		}
	}

	#[test]
	fn verification_test_no_answer_is_kept_by_nobody() {
		let hosted = Hosted::new();
		hosted.write("answer", VALID);
		for refusal in [
			"gh: No commit found for SHA: abc (HTTP 422)",
			"error connecting to api.github.com",
			"gh: API rate limit exceeded (HTTP 403)",
			"To get started with GitHub CLI, please run:  gh auth login",
		] {
			hosted.write("refuses", refusal);
			assert_eq!(hosted.says("owner/name", "abc"), None, "{refusal}");
			assert_eq!(hosted.kept(), Vec::<PathBuf>::new(), "{refusal}");
		}
		fs::remove_file(hosted.sandbox.root().join("refuses")).expect("removed");
		// github itself could not look
		for reason in ["gpgverify_error", "gpgverify_unavailable"] {
			hosted.write("answer", &format!(r#"{{"verified":false,"reason":"{reason}"}}"#));
			assert!(hosted.says("owner/name", "abc").is_some());
			assert_eq!(hosted.kept(), Vec::<PathBuf>::new(), "{reason}");
		}
		hosted.write("answer", VALID);
		let said = hosted.says("owner/name", "abc");
		assert_eq!(said.as_deref(), Some("Verified on GitHub"));
	}

	#[test]
	fn verification_test_cache_that_is_damaged_foreign_or_closed_is_no_error_and_never_an_answer() {
		let hosted = Hosted::new();
		hosted.write("answer", UNKNOWN);
		let said = hosted.says("owner/name", "abc");
		assert_eq!(said.as_deref(), Some("Not verified on GitHub (unknown key)"));
		let file = hosted.kept().remove(0);
		let whole = fs::read_to_string(&file).expect("text");
		let of_another = whole.replace("abc", "def").replace("false", "true");
		let half = &whole[..whole.len() / 2];
		for damaged in ["", "null", half, "\u{0}\u{1}", &of_another] {
			fs::write(&file, damaged).expect("written");
			assert_eq!(hosted.says("owner/name", "abc"), said, "{damaged:?}");
			// what came of it is whole again
			assert_eq!(fs::read_to_string(&file).expect("text"), whole);
		}
		fs::remove_dir_all(hosted.cache()).expect("removed");
		fs::write(hosted.cache(), "no folder").expect("written");
		assert_eq!(hosted.says("owner/name", "abc"), said);
		fs::remove_file(hosted.cache()).expect("removed");
		fs::create_dir(hosted.cache()).expect("made");
		fs::set_permissions(hosted.cache(), Permissions::from_mode(0o000)).expect("closed");
		let closed = hosted.says("owner/name", "abc");
		fs::set_permissions(hosted.cache(), Permissions::from_mode(0o700)).expect("open");
		assert_eq!(closed, said);
	}

	#[test]
	fn verification_test_answers_that_nobody_asks_for_again_leave_the_disk() {
		let hosted = Hosted::new();
		hosted.write("answer", VALID);
		for commit in ["old", "new"] {
			hosted.says("owner/name", commit);
		}
		let [old, new] = &hosted.kept()[..] else {
			panic!("one file for each commit");
		};
		Hosted::is_days_old(old, 366);
		Hosted::is_days_old(new, 364);
		// which a start of the app does
		hosted.sandbox.runner().clear_downloads();
		assert_eq!(&hosted.kept(), slice::from_ref(new));
	}
}
