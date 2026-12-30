use {
	super::{open_menu::DropdownMenu, setting_changes::AtHome},
	crate::git::{GpgKey, PublicKey, Signing, SigningKey},
	gpui::{App, AsyncApp, IntoElement, SharedString, Styled, WeakEntity, Window, div, prelude::*, px},
	gpui_component::{Sizable, Size, button::Button, menu::PopupMenuItem},
	std::{
		path::{Path, PathBuf},
		rc::Rc,
	},
};

/// a choice as a menu shows it: its words, whether it is the one that counts, and what it stands for
pub type Choice<Chosen> = (SharedString, bool, Chosen);

/// the keys on this mac that something can sign with
#[derive(Default)]
pub struct SigningKeys {
	pub ssh: Vec<PublicKey>,
	pub gpg: Vec<GpgKey>,
}

impl SigningKeys {
	/// reads them into a view, the ones of ssh first, because gpg starts a helper and can take long
	/// keys that can't be read are said in the tab about signing, and elsewhere none of them can be chosen then
	pub async fn read<View: 'static>(
		signing: Signing,
		view: &WeakEntity<View>,
		keys: fn(&mut View) -> &mut Self,
		cx: &mut AsyncApp,
	) {
		let asked = signing.clone();
		let ssh = cx.background_spawn(async move {
			let folder = asked.keys_folder()?;
			asked.public_keys(&folder).await.ok()
		});
		let ssh = ssh.await.unwrap_or_default();
		// the view may be closed by now, here and below
		view
			.update(cx, |view, cx| {
				keys(view).ssh = ssh;
				cx.notify();
			})
			.ok();
		let gpg = cx.background_spawn(async move {
			let programs = signing.own_programs().await.unwrap_or_default();
			signing.gpg_keys(&programs).await.ok().flatten()
		});
		let gpg = gpg.await.unwrap_or_default();
		view
			.update(cx, |view, cx| {
				keys(view).gpg = gpg;
				cx.notify();
			})
			.ok();
	}

	pub fn all(&self) -> impl Iterator<Item = SigningKey> {
		let ssh = self.ssh.iter().map(|key| SigningKey::from(&key.file));
		let gpg = self.gpg.iter().map(|key| SigningKey::Gpg { gpg: key.fingerprint.clone() });
		ssh.chain(gpg)
	}

	/// the keys to log in with, named as the private half that openssh uses, with the chosen one ticked
	pub fn logins(&self, chosen: Option<&Path>) -> impl Iterator<Item = Choice<Option<PathBuf>>> {
		self.ssh.iter().map(move |key| {
			let private = key.file.with_extension("");
			let is_chosen = chosen.is_some_and(|chosen| chosen == key.file || chosen == private);
			let words = AtHome(&private).to_string();
			(words.into(), is_chosen, Some(key.file.clone()))
		})
	}

	/// a key as a person tells it from the others
	pub fn label(&self, key: &SigningKey) -> SharedString {
		let fingerprint = match key {
			SigningKey::Ssh(file) => return AtHome(file).to_string().into(),
			SigningKey::Gpg { gpg } => gpg,
		};
		let listed = self.gpg.iter().find(|key| key.fingerprint == *fingerprint);
		SharedString::from(match listed {
			Some(key) => format!("GPG key {}, {}", key.id(), key.person),
			None => format!("GPG key {fingerprint}"),
		})
	}

	/// a button that shows what is chosen and offers the others
	/// it is as wide as its place allows whatever is chosen, because a long name would run out of the window, and
	/// as tall as what stands around it, which only whoever puts it there knows
	pub fn menu<Chosen: Clone + 'static>(
		id: impl Into<SharedString>,
		shown: SharedString,
		size: Size,
		choices: Vec<Choice<Chosen>>,
		pick: impl Fn(Chosen, &mut Window, &mut App) + 'static,
	) -> impl IntoElement {
		Self::menu_as(id, shown, size, choices, pick, |button| button)
	}

	/// the same button, where its place says more about what is chosen than the words on it
	pub fn menu_as<Chosen: Clone + 'static>(
		id: impl Into<SharedString>,
		shown: SharedString,
		size: Size,
		choices: Vec<Choice<Chosen>>,
		pick: impl Fn(Chosen, &mut Window, &mut App) + 'static,
		look: impl FnOnce(Button) -> Button,
	) -> impl IntoElement {
		let (id, pick) = (id.into(), Rc::new(pick));
		let selector = id.clone();
		let button = Button::new(id)
			.debug_selector(move || String::from(&*selector))
			.label(shown)
			.with_size(size)
			.outline()
			.w_full()
			.dropdown_caret(true);
		let button = look(button).dropdown_menu(move |menu, _, _| {
			let menu = menu.scrollable(true).max_h(px(320.));
			choices.iter().fold(menu, |menu, (words, is_chosen, choice)| {
				let (pick, choice) = (pick.clone(), choice.clone());
				let item = PopupMenuItem::new(words.clone()).checked(*is_chosen);
				menu.item(item.on_click(move |_, window, cx| pick(choice.clone(), window, cx)))
			})
		});
		div().w_full().max_w(px(480.)).child(button)
	}
}

#[cfg(test)]
mod tests {
	use {
		super::SigningKeys,
		crate::sandbox::Sandbox,
		std::path::{Path, PathBuf},
	};

	#[test]
	fn logins_test_key_is_named_without_its_ending_and_ticked_for_either_half() {
		let sandbox = Sandbox::new();
		let folder = sandbox.root().join("k");
		let public = sandbox.key(&folder, "id_x", "ed25519", "");
		let ssh = smol::block_on(sandbox.signing().public_keys(&folder)).expect("keys");
		let keys = SigningKeys { ssh, gpg: Vec::new() };
		let private = folder.join("id_x");
		let listed = |chosen: Option<&Path>| {
			let choices = keys.logins(chosen);
			let choices = choices.map(|(words, is_chosen, key)| (String::from(&*words), is_chosen, key));
			choices.collect::<Vec<_>>()
		};
		let choice = |is_chosen: bool| vec![(private.display().to_string(), is_chosen, Some(public.clone()))];
		assert_eq!(listed(Some(&private)), choice(true));
		// a key that only the agent holds has no private half on the disk
		assert_eq!(listed(Some(&public)), choice(true));
		assert_eq!(listed(Some(&folder.join("id_y"))), choice(false));
		assert_eq!(listed(None), choice(false));
		assert_eq!(public, PathBuf::from(format!("{}.pub", private.display())));
	}
}
