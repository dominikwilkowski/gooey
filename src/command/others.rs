use {
	super::{Invocation, Runner},
	crate::vcs::Failure,
	rustix::{
		io::Errno,
		process::{Pid, test_kill_process},
	},
	smol::{Timer, fs},
	std::{path::Path, process, time::Duration},
};

/// programs that somebody else started, which the app waits for and never ends
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Others(Vec<Pid>);

impl Others {
	/// how long the app rests between two looks
	const REST: Duration = Duration::from_millis(250);

	/// every jj that others run in a folder or somewhere below it, and nothing where none runs there
	/// an own jj that starts git is there twice for a moment, and the second one has become that git by the next look
	pub async fn running_jj(runner: &Runner, folder: &Path) -> Result<Option<Self>, Failure> {
		let mut others = Self::seen(runner, folder).await?;
		if !others.0.is_empty() {
			let still_there = Self::seen(runner, folder).await?;
			others.0.retain(|process| still_there.0.contains(process));
		}
		Ok((!others.0.is_empty()).then_some(others))
	}

	async fn seen(runner: &Runner, folder: &Path) -> Result<Self, Failure> {
		let outcome = runner.run(Invocation::running_jj(folder)).await.map_err(Failure::Run)?;
		// it ends with 1 where it found none, and also where it was asked for something that it doesn't know
		if !outcome.succeeded() && (outcome.exit != Some(1) || !outcome.errors.is_empty()) {
			return Err(Failure::Refused(outcome));
		}
		// the system names the real folder, and a repository can be opened through a link
		let folder = fs::canonicalize(folder).await.map_err(|error| Failure::FileUnreadable(error.kind()))?;
		Ok(Self::parse(&String::from_utf8_lossy(&outcome.output), &folder, process::id()))
	}

	/// one line for each thing, which begins with a letter: a process, who started it and the folder that it works in
	fn parse(output: &str, folder: &Path, own: u32) -> Self {
		// a backslash in a name comes as two
		let folder = folder.to_string_lossy().replace('\\', "\\\\");
		let (mut others, mut process, mut is_own) = (Vec::new(), None, false);
		for line in output.lines() {
			if let Some(id) = line.strip_prefix('p') {
				(process, is_own) = (id.parse().ok().and_then(Pid::from_raw), false);
			} else if let Some(parent) = line.strip_prefix('R') {
				is_own = parent.parse() == Ok(own);
			} else if let Some(works_in) = line.strip_prefix('n') {
				others.extend(process.filter(|_| !is_own && Path::new(works_in).starts_with(&folder)));
			}
		}
		Self(others)
	}

	/// waits until none of them runs anymore, without a command, which would be in the activity log for each look
	pub async fn gone(&self) {
		for process in &self.0 {
			// any other answer is about one that is still there
			while test_kill_process(*process) != Err(Errno::SRCH) {
				Timer::after(Self::REST).await;
			}
		}
	}
}

#[cfg(test)]
mod tests {
	use {super::Others, std::path::Path};

	#[test]
	fn running_jj_test_only_one_of_somebody_else_in_the_folder_counts() {
		let said = "p10\nR1\nfcwd\nn/top/a\\\\b\np11\nR99\nfcwd\nn/top/a\\\\b\np12\nR1\nfcwd\nn/top/a\\\\b/below\np13\nR1\nfcwd\nn/top/a\\\\bc\np14\nR1\nfcwd\nn/top\n";
		let Others(others) = Others::parse(said, Path::new("/top/a\\b"), 99);
		let others = others.iter().map(|process| process.as_raw_nonzero().get()).collect::<Vec<_>>();
		assert_eq!(others, [10, 12]);
		assert_eq!(Others::parse("", Path::new("/top"), 99), Others(Vec::new()));
	}
}
