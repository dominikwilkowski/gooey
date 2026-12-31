use {
	gpui::{SpringConfig, SpringState, TouchPhase},
	gpui_base::ScrollBounceMotion,
	std::{
		f32::consts::{E, TAU},
		time::{Duration, Instant},
	},
};

/// where the end of what is scrolled is, beside its own place
#[derive(Clone, Copy, Debug, Default, PartialEq)]
enum Edge {
	#[default]
	Still,
	/// fingers are on the trackpad and went on for this long past the end, which can be nothing
	Held { pulled: f32, has_moved: bool },
	/// nobody holds it, and it is on its way back, or out first where it was hit with some speed
	Returning { from: SpringState, since: Instant },
}

/// the soft end of what is scrolled sideways, which gives way and comes back
/// `ScrollBounce` does the same for up and down and nothing else, so its motion is used here and only what it
/// keeps to itself is written anew
#[derive(Debug, Default)]
pub(super) struct RubberBand {
	edge: Edge,
	/// what was swiped just now, from which its speed is known
	swiped: Vec<(Instant, f32)>,
	/// whether the fingers let go before the end, so that the swing they left can still run into it, once
	has_swing: bool,
}

impl RubberBand {
	/// how much of the speed the end takes over that something runs into it with, as `ScrollBounce` has it
	const CARRIED: f32 = 0.31;
	const SPAN: Duration = Duration::from_millis(50);
	const FRAME: f32 = 1. / 60.;
	/// less than this is no part of a swipe that was left over but one that got lost in the numbers
	const ROUNDING: f32 = 0.01;
	/// what nobody sees of the way back
	const UNSEEN: f32 = 0.1;

	/// how much of the way of the fingers the end follows at first, and how far it goes at most
	fn reach() -> (f32, f32) {
		let motion = ScrollBounceMotion::default();
		// it has a limit on each mac, and so far out is as good as none
		(motion.tracking(), motion.max_stretch().unwrap_or(1_000.))
	}

	/// how fast it comes back, and the spring that does so without going past its own place
	fn spring() -> (f32, SpringConfig) {
		let speed = TAU / ScrollBounceMotion::default().response().as_secs_f32();
		(speed, SpringConfig::new(speed * speed, 2. * speed, 1.))
	}

	fn returning(from: SpringState, since: Instant, now: Instant) -> SpringState {
		let (_, spring) = Self::spring();
		spring.step(from, 0., now.saturating_duration_since(since).as_secs_f32())
	}

	/// how far what is scrolled is drawn from where it is
	pub fn offset(&self, now: Instant) -> f32 {
		match self.edge {
			Edge::Still => 0.,
			Edge::Held { pulled, .. } => {
				let (follows, most) = Self::reach();
				most * (pulled * follows / most).tanh()
			}
			Edge::Returning { from, since } => Self::returning(from, since, now).position,
		}
	}

	/// ends the way back once nobody can see the rest of it, and says whether it goes on
	pub fn returns(&mut self, now: Instant) -> bool {
		let Edge::Returning { from, since } = self.edge else {
			return false;
		};
		let (_, spring) = Self::spring();
		let goes_on = !spring.is_settled(Self::returning(from, since, now), 0., Self::UNSEEN);
		if !goes_on {
			self.edge = Edge::Still;
		}
		goes_on
	}

	/// takes a part of a swipe on a trackpad, of which `scroll` gets what the end leaves over and says how much of
	/// it there was room for
	pub fn swipe(&mut self, across: f32, phase: TouchPhase, now: Instant, scroll: impl FnOnce(f32) -> f32) {
		if phase == TouchPhase::Started {
			// one that is on its way back is caught where it is
			let (follows, most) = Self::reach();
			let pulled = (self.offset(now) / most).clamp(-0.999, 0.999).atanh() * most / follows;
			*self = Self { edge: Edge::Held { pulled, has_moved: false }, ..Self::default() };
		}
		self.swiped.retain(|(at, _)| now.saturating_duration_since(*at) <= Self::SPAN);
		if across != 0. {
			// one that turns around has a speed of its own
			self.swiped.retain(|(_, before)| before * across > 0.);
			self.swiped.push((now, across));
		}
		let Edge::Held { pulled, has_moved } = &mut self.edge else {
			let left = across - scroll(across);
			if left.abs() > Self::ROUNDING && self.has_swing {
				self.let_go(self.speed(now), now);
			}
			return;
		};
		*has_moved |= across != 0.;
		let next = *pulled + across;
		// what was pulled out goes back in before anything scrolls
		let rest = match *pulled {
			0. => across,
			_ if next * *pulled > 0. => 0.,
			_ => next,
		};
		let left = rest - scroll(rest);
		*pulled = match rest {
			0. => next,
			_ if left.abs() > Self::ROUNDING => left,
			_ => 0.,
		};
		// fingers that touch and lift again without a move are heard of as a move of nothing
		let has_only_touched = !*has_moved && phase == TouchPhase::Moved;
		if has_only_touched || matches!(phase, TouchPhase::Ended | TouchPhase::Cancelled) {
			let speed = if *pulled == 0. { 0. } else { self.speed(now) };
			self.let_go(speed, now);
		}
	}

	fn speed(&self, now: Instant) -> f32 {
		let Some((first, _)) = self.swiped.first() else {
			return 0.;
		};
		let way = self.swiped.iter().map(|(_, across)| across).sum::<f32>();
		// the first part of it took its time as well
		way / (now.saturating_duration_since(*first).as_secs_f32() + Self::FRAME)
	}

	fn let_go(&mut self, speed: f32, now: Instant) {
		let position = self.offset(now);
		let ((_, most), (returns, _)) = (Self::reach(), Self::spring());
		// as fast as it can be to turn back before it is too far out
		let fastest = (most - position.abs()).max(0.) * returns * E;
		let outward = match position * speed < 0. {
			true => 0.,
			false => (speed * Self::CARRIED).clamp(-fastest, fastest),
		};
		self.has_swing = position == 0. && outward == 0.;
		self.edge = match self.has_swing {
			true => Edge::Still,
			false => {
				let from = SpringState { position, velocity: outward - returns * position };
				Edge::Returning { from, since: now }
			}
		};
	}
}

#[cfg(test)]
mod tests {
	use {
		super::RubberBand,
		gpui::TouchPhase::{self, Ended, Moved, Started},
		std::time::{Duration, Instant},
	};

	/// a band at the left end of a text, with a clock that goes on by a frame for each part of a swipe
	struct AtTheEnd {
		band: RubberBand,
		now: Instant,
		/// how far the text is moved away from that end
		text: f32,
	}

	impl AtTheEnd {
		const FRAME: Duration = Duration::from_millis(16);

		fn new(text: f32) -> Self {
			Self { band: RubberBand::default(), now: Instant::now(), text }
		}

		fn most() -> f32 {
			RubberBand::reach().1
		}

		/// how far the band is out after a part of a swipe
		fn swipe(&mut self, across: f32, phase: TouchPhase) -> f32 {
			self.now += Self::FRAME;
			let text = &mut self.text;
			self.band.swipe(across, phase, self.now, |across| {
				let before = *text;
				*text = (before - across).max(0.);
				before - *text
			});
			self.band.offset(self.now)
		}

		/// where the band is in each frame until it is still
		fn way_back(&mut self) -> Vec<f32> {
			let mut way = Vec::new();
			while self.band.returns(self.now) {
				way.push(self.band.offset(self.now));
				self.now += Self::FRAME;
				assert!(way.len() < 100, "it never comes back: {way:?}");
			}
			assert_eq!(self.band.offset(self.now), 0.);
			way
		}
	}

	#[test]
	fn swipe_test_end_gives_way_less_and_less_and_all_of_it_goes_back_before_the_text_moves() {
		let mut end = AtTheEnd::new(10.);
		assert_eq!(end.swipe(0., Started), 0.);
		// up to the end nothing gives way
		assert_eq!(end.swipe(10., Moved), 0.);
		let first = end.swipe(100., Moved);
		let second = end.swipe(100., Moved);
		assert!(first > 0. && second > first && second - first < first, "{first} {second}");
		let far = end.swipe(100_000., Moved);
		assert!(far > second && far <= AtTheEnd::most(), "{far}");
		assert_eq!(end.text, 0.);
		end.swipe(-100_000., Moved);
		assert_eq!(end.text, 0.);
		assert_eq!(end.swipe(-205., Moved), 0.);
		assert!((end.text - 5.).abs() < 0.1, "{}", end.text);
	}

	#[test]
	fn swipe_test_let_go_comes_back_without_going_past_its_own_place() {
		for (pull, last) in [(300., 0.), (300., 80.), (300., -80.), (-300., -80.), (100_000., 100_000.)] {
			// a text without room, whose both ends are here
			let mut band = RubberBand::default();
			let mut now = Instant::now();
			for (across, phase) in [(0., Started), (pull, Moved), (last, Moved), (0., Ended)] {
				now += AtTheEnd::FRAME;
				band.swipe(across, phase, now, |_| 0.);
			}
			let mut end = AtTheEnd { band, now, text: 0. };
			let way = end.way_back();
			assert!(way.iter().all(|place| place * pull >= 0. && place.abs() <= AtTheEnd::most() + 0.01), "{way:?}");
			assert!(way.len() > 5, "{way:?}");
		}
	}

	#[test]
	fn swipe_test_swing_that_runs_into_the_end_throws_it_out_once() {
		let mut end = AtTheEnd::new(100.);
		for (across, phase) in [(0., Started), (30., Moved), (30., Moved), (0., Ended), (30., Moved)] {
			assert_eq!(end.swipe(across, phase), 0.);
		}
		end.swipe(30., Moved);
		assert_eq!(end.text, 0.);
		let way = end.way_back();
		let furthest = way.iter().copied().fold(0., f32::max);
		assert!(furthest > 5. && furthest <= AtTheEnd::most() + 0.01, "{way:?}");
		// the rest of the swing
		assert_eq!(end.swipe(30., Moved), 0.);
		assert!(end.way_back().is_empty());
	}

	#[test]
	fn swipe_test_mouse_that_nobody_touches_stops_at_the_end() {
		let mut end = AtTheEnd::new(10.);
		for _ in 0..5 {
			assert_eq!(end.swipe(30., Moved), 0.);
		}
		assert!(end.way_back().is_empty());
	}

	#[test]
	fn swipe_test_band_on_its_way_back_is_caught_where_it_is_and_goes_on_after_a_mere_touch() {
		let mut end = AtTheEnd::new(0.);
		end.swipe(0., Started);
		end.swipe(300., Moved);
		end.swipe(0., Ended);
		end.now += AtTheEnd::FRAME;
		let before = end.band.offset(end.now + AtTheEnd::FRAME);
		let caught = end.swipe(0., Started);
		assert!(caught > 1. && (caught - before).abs() < 0.01, "{caught} {before}");
		assert!(!end.band.returns(end.now));
		end.swipe(0., Moved);
		assert!(!end.way_back().is_empty());
	}
}
