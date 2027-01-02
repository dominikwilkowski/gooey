use {
	super::{
		CloseCommand, CloseWindow, Gooey, OpenCommand, SelectNext, SelectPrevious, TurnPageDown, TurnPageUp, Undo,
		activity::ActivityWindow,
		activity_text::Line,
		history::History,
		main_window::MainWindow,
		off::Off,
		open_menu::OpenMenu,
		row_menu::{Outline, RowMenu},
		session::{Finished, Refreshed, Session},
		sticky::StickyHeading,
	},
	crate::{
		git::{Action, Done},
		jj,
		settings::{Settings, SettingsFile},
		vcs::{self, Back, Failure, Past, Tool},
	},
	gpui::{
		AnyElement, AnyWindowHandle, App, AppContext, Bounds, Context, Entity, FocusHandle, Global, IntoElement,
		ParentElement, Pixels, Point, Render, Role, ScrollStrategy, Styled, Subscription, Task, Text, TitlebarOptions,
		UniformListDecoration, UniformListScrollHandle, WeakEntity, Window, WindowBounds, WindowOptions, div, point,
		prelude::*, px, rgb, size, uniform_list, white,
	},
	gpui_base::ScrollBounce,
	gpui_component::{
		ActiveTheme, Icon, Sizable,
		button::Button,
		h_flex,
		menu::{PopupMenu, PopupMenuItem},
		scroll::ScrollableElement,
		v_flex,
	},
	gpui_kit_assets::IconName,
	jiff::{Timestamp, civil::Date, tz::TimeZone},
	std::{
		collections::BTreeSet,
		ops::Range,
		os::unix::ffi::OsStrExt,
		time::{Duration, SystemTime},
	},
};

/// the window to work in that was in front last, and the repository that is open in it
#[derive(PartialEq)]
pub struct Front {
	window: AnyWindowHandle,
	session: Option<WeakEntity<Session>>,
}

impl Global for Front {}

impl Front {
	/// a window that is behind says nothing, unless it is still the one to follow, with the list in front of it,
	/// or the one to follow was closed
	pub fn follow(session: Option<&Entity<Session>>, window: &Window, cx: &mut App) {
		let front = Self { window: window.window_handle(), session: session.map(Entity::downgrade) };
		let known = cx.try_global::<Self>();
		let is_followed = cx.active_window() == Some(front.window)
			|| known.is_none_or(|known| known.window == front.window || !cx.windows().contains(&known.window));
		// told only when something is new, because each time has the list read anew
		if is_followed && known != Some(&front) {
			cx.set_global(front);
		}
	}

	fn session(cx: &App) -> Option<WeakEntity<Session>> {
		let session = cx.try_global::<Self>()?.session.clone();
		session.filter(|session| session.upgrade().is_some())
	}
}

/// one row of the list
#[derive(Clone, Debug, PartialEq, Eq)]
enum Row {
	Day(Date),
	/// an action by its place, the newest first
	Action(usize),
	/// something that the undo of an action brings back, by the place of both
	Back(usize, usize),
}

/// the window that lists what can be undone in the repository that is in front
pub struct UndoWindow {
	session: Option<WeakEntity<Session>>,
	/// nothing until it was read
	past: Option<Result<Vec<Past>, Failure>>,
	/// how many operations of jj are read, and whether there are more, while the undo information of git is read whole
	count: usize,
	has_more: bool,
	/// the state of the repository of jj that a refresh told of last
	operation: Option<String>,
	rows: Vec<Row>,
	selected: Option<u64>,
	open: BTreeSet<u64>,
	/// the undo that i asked for here last, and how it went
	asked: Option<u64>,
	outcome: Option<Result<Done, Failure>>,
	scroll: UniformListScrollHandle,
	focus: FocusHandle,
	_reading: Task<()>,
	_following: Option<[Subscription; 3]>,
	_subscriptions: [Subscription; 3],
}

impl UndoWindow {
	/// how long the undo information is left alone after a look at whether it changed
	const PAUSE: Duration = Duration::from_millis(300);
	const ROW: f32 = 28.;
	/// of how many open actions of jj the files are looked up, while of more it is only the selected one, because each
	/// takes two commands after every save
	const LOOKED_UP: usize = 10;

	/// opens the window, or brings the one that is already open to the front
	pub fn open(cx: &mut App) {
		if Gooey::bring_to_front::<Self>(cx) {
			return;
		}
		let options = WindowOptions {
			window_bounds: Some(WindowBounds::Windowed(Bounds::centered(None, size(px(720.), px(480.)), cx))),
			window_min_size: Some(size(px(460.), px(240.))),
			titlebar: Some(TitlebarOptions { title: Some(Tool::Git.past().into()), ..TitlebarOptions::default() }),
			..WindowOptions::default()
		};
		// if it can't open there is nothing to say it in, and nothing is lost
		Gooey::open_window(options, Self::tool, cx, |window, cx| cx.new(|cx| Self::new(window, cx))).detach();
	}

	pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
		// tab leads from the list to the button of the selected action and back
		let focus = cx.focus_handle().tab_stop(true);
		focus.focus(window, cx);
		let mut undo = Self {
			session: None,
			past: None,
			count: jj::Repository::OPERATIONS,
			has_more: false,
			operation: None,
			rows: Vec::new(),
			selected: None,
			open: BTreeSet::new(),
			asked: None,
			outcome: None,
			scroll: UniformListScrollHandle::new(),
			_reading: Task::ready(()),
			_following: None,
			_subscriptions: [
				cx.observe_global_in::<Front>(window, Self::follow),
				// without any focus no key arrives here
				cx.on_focus_lost(window, |this, window, cx| this.focus.focus(window, cx)),
				// how long an action stays decides what is listed and what the last line says, and the preferences
				// can change it meanwhile
				cx.observe_global::<SettingsFile>(|this, cx| {
					this.read(cx);
					cx.notify();
				}),
			],
			focus,
		};
		undo.follow(window, cx);
		undo
	}

	/// what the repository is worked on with whose actions show
	fn tool(&self, cx: &App) -> Tool {
		let session = self.session.as_ref().and_then(WeakEntity::upgrade);
		session.map_or_else(Tool::default, |session| session.read(cx).repository.tool())
	}

	/// shows the repository that is in front now
	fn follow(&mut self, window: &mut Window, cx: &mut Context<Self>) {
		self.session = Front::session(cx);
		let session = self.session.as_ref().and_then(WeakEntity::upgrade);
		let title = self.tool(cx).past();
		window.set_window_title(&match &session {
			Some(session) => format!("{title} \u{2013} {}", MainWindow::name(session.read(cx))),
			None => String::from(title),
		});
		self._following = session.map(|session| {
			[
				// the buttons rest while something runs
				cx.observe(&session, |_, _, cx| cx.notify()),
				cx.subscribe(&session, |this, _, finished: &Finished, cx| {
					if this.asked == Some(finished.ticket) {
						this.outcome = Some(finished.result.clone());
						cx.notify();
					}
				}),
				cx.subscribe(&session, |this, session, _: &Refreshed, cx| {
					let operation = session.read(cx).operation.clone();
					// most refreshes find nothing new
					if operation != this.operation {
						this.operation = operation;
						this.read_operations(cx);
					}
				}),
			]
		});
		(self.asked, self.outcome, self.selected) = (None, None, None);
		self.open.clear();
		self.past = None;
		(self.count, self.has_more, self.operation) = (jj::Repository::OPERATIONS, false, None);
		self.read(cx);
		self.arrange(cx);
	}

	/// reads the actions now, and again whenever one was added or taken back, in this window or anywhere else
	fn read(&mut self, cx: &mut Context<Self>) {
		let Some(session) = self.session.clone() else {
			self._reading = Task::ready(());
			return;
		};
		if self.tool(cx) == Tool::Jj {
			return self.read_operations(cx);
		}
		self._reading = cx.spawn(async move |this, cx| {
			let mut known = None::<Option<SystemTime>>;
			loop {
				let repository = session.read_with(cx, |session, _| {
					// what is running is written down already, and is no action to take back yet
					(!session.is_busy() || known.is_none()).then(|| session.repository.git().cloned()).flatten()
				});
				let Ok(repository) = repository else {
					// its window was closed
					this.update(cx, |_, cx| cx.notify()).ok();
					return;
				};
				if let Some(repository) = repository {
					let seen = known;
					let read = cx.background_spawn(async move {
						let changed = repository.past_changed();
						(seen != Some(changed)).then(|| (changed, repository.past()))
					});
					if let Some((changed, past)) = read.await {
						// what can't be read now is tried again, because the folder doesn't change when it can be
						known = past.is_ok().then_some(changed);
						let arrived = this.update(cx, |this, cx| {
							this.past = Some(past);
							this.arrange(cx);
						});
						if arrived.is_err() {
							return;
						}
					}
				}
				cx.background_executor().timer(Self::PAUSE).await;
			}
		});
	}

	/// reads what jj wrote down, which a refresh tells of, and which files the open actions would change now
	fn read_operations(&mut self, cx: &mut Context<Self>) {
		let session = self.session.as_ref().and_then(WeakEntity::upgrade);
		let Some(vcs::Repository::Jj(jj)) = session.map(|session| session.read(cx).repository.clone()) else {
			return;
		};
		let (count, selected) = (self.count, self.selected);
		let open = self.open.iter().copied();
		let open = open.filter(|id| self.open.len() <= Self::LOOKED_UP || Some(*id) == selected);
		let open = open.collect::<BTreeSet<_>>();
		let read = cx.background_spawn(async move {
			let (mut past, has_more) = jj.past(count).await?;
			for action in &mut past {
				let Some(step) = &action.step else {
					continue;
				};
				action.back.extend(match open.contains(&action.id) {
					true => jj.files_to_go_back(&step.to).await.unwrap_or_else(|error| vec![Back::Words(error.to_string())]),
					false => vec![Back::Words(String::from("Select it to see which files change"))],
				});
			}
			Ok((past, has_more))
		});
		self._reading = cx.spawn(async move |this, cx| {
			let read = read.await;
			this
				.update(cx, |this, cx| {
					this.has_more = matches!(read, Ok((_, true)));
					this.past = Some(read.map(|(past, _)| past));
					this.arrange(cx);
				})
				.ok();
		});
	}

	/// looks up the files of what is open now, and has nothing to do for a selected action that is closed
	fn look_up(&mut self, cx: &mut Context<Self>) {
		if self.selected.is_some_and(|id| self.open.contains(&id)) {
			self.read_operations(cx);
		}
	}

	/// reads on in the operation log once its end comes in sight
	fn read_on(&mut self, seen: usize, cx: &mut Context<Self>) {
		if self.has_more && seen >= self.rows.len() {
			self.has_more = false;
			self.count *= 2;
			self.read_operations(cx);
		}
	}

	/// puts the rows below each other again after something came, went, opened or closed
	fn arrange(&mut self, cx: &mut Context<Self>) {
		let past = || self.past.iter().flatten().flatten();
		self.open.retain(|id| past().any(|past| past.id == *id));
		self.selected.take_if(|id| past().all(|past| past.id != *id));
		self.rows.clear();
		let mut last = None;
		for (place, action) in past().enumerate() {
			let day = Self::moment(action);
			let day = day.map(|moment| moment.to_zoned_datetime(TimeZone::system()).date());
			if day != last {
				self.rows.extend(day.map(Row::Day));
			}
			last = day;
			self.rows.push(Row::Action(place));
			if self.open.contains(&action.id) {
				let back = 0..action.back.len();
				self.rows.extend(back.map(|line| Row::Back(place, line)));
			}
		}
		cx.notify();
	}

	fn moment(past: &Past) -> Option<Timestamp> {
		Timestamp::try_from(past.began).ok()
	}

	fn past(&self) -> &[Past] {
		match &self.past {
			Some(Ok(past)) => past,
			_ => &[],
		}
	}

	fn selected_place(&self) -> Option<usize> {
		let mut past = self.past().iter();
		past.position(|past| Some(past.id) == self.selected)
	}

	fn select_neighbor(&mut self, forward: bool, cx: &mut Context<Self>) {
		let next = History::neighbor(self.selected_place(), self.past().len(), forward);
		let Some(next) = next else {
			return;
		};
		self.selected = self.past().get(next).map(|past| past.id);
		let row = self.rows.iter().position(|row| *row == Row::Action(next));
		if let Some(row) = row {
			// one row below the edge, where the day stays
			let nearest = ScrollStrategy::Nearest;
			self.scroll.scroll_to_item_with_offset(row, nearest, 1);
		}
		self.look_up(cx);
		cx.notify();
	}

	/// goes up or down by what is in sight below the day, but for one row that stays, so that the eye finds its place
	/// again
	fn turn_page(&self, forward: bool, cx: &mut Context<Self>) {
		let list = self.scroll.0.borrow().base_handle.clone();
		let page = (list.bounds().size.height - px(2. * Self::ROW)).max(px(Self::ROW));
		let step = if forward { -page } else { page };
		let (offset, lowest) = (list.offset(), -list.max_offset().y);
		list.set_offset(point(offset.x, (offset.y + step).clamp(lowest, px(0.))));
		cx.notify();
	}

	fn set_open(&mut self, id: u64, is_open: bool, cx: &mut Context<Self>) {
		match is_open {
			true => self.open.insert(id),
			false => self.open.remove(&id),
		};
		self.arrange(cx);
		self.look_up(cx);
	}

	/// opens every action, or closes all of them as soon as one is open
	fn toggle_all(&mut self, cx: &mut Context<Self>) {
		self.open = match self.open.is_empty() {
			true => self.past().iter().map(|past| past.id).collect(),
			false => BTreeSet::new(),
		};
		self.arrange(cx);
		if !self.open.is_empty() {
			self.read_operations(cx);
		}
	}

	/// how many actions go when this one is taken back, and nothing where one of them stands in the way
	/// the newest one can be tried also without an end, because only its undo says what is wrong and clears it away
	fn takes_back(&self, place: usize) -> Option<usize> {
		let going = self.past().get(..=place)?;
		let can_go = match going {
			[newest] => newest.is_readable,
			going => going.iter().all(|past| past.has_ended),
		};
		can_go.then_some(going.len())
	}

	fn is_busy(&self, cx: &App) -> bool {
		let session = self.session.as_ref().and_then(WeakEntity::upgrade);
		session.is_none_or(|session| session.read(cx).is_busy())
	}

	/// asks the session for something, and says here how it went
	fn act(&mut self, act: impl FnOnce(&mut Session, &mut Context<Session>) -> Option<u64>, cx: &mut Context<Self>) {
		if let Some(session) = self.session.as_ref().and_then(WeakEntity::upgrade) {
			self.outcome = None;
			self.asked = session.update(cx, |session, cx| act(session, cx));
			cx.notify();
		}
	}

	/// takes back everything down to an action, the newest first, which is only what the list showed
	fn undo_to(&mut self, id: u64, cx: &mut Context<Self>) {
		let place = self.past().iter().position(|past| past.id == id);
		if let Some(place) = place
			&& !self.is_busy(cx)
		{
			let undo: vcs::Action = match self.past()[place].step.clone() {
				Some(step) => jj::Action::Undo(step).into(),
				None => Action::UndoTo(self.past()[..=place].iter().map(|past| past.id).collect()).into(),
			};
			self.act(|session, cx| Some(session.act(undo, cx)), cx);
		}
	}

	/// what a click on the right brings up, which is only there for the log of jj
	fn menu(menu: PopupMenu, this: &WeakEntity<Self>, id: u64, cx: &mut App) -> PopupMenu {
		let Some(view) = this.upgrade() else {
			return menu;
		};
		let view = view.read(cx);
		let place = view.past().iter().position(|past| past.id == id);
		let Some((place, step)) = place.and_then(|place| Some((place, view.past()[place].step.clone()?))) else {
			return menu;
		};
		let has_older = view.has_more || place + 1 < view.past().len();
		let (title, this) = (view.past()[place].title.clone(), this.clone());
		let item = PopupMenuItem::new("Abandon Older Operations\u{2026}");
		menu.item(item.off(!has_older || view.is_busy(cx)).on_click(move |_, window, cx| {
			let (this, step) = (this.clone(), step.clone());
			let words = format!("You can't undo this, and you can't go back to anything before \u{201c}{title}\u{201d}.");
			Gooey::ask_for_good("Abandon Older Operations", "Abandon", words, false, window, cx, move |_, cx| {
				let abandon = jj::Action::AbandonOlder(step.to.clone());
				this.update(cx, |this, cx| this.act(|session, cx| Some(session.act(abandon, cx)), cx)).ok();
			});
		}))
	}

	fn action_row(&self, place: usize, past: &Past, cx: &mut Context<Self>) -> AnyElement {
		let theme = cx.theme();
		let id = past.id;
		let selected = self.selected == Some(id);
		let quiet = match selected {
			true => white(),
			false => theme.muted_foreground,
		};
		let is_open = self.open.contains(&id);
		let arrow = match is_open {
			true => IconName::ChevronDown,
			false => IconName::ChevronRight,
		};
		let button = self.takes_back(place).map(|actions| {
			let label = match actions {
				1 => String::from("Undo"),
				_ => format!("Undo to Here ({actions} actions)"),
			};
			Button::new(("undo to", id))
				.debug_selector(|| format!("undo to {}", past.title))
				.label(label)
				.xsmall()
				.tab_stop(selected)
				.off(self.is_busy(cx))
				.on_click(cx.listener(move |this, _, _, cx| {
					cx.stop_propagation();
					this.undo_to(id, cx);
				}))
		});
		let this = cx.weak_entity();
		let row = h_flex()
			.id(("action", id))
			.debug_selector(|| format!("action {}", past.title))
			.role(Role::ListItem)
			.aria_label(Line::drawn(past.title.as_bytes()))
			.h(px(Self::ROW))
			.w_full()
			.pl_2()
			.pr_3()
			.gap_2()
			.when(selected, |row| row.bg(rgb(Gooey::SELECTED)).text_color(white()))
			.when(!selected, |row| row.hover(|row| row.bg(Gooey::hovered(cx))))
			.on_click(cx.listener(move |this, _, window, cx| {
				this.focus.focus(window, cx);
				this.selected = Some(id);
				this.set_open(id, !is_open, cx);
			}))
			.child(Icon::new(arrow).xsmall().text_color(quiet))
			.child(div().flex_none().w(px(82.)).text_color(quiet).child(ActivityWindow::time(Self::moment(past))))
			.child(
				div()
					.flex_1()
					.min_w_0()
					.truncate()
					.when(!past.has_ended, |title| title.text_color(quiet))
					.child(Line::drawn(past.title.as_bytes())),
			)
			.children(button.map(|button| div().flex_none().child(button)));
		match self.tool(cx) {
			Tool::Git => row.into_any_element(),
			Tool::Jj => {
				RowMenu::new(row, ("about action", id), Outline::Square, move |menu, _, cx| Self::menu(menu, &this, id, cx))
					.into_any_element()
			}
		}
	}

	fn back_row(row: usize, back: &Back, cx: &App) -> AnyElement {
		let theme = cx.theme();
		let line = match back {
			Back::Words(words) | Back::Command(words) => Line::drawn(words.as_bytes()),
			Back::File(path) => Line::drawn(path.as_os_str().as_bytes()),
		};
		let whole = line.clone();
		div()
			.id(("back", row))
			.debug_selector(|| format!("back {line}"))
			.h(px(Self::ROW))
			.w_full()
			// in line with the words of the action, and a file below the words about it
			.pl(px(match back {
				Back::Words(_) | Back::Command(_) => 111.,
				Back::File(_) => 127.,
			}))
			.pr_3()
			.line_height(px(Self::ROW))
			.truncate()
			.text_color(theme.muted_foreground)
			.when(!matches!(back, Back::Words(_)), |code| code.font_family(theme.mono_font_family.clone()).text_size(px(12.)))
			.tooltip(OpenMenu::hint(whole))
			.child(line)
			.into_any_element()
	}

	fn row(&self, row: usize, cx: &mut Context<Self>) -> Option<AnyElement> {
		match self.rows.get(row)? {
			Row::Day(day) => {
				let day = ActivityWindow::day_row(*day, cx).h(px(Self::ROW));
				Some(day.into_any_element())
			}
			Row::Action(place) => {
				let past = self.past().get(*place)?;
				Some(self.action_row(*place, past, cx))
			}
			Row::Back(place, line) => {
				let back = self.past().get(*place)?.back.get(*line)?;
				Some(Self::back_row(row, back, cx))
			}
		}
	}

	fn list(&self, cx: &mut Context<Self>) -> AnyElement {
		let is_there = self.session.as_ref().and_then(WeakEntity::upgrade).is_some();
		let emptiness = match &self.past {
			_ if !is_there => Some(String::from("No repository is open")),
			None => Some(String::from("Loading\u{2026}")),
			Some(Ok(past)) if past.is_empty() => Some(Done::NothingToUndo.to_string()),
			Some(Ok(_)) => None,
			Some(Err(error)) => Some(error.to_string()),
		};
		if let Some(emptiness) = emptiness {
			return div()
				.size_full()
				.flex()
				.items_center()
				.justify_center()
				.text_color(cx.theme().muted_foreground)
				.child(div().debug_selector(|| emptiness.clone()).max_w_full().px_3().text_center().child(emptiness))
				.into_any_element();
		}
		let rows = cx.processor(|this: &mut Self, range: Range<usize>, _: &mut Window, cx: &mut Context<Self>| {
			this.read_on(range.end, cx);
			let rows = range.filter_map(|row| this.row(row, cx));
			rows.collect::<Vec<_>>()
		});
		let count = Gooey::with_room(self.rows.len(), Self::ROW);
		let rows = uniform_list("actions", count, rows).track_scroll(&self.scroll).with_decoration(cx.entity()).size_full();
		ScrollBounce::new("bounce", &self.scroll, rows).into_any_element()
	}

	/// what stands above the list, where the activity window has the same button
	fn tools(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
		let toggle = ActivityWindow::toggle_all_button(!self.open.is_empty())
			.on_click(cx.listener(|this, _, _, cx| this.toggle_all(cx)));
		h_flex().flex_none().h(px(44.)).px_3().justify_end().border_b_1().border_color(cx.theme().border).child(toggle)
	}

	/// how the last undo of this window went, and otherwise how long an action stays in the list, which is for good in jj
	fn foot(&self, cx: &App) -> impl IntoElement + use<> {
		let theme = cx.theme();
		let (words, color) = match &self.outcome {
			Some(Ok(done)) => (done.to_string(), theme.foreground),
			Some(Err(error)) => (error.to_string(), theme.danger),
			None if self.tool(cx) == Tool::Jj => {
				let (count, more) = (self.past().len(), if self.has_more { ", and there are more" } else { "" });
				let actions = if count == 1 { "action" } else { "actions" };
				(format!("{count} {actions}{more}"), theme.muted_foreground)
			}
			None => (format!("You can undo an action for {}", Settings::current(cx).undo_kept), theme.muted_foreground),
		};
		div()
			.id("undo-outcome")
			.debug_selector(|| format!("outcome {words}"))
			.flex_none()
			.w_full()
			.max_h(px(140.))
			.overflow_y_scroll()
			.px_3()
			.py_2()
			.border_t_1()
			.border_color(theme.border)
			.text_color(color)
			.child(Text::new("words".into(), words.into()))
	}
}

/// the day that stays at the upper edge of the list
impl UniformListDecoration for UndoWindow {
	fn compute(
		&self,
		visible: Range<usize>,
		_: Bounds<Pixels>,
		scrolled: Point<Pixels>,
		height: Pixels,
		_: usize,
		_: &mut Window,
		cx: &mut App,
	) -> AnyElement {
		let top = |row| scrolled.y + height * row;
		let is_day = |row: &Row| matches!(row, Row::Day(_));
		let sticky = StickyHeading::find(&self.rows, visible, is_day, top, height);
		let day = sticky.and_then(|sticky| match self.rows[sticky.row] {
			Row::Day(day) => Some((sticky.top, ActivityWindow::day_row(day, cx))),
			_ => None,
		});
		// all of this is drawn as far up as the list is scrolled
		let day = day.map(|(top, day)| {
			let day = StickyHeading::over(day, cx).h(height);
			day.absolute().top(top - scrolled.y)
		});
		div().size_full().children(day).into_any_element()
	}
}

impl Render for UndoWindow {
	fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
		let theme = cx.theme();
		let (background, foreground) = (theme.background, theme.foreground);
		v_flex()
			.key_context("UndoWindow")
			.size_full()
			.bg(background)
			.text_color(foreground)
			.on_action(cx.listener(|_, _: &CloseWindow, window, _| window.remove_window()))
			.on_action(cx.listener(|this, _: &Undo, _, cx| this.act(Session::undo, cx)))
			.child(self.tools(cx))
			.child(
				div()
					.id("undo-list")
					.debug_selector(|| String::from("undo-list"))
					// the keys of the other list whose lines open
					.key_context("Activity")
					.track_focus(&self.focus)
					.on_action(cx.listener(|this, _: &SelectNext, _, cx| this.select_neighbor(true, cx)))
					.on_action(cx.listener(|this, _: &SelectPrevious, _, cx| this.select_neighbor(false, cx)))
					.on_action(cx.listener(|this, _: &TurnPageDown, _, cx| this.turn_page(true, cx)))
					.on_action(cx.listener(|this, _: &TurnPageUp, _, cx| this.turn_page(false, cx)))
					.on_action(cx.listener(|this, _: &OpenCommand, _, cx| {
						if let Some(id) = this.selected {
							this.set_open(id, true, cx);
						}
					}))
					.on_action(cx.listener(|this, _: &CloseCommand, _, cx| {
						if let Some(id) = this.selected {
							this.set_open(id, false, cx);
						}
					}))
					.relative()
					.flex_1()
					.min_h_0()
					.child(self.list(cx))
					.vertical_scrollbar(&self.scroll),
			)
			.child(self.foot(cx))
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{Front, Row, UndoWindow},
		crate::{
			git::{Action, Hooks, NewBranch, SignOff},
			sandbox::Sandbox,
			settings::{SettingsFile, UndoKept},
			ui::{Gooey, session::Session},
			undo::Journal,
			vcs::{self, Back, Past},
		},
		gpui::{
			AppContext, Entity, KeyUpEvent, Keystroke, Modifiers, MouseButton, ScrollDelta, ScrollEvent, Task,
			TestAppContext, TouchPhase, VisualTestContext, point, px, size,
		},
		gpui_component::{Root, menu::PopupMenu},
		jiff::{Timestamp, tz::TimeZone},
		std::{
			ffi::OsString,
			fs::{self, Permissions},
			os::unix::fs::PermissionsExt,
			path::{Path, PathBuf},
			thread,
			time::{Duration, Instant},
		},
	};

	impl UndoWindow {
		/// the window over a repository, once it has read what can be undone there
		fn shown(
			sandbox: &Sandbox,
			folder: &Path,
			app: &mut TestAppContext,
		) -> (Entity<Self>, Entity<Session>, VisualTestContext) {
			app.executor().allow_parking();
			app.update(|cx| {
				gpui_component::init(cx);
				cx.bind_keys(Gooey::keys());
			});
			let repository = match folder.join(".jj").exists() {
				true => vcs::Repository::from(sandbox.open_jj(folder)),
				false => sandbox.open(folder).into(),
			};
			let session = app.new(|cx| Session::new(repository, cx));
			let (root, cx) = app.add_window_view(|window, cx| {
				Front::follow(Some(&session), window, cx);
				let view = cx.new(|cx| Self::new(window, cx));
				Root::new(view, window, cx)
			});
			let view = root.read_with(cx, |root, _| root.view().clone());
			let view = view.downcast::<Self>().expect("the window of the list");
			let mut cx = cx.clone();
			Self::until(&view, &mut cx, |this| this.past.is_some());
			(view, session, cx)
		}

		fn until(view: &Entity<Self>, cx: &mut VisualTestContext, is_so: impl Fn(&Self) -> bool) {
			let began = Instant::now();
			loop {
				cx.run_until_parked();
				cx.update(|window, _| window.refresh());
				cx.run_until_parked();
				if view.read_with(cx, |this, cx| is_so(this) && !this.is_busy(cx)) {
					return;
				}
				assert!(began.elapsed() < Duration::from_secs(30), "it never was so");
				thread::sleep(Duration::from_millis(5));
				cx.executor().advance_clock(Self::PAUSE);
			}
		}

		fn titles(&self) -> Vec<&str> {
			self.past().iter().map(|past| &past.title[..]).collect()
		}

		fn click(cx: &mut VisualTestContext, name: &'static str) {
			let bounds = cx.debug_bounds(name).unwrap_or_else(|| panic!("no {name}"));
			cx.simulate_click(bounds.center(), Modifiers::none());
			cx.run_until_parked();
		}
	}

	fn branch(name: &str) -> Action {
		Action::CreateBranch(NewBranch {
			name: OsString::from(name),
			start: OsString::from("main"),
			tracks: false,
			checks_out: false,
		})
	}

	/// a repository in which a file was staged and then two branches were made
	fn with_three_actions(sandbox: &Sandbox) -> PathBuf {
		let folder = sandbox.committed("three", &[("file", b"0\n")]);
		fs::write(folder.join("file"), "1\n").expect("written");
		for action in [Action::StageAll, branch("one"), branch("two")] {
			sandbox.apply(&folder, action).expect("done");
		}
		folder
	}

	#[test]
	fn list_test_operation_log_goes_along_with_jj_and_goes_back_by_its_buttons() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("logged");
		sandbox.jj(&folder, &["new"]);
		let mut app = TestAppContext::single();
		let (view, session, mut cx) = UndoWindow::shown(&sandbox, &folder, &mut app);
		let cx = &mut cx;
		let count = |count| move |this: &UndoWindow| this.past().len() == count;
		UndoWindow::until(&view, cx, count(2));
		assert_eq!(cx.window_title().as_deref(), Some("Operation Log \u{2013} logged"));
		assert!(cx.debug_bounds("outcome 2 actions").is_some());
		// what made the repository can't go
		view.read_with(cx, |this, _| {
			assert_eq!((0..3).map(|place| this.takes_back(place)).collect::<Vec<_>>(), [Some(1), None, None]);
		});
		// a save shows by itself, and another one is the same row, which stays open
		let edit = |words: &str, cx: &mut VisualTestContext| {
			fs::write(folder.join("edit"), words).expect("a file");
			session.update(cx, Session::refresh);
		};
		edit("1", cx);
		UndoWindow::until(&view, cx, count(3));
		UndoWindow::click(cx, "action File edits");
		let has_file = |this: &UndoWindow| this.past()[0].back.contains(&Back::File(PathBuf::from("edit")));
		UndoWindow::until(&view, cx, has_file);
		assert!(cx.debug_bounds("back These files are deleted").is_some());
		let (row, seen) = view.read_with(cx, |this, _| (this.selected, this.past()[0].step.clone()));
		edit("2", cx);
		UndoWindow::until(&view, cx, |this| this.past()[0].step != seen);
		view.read_with(cx, |this, _| {
			assert_eq!((this.past().len(), this.selected), (3, row));
			assert!(this.open.contains(&row.expect("a row")) && has_file(this));
		});
		UndoWindow::click(cx, "undo to File edits");
		UndoWindow::until(&view, cx, count(4));
		assert!(!folder.join("edit").exists());
		assert!(cx.debug_bounds("outcome Undone: File edits").is_some());
	}

	#[test]
	fn menu_test_older_operations_go_only_after_a_yes_and_never_from_the_oldest_row() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("older");
		for name in ["one", "two"] {
			sandbox.jj_commit(&folder, name);
		}
		let mut app = TestAppContext::single();
		let (view, _session, mut cx) = UndoWindow::shown(&sandbox, &folder, &mut app);
		let cx = &mut cx;
		UndoWindow::until(&view, cx, |view| view.titles().len() > 3);
		let states = sandbox.jj_states(&folder);
		let (newest, oldest) = view.read_with(cx, |view, _| {
			let past = view.past();
			let known = past.iter().rposition(|past| past.step.is_some()).expect("a step");
			(past[0].id, past[known].id)
		});
		let items = |id: u64, cx: &mut VisualTestContext| {
			let this = view.downgrade();
			cx.update(|window, cx| PopupMenu::build(window, cx, |menu, _, cx| UndoWindow::menu(menu, &this, id, cx)))
		};
		assert!(!items(newest, cx).read_with(cx, |menu, _| menu.is_empty()));
		assert!(!items(oldest, cx).read_with(cx, |menu, _| menu.is_empty()));
		let open = |cx: &mut VisualTestContext| {
			let title = view.read_with(cx, |view, _| format!("action {}", view.past()[0].title));
			let place = cx.debug_bounds(title.leak()).expect("a row").center();
			cx.simulate_mouse_down(place, MouseButton::Right, Modifiers::none());
			cx.simulate_mouse_up(place, MouseButton::Right, Modifiers::none());
			cx.run_until_parked();
			cx.simulate_keystrokes("down enter");
			cx.run_until_parked();
		};
		open(cx);
		UndoWindow::click(cx, "keep-entries");
		assert_eq!(sandbox.jj_states(&folder), states);
		open(cx);
		UndoWindow::click(cx, "clear-entries");
		UndoWindow::until(&view, cx, |view| view.past().len() == 2);
	}

	#[test]
	fn read_on_test_operation_log_goes_on_once_its_end_comes_in_sight() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("long");
		for _ in 0..30 {
			sandbox.jj(&folder, &["new"]);
		}
		let mut app = TestAppContext::single();
		let (view, _session, mut cx) = UndoWindow::shown(&sandbox, &folder, &mut app);
		let cx = &mut cx;
		cx.simulate_resize(size(px(720.), px(480.)));
		UndoWindow::until(&view, cx, |this| this.past().len() == 31);
		view.update(cx, |this, cx| {
			this.count = 25;
			this.read_operations(cx);
		});
		UndoWindow::until(&view, cx, |this| this.past().len() == 25 && this.has_more);
		assert!(cx.debug_bounds("outcome 25 actions, and there are more").is_some());
		view.update(cx, |this, _| this.scroll.scroll_to_bottom());
		UndoWindow::until(&view, cx, |this| this.past().len() == 31 && !this.has_more);
	}

	#[test]
	fn undo_to_test_button_of_an_older_line_takes_back_the_ones_above_it_as_well() {
		let sandbox = Sandbox::new();
		let folder = with_three_actions(&sandbox);
		let mut app = TestAppContext::single();
		let (view, _session, mut cx) = UndoWindow::shown(&sandbox, &folder, &mut app);
		let cx = &mut cx;
		view.read_with(cx, |this, _| {
			assert_eq!(this.titles(), ["Create branch two", "Create branch one", "Stage file"]);
			let goes = (0..4).map(|place| this.takes_back(place));
			assert_eq!(goes.collect::<Vec<_>>(), [Some(1), Some(2), Some(3), None]);
		});
		UndoWindow::click(cx, "undo to Create branch one");
		UndoWindow::until(&view, cx, |this| this.titles() == ["Stage file"]);
		view.read_with(cx, |this, _| {
			let outcome = this.outcome.clone().expect("an end").expect("undone");
			assert_eq!(outcome.to_string(), "Undone: 2 actions, down to Create branch one");
			// the button did not open the line that it stands in
			assert!(this.open.is_empty());
		});
		let branches = sandbox.text(&folder, &["branch", "--format=%(refname:short)"]);
		assert_eq!(branches, "main");
		assert_eq!(sandbox.text(&folder, &["status", "--short"]), "M  file");
	}

	#[test]
	fn render_test_every_part_is_reached_with_the_keyboard() {
		let sandbox = Sandbox::new();
		let folder = with_three_actions(&sandbox);
		let mut app = TestAppContext::single();
		let (view, _session, mut cx) = UndoWindow::shown(&sandbox, &folder, &mut app);
		let cx = &mut cx;
		let lines = |cx: &VisualTestContext| {
			view.read_with(cx, |this, _| {
				let rows = this.rows.iter();
				rows.filter(|row| matches!(row, Row::Back(..))).count()
			})
		};
		cx.simulate_keystrokes("down down right");
		assert_eq!(lines(cx), 1);
		assert!(cx.debug_bounds("back Branch one is deleted").is_some());
		cx.simulate_keystrokes("left");
		assert_eq!(lines(cx), 0);
		// the button of the selected line is the next stop after the list
		cx.simulate_keystrokes("tab space");
		let keystroke = Keystroke::parse("space").expect("a key");
		cx.simulate_event(KeyUpEvent { keystroke });
		UndoWindow::until(&view, cx, |this| this.titles() == ["Stage file"]);
		cx.simulate_keystrokes("cmd-z");
		UndoWindow::until(&view, cx, |this| this.titles().is_empty());
		assert_eq!(sandbox.text(&folder, &["status", "--short"]), " M file");
	}

	#[test]
	fn toggle_all_test_button_opens_every_action_and_closes_all_as_soon_as_one_is_open() {
		let sandbox = Sandbox::new();
		let folder = with_three_actions(&sandbox);
		let mut app = TestAppContext::single();
		let (view, _session, mut cx) = UndoWindow::shown(&sandbox, &folder, &mut app);
		let cx = &mut cx;
		let open = |cx: &VisualTestContext| {
			view.read_with(cx, |this, _| {
				let lines = this.rows.iter();
				let lines = lines.filter(|row| matches!(row, Row::Back(..))).count();
				(this.open.len(), lines)
			})
		};
		UndoWindow::click(cx, "toggle-all");
		// the staged file has a line for the words and one for the file
		assert_eq!(open(cx), (3, 4));
		UndoWindow::click(cx, "toggle-all");
		assert_eq!(open(cx), (0, 0));
		// one that i opened myself is enough for the button to close
		cx.simulate_keystrokes("down right");
		assert_eq!(open(cx), (1, 1));
		UndoWindow::click(cx, "toggle-all");
		assert_eq!(open(cx), (0, 0));
		// and the keyboard reaches the button from the list, on the way that leads back to it
		cx.simulate_keystrokes("shift-tab space");
		let keystroke = Keystroke::parse("space").expect("a key");
		cx.simulate_event(KeyUpEvent { keystroke });
		assert_eq!(open(cx), (3, 4));
	}

	#[test]
	fn list_test_oldest_action_can_be_scrolled_away_from_the_edge_as_the_end_of_every_other_list() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("room", &[("file", b"0\n")]);
		// more actions than the window shows at once
		for number in 0..60 {
			let made = sandbox.apply(&folder, branch(&format!("b{number:02}")));
			made.expect("a branch");
		}
		let mut app = TestAppContext::single();
		let (_view, _session, mut cx) = UndoWindow::shown(&sandbox, &folder, &mut app);
		let cx = &mut cx;
		let newest = cx.debug_bounds("action Create branch b59");
		let position = newest.expect("the newest one is at the top").center();
		for (touch_phase, height) in [(TouchPhase::Started, 0.), (TouchPhase::Moved, -100_000.), (TouchPhase::Ended, 0.)] {
			cx.simulate_event(ScrollEvent {
				position,
				delta: ScrollDelta::Pixels(point(px(0.), px(height))),
				touch_phase,
				..ScrollEvent::default()
			});
			cx.run_until_parked();
		}
		// what went too far has come back by then
		for _ in 0..200 {
			cx.executor().advance_clock(Duration::from_millis(16));
			cx.update(|window, _| window.refresh());
			cx.run_until_parked();
		}
		let oldest = cx.debug_bounds("action Create branch b00");
		let foot = cx.debug_bounds("outcome You can undo an action for 14 days");
		let below = foot.expect("the last line").top() - oldest.expect("in sight").bottom();
		assert!(below >= px(Gooey::ROOM) - px(8.) && below <= px(Gooey::ROOM) + px(12.), "{below:?}");
	}

	#[test]
	fn read_test_list_holds_what_the_length_that_was_chosen_while_it_is_open_still_keeps() {
		let sandbox = Sandbox::new();
		let folder = with_three_actions(&sandbox);
		let day = Duration::from_secs(24 * 60 * 60);
		sandbox.runner().keep_undo_for(day * 365);
		// the oldest of the three was done twenty days ago
		let undo = folder.join(".git/gooey/undo");
		let entries = fs::read_dir(&undo).expect("the journal");
		let entries = entries.map(|entry| entry.expect("readable").path());
		let entries = entries.filter(|entry| entry.extension().is_some_and(|kind| kind == "json"));
		let oldest = entries.min().expect("an entry");
		let mut json = serde_json::from_slice::<serde_json::Value>(&fs::read(&oldest).expect("readable")).expect("json");
		let old = json["id"].as_u64().expect("a number") - 20 * 24 * 60 * 60 * 1_000_000;
		json["id"] = old.into();
		let json = serde_json::to_vec(&json).expect("json");
		fs::write(undo.join(format!("{old:020}.json")), json).expect("written");
		fs::remove_file(oldest).expect("removed");
		let mut app = TestAppContext::single();
		let file = SettingsFile::open(sandbox.root().join("settings.json")).expect("settings");
		file.edit(|settings| settings.undo_kept = UndoKept::Year);
		app.update(|cx| cx.set_global(file.clone()));
		let (view, _session, mut cx) = UndoWindow::shown(&sandbox, &folder, &mut app);
		let cx = &mut cx;
		view.read_with(cx, |this, _| assert_eq!(this.titles().len(), 3));
		// as the preferences do it
		sandbox.runner().keep_undo_for(UndoKept::TwoWeeks.duration());
		cx.update(|_, cx| file.edit_everywhere(|settings| settings.undo_kept = UndoKept::TwoWeeks, cx)).detach();
		UndoWindow::until(&view, cx, |this| this.titles() == ["Create branch two", "Create branch one"]);
	}

	#[test]
	fn foot_test_last_line_names_the_length_that_was_chosen_also_while_the_window_is_open() {
		let sandbox = Sandbox::new();
		let folder = with_three_actions(&sandbox);
		let mut app = TestAppContext::single();
		let file = SettingsFile::open(sandbox.root().join("settings.json")).expect("settings");
		let (_view, _session, mut cx) = UndoWindow::shown(&sandbox, &folder, &mut app);
		let cx = &mut cx;
		let says = |cx: &mut VisualTestContext, words: &'static str| {
			cx.update(|window, _| window.refresh());
			cx.run_until_parked();
			cx.debug_bounds(words).is_some()
		};
		assert!(says(cx, "outcome You can undo an action for 14 days"));
		cx.update(|_, cx| file.edit_everywhere(|settings| settings.undo_kept = UndoKept::Year, cx).detach());
		assert!(says(cx, "outcome You can undo an action for a year"));
		assert!(!says(cx, "outcome You can undo an action for 14 days"));
	}

	#[test]
	fn read_test_what_is_done_and_undone_elsewhere_shows_by_itself() {
		let sandbox = Sandbox::new();
		let folder = with_three_actions(&sandbox);
		let mut app = TestAppContext::single();
		let (view, _session, mut cx) = UndoWindow::shown(&sandbox, &folder, &mut app);
		let cx = &mut cx;
		let commit = Action::Commit(String::from("elsewhere"), SignOff::No, Hooks::Run);
		sandbox.apply(&folder, commit).expect("made");
		let newest = "Commit \u{201c}elsewhere\u{201d}";
		UndoWindow::until(&view, cx, |this| this.titles().first() == Some(&newest));
		sandbox.apply(&folder, Action::Undo(None)).expect("undone");
		UndoWindow::until(&view, cx, |this| this.titles().len() == 3);
	}

	#[test]
	fn read_test_actions_that_cant_be_read_are_not_told_as_nothing_to_undo_and_show_once_they_can_be() {
		let sandbox = Sandbox::new();
		let folder = with_three_actions(&sandbox);
		let entries = folder.join(".git/gooey/undo");
		let set = |mode: u32| {
			fs::set_permissions(&entries, Permissions::from_mode(mode)).expect("a mode");
		};
		set(0o000);
		let mut app = TestAppContext::single();
		let (view, _session, mut cx) = UndoWindow::shown(&sandbox, &folder, &mut app);
		let cx = &mut cx;
		cx.update(|window, _| window.refresh());
		cx.run_until_parked();
		let words = "Couldn't read the undo history: permission denied";
		let is_told = cx.debug_bounds(words).is_some();
		// before anything is claimed, so that the folder of the test can be deleted
		set(0o700);
		assert!(is_told);
		UndoWindow::until(&view, cx, |this| this.titles().len() == 3);
	}

	#[test]
	fn follow_test_other_repository_in_front_takes_the_place_and_a_closed_one_is_gone() {
		let sandbox = Sandbox::new();
		let folder = with_three_actions(&sandbox);
		let other = sandbox.committed("another", &[("file", b"0\n")]);
		sandbox.apply(&other, branch("only")).expect("made");
		let mut app = TestAppContext::single();
		let (view, session, mut cx) = UndoWindow::shown(&sandbox, &folder, &mut app);
		let cx = &mut cx;
		cx.simulate_keystrokes("down right");
		let repository = sandbox.open(&other);
		let second = cx.new(|cx| Session::new(repository, cx));
		cx.update(|window, cx| Front::follow(Some(&second), window, cx));
		UndoWindow::until(&view, cx, |this| this.titles() == ["Create branch only"]);
		view.read_with(cx, |this, _| assert!(this.open.is_empty()));
		drop((session, second));
		cx.run_until_parked();
		cx.executor().advance_clock(UndoWindow::PAUSE * 2);
		cx.run_until_parked();
		view.read_with(cx, |this, _| {
			let session = this.session.as_ref().and_then(gpui::WeakEntity::upgrade);
			assert!(session.is_none());
		});
	}

	#[test]
	fn list_test_day_stays_at_the_edge_until_the_next_one_pushes_it_away() {
		let sandbox = Sandbox::new();
		let folder = with_three_actions(&sandbox);
		let mut app = TestAppContext::single();
		let (view, _session, mut cx) = UndoWindow::shown(&sandbox, &folder, &mut app);
		let cx = &mut cx;
		cx.simulate_resize(size(px(720.), px(480.)));
		let newest = view.read_with(cx, |this, _| this.past()[0].id);
		// twenty actions on one day and a hundred on the one before
		let id = |place: u64| match place {
			0..20 => newest - place,
			_ => newest - 2 * 24 * 60 * 60 * 1_000_000 - place,
		};
		view.update(cx, |this, cx| {
			this._reading = Task::ready(());
			let past = (0..120).map(|place| Past {
				id: id(place),
				began: Journal::moment(id(place)),
				title: format!("action {place}"),
				has_ended: true,
				is_readable: true,
				back: vec![Back::Words(format!("line {place}"))],
				step: None,
			});
			this.past = Some(Ok(past.collect()));
			this.arrange(cx);
		});
		let refresh = |cx: &mut VisualTestContext| {
			cx.update(|window, _| window.refresh());
			cx.run_until_parked();
		};
		refresh(cx);
		let days = [0, 20].map(|place| {
			let day = Timestamp::try_from(Journal::moment(id(place))).expect("a moment");
			let day = day.to_zoned_datetime(TimeZone::system()).date();
			&*format!("day {day}").leak()
		});
		let edge = cx.debug_bounds(days[0]).expect("the newest day").top();
		let where_at = |scrolled: f32, cx: &mut VisualTestContext| {
			view.update(cx, |this, _| {
				let list = this.scroll.0.borrow().base_handle.clone();
				list.set_offset(point(px(0.), px(-scrolled)));
			});
			refresh(cx);
			days.map(|day| {
				let place = cx.debug_bounds(day)?;
				Some(f32::from(place.top() - edge).round() as i32)
			})
		};
		let day = 21. * UndoWindow::ROW;
		assert_eq!(where_at(0., cx)[0], Some(0));
		assert_eq!(where_at(1., cx)[0], Some(0));
		assert_eq!(where_at(300., cx), [Some(0), Some(day as i32 - 300)]);
		assert_eq!(where_at(day - 28., cx), [Some(0), Some(28)]);
		assert_eq!(where_at(day - 1., cx), [Some(-27), Some(1)]);
		assert_eq!(where_at(day, cx), [None, Some(0)]);
		assert_eq!(where_at(day + 710., cx), [None, Some(0)]);
		// a click on it reaches no action below it
		let heading = cx.debug_bounds(days[1]).expect("the day");
		cx.simulate_click(heading.center(), Modifiers::none());
		view.read_with(cx, |this, _| {
			assert_eq!(this.selected, None);
			assert!(this.open.is_empty());
		});
		// and no action that the keyboard selects ends up under it
		let row = |place: u64| &*format!("action action {place}").leak();
		UndoWindow::click(cx, row(50));
		cx.simulate_keystrokes("left");
		for place in (30..50).rev() {
			cx.simulate_keystrokes("up");
			refresh(cx);
			let row = cx.debug_bounds(row(place)).expect("in sight");
			let heading = cx.debug_bounds(days[1]).expect("the day");
			assert!(row.top() >= heading.bottom(), "{place}: {row:?} {heading:?}");
		}
	}

	#[test]
	fn takes_back_test_entry_that_no_undo_can_read_is_not_offered() {
		let sandbox = Sandbox::new();
		let folder = with_three_actions(&sandbox);
		let entries = folder.join(".git/gooey/undo");
		let mut files = fs::read_dir(&entries)
			.expect("readable")
			.map(|file| file.expect("a file").path())
			.filter(|file| file.extension().is_some_and(|kind| kind == "json"))
			.collect::<Vec<_>>();
		files.sort();
		fs::write(files.last().expect("an entry"), "{").expect("damaged");
		let mut app = TestAppContext::single();
		let (view, _session, mut cx) = UndoWindow::shown(&sandbox, &folder, &mut app);
		let cx = &mut cx;
		let id = view.read_with(cx, |this, _| this.past()[0].id);
		// the undo itself neither works nor clears it away
		view.update(cx, |this, cx| this.undo_to(id, cx));
		UndoWindow::until(&view, cx, |this| this.outcome.is_some());
		view.read_with(cx, |this, _| {
			assert!(matches!(this.outcome, Some(Err(_))), "{:?}", this.outcome);
			assert_eq!(this.past()[0].id, id);
			assert_eq!(this.takes_back(0), None);
		});
	}

	#[test]
	fn turn_page_test_page_keys_go_through_a_long_list_and_stop_at_both_ends() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("long", &[("file", b"0\n")]);
		for number in 0..40 {
			sandbox.apply(&folder, branch(&format!("b{number:02}"))).expect("done");
		}
		let mut app = TestAppContext::single();
		let (_view, _session, mut cx) = UndoWindow::shown(&sandbox, &folder, &mut app);
		let cx = &mut cx;
		cx.simulate_resize(size(px(720.), px(480.)));
		let list = cx.debug_bounds("undo-list").expect("the list");
		let mut in_sight = |keys: &str| {
			cx.simulate_keystrokes(keys);
			cx.run_until_parked();
			let rows = (0..40).rev().filter(|number| {
				let row = cx.debug_bounds(format!("action Create branch b{number:02}").leak());
				row.is_some_and(|row| row.intersect(&list) == row)
			});
			rows.collect::<Vec<_>>()
		};
		let first = in_sight("");
		assert_eq!(first[0], 39);
		// the next page goes on where this one ended, and leaves out nothing between the two
		let second = in_sight("pagedown");
		assert!(second[0] < first[0] && second[0] >= first[first.len() - 1] - 1);
		assert!(second[second.len() - 1] < first[first.len() - 1]);
		assert_eq!(in_sight("pageup"), first);
		// nothing is counted beyond an end, so that the way back begins with the first key
		assert_eq!(in_sight("pageup pageup pageup"), first);
		let last = in_sight("pagedown pagedown pagedown pagedown pagedown pagedown pagedown pagedown");
		assert_eq!(last[last.len() - 1], 0);
		assert!(!in_sight("pageup").contains(&0));
	}
}
