use {
	super::{folder_field::FolderField, preferences::Preferences, repositories::FolderPicker},
	crate::{
		repository::{Folder, Unusable},
		settings::{FetchInterval, Notification, Settings, SettingsFile, UndoKept},
	},
	gpui::{
		App, AppContext, Context, Entity, InteractiveElement, IntoElement, ParentElement, Render, SharedString, Styled,
		Task, WeakEntity, Window, div, px,
	},
	gpui_component::{
		ActiveTheme, IndexPath,
		checkbox::Checkbox,
		searchable_list::{SearchableListItem, SearchableVec},
		select::{Select, SelectEvent, SelectState},
		v_flex,
	},
};

impl SearchableListItem for FetchInterval {
	type Value = Self;

	fn title(&self) -> SharedString {
		self.to_string().into()
	}

	fn value(&self) -> &Self {
		self
	}
}

impl SearchableListItem for UndoKept {
	type Value = Self;

	fn title(&self) -> SharedString {
		format!("{self:#}").into()
	}

	fn value(&self) -> &Self {
		self
	}
}

/// the tab with what belongs to no other one
pub struct GeneralPreferences {
	/// not held, because the window holds this tab, and the two would keep each other after it closed
	preferences: WeakEntity<Preferences>,
	interval: Entity<SelectState<SearchableVec<FetchInterval>>>,
	undo_kept: Entity<SelectState<SearchableVec<UndoKept>>>,
	/// why nothing can be cloned into the default folder, as far as it was looked at
	unusable: Option<Unusable>,
	looking: Option<Task<()>>,
}

impl GeneralPreferences {
	/// how wide a list to choose from is
	const CHOICE: f32 = 200.;

	pub fn open(preferences: &Entity<Preferences>, window: &mut Window, cx: &mut App) -> Entity<Self> {
		cx.new(|cx| {
			let fetches = Settings::current(cx).fetches;
			let mut intervals = FetchInterval::ALL.iter();
			let place = intervals.position(|interval| *interval == fetches);
			let interval = cx.new(|cx| {
				let choices = SearchableVec::new(FetchInterval::ALL);
				SelectState::new(choices, place.map(IndexPath::new), window, cx)
			});
			cx.subscribe(&interval, |this: &mut Self, _, event: &SelectEvent<_>, cx| {
				if let SelectEvent::Confirm(Some(chosen)) = event {
					let chosen = *chosen;
					this.change(move |settings| settings.fetches = chosen, cx);
				}
			})
			.detach();
			let kept = Settings::current(cx).undo_kept;
			let place = UndoKept::ALL.iter().position(|length| *length == kept);
			let undo_kept = cx.new(|cx| {
				let choices = SearchableVec::new(UndoKept::ALL);
				SelectState::new(choices, place.map(IndexPath::new), window, cx)
			});
			cx.subscribe(&undo_kept, |this: &mut Self, _, event: &SelectEvent<_>, cx| {
				if let SelectEvent::Confirm(Some(chosen)) = event {
					let chosen = *chosen;
					this.preferences.update(cx, |preferences, cx| preferences.keep_undo_for(chosen, cx)).ok();
				}
			})
			.detach();
			// a box can be ticked in a question of another window meanwhile
			cx.observe_global::<SettingsFile>(Self::look).detach();
			// the folder may be made or taken away in the finder
			cx.observe_window_activation(window, |this, window, cx| {
				if window.is_window_active() {
					this.look(cx);
				}
			})
			.detach();
			let mut general =
				Self { preferences: preferences.downgrade(), interval, undo_kept, unusable: None, looking: None };
			general.look(cx);
			general
		})
	}

	fn change(&self, change: impl FnOnce(&mut Settings), cx: &mut Context<Self>) {
		self.preferences.update(cx, |preferences, cx| preferences.change(change, cx)).ok();
	}

	/// looks whether the default folder is there, which a disk that sleeps can take a while to say
	fn look(&mut self, cx: &mut Context<Self>) {
		cx.notify();
		let folder = Settings::current(cx).repositories.default_folder;
		let usable = cx.background_spawn(async move { folder.map_or(Ok(()), |folder| folder.usable()) });
		self.looking = Some(cx.spawn(async move |this, cx| {
			let usable = usable.await;
			// the tab may be closed by now
			this
				.update(cx, |this, cx| {
					this.unusable = usable.err();
					cx.notify();
				})
				.ok();
		}));
	}

	fn choose_folder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
		let view = cx.entity().downgrade();
		FolderPicker::ask("Choose", window, cx, move |folder, _, cx| {
			if let Ok(folder) = Folder::try_from(folder) {
				let change = |settings: &mut Settings| settings.repositories.default_folder = Some(folder);
				view.update(cx, |view, cx| view.change(change, cx)).ok();
			}
		});
	}
}

impl Render for GeneralPreferences {
	fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
		let settings = Settings::current(cx);
		let folder = settings.repositories.default_folder.as_ref();
		let folder = folder.map(|folder| SharedString::from(folder.to_string()));
		let folder = FolderField::shown("default-folder", folder, "None chosen yet", window, cx);
		let theme = cx.theme();
		let choose = FolderField::choose("choose-default-folder")
			.on_click(cx.listener(|this, _, window, cx| this.choose_folder(window, cx)));
		let folder = FolderField::row(folder, choose);
		let unusable =
			self.unusable.map(|unusable| div().text_color(theme.danger).child(SharedString::from(unusable.to_string())));
		let explained = |words: &'static str| div().text_color(theme.muted_foreground).child(words);
		let interval = Preferences::line(Select::new(&self.interval).w(px(Self::CHOICE)).menu_width(px(Self::CHOICE)))
			.debug_selector(|| String::from("interval"));
		let interval =
			v_flex().gap_1().child(interval).child(explained("Repositories that use jj are only fetched when you ask"));
		let folder = v_flex()
			.gap_1()
			.child(Preferences::line(folder.flex_1().min_w_0()))
			.children(unusable)
			.child(explained("Clones and new repositories go here, unless you choose another folder"));
		let asks = Checkbox::new("ask-before-discarding-lines")
			.label("Ask before discarding hunks and lines")
			.checked(!settings.lines_unasked)
			.on_click(cx.listener(|this, asks: &bool, _, cx| {
				let asks = *asks;
				this.change(|settings| settings.lines_unasked = !asks, cx)
			}));
		let updates = Checkbox::new("check-for-updates")
			.label("Check for updates once a day")
			.checked(!settings.skips_updates)
			.on_click(cx.listener(|this, checks: &bool, _, cx| {
				let checks = *checks;
				this.change(|settings| settings.skips_updates = !checks, cx)
			}));
		let told = |kind: Notification| {
			Checkbox::new(SharedString::from(kind.to_string()))
				.label(kind.to_string())
				.checked(!settings.silenced.contains(&kind))
				.on_click(cx.listener(move |this, is_told: &bool, _, cx| {
					let is_told = *is_told;
					this.change(
						|settings| {
							settings.silenced.remove(&kind);
							settings.silenced.extend((!is_told).then_some(kind));
						},
						cx,
					);
				}))
		};
		let notifies = v_flex()
			.items_start()
			.gap_2()
			.child(explained(
				"You only get a notification when you can't see the repository it's about, because Gooey isn't in front or its front window shows something else",
			))
			.child(told(Notification::NewCommits))
			.child(told(Notification::NewBranches))
			.child(told(Notification::Done))
			.child(told(Notification::Failed));
		v_flex()
			.gap_5()
			.child(Preferences::row("Default folder:", folder))
			.child(Preferences::row("Fetch in the background:", interval))
			.child(Preferences::row(
				"Keep undo history:",
				Preferences::line(Select::new(&self.undo_kept).w(px(Self::CHOICE)).menu_width(px(Self::CHOICE)))
					.debug_selector(|| String::from("undo-kept")),
			))
			.child(Preferences::row("Working tree:", Preferences::line(asks).debug_selector(|| String::from("asks"))))
			.child(Preferences::row("Updates:", Preferences::line(updates).debug_selector(|| String::from("updates"))))
			.child(Preferences::row("Notifications:", Preferences::lines(notifies)))
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{GeneralPreferences, SelectEvent},
		crate::{
			repository::{Folder, Unusable},
			sandbox::Sandbox,
			settings::{Settings, UndoKept},
			ui::{Gooey, preferences::Preferences},
		},
		gpui::TestAppContext,
		std::{fs, path::PathBuf},
	};

	#[test]
	fn open_test_length_that_i_choose_for_undo_holds_at_once_and_after_a_restart() {
		let sandbox = Sandbox::new();
		let mut app = TestAppContext::single();
		let (general, mut cx) = Preferences::tab_in_window::<GeneralPreferences>(&sandbox, "General", &mut app);
		let cx = &mut cx;
		let days = || sandbox.runner().undo_kept().as_secs() / (24 * 60 * 60);
		assert_eq!(days(), 14);
		let chosen = general.read_with(cx, |general, cx| general.undo_kept.read(cx).selected_value().copied());
		assert_eq!(chosen, Some(UndoKept::TwoWeeks));
		general.update(cx, |general, cx| {
			let chosen = SelectEvent::Confirm(Some(UndoKept::Quarter));
			general.undo_kept.update(cx, |_, cx| cx.emit(chosen));
		});
		cx.run_until_parked();
		assert_eq!(days(), 90);
		let saved = Settings::load(&sandbox.root().join("settings.json"));
		assert_eq!(saved.map(|saved| saved.undo_kept), Ok(UndoKept::Quarter));
		// the button beside the folder is as tall as the folder
		let [folder, button] =
			["folder field", "choose-default-folder"].map(|selector| cx.debug_bounds(selector).expect("drawn"));
		assert_eq!((button.top(), button.size.height), (folder.top(), folder.size.height));
	}

	#[test]
	fn render_test_default_folder_has_the_room_beside_its_button_and_not_only_what_its_frame_needs() {
		let sandbox = Sandbox::new();
		let mut app = TestAppContext::single();
		let (_general, mut cx) = Preferences::tab_in_window::<GeneralPreferences>(&sandbox, "General", &mut app);
		cx.run_until_parked();
		let field = cx.debug_bounds("folder field").expect("a field");
		let setting = cx.debug_bounds("setting Default folder:").expect("a setting");
		// the button and the gap take less than a third of the row
		assert!(field.size.width > setting.size.width * 2. / 3., "{field:?}");
	}

	#[test]
	fn choose_folder_test_missing_folder_is_said_and_never_made_and_cancel_keeps_the_old_one() {
		let sandbox = Sandbox::new();
		let mut cx = TestAppContext::single();
		cx.update(gpui_component::init);
		let gooey = Gooey::sandboxed(&sandbox);
		let file = gooey.settings_file.clone().expect("settings");
		let gone = sandbox.root().join("gone");
		file.edit(|settings| settings.repositories.default_folder = Some(Folder::of(&gone)));
		cx.update(|cx| cx.set_global(file.clone()));
		let cx = cx.add_empty_window();
		let (_preferences, general) = cx.update(|window, cx| {
			let preferences = Preferences::new(gooey, window, cx);
			let general = GeneralPreferences::open(&preferences, window, cx);
			(preferences, general)
		});
		let there = sandbox.root().join("there");
		fs::create_dir(&there).expect("a folder");
		let mut picked = |picked: Option<Vec<PathBuf>>| {
			cx.update(|window, cx| general.update(cx, |general, cx| general.choose_folder(window, cx)));
			cx.run_until_parked();
			cx.simulate_path_prompt_response(|_| picked);
			cx.run_until_parked();
			let unusable = general.read_with(cx, |general, _| general.unusable);
			(file.newest().repositories.default_folder, unusable)
		};
		let missing = (Some(Folder::of(&gone)), Some(Unusable::Missing));
		assert_eq!(picked(None), missing);
		assert!(!gone.exists());
		assert_eq!(picked(Some(vec![there.clone()])), (Some(Folder::of(&there)), None));
	}
}
