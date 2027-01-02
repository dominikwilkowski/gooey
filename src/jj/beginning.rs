use {
	super::Repository,
	crate::{
		command::{Effect, Invocation},
		git,
		vcs::{Failure, References},
	},
	smol::{fs, future},
	std::{
		collections::{BTreeMap, BTreeSet},
		ffi::OsString,
		fs::File,
		io::ErrorKind,
		os::unix::ffi::OsStrExt,
		path::PathBuf,
		sync::Arc,
	},
};

impl Repository {
	/// what jj says where there is a repository of it already
	const IS_THERE: &'static [u8] = b"already exists";

	/// makes a repository of jj beside the one of git that is there, which keeps its commits and its branches
	/// jj saves the edited files into its first change at once, writes none of them, and lets go of what is staged
	pub(crate) async fn begin(git: &git::Repository, alone: File) -> Result<(), Failure> {
		let (runner, alone) = (git.runner(), Arc::new(alone));
		let followed = Self::followed(&git.references().await?);
		let init = Invocation::jj(Effect::Writes, git.folder(), &["git", "init", "--colocate"]);
		let outcome = Self::run_to_the_end(runner, init, future::pending(), Arc::clone(&alone)).await?;
		if !outcome.succeeded() {
			// half a repository would be opened in place of the one of git, and it holds nothing yet but what jj made a
			// moment ago, unless somebody else was faster
			let mut lines = outcome.errors.windows(Self::IS_THERE.len());
			if !lines.any(|words| words == Self::IS_THERE) {
				fs::remove_dir_all(git.folder().join(".jj")).await.ok();
			}
			return Err(Failure::Refused(outcome));
		}
		for (remote, names) in followed {
			let track = Invocation::jj(Effect::Writes, git.folder(), &["bookmark", "track"]);
			let track = track.option("--remote", Self::exactly(&remote));
			let track = names.iter().try_fold(track, |track, name| track.operand(Self::exactly(name)))?;
			let outcome = Self::run_to_the_end(runner, track, future::pending(), Arc::clone(&alone)).await?;
			if !outcome.succeeded() {
				return Err(Failure::Refused(outcome));
			}
		}
		Ok(())
	}

	/// the branches that go along with the one of the same name on a remote, by that remote, which jj forgets
	/// one that is behind would be moved by that, so it is left alone
	fn followed(references: &References) -> BTreeMap<OsString, Vec<OsString>> {
		let mut followed = BTreeMap::<_, Vec<_>>::new();
		for branch in &references.branches {
			let counts = branch.upstream.as_ref().and_then(|upstream| upstream.ahead_behind);
			if let Some(place) = &branch.follows
				&& place.branch.as_bytes().strip_prefix(b"refs/heads/") == Some(branch.name.as_bytes())
				&& matches!(counts, Some((_, 0)))
			{
				followed.entry(place.remote.clone()).or_default().push(branch.name.clone());
			}
		}
		followed
	}

	/// the filters of git that the rules in some files hand any file to, which jj runs none of
	pub(crate) async fn filters_in(rules: BTreeSet<PathBuf>) -> Result<Vec<String>, Failure> {
		let mut filters = Vec::new();
		for rules in rules {
			// git follows no link here
			if !fs::symlink_metadata(&rules).await.is_ok_and(|rules| rules.is_file()) {
				continue;
			}
			let rules = match fs::read(&rules).await {
				Ok(rules) => rules,
				Err(error) if error.kind() == ErrorKind::NotFound => continue,
				Err(error) => return Err(Failure::FileUnreadable(error.kind())),
			};
			let lines = rules.split(|byte| *byte == b'\n').map(<[u8]>::trim_ascii);
			let lines = lines.filter(|line| !line.starts_with(b"#"));
			let words = lines.flat_map(|line| line.split(u8::is_ascii_whitespace));
			let named = words.filter_map(|word| word.strip_prefix(b"filter="));
			filters.extend(named.map(|name| String::from_utf8_lossy(name).into_owned()));
		}
		filters.sort();
		filters.dedup();
		Ok(filters)
	}
}
