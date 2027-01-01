use {
	super::{
		host_changes::HostChanges,
		off::Off,
		openssh_choice::OpenSshChoice,
		own_settings::{OwnSettings, OwnSettingsChanged},
		preferences::Preferences,
		repository_settings::RepositorySettings,
		setting_changes::AtHome,
		signing_keys::{Choice, SigningKeys},
	},
	crate::{
		git::{HostKey, HostKeys, HostLogin, HostName, HostSigning, LoginKey, Signing, SigningKey},
		vcs::Failure,
	},
	gpui::{
		App, AppContext, Context, Entity, Global, IntoElement, ParentElement, Render, SharedString, Styled, Task, Window,
		div, prelude::*, px,
	},
	gpui_component::{
		ActiveTheme, Sizable, Size,
		button::{Button, ButtonVariants},
		h_flex,
		input::{Input, InputEvent, InputState},
		v_flex,
	},
	std::path::PathBuf,
};

/// what a cell says about one use of one host: the words on its menu, what stands below it, and how it looks
struct Cell<Chosen> {
	shown: SharedString,
	/// what explains the words, and whether it is something to act on
	note: Option<(SharedString, bool)>,
	/// whether what is chosen can't be used as it is
	is_wrong: bool,
	choices: Vec<Choice<Chosen>>,
}

/// the hosts with a key as they were read last, kept for as long as the app runs, so that the tab has their rows the
/// moment it opens again, while everything is read anew behind them
#[derive(Clone, Default)]
struct Kept {
	rows: Vec<HostKeys>,
	logs_in_itself: bool,
}

impl Global for Kept {}

/// the tab with the key that each host logs in with and the one that signs for it
pub struct HostPreferences {
	own: Entity<OwnSettings>,
	/// what each host answered, and nothing for one that was not asked yet
	rows: Vec<HostKeys>,
	/// whether the hosts with a key were read at all, because until then nobody can say that there are none
	is_read: bool,
	/// the hosts that have a row, each of which keeps it until the tab closes
	shown: Vec<HostName>,
	keys: SigningKeys,
	/// whether a command of my own config logs in, whatever is chosen here
	logs_in_itself: bool,
	field: Entity<InputState>,
	/// why the hosts could not be read
	failure: Option<SharedString>,
	/// why what was typed is no host
	refused: Option<SharedString>,
	reading: Option<Task<()>>,
	reading_keys: Option<Task<()>>,
}

impl HostPreferences {
	const HOST: f32 = 120.;
	const ANY: &'static str = "Any key";
	const USUAL: &'static str = "Your usual key";
	const GONE: &'static str = "This key is gone. Choose another one.";
	/// what a cell says where a small file of the app lies there and does not count
	const IDLE_LOGIN: &'static str =
		"A key is saved for this host but isn't used. Choose it again to use it, or Any key to remove it.";
	const IDLE_SIGNING: &'static str =
		"A key is saved for this host but isn't used. Choose it again to use it, or Your usual key to remove it.";

	pub fn open(preferences: &Entity<Preferences>, window: &mut Window, cx: &mut App) -> Entity<Self> {
		let signing = preferences.read(cx).signing();
		cx.new(|cx| {
			// keys and config files can be changed in a terminal
			cx.observe_window_activation(window, |this: &mut Self, window, cx| {
				if window.is_window_active() {
					this.read(cx);
				}
			})
			.detach();
			cx.observe_global::<OwnSettingsChanged>(Self::read).detach();
			let field = cx.new(|cx| InputState::new(window, cx).placeholder("github.com"));
			cx.subscribe_in(&field, window, |this, _, event, window, cx| {
				if let InputEvent::PressEnter { .. } = event {
					this.add(window, cx);
				}
			})
			.detach();
			let kept = cx.try_global::<Kept>().cloned();
			let is_read = kept.is_some();
			let Kept { rows, logs_in_itself } = kept.unwrap_or_default();
			let mut tab = Self {
				own: OwnSettings::new(signing, cx),
				is_read,
				shown: rows.iter().map(|row| row.host.clone()).collect(),
				rows,
				keys: SigningKeys::default(),
				logs_in_itself,
				field,
				failure: None,
				refused: None,
				reading: None,
				reading_keys: None,
			};
			tab.read(cx);
			tab
		})
	}

	/// asks openssh and git what holds for every host with a key, and for the ones that have a row already
	fn read(&mut self, cx: &mut Context<Self>) {
		let Some(signing) = self.own.read(cx).signing() else {
			return;
		};
		let (asked, shown) = (signing.clone(), self.shown.clone());
		let found = cx.background_spawn(async move {
			let mut hosts = asked.hosts().await?;
			let with_key = hosts.len();
			let keyless = shown.into_iter().filter(|host| !hosts.contains(host));
			let keyless = keyless.collect::<Vec<_>>();
			hosts.extend(keyless);
			let programs = asked.own_programs().await?;
			let rows = asked.host_keys(hosts).await;
			// a host that was only typed, or whose key was removed outside the app, has its row until the tab closes
			let kept = Kept { rows: rows.iter().take(with_key).cloned().collect(), logs_in_itself: programs.logs_in };
			Ok::<_, Failure>((rows, kept))
		});
		self.reading = Some(cx.spawn(async move |this, cx| {
			let found = found.await;
			// the tab may be closed by now
			this
				.update(cx, |this, cx| {
					match found {
						Ok((rows, kept)) => {
							// a host that was typed meanwhile has its row already
							let typed = this.shown.iter();
							let typed = typed.filter(|host| rows.iter().all(|row| row.host != **host));
							let typed = typed.cloned().collect::<Vec<_>>();
							let hosts = rows.iter().map(|row| row.host.clone());
							this.shown = hosts.chain(typed).collect();
							(this.rows, this.logs_in_itself) = (rows, kept.logs_in_itself);
							cx.set_global(kept);
							(this.is_read, this.failure) = (true, None);
						}
						Err(error) => this.failure = Some(error.to_string().into()),
					}
					cx.notify();
				})
				.ok();
		}));
		self.reading_keys = Some(cx.spawn(async move |this, cx| {
			SigningKeys::read(signing, &this, |this| &mut this.keys, cx).await;
		}));
	}

	/// gives the host that was typed a row, where nothing is written until a key is picked
	fn add(&mut self, window: &mut Window, cx: &mut Context<Self>) {
		let typed = String::from(self.field.read(cx).value().trim());
		match HostName::try_from(typed) {
			Ok(host) => {
				if !self.shown.contains(&host) {
					self.shown.push(host);
				}
				self.field.update(cx, |field, cx| field.set_value("", window, cx));
				self.refused = None;
				self.read(cx);
			}
			Err(error) => self.refused = Some(error.to_string().into()),
		}
		cx.notify();
	}

	/// shows what a key for a host would write, and writes it after a yes
	fn pick(
		&self,
		host: HostName,
		key: impl FnOnce() -> Result<HostKey, Failure> + Send + 'static,
		words: (SharedString, SharedString),
		window: &mut Window,
		cx: &mut App,
	) {
		let ask = |signing: Signing| async move { signing.host_change(&host, key()?).await };
		OwnSettings::ask(&self.own, window, cx, ask, |change, own, window, cx| {
			HostChanges::ask(change, words, window, cx, move |change, cx| {
				let write = move |signing: Signing| async move { signing.set_host_key(&change).await };
				own.update(cx, |own, cx| own.change(cx, write).detach());
			});
		});
	}

	fn login(&self, row: &HostKeys) -> Cell<Option<PathBuf>> {
		let choices = |chosen: Option<&PathBuf>, is_any: bool| {
			let any = (Self::ANY.into(), is_any, None);
			let keys = self.keys.logins(chosen.map(PathBuf::as_path));
			[any].into_iter().chain(keys).collect::<Vec<_>>()
		};
		match &row.login {
			Ok(HostLogin::Any) => Cell { shown: Self::ANY.into(), note: None, is_wrong: false, choices: choices(None, true) },
			// nothing is ticked, so that the default can be picked, which takes the file away
			Ok(HostLogin::Idle) => Cell {
				shown: Self::ANY.into(),
				note: Some((Self::IDLE_LOGIN.into(), false)),
				is_wrong: false,
				choices: choices(None, false),
			},
			Ok(HostLogin::Key { file, is_there }) => Cell {
				shown: AtHome(file).to_string().into(),
				note: (!is_there).then(|| (Self::GONE.into(), true)),
				is_wrong: !is_there,
				choices: choices(Some(file), false),
			},
			// another key beside these would be one more that openssh tries, so only the app's own can go
			Ok(HostLogin::Own { keys, ours }) => Cell {
				shown: keys.join(", ").into(),
				note: Some(("From your own ~/.ssh/config".into(), false)),
				is_wrong: false,
				choices: match ours.is_empty() {
					true => Vec::new(),
					false => vec![(Self::ANY.into(), false, None)],
				},
			},
			// nothing is ticked, so that every choice can be picked, and the way back to any key above all
			Err(error) => Cell {
				shown: "Unknown".into(),
				note: Some((error.to_string().into(), true)),
				is_wrong: false,
				choices: choices(None, false),
			},
		}
	}

	fn signing(&self, row: &HostKeys) -> Cell<Option<SigningKey>> {
		let choices = |chosen: Option<&SigningKey>, is_usual: bool| {
			let keys = self.keys.all().map(|key| {
				let is_chosen = chosen == Some(&key);
				(self.keys.label(&key), is_chosen, Some(key))
			});
			let usual = (Self::USUAL.into(), is_usual, None);
			[usual].into_iter().chain(keys).collect::<Vec<_>>()
		};
		match &row.signing {
			Ok(HostSigning::Usual) => {
				Cell { shown: Self::USUAL.into(), note: None, is_wrong: false, choices: choices(None, true) }
			}
			Ok(HostSigning::Idle) => Cell {
				shown: Self::USUAL.into(),
				note: Some((Self::IDLE_SIGNING.into(), false)),
				is_wrong: false,
				choices: choices(None, false),
			},
			Ok(HostSigning::Key { key, is_there }) => Cell {
				shown: self.keys.label(key),
				note: (!is_there).then(|| (Self::GONE.into(), true)),
				is_wrong: !is_there,
				choices: choices(Some(key), false),
			},
			Ok(HostSigning::Other(committer, origin)) => Cell {
				shown: match committer.signs_with() {
					Some(key) => key.to_string().into(),
					None => "No key".into(),
				},
				note: Some((RepositorySettings::origin(origin.as_ref()).into(), false)),
				is_wrong: false,
				choices: choices(None, false),
			},
			Err(error) => Cell {
				shown: "Unknown".into(),
				note: Some((error.to_string().into(), true)),
				is_wrong: false,
				choices: choices(None, false),
			},
		}
	}

	/// a menu with what explains it below
	fn cell<Chosen: Clone + 'static>(
		id: String,
		cell: Cell<Chosen>,
		pick: impl Fn(Chosen, (SharedString, SharedString), &mut Window, &mut App) + 'static,
		cx: &App,
	) -> impl IntoElement {
		let theme = cx.theme();
		let note = cell.note.map(|(words, is_urgent)| {
			let color = match is_urgent {
				true => theme.danger,
				false => theme.muted_foreground,
			};
			div().text_xs().text_color(color).child(words)
		});
		let (is_off, is_wrong) = (cell.choices.is_empty(), cell.is_wrong);
		let before = cell.shown.clone();
		// the tick is what the programs answered, so the ticked choice is nothing to ask about, and every other
		// one is, whatever the app wrote before
		let choices = cell.choices.into_iter().map(|(words, is_chosen, chosen)| {
			// with its words, because the sheet names the key as the menu did
			let picked = (!is_chosen).then(|| (words.clone(), chosen));
			(words, is_chosen, picked)
		});
		let menu = SigningKeys::menu_as(
			id,
			cell.shown,
			// beside the field for a new host below, which is small
			Size::Small,
			choices.collect(),
			move |picked: Option<(SharedString, Chosen)>, window, cx| {
				if let Some((new, chosen)) = picked {
					pick(chosen, (new, before.clone()), window, cx)
				}
			},
			move |button| match is_wrong {
				true => button.danger().off(is_off),
				false => button.off(is_off),
			},
		);
		v_flex().flex_1().min_w_0().gap_1().child(Preferences::line(menu)).children(note)
	}

	fn row(&self, place: usize, host: &HostName, cx: &Context<Self>) -> impl IntoElement + use<> {
		let name = SharedString::from(host.to_string());
		let cells = self.rows.iter().find(|row| row.host == *host).map(|row| {
			let (this, logs_in) = (cx.entity().downgrade(), host.clone());
			let login = Self::cell(
				format!("logs-in {host}"),
				self.login(row),
				move |key: Option<PathBuf>, words, window, cx| {
					let host = logs_in.clone();
					let key = move || {
						let key = key.map(|key| LoginKey::beside(&key)).transpose()?;
						Ok(HostKey::LogsIn(key))
					};
					this.update(cx, |this, cx| this.pick(host, key, words, window, cx)).ok();
				},
				cx,
			);
			let (this, signs) = (cx.entity().downgrade(), host.clone());
			let signing = Self::cell(
				format!("signs {host}"),
				self.signing(row),
				move |key: Option<SigningKey>, words, window, cx| {
					let host = signs.clone();
					this.update(cx, |this, cx| this.pick(host, move || Ok(HostKey::Signs(key)), words, window, cx)).ok();
				},
				cx,
			);
			[login.into_any_element(), signing.into_any_element()]
		});
		h_flex()
			.id(("host", place))
			.debug_selector(|| format!("host {name}"))
			.items_baseline()
			.gap_3()
			.child(
				Preferences::line(div().truncate().child(name.clone()))
					.debug_selector(|| String::from("label Host"))
					.flex_none()
					.w(px(Self::HOST)),
			)
			.children(cells.into_iter().flatten())
	}

	/// what holds for every row, in small letters below the table
	fn notes(&self) -> Vec<SharedString> {
		let signing = self.rows.iter();
		let signing = signing.filter(|row| matches!(row.signing, Ok(HostSigning::Key { .. })));
		let two = (signing.count() > 1).then_some(
			"If a repository has remotes on two of these hosts, the one lower in this list decides the signing key.",
		);
		let own = self.logs_in_itself.then_some(OpenSshChoice::LOGS_IN_ITSELF);
		let always = [
			"A key selected here is used for every repository on that host, in Gooey and in Terminal. A repository's own key overrides it.",
			"Any key (Logs in with): SSH tries each key it finds.",
			"Your usual key (Signs with): commits are signed with the key selected in the Signing tab.",
			"To get a green tick on commits signed with an SSH key, add that key to the allowed signers in the Signing tab.",
		];
		let notes = always.into_iter().chain(two).chain(own);
		notes.map(SharedString::from).collect()
	}
}

impl Render for HostPreferences {
	fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
		let theme = cx.theme();
		let muted = theme.muted_foreground;
		let title = |words: &'static str| div().flex_1().min_w_0().child(words);
		let titles = h_flex()
			.gap_3()
			.text_xs()
			.text_color(muted)
			.child(div().flex_none().w(px(Self::HOST)).child("Host"))
			.child(title("Logs in with"))
			.child(title("Signs with"));
		let rows = self.shown.iter().enumerate();
		let rows = rows.map(|(place, host)| self.row(place, host, cx));
		let rows = rows.collect::<Vec<_>>();
		// the line has its place before the hosts are read, so that nothing below it moves when there are none
		let none = rows.is_empty().then(|| {
			let none = div().text_color(muted).child("No host has a key of its own yet. Add one below.");
			match self.is_read {
				true => none.debug_selector(|| String::from("no-hosts")),
				false => none.invisible(),
			}
		});
		let add = Button::new("add-host")
			.debug_selector(|| String::from("add-host"))
			.label("Add Host")
			.small()
			.on_click(cx.listener(|this, _, window, cx| this.add(window, cx)));
		let field = div().debug_selector(|| String::from("host-field")).w(px(220.)).child(Input::new(&self.field).small());
		let said = |words: &Option<SharedString>, selector: &'static str| {
			words
				.clone()
				.map(|words| div().debug_selector(move || String::from(selector)).text_color(theme.danger).child(words))
		};
		let (failure, refused) = (said(&self.failure, "hosts-not-read"), said(&self.refused, "no-host"));
		let notes = self.notes().into_iter().map(|note| div().child(note));
		v_flex()
			.gap_4()
			.text_sm()
			.children(failure)
			.child(v_flex().gap_3().child(titles).children(none).children(rows))
			.child(v_flex().gap_1().child(h_flex().gap_2().child(field).child(add)).children(refused))
			.child(v_flex().gap_1().text_xs().text_color(muted).children(notes))
			.child(self.own.clone())
	}
}

#[cfg(test)]
mod tests {
	use {
		super::HostPreferences,
		crate::{
			git::{HostKey, HostKeys, HostLogin, HostName, HostSigning, LoginKey, SigningKey},
			sandbox::Sandbox,
			ui::{openssh_choice::OpenSshChoice, own_settings::OwnSettingsChanged, preferences::Preferences},
			vcs::Failure,
		},
		gpui::{Entity, TestAppContext, VisualTestContext},
		std::{
			fs,
			path::{Path, PathBuf},
			time::{Duration, Instant},
		},
	};

	impl HostPreferences {
		fn in_window(sandbox: &Sandbox, app: &mut TestAppContext) -> (Entity<Self>, VisualTestContext) {
			let (tab, mut cx) = Preferences::tab_in_window::<Self>(sandbox, "Hosts", app);
			// a click goes to a place, so the rows above it have to be there first
			Preferences::until(&mut cx, |cx| tab.read_with(cx, |tab, _| tab.is_read));
			(tab, cx)
		}

		/// picks from the menu of a cell with the keyboard, the choice that stands so many rows below the first
		fn chosen(menu: &'static str, place: usize, cx: &mut VisualTestContext) {
			Preferences::click(menu, cx);
			for _ in 0..=place {
				cx.simulate_keystrokes("down");
			}
			cx.simulate_keystrokes("enter");
			cx.run_until_parked();
		}

		/// whether a sheet about a change is there once the programs had the time to answer
		fn is_asked(cx: &mut VisualTestContext) -> bool {
			let began = Instant::now();
			Preferences::until(cx, |_| began.elapsed() > Duration::from_millis(600));
			cx.update(|window, _| window.refresh());
			cx.run_until_parked();
			cx.debug_bounds("change-settings").is_some()
		}

		/// types the name of a host and has it added, by the button or by return
		fn typed(tab: &Entity<Self>, name: &str, by_return: bool, cx: &mut VisualTestContext) {
			let name = String::from(name);
			cx.update(|window, cx| {
				let field = tab.read(cx).field.clone();
				field.update(cx, |field, cx| {
					field.set_value(name, window, cx);
					field.focus(window, cx);
				});
			});
			match by_return {
				true => cx.simulate_keystrokes("enter"),
				false => Preferences::click("add-host", cx),
			}
			cx.run_until_parked();
		}

		/// what a host answered, once it did and the answer is as expected
		#[track_caller]
		fn answered(tab: &Entity<Self>, host: &str, cx: &mut VisualTestContext, is_so: impl Fn(&HostKeys) -> bool) {
			let host = HostName::named(host);
			Preferences::until(cx, |cx| {
				tab.read_with(cx, |tab, _| {
					let mut rows = tab.rows.iter();
					rows.find(|row| row.host == host).is_some_and(&is_so)
				})
			});
		}

		fn answer(&self, host: &str) -> &HostKeys {
			let host = HostName::named(host);
			let mut rows = self.rows.iter();
			rows.find(|row| row.host == host).expect("a row")
		}

		fn hosts(&self) -> Vec<String> {
			self.shown.iter().map(HostName::to_string).collect()
		}

		/// picks a key to log in with as the menu of a row does
		fn pick_login(tab: &Entity<Self>, host: &str, public: Option<PathBuf>, cx: &mut VisualTestContext) {
			let host = HostName::named(host);
			cx.update(|window, cx| {
				tab.update(cx, |tab, cx| {
					let key = move || {
						let key = public.map(|key| LoginKey::beside(&key)).transpose()?;
						Ok(HostKey::LogsIn(key))
					};
					let words = ("the new key".into(), "what the cell said".into());
					tab.pick(host, key, words, window, cx);
				})
			});
		}
	}

	#[test]
	fn add_test_host_that_is_typed_gets_a_row_at_once_and_nothing_is_written_for_it() {
		let sandbox = Sandbox::with_own_ssh();
		let home = sandbox.root().join("home");
		let mut app = TestAppContext::single();
		let (tab, mut cx) = HostPreferences::in_window(&sandbox, &mut app);
		assert_eq!(tab.read_with(&cx, |tab, _| tab.hosts()), [""; 0]);
		HostPreferences::typed(&tab, " GitHub.com ", false, &mut cx);
		// the row is there before either program has answered
		assert_eq!(tab.read_with(&cx, |tab, _| tab.hosts()), ["github.com"]);
		assert_eq!(tab.read_with(&cx, |tab, cx| tab.field.read(cx).value()), "");
		HostPreferences::answered(&tab, "github.com", &mut cx, |row| {
			(&row.login, &row.signing) == (&Ok(HostLogin::Any), &Ok(HostSigning::Usual))
		});
		// return does what the button does, and a host that has its row gets no second one
		HostPreferences::typed(&tab, "tangled.org", true, &mut cx);
		HostPreferences::typed(&tab, "github.com", true, &mut cx);
		let hosts = ["github.com", "tangled.org"];
		assert_eq!(tab.read_with(&cx, |tab, _| tab.hosts()), hosts);
		HostPreferences::answered(&tab, "tangled.org", &mut cx, |_| true);
		assert_eq!(tab.read_with(&cx, |tab, _| tab.hosts()), hosts);
		for name in ["https://github.com/me", "git@github.com", "", "a b", "*"] {
			HostPreferences::typed(&tab, name, true, &mut cx);
			let (refused, typed, hosts) =
				tab.read_with(&cx, |tab, cx| (tab.refused.clone(), tab.field.read(cx).value(), tab.hosts()));
			assert_eq!(refused.as_deref(), Some("Type just the host name, like github.com"), "{name}");
			// what was typed stays, to be corrected
			assert_eq!((&*typed, hosts.len()), (name.trim(), 2), "{name}");
		}
		assert!(cx.debug_bounds("no-host").is_some());
		// a row alone is nothing that openssh or git could read
		for written in [".ssh", ".config", ".gitconfig"] {
			assert!(!home.join(written).exists(), "{written}");
		}
	}

	#[test]
	fn pick_test_key_is_shown_first_and_written_after_a_yes_and_the_undo_of_the_tab_takes_it_back() {
		let sandbox = Sandbox::with_own_ssh();
		let keys = sandbox.root().join("home/.ssh");
		let key = sandbox.key(&keys, "id_github", "ed25519", "");
		let small = keys.join("gooey/github.com.conf");
		let mut app = TestAppContext::single();
		let (tab, mut cx) = HostPreferences::in_window(&sandbox, &mut app);
		HostPreferences::typed(&tab, "github.com", true, &mut cx);
		HostPreferences::answered(&tab, "github.com", &mut cx, |_| true);
		let pick = |key: Option<PathBuf>, cx: &mut VisualTestContext| {
			Preferences::asked(cx, |cx| HostPreferences::pick_login(&tab, "github.com", key, cx));
		};
		pick(Some(key.clone()), &mut cx);
		// the sheet shows the lines that my config gets, and cancel leaves it without them
		assert!(cx.debug_bounds("lead").is_some());
		cx.simulate_keystrokes("escape");
		cx.run_until_parked();
		assert!(!small.exists() && !keys.join("config").exists());
		pick(Some(key.clone()), &mut cx);
		cx.simulate_keystrokes("enter");
		let chosen = HostLogin::Key { file: keys.join("id_github"), is_there: true };
		HostPreferences::answered(&tab, "github.com", &mut cx, |row| row.login == Ok(chosen.clone()));
		assert!(small.exists() && keys.join("config").exists());
		// the key that openssh names already is ticked in the menu, and nothing to ask about
		Preferences::until(&mut cx, |cx| tab.read_with(cx, |tab, _| tab.keys.ssh.len() == 1));
		HostPreferences::chosen("logs-in github.com", 1, &mut cx);
		assert!(!HostPreferences::is_asked(&mut cx));
		pick(None, &mut cx);
		// the lines are there by now, and the default needs none
		assert!(cx.debug_bounds("lead").is_none());
		cx.simulate_keystrokes("escape");
		cx.run_until_parked();
		assert!(small.exists());
		Preferences::click("undo-own-settings", &mut cx);
		HostPreferences::answered(&tab, "github.com", &mut cx, |row| row.login == Ok(HostLogin::Any));
		assert!(!small.exists());
		// the row stays until the tab closes, though the host has no key any more
		assert_eq!(tab.read_with(&cx, |tab, _| tab.hosts()), ["github.com"]);
	}

	#[test]
	fn login_test_cell_says_what_openssh_answers_and_offers_no_second_key_beside_a_line_of_mine() {
		let sandbox = Sandbox::with_own_ssh();
		let keys = sandbox.root().join("home/.ssh");
		let key = sandbox.key(&keys, "id_github", "ed25519", "");
		let config = keys.join("config");
		fs::write(&config, "Host work.example\n IdentityFile /k/id_work\n").expect("written");
		let mut app = TestAppContext::single();
		let (tab, mut cx) = HostPreferences::in_window(&sandbox, &mut app);
		for host in ["work.example", "github.com"] {
			HostPreferences::typed(&tab, host, true, &mut cx);
			HostPreferences::answered(&tab, host, &mut cx, |_| true);
		}
		let cell = |host: &str, cx: &mut VisualTestContext| {
			tab.read_with(cx, |tab, _| {
				let cell = tab.login(tab.answer(host));
				let note = cell.note.map(|(words, is_urgent)| (String::from(&*words), is_urgent));
				let choices = cell.choices.into_iter();
				let choices = choices.map(|(words, is_chosen, _)| (String::from(&*words), is_chosen));
				(String::from(&*cell.shown), note, cell.is_wrong, choices.collect::<Vec<_>>())
			})
		};
		let own = Some((String::from("From your own ~/.ssh/config"), false));
		assert_eq!(cell("work.example", &mut cx), (String::from("/k/id_work"), own.clone(), false, Vec::new()));
		let private = keys.join("id_github").display().to_string();
		let choices = |is_any: bool| vec![(String::from("Any key"), is_any), (private.clone(), !is_any)];
		assert_eq!(cell("github.com", &mut cx), (String::from("Any key"), None, false, choices(true)));
		sandbox.log_in("github.com", Some(&key)).expect("written");
		cx.update(|_, cx| cx.set_global(OwnSettingsChanged));
		HostPreferences::answered(&tab, "github.com", &mut cx, |row| matches!(row.login, Ok(HostLogin::Key { .. })));
		assert_eq!(cell("github.com", &mut cx), (private.clone(), None, false, choices(false)));
		// a line of my own beside the key of the app: both are said, and only the app's own can go
		let lines = fs::read_to_string(&config).expect("readable");
		fs::write(&config, format!("{lines}Host github.com\n IdentityFile /k/own\n")).expect("written");
		cx.update(|_, cx| cx.set_global(OwnSettingsChanged));
		HostPreferences::answered(&tab, "github.com", &mut cx, |row| matches!(row.login, Ok(HostLogin::Own { .. })));
		assert_eq!(
			cell("github.com", &mut cx),
			(format!("{private}, /k/own"), own, false, vec![(String::from("Any key"), false)])
		);
		// and a key whose file went away is said in the place of the key
		fs::write(&config, lines).expect("written");
		fs::remove_file(keys.join("id_github")).expect("removed");
		fs::remove_file(&key).expect("removed");
		cx.update(|_, cx| cx.set_global(OwnSettingsChanged));
		HostPreferences::answered(&tab, "github.com", &mut cx, |row| {
			matches!(row.login, Ok(HostLogin::Key { is_there: false, .. }))
		});
		let gone = String::from("This key is gone. Choose another one.");
		let (shown, note, is_wrong, _) = cell("github.com", &mut cx);
		assert_eq!((shown, note, is_wrong), (private, Some((gone, true)), true));
		// where openssh gave no answer nothing is ticked, so that any key can be picked to take the app's own away
		let unknown =
			HostKeys { host: HostName::named("github.com"), login: Err(Failure::NotAHost), signing: Ok(HostSigning::Usual) };
		let ticked = tab.read_with(&cx, |tab, _| {
			let choices = tab.login(&unknown).choices;
			choices.iter().filter(|(_, is_chosen, _)| *is_chosen).count()
		});
		assert_eq!(ticked, 0);
	}

	#[test]
	fn pick_test_key_that_the_host_has_and_that_my_usual_key_overrules_is_asked_about_and_signs_again() {
		let sandbox = Sandbox::with_own_ssh();
		let keys = sandbox.root().join("home/.ssh");
		let (key, usual) = (sandbox.key(&keys, "id_github", "ed25519", ""), sandbox.key(&keys, "id_usual", "ed25519", ""));
		let chosen = SigningKey::from(&key);
		sandbox.sign_on("github.com", Some(chosen.clone())).expect("written");
		// as an editor leaves it, or a terminal on a new mac: my usual key behind what reads the keys of the hosts
		let mine = sandbox.root().join("home/.gitconfig");
		let behind = format!(
			"{}[user]\n\tsigningKey = {}\n[gpg]\n\tformat = ssh\n",
			fs::read_to_string(&mine).expect("readable"),
			usual.display()
		);
		fs::write(&mine, behind).expect("written");
		let mut app = TestAppContext::single();
		let (tab, mut cx) = HostPreferences::in_window(&sandbox, &mut app);
		HostPreferences::answered(&tab, "github.com", &mut cx, |row| row.signing == Ok(HostSigning::Idle));
		Preferences::until(&mut cx, |cx| tab.read_with(cx, |tab, _| tab.keys.ssh.len() == 2));
		// the menu, as it stands: the usual key and below it the keys by their names, and none of them ticked,
		// because the usual key signs while a file of the host lies there
		let place = tab.read_with(&cx, |tab, _| {
			let cell = tab.signing(tab.answer("github.com"));
			let ticked = cell.choices.iter().position(|(_, is_chosen, _)| *is_chosen);
			let key = cell.choices.iter().position(|(.., key)| *key == Some(chosen.clone()));
			(String::from(&*cell.shown), cell.note, ticked, key)
		});
		let idle =
			"A key is saved for this host but isn't used. Choose it again to use it, or Your usual key to remove it.";
		assert_eq!(place, (String::from("Your usual key"), Some((idle.into(), false)), None, Some(1)));
		// the default can be picked, which is asked about, and cancel leaves the file
		let small = sandbox.root().join("home/.config/git/gooey/github.com.conf");
		Preferences::asked(&mut cx, |cx| HostPreferences::chosen("signs github.com", 0, cx));
		cx.simulate_keystrokes("escape");
		cx.run_until_parked();
		assert!(small.exists());
		// the key is in the small file already, and it is asked about all the same, because it does not count
		Preferences::asked(&mut cx, |cx| HostPreferences::chosen("signs github.com", 1, cx));
		cx.simulate_keystrokes("enter");
		let by_host = HostSigning::Key { key: chosen.clone(), is_there: true };
		HostPreferences::answered(&tab, "github.com", &mut cx, |row| row.signing == Ok(by_host.clone()));
		// and now that it counts, it is the one that is ticked
		HostPreferences::chosen("signs github.com", 1, &mut cx);
		assert!(!HostPreferences::is_asked(&mut cx));
	}

	#[test]
	fn login_test_default_stays_to_pick_while_a_file_that_does_not_count_lies_there_and_takes_it_away() {
		let sandbox = Sandbox::with_own_ssh();
		let keys = sandbox.root().join("home/.ssh");
		let key = sandbox.key(&keys, "id_github", "ed25519", "");
		sandbox.log_in("github.com", Some(&key)).expect("written");
		// the lines of the app taken out of my config by hand, so the small file is read by nobody
		fs::write(keys.join("config"), "").expect("written");
		let small = keys.join("gooey/github.com.conf");
		let mut app = TestAppContext::single();
		let (tab, mut cx) = HostPreferences::in_window(&sandbox, &mut app);
		HostPreferences::answered(&tab, "github.com", &mut cx, |row| row.login == Ok(HostLogin::Idle));
		let cell = tab.read_with(&cx, |tab, _| {
			let cell = tab.login(tab.answer("github.com"));
			let ticked = cell.choices.iter().filter(|(_, is_chosen, _)| *is_chosen);
			(String::from(&*cell.shown), cell.note, ticked.count())
		});
		let idle = "A key is saved for this host but isn't used. Choose it again to use it, or Any key to remove it.";
		assert_eq!(cell, (String::from("Any key"), Some((idle.into(), false)), 0));
		Preferences::asked(&mut cx, |cx| HostPreferences::chosen("logs-in github.com", 0, cx));
		assert!(small.exists());
		cx.simulate_keystrokes("enter");
		HostPreferences::answered(&tab, "github.com", &mut cx, |row| row.login == Ok(HostLogin::Any));
		assert!(!small.exists());
		// now the default is what counts, and its tick is nothing to ask about
		HostPreferences::chosen("logs-in github.com", 0, &mut cx);
		assert!(!HostPreferences::is_asked(&mut cx));
	}

	#[test]
	fn render_test_nothing_moves_when_the_first_read_finds_no_host() {
		let sandbox = Sandbox::with_own_ssh();
		let mut app = TestAppContext::single();
		let (tab, mut cx) = HostPreferences::in_window(&sandbox, &mut app);
		let places = |is_read: bool, cx: &mut VisualTestContext| {
			tab.update(cx, |tab, cx| {
				tab.is_read = is_read;
				cx.notify();
			});
			cx.update(|window, _| window.refresh());
			cx.run_until_parked();
			let button = cx.debug_bounds("add-host").expect("the button");
			(button, cx.debug_bounds("no-hosts"))
		};
		let (before, unsaid) = places(false, &mut cx);
		let (after, said) = places(true, &mut cx);
		assert_eq!(before, after);
		// nobody can say that there are none before they were read
		assert_eq!((unsaid, said.is_some()), (None, true));
	}

	#[test]
	fn open_test_hosts_with_a_key_have_their_rows_at_once_when_the_tab_opens_again() {
		let sandbox = Sandbox::with_own_ssh();
		let key = sandbox.key_file("id_github");
		sandbox.log_in("github.com", Some(&key)).expect("written");
		let mut app = TestAppContext::single();
		let (tab, mut cx) = HostPreferences::in_window(&sandbox, &mut app);
		// a host that was only typed keeps its row until the tab closes, and no longer
		HostPreferences::typed(&tab, "tangled.org", true, &mut cx);
		HostPreferences::answered(&tab, "tangled.org", &mut cx, |_| true);
		let tab = Preferences::shown_again::<HostPreferences>("Hosts", &mut cx);
		let places = |cx: &mut VisualTestContext| {
			cx.update(|window, _| window.refresh());
			cx.run_until_parked();
			["logs-in github.com", "host tangled.org", "add-host"].map(|selector| cx.debug_bounds(selector))
		};
		HostPreferences::answered(&tab, "github.com", &mut cx, |_| true);
		Preferences::until(&mut cx, |cx| tab.read_with(cx, |tab, _| tab.is_read));
		let before = places(&mut cx);
		let there = before.map(|place| place.is_some());
		assert_eq!(there, [true, false, true]);
		// an openssh that does not answer, which every read waits for
		let slow = sandbox.openssh("slow", "sleep 600", None);
		sandbox.runner().use_openssh(Some(slow)).expect("chosen");
		let tab = Preferences::shown_again::<HostPreferences>("Hosts", &mut cx);
		assert_eq!(places(&mut cx), before);
		assert_eq!(tab.read_with(&cx, |tab, _| tab.hosts()), ["github.com"]);
	}

	#[test]
	fn render_test_button_and_menus_are_as_tall_as_the_field_for_a_new_host() {
		let sandbox = Sandbox::with_own_ssh();
		let mut app = TestAppContext::single();
		let (tab, mut cx) = HostPreferences::in_window(&sandbox, &mut app);
		HostPreferences::typed(&tab, "github.com", true, &mut cx);
		HostPreferences::answered(&tab, "github.com", &mut cx, |_| true);
		cx.update(|window, _| window.refresh());
		cx.run_until_parked();
		let [field, button, logs_in, signs] = ["host-field", "add-host", "logs-in github.com", "signs github.com"]
			.map(|selector| cx.debug_bounds(selector).expect("drawn"));
		// the button beside the field is as tall as the field, as beside every field of the preferences
		assert_eq!((button.top(), button.size.height), (field.top(), field.size.height));
		// and the two menus of a row are one line of controls of that height
		assert_eq!((logs_in.top(), logs_in.size.height), (signs.top(), field.size.height));
		assert_eq!(signs.size.height, field.size.height);
	}

	#[test]
	fn signing_test_cell_names_the_usual_key_the_key_of_the_host_or_the_file_that_decides() {
		let sandbox = Sandbox::with_own_ssh();
		let keys = sandbox.root().join("home/.ssh");
		let (key, usual) = (sandbox.key(&keys, "id_github", "ed25519", ""), sandbox.key(&keys, "id_usual", "ed25519", ""));
		sandbox.configured_for_me("user.signingKey", &usual);
		sandbox.configured_for_me("gpg.format", "ssh");
		sandbox.configured_for_me("core.sshCommand", "ssh -v");
		for host in ["github.com", "tangled.org"] {
			sandbox.sign_on(host, Some(SigningKey::from(&key))).expect("written");
		}
		let mut app = TestAppContext::single();
		let (tab, mut cx) = HostPreferences::in_window(&sandbox, &mut app);
		HostPreferences::typed(&tab, "other.net", true, &mut cx);
		for host in ["github.com", "tangled.org", "other.net"] {
			HostPreferences::answered(&tab, host, &mut cx, |_| true);
		}
		// the hosts with a key came by themselves, in the order in which git reads them
		let hosts = ["github.com", "tangled.org", "other.net"];
		assert_eq!(tab.read_with(&cx, |tab, _| tab.hosts()), hosts);
		Preferences::until(&mut cx, |cx| tab.read_with(cx, |tab, _| tab.keys.ssh.len() == 2));
		let cell = |host: &str, cx: &mut VisualTestContext| {
			tab.read_with(cx, |tab, _| {
				let cell = tab.signing(tab.answer(host));
				let note = cell.note.map(|(words, is_urgent)| (String::from(&*words), is_urgent));
				let mut choices = cell.choices.iter();
				let chosen = choices.find(|(_, is_chosen, _)| *is_chosen);
				let chosen = chosen.map(|(words, ..)| String::from(&**words));
				(String::from(&*cell.shown), note, cell.is_wrong, chosen)
			})
		};
		let named = |key: &Path| key.display().to_string();
		assert_eq!(
			cell("other.net", &mut cx),
			(String::from("Your usual key"), None, false, Some(String::from("Your usual key")))
		);
		assert_eq!(cell("github.com", &mut cx), (named(&key), None, false, Some(named(&key))));
		let notes = tab.read_with(&cx, |tab, _| tab.notes());
		let notes = notes.iter().map(|note| &**note).collect::<Vec<_>>();
		assert_eq!(
			notes,
			[
				"A key selected here is used for every repository on that host, in Gooey and in Terminal. A repository's own key overrides it.",
				"Any key (Logs in with): SSH tries each key it finds.",
				"Your usual key (Signs with): commits are signed with the key selected in the Signing tab.",
				"To get a green tick on commits signed with an SSH key, add that key to the allowed signers in the Signing tab.",
				"If a repository has remotes on two of these hosts, the one lower in this list decides the signing key.",
				OpenSshChoice::LOGS_IN_ITSELF
			]
		);
		// a condition of my own behind the lead decides, and the cell says which file it is
		let work = sandbox.root().join("home/.gitconfig-work");
		fs::write(&work, "[user]\n\tsigningKey = /k/work.pub\n").expect("written");
		let mine = sandbox.root().join("home/.gitconfig");
		let own = format!(
			"{}[includeIf \"hasconfig:remote.*.url:git@github.com:*/**\"]\n\tpath = {}\n",
			fs::read_to_string(&mine).expect("readable"),
			work.display()
		);
		fs::write(&mine, own).expect("written");
		fs::remove_file(&key).expect("removed");
		cx.update(|_, cx| cx.set_global(OwnSettingsChanged));
		HostPreferences::answered(&tab, "github.com", &mut cx, |row| matches!(row.signing, Ok(HostSigning::Other(..))));
		let decides = format!("Set in {}, which Gooey doesn't change", work.display());
		assert_eq!(cell("github.com", &mut cx), (String::from("/k/work.pub"), Some((decides, false)), false, None));
		// and the key of the other host is gone from the disk
		HostPreferences::answered(&tab, "tangled.org", &mut cx, |row| {
			matches!(row.signing, Ok(HostSigning::Key { is_there: false, .. }))
		});
		let gone = String::from("This key is gone. Choose another one.");
		let (shown, note, is_wrong, _) = cell("tangled.org", &mut cx);
		assert_eq!((shown, note, is_wrong), (named(&key), Some((gone, true)), true));
		// with one signing key left that git goes by, nothing is said about two
		let notes = tab.read_with(&cx, |tab, _| tab.notes());
		assert_eq!(notes.len(), 5);
	}
}
