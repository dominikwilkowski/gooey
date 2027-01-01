use {
	super::{
		Gooey,
		main_window::MainWindow,
		question::Question,
		quitting::Quitting,
		session::{Activity, Session},
	},
	crate::{
		activities::{Activities, Standing},
		git::Reach,
	},
	gpui::{
		App, Context, ElementId, Entity, InteractiveElement, IntoElement, ParentElement, RenderOnce, SharedString,
		StatefulInteractiveElement, Styled, Text, Window, div, ease_in_out, prelude::FluentBuilder, px,
	},
	gpui_component::{
		ActiveTheme, Icon, Sizable,
		button::{Button, ButtonVariants},
		h_flex,
		progress::Progress,
		scroll::ScrollableElement,
		v_flex,
	},
	gpui_kit_assets::IconName,
	std::{
		rc::Rc,
		time::{Duration, Instant},
	},
};

/// what a button of a line does
type Act = Rc<dyn Fn(&mut Window, &mut App)>;

/// one thing that goes on, or did a moment ago, whoever knows about it
#[derive(Clone)]
pub struct ActivityLine {
	/// tells it from every other line, also from one of another repository
	key: SharedString,
	icon: IconName,
	words: SharedString,
	standing: Standing,
	/// since when it runs, and nothing for what waits, is over or never takes long
	since: Option<Instant>,
	stop: Option<Act>,
	/// says why it failed
	explain: Option<Act>,
	dismiss: Option<Act>,
}

impl ActivityLine {
	/// something that runs and that nobody can call off
	pub fn running(key: &'static str, icon: IconName, words: &'static str) -> Self {
		Self {
			key: key.into(),
			icon,
			words: words.into(),
			standing: Standing::Runs,
			since: None,
			stop: None,
			explain: None,
			dismiss: None,
		}
	}

	/// what goes on in every repository that is open or was left, where all but the one here go by their names
	fn of_repositories(here: Option<&Entity<Session>>, cx: &App) -> Vec<Self> {
		let lines = Quitting::sessions(cx).flat_map(|session| {
			let is_here = here == Some(&session);
			let read = session.read(cx);
			let changes = read.activity.iter().map(|activity| Self::of(activity, &session, is_here, cx));
			let asks = read.asks_since().map(|since| {
				let asked = session.clone();
				Self {
					since: Some(since),
					stop: Some(Rc::new(move |_, cx| asked.update(cx, Session::stop_asking))),
					..Self::running("defaults", IconName::GitBranch, "Asking remotes for their default branch")
				}
				.within(&session, is_here, cx)
			});
			changes.chain(asks).collect::<Vec<_>>()
		});
		lines.collect()
	}

	/// a change of a repository, whose number only that repository tells apart
	fn of(activity: &Activity, session: &Entity<Session>, is_here: bool, cx: &App) -> Self {
		let ticket = activity.ticket;
		let icon = match activity.reach {
			Reach::Fetch | Reach::BackgroundFetch => IconName::CloudDownload,
			Reach::Pull => IconName::ArrowDownToLine,
			Reach::Push => IconName::ArrowUpFromLine,
			Reach::CheckOut => IconName::GitBranch,
			Reach::Local | Reach::Index => IconName::GitCommitHorizontal,
		};
		let standing = match &activity.result {
			None => Standing::Runs,
			Some(_) if activity.failed() => Standing::Failed,
			Some(_) => Standing::Over,
		};
		let act = |act: fn(&mut Session, u64, &mut Context<Session>)| {
			let session = session.clone();
			move |cx: &mut App| session.update(cx, |session, cx| act(session, ticket, cx))
		};
		// a sheet or a card opens by itself for what i did here, and for nothing else
		let is_unread = !is_here || activity.reach == Reach::BackgroundFetch;
		let error = activity.result.as_ref().and_then(|result| result.as_ref().err());
		let unread = error.filter(|_| is_unread && standing == Standing::Failed);
		let forget = act(Session::forget_activity);
		let explain = unread.cloned().map(|error| {
			let forget = forget.clone();
			Rc::new(move |window: &mut Window, cx: &mut App| {
				Question::show_refusal(&error, window, cx, forget.clone());
			}) as Act
		});
		let stop = act(Session::cancel_activity);
		Self {
			key: ticket.to_string().into(),
			icon,
			words: activity.summary().into(),
			standing,
			since: session.read(cx).runs_since(ticket),
			// there is nothing left to call off once it is over
			stop: (standing == Standing::Runs).then(|| Rc::new(move |_: &mut Window, cx: &mut App| stop(cx)) as Act),
			dismiss: unread.map(|_| Rc::new(move |_: &mut Window, cx: &mut App| forget(cx)) as Act),
			explain,
		}
		.within(session, is_here, cx)
	}

	/// tells a line of a repository from the ones of the others, also in words where that is not the one here
	fn within(mut self, session: &Entity<Session>, is_here: bool, cx: &App) -> Self {
		self.key = format!("{}-{}", session.entity_id(), self.key).into();
		if !is_here {
			self.words = format!("{}: {}", MainWindow::listed_name(session.read(cx), cx), self.words).into();
		}
		self
	}

	/// what goes on without a change around it, where all but what is about the repository here goes by its name
	fn of_the_app(here: Option<&Entity<Session>>, cx: &App) -> impl Iterator<Item = Self> {
		let here = here.map(|session| session.read(cx).repository.folder());
		Activities::all(cx).iter().map(move |activity| {
			let elsewhere = activity.folder.as_deref().filter(|folder| Some(*folder) != here);
			let words = match elsewhere {
				Some(folder) => format!("{}: {}", MainWindow::name_of(folder, cx), activity.words),
				None => activity.words.clone(),
			};
			let (stopped, dismissed) = (activity.key.clone(), activity.key.clone());
			let explain = activity.explain.filter(|_| activity.standing == Standing::Failed);
			Self {
				key: activity.key.clone(),
				icon: activity.icon,
				words: words.into(),
				standing: activity.standing,
				since: Some(activity.since),
				stop: activity
					.can_stop()
					.then(|| Rc::new(move |_: &mut Window, cx: &mut App| Activities::stop(&stopped, cx)) as Act),
				explain: explain.map(|explain| Rc::new(move |_: &mut Window, cx: &mut App| explain(cx)) as Act),
				// what is said in another place goes by itself
				dismiss: explain
					.map(|_| Rc::new(move |_: &mut Window, cx: &mut App| Activities::dismiss(&dismissed, cx)) as Act),
			}
		})
	}
}

/// how high a line is, on its way from one height to the next
#[derive(Clone, Copy)]
struct Slide {
	from: f32,
	to: f32,
	since: Instant,
}

impl Slide {
	const TAKES: Duration = Duration::from_millis(300);

	fn is_over(&self, now: Instant) -> bool {
		self.from == self.to || now.saturating_duration_since(self.since) >= Self::TAKES
	}

	fn at(&self, now: Instant) -> f32 {
		if self.is_over(now) {
			return self.to;
		}
		let way = now.saturating_duration_since(self.since).as_secs_f32() / Self::TAKES.as_secs_f32();
		self.from + (self.to - self.from) * ease_in_out(way)
	}

	/// goes to another height from wherever it is, also halfway through an earlier move
	fn go(&mut self, to: f32, jumps: bool, now: Instant) {
		if self.to != to {
			*self = Self { from: if jumps { to } else { self.at(now) }, to, since: now };
		}
	}
}

struct Row {
	line: ActivityLine,
	/// when it came up, and nothing for one that was there before the panel was
	came: Option<Instant>,
	/// whether nobody knows about it anymore, so that it is only here to fold away
	is_gone: bool,
	/// whether i closed it, which goes for the line that i saw and for no later one of the same name
	is_dismissed: bool,
	slide: Slide,
}

impl Row {
	/// a line of words, and the same with the bar below it
	const SMALL: f32 = 24.;
	const TALL: f32 = 32.;
	/// what is over sooner never gets a bar, which would only flicker
	const BAR_AFTER: Duration = Duration::from_millis(150);

	/// how long something runs before it says for how long, and when that begins to look wrong
	const TIMED_AFTER: Duration = Duration::from_secs(10);
	const LONG_AFTER: Duration = Duration::from_secs(120);

	/// for how long it has been running, once that is worth a word
	fn ran(&self, now: Instant) -> Option<Duration> {
		let since = self.line.since.filter(|_| self.line.standing == Standing::Runs && !self.is_gone);
		let ran = since.map(|since| now.saturating_duration_since(since));
		ran.filter(|ran| *ran >= Self::TIMED_AFTER)
	}

	fn spelled(ran: Duration) -> String {
		match (ran.as_secs() / 60, ran.as_secs() % 60) {
			(0, seconds) => format!("{seconds}s"),
			(minutes, seconds) => format!("{minutes}m {seconds}s"),
		}
	}

	fn waits_for_its_bar(&self, now: Instant) -> bool {
		let is_new = self.came.is_some_and(|came| now.saturating_duration_since(came) < Self::BAR_AFTER);
		is_new && !self.is_gone && self.line.standing == Standing::Runs
	}

	fn height(&self, is_held: bool, now: Instant) -> f32 {
		match self.line.standing {
			// one that went away while it ran is over, and would say something wrong for as long as it stayed
			Standing::Runs if self.is_gone => 0.,
			Standing::Runs if self.waits_for_its_bar(now) => Self::SMALL,
			Standing::Runs => Self::TALL,
			// one that i closed has to be seen to go, also while the pointer is still on it
			Standing::Over | Standing::Failed if self.is_gone && (self.is_dismissed || !is_held) => 0.,
			Standing::Over | Standing::Failed => Self::SMALL,
		}
	}
}

/// the lines as they are drawn, which outlast what they are about until they are folded away
#[derive(Default)]
struct Rows {
	/// the newest one first, and none ever changes places with another
	all: Vec<Row>,
	/// whether the pointer is on them, which keeps a button from moving away under a click
	is_held: bool,
	is_drawn: bool,
}

impl Rows {
	/// how many lines there is room for before the rest has to be scrolled to
	const SEEN: f32 = 5.;

	/// takes the lines as they are now, the last one that began at the end
	fn take(&mut self, lines: Vec<ActivityLine>, jumps: bool, now: Instant) {
		for row in &mut self.all {
			row.is_gone = true;
		}
		for line in lines {
			if let Some(row) = self.all.iter_mut().find(|row| row.line.key == line.key) {
				(row.line, row.is_gone, row.is_dismissed) = (line, false, false);
				continue;
			}
			let slide = Slide { from: 0., to: 0., since: now };
			let came = self.is_drawn.then_some(now);
			self.all.insert(0, Row { line, came, is_gone: false, is_dismissed: false, slide });
		}
		// what went on before the panel came on screen is no news
		let jumps = jumps || !self.is_drawn;
		for row in &mut self.all {
			row.slide.go(row.height(self.is_held, now), jumps, now);
		}
		self.all.retain(|row| !(row.is_gone && row.slide.at(now) == 0.));
		self.is_drawn = true;
	}

	fn dismiss(&mut self, key: &SharedString) {
		if let Some(row) = self.all.iter_mut().find(|row| row.line.key == *key) {
			row.is_dismissed = true;
		}
	}

	/// whether the next frame looks different from this one, whatever happens until then
	fn moves(&self, now: Instant) -> bool {
		self.all.iter().any(|row| !row.slide.is_over(now) || row.waits_for_its_bar(now))
	}

	/// how high the first few lines are, and nothing where there are no more than those
	/// one that is folded halfway only counts as half a line, so the room changes as softly as the lines do
	fn cut(&self, now: Instant) -> Option<f32> {
		let (mut room, mut height) = (Self::SEEN, 0.);
		for row in &self.all {
			let tall = row.slide.at(now);
			let share = (tall / Row::SMALL).min(1.);
			if share > room {
				return Some(height + tall * room / share);
			}
			room -= share;
			height += tall;
		}
		None
	}
}

/// the part of a sidebar that says what goes on, which is always there
#[derive(IntoElement)]
pub struct ActivityPanel {
	/// the repository on screen, whose changes need no name in front of them
	here: Option<Entity<Session>>,
	/// what only the view around it knows of
	more: Vec<ActivityLine>,
}

impl ActivityPanel {
	/// shows what goes on in the whole app, wherever it began, together with these lines
	pub fn new(here: Option<Entity<Session>>, more: impl IntoIterator<Item = ActivityLine>) -> Self {
		Self { here, more: more.into_iter().collect() }
	}

	fn button(id: &'static str, key: &SharedString, icon: IconName, name: &'static str, act: Act, cx: &App) -> Button {
		let selector = format!("{id} {key}");
		Button::new(ElementId::Name(selector.clone().into()))
			.debug_selector(move || selector)
			.icon(icon)
			.accessibility_label(name)
			.custom(Gooey::quiet(cx))
			.small()
			.on_click(move |_, window, cx| act(window, cx))
	}

	/// what it is, a bar that moves while it runs, and what can be done about it
	fn row(rows: &Entity<Rows>, row: &Row, now: Instant, cx: &App) -> impl IntoElement + use<> {
		let theme = cx.theme();
		let line = &row.line;
		let (key, height) = (&line.key, row.slide.at(now));
		let has_failed = line.standing == Standing::Failed;
		let icon = if has_failed { IconName::TriangleAlert } else { line.icon };
		// the last of the bar is seen full, while the line gets smaller around it
		let bar = (height > Row::SMALL).then(|| {
			let runs = line.standing == Standing::Runs && !row.is_gone;
			Progress::new(ElementId::Name(format!("bar {key}").into())).xsmall().loading(runs).value(100.)
		});
		let button = |id, icon, name, act: &Act| Self::button(id, key, icon, name, Rc::clone(act), cx);
		let stop = line.stop.as_ref().filter(|_| !row.is_gone);
		let stop = stop.map(|stop| button("stop", IconName::CircleX, "Stop", stop));
		let explain = line.explain.as_ref();
		let explain = explain.map(|explain| button("explain", IconName::Info, "Show why it failed", explain));
		let dismiss = line.dismiss.clone().map(|dismiss| {
			let (rows, key) = (rows.clone(), key.clone());
			let dismiss = Rc::new(move |window: &mut Window, cx: &mut App| {
				rows.update(cx, |rows, _| rows.dismiss(&key));
				dismiss(window, cx);
			});
			button("dismiss", IconName::Close, "Dismiss", &(dismiss as Act))
		});
		let time = row.ran(now).map(|ran| {
			let is_long = ran >= Row::LONG_AFTER;
			div()
				.flex_none()
				.text_xs()
				.when(is_long, |time| time.text_color(theme.warning))
				.child(Text::new(ElementId::Name(format!("time {key}").into()), Row::spelled(ran).into()))
		});
		let selector = key.to_string();
		v_flex()
			.debug_selector(move || selector)
			.flex_none()
			.h(px(height))
			.overflow_hidden()
			.opacity((height / Row::SMALL).min(1.))
			.px_4()
			.pt_1()
			.gap_1()
			.child(
				h_flex()
					.flex_none()
					.h(px(20.))
					.gap_1p5()
					.text_sm()
					.text_color(theme.muted_foreground)
					.child(Icon::new(icon).small().when(has_failed, |icon| icon.text_color(theme.warning)))
					.child(
						div()
							.flex_1()
							.truncate()
							.child(Text::new(ElementId::Name(format!("words {key}").into()), line.words.clone())),
					)
					.children(time)
					.children(stop)
					.children(explain)
					.children(dismiss),
			)
			.children(bar)
	}
}

impl RenderOnce for ActivityPanel {
	fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
		let mut lines = ActivityLine::of_repositories(self.here.as_ref(), cx);
		lines.extend(self.more);
		lines.extend(ActivityLine::of_the_app(self.here.as_ref(), cx));
		let rows = window.use_keyed_state("activity-rows", cx, |_, _| Rows::default());
		let (now, jumps) = (cx.background_executor().now(), cx.reduce_motion());
		rows.update(cx, |rows, _| rows.take(lines, jumps, now));
		let shown = rows.read(cx);
		if shown.moves(now) {
			window.request_animation_frame();
		}
		let theme = cx.theme();
		v_flex()
			.id("activity-panel")
			.debug_selector(|| String::from("activity panel"))
			.flex_none()
			.pb_3()
			.border_t_1()
			.border_color(theme.sidebar_border)
			.child(MainWindow::heading("Activity", cx))
			.child(
				v_flex()
					.debug_selector(|| String::from("activity"))
					.when_some(shown.cut(now), |list, height| list.max_h(px(height)))
					.overflow_y_scrollbar()
					.children(shown.all.iter().map(|row| Self::row(&rows, row, now, cx))),
			)
			.on_hover(move |is_held, _, cx| {
				rows.update(cx, |rows, cx| {
					rows.is_held = *is_held;
					cx.notify();
				});
			})
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{ActivityLine, ActivityPanel, Row, Rows, Slide},
		crate::{
			activities::{Activities, Standing},
			command::Subject,
			sandbox::Sandbox,
			ui::session::Session,
		},
		gpui::{
			App, AppContext, Context, Entity, IntoElement, Modifiers, ParentElement, Pixels, Render, Styled, TestAppContext,
			VisualTestContext, Window, div, point, px, size,
		},
		gpui_kit_assets::IconName,
		std::{
			cell::Cell,
			rc::Rc,
			time::{Duration, Instant},
		},
	};

	impl ActivityPanel {
		/// how high the lines get before they scroll, when all of them run
		pub fn tallest() -> Pixels {
			px(Rows::SEEN * Row::TALL)
		}

		/// time enough for every line to get its bar and its height, or to go
		pub fn settle(cx: &mut VisualTestContext) {
			for _ in 0..3 {
				cx.executor().advance_clock(Slide::TAKES);
				cx.update(|window, _| window.refresh());
				cx.run_until_parked();
			}
		}
	}

	impl ActivityLine {
		fn told(key: &'static str, standing: Standing) -> Self {
			Self { standing, ..Self::running(key, IconName::Github, "words") }
		}
	}

	/// lines on a clock of their own, which begins with the panel on screen and nothing in it
	struct Clock {
		rows: Rows,
		began: Instant,
		jumps: bool,
	}

	impl Clock {
		fn new() -> Self {
			let mut clock = Self { rows: Rows::default(), began: Instant::now(), jumps: false };
			clock.at(0, &[]);
			clock
		}

		/// draws these lines after so many milliseconds, and says how high each one is, from the top
		fn at(&mut self, milliseconds: u64, lines: &[(&'static str, Standing)]) -> Vec<(String, f32)> {
			let now = self.now(milliseconds);
			let lines = lines.iter().map(|(key, standing)| ActivityLine::told(key, *standing));
			self.rows.take(lines.collect(), self.jumps, now);
			let rows = self.rows.all.iter();
			rows.map(|row| (row.line.key.to_string(), row.slide.at(now))).collect()
		}

		fn now(&self, milliseconds: u64) -> Instant {
			self.began + Duration::from_millis(milliseconds)
		}

		/// the height of the only line
		fn height(&mut self, milliseconds: u64, lines: &[(&'static str, Standing)]) -> f32 {
			let rows = self.at(milliseconds, lines);
			let [(_, height)] = &rows[..] else {
				panic!("no single line: {rows:?}");
			};
			*height
		}
	}

	#[test]
	fn take_test_line_gets_a_bar_if_it_lasts_then_gets_smaller_and_folds_away() {
		let mut clock = Clock::new();
		let (runs, over) = ([("a", Standing::Runs)], [("a", Standing::Over)]);
		assert_eq!(clock.height(0, &runs), 0.);
		let opening = clock.height(100, &runs);
		assert!(opening > 0. && opening < Row::SMALL, "{opening}");
		clock.height(150, &runs);
		assert_eq!(clock.height(450, &runs), Row::TALL);
		assert!(!clock.rows.moves(clock.now(450)));
		assert_eq!(clock.height(1000, &over), Row::TALL);
		let shrinking = clock.height(1150, &over);
		assert!(shrinking > Row::SMALL && shrinking < Row::TALL, "{shrinking}");
		assert_eq!(clock.height(1300, &over), Row::SMALL);
		assert_eq!(clock.height(6000, &[]), Row::SMALL);
		let folding = clock.height(6150, &[]);
		assert!(folding > 0. && folding < Row::SMALL, "{folding}");
		assert!(clock.at(6300, &[]).is_empty());
		assert!(!clock.rows.moves(clock.now(6300)));
	}

	#[test]
	fn ran_test_time_is_told_after_ten_seconds_and_only_of_what_runs() {
		let mut clock = Clock::new();
		let line = |standing| ActivityLine { since: Some(clock.began), ..ActivityLine::told("a", standing) };
		let (runs, over) = (line(Standing::Runs), line(Standing::Over));
		clock.rows.take(vec![runs], true, clock.now(0));
		let ran = |clock: &Clock, seconds: u64| clock.rows.all[0].ran(clock.now(seconds * 1000)).map(Row::spelled);
		assert_eq!(ran(&clock, 9), None);
		assert_eq!(ran(&clock, 10).as_deref(), Some("10s"));
		assert_eq!(ran(&clock, 59).as_deref(), Some("59s"));
		assert_eq!(ran(&clock, 60).as_deref(), Some("1m 0s"));
		assert_eq!(ran(&clock, 3725).as_deref(), Some("62m 5s"));
		clock.rows.take(vec![over], true, clock.now(70_000));
		assert_eq!(ran(&clock, 70), None);
		// what waits for its turn has not run for any time
		clock.rows.take(vec![ActivityLine::told("a", Standing::Runs)], true, clock.now(70_000));
		assert_eq!(ran(&clock, 70), None);
	}

	#[test]
	fn take_test_what_is_over_at_once_never_gets_a_bar() {
		let mut clock = Clock::new();
		clock.at(0, &[("a", Standing::Runs)]);
		for milliseconds in [50, 150, 300, 450, 900] {
			let height = clock.height(milliseconds, &[("a", Standing::Over)]);
			assert!(height <= Row::SMALL, "{height} after {milliseconds}");
		}
	}

	#[test]
	fn take_test_newest_line_is_on_top_and_none_changes_its_place_when_another_is_over() {
		let mut clock = Clock::new();
		let (runs, over) = (Standing::Runs, Standing::Over);
		let names = |rows: Vec<(String, f32)>| rows.into_iter().map(|(key, _)| key).collect::<Vec<_>>();
		assert_eq!(names(clock.at(0, &[("a", runs), ("b", runs)])), ["b", "a"]);
		assert_eq!(names(clock.at(500, &[("a", over), ("b", runs), ("c", runs)])), ["c", "b", "a"]);
		// one that folds away is still between the others
		assert_eq!(names(clock.at(600, &[("a", over), ("c", runs)])), ["c", "b", "a"]);
		assert_eq!(names(clock.at(1000, &[("a", over), ("c", runs)])), ["c", "a"]);
	}

	#[test]
	fn take_test_nothing_slides_that_was_there_before_the_panel_or_where_i_want_no_motion() {
		let mut rows = Rows::default();
		let now = Instant::now();
		rows.take(vec![ActivityLine::told("a", Standing::Runs)], false, now);
		assert_eq!(rows.all[0].slide.at(now), Row::TALL);
		let mut clock = Clock { jumps: true, ..Clock::new() };
		assert_eq!(clock.height(0, &[("a", Standing::Runs)]), Row::SMALL);
		// without a frame at the right moment there would never be a bar
		assert!(clock.rows.moves(clock.now(100)));
		assert_eq!(clock.height(150, &[("a", Standing::Runs)]), Row::TALL);
		assert_eq!(clock.height(200, &[("a", Standing::Over)]), Row::SMALL);
		assert!(clock.at(300, &[]).is_empty());
	}

	#[test]
	fn take_test_line_that_is_over_waits_for_the_pointer_to_leave_and_one_that_ran_does_not() {
		let mut clock = Clock::new();
		let lines = [("over", Standing::Over), ("ran", Standing::Runs)];
		clock.at(0, &lines);
		clock.at(500, &lines);
		clock.rows.is_held = true;
		clock.at(1000, &[]);
		let left = clock.at(9000, &[]);
		assert_eq!(left, [(String::from("over"), Row::SMALL)]);
		clock.rows.is_held = false;
		clock.at(9100, &[]);
		assert!(clock.at(9400, &[]).is_empty());
	}

	#[test]
	fn dismiss_test_line_that_i_closed_goes_under_the_pointer_and_the_next_one_of_its_name_waits_again() {
		let mut clock = Clock::new();
		let failed = [("mine", Standing::Failed), ("other", Standing::Failed)];
		clock.at(0, &failed);
		clock.at(500, &failed);
		clock.rows.is_held = true;
		clock.rows.dismiss(&"mine".into());
		// the other one goes by itself at the same time
		clock.at(1000, &[]);
		assert_eq!(clock.at(1300, &[]), [(String::from("other"), Row::SMALL)]);
		clock.rows.dismiss(&"other".into());
		// it failed once more before it was drawn without a line
		clock.at(2000, &failed[1..]);
		clock.at(3000, &[]);
		assert_eq!(clock.at(9000, &[]), [(String::from("other"), Row::SMALL)]);
	}

	#[test]
	fn cut_test_there_is_room_for_five_lines_however_high_they_are() {
		let mut clock = Clock::new();
		let keys = ["a", "b", "c", "d", "e", "f"];
		let five = keys[..5].iter().map(|key| (*key, Standing::Runs)).collect::<Vec<_>>();
		clock.at(0, &five);
		clock.at(500, &five);
		clock.at(1000, &five);
		assert_eq!(clock.rows.cut(clock.now(1000)), None);
		let six = keys.map(|key| (key, Standing::Runs));
		clock.at(1000, &six);
		// the sixth only takes as much room from the last one as it has itself
		clock.at(1100, &six);
		let halfway = clock.rows.cut(clock.now(1100)).expect("more than five");
		assert!(halfway > 4. * Row::TALL && halfway < 5. * Row::TALL, "{halfway}");
		clock.at(1300, &six);
		clock.at(2000, &six);
		assert_eq!(clock.rows.cut(clock.now(2000)), Some(5. * Row::TALL));
		clock.at(3000, &keys.map(|key| (key, Standing::Over)));
		assert_eq!(clock.rows.cut(clock.now(3300)), Some(5. * Row::SMALL));
	}

	#[test]
	fn of_the_app_test_what_is_read_in_a_repository_goes_by_its_name_where_that_is_not_the_one_here() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("here", &[("file", b"1\n")]);
		let repository = sandbox.open(&folder);
		let mut cx = TestAppContext::single();
		let session = cx.update(|cx| cx.new(|cx| Session::new(repository, cx)));
		let elsewhere = sandbox.root().join("elsewhere");
		let subjects = [Subject::Repository(folder.clone()), Subject::Details(elsewhere), Subject::Settings];
		for (number, subject) in subjects.into_iter().enumerate() {
			Activities::hears(&mut cx, number as u64, Some((subject, "git log")));
			// what begins at the very same moment has no order
			Activities::words_after(&mut cx, 1);
		}
		Activities::words_after(&mut cx, 500);
		let words = |here: Option<&Entity<Session>>, cx: &App| {
			let lines = ActivityLine::of_the_app(here, cx);
			lines.map(|line| line.words.to_string()).collect::<Vec<_>>()
		};
		let details = "elsewhere: Getting details about the commit";
		cx.update(|cx| {
			assert_eq!(words(Some(&session), cx), ["Running git log", details, "Running git log"]);
			assert_eq!(words(None, cx), ["here: Running git log", details, "Running git log"]);
		});
	}

	/// a sidebar with nothing but the panel at its lower edge
	struct Side(Vec<ActivityLine>);

	impl Render for Side {
		fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
			let panel = ActivityPanel::new(None, self.0.clone());
			div().size_full().flex().flex_col().justify_end().child(panel)
		}
	}

	#[test]
	fn row_test_click_that_closes_a_failure_folds_it_away_while_the_pointer_stays() {
		let mut app = TestAppContext::single();
		app.update(gpui_component::init);
		let (side, cx) = app.add_window_view(|_, _| Side(Vec::new()));
		cx.simulate_resize(size(px(280.), px(400.)));
		let shown = side.clone();
		let dismiss = move |_: &mut Window, cx: &mut App| {
			shown.update(cx, |side, cx| {
				side.0.clear();
				cx.notify();
			})
		};
		let line = ActivityLine { dismiss: Some(Rc::new(dismiss)), ..ActivityLine::told("a", Standing::Failed) };
		side.update(cx, |side, cx| {
			side.0 = vec![line];
			cx.notify();
		});
		ActivityPanel::settle(cx);
		let button = cx.debug_bounds("dismiss a").expect("a button").center();
		cx.simulate_mouse_move(button, None, Modifiers::none());
		cx.simulate_click(button, Modifiers::none());
		ActivityPanel::settle(cx);
		assert!(cx.debug_bounds("a").is_none());
	}

	#[test]
	fn render_test_panel_is_there_with_nothing_in_it_and_keeps_a_line_that_the_pointer_is_on() {
		let mut app = TestAppContext::single();
		app.update(gpui_component::init);
		let (side, cx) = app.add_window_view(|_, _| Side(Vec::new()));
		cx.simulate_resize(size(px(280.), px(400.)));
		cx.run_until_parked();
		let empty = cx.debug_bounds("activity panel").expect("a panel").size.height;
		assert!(empty > px(0.));
		let is_stopped = Rc::new(Cell::new(false));
		let stop = Rc::clone(&is_stopped);
		let line =
			ActivityLine { stop: Some(Rc::new(move |_, _| stop.set(true))), ..ActivityLine::told("a", Standing::Runs) };
		let show = |lines: Vec<ActivityLine>, cx: &mut VisualTestContext| {
			side.update(cx, |side, cx| {
				side.0 = lines;
				cx.notify();
			});
			ActivityPanel::settle(cx);
		};
		show(vec![line], cx);
		assert_eq!(cx.debug_bounds("a").expect("a line").size.height, px(Row::TALL));
		assert_eq!(cx.debug_bounds("activity panel").expect("a panel").size.height, empty + px(Row::TALL));
		let button = cx.debug_bounds("stop a").expect("a button").center();
		cx.simulate_mouse_move(button, None, Modifiers::none());
		cx.simulate_click(button, Modifiers::none());
		assert!(is_stopped.get());
		// the pointer is still on the line
		show(vec![ActivityLine::told("a", Standing::Over)], cx);
		assert!(cx.debug_bounds("stop a").is_none());
		show(Vec::new(), cx);
		assert_eq!(cx.debug_bounds("a").expect("a line").size.height, px(Row::SMALL));
		cx.simulate_mouse_move(point(px(10.), px(10.)), None, Modifiers::none());
		ActivityPanel::settle(cx);
		assert!(cx.debug_bounds("a").is_none());
		assert_eq!(cx.debug_bounds("activity panel").expect("a panel").size.height, empty);
	}
}
