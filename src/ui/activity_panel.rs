use {
	super::{
		Gooey,
		main_window::MainWindow,
		session::{Activity, Reach},
	},
	crate::{
		activities::{Activities, Standing},
		git::GitError,
	},
	gpui::{
		App, ElementId, EntityId, InteractiveElement, IntoElement, ParentElement, RenderOnce, SharedString,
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
type Act = Rc<dyn Fn(&mut App)>;

/// one thing that goes on, or did a moment ago, whoever knows about it
#[derive(Clone)]
pub struct ActivityLine {
	/// tells it from every other line, also from one of another repository
	key: SharedString,
	icon: IconName,
	words: SharedString,
	standing: Standing,
	stop: Option<Act>,
	/// the button that says why it failed, with its name
	explain: Option<(&'static str, Act)>,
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
			stop: None,
			explain: None,
			dismiss: None,
		}
	}

	/// a change that somebody keeps a list of, whose numbers only that list tells apart
	pub fn of(
		activity: &Activity,
		owner: EntityId,
		stop: impl Fn(&mut App) + 'static,
		explain: impl Fn(GitError, &mut App) + 'static,
	) -> Self {
		let icon = match activity.reach {
			Reach::Fetch | Reach::BackgroundFetch | Reach::Clone => IconName::CloudDownload,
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
		// nothing opens by itself for a failure in the background, so what git said is behind a button
		let unread = match (&activity.result, activity.reach) {
			(Some(Err(error)), Reach::BackgroundFetch) => Some(error.clone()),
			_ => None,
		};
		let explain = unread.map(|error| {
			let explain: Act = Rc::new(move |cx| explain(error.clone(), cx));
			("Show why the fetch failed", explain)
		});
		Self {
			key: format!("{owner}-{}", activity.ticket).into(),
			icon,
			words: activity.summary().into(),
			standing,
			// there is nothing left to call off once it is over
			stop: (standing == Standing::Runs).then(|| Rc::new(stop) as Act),
			explain,
			dismiss: None,
		}
	}

	/// what goes on without a repository around it
	fn of_the_app(cx: &App) -> impl Iterator<Item = Self> {
		Activities::all(cx).iter().map(|activity| {
			let (key, explain) = (activity.key, activity.explain);
			let has_failed = activity.standing == Standing::Failed;
			Self {
				key: key.into(),
				icon: activity.icon,
				words: activity.words.clone().into(),
				standing: activity.standing,
				stop: (activity.standing == Standing::Runs)
					.then(|| Rc::new(move |cx: &mut App| Activities::stop(key, cx)) as Act),
				explain: has_failed.then(|| ("Show why it failed", Rc::new(explain) as Act)),
				dismiss: has_failed.then(|| Rc::new(move |cx: &mut App| Activities::dismiss(key, cx)) as Act),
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
	slide: Slide,
}

impl Row {
	/// a line of words, and the same with the bar below it
	const SMALL: f32 = 24.;
	const TALL: f32 = 32.;
	/// what is over sooner never gets a bar, which would only flicker
	const BAR_AFTER: Duration = Duration::from_millis(150);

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
			Standing::Over | Standing::Failed if self.is_gone && !is_held => 0.,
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
				(row.line, row.is_gone) = (line, false);
				continue;
			}
			let slide = Slide { from: 0., to: 0., since: now };
			self.all.insert(0, Row { line, came: self.is_drawn.then_some(now), is_gone: false, slide });
		}
		// what went on before the panel came on screen is no news
		let jumps = jumps || !self.is_drawn;
		for row in &mut self.all {
			row.slide.go(row.height(self.is_held, now), jumps, now);
		}
		self.all.retain(|row| !(row.is_gone && row.slide.at(now) == 0.));
		self.is_drawn = true;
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
	lines: Vec<ActivityLine>,
}

impl ActivityPanel {
	/// shows these lines, the last one that began at the end, together with what goes on in the whole app
	pub fn new(lines: Vec<ActivityLine>) -> Self {
		Self { lines }
	}

	fn button(id: &'static str, key: &SharedString, icon: IconName, name: &'static str, act: Act, cx: &App) -> Button {
		let selector = format!("{id} {key}");
		Button::new(ElementId::Name(selector.clone().into()))
			.debug_selector(move || selector)
			.icon(icon)
			.accessibility_label(name)
			.custom(Gooey::quiet(cx))
			.small()
			.on_click(move |_, _, cx| act(cx))
	}

	/// what it is, a bar that moves while it runs, and what can be done about it
	fn row(row: &Row, now: Instant, cx: &App) -> impl IntoElement + use<> {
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
		let explain = line.explain.as_ref().map(|(name, explain)| button("explain", IconName::Info, *name, explain));
		let dismiss = line.dismiss.as_ref().map(|dismiss| button("dismiss", IconName::Close, "Dismiss", dismiss));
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
					.children(stop)
					.children(explain)
					.children(dismiss),
			)
			.children(bar)
	}
}

impl RenderOnce for ActivityPanel {
	fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
		let mut lines = self.lines;
		lines.extend(ActivityLine::of_the_app(cx));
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
					.children(shown.all.iter().map(|row| Self::row(row, now, cx))),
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
		crate::activities::Standing,
		gpui::{
			Context, IntoElement, Modifiers, ParentElement, Pixels, Render, Styled, TestAppContext, VisualTestContext,
			Window, div, point, px, size,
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

	/// a sidebar with nothing but the panel at its lower edge
	struct Side(Vec<ActivityLine>);

	impl Render for Side {
		fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
			let panel = ActivityPanel::new(self.0.clone());
			div().size_full().flex().flex_col().justify_end().child(panel)
		}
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
		let line = ActivityLine { stop: Some(Rc::new(move |_| stop.set(true))), ..ActivityLine::told("a", Standing::Runs) };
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
