use {
	super::{
		Gooey,
		committer_menu::CommitterMenu,
		off::Off,
		open_menu::Hinted,
		own_settings::{OwnSettings, OwnSettingsChanged},
		preferences::Preferences,
		repository_settings::RepositorySettings,
		signing_keys::SigningKeys,
	},
	crate::{
		git::{ActiveIdentity, Committer, Identity, Setting, SigningKey},
		settings::{Settings, SettingsFile},
		vcs::Failure,
	},
	gpui::{
		AnyElement, App, AppContext, ClickEvent, Context, Entity, IntoElement, ParentElement, Render, Styled, Task,
		WeakEntity, Window, div, prelude::*,
	},
	gpui_component::{
		ActiveTheme, Sizable, Size,
		button::{Button, ButtonVariants},
		h_flex,
		input::{Input, InputEvent, InputState},
		tag::Tag,
		v_flex,
	},
	gpui_kit_assets::IconName,
};

/// the fields for an identity that is added or changed
struct Form {
	/// which one of the list is changed, and nothing for a new one
	of: Option<usize>,
	name: Entity<InputState>,
	email: Entity<InputState>,
	key: Option<SigningKey>,
}

impl Form {
	fn identity(&self, cx: &App) -> Option<Identity> {
		Self::typed([&self.name, &self.email], self.key.clone(), cx)
	}

	/// a commit needs both, and git leaves out the spaces around them
	fn typed(fields: [&Entity<InputState>; 2], signing_key: Option<SigningKey>, cx: &App) -> Option<Identity> {
		let [name, email] = fields.map(|field| String::from(field.read(cx).value().trim()));
		(!name.is_empty() && !email.is_empty()).then_some(Identity { name, email, signing_key })
	}
}

/// the tab with the names and addresses that i commit under
pub struct IdentityPreferences {
	/// not held, because the window holds this tab, and the two would keep each other after it closed
	preferences: WeakEntity<Preferences>,
	own: Entity<OwnSettings>,
	/// what git commits under by default, and nothing until it was asked
	committer: Option<Result<Committer, Failure>>,
	/// the name and the email of git's own settings, each with what was read into it last, as the field shows it
	/// what i typed stays while the settings change behind it
	mine: [(Entity<InputState>, String); 2],
	/// the keys that an identity can sign with
	keys: SigningKeys,
	form: Option<Form>,
	/// what each change of the list is called, and the list from before it, with the newest at the end
	before: Vec<(String, Vec<Identity>)>,
	reading: Option<Task<()>>,
}

impl IdentityPreferences {
	pub fn open(preferences: &Entity<Preferences>, window: &mut Window, cx: &mut App) -> Entity<Self> {
		let signing = preferences.read(cx).signing();
		cx.new(|cx| {
			// the default can be changed in a terminal
			cx.observe_window_activation(window, |this: &mut Self, window, cx| {
				if window.is_window_active() {
					this.read(window, cx);
				}
			})
			.detach();
			cx.observe_global_in::<OwnSettingsChanged>(window, Self::read).detach();
			cx.observe_global::<SettingsFile>(|_, cx| cx.notify()).detach();
			let mine = ["Name", "Email"].map(|placeholder| {
				let field = cx.new(|cx| InputState::new(window, cx).placeholder(placeholder));
				cx.subscribe_in(&field, window, |this: &mut Self, _, event, window, cx| match event {
					InputEvent::PressEnter { .. } => this.save_mine(window, cx),
					_ => cx.notify(),
				})
				.detach();
				(field, String::new())
			});
			let mut tab = Self {
				mine,
				preferences: preferences.downgrade(),
				own: OwnSettings::new(signing, cx),
				committer: None,
				keys: SigningKeys::default(),
				form: None,
				before: Vec::new(),
				reading: None,
			};
			tab.read(window, cx);
			tab
		})
	}

	fn read(&mut self, window: &mut Window, cx: &mut Context<Self>) {
		let Some(signing) = self.own.read(cx).signing() else {
			return;
		};
		let asked = signing.clone();
		let committer = cx.background_spawn(async move { asked.committer().await });
		self.reading = Some(cx.spawn_in(window, async move |this, cx| {
			let committer = committer.await;
			// the tab may be closed by now
			this
				.update_in(cx, |this, window, cx| {
					this.committer = Some(committer);
					this.fill(window, cx);
					cx.notify();
				})
				.ok();
			SigningKeys::read(signing, &this, |this| &mut this.keys, cx).await;
		}));
	}

	/// puts what git's own settings say into the fields, but never over something that i typed there
	fn fill(&mut self, window: &mut Window, cx: &mut Context<Self>) {
		let Some(active) = self.active() else {
			return;
		};
		let found = [&active.name, &active.email]
			.map(|value| String::from_utf8_lossy(value.as_deref().unwrap_or_default()).into_owned());
		for ((field, filled), found) in self.mine.iter_mut().zip(found) {
			let shown = field.read(cx).value();
			// what i typed and saved is there without the spaces around it
			let is_known = [filled.trim(), found.trim()].contains(&shown.trim());
			*filled = found;
			if is_known && *shown != *filled {
				field.update(cx, |field, cx| {
					field.set_value(filled.clone(), window, cx);
					// a field has one line, whatever git's settings hold
					*filled = String::from(&*field.value());
				});
			}
		}
	}

	/// the name and email that the fields at the top would give to git, where they say something new
	fn typed(&self, cx: &App) -> Option<Identity> {
		let [name, email] = &self.mine;
		let typed = Form::typed([&name.0, &email.0], None, cx)?;
		(typed.name != name.1.trim() || typed.email != email.1.trim()).then_some(typed)
	}

	fn save_mine(&self, window: &mut Window, cx: &mut Context<Self>) {
		if let Some(identity) = self.typed(cx) {
			self.make_default(identity, window, cx);
		}
	}

	fn active(&self) -> Option<&ActiveIdentity> {
		let committer = self.committer.as_ref()?.as_ref().ok()?;
		Some(&committer.identity)
	}

	/// changes the list of identities, which is given back whole by an undo
	fn change(&mut self, title: String, change: impl FnOnce(&mut Vec<Identity>), cx: &mut Context<Self>) {
		let identities = Settings::current(cx).identities;
		self.before.push((title, identities));
		self.write(change, cx);
	}

	fn write(&mut self, change: impl FnOnce(&mut Vec<Identity>), cx: &mut Context<Self>) {
		self
			.preferences
			.update(cx, |preferences, cx| preferences.change(|settings| change(&mut settings.identities), cx))
			.ok();
		cx.notify();
	}

	fn undo(&mut self, cx: &mut Context<Self>) {
		if let Some((_, before)) = self.before.pop() {
			self.form = None;
			self.write(|identities| *identities = before, cx);
		}
	}

	/// opens the fields with an identity in them, or empty ones for another
	fn edit(&mut self, of: Option<usize>, window: &mut Window, cx: &mut Context<Self>) {
		let shown = of.and_then(|place| Settings::current(cx).identities.get(place).cloned());
		let (name, email, key) = shown.map_or_else(Default::default, |shown| (shown.name, shown.email, shown.signing_key));
		let [name, email] = [("Name", name), ("Email", email)].map(|(placeholder, value)| {
			let field = cx.new(|cx| InputState::new(window, cx).placeholder(placeholder).default_value(value));
			cx.subscribe(&field, |_, _, _: &InputEvent, cx| cx.notify()).detach();
			field
		});
		name.update(cx, |name, cx| name.focus(window, cx));
		self.form = Some(Form { of, name, email, key });
		cx.notify();
	}

	fn cancel(&mut self, cx: &mut Context<Self>) {
		self.form = None;
		cx.notify();
	}

	fn save(&mut self, cx: &mut Context<Self>) {
		let Some(form) = &self.form else {
			return;
		};
		let (of, Some(identity)) = (form.of, form.identity(cx)) else {
			return;
		};
		let title = match of {
			Some(_) => format!("Change {}", identity.name),
			None => format!("Add {}", identity.name),
		};
		self.form = None;
		self.change(
			title,
			move |identities| match of.and_then(|place| identities.get_mut(place)) {
				Some(changed) => *changed = identity,
				None => identities.push(identity),
			},
			cx,
		);
	}

	fn remove(&mut self, place: usize, cx: &mut Context<Self>) {
		// the fields of another one would point at the wrong place
		self.form = None;
		let identities = Settings::current(cx).identities;
		if let Some(removed) = identities.get(place) {
			let title = format!("Remove {}", removed.name);
			self.change(
				title,
				move |identities| {
					identities.remove(place);
				},
				cx,
			);
		}
	}

	fn make_default(&self, identity: Identity, window: &mut Window, cx: &mut Context<Self>) {
		OwnSettings::propose(&self.own, window, cx, |signing| async move { signing.identity_setup(&identity).await });
	}

	fn row(&self, place: usize, identity: &Identity, is_default: bool, cx: &Context<Self>) -> impl IntoElement + use<> {
		let muted = cx.theme().muted_foreground;
		let default_key = self.committer.as_ref().and_then(|committer| {
			let committer = committer.as_ref().ok()?;
			CommitterMenu::signs_with(committer)
		});
		// the default one signs with the key of git's settings, also where that is no key of its own
		let key = match (&identity.signing_key, default_key) {
			(Some(key), _) => format!("Signs with {}", self.keys.label(key)),
			(None, Some(key)) if is_default => {
				format!("No key of its own, Git signs with {key}")
			}
			(None, _) => String::from("No key of its own"),
		};
		let person = v_flex()
			.debug_selector(|| format!("identity {place}"))
			.flex_1()
			.min_w_0()
			.child(
				h_flex()
					.gap_2()
					.child(div().truncate().child(identity.name.clone()))
					.children(is_default.then(|| Tag::secondary().xsmall().child("Default"))),
			)
			.child(div().truncate().text_color(muted).child(identity.email.clone()))
			.child(div().text_xs().text_color(muted).child(key));
		let chosen = identity.clone();
		let default = Button::new(("make-default", place))
			.debug_selector(|| format!("make-default {place}"))
			.label("Make Default")
			.xsmall()
			.on_click(cx.listener(move |this, _, window, cx| this.make_default(chosen.clone(), window, cx)));
		h_flex()
			.w_full()
			.gap_2()
			.child(person)
			.children((!is_default).then_some(default))
			.child(
				Button::new(("change", place))
					.debug_selector(|| format!("change {place}"))
					.label("Change…")
					.xsmall()
					.on_click(cx.listener(move |this, _, window, cx| this.edit(Some(place), window, cx))),
			)
			.child(
				Button::new(("remove", place))
					.debug_selector(|| format!("remove {place}"))
					.icon(IconName::Close)
					.custom(Gooey::quiet(cx))
					.xsmall()
					.named("Remove from the list")
					.on_click(cx.listener(move |this, _, _, cx| this.remove(place, cx))),
			)
	}

	fn key_menu(&self, form: &Form, cx: &Context<Self>) -> impl IntoElement + use<> {
		let label = |key: &Option<SigningKey>| match key {
			Some(key) => self.keys.label(key),
			None => "No key of its own".into(),
		};
		let keys = self.keys.all().collect::<Vec<_>>();
		// a key that lies somewhere else or is gone stays the one that was chosen
		let elsewhere = form.key.iter().filter(|key| !keys.contains(key)).cloned();
		let elsewhere = elsewhere.collect::<Vec<_>>();
		let keys = keys.into_iter().chain(elsewhere).map(Some);
		let choices = [None].into_iter().chain(keys);
		let choices = choices.map(|key| (label(&key), key == form.key, key));
		let this = cx.entity();
		let shown = label(&form.key);
		SigningKeys::menu(
			"identity-key",
			shown,
			// beside the fields of the form, which are small
			Size::Small,
			choices.collect(),
			move |key, _, cx| {
				this.update(cx, |this, cx| {
					if let Some(form) = &mut this.form {
						form.key = key;
					}
					cx.notify();
				})
			},
		)
	}

	fn fields(&self, form: &Form, cx: &Context<Self>) -> AnyElement {
		let cancel =
			Button::new("cancel-identity").label("Cancel").small().on_click(cx.listener(|this, _, _, cx| this.cancel(cx)));
		let save = Button::new("save-identity")
			.debug_selector(|| String::from("save-identity"))
			.label("Save")
			.small()
			.primary()
			.off(form.identity(cx).is_none())
			.on_click(cx.listener(|this, _, _, cx| this.save(cx)));
		Preferences::form(Self::save, Self::cancel, cx)
			.w_full()
			.gap_2()
			.child(Preferences::field("Name:", Input::new(&form.name).small()))
			.child(Preferences::field("Email:", Input::new(&form.email).small()))
			.child(Preferences::field("Signs with:", self.key_menu(form, cx)))
			.child(h_flex().justify_end().gap_2().child(cancel).child(save))
			.into_any_element()
	}

	/// which file decides about the default identity where the app does not write it
	fn beneath(committer: &Committer) -> Option<String> {
		RepositorySettings::beneath(committer, &[Setting::Name, Setting::Email])
	}

	/// the name and email of git's own settings, to change right there
	fn mine(&self, cx: &Context<Self>) -> impl IntoElement + use<> {
		let theme = cx.theme();
		let muted = theme.muted_foreground;
		let failure = match &self.committer {
			Some(Err(error)) => Some(div().text_color(theme.danger).child(error.to_string())),
			_ => None,
		};
		let committer = self.committer.as_ref();
		let committer = committer.and_then(|committer| committer.as_ref().ok());
		let origin = committer.map(|committer| {
			Self::beneath(committer).unwrap_or_else(|| {
				let [name, email] = [Setting::Name, Setting::Email].map(|setting| committer.origin(setting));
				RepositorySettings::origin(name.or(email))
			})
		});
		let line = |words: String| div().text_xs().text_color(muted).child(words);
		let origin = match origin {
			Some(origin) => line(origin.clone()).debug_selector(move || format!("origin {origin}")),
			// the line has its place before it is known, so that nothing below it moves
			None => line(RepositorySettings::origin(None)).invisible(),
		};
		let save = Button::new("save-mine")
			.debug_selector(|| String::from("save-mine"))
			.label("Save\u{2026}")
			.small()
			.off(self.typed(cx).is_none())
			.on_click(cx.listener(|this, _, window, cx| this.save_mine(window, cx)));
		let [name, email] = &self.mine;
		v_flex()
			.w_full()
			.gap_2()
			.items_start()
			.child(Preferences::line(Input::new(&name.0).small()).debug_selector(|| String::from("my-name")))
			.child(Input::new(&email.0).small())
			.children(failure)
			.child(origin)
			.child(
				div()
					.text_xs()
					.text_color(muted)
					.child("Every repository commits with this name and email, unless you choose another identity for it"),
			)
			.child(h_flex().gap_2().child(save).child(self.own.clone()))
	}
}

impl Render for IdentityPreferences {
	fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
		let muted = cx.theme().muted_foreground;
		let explained = |words: &'static str| div().text_xs().text_color(muted).child(words);
		let identities = Settings::current(cx).identities;
		let default = self.active().and_then(|active| active.saved(&identities));
		let rows = identities.iter().enumerate().map(|(place, identity)| {
			let shown = self.form.as_ref();
			match shown.filter(|form| form.of == Some(place)) {
				Some(form) => self.fields(form, cx),
				None => self.row(place, identity, default == Some(identity), cx).into_any_element(),
			}
		});
		let rows = v_flex()
			.w_full()
			.gap_3()
			.children(rows.collect::<Vec<_>>())
			.children(identities.is_empty().then(|| explained("None yet")));
		let new = self.form.as_ref().filter(|form| form.of.is_none());
		let new = new.map(|form| self.fields(form, cx));
		let add = Button::new("add-identity")
			.debug_selector(|| String::from("add-identity"))
			.label("Add…")
			.small()
			.on_click(cx.listener(|this, _, window, cx| this.edit(None, window, cx)));
		let undo = self.before.last().map(|(title, _)| {
			Button::new("undo-identity")
				.debug_selector(|| String::from("undo-identity"))
				.label(format!("Undo {title}"))
				.small()
				.on_click(cx.listener(|this, click: &ClickEvent, _, cx| {
					// the second half of a double click would take back a change that the button did not name
					if click.click_count() == 1 {
						this.undo(cx);
					}
				}))
		});
		let buttons = h_flex().gap_2().child(add).children(undo);
		let list = v_flex()
			.pt_1p5()
			.gap_3()
			.items_start()
			.child(rows)
			.children(new)
			.children(self.form.is_none().then_some(buttons));
		let for_what = Preferences::lines(explained(
			"For repositories where you commit with another name or email, say for work. Choose one in the repository's Settings. Your Git identity above doesn't need an entry here",
		))
		.text_xs();
		v_flex()
			.gap_5()
			.child(Preferences::row("Your Git identity:", self.mine(cx)))
			.child(Preferences::row("Other identities:", v_flex().child(for_what).child(list)))
	}
}

#[cfg(test)]
mod tests {
	use {
		super::IdentityPreferences,
		crate::{
			git::{GpgKey, Identity},
			sandbox::Sandbox,
			settings::Settings,
			ui::{own_settings::OwnSettingsChanged, preferences::Preferences},
		},
		gpui::{Entity, MouseDownEvent, MouseUpEvent, TestAppContext, VisualTestContext},
		std::{fs, slice},
	};

	impl IdentityPreferences {
		fn in_window(sandbox: &Sandbox, app: &mut TestAppContext) -> (Entity<Self>, VisualTestContext) {
			let (tab, mut cx) = Preferences::tab_in_window::<Self>(sandbox, "Identities", app);
			Preferences::until(&mut cx, |cx| tab.read_with(cx, |tab, _| tab.committer.is_some()));
			(tab, cx)
		}

		fn saved(cx: &mut VisualTestContext) -> Vec<Identity> {
			cx.update(|_, cx| Settings::current(cx).identities)
		}

		/// what stands in the two fields of git's own identity
		fn mine_says(tab: &Entity<Self>, cx: &VisualTestContext) -> [String; 2] {
			tab.read_with(cx, |tab, cx| {
				let fields = tab.mine.each_ref();
				fields.map(|(field, _)| String::from(&*field.read(cx).value()))
			})
		}

		fn type_mine(tab: &Entity<Self>, typed: [&str; 2], cx: &mut VisualTestContext) {
			cx.update(|window, cx| {
				for (place, text) in typed.into_iter().enumerate() {
					let field = tab.read(cx).mine[place].0.clone();
					let text = String::from(text);
					field.update(cx, |field, cx| field.set_value(text, window, cx));
				}
			});
		}

		/// writes a name into the open fields and saves them
		fn named(tab: &Entity<Self>, name: &str, email: &str, cx: &mut VisualTestContext) {
			cx.update(|window, cx| {
				let form = tab.read(cx).form.as_ref().expect("the fields");
				let fields = [(form.name.clone(), name), (form.email.clone(), email)];
				for (field, text) in fields {
					let text = String::from(text);
					field.update(cx, |field, cx| field.set_value(text, window, cx));
				}
			});
			Preferences::click("save-identity", cx);
		}
	}

	#[test]
	fn undo_test_every_change_of_the_list_comes_back_and_a_nameless_one_is_never_saved() {
		let sandbox = Sandbox::new();
		sandbox.configured_for_me("user.name", "Mine");
		sandbox.configured_for_me("user.email", "mine@example.invalid");
		let mut app = TestAppContext::single();
		let (tab, mut cx) = IdentityPreferences::in_window(&sandbox, &mut app);
		Preferences::click("add-identity", &mut cx);
		IdentityPreferences::named(&tab, "Mine", "mine@example.invalid", &mut cx);
		let mine = Identity { name: String::from("Mine"), email: String::from("mine@example.invalid"), signing_key: None };
		assert_eq!(IdentityPreferences::saved(&mut cx), slice::from_ref(&mine));
		Preferences::click("add-identity", &mut cx);
		IdentityPreferences::named(&tab, "  ", "work@example.invalid", &mut cx);
		assert_eq!(IdentityPreferences::saved(&mut cx), slice::from_ref(&mine));
		IdentityPreferences::named(&tab, " Work ", "work@example.invalid", &mut cx);
		let work = Identity { name: String::from("Work"), email: String::from("work@example.invalid"), signing_key: None };
		let both = [mine.clone(), work.clone()];
		assert_eq!(IdentityPreferences::saved(&mut cx), both);
		Preferences::click("change 0", &mut cx);
		IdentityPreferences::named(&tab, "Other", "other@example.invalid", &mut cx);
		assert_eq!(IdentityPreferences::saved(&mut cx)[1], work);
		assert_eq!(IdentityPreferences::saved(&mut cx)[0].name, "Other");
		Preferences::click("undo-identity", &mut cx);
		assert_eq!(IdentityPreferences::saved(&mut cx), both);
		Preferences::click("remove 0", &mut cx);
		assert_eq!(IdentityPreferences::saved(&mut cx), [work]);
		Preferences::click("undo-identity", &mut cx);
		assert_eq!(IdentityPreferences::saved(&mut cx), both);
		// none of this is a change of git's own settings
		assert_eq!(sandbox.settings_of_mine().len(), 2);
	}

	#[test]
	fn save_test_return_saves_and_the_shortcut_that_closes_the_window_works_afterwards() {
		let sandbox = Sandbox::new();
		sandbox.configured_for_me("user.name", "Mine");
		sandbox.configured_for_me("user.email", "mine@example.invalid");
		let mut app = TestAppContext::single();
		let (tab, mut cx) = IdentityPreferences::in_window(&sandbox, &mut app);
		Preferences::click("add-identity", &mut cx);
		cx.simulate_input("Work");
		cx.update(|window, cx| {
			let email = tab.read(cx).form.as_ref().expect("the fields").email.clone();
			email.update(cx, |email, cx| email.set_value("work@example.invalid", window, cx));
		});
		cx.simulate_keystrokes("enter");
		assert_eq!(IdentityPreferences::saved(&mut cx).len(), 1);
		cx.simulate_keystrokes("cmd-w");
		assert_eq!(cx.windows().len(), 0);
	}

	#[test]
	fn form_test_escape_saves_nothing_and_return_saves_once_whatever_has_the_keyboard() {
		let sandbox = Sandbox::new();
		let mut app = TestAppContext::single();
		let (tab, mut cx) = IdentityPreferences::in_window(&sandbox, &mut app);
		let is_open = |cx: &VisualTestContext| tab.read_with(cx, |tab, _| tab.form.is_some());
		for keys in ["escape", "enter", "tab tab enter", "tab tab tab enter"] {
			Preferences::click("add-identity", &mut cx);
			cx.simulate_input("Work");
			cx.simulate_keystrokes("tab");
			// without an email there is nothing to save
			cx.simulate_keystrokes("enter");
			assert!(is_open(&cx), "{keys}");
			cx.simulate_input("work@example.invalid");
			let before = IdentityPreferences::saved(&mut cx).len();
			cx.simulate_keystrokes(keys);
			let saved = IdentityPreferences::saved(&mut cx).len() - before;
			assert_eq!((saved, is_open(&cx)), (usize::from(keys != "escape"), false), "{keys}");
		}
	}

	#[test]
	fn make_default_test_git_commits_under_it_after_a_yes_and_undo_brings_the_old_one_back() {
		let sandbox = Sandbox::new();
		sandbox.configured_for_me("user.name", "Mine");
		sandbox.configured_for_me("user.email", "mine@example.invalid");
		let start = sandbox.settings_of_mine();
		let mut app = TestAppContext::single();
		let (tab, mut cx) = IdentityPreferences::in_window(&sandbox, &mut app);
		Preferences::click("add-identity", &mut cx);
		IdentityPreferences::named(&tab, "Work", "work@example.invalid", &mut cx);
		Preferences::click("make-default 0", &mut cx);
		assert_eq!(sandbox.settings_of_mine(), start);
		Preferences::click("change-settings", &mut cx);
		let is = |name: &'static str| {
			let tab = tab.clone();
			move |cx: &mut VisualTestContext| {
				tab.read_with(cx, |tab, _| {
					let active = tab.active().and_then(|active| active.name.as_deref());
					active == Some(name.as_bytes())
				})
			}
		};
		Preferences::until(&mut cx, is("Work"));
		Preferences::click("undo-own-settings", &mut cx);
		Preferences::until(&mut cx, is("Mine"));
		assert_eq!(sandbox.settings_of_mine(), start);
	}

	#[test]
	fn undo_test_two_identities_that_were_removed_one_after_the_other_both_come_back() {
		let sandbox = Sandbox::new();
		let mut app = TestAppContext::single();
		let (tab, mut cx) = IdentityPreferences::in_window(&sandbox, &mut app);
		for (name, email) in [("One", "one@x.invalid"), ("Two", "two@x.invalid")] {
			Preferences::click("add-identity", &mut cx);
			IdentityPreferences::named(&tab, name, email, &mut cx);
		}
		let both = IdentityPreferences::saved(&mut cx);
		assert_eq!(both.len(), 2);
		Preferences::click("remove 0", &mut cx);
		Preferences::click("remove 0", &mut cx);
		assert_eq!(IdentityPreferences::saved(&mut cx), []);
		Preferences::click("undo-identity", &mut cx);
		assert_eq!(IdentityPreferences::saved(&mut cx), both[1..]);
		cx.update(|window, _| window.refresh());
		cx.run_until_parked();
		assert!(cx.debug_bounds("undo-identity").is_some(), "nothing brings the first one back");
	}

	#[test]
	fn undo_test_click_on_the_tab_that_is_shown_keeps_the_undo() {
		let sandbox = Sandbox::new();
		let mut app = TestAppContext::single();
		let (tab, mut cx) = IdentityPreferences::in_window(&sandbox, &mut app);
		Preferences::click("add-identity", &mut cx);
		IdentityPreferences::named(&tab, "One", "one@x.invalid", &mut cx);
		let one = IdentityPreferences::saved(&mut cx);
		assert_eq!(one.len(), 1);
		Preferences::click("remove 0", &mut cx);
		assert_eq!(IdentityPreferences::saved(&mut cx), []);
		Preferences::click("tab Identities", &mut cx);
		cx.update(|window, _| window.refresh());
		cx.run_until_parked();
		assert!(cx.debug_bounds("undo-identity").is_some(), "the click took the undo away");
		Preferences::click("undo-identity", &mut cx);
		assert_eq!(IdentityPreferences::saved(&mut cx), one);
	}

	#[test]
	fn undo_test_double_click_takes_back_one_change_of_the_list() {
		let sandbox = Sandbox::new();
		let mut app = TestAppContext::single();
		let (tab, mut cx) = IdentityPreferences::in_window(&sandbox, &mut app);
		for (name, email) in [("One", "one@x.invalid"), ("Two", "two@x.invalid")] {
			Preferences::click("add-identity", &mut cx);
			IdentityPreferences::named(&tab, name, email, &mut cx);
		}
		cx.update(|window, _| window.refresh());
		cx.run_until_parked();
		let button = cx.debug_bounds("undo-identity").expect("a button");
		for click_count in [1, 2] {
			cx.simulate_event(MouseDownEvent { position: button.center(), click_count, ..MouseDownEvent::default() });
			cx.simulate_event(MouseUpEvent { position: button.center(), click_count, ..MouseUpEvent::default() });
		}
		let saved = IdentityPreferences::saved(&mut cx).into_iter();
		assert_eq!(saved.map(|one| one.name).collect::<Vec<_>>(), ["One"]);
	}

	#[test]
	fn beneath_test_file_that_wins_over_the_default_of_the_app_is_named() {
		let sandbox = Sandbox::new();
		sandbox.configured_for_me("user.name", "Mine");
		sandbox.configured_for_me("user.email", "mine@example.invalid");
		let committer = || smol::block_on(sandbox.signing().committer()).expect("a committer");
		assert_eq!(IdentityPreferences::beneath(&committer()), None);
		let included = sandbox.root().join("personal");
		fs::write(&included, "[user]\n\temail = other@example.invalid\n").expect("written");
		sandbox.configured_for_me("include.path", &included);
		let named = format!("Set in {}, which Gooey doesn't change", included.display());
		assert_eq!(IdentityPreferences::beneath(&committer()), Some(named));
	}

	#[test]
	fn save_mine_test_fields_hold_what_git_says_and_return_changes_it_after_a_yes() {
		let sandbox = Sandbox::new();
		let mut app = TestAppContext::single();
		// an empty config has empty fields that can be filled
		let (tab, mut cx) = IdentityPreferences::in_window(&sandbox, &mut app);
		assert_eq!(IdentityPreferences::mine_says(&tab, &cx), ["", ""]);
		IdentityPreferences::type_mine(&tab, ["  Me ", ""], &mut cx);
		assert!(tab.read_with(&cx, |tab, cx| tab.typed(cx).is_none()));
		IdentityPreferences::type_mine(&tab, ["  Me ", " me@example.invalid "], &mut cx);
		cx.update(|window, cx| {
			let name = tab.read(cx).mine[0].0.clone();
			name.update(cx, |name, cx| name.focus(window, cx));
		});
		Preferences::asked(&mut cx, |cx| cx.simulate_keystrokes("enter"));
		assert_eq!(sandbox.settings_of_mine(), [""; 0]);
		cx.simulate_keystrokes("enter");
		let written = ["user.email\nme@example.invalid", "user.name\nMe"];
		Preferences::until(&mut cx, |cx| IdentityPreferences::mine_says(&tab, cx) == ["Me", "me@example.invalid"]);
		assert_eq!(sandbox.settings_of_mine(), written);
		assert!(tab.read_with(&cx, |tab, cx| tab.typed(cx).is_none()));
		Preferences::click("undo-own-settings", &mut cx);
		Preferences::until(&mut cx, |cx| IdentityPreferences::mine_says(&tab, cx) == ["", ""]);
		assert_eq!(sandbox.settings_of_mine(), [""; 0]);
	}

	#[test]
	fn mine_test_line_below_the_fields_says_only_what_was_read() {
		let sandbox = Sandbox::new();
		let mut app = TestAppContext::single();
		let (tab, mut cx) = IdentityPreferences::in_window(&sandbox, &mut app);
		let said = |cx: &mut VisualTestContext| {
			cx.update(|window, _| window.refresh());
			cx.run_until_parked();
			let origins = ["Not in any Git settings", "From your global Git settings"];
			let mut origins = origins.into_iter();
			origins.find(|origin| cx.debug_bounds(format!("origin {origin}").leak()).is_some())
		};
		let reads = |cx: &mut VisualTestContext, is_so: fn(&IdentityPreferences) -> bool| {
			cx.update(|_, cx| cx.set_global(OwnSettingsChanged));
			Preferences::until(cx, |cx| tab.read_with(cx, |tab, _| is_so(tab)));
		};
		assert_eq!(said(&mut cx), Some("Not in any Git settings"));
		// one of the two is enough to have a file to name
		sandbox.configured_for_me("user.email", "me@example.invalid");
		reads(&mut cx, |tab| tab.active().is_some_and(|active| active.email.is_some()));
		assert_eq!(said(&mut cx), Some("From your global Git settings"));
		// nobody knows where a name is from that can't be read
		fs::write(sandbox.root().join("home/.gitconfig"), "[broken").expect("written");
		reads(&mut cx, |tab| matches!(tab.committer, Some(Err(_))));
		assert_eq!(said(&mut cx), None);
		// or that nobody has read yet
		tab.update(&mut cx, |tab, cx| {
			tab.committer = None;
			cx.notify();
		});
		assert_eq!(said(&mut cx), None);
	}

	#[test]
	fn read_test_gpg_that_does_not_answer_yet_keeps_nothing_else_waiting() {
		let sandbox = Sandbox::new();
		sandbox.configured_for_me("user.name", "Me");
		sandbox.configured_for_me("user.email", "me@example.invalid");
		sandbox.key(&sandbox.root().join("home/.ssh"), "id", "ed25519", "");
		let answer = sandbox.gpg_that_waits(&GpgKey::listed(GpgKey::FINGERPRINT, "Me"));
		let mut app = TestAppContext::single();
		let (tab, mut cx) = IdentityPreferences::in_window(&sandbox, &mut app);
		let me = ["Me", "me@example.invalid"];
		assert_eq!(IdentityPreferences::mine_says(&tab, &cx), me);
		let keys = |cx: &VisualTestContext| tab.read_with(cx, |tab, _| (tab.keys.ssh.len(), tab.keys.gpg.len()));
		Preferences::until(&mut cx, |cx| keys(cx) == (1, 0));
		// one that was given up would never have its key here
		fs::write(answer, "").expect("written");
		Preferences::until(&mut cx, |cx| keys(cx) == (1, 1));
	}

	#[test]
	fn fill_test_change_in_a_terminal_shows_but_never_takes_the_place_of_what_i_typed() {
		let sandbox = Sandbox::new();
		sandbox.configured_for_me("user.name", "Old");
		sandbox.configured_for_me("user.email", "old@example.invalid");
		let mut app = TestAppContext::single();
		let (tab, mut cx) = IdentityPreferences::in_window(&sandbox, &mut app);
		IdentityPreferences::type_mine(&tab, ["Typed", "old@example.invalid"], &mut cx);
		sandbox.configured_for_me("user.name", "Terminal");
		sandbox.configured_for_me("user.email", "terminal@example.invalid");
		cx.update(|_, cx| cx.set_global(OwnSettingsChanged));
		Preferences::until(&mut cx, |cx| IdentityPreferences::mine_says(&tab, cx) == ["Typed", "terminal@example.invalid"]);
	}

	#[test]
	fn fill_test_name_with_spaces_or_a_line_break_in_git_is_not_taken_for_something_i_typed() {
		for odd in ["Old\nName", " Old "] {
			let sandbox = Sandbox::new();
			sandbox.configured_for_me("user.name", odd);
			sandbox.configured_for_me("user.email", "me@example.invalid");
			let mut app = TestAppContext::single();
			let (tab, mut cx) = IdentityPreferences::in_window(&sandbox, &mut app);
			let read = |cx: &mut VisualTestContext, name: &str| {
				Preferences::until(cx, |cx| {
					tab.read_with(cx, |tab, _| {
						let active = tab.active().and_then(|active| active.name.as_deref());
						active == Some(name.as_bytes())
					})
				});
				cx.run_until_parked();
			};
			read(&mut cx, odd);
			sandbox.configured_for_me("user.name", "Terminal");
			cx.update(|_, cx| cx.set_global(OwnSettingsChanged));
			read(&mut cx, "Terminal");
			let says = IdentityPreferences::mine_says(&tab, &cx);
			assert_eq!(says, ["Terminal", "me@example.invalid"], "{odd:?}");
		}
	}
}
