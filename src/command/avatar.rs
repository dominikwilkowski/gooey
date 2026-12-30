use {
	super::{Cached, DownloadError, Runner},
	std::{fs, path::Path},
};

/// the pictures of authors
impl Runner {
	pub(super) const AVATARS_AT_ONCE: usize = 4;

	/// what is kept of an earlier answer, which is empty where the answer was that there is no picture
	fn kept_avatar(file: &Path) -> Option<Vec<u8>> {
		Self::is_fresh(file, Cached::Avatars.lasts()).then(|| fs::read(file).ok())?
	}

	/// the picture that stands at an address, fetched a few at a time and only where it is not kept already
	/// nothing where there is none, and where it can't be had now, which is not kept
	pub async fn avatar(&self, folder: &Path, address: &str) -> Option<Vec<u8>> {
		let file = self.cached(Cached::Avatars, address)?;
		let picture = match Self::kept_avatar(&file) {
			Some(kept) => kept,
			None => {
				let _slot = self.avatar_slots.acquire().await;
				let picture = match self.download(folder, address).await {
					Err(DownloadError::Failed) => return None,
					answer => answer.unwrap_or_default(),
				};
				Self::keep(&file, &picture);
				picture
			}
		};
		(!picture.is_empty()).then_some(picture)
	}
}

#[cfg(test)]
mod tests {
	use {
		crate::sandbox::Sandbox,
		smol::{Timer, future},
		std::{
			fs::{self, File},
			path::PathBuf,
			thread,
			time::{Duration, Instant, SystemTime},
		},
	};

	impl Sandbox {
		/// a curl that writes down each address and says or writes what the script makes of it
		pub(in crate::command) fn set_avatars(&self, script: &str) {
			self.set_curl(&format!(
				"while [ \"$1\" != --output ]; do shift; done; echo \"$4\" >> \"$(dirname \"$0\")/asked\"; {script}"
			));
		}

		pub(in crate::command) fn avatar(&self, address: &str) -> Option<Vec<u8>> {
			smol::block_on(self.runner().avatar(self.root(), address))
		}

		pub(in crate::command) fn asked(&self) -> Vec<String> {
			let asked = fs::read_to_string(self.root().join("asked")).unwrap_or_default();
			asked.lines().map(String::from).collect()
		}

		pub fn kept_avatars(&self) -> Vec<PathBuf> {
			let folder = self.root().join("home/Library/Caches/Gooey/avatars");
			let files = fs::read_dir(folder).into_iter().flatten();
			files.map(|file| file.expect("a file").path()).collect()
		}
	}

	const ADDRESS: &str = "https://a.example/u/1?s=80";
	const NOT_THERE: &str = "echo 'curl: (22) The requested URL returned error: 404' >&2; exit 22";

	#[test]
	fn avatar_test_picture_and_the_answer_that_there_is_none_are_asked_for_once_in_thirty_days() {
		for (script, expected) in [("printf PIXELS > \"$2\"", Some(b"PIXELS".to_vec())), (NOT_THERE, None)] {
			let sandbox = Sandbox::new();
			sandbox.set_avatars(script);
			for _ in 0..3 {
				assert_eq!(sandbox.avatar(ADDRESS), expected, "{script}");
			}
			assert_eq!(sandbox.asked(), [ADDRESS], "{script}");
			// one file in the folder for caches of my home, whose name says nothing about the address
			let kept = sandbox.kept_avatars();
			assert_eq!(kept.len(), 1, "{script}");
			let name = kept[0].file_name().expect("a name").to_string_lossy();
			assert!(name.len() == 16 && name.bytes().all(|digit| digit.is_ascii_hexdigit()));
			let days = |days: u64| {
				let file = File::options().write(true).open(&kept[0]).expect("a file");
				let written = SystemTime::now() - Duration::from_secs(days * 24 * 60 * 60);
				file.set_modified(written).expect("a date");
			};
			days(29);
			assert_eq!(sandbox.avatar(ADDRESS), expected, "{script}");
			assert_eq!(sandbox.asked().len(), 1, "{script}");
			days(31);
			assert_eq!(sandbox.avatar(ADDRESS), expected, "{script}");
			assert_eq!(sandbox.asked().len(), 2, "{script}");
		}
	}

	#[test]
	fn avatar_test_no_network_and_a_server_in_trouble_are_not_kept_as_no_picture() {
		for script in [
			"echo 'curl: (6) Could not resolve host: a.example' >&2; exit 6",
			"echo 'curl: (22) The requested URL returned error: 429' >&2; exit 22",
			"echo 'curl: (22) The requested URL returned error: 503' >&2; exit 22",
			// half a picture before the line went dead
			"printf HALF > \"$2\"; exit 28",
		] {
			let sandbox = Sandbox::new();
			sandbox.set_avatars(script);
			assert_eq!(sandbox.avatar(ADDRESS), None, "{script}");
			assert_eq!(sandbox.kept_avatars().len(), 0, "{script}");
			// the next start has a network
			sandbox.set_avatars("printf PIXELS > \"$2\"");
			assert_eq!(sandbox.avatar(ADDRESS).as_deref(), Some(&b"PIXELS"[..]), "{script}");
		}
	}

	#[test]
	fn avatar_test_only_a_few_are_fetched_at_once_and_a_kept_one_waits_for_none() {
		let sandbox = Sandbox::new();
		sandbox.set_avatars("printf PIXELS > \"$2\"");
		assert!(sandbox.avatar(ADDRESS).is_some());
		// no answer before the test lets them go, so that how fast they start doesn't matter
		sandbox.set_avatars(&format!(
			"cd \"$(dirname \"$0\")\"; mkdir -p running; mkdir running/$$; ls running | wc -l >> most; {}; printf PIXELS > \"$2\"; rmdir running/$$",
			Sandbox::waits_while("[ ! -e answers ]")
		));
		let most = || fs::read_to_string(sandbox.root().join("most")).unwrap_or_default();
		let addresses = (0..12).map(|number| format!("https://a.example/{number}"));
		let addresses = addresses.collect::<Vec<_>>();
		thread::scope(|scope| {
			for address in &addresses {
				scope.spawn(|| assert!(sandbox.avatar(address).is_some()));
			}
			let began = Instant::now();
			while most().lines().count() < 4 && began.elapsed() < Duration::from_secs(20) {
				thread::sleep(Duration::from_millis(5));
			}
			// a while longer, in which one too many would show up
			thread::sleep(Duration::from_millis(200));
			fs::write(sandbox.root().join("answers"), "").expect("written");
		});
		let most = most();
		let most = most.lines().filter_map(|line| line.trim().parse::<usize>().ok());
		assert_eq!(most.max(), Some(4));
		// while slow servers hold every slot
		let held = [(); 4].map(|()| sandbox.runner().avatar_slots.try_acquire());
		assert!(held.iter().all(Option::is_some));
		let kept = sandbox.runner().avatar(sandbox.root(), ADDRESS);
		let too_long = async {
			Timer::after(Duration::from_secs(20)).await;
			None
		};
		assert!(smol::block_on(future::or(kept, too_long)).is_some());
	}

	#[test]
	fn avatar_test_picture_older_than_thirty_days_leaves_the_disk_also_when_nobody_asks_for_it_again() {
		let sandbox = Sandbox::new();
		sandbox.set_avatars("printf PIXELS > \"$2\"");
		assert!(sandbox.avatar(ADDRESS).is_some());
		let old = sandbox.kept_avatars().remove(0);
		let written = SystemTime::now() - Duration::from_secs(31 * 24 * 60 * 60);
		let file = File::options().write(true).open(&old).expect("a file");
		file.set_modified(written).expect("a date");
		// what a start of the app clears away, and then somebody else is looked at
		sandbox.runner().clear_downloads();
		assert!(sandbox.avatar("https://a.example/u/2?s=80").is_some());
		assert!(!old.exists(), "it stays for good");
		assert_eq!(sandbox.kept_avatars().len(), 1);
	}
}
