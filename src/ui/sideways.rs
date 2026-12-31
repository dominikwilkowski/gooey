use {
	super::rubber_band::RubberBand,
	gpui::{
		Bounds, Div, HitboxBehavior, IntoElement, OngoingScroll, ParentElement, Pixels, Point, ScrollEvent, Size, Styled,
		TextLayout, TouchPhase, canvas, div, point, px, size,
	},
	gpui_component::{
		ElementExt,
		scroll::{ScrollableElement, ScrollbarHandle},
	},
	std::{cell::RefCell, mem, ops::Range, rc::Rc},
};

/// how far the lines of a pane are moved to the left, and how far they can be
#[derive(Default)]
struct Moved {
	by: Pixels,
	/// the widest line that was drawn, because the ones that nobody has seen yet were never measured
	widest: Pixels,
	/// the same while a frame is drawn, which only counts once all of its lines are in it
	measured: Pixels,
	/// the part of the pane that the text has for itself
	room: Bounds<Pixels>,
	/// a part of a line that has to come into sight once that line is drawn
	wanted: Option<(usize, Range<usize>)>,
	/// whether the lines of this frame were laid out before it was known where they belong
	is_late: bool,
	gesture: OngoingScroll,
	/// whether the last move of the wheel was one to the side
	is_sideways: bool,
	band: RubberBand,
	/// how far the band is out in this frame
	stretched: Pixels,
}

impl Moved {
	fn most(&self) -> Pixels {
		(self.widest - self.room.size.width).max(px(0.))
	}

	fn to(&mut self, by: Pixels) {
		self.by = by.clamp(px(0.), self.most());
	}

	/// moves the text as far as there is room, and says how much of the way that was
	fn swipe(&mut self, across: f32) -> f32 {
		let (before, wanted) = (self.by, self.by - px(across));
		self.to(wanted);
		match self.by == wanted {
			true => across,
			false => (before - self.by).as_f32(),
		}
	}
}

/// the sideways scrolling of lines that are too long for their pane, in which only the text moves and all of it
/// together, so that the numbers and buttons beside it stay in sight
#[derive(Clone, Default)]
pub(super) struct Sideways(Rc<RefCell<Moved>>);

impl Sideways {
	/// what the scrollbar for up and down covers at the right edge, which the end of a line has to come out of
	const EDGE: Pixels = px(16.);

	/// where the text begins, counted from where it has its room
	fn left(&self) -> Pixels {
		let moved = self.0.borrow();
		moved.stretched - moved.by
	}

	/// the part of a row that has its text, given as the text, how that is laid out and which row it is
	pub fn text(&self, row: usize, layout: &TextLayout, text: Div) -> Div {
		let (moved, layout) = (self.0.clone(), layout.clone());
		let text = text.relative().left(self.left()).whitespace_nowrap();
		div().flex_1().min_w_0().overflow_hidden().child(text).on_prepaint(move |place, _, _| {
			let lines = layout.line_layouts();
			let Some(line) = lines.first().map(|line| &line.unwrapped_layout) else {
				return;
			};
			let moved = &mut *moved.borrow_mut();
			moved.measured = moved.measured.max(line.width);
			moved.room.origin.x = place.left();
			moved.room.size.width = (place.size.width - Self::EDGE).max(px(0.));
			if let Some((_, part)) = moved.wanted.take_if(|(wanted, _)| *wanted == row) {
				let (start, end) = (line.x_for_index(part.start), line.x_for_index(part.end));
				let room = moved.room.size.width;
				if start < moved.by || end > moved.by + room {
					// the start of the line stays in sight where it can, and else there is something to read before the part
					moved.by = if end <= room { px(0.) } else { start - room / 3. };
					moved.is_late = true;
				}
			}
		})
	}

	/// lets a pane scroll sideways, given without what is in it and with that, which has such rows
	pub fn pane<Pane: ScrollableElement + ParentElement>(&self, pane: Pane, rows: impl IntoElement) -> Pane {
		let pane = pane.child(self.wheel().absolute().inset_0()).child(rows);
		pane.child(self.end_of_frame().absolute().inset_0()).horizontal_scrollbar(self)
	}

	/// hears of the wheel, and stands before the rows because the bounce of a list keeps to itself where a swipe
	/// begins and ends
	fn wheel(&self) -> impl IntoElement + Styled + use<> {
		let (drawn, scrolled) = (self.0.clone(), self.0.clone());
		canvas(
			move |pane, window, cx| {
				let moved = &mut *drawn.borrow_mut();
				let now = cx.background_executor().now();
				let goes_on = moved.band.returns(now);
				let before = moved.stretched;
				moved.stretched = px(moved.band.offset(now));
				if goes_on || moved.stretched != before {
					window.request_animation_frame();
				}
				window.insert_hitbox(pane, HitboxBehavior::Normal)
			},
			move |_, hitbox, window, _| {
				let (view, line_height) = (window.current_view(), window.line_height());
				window.on_mouse_event(move |event: &ScrollEvent, phase, window, cx| {
					if !phase.capture() {
						return;
					}
					let moved = &mut *scrolled.borrow_mut();
					moved.is_sideways = false;
					let is_end = matches!(event.touch_phase, TouchPhase::Ended | TouchPhase::Cancelled);
					let is_here = hitbox.should_handle_scroll(window);
					// a finger that is lifted elsewhere lets go all the same
					if !is_here && !is_end {
						return;
					}
					let whole = event.delta.pixel_delta(line_height);
					let mut delta = whole;
					moved.gesture.filter(&mut delta, event.touch_phase);
					moved.is_sideways = is_here && delta.x.abs() > delta.y.abs();
					let across = if moved.is_sideways { delta.x.as_f32() } else { 0. };
					let is_other_way = across == 0. && whole != Point::default();
					if is_other_way && event.touch_phase == TouchPhase::Moved {
						return;
					}
					if moved.most() == px(0.) || !event.delta.precise() || cx.reduce_motion() {
						moved.band = RubberBand::default();
						moved.swipe(across);
					} else {
						let mut band = mem::take(&mut moved.band);
						let now = cx.background_executor().now();
						band.swipe(across, event.touch_phase, now, |across| moved.swipe(across));
						moved.band = band;
					}
					cx.notify(view);
				});
			},
		)
	}

	/// stands behind the rows, so that all of them were measured before
	fn end_of_frame(&self) -> impl IntoElement + Styled + use<> {
		let (drawn, scrolled) = (self.0.clone(), self.0.clone());
		canvas(
			move |pane, window, cx| {
				let moved = &mut *drawn.borrow_mut();
				(moved.room.origin.y, moved.room.size.height) = (pane.top(), pane.size.height);
				moved.widest = moved.measured;
				let before = moved.by;
				moved.to(before);
				if moved.most() == px(0.) {
					moved.band = RubberBand::default();
					moved.is_late |= moved.stretched != px(0.);
				}
				if moved.is_late || moved.by != before {
					moved.is_late = false;
					let view = window.current_view();
					// a view that changes while it is drawn is not drawn again for it
					cx.defer(move |cx| cx.notify(view));
				}
			},
			move |_, _, window, _| {
				// a list that only goes up and down would take a swipe to the side for one of its own
				window.on_mouse_event(move |_: &ScrollEvent, phase, _, cx| {
					if phase.bubble() && scrolled.borrow().is_sideways {
						cx.stop_propagation();
					}
				});
			},
		)
	}

	/// brings a part of a row into sight, once that row is drawn
	pub fn reveal(&self, row: usize, part: Range<usize>) {
		self.0.borrow_mut().wanted = Some((row, part));
	}

	/// measures anew, because the lines are others now, which leaves the text where it is if they are as wide
	pub fn forget(&self) {
		let moved = &mut *self.0.borrow_mut();
		(moved.measured, moved.wanted) = (px(0.), None);
	}
}

impl ScrollbarHandle for Sideways {
	fn viewport_bounds(&self) -> Bounds<Pixels> {
		self.0.borrow().room
	}

	fn offset(&self) -> Point<Pixels> {
		point(-self.0.borrow().by, px(0.))
	}

	fn set_offset(&self, offset: Point<Pixels>) {
		let moved = &mut *self.0.borrow_mut();
		moved.band = RubberBand::default();
		moved.to(-offset.x);
	}

	fn content_size(&self) -> Size<Pixels> {
		let moved = self.0.borrow();
		size(moved.widest, moved.room.size.height)
	}
}

#[cfg(test)]
mod tests {
	use {
		super::Sideways,
		gpui::{
			Bounds, Context, Entity, IntoElement, ParentElement, Pixels, Render, ScrollDelta, ScrollEvent, Styled,
			StyledText, TestAppContext, TouchPhase, VisualTestContext, Window, div, point, prelude::*, px, size,
		},
		gpui_component::{h_flex, scroll::ScrollbarHandle, v_flex},
		std::time::Duration,
	};

	/// lines with a number each, in a window that is 250 points wide, of which the numbers have 50
	struct Lines {
		sideways: Sideways,
		texts: Vec<String>,
	}

	impl Render for Lines {
		fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
			let rows = self.texts.iter().enumerate().map(|(row, text)| {
				let words = StyledText::new(text.clone());
				let layout = words.layout().clone();
				let text = div().debug_selector(|| format!("text {row}")).child(words);
				h_flex()
					.w_full()
					.child(div().debug_selector(|| format!("number {row}")).flex_none().w(px(50.)).child("1"))
					.child(self.sideways.text(row, &layout, text))
			});
			self.sideways.pane(div().relative().size_full(), v_flex().children(rows))
		}
	}

	impl Lines {
		fn in_window<'app>(texts: &[&str], app: &'app mut TestAppContext) -> (Entity<Self>, &'app mut VisualTestContext) {
			app.update(gpui_component::init);
			let texts = texts.iter().map(|text| String::from(*text)).collect();
			let (view, cx) = app.add_window_view(|_, _| Self { sideways: Sideways::default(), texts });
			cx.simulate_resize(size(px(250.), px(200.)));
			cx.run_until_parked();
			(view, cx)
		}

		/// what a mouse with a smooth wheel does, which stops at both ends
		fn swipe(across: f32, down: f32, cx: &mut VisualTestContext) {
			Self::touch(across, down, TouchPhase::Moved, cx);
		}

		fn touch(across: f32, down: f32, touch_phase: TouchPhase, cx: &mut VisualTestContext) {
			cx.simulate_event(ScrollEvent {
				position: point(px(100.), px(100.)),
				delta: ScrollDelta::Pixels(point(px(across), px(down))),
				touch_phase,
				..ScrollEvent::default()
			});
			Self::draw(cx);
		}

		/// twice, because these rows are made before the frame knows how far the band is out
		fn draw(cx: &mut VisualTestContext) {
			for _ in 0..2 {
				cx.update(|window, _| window.refresh());
				cx.run_until_parked();
			}
		}

		fn place(selector: &'static str, cx: &mut VisualTestContext) -> Bounds<Pixels> {
			cx.debug_bounds(selector).expect("it is drawn")
		}

		/// whether two places are the same, as far as whole pixels can say that
		fn is_same(place: Pixels, other: Pixels) -> bool {
			(place - other).abs() <= px(1.)
		}

		/// how far the text can be moved
		fn most(view: &Entity<Self>, cx: &VisualTestContext) -> Pixels {
			view.read_with(cx, |view, _| view.sideways.content_size().width - view.sideways.viewport_bounds().size.width)
		}
	}

	#[test]
	fn pane_test_swipe_moves_the_text_of_all_lines_up_to_the_end_of_the_longest_and_no_number() {
		let mut app = TestAppContext::single();
		let long = "long ".repeat(100);
		let (view, cx) = Lines::in_window(&["short", &long], &mut app);
		let most = Lines::most(&view, cx);
		assert!(most > px(100.));
		// what the scrollbar for up and down covers is no room for text
		let room = view.read_with(cx, |view, _| view.sideways.viewport_bounds());
		assert_eq!((room.left(), room.right()), (px(50.), px(250.) - Sideways::EDGE));
		assert_eq!((room.top(), room.bottom()), (px(0.), px(200.)));
		let swipes = [
			(-60., 0., px(60.)),
			// a swipe that goes up or down has a little of the other way in it
			(-5., -40., px(60.)),
			(-100_000., 0., most),
			(20., 3., most - px(20.)),
			(100_000., 0., px(0.)),
		];
		for (across, down, moved) in swipes {
			Lines::swipe(across, down, cx);
			for (text, number) in [("text 0", "number 0"), ("text 1", "number 1")] {
				let left = Lines::place(text, cx).left();
				assert!(Lines::is_same(left, px(50.) - moved), "{across} {down} {text}: {left:?}");
				assert_eq!(Lines::place(number, cx).left(), px(0.), "{across} {down} {number}");
			}
		}
	}

	#[test]
	fn pane_test_both_ends_give_way_to_a_trackpad_and_come_back() {
		let mut app = TestAppContext::single();
		let long = "long ".repeat(100);
		let (view, cx) = Lines::in_window(&["short", &long], &mut app);
		let most = Lines::most(&view, cx);
		for (pull, end) in [(200., px(0.)), (-100_000., -most)] {
			Lines::touch(0., 0., TouchPhase::Started, cx);
			Lines::touch(pull, 0., TouchPhase::Moved, cx);
			let out = Lines::place("text 1", cx).left() - px(50.) - end;
			assert!(out.as_f32() * pull > 0. && out.abs() > px(5.) && out.abs() < px(40.), "{pull}: {out:?}");
			assert_eq!(Lines::place("number 1", cx).left(), px(0.));
			Lines::touch(0., 0., TouchPhase::Ended, cx);
			cx.executor().advance_clock(Duration::from_secs(2));
			Lines::draw(cx);
			let left = Lines::place("text 1", cx).left();
			assert!(Lines::is_same(left, px(50.) + end), "{pull}: {left:?}");
		}
	}

	#[test]
	fn pane_test_lines_that_fit_do_not_move_and_need_no_scrollbar() {
		let mut app = TestAppContext::single();
		let (view, cx) = Lines::in_window(&["short", ""], &mut app);
		assert!(Lines::most(&view, cx) <= px(0.));
		Lines::swipe(-60., 0., cx);
		assert_eq!(Lines::place("text 0", cx).left(), px(50.));
		// not even as far as a trackpad pulls an end
		Lines::touch(0., 0., TouchPhase::Started, cx);
		Lines::touch(-60., 0., TouchPhase::Moved, cx);
		assert_eq!(Lines::place("text 0", cx).left(), px(50.));
	}

	#[test]
	fn forget_test_text_stays_where_it_is_until_the_new_lines_are_too_short_for_that() {
		let mut app = TestAppContext::single();
		let long = "long ".repeat(100);
		let (view, cx) = Lines::in_window(&["short", &long], &mut app);
		Lines::swipe(-60., 0., cx);
		for (second, left) in [(format!("{long}er"), px(-10.)), (String::from("short"), px(50.))] {
			view.update(cx, |view, cx| {
				view.texts[1] = second;
				view.sideways.forget();
				cx.notify();
			});
			cx.run_until_parked();
			assert!(Lines::is_same(Lines::place("text 1", cx).left(), left), "{left:?}");
		}
	}

	#[test]
	fn pane_test_wider_window_leaves_no_empty_place_behind_the_longest_line() {
		let mut app = TestAppContext::single();
		let (view, cx) = Lines::in_window(&[&"long ".repeat(100)], &mut app);
		Lines::swipe(-100_000., 0., cx);
		let most = Lines::most(&view, cx);
		cx.simulate_resize(size(px(300.), px(200.)));
		cx.run_until_parked();
		assert!(Lines::is_same(Lines::most(&view, cx), most - px(50.)));
		assert!(Lines::is_same(Lines::place("text 0", cx).left(), px(100.) - most));
	}

	#[test]
	fn reveal_test_only_a_part_that_is_out_of_sight_moves_the_text() {
		let mut app = TestAppContext::single();
		let long = "long ".repeat(100);
		let (view, cx) = Lines::in_window(&["short", &long], &mut app);
		let mut reveal = |row, part| {
			view.update(cx, |view, cx| {
				view.sideways.reveal(row, part);
				cx.notify();
			});
			cx.run_until_parked();
			let (moved, room) = view.read_with(cx, |view, _| {
				let sideways = &view.sideways;
				(-sideways.offset().x, sideways.viewport_bounds().size.width)
			});
			let left = Lines::place("text 1", cx).left();
			assert!(Lines::is_same(left, px(50.) - moved), "{left:?} {moved:?}");
			(moved, room)
		};
		assert_eq!(reveal(1, 0..4).0, px(0.));
		let (far, room) = reveal(1, 300..304);
		assert!(far > room, "{far:?}");
		// the next one is in sight already
		assert_eq!(reveal(1, 305..309).0, far);
		// a row that isn't drawn moves nothing
		assert_eq!(reveal(7, 0..4).0, far);
		// the start of a line shows from its first letter on
		assert_eq!(reveal(0, 1..3).0, px(0.));
	}
}
