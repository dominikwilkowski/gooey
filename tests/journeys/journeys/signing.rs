use {
	super::Start,
	crate::{
		app::{App, Reached},
		journey::{Journey, Undo},
		words::Words,
		world::{Failure, Outcome, Place, World},
	},
	std::{fs, path::Path},
};

impl Start {
	/// two keys that were made for this journey, and a config with a comment and a spelling of my own
	fn keys(place: &Place) -> Outcome {
		Self::staged(place)?;
		place.make_key("id_ed25519")?;
		place.make_key("other")?;
		place.add_to_config("# my own words\n[Commit]\n\tGPGsign = no ; not yet\n")
	}

	/// the first of the keys signs every commit and counts as mine
	fn signing(place: &Place) -> Outcome {
		Self::keys(place)?;
		Journey::signs(place, "id_ed25519")?;
		Self::allows(place)
	}

	/// a list that says that the first key is mine
	fn allows(place: &Place) -> Outcome {
		let ssh = place.world.home().join(".ssh");
		let key = fs::read_to_string(ssh.join("id_ed25519.pub"))?;
		let line = format!("ada@example.com namespaces=\"git\" {key}");
		place.write_private(&ssh.join("allowed_signers"), &line)
	}

	/// a signed commit that somebody gave other words, with the signature of the old ones
	fn tampered(place: &Place) -> Outcome {
		Self::signing(place)?;
		place.git("commit --quiet --message=Honest")?;
		let repo = place.repo();
		let commit = place.ask(&repo, &["cat-file", "commit", "HEAD"])?;
		let commit = String::from_utf8_lossy(&commit).replace("Honest", "Tampered");
		let options = ["hash-object", "-t", "commit", "-w", "--stdin"];
		let commit = place.tell(&repo, &options, commit.as_bytes())?;
		let commit = String::from_utf8_lossy(&commit).trim().to_owned();
		place.git(&format!("reset --quiet --soft {commit}"))?;
		// so that a commit that comes later has no sign of its own
		place.git("config commit.gpgSign false")
	}

	/// a config that signs with the one key of gpg
	fn gpg(place: &Place) -> Outcome {
		Self::staged(place)?;
		place.world.add_gpg()?;
		Journey::signs_with_gpg(place)
	}

	/// both my own files already lead to the keys of the hosts, one of which has a key for both uses
	fn host(place: &Place) -> Outcome {
		Self::keys(place)?;
		Journey::logs_in(place, "id_ed25519")?;
		Journey::signs_there(place, "id_ed25519")
	}
}

impl Journey {
	const VERIFIED: &str = "Verified signature";
	const BAD: &str = "Bad signature";
	const HOST: &str = "example.com";
	pub(super) const MY_OWN: &str = "This changes your global Git settings, for every repository on this Mac.";

	/// what makes a key sign every commit and tag, and count
	fn signs(place: &Place, key: &str) -> Outcome {
		let ssh = place.world.home().join(".ssh");
		let ssh = ssh.to_string_lossy();
		place.git("config --global gpg.format ssh")?;
		place.git(&format!("config --global user.signingKey {ssh}/{key}.pub"))?;
		place.git("config --global commit.gpgSign true")?;
		place.git("config --global tag.gpgSign true")?;
		place.git(&format!("config --global gpg.ssh.allowedSignersFile {ssh}/allowed_signers"))
	}

	fn signs_with_gpg(place: &Place) -> Outcome {
		let key = place.world.gpg_key()?;
		place.git("config --global gpg.format openpgp")?;
		place.git(&format!("config --global user.signingKey {key}"))?;
		place.git("config --global commit.gpgSign true")?;
		place.git("config --global tag.gpgSign true")
	}

	/// the one key that the repository logs in with, whatever else openssh would try
	fn logs_in_here(place: &Place, key: &str) -> Outcome {
		let key = place.world.home().join(".ssh").join(key);
		let command =
			format!("ssh -i {} -o IdentitiesOnly=yes -o IdentityFile=none -o Tag=gooey-repository", key.display());
		let options = ["config", "core.sshCommand", &command];
		place.ask(&place.repo(), &options).map(drop)
	}

	/// a new key in the tab, which openssh makes from the command that the app shows, as it does in a terminal
	/// nobody is there to type a passphrase
	fn creates_key(app: &mut App) -> Outcome {
		Self::shows_tab(app, "Signing")?;
		app.click("Create Key…")?;
		// a name that is taken gets no command
		app.fill("File name:", "id_ed25519")?;
		app.sees("the name that is taken", |screen| screen.says("There's already a file with this name"))?;
		app.fill("File name:", "id_new")?;
		app.sees("the free name", |screen| !screen.says("There's already a file with this name"))?;
		let key = app.place.world.home().join(".ssh/id_new");
		let mut shown = app.screen.things.iter().map(|thing| &thing.words);
		let command = shown.find(|words| words.starts_with("ssh-keygen -t "));
		let Some(command) = command.cloned() else {
			return app.lost("there is no command");
		};
		if !command.ends_with(&format!("-f {}", key.display())) {
			return app.lost("the command makes another file");
		}
		let quietly = command.replacen("ssh-keygen", "ssh-keygen -q -N ''", 1);
		let mut shell = app.place.world.command(Path::new("/bin/sh"));
		let made = shell.args(["-c", &quietly]).status()?;
		if !made.success() {
			return Failure::because(format!("{quietly} failed"));
		}
		app.sees("the new key", |screen| screen.things.iter().any(|thing| thing.words == "id_new"))
	}

	/// the key that openssh logs in to the host with, and the lines that lead to it
	fn logs_in(place: &Place, key: &str) -> Outcome {
		let ssh = place.world.home().join(".ssh");
		let (host, folder) = (Self::HOST, ssh.join("gooey"));
		place.write_private(
			&folder.join(format!("{host}.conf")),
			&format!(
				"# chosen in Gooey\nMatch originalhost {host} !tagged gooey-repository\n\tIdentityFile \"{}\"\n\tIdentitiesOnly yes\n",
				ssh.join(key).display()
			),
		)?;
		place.write_private(
			&ssh.join("config"),
			&format!(
				"# Gooey: a key for each host, chosen in its preferences\nMatch all\nInclude \"{}/*.conf\"\n\n",
				folder.display()
			),
		)
	}

	/// the key that signs in every repository with a remote on the host, and the conditions that lead to it
	fn signs_there(place: &Place, key: &str) -> Outcome {
		let home = place.world.home();
		let (host, folder) = (Self::HOST, home.join(".config/git/gooey"));
		place.write_private(
			&folder.join(format!("{host}.conf")),
			&format!(
				"# chosen in Gooey\n[user]\n\tsigningKey = \"{}.pub\"\n[gpg]\n\tformat = ssh\n",
				home.join(".ssh").join(key).display()
			),
		)?;
		let conditions =
			[format!("git@{host}:*/**"), format!("*://*@{host}/**"), format!("*://*@{host}:*/**"), format!("*://{host}/**")]
				.map(|pattern| {
					format!("[includeIf \"hasconfig:remote.*.url:{pattern}\"]\n\tpath = ~/.config/git/gooey/{host}.conf\n")
				});
		fs::write(home.join(".config/git/gooey.conf"), conditions.concat())?;
		place.add_to_config("[includeIf \"hasconfig:remote.*.url:**\"]\n\tpath = ~/.config/git/gooey.conf\n")
	}

	/// the commit that is checked out shows a sign for its signature
	fn shows_sign(app: &mut App, sign: &str) -> Outcome<Reached> {
		app.choose("Show History")?;
		app.sees(sign, |screen| screen.things.iter().any(|thing| thing.words == sign))?;
		Ok(Reached::Rest)
	}

	const IN_SIGNING: Self = Self {
		start: Start::keys,
		first: |app| Self::shows_tab(app, "Signing"),
		way: |app| Self::shows_tab(app, "Signing"),
		go: |app| app.click(Words::CHANGE_SETTINGS),
		..Self::PLAIN
	};

	const IN_HOSTS: Self =
		Self { first: |app| Self::shows_tab(app, "Hosts"), way: |app| Self::shows_tab(app, "Hosts"), ..Self::IN_SIGNING };

	/// a host has no row before it has a key, so it is typed in each time
	fn adds_host(app: &mut App) -> Outcome {
		Self::shows_tab(app, "Hosts")?;
		app.fill("github.com", Self::HOST)?;
		app.click("Add Host").map(drop)
	}

	pub const SIGNING: &[Self] = &[
		Self {
			name: "set up a key that signs",
			ask: &[|app| app.click("id_ed25519").map(drop)],
			warns: &[Self::MY_OWN, "~/.ssh/id_ed25519.pub", "Before: No"],
			by_hand: |place| Self::signs(place, "id_ed25519"),
			..Self::IN_SIGNING
		},
		Self {
			name: "change the key that signs",
			start: Start::signing,
			ask: &[|app| app.click("other").map(drop)],
			warns: &[Self::MY_OWN, "~/.ssh/other.pub", "Before: ~/.ssh/id_ed25519.pub"],
			by_hand: |place| Self::signs(place, "other"),
			..Self::IN_SIGNING
		},
		Self {
			name: "stop signing commits",
			start: Start::signing,
			ask: &[|app| app.click("Sign commits").map(drop)],
			warns: &[Self::MY_OWN, "Before: Yes"],
			by_hand: |place| place.git("config --global commit.gpgSign false"),
			..Self::IN_SIGNING
		},
		Self {
			name: "create the list of allowed signers",
			ask: &[|app| app.click("Create List…").map(drop)],
			warns: &[Self::MY_OWN, "~/.ssh/allowed_signers", "Before: Not set"],
			by_hand: |place| {
				let list = place.world.home().join(".ssh/allowed_signers");
				let list = list.to_string_lossy();
				place.git(&format!("config --global gpg.ssh.allowedSignersFile {list}"))
			},
			..Self::IN_SIGNING
		},
		Self {
			name: "add my key to the allowed signers",
			start: |place| {
				Start::signing(place)?;
				Ok(fs::remove_file(place.world.home().join(".ssh/allowed_signers"))?)
			},
			go: |app| app.click("Add My Own"),
			by_hand: |place| Start::allows(place),
			undo: Undo::Never,
			..Self::IN_SIGNING
		},
		Self {
			name: "remove an allowed signer",
			start: Start::signing,
			go: |app| app.click("Remove from the list"),
			by_hand: |place| {
				let list = place.world.home().join(".ssh/allowed_signers");
				Ok(fs::write(list, "")?)
			},
			..Self::IN_SIGNING
		},
		Self {
			name: "sign a commit",
			start: Start::signing,
			ask: &[Self::SHOWS_CHANGES, |app| app.fill(Words::SUBJECT, "Hello").map(drop)],
			go: |app| app.click(Words::COMMIT)?.then(|| Self::shows_sign(app, Self::VERIFIED)),
			by_hand: |place| place.git("commit --quiet --message=Hello"),
			..Self::PLAIN
		},
		Self {
			name: "look at a tampered commit",
			start: Start::tampered,
			go: |app| {
				Self::shows_sign(app, Self::BAD)?;
				app.must_not_say(Self::VERIFIED)?;
				Ok(Reached::Rest)
			},
			undo: Undo::Never,
			..Self::PLAIN
		},
		Self {
			name: "log in to a host with a key of its own",
			first: Self::adds_host,
			ask: &[|app| {
				app.click("Any key")?;
				app.click("~/.ssh/other").map(drop)
			}],
			by_hand: |place| Self::logs_in(place, "other"),
			// the lines that lead to the keys of the hosts stay
			undo: Undo::Back(&["file home/.ssh/config"]),
			..Self::IN_HOSTS
		},
		Self {
			name: "sign for a host with a key of its own",
			first: Self::adds_host,
			ask: &[|app| {
				app.click("Your usual key")?;
				app.click("~/.ssh/other.pub").map(drop)
			}],
			by_hand: |place| Self::signs_there(place, "other"),
			undo: Undo::Back(&["file home/.gitconfig", "file home/.config/git/gooey.conf"]),
			// the draft of a small file, which the next change of the host takes away and nothing ever reads
			leaves: &["gooey-unfinished"],
			..Self::IN_HOSTS
		},
		Self {
			name: "log in to a host with another key",
			start: Start::host,
			ask: &[|app| {
				app.click("~/.ssh/id_ed25519")?;
				app.click("~/.ssh/other").map(drop)
			}],
			by_hand: |place| Self::logs_in(place, "other"),
			..Self::IN_HOSTS
		},
		Self {
			name: "sign for a host with another key",
			start: Start::host,
			ask: &[|app| {
				app.click("~/.ssh/id_ed25519.pub")?;
				app.click("~/.ssh/other.pub").map(drop)
			}],
			by_hand: |place| {
				let small = format!(".config/git/gooey/{}.conf", Self::HOST);
				let small = place.world.home().join(small);
				let old = fs::read_to_string(&small)?;
				Ok(fs::write(small, old.replace("id_ed25519", "other"))?)
			},
			..Self::IN_HOSTS
		},
		Self {
			name: "a key that signs in one repository",
			start: Start::signing,
			ask: &[|app| {
				app.click("Settings")?;
				app.click("Default#1")?;
				app.click("~/.ssh/other.pub").map(drop)
			}],
			warns: &["This only changes this repository's Git settings."],
			go: |app| app.click(Words::CHANGE_SETTINGS),
			by_hand: |place| {
				let key = place.world.home().join(".ssh/other.pub");
				place.git("config gpg.format ssh")?;
				place.git(&format!("config user.signingKey {}", key.display()))?;
				place.git("config commit.gpgSign true")?;
				place.git("config tag.gpgSign true")
			},
			..Self::PLAIN
		},
		Self {
			name: "log in with a key in one repository",
			start: Start::keys,
			ask: &[|app| {
				app.click("Settings")?;
				app.click("Default#2")?;
				app.click("~/.ssh/other").map(drop)
			}],
			warns: &["This only changes this repository's Git settings.", "Before: Not set"],
			go: |app| app.click(Words::CHANGE_SETTINGS),
			by_hand: |place| Self::logs_in_here(place, "other"),
			..Self::PLAIN
		},
		Self {
			name: "log in as every other repository does",
			start: |place| {
				Start::keys(place)?;
				Self::logs_in_here(place, "other")
			},
			ask: &[|app| {
				app.click("Settings")?;
				app.click("~/.ssh/other")?;
				app.click("Default").map(drop)
			}],
			warns: &["This only changes this repository's Git settings."],
			go: |app| app.click(Words::CHANGE_SETTINGS),
			by_hand: |place| place.git("config --unset-all core.sshCommand"),
			..Self::PLAIN
		},
		Self {
			name: "create a key and choose it",
			first: Self::creates_key,
			ask: &[|app| app.click("id_new").map(drop)],
			warns: &[Self::MY_OWN, "~/.ssh/id_new.pub"],
			by_hand: |place| Self::signs(place, "id_new"),
			// openssh makes another key each time, and none of its files is the app's to take away
			differs: &["home/.ssh/id_new"],
			undo: Undo::Back(&["home/.ssh/id_new"]),
			..Self::IN_SIGNING
		},
		Self {
			name: "choose a gpg key",
			needs: Some("gpg"),
			start: |place| {
				Start::staged(place)?;
				place.world.add_gpg()
			},
			ask: &[|app| app.click(World::GPG_NAME).map(drop)],
			warns: &[Self::MY_OWN, "Before: No"],
			by_hand: Self::signs_with_gpg,
			..Self::IN_SIGNING
		},
		Self {
			name: "commit with a gpg key",
			needs: Some("gpg"),
			start: Start::gpg,
			ask: &[Self::SHOWS_CHANGES, |app| app.fill(Words::SUBJECT, "Hello").map(drop)],
			go: |app| app.click(Words::COMMIT)?.then(|| Self::shows_sign(app, Self::VERIFIED)),
			by_hand: |place| place.git("commit --quiet --message=Hello"),
			..Self::PLAIN
		},
	];
}
