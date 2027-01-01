use {
	super::{
		Gooey, ManageIdentities,
		open_menu::{DropdownMenu, Hinted},
		repository_settings::RepositorySettings,
		session::{Loaded, Session},
	},
	crate::{
		git::{Committer, HostName, Identity, Origin, Setting, SignsWith},
		settings::Settings,
	},
	gpui::{
		App, Entity, IntoElement, ParentElement, RenderOnce, SharedString, Styled, WeakEntity, Window, div, prelude::*, px,
	},
	gpui_component::{
		ActiveTheme, Icon, Sizable,
		button::{Button, ButtonVariants},
		h_flex,
		menu::PopupMenuItem,
	},
	gpui_kit_assets::IconName,
};

/// who commits in a repository, as a line that offers the saved identities when it is clicked
#[derive(IntoElement)]
pub struct CommitterMenu {
	session: Entity<Session>,
	/// whether it stands beside a label, as a list to choose from does in the preferences
	in_a_form: bool,
}

impl CommitterMenu {
	/// how wide the name of the key of a host gets at most, which is enough for the names that openssh gives its files
	const KEY: f32 = 120.;

	pub fn new(session: &Entity<Session>) -> Self {
		Self { session: session.clone(), in_a_form: false }
	}

	/// the same line as a control with an outline, as tall as the others that stand beside a label
	pub fn in_a_form(self) -> Self {
		Self { in_a_form: true, ..self }
	}

	/// a name and an address as a commit has them
	pub fn person(name: Option<&[u8]>, email: Option<&[u8]>) -> String {
		let text = |value: &[u8]| String::from_utf8_lossy(value).into_owned();
		match (name.map(text), email.map(text)) {
			(Some(name), Some(email)) => format!("{name} <{email}>"),
			(Some(name), None) => format!("{name}, no email set"),
			(None, Some(email)) => format!("No name set <{email}>"),
			(None, None) => String::from("No name or email set"),
		}
	}

	/// what will sign the next commit, and nothing where commits are not signed
	pub fn signs_with(committer: &Committer) -> Option<SignsWith<'_>> {
		let key = committer.signs_with();
		key.filter(|_| committer.is_on(Setting::SignCommits))
	}

	/// the key that signs the next commit by a few signs, and the host that it is the key of, where it is from one
	/// a remote that is added or changed can bring another key along, and this is what says so
	fn of_host(committer: &Committer) -> Option<(String, &HostName)> {
		let Some(Origin::Host(host)) = committer.origin(Setting::SigningKey) else {
			return None;
		};
		let key = Self::signs_with(committer)?.key()?;
		Some((key.short(), host))
	}

	/// the words of the line, the key that signs, and what a longer look at the line explains
	fn line(committer: &Loaded<Committer>) -> (SharedString, Option<SignsWith<'_>>, Option<SharedString>) {
		match committer {
			Loaded::Loading => (SharedString::default(), None, None),
			Loaded::Failed(error) => {
				let words = SharedString::from(error.to_string());
				(words.clone(), None, Some(words))
			}
			Loaded::Ready(committer) => {
				let identity = &committer.identity;
				let person = Self::person(identity.name.as_deref(), identity.email.as_deref());
				let key = Self::signs_with(committer);
				let explained = match (key, Self::of_host(committer)) {
					(Some(key), Some((_, host))) => {
						format!("Commits as {person}, signed with {key}, your key for {host}")
					}
					(Some(key), None) => format!("Commits as {person}, signed with {key}"),
					(None, _) => format!("Commits as {person}, not signed"),
				};
				(person.into(), key, Some(explained.into()))
			}
		}
	}

	/// shows what a pick would write into the config of the repository, and writes it after a yes
	pub fn pick(session: &WeakEntity<Session>, identity: Option<Identity>, window: &mut Window, cx: &mut App) {
		RepositorySettings::propose(session, window, cx, |repository| async move {
			repository.identity_setup(identity.as_ref()).await
		});
	}
}

impl RenderOnce for CommitterMenu {
	fn render(self, _: &mut Window, cx: &mut App) -> impl IntoElement {
		let theme = cx.theme();
		let committer = &self.session.read(cx).committer;
		let (words, key, explained) = Self::line(committer);
		let sign = key.map(|_| Icon::new(IconName::CircleCheck).xsmall().flex_none().text_color(theme.success));
		let of_host = committer.ready().and_then(Self::of_host).map(|(key, _)| {
			// a file can have any name, and the person and the arrow of the menu need their room
			div()
				.debug_selector(|| String::from("key-of-host"))
				.flex_none()
				.max_w(px(Self::KEY))
				.truncate()
				.text_xs()
				.text_color(theme.muted_foreground)
				.child(key)
		});
		let session = self.session.downgrade();
		let button = Button::new("committer").debug_selector(|| String::from("committer")).max_w_full();
		let button = match self.in_a_form {
			true => button,
			false => button.custom(Gooey::quiet(cx)).xsmall(),
		};
		let menu = button
			.when_some(explained, |button, explained| button.named(explained))
			.child(
				h_flex()
					.min_w_0()
					.gap_1()
					.child(Icon::new(IconName::CircleUser).xsmall().flex_none())
					.child(div().min_w_0().truncate().child(words))
					.children(sign)
					.children(of_host)
					.child(Icon::new(IconName::ChevronDown).xsmall().flex_none()),
			)
			.dropdown_menu(move |menu, _, cx| {
				let identities = Settings::current(cx).identities;
				let committer = session.read_with(cx, |session, _| {
					let committer = session.committer.ready();
					committer.map(|committer| {
						let own = [Setting::Name, Setting::Email, Setting::SigningKey];
						let mut own = own.into_iter().map(|setting| committer.origin(setting));
						let is_default = !own.any(|origin| matches!(origin, Some(Origin::Repository | Origin::Another(_))));
						(committer.identity.saved(&identities).cloned(), is_default)
					})
				});
				let (saved, is_default) = committer.ok().flatten().unwrap_or_default();
				let item = |label: String, checked: bool, identity: Option<Identity>| {
					let session = session.clone();
					PopupMenuItem::new(label)
						.checked(checked)
						.on_click(move |_, window, cx| Self::pick(&session, identity.clone(), window, cx))
				};
				let menu = identities.iter().fold(menu, |menu, identity| {
					let label = format!("{} <{}>", identity.name, identity.email);
					let checked = !is_default && saved.as_ref() == Some(identity);
					menu.item(item(label, checked, Some(identity.clone())))
				});
				let menu = match identities.is_empty() {
					true => menu,
					false => menu.separator(),
				};
				menu.item(item(String::from("Use Default"), is_default, None)).item(
					PopupMenuItem::new("Manage Identities…").on_click(|_, window, cx| {
						window.dispatch_action(Box::new(ManageIdentities), cx);
					}),
				)
			});
		// in a room that is narrower than its words the line gets no wider than the room, and the name of the
		// person gives way, which it only does where everything around it may get narrower than what is in it
		div().min_w_0().child(menu)
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{CommitterMenu, Loaded},
		crate::{
			git::{HostName, Origin, SigningKey},
			sandbox::Sandbox,
			ui::{repository_settings::RepositorySettings, session::Session},
			vcs::Failure,
		},
		gpui::{
			AppContext, Context, Entity, IntoElement, ParentElement, Render, Styled, TestAppContext, Window, div, prelude::*,
			px,
		},
		gpui_component::{Root, h_flex},
		std::{
			thread,
			time::{Duration, Instant},
		},
	};

	#[test]
	fn line_test_nothing_is_claimed_about_a_committer_that_git_did_not_name() {
		assert_eq!(CommitterMenu::line(&Loaded::Loading), (Default::default(), None, None));
		let failed = Loaded::Failed(Failure::AuthorSetApart);
		let error = Failure::AuthorSetApart.to_string();
		let (words, key, explained) = CommitterMenu::line(&failed);
		assert_eq!((&*words, key), (&*error, None));
		assert_eq!(explained.as_deref(), Some(&*error));
	}

	#[test]
	fn line_test_gpg_signs_too_and_is_said_with_or_without_a_key_in_the_settings() {
		let sandbox = Sandbox::new();
		sandbox.configured_for_me("user.name", "Me");
		sandbox.configured_for_me("user.email", "me@example.invalid");
		sandbox.configured_for_me("commit.gpgSign", "true");
		let explained = || {
			let committer = smol::block_on(sandbox.signing().committer());
			let committer = Loaded::Ready(committer.expect("a committer"));
			let (_, key, said) = CommitterMenu::line(&committer);
			assert!(key.is_some());
			String::from(&*said.expect("words"))
		};
		assert_eq!(explained(), "Commits as Me <me@example.invalid>, signed with the GPG key for this name and email");
		sandbox.configured_for_me("user.signingKey", "E8E8E8E8E8E8E8E8");
		assert_eq!(explained(), "Commits as Me <me@example.invalid>, signed with the GPG key E8E8E8E8E8E8E8E8");
	}

	#[test]
	fn line_test_a_key_that_does_not_sign_commits_is_not_said_to_sign() {
		let sandbox = Sandbox::new();
		sandbox.configured_for_me("user.name", "Me");
		sandbox.configured_for_me("user.email", "me@example.invalid");
		sandbox.configured_for_me("gpg.format", "ssh");
		sandbox.configured_for_me("user.signingKey", "/keys/id.pub");
		for (signs, explained) in [
			("false", "Commits as Me <me@example.invalid>, not signed"),
			("true", "Commits as Me <me@example.invalid>, signed with /keys/id.pub"),
		] {
			sandbox.configured_for_me("commit.gpgSign", signs);
			let committer = smol::block_on(sandbox.signing().committer());
			let committer = Loaded::Ready(committer.expect("a committer"));
			let (words, key, said) = CommitterMenu::line(&committer);
			assert_eq!(&*words, "Me <me@example.invalid>");
			assert_eq!((key.is_some(), said.as_deref()), (signs == "true", Some(explained)));
		}
	}

	#[test]
	fn line_test_key_of_a_host_is_named_with_its_host_and_no_other_key_is() {
		let sandbox = Sandbox::new();
		sandbox.configured_for_me("user.name", "Me");
		sandbox.configured_for_me("user.email", "me@example.invalid");
		sandbox.configured_for_me("user.signingKey", "/keys/usual.pub");
		sandbox.configured_for_me("gpg.format", "ssh");
		sandbox.configured_for_me("commit.gpgSign", "true");
		let key = sandbox.key_file("id_p384");
		sandbox.sign_on("github.com", Some(SigningKey::from(&key))).expect("written");
		let gpg = SigningKey::Gpg { gpg: String::from("0123456789ABCDEF0123456789ABCDEF0123ABCD") };
		sandbox.sign_on("tangled.org", Some(gpg)).expect("written");
		let folder = sandbox.repository("on a host");
		let line = |address: &'static str| {
			sandbox.set(&folder, "remote.origin.url", address);
			let committer = smol::block_on(sandbox.open(&folder).committer());
			let committer = committer.expect("a committer");
			let of_host = CommitterMenu::of_host(&committer);
			let of_host = of_host.map(|(key, host)| (key, host.to_string()));
			let (_, _, said) = CommitterMenu::line(&Loaded::Ready(committer));
			(of_host, String::from(&*said.expect("words")))
		};
		assert_eq!(
			line("git@github.com:me/r.git"),
			(
				Some((String::from("id_p384"), String::from("github.com"))),
				format!("Commits as Me <me@example.invalid>, signed with {}, your key for github.com", key.display())
			)
		);
		assert_eq!(
			line("https://tangled.org/me/r"),
			(
				Some((String::from("0123ABCD"), String::from("tangled.org"))),
				String::from(
					"Commits as Me <me@example.invalid>, signed with the GPG key 0123456789ABCDEF0123456789ABCDEF0123ABCD, your key for tangled.org"
				)
			)
		);
		assert_eq!(
			line("git@other.net:me/r.git"),
			(None, String::from("Commits as Me <me@example.invalid>, signed with /keys/usual.pub"))
		);
		// a key of the repository is the repository's, whatever host it is on
		sandbox.set(&folder, "user.signingKey", "/keys/own.pub");
		sandbox.set(&folder, "gpg.format", "ssh");
		let (of_host, _) = line("git@github.com:me/r.git");
		assert_eq!(of_host, None);
		let host = Origin::Host(HostName::named("github.com"));
		assert_eq!(RepositorySettings::origin(Some(&host)), "Your key for github.com, from the Hosts tab of Preferences");
	}

	/// the line in a room of a set width, as the commit area gives it one
	struct Room(Entity<Session>);

	impl Render for Room {
		fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
			let line = h_flex().child(CommitterMenu::new(&self.0));
			div().debug_selector(|| String::from("room")).w(px(300.)).child(line)
		}
	}

	#[test]
	fn render_test_long_names_of_a_person_and_of_the_key_of_a_host_leave_the_line_in_its_room() {
		let sandbox = Sandbox::new();
		// nothing is committed here, so git starts nothing to sign with
		let folder = sandbox.repository("narrow");
		sandbox.set(&folder, "remote.origin.url", "git@github.com:me/r.git");
		sandbox.configured_for_me("user.name", "A Long Name ".repeat(10));
		sandbox.configured_for_me("user.email", "me@example.invalid");
		sandbox.configured_for_me("commit.gpgSign", "true");
		let key = sandbox.key_file(&"id_long".repeat(30));
		sandbox.sign_on("github.com", Some(SigningKey::from(&key))).expect("written");
		let repository = sandbox.open(&folder);
		let mut app = TestAppContext::single();
		app.update(gpui_component::init);
		let (_, cx) = app.add_window_view(|window, cx| {
			let session = cx.new(|cx| Session::new(repository, cx));
			Root::new(cx.new(|_| Room(session)), window, cx)
		});
		let began = Instant::now();
		let key = loop {
			cx.update(|window, _| window.refresh());
			cx.run_until_parked();
			if let Some(key) = cx.debug_bounds("key-of-host") {
				break key;
			}
			assert!(began.elapsed() < Duration::from_secs(20), "never named");
			thread::sleep(Duration::from_millis(5));
		};
		let room = cx.debug_bounds("room").expect("the room");
		let line = cx.debug_bounds("committer").expect("the line");
		assert!(room.left() <= line.left() && line.right() <= room.right(), "{line:?} in {room:?}");
		assert!(key.size.width <= px(120.), "{key:?}");
		// behind the key the arrow of the menu has its place in the line
		assert!(line.left() < key.left() && key.right() + px(12.) < line.right(), "{key:?} in {line:?}");
	}
}
