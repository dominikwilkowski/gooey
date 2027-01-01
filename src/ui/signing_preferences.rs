use {
	super::{
		Gooey,
		copied::CopyButton,
		key_creation::{Ended, KeyCreation},
		off::Off,
		open_menu::Hinted,
		openssh_choice::OpenSshChoice,
		own_settings::{OwnSettings, OwnSettingsChanged},
		preferences::Preferences,
		repository_settings::RepositorySettings,
		setting_changes::AtHome,
	},
	crate::git::{
		AllowedSigners, Committer, Done, GitError, GpgKey, PublicKey, Setting, Signer, Signing, SigningKey, SignsWith,
		Switch,
	},
	gpui::{
		AnyElement, App, AppContext, Context, Entity, Global, IntoElement, ParentElement, Render, SharedString, Styled,
		Task, Window, div, prelude::*, px, uniform_list,
	},
	gpui_component::{
		ActiveTheme, Sizable,
		button::{Button, ButtonVariants},
		checkbox::Checkbox,
		h_flex,
		input::{Input, InputState},
		radio::Radio,
		skeleton::Skeleton,
		v_flex,
	},
	gpui_kit_assets::IconName,
	std::{io::ErrorKind, ops::Range, path::PathBuf, sync::Arc},
};

/// the allowed signers of a file, each with what openssh shows to tell keys apart
#[derive(Clone)]
struct Listed {
	file: AllowedSigners,
	signers: Arc<Vec<(Signer, String)>>,
}

/// what was read for the tab, where each part can fail without the others
struct Found {
	committer: Result<Committer, GitError>,
	keys: Result<Vec<PublicKey>, GitError>,
	/// nothing where my own config names no file of allowed signers
	signers: Result<Option<Listed>, GitError>,
}

impl Found {
	async fn read(signing: Signing) -> Self {
		let keys = match signing.keys_folder() {
			Some(folder) => signing.public_keys(&folder).await,
			None => Ok(Vec::new()),
		};
		Self { committer: signing.committer().await, keys, signers: Self::signers(&signing).await }
	}

	async fn signers(signing: &Signing) -> Result<Option<Listed>, GitError> {
		let Some(file) = signing.allowed_signers().await? else {
			return Ok(None);
		};
		let signers = file.list()?;
		let keys = signers.iter().map(|signer| &signer.key).collect::<Vec<_>>();
		let fingerprints = signing.fingerprints(&keys).await?;
		let fingerprints = fingerprints.into_iter().map(Option::unwrap_or_default);
		let signers = Arc::new(signers.into_iter().zip(fingerprints).collect());
		Ok(Some(Listed { file, signers }))
	}
}

/// what the tab showed last, kept for as long as the app runs, so that the tab has something to show the moment it
/// opens again, while everything is read anew behind it
#[derive(Clone, Default)]
struct Kept {
	/// nothing until it was read for the first time
	committer: Option<Result<Committer, GitError>>,
	keys: Option<Result<Vec<PublicKey>, GitError>>,
	signers: Option<Result<Option<Listed>, GitError>>,
	/// the keys of gpg that can sign, and nothing in it where gpg is not installed
	gpg: Option<Result<Option<Arc<Vec<GpgKey>>>, GitError>>,
}

impl Global for Kept {}

impl Kept {
	/// takes a part as it was read just now, by the one rule for all of them: what can't be read anew never takes
	/// the place of what was read before, which stays in sight, and why it could not is handed back to be said
	fn renew<Part>(part: &mut Option<Result<Part, GitError>>, read: Result<Part, GitError>) -> Option<GitError> {
		match (read, &*part) {
			(Err(error), Some(Ok(_))) => Some(error),
			(read, _) => {
				*part = Some(read);
				None
			}
		}
	}
}

/// why each part could not be read anew, while what was read of it before stays in sight
#[derive(Default)]
struct NotRead {
	committer: Option<GitError>,
	keys: Option<GitError>,
	signers: Option<GitError>,
	gpg: Option<GitError>,
}

/// the tab with my signing key, what it signs, and whose signatures count
pub struct SigningPreferences {
	own: Entity<OwnSettings>,
	kept: Kept,
	/// whether the keys of openssh and those of gpg are as they were read just now, because one that is only kept can
	/// be gone, and is none to pick
	is_fresh: bool,
	is_gpg_fresh: bool,
	not_read: NotRead,
	openssh: Entity<OpenSshChoice>,
	/// the fields for the person and the key of somebody else
	adding: Option<[Entity<InputState>; 2]>,
	creating: Option<Entity<KeyCreation>>,
	reading: Option<Task<()>>,
	/// gpg starts a helper and can take long, so nothing else waits for it
	reading_gpg: Option<Task<()>>,
}

impl SigningPreferences {
	const ROW: f32 = 40.;
	/// how many signers are in sight before the list scrolls
	const IN_SIGHT: usize = 4;

	pub fn open(preferences: &Entity<Preferences>, window: &mut Window, cx: &mut App) -> Entity<Self> {
		let signing = preferences.read(cx).signing();
		cx.new(|cx| {
			// keys and lists can be changed in a terminal
			cx.observe_window_activation(window, |this: &mut Self, window, cx| {
				if window.is_window_active() {
					this.read(cx);
					this.openssh.update(cx, OpenSshChoice::read);
				}
			})
			.detach();
			cx.observe_global::<OwnSettingsChanged>(Self::read).detach();
			let openssh = signing.clone();
			let openssh = cx.new(|cx| OpenSshChoice::new(&preferences.downgrade(), openssh, cx));
			let mut tab = Self {
				own: OwnSettings::new(signing, cx),
				kept: cx.try_global::<Kept>().cloned().unwrap_or_default(),
				is_fresh: false,
				is_gpg_fresh: false,
				not_read: NotRead::default(),
				openssh,
				adding: None,
				creating: None,
				reading: None,
				reading_gpg: None,
			};
			tab.read(cx);
			tab
		})
	}

	fn read(&mut self, cx: &mut Context<Self>) {
		let Some(signing) = self.own.read(cx).signing() else {
			return;
		};
		// what is in sight until the answer comes was read before, and a key among it can be gone by now
		(self.is_fresh, self.is_gpg_fresh) = (false, false);
		cx.notify();
		let asked = signing.clone();
		let gpg = cx.background_spawn(async move {
			let programs = asked.own_programs().await?;
			Ok(asked.gpg_keys(&programs).await?.map(Arc::new))
		});
		self.reading_gpg = Some(cx.spawn(async move |this, cx| {
			let gpg = gpg.await;
			this
				.update(cx, |this, cx| {
					this.not_read.gpg = Kept::renew(&mut this.kept.gpg, gpg);
					this.is_gpg_fresh = this.not_read.gpg.is_none();
					this.keep(cx);
				})
				.ok();
		}));
		let found = cx.background_spawn(Found::read(signing));
		self.reading = Some(cx.spawn(async move |this, cx| {
			let found = found.await;
			// the tab may be closed by now
			this
				.update(cx, |this, cx| {
					let (kept, not_read) = (&mut this.kept, &mut this.not_read);
					not_read.committer = Kept::renew(&mut kept.committer, found.committer);
					not_read.signers = Kept::renew(&mut kept.signers, found.signers);
					not_read.keys = Kept::renew(&mut kept.keys, found.keys);
					// keys that could not be read anew are none to pick until they can
					this.is_fresh = this.not_read.keys.is_none();
					this.keep(cx);
				})
				.ok();
		}));
	}

	/// keeps what is in sight for the next time that the tab opens
	fn keep(&self, cx: &mut Context<Self>) {
		cx.set_global(self.kept.clone());
		cx.notify();
	}

	fn committer(&self) -> Option<&Committer> {
		self.kept.committer.as_ref()?.as_ref().ok()
	}

	fn listed(&self) -> Option<&Listed> {
		self.kept.signers.as_ref()?.as_ref().ok()?.as_ref()
	}

	fn signs_with(&self) -> Option<SignsWith<'_>> {
		self.committer()?.signs_with()
	}

	/// whether git signs with this key
	fn is_chosen(&self, key: &PublicKey) -> bool {
		self.signs_with().is_some_and(|chosen| chosen.is(key))
	}

	/// the keys of gpg as far as they are known, and none where it is not installed
	fn gpg_keys(&self) -> Option<&Arc<Vec<GpgKey>>> {
		self.kept.gpg.as_ref()?.as_ref().ok()?.as_ref()
	}

	/// the key of gpg on the list that git signs with
	fn chosen_gpg(&self) -> Option<&GpgKey> {
		self.signs_with()?;
		self.gpg_key()
	}

	/// the key of gpg on the list that git takes as soon as it is told to sign
	fn gpg_key(&self) -> Option<&GpgKey> {
		self.committer()?.gpg_key(self.gpg_keys()?)
	}

	/// what signs without being on one of the lists, which is there and chosen all the same
	fn elsewhere(&self) -> Option<SignsWith<'_>> {
		let signs_with = self.signs_with()?;
		let mut keys = self.kept.keys.iter().flatten().flatten();
		let is_listed = keys.any(|key| signs_with.is(key)) || self.chosen_gpg().is_some();
		// until gpg has answered, its key can still turn up
		let is_awaited = matches!(signs_with, SignsWith::Gpg(_)) && self.kept.gpg.is_none();
		(!is_listed && !is_awaited).then_some(signs_with)
	}

	/// my own address and key, while nothing on the list makes git take one for the other
	fn my_own(&self) -> Option<(String, PublicKey)> {
		let email = self.committer()?.identity.email.clone()?;
		let email = String::from_utf8(email).ok()?;
		let mut keys = self.kept.keys.as_ref()?.as_ref().ok()?.iter();
		let key = keys.find(|key| self.is_chosen(key))?;
		let mut signers = self.listed()?.signers.iter();
		let is_listed = signers.any(|(signer, _)| signer.vouches_for(&email, &key.text));
		(!is_listed).then(|| (email, key.clone()))
	}

	/// whether a key is one that was read just now, by this tab, because a kept one may be gone from the disk
	fn is_read(&self, key: &SigningKey) -> bool {
		match key {
			SigningKey::Ssh(file) => {
				let mut keys = self.kept.keys.iter().flatten().flatten();
				self.is_fresh && keys.any(|key| key.file == *file)
			}
			SigningKey::Gpg { gpg } => {
				let mut keys = self.gpg_keys().into_iter().flat_map(|keys| keys.iter());
				self.is_gpg_fresh && keys.any(|key| key.fingerprint == *gpg)
			}
		}
	}

	fn pick(&self, key: impl Into<SigningKey>, window: &mut Window, cx: &mut Context<Self>) {
		let key = key.into();
		if !self.is_read(&key) {
			return;
		}
		OwnSettings::propose(&self.own, window, cx, |signing| async move {
			// a list that my settings name already stays the one that counts
			let signers = signing.allowed_signers().await?;
			let signers = signers.map(|signers| signers.file().to_path_buf());
			let signers = match signers {
				Some(signers) => signers,
				None => Self::default_list(&signing)?,
			};
			signing.setup(key, &signers).await
		});
	}

	/// where most people keep the list of allowed signers
	fn default_list(signing: &Signing) -> Result<PathBuf, GitError> {
		let folder = signing.keys_folder();
		let list = folder.map(|folder| folder.join("allowed_signers"));
		list.ok_or(GitError::FileUnreadable(ErrorKind::NotFound))
	}

	fn create(&mut self, window: &mut Window, cx: &mut Context<Self>) {
		let Some(signing) = self.own.read(cx).signing() else {
			return;
		};
		let email = self.committer().and_then(|committer| {
			let email = committer.identity.email.as_deref()?;
			Some(String::from_utf8_lossy(email).into_owned())
		});
		let creating = KeyCreation::new(signing, email.unwrap_or_default(), window, cx);
		cx.subscribe(&creating, |this, _, _: &Ended, cx| {
			this.creating = None;
			// every other place that offers the keys has the new one too
			cx.set_global(OwnSettingsChanged);
			cx.notify();
		})
		.detach();
		self.creating = Some(creating);
		cx.notify();
	}

	fn cancel(&mut self, cx: &mut Context<Self>) {
		self.adding = None;
		cx.notify();
	}

	fn add(&mut self, cx: &mut Context<Self>) {
		let (Some([person, key]), Some(listed)) = (&self.adding, self.listed()) else {
			return;
		};
		let file = listed.file.clone();
		let person = String::from(person.read(cx).value().trim());
		let key = key.read(cx).value();
		let added = self.own.update(cx, |own, cx| {
			own.change(cx, |signing| async move {
				let key = signing.pasted_key(&key).await?;
				file.add(&person, &key).map(|()| Done::Quietly)
			})
		});
		cx.spawn(async move |this, cx| {
			// what was typed stays where it was refused
			if added.await {
				this
					.update(cx, |this, cx| {
						this.adding = None;
						cx.notify();
					})
					.ok();
			}
		})
		.detach();
	}

	fn add_my_own(&self, cx: &mut Context<Self>) {
		let (Some((person, key)), Some(listed)) = (self.my_own(), self.listed()) else {
			return;
		};
		let file = listed.file.clone();
		self.own.update(cx, |own, cx| {
			own.change(cx, |_| async move { file.add(&person, &key.text).map(|()| Done::Quietly) }).detach()
		});
	}

	fn failure(error: &GitError, cx: &App) -> AnyElement {
		Preferences::lines(error.to_string()).text_color(cx.theme().danger).into_any_element()
	}

	/// a part of the tab, and below it why it could not be read anew
	fn part(
		shown: Option<AnyElement>,
		selector: &'static str,
		words: &'static str,
		not_read: &Option<GitError>,
		cx: &App,
	) -> Option<AnyElement> {
		let Some(error) = not_read else {
			return shown;
		};
		let said = Preferences::lines(format!("{words}. {error}"))
			.debug_selector(|| String::from(selector))
			.text_color(cx.theme().danger);
		let part = v_flex().gap_2().children(shown).child(said);
		Some(part.into_any_element())
	}

	fn muted(words: impl Into<SharedString>, cx: &App) -> AnyElement {
		Preferences::lines(words.into()).text_xs().text_color(cx.theme().muted_foreground).into_any_element()
	}

	fn key_row(&self, place: usize, key: &PublicKey, cx: &Context<Self>) -> impl IntoElement + use<> {
		let file = key.file.clone();
		let name = key.file.file_stem().unwrap_or_default();
		let name = SharedString::from(name.to_string_lossy().into_owned());
		let kind = format!("{}  {}", key.text.key_type(), key.text.comment());
		h_flex()
			.items_start()
			.gap_2()
			.child(
				// in the middle of the first line
				div().pt_0p5().child(
					Radio::new(("key", place))
						.accessibility_label(name.clone())
						.checked(self.is_chosen(key))
						.on_click(cx.listener(move |this, _: &bool, window, cx| this.pick(file.clone(), window, cx))),
				),
			)
			.child(
				v_flex()
					.debug_selector(|| format!("key {name}"))
					.flex_1()
					.min_w_0()
					.child(div().truncate().child(name.clone()))
					.child(Self::muted(String::from(kind.trim_end()), cx))
					.child(Self::muted(key.fingerprint.clone(), cx)),
			)
			.child(CopyButton::new(("copy-key", place), "Copy the public key for GitHub or Tangled", key.text.to_string()))
	}

	/// how strong keys look: nearly as always while they are read anew, when none of them can be picked
	fn strength(is_fresh: bool) -> f32 {
		match is_fresh {
			true => 1.,
			false => 0.8,
		}
	}

	/// the place of one key until the keys were read for the first time, with the lines of a key, so that it is as
	/// tall as one
	fn key_skeleton() -> impl IntoElement {
		let line = |width: f32| {
			let bar = Skeleton::new().absolute().left_0().top_1().bottom_1().w(px(width)).h_auto();
			div().relative().child("\u{a0}").child(bar)
		};
		h_flex().items_start().gap_2().child(div().pt_0p5().child(Skeleton::new().size_4().rounded_full())).child(
			v_flex()
				.debug_selector(|| String::from("key-skeleton"))
				.flex_1()
				.min_w_0()
				.child(line(110.))
				.child(line(200.).text_xs())
				.child(line(320.).text_xs()),
		)
	}

	/// what signs now and is on no list, which stays chosen until another one is
	fn elsewhere_row(key: &SignsWith<'_>, cx: &Context<Self>) -> impl IntoElement + use<> {
		let words = SharedString::from(key.to_string());
		let explained = match key {
			SignsWith::SshFromCommand => "Set in your Git settings as gpg.ssh.defaultKeyCommand",
			_ => "Set in your Git settings, and not one of the keys listed here",
		};
		h_flex()
			.items_start()
			.gap_2()
			.child(div().pt_0p5().child(Radio::new("key-elsewhere").accessibility_label(words.clone()).checked(true)))
			.child(
				v_flex()
					.debug_selector(|| String::from("key-elsewhere"))
					.flex_1()
					.min_w_0()
					.child(words)
					.child(Self::muted(explained, cx)),
			)
	}

	fn gpg_row(place: usize, key: &GpgKey, is_chosen: bool, cx: &Context<Self>) -> impl IntoElement + use<> {
		let picked = SigningKey::Gpg { gpg: key.fingerprint.clone() };
		let person = SharedString::from(key.person.clone());
		h_flex()
			.w_full()
			.h(px(Self::ROW))
			.items_start()
			.gap_2()
			.child(
				div().pt_0p5().child(
					Radio::new(("gpg-key", place))
						.accessibility_label(person.clone())
						.checked(is_chosen)
						.on_click(cx.listener(move |this, _: &bool, window, cx| this.pick(picked.clone(), window, cx))),
				),
			)
			.child(
				v_flex()
					.debug_selector(|| format!("gpg-key {place}"))
					.flex_1()
					.min_w_0()
					.child(div().truncate().child(person))
					.child(Self::muted(String::from(key.id()), cx)),
			)
	}

	/// the keys of gpg, and nothing at all where it is not installed and nothing asks for it
	fn gpg(&self, cx: &Context<Self>) -> Option<AnyElement> {
		let keys = match self.kept.gpg.as_ref()? {
			Err(error) => return Some(Self::failure(error, cx)),
			Ok(None) if matches!(self.signs_with(), Some(SignsWith::Gpg(_))) => {
				let missing = "Git is set to sign with GPG, but GPG isn't installed where Git looks for it. Install it, or choose an SSH key above";
				let missing = Preferences::lines(missing).text_color(cx.theme().danger);
				return Some(missing.into_any_element());
			}
			Ok(None) => return None,
			Ok(Some(keys)) => keys.clone(),
		};
		let chosen = self.chosen_gpg().map(|key| key.fingerprint.clone());
		if keys.is_empty() {
			return Some(Self::muted("GPG is installed, but it has no key that can sign", cx));
		}
		let count = keys.len();
		let rows = uniform_list(
			"gpg-keys",
			count,
			cx.processor(move |_, range: Range<usize>, _, cx| {
				let keys = range.clone().zip(keys.get(range).unwrap_or_default());
				keys
					.map(|(place, key)| {
						let is_chosen = chosen.as_ref() == Some(&key.fingerprint);
						Self::gpg_row(place, key, is_chosen, cx)
					})
					.collect::<Vec<_>>()
			}),
		);
		let height = Self::ROW * count.min(Self::IN_SIGHT) as f32;
		let rows = div().opacity(Self::strength(self.is_gpg_fresh)).child(rows.w_full().h(px(height)));
		Some(Preferences::lines(rows).into_any_element())
	}

	/// what signs now, before anything that can be chosen
	fn now(&self, cx: &Context<Self>) -> AnyElement {
		let words = match &self.kept.committer {
			None => return div().into_any_element(),
			Some(Err(error)) => return Self::failure(error, cx),
			Some(Ok(committer)) => RepositorySettings::signing(committer),
		};
		let person = self.chosen_gpg().map(|key| Self::muted(key.person.clone(), cx));
		v_flex()
			.debug_selector(|| String::from("signs-now"))
			.child(Preferences::lines(words))
			.children(person)
			.into_any_element()
	}

	fn keys(&self, cx: &Context<Self>) -> AnyElement {
		let create = Button::new("create-key")
			.debug_selector(|| String::from("create-key"))
			.label("Create Key…")
			.small()
			.on_click(cx.listener(|this, _, window, cx| this.create(window, cx)));
		let keys = match &self.kept.keys {
			// one key stands for the ones that are read for the first time, so that less moves when they come
			None => {
				return v_flex()
					.gap_2()
					.items_start()
					.child(Preferences::lines(Self::key_skeleton()))
					.child(create)
					.into_any_element();
			}
			Some(Err(error)) => return Self::failure(error, cx),
			Some(Ok(keys)) => keys,
		};
		let rows = keys.iter().enumerate();
		let rows = rows.map(|(place, key)| self.key_row(place, key, cx));
		let elsewhere = self.elsewhere().map(|key| Self::elsewhere_row(&key, cx));
		let rows = v_flex().w_full().gap_2().opacity(Self::strength(self.is_fresh)).children(elsewhere).children(rows);
		v_flex()
			.gap_2()
			.items_start()
			.children(keys.is_empty().then(|| Self::muted("There's no SSH key in ~/.ssh yet. Create one to sign with.", cx)))
			.child(Preferences::lines(rows))
			.child(create)
			.into_any_element()
	}

	/// which file decides about signing where the app does not write it
	fn beneath(committer: &Committer) -> Option<String> {
		RepositorySettings::beneath(committer, &Setting::OF_A_KEY)
	}

	fn switches(&self, cx: &Context<Self>) -> AnyElement {
		let committer = match &self.kept.committer {
			// the switches have their place before they are read for the first time, so that nothing below moves
			// when they come
			None => None,
			// the row above says why
			Some(Err(_)) => return div().into_any_element(),
			Some(Ok(committer)) => Some(committer),
		};
		let signs = committer.is_some_and(|committer| committer.signs_with().is_some());
		let can_sign = signs || self.gpg_key().is_some();
		let switch = |id: &'static str, label: &'static str, switch: Switch| {
			let is_on = committer.is_some_and(|committer| committer.is_on(switch.into()));
			Checkbox::new(id)
				.debug_selector(move || String::from(id))
				.label(label)
				.checked(is_on)
				// without a key git would refuse every commit
				.off(!can_sign && !is_on)
				.on_click(cx.listener(move |this, wanted: &bool, window, cx| {
					let wanted = *wanted;
					OwnSettings::propose(
						&this.own,
						window,
						cx,
						move |signing| async move { signing.switch(switch, wanted).await },
					)
				}))
		};
		let beneath = committer.and_then(Self::beneath);
		v_flex()
			.gap_2()
			.when(committer.is_none(), |switches| switches.invisible())
			.child(Preferences::line(switch("sign-commits", "Sign commits", Switch::Commits)))
			.child(switch("sign-tags", "Sign tags", Switch::Tags))
			.children(beneath.map(|words| Self::muted(words, cx)))
			.into_any_element()
	}

	fn signer_row(
		place: usize,
		(signer, fingerprint): &(Signer, String),
		cx: &Context<Self>,
	) -> impl IntoElement + use<> {
		let removed = signer.clone();
		let person = signer.principals.clone();
		h_flex()
			.w_full()
			.h(px(Self::ROW))
			.px_2()
			.gap_2()
			.child(
				v_flex()
					.debug_selector(|| format!("signer {person}"))
					.flex_1()
					.min_w_0()
					.child(div().debug_selector(|| format!("person {person}")).truncate().child(signer.principals.clone()))
					.child(
						div()
							.text_xs()
							.truncate()
							.text_color(cx.theme().muted_foreground)
							.child(format!("{}  {fingerprint}", signer.key.key_type())),
					),
			)
			.child(
				Button::new(("remove-signer", place))
					.debug_selector(|| format!("remove-signer {place}"))
					.icon(IconName::Close)
					.custom(Gooey::quiet(cx))
					.xsmall()
					.named("Remove from the list")
					.on_click(cx.listener(move |this, _, _, cx| {
						let Some(listed) = this.listed() else {
							return;
						};
						let (file, signer) = (listed.file.clone(), removed.clone());
						this.own.update(cx, |own, cx| {
							own.change(cx, |signing| async move { signing.remove_signer(&file, &signer).await }).detach()
						});
					})),
			)
	}

	fn adding(fields: &[Entity<InputState>; 2], cx: &Context<Self>) -> impl IntoElement + use<> {
		let [person, key] = fields;
		let cancel =
			Button::new("cancel-signer").label("Cancel").small().on_click(cx.listener(|this, _, _, cx| this.cancel(cx)));
		let add = Button::new("add-this-signer")
			.debug_selector(|| String::from("add-this-signer"))
			.label("Add")
			.small()
			.primary()
			.on_click(cx.listener(|this, _, _, cx| this.add(cx)));
		Preferences::form(Self::add, Self::cancel, cx)
			.w_full()
			.gap_2()
			.child(Preferences::line(Input::new(person).small()))
			.child(Input::new(key).small())
			.child(h_flex().justify_end().gap_2().child(cancel).child(add))
	}

	fn signers(&self, cx: &Context<Self>) -> AnyElement {
		let listed = match &self.kept.signers {
			None => return div().into_any_element(),
			Some(Err(error)) => return Self::failure(error, cx),
			Some(Ok(listed)) => listed,
		};
		let explained = "Commits signed with these keys get a green tick";
		let Some(listed) = listed else {
			let set_up =
				Button::new("set-up-signers").label("Create List…").small().on_click(cx.listener(|this, _, window, cx| {
					OwnSettings::propose(&this.own, window, cx, |signing| async move {
						signing.signers_setup(&Self::default_list(&signing)?).await
					})
				}));
			return v_flex()
				.gap_2()
				.items_start()
				.child(Self::muted("Git has no allowed signers yet, so no commit signed with SSH shows as verified", cx))
				.child(set_up)
				.into_any_element();
		};
		let signers = listed.signers.clone();
		let height = Self::ROW * signers.len().min(Self::IN_SIGHT) as f32;
		let rows = uniform_list(
			"signers",
			signers.len(),
			cx.processor(move |_, range: Range<usize>, _, cx| {
				let signers: &[_] = signers.get(range.clone()).unwrap_or_default();
				let rows = range.zip(signers);
				rows.map(|(place, signer)| Self::signer_row(place, signer, cx)).collect::<Vec<_>>()
			}),
		);
		let list = (height > 0.).then(|| {
			let list = div()
				.flex_1()
				.min_w_0()
				.border_1()
				.border_color(cx.theme().border)
				.rounded(cx.theme().radius)
				.child(rows.w_full().h(px(height)));
			// the list says nothing about its lines, so the two of the first row stand here once more without words
			let first = v_flex()
				.w_0()
				.mt_px()
				.h(px(Self::ROW))
				.justify_center()
				.child(Preferences::line("\u{a0}"))
				.child(div().text_xs().child("\u{a0}"));
			h_flex().w_full().items_start().child(first).child(list)
		});
		let mine = Button::new("add-my-own")
			.debug_selector(|| String::from("add-my-own"))
			.label("Add My Own")
			.small()
			.off(self.my_own().is_none())
			.hinted("Adds your email with your signing key")
			.on_click(cx.listener(|this, _, _, cx| this.add_my_own(cx)));
		let other = Button::new("add-signer").debug_selector(|| String::from("add-signer")).label("Add…").small().on_click(
			cx.listener(|this, _, window, cx| {
				let fields = ["Email", "Public key, pasted as one line"]
					.map(|placeholder| cx.new(|cx| InputState::new(window, cx).placeholder(placeholder)));
				fields[0].update(cx, |person, cx| person.focus(window, cx));
				this.adding = Some(fields);
				cx.notify();
			}),
		);
		let foot = match &self.adding {
			Some(fields) => Self::adding(fields, cx).into_any_element(),
			None => {
				let buttons = h_flex().gap_2().child(mine).child(other);
				Preferences::line(buttons).into_any_element()
			}
		};
		v_flex()
			.gap_2()
			.items_start()
			.children(list)
			.child(foot)
			.child(Self::muted(format!("{explained}. The list is kept in {}", AtHome(listed.file.file())), cx))
			.into_any_element()
	}
}

impl Render for SigningPreferences {
	fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
		if let Some(creating) = &self.creating {
			return v_flex().child(creating.clone());
		}
		let not_read = &self.not_read;
		let part = |label: &'static str, shown, selector, words, not_read| {
			let part = Self::part(shown, selector, words, not_read, cx);
			part.map(|part| Preferences::row(label, part))
		};
		v_flex()
			.gap_5()
			.children(part(
				"Now:",
				Some(self.now(cx)),
				"settings-not-read",
				"Couldn't read your Git settings again, so this is what they said before",
				&not_read.committer,
			))
			.child(Preferences::row("Sign:", self.switches(cx)))
			.children(part(
				"SSH keys:",
				Some(self.keys(cx)),
				"keys-not-read",
				"Couldn't read the keys again, so you can't choose one for now",
				&not_read.keys,
			))
			.children(part(
				"GPG keys:",
				self.gpg(cx),
				"gpg-keys-not-read",
				"Couldn't read the GPG keys again, so you can't choose one for now",
				&not_read.gpg,
			))
			.children(part(
				"Allowed signers:",
				Some(self.signers(cx)),
				"signers-not-read",
				"Couldn't read the list again, so this is what it had before",
				&not_read.signers,
			))
			.child(Preferences::row("OpenSSH:", self.openssh.clone()))
			.child(Preferences::row("", Preferences::line(self.own.clone())))
	}
}

#[cfg(test)]
mod tests {
	use {
		super::SigningPreferences,
		crate::{
			git::{AllowedSigners, GitError, GpgKey, Setting, Setup, Signing, SigningKey, SignsWith, Switch},
			sandbox::Sandbox,
			ui::{
				Gooey,
				identity_preferences::IdentityPreferences,
				own_settings::{OwnSettings, OwnSettingsChanged},
				preferences::Preferences,
				repository_settings::RepositorySettings,
			},
			vcs::Signature,
		},
		gpui::{Background, Entity, Modifiers, TestAppContext, VisualTestContext, point, px, size},
		gpui_component::{ActiveTheme, WindowExt},
		std::{
			cell::Cell,
			fs,
			path::PathBuf,
			rc::Rc,
			thread,
			time::{Duration, Instant},
		},
	};

	impl SigningPreferences {
		fn in_window(sandbox: &Sandbox, app: &mut TestAppContext) -> (Entity<Self>, VisualTestContext) {
			let (tab, mut cx) = Preferences::tab_in_window::<Self>(sandbox, "Signing", app);
			Preferences::until(&mut cx, |cx| {
				tab.read_with(cx, |tab, cx| {
					// a click goes to a place, so everything above it has to be there first
					let is_read = tab.kept.signers.is_some() && tab.is_fresh && tab.is_gpg_fresh;
					is_read && tab.openssh.read(cx).is_listed()
				})
			});
			(tab, cx)
		}

		/// the persons on the list of allowed signers
		fn people(&self) -> Vec<String> {
			let signers = self.listed().map(|listed| listed.signers.clone());
			let signers = signers.unwrap_or_default();
			let people = signers.iter().map(|(signer, _)| signer.principals.clone());
			people.collect()
		}
	}

	#[test]
	fn pick_test_nothing_is_written_before_a_yes_and_undo_brings_my_own_settings_back() {
		let sandbox = Sandbox::new();
		let keys = sandbox.root().join("home/.ssh");
		sandbox.key(&keys, "id_mine", "ed25519", "mine");
		sandbox.configured_for_me("user.email", "me@example.invalid");
		let config = sandbox.root().join("home/.gitconfig");
		let start = fs::read(&config).expect("readable");
		let mut app = TestAppContext::single();
		let (tab, mut cx) = SigningPreferences::in_window(&sandbox, &mut app);
		let is_chosen = |cx: &mut VisualTestContext| {
			tab.read_with(cx, |tab, _| {
				let keys = tab.kept.keys.as_ref().and_then(|keys| keys.as_ref().ok());
				keys.is_some_and(|keys| keys.iter().any(|key| tab.is_chosen(key)))
			})
		};
		let pick = |cx: &mut VisualTestContext| {
			Preferences::asked(cx, |cx| {
				cx.update(|window, cx| tab.update(cx, |tab, cx| tab.pick(keys.join("id_mine.pub"), window, cx)));
			});
		};
		pick(&mut cx);
		cx.simulate_keystrokes("escape");
		cx.run_until_parked();
		assert_eq!(fs::read(&config).expect("readable"), start);
		pick(&mut cx);
		cx.simulate_keystrokes("enter");
		Preferences::until(&mut cx, |cx| is_chosen(cx));
		// my own key only counts once i say so
		assert_eq!(tab.read_with(&cx, |tab, _| tab.people()), [""; 0]);
		Preferences::click("add-my-own", &mut cx);
		let mine = [String::from("me@example.invalid")];
		Preferences::until(&mut cx, |cx| tab.read_with(cx, |tab, _| tab.people() == mine));
		assert!(tab.read_with(&cx, |tab, _| tab.my_own().is_none()));
		Preferences::click("remove-signer 0", &mut cx);
		Preferences::until(&mut cx, |cx| tab.read_with(cx, |tab, _| tab.people().is_empty()));
		// the newest change goes first
		Preferences::click("undo-own-settings", &mut cx);
		Preferences::until(&mut cx, |cx| tab.read_with(cx, |tab, _| tab.people() == mine));
		Preferences::click("undo-own-settings", &mut cx);
		Preferences::until(&mut cx, |cx| !is_chosen(cx));
		let settings = sandbox.settings_of_mine();
		assert_eq!(settings, ["user.email\nme@example.invalid"]);
	}

	#[test]
	fn add_test_refused_key_leaves_the_fields_as_they_were_typed_and_a_good_one_closes_them() {
		let sandbox = Sandbox::new();
		let list = sandbox.root().join("signers");
		sandbox.configured_for_me("gpg.ssh.allowedSignersFile", &list);
		let friend = sandbox.key(&sandbox.root().join("friend"), "id", "ed25519", "friend");
		let friend = fs::read_to_string(friend).expect("a key");
		let mut app = TestAppContext::single();
		let (tab, mut cx) = SigningPreferences::in_window(&sandbox, &mut app);
		Preferences::click("add-signer", &mut cx);
		let typed = |key: &str, cx: &mut VisualTestContext| {
			cx.update(|window, cx| {
				let fields = tab.read(cx).adding.clone().expect("the fields");
				for (field, text) in fields.iter().zip(["friend@example.invalid", key]) {
					let text = String::from(text);
					field.update(cx, |field, cx| field.set_value(text, window, cx));
				}
			});
			Preferences::click("add-this-signer", cx);
		};
		typed("no key at all", &mut cx);
		Preferences::until(&mut cx, |cx| tab.read_with(cx, |tab, cx| tab.own.read(cx).failed()));
		let person = tab.read_with(&cx, |tab, cx| {
			let fields = tab.adding.as_ref().expect("the fields are still there");
			fields[0].read(cx).value()
		});
		assert_eq!(person, "friend@example.invalid");
		assert!(!list.exists());
		typed(&friend, &mut cx);
		Preferences::until(&mut cx, |cx| tab.read_with(cx, |tab, _| !tab.people().is_empty()));
		let (people, is_closed) = tab.read_with(&cx, |tab, _| (tab.people(), tab.adding.is_none()));
		assert_eq!((&people[..], is_closed), (&[String::from("friend@example.invalid")][..], true));
	}

	#[test]
	fn add_test_other_change_of_my_settings_leaves_what_was_typed_for_a_signer() {
		let sandbox = Sandbox::new();
		let list = sandbox.root().join("signers");
		sandbox.configured_for_me("gpg.ssh.allowedSignersFile", &list);
		sandbox.configured_for_me("tag.gpgSign", "true");
		let mut app = TestAppContext::single();
		let (tab, mut cx) = SigningPreferences::in_window(&sandbox, &mut app);
		Preferences::click("add-signer", &mut cx);
		cx.simulate_input("friend@example.invalid");
		Preferences::asked(&mut cx, |cx| Preferences::click("sign-tags", cx));
		cx.simulate_keystrokes("enter");
		Preferences::until(&mut cx, |cx| {
			tab.read_with(cx, |tab, _| {
				let committer = tab.committer().expect("a committer");
				!committer.is_on(Switch::Tags.into())
			})
		});
		let typed = tab.read_with(&cx, |tab, cx| {
			let fields = tab.adding.as_ref().expect("the fields are still there");
			fields[0].read(cx).value()
		});
		assert_eq!(typed, "friend@example.invalid");
	}

	#[test]
	fn add_test_return_in_a_field_adds_the_signer() {
		let sandbox = Sandbox::new();
		let list = sandbox.root().join("signers");
		sandbox.configured_for_me("gpg.ssh.allowedSignersFile", &list);
		let friend = sandbox.key(&sandbox.root().join("friend"), "id", "ed25519", "friend");
		let friend = fs::read_to_string(friend).expect("a key");
		let mut app = TestAppContext::single();
		let (tab, mut cx) = SigningPreferences::in_window(&sandbox, &mut app);
		Preferences::click("add-signer", &mut cx);
		cx.simulate_input("friend@example.invalid");
		cx.update(|window, cx| {
			let [_, key] = tab.read(cx).adding.clone().expect("the fields");
			key.update(cx, |key, cx| {
				key.set_value(friend, window, cx);
				key.focus(window, cx);
			});
		});
		cx.simulate_keystrokes("enter");
		Preferences::until(&mut cx, |cx| tab.read_with(cx, |tab, _| tab.people() == ["friend@example.invalid"]));
	}

	#[test]
	fn form_test_escape_closes_the_fields_of_a_signer_and_of_a_key_and_writes_nothing() {
		let sandbox = Sandbox::new();
		let list = sandbox.root().join("signers");
		sandbox.configured_for_me("gpg.ssh.allowedSignersFile", &list);
		let mut app = TestAppContext::single();
		let (tab, mut cx) = SigningPreferences::in_window(&sandbox, &mut app);
		let is_open = |cx: &VisualTestContext| tab.read_with(cx, |tab, _| (tab.adding.is_some(), tab.creating.is_some()));
		Preferences::click("add-signer", &mut cx);
		cx.simulate_input("friend@example.invalid");
		assert_eq!(is_open(&cx), (true, false));
		cx.simulate_keystrokes("escape");
		assert_eq!(is_open(&cx), (false, false));
		assert!(!list.exists());
		// the keyboard is with the new form at once
		Preferences::click("create-key", &mut cx);
		assert_eq!(is_open(&cx), (false, true));
		cx.simulate_keystrokes("escape");
		assert_eq!(is_open(&cx), (false, false));
		cx.simulate_keystrokes("cmd-w");
		assert_eq!(cx.windows().len(), 0);
	}

	#[test]
	fn my_own_test_key_that_is_listed_for_something_else_than_git_can_still_be_added() {
		let sandbox = Sandbox::new();
		let key = sandbox.key(&sandbox.root().join("home/.ssh"), "id", "ed25519", "");
		let list = sandbox.root().join("signers");
		let text = sandbox.key_text(&key);
		// openssh takes this key for files and for nothing that git signs
		let line = format!("me@example.invalid namespaces=\"file\" {text}\n");
		fs::write(&list, line).expect("written");
		sandbox.configured_for_me("user.email", "me@example.invalid");
		sandbox.configured_for_me("gpg.format", "ssh");
		sandbox.configured_for_me("user.signingKey", &key);
		sandbox.configured_for_me("gpg.ssh.allowedSignersFile", &list);
		let folder = sandbox.committed("signs", &[("file", b"1\n")]);
		let commit = sandbox.signed_commit(&folder, Some(&key), "mine");
		let signature = || {
			let commits = [commit.clone()];
			let checked = smol::block_on(sandbox.open(&folder).signatures(&commits));
			checked.expect("a check")[0].1
		};
		assert_ne!(signature(), Signature::Verified);
		let mut app = TestAppContext::single();
		let (tab, cx) = SigningPreferences::in_window(&sandbox, &mut app);
		let is_offered = tab.read_with(&cx, |tab, _| tab.my_own().is_some());
		// the line that the button would write is what makes git trust the key
		let signers = AllowedSigners::new(list);
		signers.add("me@example.invalid", &text).expect("added");
		assert_eq!((is_offered, signature()), (true, Signature::Verified));
	}

	#[test]
	fn undo_test_double_click_takes_back_the_one_change_that_the_button_names() {
		let sandbox = Sandbox::new();
		let key = sandbox.key(&sandbox.root().join("home/.ssh"), "id", "ed25519", "");
		let mut app = TestAppContext::single();
		let (tab, mut cx) = SigningPreferences::in_window(&sandbox, &mut app);
		let signing = tab.read_with(&cx, |tab, cx| tab.own.read(cx).signing());
		let signing = signing.expect("an activity log");
		let list = sandbox.root().join("signers");
		let write = |setup: Setup| smol::block_on(signing.set_up(&setup)).expect("written");
		write(smol::block_on(signing.setup(&key, &list)).expect("a setup"));
		let chosen = sandbox.settings_of_mine();
		write(smol::block_on(signing.switch(Switch::Tags, false)).expect("a setup"));
		cx.update(|_, cx| cx.set_global(OwnSettingsChanged));
		let button = "undo-own-settings";
		// a click goes to a place, and the button stands below everything that is read anew now
		Preferences::until(&mut cx, |cx| tab.read_with(cx, |tab, _| tab.is_fresh && tab.is_gpg_fresh));
		Preferences::until(&mut cx, |cx| {
			cx.update(|window, _| window.refresh());
			cx.run_until_parked();
			cx.debug_bounds(button).is_some()
		});
		let place = cx.debug_bounds(button).expect("a button").center();
		cx.simulate_click(place, Modifiers::none());
		cx.simulate_click(place, Modifiers::none());
		Preferences::until(&mut cx, |_| sandbox.settings_of_mine() == chosen);
		// a second undo gets time to go wrong, and only while something waits does the app go on
		let began = Instant::now();
		Preferences::until(&mut cx, |_| began.elapsed() > Duration::from_secs(2));
		assert_eq!(sandbox.settings_of_mine(), chosen);
	}

	#[test]
	fn beneath_test_file_that_wins_over_a_switch_is_named() {
		let sandbox = Sandbox::new();
		sandbox.configured_for_me("commit.gpgSign", "true");
		let committer = || smol::block_on(sandbox.signing().committer()).expect("a committer");
		assert_eq!(SigningPreferences::beneath(&committer()), None);
		let included = sandbox.root().join("work");
		fs::write(&included, "[commit]\n\tgpgSign = false\n").expect("written");
		sandbox.configured_for_me("include.path", &included);
		let named = format!("Set in {}, which Gooey doesn't change", included.display());
		assert_eq!(SigningPreferences::beneath(&committer()), Some(named));
	}

	#[test]
	fn render_test_button_that_copies_a_key_does_not_turn_blue_under_the_pointer() {
		let sandbox = Sandbox::new();
		let keys = sandbox.root().join("home/.ssh");
		sandbox.key(&keys, "id_mine", "ed25519", "mine");
		let mut app = TestAppContext::single();
		let (_tab, mut cx) = SigningPreferences::in_window(&sandbox, &mut app);
		Preferences::until(&mut cx, |cx| cx.debug_bounds("key id_mine").is_some());
		cx.update(|_, cx| Gooey::apply_theme(cx));
		cx.run_until_parked();
		let blue = |cx: &mut VisualTestContext| {
			cx.update(|window, cx| {
				let blue = Background::from(cx.theme().accent);
				let quads = window.painted_quads().into_iter();
				quads.filter(|quad| quad.background == blue).count()
			})
		};
		let before = blue(&mut cx);
		let key = cx.debug_bounds("key id_mine").expect("a key");
		// the button stands behind the words of the key, at their upper edge
		let place = point(key.right() + px(16.), key.top() + px(8.));
		cx.simulate_mouse_move(place, None, Modifiers::none());
		cx.run_until_parked();
		assert_eq!(blue(&mut cx), before);
	}

	#[test]
	fn switches_test_gpg_that_signs_is_said_and_chosen_and_tags_can_be_switched_on() {
		let sandbox = Sandbox::new();
		sandbox.key(&sandbox.root().join("home/.ssh"), "id", "ed25519", "");
		let listed = GpgKey::listed(GpgKey::FINGERPRINT, "Me <me@example.invalid>");
		sandbox.gpg_with(&listed);
		// what stands in my own config today, without a word about the format
		sandbox.configured_for_me("user.signingkey", "E8E8E8E8E8E8E8E8");
		sandbox.configured_for_me("commit.gpgsign", "true");
		let mut app = TestAppContext::single();
		let (tab, mut cx) = SigningPreferences::in_window(&sandbox, &mut app);
		let now = |cx: &mut VisualTestContext| {
			tab.read_with(cx, |tab, _| RepositorySettings::signing(tab.committer().expect("a committer")))
		};
		assert_eq!(now(&mut cx), "Commits are signed with the GPG key E8E8E8E8E8E8E8E8, tags aren't");
		tab.read_with(&cx, |tab, _| {
			let chosen = tab.chosen_gpg().map(|key| key.fingerprint.as_str());
			assert_eq!(chosen, Some(GpgKey::FINGERPRINT));
			assert_eq!(tab.elsewhere(), None);
		});
		Preferences::asked(&mut cx, |cx| Preferences::click("sign-tags", cx));
		cx.simulate_keystrokes("enter");
		Preferences::until(&mut cx, |cx| now(cx) == "Commits and tags are signed with the GPG key E8E8E8E8E8E8E8E8");
	}

	#[test]
	fn pick_test_key_of_gpg_signs_after_a_yes_and_undo_brings_ssh_back() {
		let sandbox = Sandbox::new();
		let key = sandbox.key(&sandbox.root().join("home/.ssh"), "id", "ed25519", "");
		sandbox.gpg_with(&GpgKey::listed(GpgKey::FINGERPRINT, "Me <me@example.invalid>"));
		let signing = sandbox.signing();
		let list = sandbox.root().join("signers");
		let setup = smol::block_on(signing.setup(&key, &list)).expect("a setup");
		smol::block_on(signing.set_up(&setup)).expect("written");
		let start = sandbox.settings_of_mine();
		let mut app = TestAppContext::single();
		let (tab, mut cx) = SigningPreferences::in_window(&sandbox, &mut app);
		let has_gpg = |cx: &mut VisualTestContext| {
			let named = SignsWith::Gpg(Some(GpgKey::FINGERPRINT.as_bytes()));
			tab.read_with(cx, |tab, _| tab.signs_with() == Some(named))
		};
		Preferences::asked(&mut cx, |cx| {
			let gpg = String::from(GpgKey::FINGERPRINT);
			cx.update(|window, cx| tab.update(cx, |tab, cx| tab.pick(SigningKey::Gpg { gpg }, window, cx)));
		});
		assert_eq!(sandbox.settings_of_mine(), start);
		cx.simulate_keystrokes("enter");
		Preferences::until(&mut cx, |cx| has_gpg(cx));
		Preferences::click("undo-own-settings", &mut cx);
		Preferences::until(&mut cx, |cx| !has_gpg(cx));
		assert_eq!(sandbox.settings_of_mine(), start);
	}

	#[test]
	fn elsewhere_test_whatever_signs_and_is_on_no_list_is_shown_as_the_chosen_one() {
		let sandbox = Sandbox::new();
		let key = sandbox.key(&sandbox.root().join("home/.ssh"), "id", "ed25519", "");
		let text = sandbox.key_text(&key);
		let elsewhere = |format: &str, key: &str| {
			sandbox.configured_for_me("gpg.format", format);
			sandbox.configured_for_me("user.signingKey", key);
			let mut app = TestAppContext::single();
			let (tab, cx) = SigningPreferences::in_window(&sandbox, &mut app);
			tab.read_with(&cx, |tab, _| tab.elsewhere().map(|key| key.to_string()))
		};
		// gpg is not installed here, and git is told to use it all the same
		assert_eq!(elsewhere("openpgp", "E8E8E8E8").as_deref(), Some("the GPG key E8E8E8E8"));
		assert_eq!(elsewhere("x509", "0x1").as_deref(), Some("the X.509 certificate 0x1"));
		assert_eq!(elsewhere("ssh", "/k/id.pub").as_deref(), Some("/k/id.pub"));
		assert_eq!(
			elsewhere("ssh", "key::ssh-ed25519 AAAA").as_deref(),
			Some("an SSH key written directly into the Git settings (ssh-ed25519)")
		);
		assert_eq!(elsewhere("ssh", &format!("key::{text}")), None);
	}

	#[test]
	fn gpg_test_only_the_keys_in_sight_of_a_thousand_are_drawn() {
		let sandbox = Sandbox::new();
		let keys = (0..1000).map(|number| GpgKey::listed(&format!("{number:040X}"), &format!("Number {number}")));
		sandbox.gpg_with(&keys.collect::<String>());
		sandbox.configured_for_me("commit.gpgSign", "true");
		let mut app = TestAppContext::single();
		let (tab, mut cx) = SigningPreferences::in_window(&sandbox, &mut app);
		let count = tab.read_with(&cx, |tab, _| tab.gpg_keys().map(|keys| keys.len()));
		assert_eq!(count, Some(1000));
		cx.update(|window, _| window.refresh());
		cx.run_until_parked();
		assert!(cx.debug_bounds("gpg-key 0").is_some());
		assert!(cx.debug_bounds("gpg-key 500").is_none());
		let is_told = tab.read_with(&cx, |tab, _| tab.committer().expect("a committer").is_on(Setting::SignCommits));
		assert!(is_told);
	}

	#[test]
	fn switches_test_what_gpg_signs_without_a_key_in_the_settings_can_be_switched_off_and_on() {
		let sandbox = Sandbox::new();
		sandbox.gpg_with(&GpgKey::listed(GpgKey::FINGERPRINT, "Me <me@example.invalid>"));
		sandbox.configured_for_me("user.name", "Me");
		sandbox.configured_for_me("user.email", "me@example.invalid");
		sandbox.configured_for_me("commit.gpgSign", "true");
		let mut app = TestAppContext::single();
		let (tab, mut cx) = SigningPreferences::in_window(&sandbox, &mut app);
		let is_on = |cx: &mut VisualTestContext| {
			tab.read_with(cx, |tab, _| {
				let committer = tab.committer().expect("a committer");
				committer.is_on(Setting::SignCommits)
			})
		};
		Preferences::asked(&mut cx, |cx| Preferences::click("sign-commits", cx));
		cx.simulate_keystrokes("enter");
		Preferences::until(&mut cx, |cx| !is_on(cx));
		// git signs with gpg for this name and email as soon as it is told to, as it did a moment ago
		Preferences::asked(&mut cx, |cx| Preferences::click("sign-commits", cx));
	}

	#[test]
	fn propose_test_change_is_written_after_the_window_was_sent_to_another_tab() {
		let sandbox = Sandbox::new();
		sandbox.configured_for_me("user.name", "Me");
		sandbox.configured_for_me("commit.gpgSign", "true");
		let mut app = TestAppContext::single();
		let (tab, mut cx) = SigningPreferences::in_window(&sandbox, &mut app);
		let cx = &mut cx;
		Preferences::asked(cx, |cx| Preferences::click("sign-commits", cx));
		// nothing but the window holds the tab in the app
		drop(tab);
		// as manage identities in the main window does, while the question is open here
		let gooey = Gooey::sandboxed(&sandbox);
		cx.update(|_, cx| cx.defer(move |cx| Preferences::open_identities(&gooey, cx)));
		cx.run_until_parked();
		assert!(cx.update(|window, cx| window.has_active_dialog(cx)));
		Preferences::click("change-settings", cx);
		Preferences::until(cx, |_| {
			let written = sandbox.settings_of_mine();
			written.contains(&String::from("commit.gpgsign\nfalse"))
		});
	}

	#[test]
	fn propose_test_change_that_fails_after_its_tab_is_gone_is_said_in_the_window_until_one_works() {
		let sandbox = Sandbox::new();
		sandbox.configured_for_me("commit.gpgSign", "true");
		let mut app = TestAppContext::single();
		let (tab, mut cx) = SigningPreferences::in_window(&sandbox, &mut app);
		let cx = &mut cx;
		Preferences::asked(cx, |cx| Preferences::click("sign-commits", cx));
		drop(tab);
		Preferences::shown_again::<IdentityPreferences>("Identities", cx);
		// what the sheet was made from is not there any more, so nothing is written over it
		sandbox.configured_for_me("commit.gpgSign", "1");
		Preferences::click("change-settings", cx);
		let said: &'static str = format!("notice {}", GitError::SettingsChangedSince).leak();
		Preferences::until(cx, |cx| cx.debug_bounds(said).is_some());
		let written = sandbox.settings_of_mine();
		assert!(written.contains(&String::from("commit.gpgsign\n1")));
		Preferences::shown_again::<SigningPreferences>("Signing", cx);
		Preferences::asked(cx, |cx| Preferences::click("sign-commits", cx));
		assert!(cx.debug_bounds(said).is_some());
		Preferences::click("change-settings", cx);
		Preferences::until(cx, |cx| cx.debug_bounds(said).is_none());
	}

	#[test]
	fn ask_test_change_that_is_asked_for_again_before_its_sheet_shows_comes_up_once() {
		let sandbox = Sandbox::new();
		let mut app = TestAppContext::single();
		let (tab, mut cx) = SigningPreferences::in_window(&sandbox, &mut app);
		let own = tab.read_with(&cx, |tab, _| tab.own.clone());
		let ask = |cx: &mut VisualTestContext| {
			let list = sandbox.root().join("signers");
			let setup = |signing: Signing| async move { signing.signers_setup(&list).await };
			cx.update(|window, cx| OwnSettings::propose(&own, window, cx, setup));
		};
		let is_open = |cx: &mut VisualTestContext| cx.update(|window, cx| window.has_active_dialog(cx));
		// before the answer, and while the sheet is there but not drawn yet
		for is_late in [false, true] {
			ask(&mut cx);
			if is_late {
				Preferences::until(&mut cx, is_open);
			}
			ask(&mut cx);
			Preferences::until(&mut cx, is_open);
			let began = Instant::now();
			Preferences::until(&mut cx, |_| began.elapsed() > Duration::from_millis(300));
			cx.simulate_keystrokes("escape");
			assert!(!is_open(&mut cx), "a second sheet, late: {is_late}");
		}
	}

	#[test]
	fn ask_test_answer_for_a_tab_that_is_gone_by_then_opens_no_sheet_over_another_one() {
		let sandbox = Sandbox::new();
		sandbox.configured_for_me("commit.gpgSign", "true");
		let mut app = TestAppContext::single();
		let (tab, mut cx) = SigningPreferences::in_window(&sandbox, &mut app);
		let cx = &mut cx;
		let own = tab.read_with(cx, |tab, _| tab.own.clone());
		let asked = Rc::new(Cell::new(false));
		let hears = asked.clone();
		cx.update(|window, cx| {
			OwnSettings::ask(&own, window, cx, |_| async { Ok(()) }, move |(), _, _, _| hears.set(true))
		});
		drop((own, tab));
		Preferences::shown_again::<IdentityPreferences>("Identities", cx);
		let began = Instant::now();
		Preferences::until(cx, |_| began.elapsed() > Duration::from_millis(300));
		assert!(!asked.get());
	}

	impl Sandbox {
		/// an openssh whose answers about keys wait for the file that this returns, and are then this script
		fn slow_keys(&self, answer: &str) -> PathBuf {
			let script = format!("{}\n{answer}", Self::waits_while("[ ! -e \"$HOME/../answer\" ]"));
			let openssh = self.openssh("slow", "exec /usr/bin/ssh \"$@\"", Some(&script));
			self.runner().use_openssh(Some(openssh)).expect("chosen");
			self.root().join("answer")
		}
	}

	#[test]
	fn read_test_first_key_has_its_place_before_it_is_read_and_kept_rows_are_none_to_pick() {
		let sandbox = Sandbox::new();
		let keys = sandbox.root().join("home/.ssh");
		let key = sandbox.key(&keys, "id_mine", "ed25519", "mine");
		let answer = sandbox.slow_keys("exec /usr/bin/ssh-keygen \"$@\"");
		let mut app = TestAppContext::single();
		let (tab, mut cx) = Preferences::tab_in_window::<SigningPreferences>(&sandbox, "Signing", &mut app);
		// wide enough for the letters of a test, which are wider than real ones, to stand on one line each
		cx.simulate_resize(size(px(1600.), px(900.)));
		cx.run_until_parked();
		// the place of one key, and the button below it, stand where they will stand
		let height = |selector: &'static str, cx: &mut VisualTestContext| {
			cx.update(|window, _| window.refresh());
			cx.run_until_parked();
			cx.debug_bounds(selector).map(|bounds| bounds.size.height)
		};
		let button = |cx: &mut VisualTestContext| cx.debug_bounds("create-key").map(|bounds| bounds.origin.y);
		let waiting = height("key-skeleton", &mut cx).expect("the place of a key");
		let below = button(&mut cx).expect("the button");
		assert_eq!(height("key id_mine", &mut cx), None);
		fs::write(&answer, "").expect("written");
		Preferences::until(&mut cx, |cx| tab.read_with(cx, |tab, _| tab.is_fresh));
		assert_eq!(height("key id_mine", &mut cx), Some(waiting));
		assert_eq!(button(&mut cx), Some(below));
		assert_eq!(height("key-skeleton", &mut cx), None);
		// a click on its circle asks about it, now that it was read
		let click = |cx: &mut VisualTestContext| {
			let row = cx.debug_bounds("key id_mine").expect("the row of the key");
			let circle = point(row.origin.x - px(16.), row.origin.y + px(10.));
			cx.simulate_click(circle, Modifiers::none());
		};
		let is_asked = |cx: &mut VisualTestContext| {
			let began = Instant::now();
			while began.elapsed() < Duration::from_millis(600) {
				cx.run_until_parked();
				thread::sleep(Duration::from_millis(20));
			}
			cx.update(|window, _| window.refresh());
			cx.run_until_parked();
			cx.debug_bounds("change-settings").is_some()
		};
		Preferences::asked(&mut cx, |cx| click(cx));
		cx.simulate_keystrokes("escape");
		cx.executor().advance_clock(Duration::from_secs(1));
		Preferences::until(&mut cx, |cx| !is_asked(cx));
		// the key goes from the disk while the tab is closed
		// another one stays, because openssh is only asked where there is a key, and its answer is what the next
		// read waits for
		sandbox.key(&keys, "id_other", "ed25519", "other");
		fs::remove_file(&answer).expect("removed");
		fs::remove_file(&key).expect("removed");
		// the tab opens again: the key is there at once, and no place stands in for it a second time
		let tab = Preferences::shown_again::<SigningPreferences>("Signing", &mut cx);
		cx.run_until_parked();
		assert_eq!(height("key id_mine", &mut cx), Some(waiting));
		assert_eq!(height("key-skeleton", &mut cx), None);
		assert!(!tab.read_with(&cx, |tab, _| tab.is_fresh));
		// what is only kept can be gone from the disk, as this key is, so it is none to pick, by the mouse or by
		// anything else that picks
		click(&mut cx);
		assert!(!is_asked(&mut cx));
		let pick = |cx: &mut VisualTestContext| {
			let key = key.clone();
			cx.update(|window, cx| tab.update(cx, |tab, cx| tab.pick(key, window, cx)));
			is_asked(cx)
		};
		assert!(!pick(&mut cx));
		fs::write(&answer, "").expect("written");
		Preferences::until(&mut cx, |cx| tab.read_with(cx, |tab, _| tab.is_fresh));
		// read anew, the key is gone from the list, and still none to pick
		assert_eq!(height("key id_mine", &mut cx), None);
		assert!(!pick(&mut cx));
		assert_eq!(sandbox.settings_of_mine(), [""; 0]);
	}

	#[test]
	fn read_test_what_can_not_be_read_anew_stays_in_sight_and_no_key_of_it_can_be_picked() {
		let sandbox = Sandbox::new();
		let keys = sandbox.root().join("home/.ssh");
		let key = sandbox.key(&keys, "id_mine", "ed25519", "mine");
		// my usual key is one of gpg, as it is on my mac
		let listed = GpgKey::listed(GpgKey::FINGERPRINT, "Me <me@example.invalid>");
		sandbox.gpg_with(&listed);
		sandbox.configured_for_me("user.signingKey", GpgKey::FINGERPRINT);
		let list = sandbox.root().join("signers");
		let friend = format!("friend@example.invalid {}\n", sandbox.key_text(&key));
		fs::write(&list, friend).expect("written");
		sandbox.configured_for_me("gpg.ssh.allowedSignersFile", &list);
		let start = sandbox.settings_of_mine();
		let mut app = TestAppContext::single();
		let (tab, mut cx) = SigningPreferences::in_window(&sandbox, &mut app);
		// an openssh that says garbage about every key, on my disk and on the list, and a gpg that fails
		let answer = sandbox.slow_keys("echo garbage that is no fingerprint");
		fs::write(&answer, "").expect("written");
		sandbox.gpg("exit 2");
		cx.update(|_, cx| cx.set_global(OwnSettingsChanged));
		Preferences::until(&mut cx, |cx| {
			tab.read_with(cx, |tab, _| {
				let not_read = &tab.not_read;
				not_read.keys.is_some() && not_read.gpg.is_some() && not_read.signers.is_some()
			})
		});
		cx.update(|window, _| window.refresh());
		cx.run_until_parked();
		for shown in [
			"key id_mine",
			"keys-not-read",
			"gpg-key 0",
			"gpg-keys-not-read",
			"signer friend@example.invalid",
			"signers-not-read",
		] {
			assert!(cx.debug_bounds(shown).is_some(), "{shown}");
		}
		// the settings were read, so nothing is said about them
		assert!(cx.debug_bounds("settings-not-read").is_none());
		let gpg = SigningKey::Gpg { gpg: String::from(GpgKey::FINGERPRINT) };
		for picked in [SigningKey::from(&key), gpg] {
			cx.update(|window, cx| tab.update(cx, |tab, cx| tab.pick(picked, window, cx)));
		}
		cx.executor().advance_clock(Duration::from_secs(1));
		cx.run_until_parked();
		tab.read_with(&cx, |tab, _| {
			assert_eq!((tab.is_fresh, tab.is_gpg_fresh), (false, false));
			assert_eq!(tab.gpg_keys().map(|keys| keys.len()), Some(1));
			assert_eq!(tab.people(), ["friend@example.invalid"]);
			assert_eq!(tab.chosen_gpg().map(GpgKey::id), Some("E8E8E8E8E8E8E8E8"));
		});
		assert!(cx.debug_bounds("change-settings").is_none());
		assert_eq!(sandbox.settings_of_mine(), start);
		// the next time the tab opens it starts from the rows too, and from no failure
		let tab = Preferences::shown_again::<SigningPreferences>("Signing", &mut cx);
		tab.read_with(&cx, |tab, _| {
			assert_eq!(tab.gpg_keys().map(|keys| keys.len()), Some(1));
			assert_eq!(tab.people(), ["friend@example.invalid"]);
			let keys = tab.kept.keys.as_ref().and_then(|keys| keys.as_ref().ok());
			assert_eq!(keys.map(Vec::len), Some(1));
		});
		// and settings that git can't read any more leave what they said
		let now = tab.read_with(&cx, |tab, _| tab.committer().cloned());
		assert!(now.is_some());
		fs::write(sandbox.root().join("home/.gitconfig"), "[broken").expect("written");
		cx.update(|_, cx| cx.set_global(OwnSettingsChanged));
		Preferences::until(&mut cx, |cx| tab.read_with(cx, |tab, _| tab.not_read.committer.is_some()));
		assert_eq!(tab.read_with(&cx, |tab, _| tab.committer().cloned()), now);
		cx.update(|window, _| window.refresh());
		cx.run_until_parked();
		assert!(cx.debug_bounds("settings-not-read").is_some());
		assert!(cx.debug_bounds("signs-now").is_some());
	}
}
