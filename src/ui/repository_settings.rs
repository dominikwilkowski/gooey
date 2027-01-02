use {
	super::{
		committer_menu::CommitterMenu,
		off::Off,
		own_settings::OwnSettingsChanged,
		preferences::Preferences,
		session::{Loaded, Session},
		setting_changes::{AtHome, SettingChanges},
		signing_keys::SigningKeys,
		switching::Switching,
	},
	crate::{
		git::{
			Action, Allowed, Committer, Login, LoginKey, NamedProgram, Origin, Remote, Repository, Setting, Setup,
			SigningKey, SignsWith,
		},
		jj,
		vcs::{Failure, Tool},
	},
	gpui::{
		App, AppContext, Context, Div, Entity, EventEmitter, InteractiveElement, IntoElement, ParentElement, Render,
		Styled, Subscription, Task, WeakEntity, Window, div,
	},
	gpui_component::{ActiveTheme, Size, StyledExt, button::Button, scroll::ScrollableElement, v_flex},
	smol::future,
	std::{path::PathBuf, sync::Arc},
};

/// the settings of one repository: who commits here and what signs it, and which file says so
pub struct RepositorySettings {
	session: Entity<Session>,
	/// the keys that this repository can sign and log in with
	keys: SigningKeys,
	/// what the settings of a repository of jj show in the place of who commits there
	remotes: Loaded<Vec<Remote>>,
	/// who commits there, by the settings of jj
	committer: Loaded<jj::Committer>,
	reading: Option<Task<()>>,
	/// keys can be made in a terminal, and nothing looks for them before these settings are shown for the first time
	returning: Option<Subscription>,
}

/// the programs that git may run here from now on
impl EventEmitter<Allowed> for RepositorySettings {}

impl RepositorySettings {
	/// how tall the menus of the keys are: as tall as the identity above them, which a label is made to stand beside
	const CONTROL: Size = Size::Medium;

	pub fn new(session: Entity<Session>, cx: &mut Context<Self>) -> Self {
		cx.observe(&session, |_, _, cx| cx.notify()).detach();
		Self {
			session,
			keys: SigningKeys::default(),
			remotes: Loaded::Loading,
			committer: Loaded::Loading,
			reading: None,
			returning: None,
		}
	}

	fn read(&mut self, cx: &mut Context<Self>) {
		let repository = &self.session.read(cx).repository;
		let Some(signing) = repository.git().map(Repository::signing) else {
			let repository = repository.clone();
			let read = cx.background_spawn(async move {
				let committer = async {
					match repository.jj() {
						Some(repository) => repository.committer().await,
						None => Err(Failure::OnlyIn(Tool::Jj)),
					}
				};
				future::zip(repository.remotes(), committer).await
			});
			self.reading = Some(cx.spawn(async move |this, cx| {
				let (remotes, committer) = read.await;
				this
					.update(cx, |this, cx| {
						(this.remotes, this.committer) = (remotes.into(), committer.into());
						cx.notify();
					})
					.ok();
			}));
			return;
		};
		self.reading = Some(cx.spawn(async move |this, cx| {
			SigningKeys::read(signing, &this, |this| &mut this.keys, cx).await;
		}));
	}

	/// shows what a choice would write into the config of the repository, and writes it after a yes
	pub(super) fn propose<Asking>(
		session: &WeakEntity<Session>,
		window: &mut Window,
		cx: &mut App,
		ask: impl FnOnce(Repository) -> Asking,
	) where
		Asking: Future<Output = Result<Setup, Failure>> + Send + 'static,
	{
		let acting = session.clone();
		Session::look(session, "Repository Settings", window, cx, ask, move |setup, window, cx| {
			// where nothing would change there is no question that could be dropped
			let asks = setup.changes().next().is_some();
			if asks && Session::drops_question(&acting, window, cx) {
				return;
			}
			SettingChanges::ask(setup, window, cx, move |setup, cx| {
				acting.update(cx, |session, cx| session.act(Action::Configure(setup), cx)).ok();
			});
		});
	}

	fn sign_with(session: &WeakEntity<Session>, key: Option<SigningKey>, window: &mut Window, cx: &mut App) {
		Self::propose(session, window, cx, |repository| async move {
			match key {
				Some(key) => repository.signing_setup(key).await,
				None => repository.default_signing_setup().await,
			}
		});
	}

	fn log_in_with(session: &WeakEntity<Session>, key: Option<PathBuf>, window: &mut Window, cx: &mut App) {
		Self::propose(session, window, cx, |repository| async move {
			let key = key.map(|key| LoginKey::beside(&key)).transpose()?;
			repository.login_setup(key.as_ref()).await
		});
	}

	/// the key that signs here, where the repository itself says so
	fn signs_with(&self, committer: &Committer) -> impl IntoElement + use<> {
		let origin = committer.origin(Setting::SigningKey);
		let is_own = matches!(origin, Some(Origin::Repository | Origin::Another(_)));
		let signs_with = committer.signs_with().filter(|_| is_own);
		let gpg = committer.gpg_key(&self.keys.gpg);
		let is_chosen = |key: &SigningKey| match key {
			SigningKey::Ssh(file) => signs_with.is_some_and(|chosen| {
				let mut keys = self.keys.ssh.iter().filter(|key| key.file == *file);
				keys.any(|key| chosen.is(key))
			}),
			SigningKey::Gpg { gpg: listed } => is_own && gpg.is_some_and(|chosen| chosen.fingerprint == *listed),
		};
		let keys = self.keys.all().map(|key| (self.keys.label(&key), is_chosen(&key), Some(key)));
		let keys = keys.collect::<Vec<_>>();
		let chosen = keys.iter().find(|(_, is_chosen, _)| *is_chosen);
		let shown = match (chosen, signs_with) {
			(Some((label, ..)), _) => label.clone(),
			(None, Some(key)) => key.to_string().into(),
			(None, None) => "Default".into(),
		};
		let choices = [("Default".into(), signs_with.is_none(), None)].into_iter().chain(keys);
		let session = self.session.downgrade();
		SigningKeys::menu("signs-with", shown, Self::CONTROL, choices.collect(), move |key, window, cx| {
			Self::sign_with(&session, key, window, cx)
		})
	}

	/// the key that this repository logs in to its hosts with
	fn logs_in_with(&self, login: &Login) -> impl IntoElement + use<> {
		let chosen = match login {
			Login::Key(key) => Some(key.file()),
			_ => None,
		};
		let choices = [("Default".into(), *login == Login::Default, None)].into_iter().chain(self.keys.logins(chosen));
		let session = self.session.downgrade();
		let shown = match login {
			Login::Other(_) => "A custom SSH command".into(),
			login => login.to_string().into(),
		};
		SigningKeys::menu("logs-in-with", shown, Self::CONTROL, choices.collect(), move |key, window, cx| {
			Self::log_in_with(&session, key, window, cx)
		})
	}

	/// where a value is from, so that one that comes from somewhere else than expected explains itself
	pub fn origin(origin: Option<&Origin>) -> String {
		match origin {
			None => String::from("Not in any Git settings"),
			Some(Origin::Repository) => String::from("Set for this repository"),
			Some(Origin::MyOwn) => String::from("From your global Git settings"),
			Some(Origin::Another(file)) => {
				format!("Set in {}, which Gooey doesn't change. It can override what you choose here", AtHome(file))
			}
			Some(Origin::Beneath(file)) => {
				format!("Set in {}, which Gooey doesn't change", AtHome(file))
			}
			Some(Origin::Host(host)) => {
				format!("Your key for {host}, from the Hosts tab of Preferences")
			}
		}
	}

	/// the first file beneath the config of the app's own writing that decides one of some settings
	pub fn beneath(committer: &Committer, settings: &[Setting]) -> Option<String> {
		let mut origins = settings.iter().map(|setting| committer.origin(*setting));
		let origin = origins.find(|origin| matches!(origin, Some(Origin::Beneath(_))));
		origin.map(Self::origin)
	}

	/// what signs commits and tags here, in the words of a person
	pub fn signing(committer: &Committer) -> String {
		let switches = [Setting::SignCommits, Setting::SignTags].map(|switch| committer.is_on(switch));
		let key = match committer.signs_with() {
			None => return String::from("Nothing is signed"),
			Some(SignsWith::SshWithoutKey) => {
				return String::from("Git is set to sign, but no key is chosen");
			}
			Some(key) => key,
		};
		match switches {
			[true, true] => format!("Commits and tags are signed with {key}"),
			[true, false] => format!("Commits are signed with {key}, tags aren't"),
			[false, true] => format!("Tags are signed with {key}, commits aren't"),
			[false, false] => format!("Nothing is signed automatically. Git would sign with {key}"),
		}
	}

	/// some programs, each below the setting that names it
	/// an address can hold a password, which is no less secret on screen than in a file
	pub fn named(programs: &[NamedProgram], cx: &App) -> Div {
		let theme = cx.theme();
		let programs = programs.iter().map(NamedProgram::without_secrets);
		let programs = programs.map(|named| {
			let setting = div().text_color(theme.muted_foreground);
			v_flex().child(setting.child(named.setting)).child(named.program)
		});
		v_flex().gap_2().font_family(theme.mono_font_family.clone()).children(programs)
	}

	/// the programs that i allowed for this repository, and the way back to the question about them
	fn programs(&self, cx: &Context<Self>) -> Option<impl IntoElement + use<>> {
		let session = self.session.read(cx);
		let allowed = session.repository.allowed_here();
		if allowed.is_empty() {
			return None;
		}
		let stop = Button::new("stop-allowing")
			.label("Stop Allowing")
			.debug_selector(|| String::from("stop allowing"))
			// a change that still runs would go on with the old permission
			.off(session.is_busy())
			.on_click(cx.listener(|this, _, _, cx| {
				cx.emit(Allowed { folder: this.session.read(cx).repository.folder().to_path_buf(), programs: Vec::new() });
			}));
		let explained = div()
			.text_xs()
			.text_color(cx.theme().muted_foreground)
			.child("You let Git run these for this repository. If you stop that, Gooey asks again.");
		let programs = v_flex()
			.gap_2()
			.child(Preferences::lines(Self::named(&allowed, cx)))
			.child(explained)
			.child(Preferences::line(stop));
		Some(Preferences::row("Programs:", programs))
	}

	/// whether the keys or the remotes are there, which move everything below them
	#[cfg(test)]
	pub fn is_read(&self) -> bool {
		self.reading.as_ref().is_some_and(Task::is_ready)
	}

	/// what the repository is worked on with, and the way to the other tool
	/// without a jj there is none, and the app doesn't speak of it
	fn tool(&self, cx: &Context<Self>) -> Option<Div> {
		let repository = &self.session.read(cx).repository;
		if repository.tool() == Tool::Git && !Switching::has_jj(repository.runner()) {
			return None;
		}
		let (uses, explained, button, to) = match repository.tool() {
			Tool::Git => (
				"Git",
				"With Jujutsu, others can still use Git. To them, nothing looks different.",
				"Use Jujutsu\u{2026}",
				Tool::Jj,
			),
			Tool::Jj => (
				"Jujutsu, with Git underneath",
				"With Git alone, the undo history of Jujutsu stays in the .jj folder.",
				"Use Git\u{2026}",
				Tool::Git,
			),
		};
		let switch = Button::new("use-other").debug_selector(|| String::from("use other")).label(button).on_click(
			cx.listener(move |this, _, window, cx| {
				let repository = &this.session.read(cx).repository;
				let (folder, runner) = (repository.folder().to_path_buf(), Arc::clone(repository.runner()));
				Switching::ask(cx.entity_id(), folder, to, runner, window, cx, |_| {});
			}),
		);
		let explained = div().text_xs().text_color(cx.theme().muted_foreground).child(explained);
		let uses = v_flex().gap_1().child(Preferences::lines(uses)).child(explained).child(Preferences::line(switch));
		Some(v_flex().gap_4().child(div().font_semibold().child("Git or Jujutsu")).child(Preferences::row("Uses:", uses)))
	}

	/// one setting with where it is from below it
	fn shown(label: &'static str, value: String, origin: String, cx: &App) -> impl IntoElement + use<> {
		let origin = div().text_xs().text_color(cx.theme().muted_foreground).child(origin);
		Preferences::row(label, v_flex().child(Preferences::lines(value)).child(origin))
	}

	fn rows_of_jj(committer: &jj::Committer) -> [(&'static str, String, &'static str); 3] {
		let row = |label: &'static str, setting: &Option<jj::Configured>| {
			let value = setting.as_ref().map_or_else(|| String::from("Not set"), |setting| setting.value.clone());
			(label, value, jj::Configured::origin(setting.as_ref()))
		};
		let (signing, decides) = committer.signing();
		[
			row("Name:", &committer.name),
			row("Email:", &committer.email),
			("Signing:", signing, jj::Configured::origin(decides)),
		]
	}

	/// what the settings of a repository of jj have for now, where nothing can be changed yet
	fn of_jj(&self, cx: &Context<Self>) -> Div {
		let theme = cx.theme();
		let quiet = || div().text_xs().text_color(theme.muted_foreground);
		let remotes = match &self.remotes {
			Loaded::Loading => Vec::new(),
			Loaded::Failed(error) => vec![div().text_color(theme.danger).child(error.to_string())],
			Loaded::Ready(remotes) if remotes.is_empty() => vec![div().child("None")],
			Loaded::Ready(remotes) => {
				let remotes = remotes.iter().map(|remote| {
					let fetched = remote.fetch.iter().map(|address| quiet().child(address.clone()));
					let pushed = remote.push.iter().map(|address| quiet().child(format!("Pushes to {address}")));
					let name = remote.name.to_string_lossy().into_owned();
					v_flex().child(name).children(fetched).children(pushed)
				});
				remotes.collect()
			}
		};
		let rows = self.committer.ready().map(Self::rows_of_jj).into_iter().flatten();
		let rows = rows.map(|(label, value, origin)| Self::shown(label, value, String::from(origin), cx));
		let failure = self.committer.failure().map(|error| {
			let failure = div().text_color(theme.danger).child(error.to_string());
			Preferences::row("", Preferences::lines(failure))
		});
		v_flex()
			.p_6()
			.gap_4()
			.child(div().font_semibold().child("Who commits here"))
			.children(failure)
			.children(rows)
			.child(Preferences::row("Remotes:", Preferences::lines(v_flex().gap_2().children(remotes))))
			.children(self.programs(cx))
			.children(self.tool(cx))
	}

	fn rows(committer: &Committer) -> [(&'static str, String, Option<&Origin>); 3] {
		let text = |value: &Option<Vec<u8>>| match value {
			Some(value) => String::from_utf8_lossy(value).into_owned(),
			None => String::from("Not set"),
		};
		let identity = &committer.identity;
		// the key says more about where signing is from than the switch, unless there is none
		let signing = [Setting::SigningKey, Setting::SignCommits].into_iter().find_map(|setting| committer.origin(setting));
		[
			("Name:", text(&identity.name), committer.origin(Setting::Name)),
			("Email:", text(&identity.email), committer.origin(Setting::Email)),
			("Signing:", Self::signing(committer), signing),
		]
	}
}

impl Render for RepositorySettings {
	fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
		if self.returning.is_none() {
			let returning = cx.observe_window_activation(window, |this, window, cx| {
				if window.is_window_active() {
					this.read(cx);
				}
			});
			self.returning = Some(returning);
			cx.observe_global::<OwnSettingsChanged>(Self::read).detach();
			self.read(cx);
		}
		let page = |content: Div| div().size_full().child(v_flex().size_full().overflow_y_scrollbar().child(content));
		if self.session.read(cx).repository.tool() == Tool::Jj {
			return page(self.of_jj(cx));
		}
		let theme = cx.theme();
		let committer = &self.session.read(cx).committer;
		let rows = committer.ready().map(Self::rows);
		let rows = rows.into_iter().flatten();
		let rows = rows.map(|(label, value, origin)| Self::shown(label, value, Self::origin(origin), cx));
		let keys = committer.ready().map(|committer| {
			let explained = div().text_xs().text_color(theme.muted_foreground).child(
				"Default uses the key you chose for the host in the Hosts tab of Preferences. If there's none, your global Git settings and ~/.ssh/config decide. If you choose a key here, SSH won't try any other key of yours for this repository, except one that your own lines in ~/.ssh/config name for the host.",
			);
			let is_other = matches!(committer.login, Login::Other(_));
			let login = v_flex()
				.gap_1()
				.child(Preferences::line(self.logs_in_with(&committer.login)))
				.children(is_other.then(|| div().text_xs().child(committer.login.to_string())))
				.child(explained);
			(
				Preferences::row("Signs with:", Preferences::line(self.signs_with(committer))),
				Preferences::row("Logs in with:", login),
			)
		});
		let (signs_with, logs_in_with) = keys.unzip();
		let failure = match committer {
			Loaded::Failed(error) => {
				let failure = div().text_color(theme.danger).child(error.to_string());
				Some(Preferences::row("", Preferences::lines(failure)))
			}
			_ => None,
		};
		let content = v_flex()
			.p_6()
			.gap_4()
			.child(div().font_semibold().child("Who commits here"))
			.children(failure)
			.children(rows)
			.child(Preferences::row("Identity:", Preferences::line(CommitterMenu::new(&self.session).in_a_form())))
			.children(signs_with)
			.children(logs_in_with)
			.children(self.programs(cx))
			.children(self.tool(cx));
		page(content)
	}
}

#[cfg(test)]
mod tests {
	use {
		super::RepositorySettings,
		crate::{
			git::{Action, GpgKey, Identity, Login, Setting, SigningKey, SignsWith},
			sandbox::Sandbox,
			settings::SettingsFile,
			ui::{
				Gooey, announcement::Announcement, committer_menu::CommitterMenu, own_settings::OwnSettingsChanged,
				preferences::Preferences, session::Session,
			},
			vcs::Failure,
		},
		gpui::{AppContext, TestAppContext, VisualTestContext, px, size},
		gpui_component::{Root, WindowExt},
		std::{
			fs, thread,
			time::{Duration, Instant},
		},
	};

	#[test]
	fn rows_test_pick_is_written_after_a_yes_and_a_file_that_wins_over_it_is_named() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("settings", &[("file", b"1\n")]);
		sandbox.configured_for_me("user.name", "Mine");
		sandbox.configured_for_me("user.email", "mine@example.invalid");
		let work = Identity {
			name: String::from("Work"),
			email: String::from("work@example.invalid"),
			signing_key: Some(sandbox.root().join("work.pub").into()),
		};
		let mut app = TestAppContext::single();
		let file = SettingsFile::open(sandbox.root().join("settings.json")).expect("settings");
		app.update(|cx| {
			gpui_component::init(cx);
			cx.bind_keys(Gooey::keys());
			cx.set_global(file);
		});
		let repository = sandbox.open(&folder);
		let mut session = None;
		let (_, cx) = app.add_window_view(|window, cx| {
			let session = session.insert(cx.new(|cx| Session::new(repository, cx)));
			let view = cx.new(|cx| RepositorySettings::new(session.clone(), cx));
			Root::new(view, window, cx)
		});
		let session = session.expect("a session");
		let rows = |cx: &mut VisualTestContext| {
			session.read_with(cx, |session, _| {
				let committer = session.committer.ready();
				let rows = committer.map(RepositorySettings::rows);
				let rows = rows.into_iter().flatten();
				rows.map(|(_, value, origin)| (value, RepositorySettings::origin(origin))).collect::<Vec<_>>()
			})
		};
		let row = |value: &str, origin: &str| (String::from(value), String::from(origin));
		Preferences::until(cx, |cx| !rows(cx).is_empty());
		let mine = "From your global Git settings";
		let start =
			[row("Mine", mine), row("mine@example.invalid", mine), row("Nothing is signed", "Not in any Git settings")];
		assert_eq!(rows(cx), start);
		let config = folder.join(".git/config");
		let before = fs::read(&config).expect("readable");
		let pick = |identity: Option<Identity>, cx: &mut VisualTestContext| {
			let session = session.downgrade();
			Preferences::asked(cx, |cx| {
				cx.update(|window, cx| CommitterMenu::pick(&session, identity, window, cx));
			});
		};
		pick(Some(work.clone()), cx);
		assert_eq!(fs::read(&config).expect("readable"), before);
		Preferences::click("change-settings", cx);
		let here = "Set for this repository";
		let signed = format!("Commits and tags are signed with {}", sandbox.root().join("work.pub").display());
		let picked = [row("Work", here), row("work@example.invalid", here), row(&signed, here)];
		Preferences::until(cx, |cx| rows(cx) == picked);
		pick(None, cx);
		cx.simulate_keystrokes("enter");
		Preferences::until(cx, |cx| rows(cx) == start);
		let included = sandbox.root().join("included");
		fs::write(&included, "[user]\n\tname = Included\n").expect("written");
		sandbox.set(&folder, "include.path", &included);
		session.update(cx, |session, cx| session.refresh(cx));
		Preferences::until(cx, |cx| rows(cx) != start);
		let named =
			format!("Set in {}, which Gooey doesn't change. It can override what you choose here", included.display());
		assert_eq!(rows(cx)[0], row("Included", &named));
	}

	#[test]
	fn render_test_identity_stands_beside_its_label_as_a_list_of_the_preferences_does() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("lined up", &[("file", b"1\n")]);
		sandbox.configured_for_me("user.name", "Mine");
		let mut app = TestAppContext::single();
		app.update(gpui_component::init);
		let repository = sandbox.open(&folder);
		let (_, cx) = app.add_window_view(|window, cx| {
			let session = cx.new(|cx| Session::new(repository, cx));
			let view = cx.new(|cx| RepositorySettings::new(session, cx));
			Root::new(view, window, cx)
		});
		Preferences::until(cx, |cx| cx.debug_bounds("label Name:").is_some());
		let [label, identity] = ["label Identity:", "committer"].map(|selector| cx.debug_bounds(selector).expect("drawn"));
		assert!((identity.center().y - label.center().y).abs() <= px(0.5));
		// and it begins where what the other rows say begins
		let name = cx.debug_bounds("label Name:").expect("drawn");
		assert_eq!(identity.left() - label.right(), px(12.));
		assert_eq!(label.right(), name.right());
	}

	#[test]
	fn render_test_menus_of_the_keys_stand_beside_their_labels_as_the_identity_above_them_does() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("keys lined up", &[("file", b"1\n")]);
		sandbox.configured_for_me("user.name", "Mine");
		let mut app = TestAppContext::single();
		app.update(gpui_component::init);
		let repository = sandbox.open(&folder);
		let (_, cx) = app.add_window_view(|window, cx| {
			let session = cx.new(|cx| Session::new(repository, cx));
			let view = cx.new(|cx| RepositorySettings::new(session, cx));
			Root::new(view, window, cx)
		});
		Preferences::until(cx, |cx| cx.debug_bounds("signs-with").is_some());
		let identity = cx.debug_bounds("committer").expect("drawn");
		let rows = [("label Signs with:", "signs-with"), ("label Logs in with:", "logs-in-with")];
		for (label, menu) in rows {
			let [label, menu] = [label, menu].map(|selector| cx.debug_bounds(selector).expect("drawn"));
			// one column of controls: none sits lower, shorter or further right than the one above it
			assert_eq!((menu.size.height, menu.left()), (identity.size.height, identity.left()), "{menu:?}");
			let apart = (menu.center().y - label.center().y).abs();
			assert!(apart <= px(0.5), "{menu:?} {label:?}");
		}
	}

	#[test]
	fn render_test_long_identity_is_cut_and_its_control_ends_inside_a_narrow_window() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("narrow", &[("file", b"1\n")]);
		sandbox.configured_for_me("user.name", "Somebody With Quite A Long Name");
		let address = "somebody.with.a.long.name@department.example.invalid";
		sandbox.configured_for_me("user.email", address);
		let mut app = TestAppContext::single();
		app.update(gpui_component::init);
		let repository = sandbox.open(&folder);
		let (_, cx) = app.add_window_view(|window, cx| {
			let session = cx.new(|cx| Session::new(repository, cx));
			let view = cx.new(|cx| RepositorySettings::new(session, cx));
			Root::new(view, window, cx)
		});
		// the main window at its narrowest beside its sidebar
		cx.simulate_resize(size(px(560.), px(500.)));
		Preferences::until(cx, |cx| cx.debug_bounds("label Name:").is_some());
		let identity = cx.debug_bounds("committer").expect("drawn");
		assert!(identity.right() <= px(560. - 24.), "{identity:?}");
	}

	#[test]
	fn origin_test_file_that_my_own_config_includes_is_not_said_to_win_over_a_pick() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("included", &[("file", b"1\n")]);
		let included = sandbox.root().join("home/personal");
		fs::write(&included, "[user]\n\tname = Mine\n\temail = mine@example.invalid\n").expect("written");
		sandbox.configured_for_me("include.path", &included);
		let repository = sandbox.open(&folder);
		let committer = smol::block_on(repository.committer()).expect("a committer");
		let words = RepositorySettings::origin(committer.origin(Setting::Name));
		let work = Identity { name: String::from("Work"), email: String::from("work@example.invalid"), signing_key: None };
		let setup = smol::block_on(repository.identity_setup(Some(&work))).expect("a setup");
		sandbox.apply(&folder, Action::Configure(setup)).expect("picked");
		let picked = smol::block_on(repository.committer()).expect("a committer");
		assert_eq!(picked.identity.name.as_deref(), Some(&b"Work"[..]));
		// the pick counts, so nothing may say beforehand that it won't
		assert_eq!(words, format!("Set in {}, which Gooey doesn't change", included.display()));
	}

	#[test]
	fn signing_test_ssh_without_any_key_is_not_said_to_sign_with_something_else() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("no key", &[("file", b"1\n")]);
		sandbox.set(&folder, "gpg.format", "ssh");
		sandbox.set(&folder, "commit.gpgSign", "true");
		let committer = smol::block_on(sandbox.open(&folder).committer()).expect("a committer");
		// git refuses every commit here, because no key is chosen
		assert_eq!(RepositorySettings::signing(&committer), "Git is set to sign, but no key is chosen");
	}

	#[test]
	fn read_test_keys_are_looked_for_once_the_settings_show_and_gpg_keeps_no_other_waiting() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("keys", &[("file", b"1\n")]);
		sandbox.key(&sandbox.root().join("home/.ssh"), "id", "ed25519", "");
		let answer = sandbox.gpg_that_waits(&GpgKey::listed(GpgKey::FINGERPRINT, "Me"));
		let mut app = TestAppContext::single();
		app.update(gpui_component::init);
		let repository = sandbox.open(&folder);
		let view = app.update(|cx| {
			let session = cx.new(|cx| Session::new(repository, cx));
			cx.new(|cx| RepositorySettings::new(session, cx))
		});
		app.update(|cx| cx.set_global(OwnSettingsChanged));
		assert!(app.read(|cx| view.read(cx).reading.is_none()));
		let (_, cx) = app.add_window_view(|window, cx| Root::new(view.clone(), window, cx));
		let keys = |cx: &mut VisualTestContext| view.read_with(cx, |view, _| (view.keys.ssh.len(), view.keys.gpg.len()));
		Preferences::until(cx, |cx| keys(cx) == (1, 0));
		fs::write(answer, "").expect("written");
		Preferences::until(cx, |cx| keys(cx) == (1, 1));
	}

	#[test]
	fn propose_test_change_that_is_read_after_i_left_the_repository_is_dropped_and_said() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("left", &[("file", b"1\n")]);
		// without a key of its own there is nothing to go back from, and so no question
		sandbox.set(&folder, "user.signingKey", "mine");
		let mut app = TestAppContext::single();
		app.update(|cx| {
			gpui_component::init(cx);
			cx.set_app_identity("test", "Gooey");
		});
		let repository = sandbox.open(&folder);
		let session = app.new(|cx| Session::new(repository, cx));
		let (_, cx) = app.add_window_view(|window, cx| {
			let view = cx.new(|cx| RepositorySettings::new(session.clone(), cx));
			Root::new(view, window, cx)
		});
		cx.update(|window, cx| {
			RepositorySettings::sign_with(&session.downgrade(), None, window, cx);
			session.update(cx, |session, _| session.leave());
		});
		Preferences::until(cx, |cx| session.read_with(cx, |session, _| session.report.is_some()));
		let said = Failure::NotAsked("Repository Settings");
		assert_eq!(Announcement::told(cx), [format!("left: {said}")]);
		assert!(!cx.update(|window, cx| window.has_active_dialog(cx)));
	}

	#[test]
	fn propose_test_key_that_is_chosen_already_had_no_question_and_so_none_is_said_to_be_lost() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("left", &[("file", b"1\n")]);
		let key = sandbox.key(&sandbox.root().join("home/.ssh"), "id", "ed25519", "");
		let key = SigningKey::from(&key);
		let chosen = smol::block_on(sandbox.open(&folder).signing_setup(key.clone()));
		let chosen = Action::Configure(chosen.expect("a setup"));
		sandbox.apply(&folder, chosen).expect("chosen");
		let again = smol::block_on(sandbox.open(&folder).signing_setup(key.clone()));
		assert_eq!(again.expect("a setup").changes().count(), 0);
		let mut app = TestAppContext::single();
		app.update(|cx| {
			gpui_component::init(cx);
			cx.set_app_identity("test", "Gooey");
		});
		let repository = sandbox.open(&folder);
		let session = app.new(|cx| Session::new(repository, cx));
		let (_, cx) = app.add_window_view(|window, cx| {
			let view = cx.new(|cx| RepositorySettings::new(session.clone(), cx));
			Root::new(view, window, cx)
		});
		cx.update(|window, cx| {
			RepositorySettings::sign_with(&session.downgrade(), Some(key), window, cx);
			session.update(cx, |session, _| session.leave());
		});
		for _ in 0..30 {
			thread::sleep(Duration::from_millis(20));
			cx.run_until_parked();
		}
		assert_eq!(Announcement::told(cx), [""; 0]);
	}

	#[test]
	fn propose_test_keys_of_one_repository_are_written_after_a_yes_and_leave_the_identity_alone() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("keys", &[("file", b"1\n")]);
		sandbox.configured_for_me("user.name", "Mine");
		sandbox.configured_for_me("user.email", "mine@example.invalid");
		let keys = sandbox.root().join("home/.ssh");
		let key = sandbox.key(&keys, "it's mine", "ed25519", "");
		sandbox.gpg_with(&GpgKey::listed(GpgKey::FINGERPRINT, "Mine"));
		let config = folder.join(".git/config");
		let start = fs::read(&config).expect("readable");
		let mut app = TestAppContext::single();
		app.update(|cx| {
			gpui_component::init(cx);
			cx.bind_keys(Gooey::keys());
		});
		let repository = sandbox.open(&folder);
		let mut session = None;
		let (_, cx) = app.add_window_view(|window, cx| {
			let session = session.insert(cx.new(|cx| Session::new(repository, cx)));
			let view = cx.new(|cx| RepositorySettings::new(session.clone(), cx));
			Root::new(view, window, cx)
		});
		let session = session.expect("a session");
		let weak = session.downgrade();
		let says = |cx: &mut VisualTestContext, key: Option<SignsWith>, login: &str| {
			session.read_with(cx, |session, _| {
				session.committer.ready().is_some_and(|committer| {
					let name = committer.identity.name.as_deref();
					name == Some(b"Mine") && committer.signs_with() == key && committer.login.to_string() == login
				})
			})
		};
		Preferences::until(cx, |cx| says(cx, None, "Default"));
		let gpg = SigningKey::Gpg { gpg: String::from(GpgKey::FINGERPRINT) };
		Preferences::asked(cx, |cx| {
			cx.update(|window, cx| {
				RepositorySettings::sign_with(&weak, Some(gpg), window, cx);
			});
		});
		assert_eq!(fs::read(&config).expect("readable"), start);
		cx.simulate_keystrokes("enter");
		let named = SignsWith::Gpg(Some(GpgKey::FINGERPRINT.as_bytes()));
		Preferences::until(cx, |cx| says(cx, Some(named), "Default"));
		Preferences::asked(cx, |cx| {
			let key = Some(SigningKey::from(&key));
			cx.update(|window, cx| RepositorySettings::sign_with(&weak, key, window, cx));
		});
		cx.simulate_keystrokes("enter");
		let ssh = Some(SignsWith::SshFile(&key));
		Preferences::until(cx, |cx| says(cx, ssh, "Default"));
		Preferences::asked(cx, |cx| {
			let key = Some(key.clone());
			cx.update(|window, cx| RepositorySettings::log_in_with(&weak, key, window, cx));
		});
		cx.simulate_keystrokes("enter");
		let private = keys.join("it's mine").display().to_string();
		Preferences::until(cx, |cx| {
			let login =
				session.read_with(cx, |session, _| session.committer.ready().map(|committer| committer.login.clone()));
			matches!(login, Some(Login::Key(key)) if key.file().display().to_string() == private)
		});
		Preferences::asked(cx, |cx| {
			cx.update(|window, cx| RepositorySettings::log_in_with(&weak, None, window, cx));
		});
		cx.simulate_keystrokes("enter");
		Preferences::until(cx, |cx| says(cx, ssh, "Default"));
		Preferences::asked(cx, |cx| {
			cx.update(|window, cx| RepositorySettings::sign_with(&weak, None, window, cx));
		});
		cx.simulate_keystrokes("enter");
		Preferences::until(cx, |cx| says(cx, None, "Default"));
	}

	#[test]
	fn signing_test_key_that_a_program_of_my_own_names_is_not_said_to_be_missing() {
		let sandbox = Sandbox::new();
		let key = sandbox.key(&sandbox.root().join("keys"), "id", "ed25519", "");
		let folder = sandbox.committed("command", &[("file", b"1\n")]);
		sandbox.configured_for_me("gpg.format", "ssh");
		sandbox.configured_for_me("commit.gpgSign", "true");
		let program = sandbox.root().join("names-the-key");
		let text = fs::read_to_string(&key).expect("a key");
		fs::write(&program, format!("#!/bin/sh\necho 'key::{}'\n", text.trim())).expect("written");
		Sandbox::make_executable(&program);
		sandbox.configured_for_me("gpg.ssh.defaultKeyCommand", &program);
		let committer = smol::block_on(sandbox.open(&folder).committer()).expect("a committer");
		let words = RepositorySettings::signing(&committer);
		assert_eq!(
			words,
			"Commits are signed with the SSH key that a command in the Git settings names each time, tags aren't"
		);
	}

	#[test]
	fn read_test_jj_shows_its_remotes_without_a_password_and_nobody_who_commits() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("remotes");
		sandbox.jj(&folder, &["git", "remote", "add", "origin", "https://me:secret@example.invalid/a.git"]);
		let mut app = TestAppContext::single();
		app.update(gpui_component::init);
		let repository = sandbox.open_jj(&folder);
		let mut view = None;
		let (_, cx) = app.add_window_view(|window, cx| {
			let session = cx.new(|cx| Session::new(repository, cx));
			let view = view.insert(cx.new(|cx| RepositorySettings::new(session, cx)));
			view.update(cx, |view, cx| view.read(cx));
			Root::new(view.clone(), window, cx)
		});
		let view = view.expect("a view");
		let began = Instant::now();
		let remotes = loop {
			cx.run_until_parked();
			if let Some(remotes) = view.read_with(cx, |view, _| view.remotes.ready().cloned()) {
				break remotes;
			}
			assert!(began.elapsed() < Duration::from_secs(20), "never read");
			thread::sleep(Duration::from_millis(5));
		};
		assert_eq!(remotes.len(), 1);
		assert_eq!(remotes[0].name, "origin");
		let shown = format!("{remotes:?}");
		assert!(shown.contains("example.invalid/a.git") && !shown.contains("secret"), "{shown}");
	}
}
