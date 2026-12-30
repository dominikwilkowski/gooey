use {
	super::setting_changes::{AtHome, SettingChanges},
	crate::git::{HostChange, HostKey},
	gpui::{AnyElement, App, IntoElement, ParentElement, SharedString, Styled, Window, div, prelude::*},
	gpui_component::{ActiveTheme, v_flex},
	std::rc::Rc,
};

/// the sheet that shows what a key for one host would write, before anything is written
pub struct HostChanges;

impl HostChanges {
	/// what holds for the lines that a file of my own gets once
	const STAYS: &'static str = "They stay if you undo this change, but don't do anything without Gooey's key files.";
	const SIGNS_NOTHING: &'static str =
		"\u{201c}Sign commits\u{201d} is off in the Signing tab, so nothing gets signed yet.";

	/// what is said about the change beside the key itself, sentence by sentence
	fn notes(change: &HostChange) -> Vec<String> {
		let host = &change.host;
		match &change.key {
			HostKey::LogsIn(None) | HostKey::Signs(None) => Vec::new(),
			HostKey::LogsIn(Some(_)) => vec![
				format!(
					"Terminal will use this key for {host} too, and won't try any others. Make sure its public key is on your {host} account first."
				),
				String::from("Repositories with a custom SSH command in their Git settings will also try this key."),
			],
			HostKey::Signs(Some(_)) => {
				let always = format!("Every repository with a remote on {host} signs with this key, unless it has its own.");
				// git reads the key of a repository with the format of the host, where the repository names none
				let leaves_gpg = change.leaves_gpg.then(|| {
					String::from(
						"Commits there will be signed with SSH, not GPG. A repository there with its own GPG key also needs gpg.format = openpgp.",
					)
				});
				let signs_nothing = change.signs_nothing.then(|| String::from(Self::SIGNS_NOTHING));
				let has_conditions = change.has_conditions.then(|| {
					format!(
						"Your global Git settings have their own rules for some folders or URLs (includeIf). The key for {host} overrides a signing key from a rule above Gooey's includeIf, but not from one below it. To sign with another key in such a repository, choose it in that repository's Settings."
					)
				});
				let more = [leaves_gpg, signs_nothing, has_conditions];
				[Some(always)].into_iter().chain(more).flatten().collect()
			}
		}
	}

	/// where the change is written, or what holds again once the host has no key of its own
	fn place(change: &HostChange) -> String {
		let file = AtHome(change.file());
		// a file that does not count goes too, and then nothing changes but that
		let removes = match change.takes_away() {
			true => format!("This removes {file}. "),
			false => String::new(),
		};
		match &change.key {
			HostKey::LogsIn(None) if change.own_decides => {
				format!("{removes}SSH uses your own ~/.ssh/config.")
			}
			HostKey::LogsIn(None) => format!("{removes}SSH tries each key it finds."),
			HostKey::Signs(None) => {
				format!("{removes}Commits there are signed with your usual key.")
			}
			HostKey::LogsIn(Some(_)) | HostKey::Signs(Some(_)) => {
				format!("This choice is saved in {file}.")
			}
		}
	}

	/// what a file of my own gets once, or what moves in it, in words
	fn lead_words(change: &HostChange) -> Option<String> {
		let (file, _) = change.leads.as_ref()?;
		Some(match (&change.key, change.lead_moves) {
			(HostKey::LogsIn(_), _) => format!("These lines are added once to the top of {}. {}", AtHome(file), Self::STAYS),
			(HostKey::Signs(_), false) => {
				format!("These lines are added once to the end of your Git config, {}. {}", AtHome(file), Self::STAYS)
			}
			(HostKey::Signs(_), true) => format!(
				"In your Git config, {}, a signing key or format now comes after these lines and overrides every host's key. Gooey moves the lines to the end, so each host signs with its own key again. They stay there if you undo this change.",
				AtHome(file)
			),
		})
	}

	/// the words about a file of my own, and then the lines themselves
	fn lead(change: &HostChange, cx: &App) -> Option<AnyElement> {
		let (words, (_, lines)) = (Self::lead_words(change)?, change.leads.as_ref()?);
		let theme = cx.theme();
		// a tab has no width of its own in a line of text
		let lines = lines.trim_end().replace('\t', "    ");
		let lines = div()
			.debug_selector(|| String::from("lead"))
			.p_2()
			.rounded(theme.radius)
			.bg(theme.muted)
			.font_family(theme.mono_font_family.clone())
			.text_xs()
			.child(lines);
		Some(v_flex().gap_1().child(words).child(lines).into_any_element())
	}

	/// shows the change and hands it on after a yes, with the key as the menu named it and with what the cell said
	/// until now
	pub fn ask(
		change: HostChange,
		(new, old): (SharedString, SharedString),
		window: &mut Window,
		cx: &mut App,
		yes: impl FnOnce(HostChange, &mut App) + 'static,
	) {
		let (title, place) = (change.title(), Self::place(&change));
		let label = match &change.key {
			HostKey::LogsIn(_) => "Log in with",
			HostKey::Signs(_) => "Sign with",
		};
		let change = Rc::new(change);
		let shown = change.clone();
		let content = move |cx: &App| {
			let row = SettingChanges::row(label, String::from(&*new), String::from(&*old), cx);
			let notes = Self::notes(&shown).into_iter().map(|note| div().child(note));
			v_flex().gap_2().child(row).children(Self::lead(&shown, cx)).children(notes).into_any_element()
		};
		SettingChanges::sheet(title, place.into(), window, cx, content, move |cx| yes(HostChange::clone(&change), cx));
	}
}

#[cfg(test)]
mod tests {
	use {
		super::HostChanges,
		crate::{
			git::{GpgKey, HostChange, HostKey, HostName, LoginKey, SigningKey},
			sandbox::Sandbox,
		},
		std::fs,
	};

	impl Sandbox {
		fn host_change(&self, key: HostKey) -> HostChange {
			let host = HostName::named("github.com");
			smol::block_on(self.signing().host_change(&host, key)).expect("shown")
		}
	}

	#[test]
	fn notes_test_sheet_says_what_a_key_to_log_in_with_means_and_none_of_it_for_the_default() {
		let sandbox = Sandbox::with_own_ssh();
		let key = sandbox.key_file("id_github");
		let key = LoginKey::beside(&key).expect("a key");
		let change = sandbox.host_change(HostKey::LogsIn(Some(key)));
		let small = sandbox.root().join("home/.ssh/gooey/github.com.conf");
		assert_eq!(HostChanges::place(&change), format!("This choice is saved in {}.", small.display()));
		assert_eq!(
			HostChanges::notes(&change),
			[
				"Terminal will use this key for github.com too, and won't try any others. Make sure its public key is on your github.com account first.",
				"Repositories with a custom SSH command in their Git settings will also try this key.",
			]
		);
		let default = sandbox.host_change(HostKey::LogsIn(None));
		assert_eq!(HostChanges::place(&default), "SSH tries each key it finds.");
		assert_eq!(HostChanges::notes(&default), [""; 0]);
		// with a key file of the host there, the sheet names the file that goes
		smol::block_on(sandbox.signing().set_host_key(&change)).expect("written");
		let default = sandbox.host_change(HostKey::LogsIn(None));
		assert_eq!(HostChanges::place(&default), format!("This removes {}. SSH tries each key it finds.", small.display()));
	}

	#[test]
	fn lead_words_test_lines_that_move_are_never_called_new_and_lines_in_place_are_not_named() {
		let sandbox = Sandbox::new();
		let key = SigningKey::from(sandbox.key_file("id_p384"));
		let config = sandbox.root().join("home/.gitconfig");
		let key = || HostKey::Signs(Some(key.clone()));
		let first = sandbox.host_change(key());
		assert_eq!(
			HostChanges::lead_words(&first),
			Some(format!(
				"These lines are added once to the end of your Git config, {}. They stay if you undo this change, but don't do anything without Gooey's key files.",
				config.display()
			))
		);
		smol::block_on(sandbox.signing().set_host_key(&first)).expect("written");
		let other = SigningKey::from(sandbox.key_file("id_other"));
		let other = || HostKey::Signs(Some(other.clone()));
		assert_eq!(HostChanges::lead_words(&sandbox.host_change(other())), None);
		// a terminal writes a format behind the lines, which then wins over the key of every host
		let led = fs::read_to_string(&config).expect("readable");
		fs::write(&config, format!("{led}[gpg]\n\tformat = openpgp\n")).expect("written");
		assert_eq!(
			HostChanges::lead_words(&sandbox.host_change(other())),
			Some(format!(
				"In your Git config, {}, a signing key or format now comes after these lines and overrides every host's key. Gooey moves the lines to the end, so each host signs with its own key again. They stay there if you undo this change.",
				config.display()
			))
		);
		// taking a key away moves nothing
		assert_eq!(HostChanges::lead_words(&sandbox.host_change(HostKey::Signs(None))), None);
	}

	#[test]
	fn notes_test_sheet_says_only_what_is_true_of_this_signing_key_on_this_mac() {
		let sandbox = Sandbox::new();
		let key = SigningKey::from(sandbox.key_file("id_p384"));
		let always = "Every repository with a remote on github.com signs with this key, unless it has its own.";
		let off = "\u{201c}Sign commits\u{201d} is off in the Signing tab, so nothing gets signed yet.";
		let change = sandbox.host_change(HostKey::Signs(Some(key.clone())));
		assert_eq!(HostChanges::notes(&change), [always, off]);
		let small = sandbox.root().join("home/.config/git/gooey/github.com.conf");
		assert_eq!(HostChanges::place(&change), format!("This choice is saved in {}.", small.display()));
		// gpg as the usual key, which signs, and a condition of my own
		sandbox.configured_for_me("user.signingKey", GpgKey::FINGERPRINT);
		sandbox.configured_for_me("commit.gpgSign", "true");
		let leaves = "Commits there will be signed with SSH, not GPG. A repository there with its own GPG key also needs gpg.format = openpgp.";
		let change = sandbox.host_change(HostKey::Signs(Some(key.clone())));
		assert_eq!(HostChanges::notes(&change), [always, leaves]);
		let mine = sandbox.root().join("home/.gitconfig");
		let before = fs::read_to_string(&mine).expect("readable");
		let work = "[includeIf \"gitdir:~/work/\"]\n\tpath = ~/.gitconfig-work\n";
		fs::write(&mine, format!("{before}{work}")).expect("written");
		let conditions = "Your global Git settings have their own rules for some folders or URLs (includeIf). The key for github.com overrides a signing key from a rule above Gooey's includeIf, but not from one below it. To sign with another key in such a repository, choose it in that repository's Settings.";
		let change = sandbox.host_change(HostKey::Signs(Some(key)));
		assert_eq!(HostChanges::notes(&change), [always, leaves, conditions]);
		let gpg = SigningKey::Gpg { gpg: String::from(GpgKey::FINGERPRINT) };
		let change = sandbox.host_change(HostKey::Signs(Some(gpg)));
		assert_eq!(HostChanges::notes(&change), [always, conditions]);
		let default = sandbox.host_change(HostKey::Signs(None));
		assert_eq!(HostChanges::place(&default), "Commits there are signed with your usual key.");
		assert_eq!(HostChanges::notes(&default), [""; 0]);
		smol::block_on(sandbox.signing().set_host_key(&change)).expect("written");
		let default = sandbox.host_change(HostKey::Signs(None));
		assert_eq!(
			HostChanges::place(&default),
			format!("This removes {}. Commits there are signed with your usual key.", small.display())
		);
	}

	#[test]
	fn notes_test_rule_of_mine_wins_and_loses_where_the_sheet_says_so() {
		for (stands, claim) in [
			("above", "The key for github.com overrides a signing key from a rule above Gooey's includeIf"),
			("below", "but not from one below it"),
		] {
			let sandbox = Sandbox::new();
			let first = SigningKey::from(sandbox.key_file("id_first"));
			let first = sandbox.host_change(HostKey::Signs(Some(first)));
			smol::block_on(sandbox.signing().set_host_key(&first)).expect("written");
			let work = sandbox.root().join("home/work.conf");
			fs::write(&work, "[user]\n\tsigningKey = /k/work.pub\n").expect("written");
			let mine = sandbox.root().join("home/.gitconfig");
			let led = fs::read_to_string(&mine).expect("readable");
			let rule = format!("[includeIf \"hasconfig:remote.*.url:git@github.com:*/**\"]\n\tpath = {}\n", work.display());
			let written = match stands {
				"above" => format!("{rule}{led}"),
				_ => format!("{led}{rule}"),
			};
			fs::write(&mine, written).expect("written");
			let second = sandbox.key_file("id_second");
			let change = sandbox.host_change(HostKey::Signs(Some(SigningKey::from(&second))));
			let notes = HostChanges::notes(&change).join(" ");
			assert!(notes.contains(claim), "{stands}: {notes}");
			smol::block_on(sandbox.signing().set_host_key(&change)).expect("written");
			let (signs, _) = sandbox.signs_with(&["git@github.com:o/r"]);
			let expected = match stands {
				"above" => second.to_str().expect("text"),
				_ => "/k/work.pub",
			};
			assert_eq!(signs, expected, "{stands}");
		}
	}

	#[test]
	fn place_test_default_does_not_promise_each_key_where_my_own_config_names_one() {
		let sandbox = Sandbox::with_own_ssh();
		let (key, mine) = (sandbox.key_file("id_github"), sandbox.key_file("id_mine"));
		sandbox.log_in("github.com", Some(&key)).expect("written");
		let config = sandbox.root().join("home/.ssh/config");
		let led = fs::read_to_string(&config).expect("readable");
		let own = mine.with_extension("");
		let own = format!("Host github.com\n\tIdentityFile {}\n", own.display());
		fs::write(&config, format!("{led}{own}")).expect("written");
		// the menu offers any key here, because the file of the app can go, and ssh then keeps to my own line
		let default = sandbox.host_change(HostKey::LogsIn(None));
		let place = HostChanges::place(&default);
		assert!(!place.contains("SSH tries each key it finds"), "{place}");
	}
}
