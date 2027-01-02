use {
	super::{
		Gooey, SelectNext, SelectPrevious,
		activity::ActivityWindow,
		changeset::Changeset,
		history::History,
		off::Off,
		push_view::Closed,
		screen::Screen,
		session::{Finished, Loaded, Refreshed, Session},
	},
	crate::{
		jj::{self, Evolved, Seen, Target},
		vcs::{Details, Failure},
	},
	gpui::{
		AnyElement, AppContext, Context, Entity, EventEmitter, FocusHandle, FontWeight, IntoElement, ParentElement, Render,
		Role, ScrollStrategy, SharedString, Styled, Subscription, Task, UniformListScrollHandle, Window, div, prelude::*,
		px, rgb, uniform_list, white,
	},
	gpui_component::{
		ActiveTheme, ResizableState, Sizable,
		button::{Button, ButtonVariants},
		h_flex, h_resizable, resizable_panel,
		scroll::ScrollableElement,
		tag::Tag,
		v_flex,
	},
	gpui_kit_assets::IconName,
	jiff::{Timestamp, civil::Date, tz::TimeZone},
	std::ops::Range,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Row {
	Day(Date),
	/// a version by its place, the newest first
	Version(usize),
}

/// every version that a change had, and the way back to each
pub struct EvolutionView {
	session: Entity<Session>,
	change: Target,
	operation: Option<String>,
	/// the last answer stays until the next one is there, so that nothing flickers
	known: Loaded<(Details, Vec<Evolved>)>,
	rows: Vec<Row>,
	/// the commit of the version whose files are in sight
	selected: Option<String>,
	changeset: Entity<Changeset>,
	sending: Option<u64>,
	focus: FocusHandle,
	scroll: UniformListScrollHandle,
	split: Entity<ResizableState>,
	_reading: Option<Task<()>>,
	_hearing: [Subscription; 2],
}

impl EventEmitter<Closed> for EvolutionView {}

impl EvolutionView {
	pub fn new(session: Entity<Session>, change: Target, window: &mut Window, cx: &mut Context<Self>) -> Self {
		let hearing = [
			cx.subscribe(&session, |this, session, _: &Refreshed, cx| {
				// most refreshes find nothing new
				if this.operation != session.read(cx).operation {
					this.read(cx);
				}
			}),
			cx.subscribe(&session, |this, _, finished: &Finished, cx| this.finished(finished, cx)),
		];
		let focus = cx.focus_handle();
		focus.focus(window, cx);
		let mut view = Self {
			changeset: cx.new(|_| Changeset::of_versions(session.clone())),
			session,
			change,
			operation: None,
			known: Loaded::Loading,
			rows: Vec::new(),
			selected: None,
			sending: None,
			focus,
			scroll: UniformListScrollHandle::new(),
			split: cx.new(|_| ResizableState::default()),
			_reading: None,
			_hearing: hearing,
		};
		view.read(cx);
		view
	}

	pub fn is_for(&self, change: &Target) -> bool {
		self.change == *change
	}

	fn read(&mut self, cx: &mut Context<Self>) {
		let session = self.session.read(cx);
		let Some(repository) = session.repository.jj().cloned() else {
			return;
		};
		self.operation.clone_from(&session.operation);
		let change = self.change.clone();
		self._reading = Some(cx.spawn(async move |this, cx| {
			let known = async {
				let details = repository.details_of(&change).await?;
				// named by what was just found, because it can be another one a moment later
				let versions = repository.evolution(&Target::Commit(details.hash.clone())).await?;
				Ok::<_, Failure>((details, versions))
			};
			let known = known.await;
			// the view may be closed by now
			this.update(cx, |this, cx| this.take_in(known, cx)).ok();
		}));
	}

	fn take_in(&mut self, known: Result<(Details, Vec<Evolved>), Failure>, cx: &mut Context<Self>) {
		self.known = known.into();
		// from here on it is this one, whichever is the current one
		let change = self.known.ready().filter(|_| self.change == Target::Current);
		if let Some(seen) = change.and_then(|(details, _)| Seen::of(details)) {
			self.change = seen.target;
		}
		self.rows.clear();
		let mut last = None;
		let days = self.versions().iter().map(|version| {
			let moment = Self::moment(version);
			moment.map(|moment| moment.to_zoned_datetime(TimeZone::system()).date())
		});
		for (place, day) in days.collect::<Vec<_>>().into_iter().enumerate() {
			if day != last {
				self.rows.extend(day.map(Row::Day));
			}
			last = day;
			self.rows.push(Row::Version(place));
		}
		self.select(self.selected_place().unwrap_or(0), cx);
	}

	fn versions(&self) -> &[Evolved] {
		self.known.ready().map(|(_, versions)| &versions[..]).unwrap_or_default()
	}

	fn moment(version: &Evolved) -> Option<Timestamp> {
		Timestamp::from_second(version.when).ok()
	}

	fn selected_place(&self) -> Option<usize> {
		self.versions().iter().position(|version| Some(&version.commit) == self.selected.as_ref())
	}

	fn select(&mut self, place: usize, cx: &mut Context<Self>) {
		self.selected = self.versions().get(place).map(|version| version.commit.clone());
		let commit = self.selected.clone();
		self.changeset.update(cx, |changeset, cx| changeset.show(commit, Vec::new(), cx));
		cx.notify();
	}

	fn select_neighbor(&mut self, forward: bool, cx: &mut Context<Self>) {
		let Some(next) = History::neighbor(self.selected_place(), self.versions().len(), forward) else {
			return;
		};
		if let Some(row) = self.rows.iter().position(|row| *row == Row::Version(next)) {
			self.scroll.scroll_to_item(row, ScrollStrategy::Nearest);
		}
		self.select(next, cx);
	}

	/// the version that can come back, which is none of a change that jj keeps as it is
	fn restorable(&self) -> Option<&Evolved> {
		let newest = self.versions().first().filter(|newest| !newest.is_immutable)?;
		self.versions().get(self.selected_place()?).filter(|version| {
			// what was squashed into it is listed too, and has the files of another change
			version.commit != newest.commit && version.change == newest.change
		})
	}

	fn restore(&mut self, cx: &mut Context<Self>) {
		let Some(version) = self.restorable().filter(|_| self.sending.is_none()) else {
			return;
		};
		let when = ActivityWindow::time(Self::moment(version));
		let restore = jj::Action::RestoreVersion { target: self.change.clone(), version: version.commit.clone(), when };
		self.sending = Some(self.session.update(cx, |session, cx| session.act(restore, cx)));
		cx.notify();
	}

	fn finished(&mut self, finished: &Finished, cx: &mut Context<Self>) {
		if self.sending.take_if(|ticket| *ticket == finished.ticket).is_none() {
			return;
		}
		cx.notify();
		// one of several versions of a change is known by its commit, which is another one now
		if finished.result.is_ok() && matches!(self.change, Target::Commit(_)) {
			cx.emit(Closed);
		}
	}

	/// what a version is about below what was done: its files, or else its words where these are new
	fn about(&self, place: usize, version: &Evolved) -> String {
		let files = version.files.iter().map(|file| file.to_string_lossy()).collect::<Vec<_>>().join(", ");
		let before = self.versions().get(place + 1).map(|before| &before.subject);
		match (version.count.saturating_sub(version.files.len()), before) {
			(more @ 1.., _) => format!("{files} and {more} more"),
			(0, _) if !files.is_empty() => files,
			(0, before) if before != Some(&version.subject) && !version.subject.is_empty() => {
				format!("\u{201c}{}\u{201d}", version.subject.to_string_lossy())
			}
			_ => String::from("No edits of its own"),
		}
	}

	fn version_row(&self, place: usize, version: &Evolved, cx: &Context<Self>) -> AnyElement {
		let theme = cx.theme();
		let is_selected = Some(&version.commit) == self.selected.as_ref();
		let quiet = if is_selected { white() } else { theme.muted_foreground };
		let when = ActivityWindow::time(Self::moment(version));
		h_flex()
			.id(("version", place))
			.debug_selector(|| format!("version {place}"))
			.role(Role::ListItem)
			.aria_label(SharedString::from(format!("{} {when}", version.what)))
			.h(px(History::ROW))
			.w_full()
			.px_3()
			.gap_2()
			.border_b_1()
			.when(is_selected, |row| row.bg(rgb(Gooey::SELECTED)).text_color(white()))
			.when(!is_selected, |row| row.border_color(theme.border).hover(|row| row.bg(Gooey::hovered(cx))))
			.on_click(cx.listener(move |this, _, window, cx| {
				this.focus.focus(window, cx);
				this.select(place, cx);
			}))
			.child(
				v_flex()
					.flex_1()
					.min_w_0()
					.child(div().truncate().child(version.what.clone()))
					.child(div().truncate().text_xs().text_color(quiet).child(self.about(place, version))),
			)
			.children((place == 0).then(|| Tag::secondary().xsmall().child("Now")))
			.child(div().flex_none().text_xs().text_color(quiet).child(when))
			.into_any_element()
	}

	fn list(&self, cx: &Context<Self>) -> impl IntoElement + use<> {
		let count = Gooey::with_room(self.rows.len(), History::ROW);
		let rows = cx.processor(|this: &mut Self, range: Range<usize>, _: &mut Window, cx: &mut Context<Self>| {
			let rows = this.rows.iter().skip(range.start).take(range.len()).filter_map(|row| match *row {
				Row::Day(day) => Some(ActivityWindow::day_row(day, cx).h(px(History::ROW)).into_any_element()),
				Row::Version(place) => Some(this.version_row(place, this.versions().get(place)?, cx)),
			});
			rows.collect::<Vec<_>>()
		});
		div()
			.id("versions")
			// the arrows do here what they do in the history
			.key_context("History")
			.track_focus(&self.focus)
			.on_action(cx.listener(|this, _: &SelectNext, _, cx| this.select_neighbor(true, cx)))
			.on_action(cx.listener(|this, _: &SelectPrevious, _, cx| this.select_neighbor(false, cx)))
			.relative()
			.flex_1()
			.min_h_0()
			.child(uniform_list("version-rows", count, rows).track_scroll(&self.scroll).size_full())
			.vertical_scrollbar(&self.scroll)
	}

	/// which version shows on the right, with the way back to it
	fn way_back(&self, cx: &Context<Self>) -> Option<impl IntoElement + use<>> {
		let theme = cx.theme();
		let version = self.versions().get(self.selected_place()?)?;
		let title = format!("What Changed at {}", ActivityWindow::time(Self::moment(version)));
		let restore = self.restorable().map(|_| {
			let restore = Button::new("restore").debug_selector(|| String::from("restore version"));
			let is_sending = self.sending.is_some();
			let restore = restore.label("Restore This Version").primary().small().off(is_sending).loading(is_sending);
			restore.on_click(cx.listener(|this, _, _, cx| this.restore(cx)))
		});
		let words = restore.is_some().then(|| {
			let words = "Restore brings back only the files of this change. The description stays as it is now, and the \
			             newer versions stay in this list.";
			div()
				.px_3()
				.py_2()
				.border_b_1()
				.border_color(theme.border)
				.text_sm()
				.text_color(theme.muted_foreground)
				.child(words)
		});
		let title = h_flex()
			.h(px(32.))
			.px_3()
			.justify_between()
			.border_b_1()
			.border_color(theme.border)
			.child(div().font_weight(FontWeight::MEDIUM).child(title))
			.children(restore);
		Some(v_flex().flex_none().child(title).children(words))
	}
}

impl Render for EvolutionView {
	fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
		let theme = cx.theme();
		let close = Button::new("close").debug_selector(|| String::from("close evolution")).label("Close").small();
		let close = close.on_click(cx.listener(|_, _, _, cx| cx.emit(Closed)));
		let change = self.known.ready().map(|(change, _)| change);
		let heading = Screen::heading(IconName::RotateCcwClock, "Evolution Log", change, cx);
		let heading = heading.child(div().flex_1()).child(close);
		let quiet = |words: String| div().p_3().text_sm().text_color(theme.muted_foreground).child(words);
		let words = match &self.known {
			Loaded::Failed(failure) => failure.to_string(),
			Loaded::Loading => String::from("Loading\u{2026}"),
			Loaded::Ready(_) => String::from(
				"jj keeps a version each time this change is saved, for as long as your Operation Log reaches back.",
			),
		};
		let left = v_flex().size_full().border_r_1().border_color(theme.border).child(heading).child(self.list(cx));
		let left = left.child(quiet(words).flex_none().border_t_1().border_color(theme.border));
		let right = v_flex().size_full().children(self.way_back(cx));
		let right = right.child(div().flex_1().min_h_0().child(self.changeset.clone()));
		h_resizable("evolution")
			.with_state(&self.split)
			.child(resizable_panel().size(px(460.)).size_range(Gooey::LIST).child(left))
			.child(resizable_panel().size_range(Gooey::DETAILS).child(right))
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{EvolutionView, Row},
		crate::{
			sandbox::Sandbox,
			ui::{
				commit_menu::Chosen,
				main_window::Shown,
				screen::{Screen, Topic},
			},
		},
		gpui::{Entity, Modifiers, TestAppContext},
		std::fs,
	};

	impl Shown<'_> {
		fn evolution(&mut self, topic: Topic) -> Entity<EvolutionView> {
			let session = self.main.read_with(self.cx, |main, _| main.session().expect("open").downgrade());
			self.cx.update(|window, cx| Chosen::Show(topic).follow(&session, window, cx));
			let view = self.until("the view", |shown| {
				shown.main.read_with(shown.cx, |main, _| match main.screen() {
					Some(Screen::Evolution(view)) => Some(view),
					_ => None,
				})
			});
			self.until("versions", |shown| view.read_with(shown.cx, |view, _| (!view.versions().is_empty()).then_some(())));
			view
		}
	}

	#[test]
	fn restore_test_version_that_i_click_comes_back_and_the_newer_ones_stay_in_the_list() {
		let sandbox = Sandbox::new();
		let (folder, change) = sandbox.jj_evolved("clone");
		let mut app = TestAppContext::single();
		let mut shown = Shown::of_jj(&sandbox, &folder, &mut app);
		let view = shown.evolution(Topic::Evolution(change));
		let count = view.read_with(shown.cx, |view, _| {
			assert!(matches!(view.rows[..2], [Row::Day(_), Row::Version(0)]), "{:?}", view.rows);
			let about = view.versions().iter().enumerate().map(|(place, version)| view.about(place, version));
			let about = about.collect::<Vec<_>>();
			assert_eq!(about, ["No edits of its own", "mine \"1\"", "mine \"1\"", "\u{201c}mine\u{201d}"]);
			// the newest one is what there is
			assert!(view.restorable().is_none());
			about.len()
		});
		shown.click("version 2", Modifiers::none());
		shown.click("restore version", Modifiers::none());
		shown.until("one more", |shown| view.read_with(shown.cx, |view, _| (view.versions().len() > count).then_some(())));
		assert_eq!(fs::read_to_string(folder.join("mine \"1\"")).expect("the file"), "one\n");
		shown.click("close evolution", Modifiers::none());
		shown.click("undo reported", Modifiers::none());
		shown.until("undone", |_| {
			let content = fs::read_to_string(folder.join("mine \"1\"")).ok();
			(content.as_deref() == Some("two\n")).then_some(())
		});
	}
}
