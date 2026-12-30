use {
	super::{Account, Owner, Read},
	crate::command::Redacted,
	serde::{Deserialize, Serialize},
	std::{
		fs::{self, OpenOptions},
		io::{self, Write},
		os::unix::fs::OpenOptionsExt,
		path::Path,
		sync::Mutex,
	},
};

/// what github said the last time, kept between two runs of the app so that the lists are there at once
/// it is only a copy: a file that is missing, damaged or of another version holds nothing, and that is no error
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Kept {
	version: u32,
	/// whose lists these are, because another account must see nothing of them
	pub account: Option<Account>,
	pub organizations: Vec<Account>,
	pub shelves: Vec<(Owner, Read)>,
}

impl Kept {
	/// counts up whenever a file of before would be read as something else than it was
	const VERSION: u32 = 1;

	pub fn new(account: Account, organizations: Vec<Account>, shelves: Vec<(Owner, Read)>) -> Self {
		Self { version: Self::VERSION, account: Some(account), organizations, shelves }
	}

	pub fn read(file: &Path) -> Self {
		let json = fs::read(file).ok();
		let kept = json.and_then(|json| serde_json::from_slice::<Self>(&json).ok());
		kept.filter(Self::is_sound).unwrap_or_default()
	}

	/// a name from the file becomes a part of an address just like one from github
	fn is_sound(&self) -> bool {
		let named = self.organizations.iter().map(|named| named.name.as_str());
		let owners = self.shelves.iter().filter_map(|(owner, _)| match owner {
			Owner::Organization(name) => Some(name.as_str()),
			Owner::Me | Owner::Others => None,
		});
		self.version == Self::VERSION && named.chain(owners).all(Account::is_name)
	}

	/// replaces the whole file in one step, so a crash leaves the old one or the new one, and only i can read it
	/// an address or a description with a password in it is not written down, and github hands out none
	pub fn write(mut self, file: &Path) -> io::Result<()> {
		// every window writes this file, and what one of them has not finished is not for another one to move
		static WRITING: Mutex<()> = Mutex::new(());
		let has_secret = |text: &str| Redacted::from_bytes(text.as_bytes()).removed;
		for (_, read) in &mut self.shelves {
			read.repositories.retain(|repository| !has_secret(&repository.address));
			for repository in &mut read.repositories {
				repository.description.take_if(|description| has_secret(description));
			}
		}
		let accounts = self.account.iter_mut().chain(&mut self.organizations);
		for account in accounts {
			account.picture.take_if(|picture| has_secret(picture));
		}
		if let Some(folder) = file.parent() {
			fs::create_dir_all(folder)?;
		}
		let unfinished = file.with_extension("json.unfinished");
		// held either way, also after a writer that broke, whose rest the next one removes
		let _one_at_a_time = WRITING.lock();
		// a link of this name would lead the list into another file, so nothing that is there is written to
		fs::remove_file(&unfinished).ok();
		let mut written = OpenOptions::new().write(true).create_new(true).mode(0o600).open(&unfinished)?;
		written.write_all(&serde_json::to_vec(&self)?)?;
		fs::rename(&unfinished, file)
	}
}

#[cfg(test)]
mod tests {
	use {
		super::Kept,
		crate::{
			github::{Account, HostedOrder, HostedRepository, Owner, Read},
			sandbox::{Random, Sandbox},
		},
		std::{
			fs::{self, Permissions},
			os::unix::fs::{PermissionsExt, symlink},
			thread,
		},
	};

	impl Account {
		pub fn sample(name: &str, picture: Option<&str>) -> Self {
			Self { name: String::from(name), picture: picture.map(String::from) }
		}
	}

	impl Kept {
		/// my account with one organization, and two pages of what is mine
		pub fn sample() -> Self {
			let mut read = Read::default();
			let pages = [["me/one", "me/two"], ["me/three", "me/four"]].map(|page| {
				let page = page.map(|name| HostedRepository::sample(name, Some("\u{1f980} \"}]")));
				Vec::from(page)
			});
			read.take(Vec::from(pages), HostedOrder::LastPushed, true);
			let picture = "https://avatars.githubusercontent.com/u/7?v=4";
			Self::new(
				Account::sample("me", Some(picture)),
				vec![Account::sample("team", None)],
				vec![
					(Owner::Me, read),
					(Owner::Organization(String::from("team")), Read::default()),
					(Owner::Others, Read::default()),
				],
			)
		}
	}

	#[test]
	fn write_test_what_was_kept_comes_back_from_a_file_that_only_i_can_read() {
		let sandbox = Sandbox::new();
		// the folder of the app is not there before the first start is over
		let file = sandbox.root().join("Application Support/Gooey/github.json");
		assert_eq!(Kept::read(&file), Kept::default());
		Kept::sample().write(&file).expect("written");
		assert_eq!(Kept::read(&file), Kept::sample());
		let mode = fs::metadata(&file).expect("a file").permissions().mode();
		assert_eq!(mode & 0o777, 0o600);
		// the next one takes its place as a whole, also where the one before was left open to others
		fs::set_permissions(&file, Permissions::from_mode(0o644)).expect("opened");
		let next = Kept::new(Account::sample("me", None), Vec::new(), Vec::new());
		next.clone().write(&file).expect("written");
		assert_eq!(Kept::read(&file), next);
		let mode = fs::metadata(&file).expect("a file").permissions().mode();
		assert_eq!(mode & 0o777, 0o600);
		let folder = file.parent().expect("a folder");
		let files = fs::read_dir(folder).expect("a folder").count();
		assert_eq!(files, 1, "nothing unfinished is left beside it");
	}

	#[test]
	fn read_test_file_that_is_cut_off_damaged_or_of_another_version_holds_nothing() {
		let sandbox = Sandbox::new();
		let file = sandbox.root().join("github.json");
		Kept::sample().write(&file).expect("written");
		let whole = fs::read(&file).expect("a file");
		for cut in 0..whole.len() {
			fs::write(&file, &whole[..cut]).expect("written");
			assert_eq!(Kept::read(&file), Kept::default(), "cut at {cut}");
		}
		let text = String::from_utf8(whole).expect("json");
		assert!(text.contains("\"version\":1"), "{text}");
		for damaged in [
			text.replace("\"version\":1", "\"version\":2"),
			text.replace("\"version\":1", "\"version\":0"),
			text.replace("\"version\":1,", ""),
			// a name from the file becomes a part of an address
			text.replace("{\"Organization\":\"team\"}", "{\"Organization\":\"../user\"}"),
			text.replace("\"login\":\"team\"", "\"login\":\"a?b\""),
			text.replace("\"LastPushed\"", "\"Stars\""),
			format!("{text}{text}"),
			String::from("null"),
			String::from("{}"),
			"[".repeat(1_000_000),
		] {
			fs::write(&file, &damaged).expect("written");
			let shown = damaged.chars().take(200).collect::<String>();
			assert_eq!(Kept::read(&file), Kept::default(), "{shown}");
		}
		let mut random = Random(0x6b657074);
		for _ in 0..2000 {
			let length = random.next() as usize % 300;
			let bytes = random.bytes(b"[]{}\",:\\ntrue version Me login 1\xFF\x00", length);
			fs::write(&file, bytes).expect("written");
			Kept::read(&file);
		}
		// and a folder where the file would be
		fs::remove_file(&file).expect("removed");
		fs::create_dir(&file).expect("a folder");
		assert_eq!(Kept::read(&file), Kept::default());
	}

	#[test]
	fn write_test_address_with_a_password_never_reaches_the_disk() {
		let sandbox = Sandbox::new();
		let file = sandbox.root().join("github.json");
		let secret = HostedRepository {
			address: String::from("https://me:hunter2@github.com/me/secret.git"),
			..HostedRepository::sample("me/secret", None)
		};
		let plain = HostedRepository::sample("me/plain", None);
		let mut read = Read::default();
		read.take(vec![vec![secret, plain.clone()]], HostedOrder::Name, true);
		let picture = "https://me:hunter2@avatars.githubusercontent.com/u/7";
		let kept = Kept::new(
			Account::sample("me", Some(picture)),
			vec![Account::sample("team", Some(picture))],
			vec![(Owner::Me, read)],
		);
		kept.write(&file).expect("written");
		let written = fs::read_to_string(&file).expect("a file");
		assert!(!written.contains("hunter2"), "{written}");
		let kept = Kept::read(&file);
		assert_eq!(kept.shelves[0].1.repositories, [plain]);
		assert_eq!(kept.account, Some(Account::sample("me", None)));
		assert_eq!(kept.organizations, [Account::sample("team", None)]);
	}

	#[test]
	fn write_test_link_at_the_name_of_the_unfinished_file_leads_nothing_into_another_file() {
		let sandbox = Sandbox::new();
		let file = sandbox.root().join("github.json");
		let other = sandbox.root().join("other");
		fs::write(&other, "mine").expect("written");
		symlink(&other, sandbox.root().join("github.json.unfinished")).expect("a link");
		Kept::sample().write(&file).expect("written");
		assert_eq!(fs::read_to_string(&other).expect("a file"), "mine");
		assert_eq!(Kept::read(&file), Kept::sample());
		// a folder that takes nothing is an error, and the file of before stays whole
		let folder = sandbox.root().join("closed");
		fs::create_dir(&folder).expect("a folder");
		let closed = folder.join("github.json");
		Kept::sample().write(&closed).expect("written");
		fs::set_permissions(&folder, Permissions::from_mode(0o500)).expect("closed");
		let next = Kept::new(Account::sample("you", None), Vec::new(), Vec::new());
		let refused = next.write(&closed);
		fs::set_permissions(&folder, Permissions::from_mode(0o700)).expect("open for cleanup");
		refused.expect_err("nothing can be written there");
		assert_eq!(Kept::read(&closed), Kept::sample());
	}

	#[test]
	fn write_test_description_with_a_password_or_a_token_never_reaches_the_disk() {
		let sandbox = Sandbox::new();
		let file = sandbox.root().join("github.json");
		let token = format!("ghp_{}", "a1B2".repeat(9));
		let words = format!("Clone https://me:hunter2@example.org/x.git or use {token}");
		let mut read = Read::default();
		let told = HostedRepository::sample("me/told", Some(&words));
		read.take(vec![vec![told]], HostedOrder::Name, true);
		let kept = Kept::new(Account::sample("me", None), Vec::new(), vec![(Owner::Me, read)]);
		kept.write(&file).expect("written");
		let written = fs::read_to_string(&file).expect("a file");
		assert!(!written.contains("hunter2"), "{written}");
		assert!(!written.contains(&token), "{written}");
	}

	#[test]
	fn write_test_two_windows_at_once_never_leave_half_a_file_under_the_real_name() {
		let sandbox = Sandbox::new();
		let file = sandbox.root().join("github.json");
		let names = (0..200).map(|number| format!("me/{number}"));
		let page = names.map(|name| HostedRepository::sample(&name, None));
		let mut read = Read::default();
		read.take(vec![page.collect()], HostedOrder::Name, true);
		let kept = Kept::new(Account::sample("me", None), Vec::new(), vec![(Owner::Me, read)]);
		kept.clone().write(&file).expect("written");
		let halves = thread::scope(|scope| {
			let windows = [(); 2].map(|()| {
				scope.spawn(|| {
					for _ in 0..100 {
						kept.clone().write(&file).ok();
					}
				})
			});
			let mut halves = 0;
			while windows.iter().any(|window| !window.is_finished()) {
				halves += usize::from(Kept::read(&file) != kept);
			}
			halves
		});
		assert_eq!(halves, 0, "a start in that moment finds no list");
		assert_eq!(Kept::read(&file), kept);
	}
}
