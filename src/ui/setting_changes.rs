use {
	super::Gooey,
	crate::{
		command::Redacted,
		git::{Login, LoginKey, Setting, SettingChange, Setup, SignsWith},
	},
	gpui::{
		AnyElement, App, FontWeight, IntoElement, ParentElement, SharedString, Styled, Text, Window, div, prelude::*, px,
	},
	gpui_component::{
		ActiveTheme, WindowExt,
		button::{Button, ButtonVariants},
		dialog::DialogFooter,
		h_flex, v_flex,
	},
	std::{
		cell::Cell,
		env,
		ffi::OsStr,
		fmt::{self, Display, Formatter},
		os::unix::ffi::OsStrExt,
		path::Path,
		rc::Rc,
	},
};

/// a file as a person writes it, with `~` for my home
pub struct AtHome<'path>(pub &'path Path);

impl Display for AtHome<'_> {
	fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
		let home = env::home_dir();
		match home.and_then(|home| self.0.strip_prefix(home).ok()) {
			Some(inside) => write!(formatter, "~/{}", inside.display()),
			None => write!(formatter, "{}", self.0.display()),
		}
	}
}

/// what signs, as the end of a sentence about it
impl Display for SignsWith<'_> {
	fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
		let (kind, key) = match self {
			Self::SshFile(file) => return write!(formatter, "{}", AtHome(file)),
			Self::SshKey(text) => {
				let kind = text.split(u8::is_ascii_whitespace).next().unwrap_or_default();
				let kind = String::from_utf8_lossy(kind);
				return write!(formatter, "an SSH key written directly into the Git settings ({kind})");
			}
			Self::SshFromCommand => {
				return formatter.write_str("the SSH key that a command in the Git settings names each time");
			}
			Self::SshWithoutKey => return formatter.write_str("an SSH key, but none is chosen"),
			Self::Gpg(key) => ("GPG key", key),
			Self::X509(key) => ("X.509 certificate", key),
		};
		match key {
			Some(key) => write!(formatter, "the {kind} {}", String::from_utf8_lossy(key)),
			None => write!(formatter, "the {kind} for this name and email"),
		}
	}
}

/// what a repository logs in with, as a person says it
impl Display for Login {
	fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
		match self {
			Self::Default => formatter.write_str("Default"),
			Self::Key(key) => write!(formatter, "{}", AtHome(key.file())),
			Self::Other(command) => {
				let shown = Redacted::from_arguments(command.as_bytes());
				formatter.write_str(&String::from_utf8_lossy(&shown.bytes))
			}
		}
	}
}

/// the sheet that shows what is about to change in the settings of git, in the words of a person
pub struct SettingChanges;

impl SettingChanges {
	fn label(setting: Setting) -> &'static str {
		match setting {
			Setting::Name => "Name",
			Setting::Email => "Email",
			Setting::Format => "Sign with",
			Setting::SigningKey => "Signing key",
			Setting::SignCommits => "Sign commits",
			Setting::SignTags => "Sign tags",
			Setting::AllowedSigners => "Allowed signers",
			Setting::LogIn => "Log in with",
			Setting::KeyCommand => "Signing key from",
		}
	}

	fn value(setting: Setting, value: &[u8]) -> String {
		String::from(match (setting, value) {
			(Setting::SignCommits | Setting::SignTags, value) => match Setting::is_yes(value) {
				true => "Yes",
				false => "No",
			},
			(Setting::Format, b"ssh") => "SSH keys",
			(Setting::Format, b"openpgp") => "OpenPGP keys",
			(Setting::Format, b"x509") => "X.509 certificates",
			(Setting::SigningKey | Setting::AllowedSigners, value) => {
				return AtHome(Path::new(OsStr::from_bytes(value))).to_string();
			}
			// a command of somebody else is shown as it is, but never with a password in it
			(Setting::LogIn, value) => {
				let value = String::from_utf8_lossy(value);
				let login = LoginKey::parse(&value).map_or_else(|| Login::Other(value.into_owned()), Login::Key);
				return login.to_string();
			}
			(_, value) => return String::from_utf8_lossy(value).into_owned(),
		})
	}

	/// what a setting was and what it will be
	fn words(change: &SettingChange) -> (String, String) {
		let shown = |value: &Vec<u8>| Self::value(change.setting, value);
		let nothing = || String::from("Not set");
		// of several values git uses the last one
		let old = change.old.last().map_or_else(nothing, shown);
		(old, change.new.as_ref().map_or_else(nothing, shown))
	}

	/// one thing that changes: what it is, what it will be, and below that what it was
	pub fn row(label: &'static str, new: String, old: String, cx: &App) -> impl IntoElement + use<> {
		let muted = cx.theme().muted_foreground;
		h_flex()
			.items_start()
			.gap_3()
			.child(div().flex_none().w(px(110.)).text_right().text_color(muted).child(label))
			.child(
				v_flex()
					.flex_1()
					.min_w_0()
					.child(div().font_weight(FontWeight::MEDIUM).child(Text::new(label.into(), new.into())))
					.child(
						div()
							.text_xs()
							.text_color(muted)
							.child(Text::new(SharedString::from(format!("{label} before")).into(), format!("Before: {old}").into())),
					),
			)
	}

	/// shows the changes and hands the setup on after a yes, and asks nothing where nothing would change
	pub fn ask(setup: Setup, window: &mut Window, cx: &mut App, yes: impl FnOnce(Setup, &mut App) + 'static) {
		if setup.changes().next().is_none() {
			return;
		}
		let place = match setup.is_my_own() {
			true => "This changes your global Git settings, for every repository on this Mac.",
			false => "This only changes this repository's Git settings.",
		};
		let title = String::from(setup.title());
		let setup = Rc::new(setup);
		let shown = setup.clone();
		let content = move |cx: &App| {
			let rows = shown.changes().map(|change| {
				let (old, new) = Self::words(change);
				Self::row(Self::label(change.setting), new, old, cx)
			});
			let leaves_gpg =
				shown.leaves_gpg.then(|| String::from("Git will sign with SSH from then on, and new commits won't need GPG."));
			let keeps_hosts = shown.keeps_hosts.then(|| String::from("Hosts with their own key keep it."));
			let notes = [leaves_gpg, keeps_hosts].into_iter().flatten();
			v_flex().gap_2().children(rows).children(notes.map(|note| div().child(note))).into_any_element()
		};
		Self::sheet(title, place.into(), window, cx, content, move |cx| yes(Setup::clone(&setup), cx));
	}

	/// the sheet itself, which a change of git's settings and one of the key of a host share: what changes, where it
	/// is written, and the one button that writes it, which return presses too
	pub fn sheet(
		title: String,
		place: SharedString,
		window: &mut Window,
		cx: &mut App,
		content: impl Fn(&App) -> AnyElement + 'static,
		yes: impl FnOnce(&mut App) + 'static,
	) {
		// the sheet fades away after the yes, and must not hold on to the tab that asked meanwhile
		let yes = Cell::new(Some(yes));
		let yes = Rc::new(move |cx: &mut App| {
			if let Some(yes) = yes.take() {
				yes(cx);
			}
		});
		window.open_alert_dialog(cx, move |alert, _, cx| {
			let (agree, agreed) = (yes.clone(), yes.clone());
			alert
				.bg(Gooey::sheet(cx))
				.centered()
				.width(px(480.))
				.title(title.clone())
				.description(place.clone())
				.child(div().text_sm().child(content(cx)))
				.footer(
					DialogFooter::new().child(Gooey::cancel()).child(
						Button::new("change-settings")
							.debug_selector(|| String::from("change-settings"))
							.label("Change Settings")
							.primary()
							.on_click(move |_, window, cx| {
								window.close_dialog(cx);
								agree(cx);
							}),
					),
				)
				.on_ok(move |_, _, cx| {
					agreed(cx);
					true
				})
		});
	}
}
