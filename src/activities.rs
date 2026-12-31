use {
	crate::command::Runner,
	gpui::{App, AppContext, Global, SharedString, Task},
	gpui_kit_assets::IconName,
	smol::{
		Timer,
		channel::{self, Receiver, Sender},
		future::{self, FutureExt},
	},
	std::{
		sync::Arc,
		time::{Duration, Instant},
	},
};

/// what lets something of the app run a program
/// only the list of what goes on makes one, so whoever takes one can't run anything that nobody sees
#[derive(Debug)]
pub struct Work {
	runner: Arc<Runner>,
	stopped: Receiver<()>,
}

impl Work {
	pub fn runner(&self) -> &Arc<Runner> {
		&self.runner
	}

	/// waits until i call it off, for what has to clean up behind itself then
	pub async fn stopped(&self) {
		self.stopped.recv().await.ok();
	}
}

/// how something ends that i call off
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stops {
	/// in the middle of whatever it does, because that leaves nothing half done
	AtOnce,
	/// by itself once it hears of it, because it has something to clean up, for which a quit waits as well
	ByItself,
	/// not at all, because half of it would be worse than none or all of it
	Never,
}

/// something the app is about to do, in the words that it shows with
pub struct Job {
	/// what tells it from everything else that goes on
	/// starting something under the name of an earlier one takes the place of that one
	pub key: SharedString,
	pub icon: IconName,
	pub doing: String,
	pub failed: String,
	pub stops: Stops,
	/// says why it failed, once i ask, and nothing where i am told at once in another place
	pub explain: Option<fn(&mut App)>,
}

/// how something stands that goes on or did a moment ago
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Standing {
	Runs,
	Over,
	Failed,
}

/// one thing that goes on, or did a moment ago
pub struct Activity {
	ticket: u64,
	pub key: SharedString,
	pub icon: IconName,
	/// what is said about it as it stands now
	pub words: String,
	pub standing: Standing,
	pub since: Instant,
	pub explain: Option<fn(&mut App)>,
	stops: Stops,
	is_stopped: bool,
	/// ends it, also by going away
	stop: Sender<()>,
	/// closed as soon as it has ended and cleaned up
	ended: Receiver<()>,
}

impl Activity {
	/// whether there is still something to call off
	pub fn can_stop(&self) -> bool {
		self.standing == Standing::Runs && self.stops != Stops::Never && !self.is_stopped
	}
}

/// what goes on in the whole app without a repository around it, and the only way to do such a thing
#[derive(Default)]
pub struct Activities {
	/// the last one that began at the end
	all: Vec<Activity>,
	/// how many there were, which numbers them
	tickets: u64,
}

impl Global for Activities {}

impl Activities {
	/// how long something stays in sight once it is over
	pub const LINGERS: Duration = Duration::from_secs(5);
	/// how long a quit waits for what cleans up, because a disk that is away must not keep the app from quitting
	const CLEANS_UP: Duration = Duration::from_secs(5);

	/// does something away from the interface, where every window shows it and can call it off
	/// it goes on without the answer that is given back, which is nothing where it was called off in the middle
	pub fn start<Value, Failure, Working>(
		job: Job,
		runner: &Arc<Runner>,
		cx: &mut App,
		begin: impl FnOnce(Work) -> Working + Send + 'static,
		done: impl FnOnce(&Value) -> String + 'static,
	) -> Task<Option<Result<Value, Failure>>>
	where
		Value: Send + 'static,
		Failure: Send + 'static,
		Working: Future<Output = Result<Value, Failure>> + Send + 'static,
	{
		let Job { key, icon, doing, failed, stops, explain } = job;
		let (stop, stopped) = channel::bounded(1);
		let (ending, ended) = channel::bounded::<()>(1);
		let since = cx.background_executor().now();
		let activities = cx.default_global::<Self>();
		activities.tickets += 1;
		let ticket = activities.tickets;
		activities.all.retain(|activity| activity.key != key);
		activities.all.push(Activity {
			ticket,
			key,
			icon,
			words: doing,
			standing: Standing::Runs,
			since,
			explain,
			stops,
			is_stopped: false,
			stop,
			ended,
		});
		if ticket == 1 {
			cx.on_app_quit(|cx| {
				Self::clean_up(cx);
				async {}
			})
			.detach();
		}
		cx.refresh_windows();
		let work = Work { runner: Arc::clone(runner), stopped: stopped.clone() };
		let working = async move {
			let _ending = ending;
			let stopped = async {
				stopped.recv().await.ok();
				None
			};
			let working = async { Some(begin(work).await) };
			match stops {
				// letting go of the work ends every program that it runs
				Stops::AtOnce => future::or(working, stopped).await,
				Stops::ByItself | Stops::Never => working.await,
			}
		};
		let working = match stops {
			// away from the threads of the interface, because it still has to end while the app quits
			Stops::ByItself => smol::spawn(working).boxed_local(),
			Stops::AtOnce | Stops::Never => cx.background_spawn(working).boxed_local(),
		};
		let (tell, told) = channel::bounded(1);
		cx.spawn(async move |cx| {
			let result = working.await;
			let stays = cx.update(|cx| {
				Self::change(
					cx,
					|activity| activity.ticket == ticket,
					|activity| {
						(activity.words, activity.standing) = match &result {
							Some(Ok(value)) => (done(value), Standing::Over),
							Some(Err(_)) if !activity.is_stopped => (failed, Standing::Failed),
							Some(Err(_)) | None => (String::from("Stopped"), Standing::Over),
						};
						activity.standing == Standing::Failed && activity.explain.is_some()
					},
				)
			});
			tell.try_send(result).ok();
			// a failure stays until i saw it, unless i was told already
			if stays != Some(true) {
				cx.background_executor().timer(Self::LINGERS).await;
				cx.update(|cx| Self::remove(cx, |activity| activity.ticket == ticket));
			}
		})
		.detach();
		cx.spawn(async move |_| told.recv().await.ok().flatten())
	}

	fn change<Changed>(
		cx: &mut App,
		is_meant: impl Fn(&Activity) -> bool,
		change: impl FnOnce(&mut Activity) -> Changed,
	) -> Option<Changed> {
		let mut all = cx.default_global::<Self>().all.iter_mut();
		let changed = all.find(|activity| is_meant(activity)).map(change);
		cx.refresh_windows();
		changed
	}

	fn remove(cx: &mut App, goes: impl Fn(&Activity) -> bool) {
		cx.default_global::<Self>().all.retain(|activity| !goes(activity));
		cx.refresh_windows();
	}

	/// calls off what runs under this name
	pub fn stop(key: &str, cx: &mut App) {
		Self::change(
			cx,
			|activity| activity.key == key && activity.can_stop(),
			|activity| {
				activity.stop.try_send(()).ok();
				activity.is_stopped = true;
			},
		);
	}

	/// whether i called off what goes on under this name, or did a moment ago
	pub fn is_stopped(key: &str, cx: &App) -> bool {
		Self::all(cx).iter().any(|activity| activity.key == key && activity.is_stopped)
	}

	/// ends what has something to clean up and waits until it has, because the app quits right afterwards
	fn clean_up(cx: &mut App) {
		let all = cx.default_global::<Self>().all.iter();
		let all = all.filter(|activity| activity.stops == Stops::ByItself).collect::<Vec<_>>();
		for activity in &all {
			activity.stop.try_send(()).ok();
		}
		let ended = async {
			for activity in &all {
				activity.ended.recv().await.ok();
			}
		};
		let given_up = async {
			Timer::after(Self::CLEANS_UP).await;
		};
		smol::block_on(future::or(ended, given_up));
	}

	/// takes a failure out of sight that i have seen
	pub fn dismiss(key: &str, cx: &mut App) {
		Self::remove(cx, |activity| activity.key == key && activity.standing == Standing::Failed);
	}

	pub fn runs(key: &str, cx: &App) -> bool {
		Self::all(cx).iter().any(|activity| activity.key == key && activity.standing == Standing::Runs)
	}

	pub fn all(cx: &App) -> &[Activity] {
		cx.try_global::<Self>().map_or(&[], |activities| &activities.all)
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{Activities, Job, Standing, Stops, Work},
		crate::sandbox::Sandbox,
		gpui::{Task, TestAppContext},
		gpui_kit_assets::IconName,
		smol::{channel, future},
		std::{sync::Arc, thread, time::Duration},
	};

	impl Work {
		/// something that a test does without an app around it
		pub fn unseen(sandbox: &Sandbox) -> Self {
			Self { runner: Arc::clone(sandbox.runner()), stopped: channel::bounded(1).1 }
		}
	}

	impl Job {
		fn counting(stops: Stops) -> Self {
			Self {
				key: "test".into(),
				icon: IconName::Github,
				doing: String::from("Counting"),
				failed: String::from("Couldn't count"),
				stops,
				explain: Some(|_| {}),
			}
		}
	}

	impl Activities {
		fn begin(
			sandbox: &Sandbox,
			cx: &mut TestAppContext,
			work: impl Future<Output = Result<u32, ()>> + Send + 'static,
		) -> Task<Option<Result<u32, ()>>> {
			Self::begin_as(Job::counting(Stops::AtOnce), sandbox, cx, |_| work)
		}

		fn begin_as<Working: Future<Output = Result<u32, ()>> + Send + 'static>(
			job: Job,
			sandbox: &Sandbox,
			cx: &mut TestAppContext,
			begin: impl FnOnce(Work) -> Working + Send + 'static,
		) -> Task<Option<Result<u32, ()>>> {
			cx.update(|cx| Self::start(job, sandbox.runner(), cx, begin, |count| format!("Counted {count}")))
		}

		/// what every window says now
		fn told(cx: &mut TestAppContext) -> Vec<(String, Standing)> {
			cx.run_until_parked();
			cx.update(|cx| Self::all(cx).iter().map(|activity| (activity.words.clone(), activity.standing)).collect())
		}
	}

	#[test]
	fn start_test_success_goes_after_a_while_and_a_failure_stays_until_i_saw_it() {
		let sandbox = Sandbox::new();
		let mut cx = TestAppContext::single();
		// also where nobody waits for the answer
		drop(Activities::begin(&sandbox, &mut cx, async { Ok(3) }));
		assert_eq!(Activities::told(&mut cx), [(String::from("Counted 3"), Standing::Over)]);
		cx.executor().advance_clock(Activities::LINGERS);
		assert_eq!(Activities::told(&mut cx), []);
		drop(Activities::begin(&sandbox, &mut cx, async { Err(()) }));
		let failed = [(String::from("Couldn't count"), Standing::Failed)];
		assert_eq!(Activities::told(&mut cx), failed);
		cx.executor().advance_clock(Activities::LINGERS * 100);
		assert_eq!(Activities::told(&mut cx), failed);
		cx.update(|cx| Activities::dismiss("test", cx));
		assert_eq!(Activities::told(&mut cx), []);
	}

	#[test]
	fn start_test_same_thing_again_takes_the_place_of_its_failure_and_outlasts_the_time_of_the_one_before() {
		let sandbox = Sandbox::new();
		let mut cx = TestAppContext::single();
		drop(Activities::begin(&sandbox, &mut cx, async { Err(()) }));
		Activities::told(&mut cx);
		drop(Activities::begin(&sandbox, &mut cx, async { Ok(1) }));
		assert_eq!(Activities::told(&mut cx), [(String::from("Counted 1"), Standing::Over)]);
		cx.executor().advance_clock(Activities::LINGERS / 2);
		drop(Activities::begin(&sandbox, &mut cx, async { Ok(2) }));
		Activities::told(&mut cx);
		cx.executor().advance_clock(Activities::LINGERS / 2);
		assert_eq!(Activities::told(&mut cx), [(String::from("Counted 2"), Standing::Over)]);
	}

	#[test]
	fn stop_test_what_never_ends_is_over_at_once_and_has_no_answer() {
		let sandbox = Sandbox::new();
		let mut cx = TestAppContext::single();
		let answer = Activities::begin(&sandbox, &mut cx, future::pending());
		assert_eq!(Activities::told(&mut cx), [(String::from("Counting"), Standing::Runs)]);
		assert!(cx.update(|cx| Activities::runs("test", cx)));
		cx.update(|cx| {
			Activities::dismiss("test", cx);
			Activities::stop("test", cx);
			Activities::stop("test", cx);
		});
		assert_eq!(Activities::told(&mut cx), [(String::from("Stopped"), Standing::Over)]);
		assert_eq!(smol::block_on(answer), None);
	}
	#[test]
	fn start_test_failure_that_i_am_told_of_in_another_place_goes_by_itself() {
		let sandbox = Sandbox::new();
		let mut cx = TestAppContext::single();
		let job = Job { explain: None, ..Job::counting(Stops::AtOnce) };
		drop(Activities::begin_as(job, &sandbox, &mut cx, async |_| Err(())));
		assert_eq!(Activities::told(&mut cx), [(String::from("Couldn't count"), Standing::Failed)]);
		cx.executor().advance_clock(Activities::LINGERS);
		assert_eq!(Activities::told(&mut cx), []);
	}

	#[test]
	fn stop_test_what_must_not_be_cut_off_goes_on_to_its_end() {
		let sandbox = Sandbox::new();
		let mut cx = TestAppContext::single();
		let (goes_on, waits) = channel::bounded(1);
		let answer = Activities::begin_as(Job::counting(Stops::Never), &sandbox, &mut cx, async move |_| {
			waits.recv().await.map_err(|_| ())
		});
		cx.update(|cx| Activities::stop("test", cx));
		assert_eq!(Activities::told(&mut cx), [(String::from("Counting"), Standing::Runs)]);
		goes_on.try_send(7).expect("it still waits");
		assert_eq!(Activities::told(&mut cx), [(String::from("Counted 7"), Standing::Over)]);
		assert_eq!(smol::block_on(answer), Some(Ok(7)));
	}

	#[test]
	fn stop_test_what_cleans_up_is_there_until_it_has_and_a_quit_waits_for_it() {
		for quits in [false, true] {
			let sandbox = Sandbox::new();
			let mut cx = TestAppContext::single();
			cx.executor().allow_parking();
			let (cleaned, is_clean) = channel::bounded(1);
			let answer = Activities::begin_as(Job::counting(Stops::ByItself), &sandbox, &mut cx, async move |work| {
				work.stopped().await;
				smol::unblock(|| thread::sleep(Duration::from_millis(200))).await;
				cleaned.try_send(()).ok();
				Err(())
			});
			if quits {
				cx.quit();
				assert!(is_clean.try_recv().is_ok(), "the app was gone before it was clean");
				continue;
			}
			cx.update(|cx| Activities::stop("test", cx));
			assert_eq!(Activities::told(&mut cx), [(String::from("Counting"), Standing::Runs)]);
			assert!(cx.update(|cx| Activities::all(cx).iter().all(|activity| !activity.can_stop())));
			smol::block_on(is_clean.recv()).expect("cleaned up");
			while cx.update(|cx| Activities::runs("test", cx)) {
				cx.run_until_parked();
				thread::sleep(Duration::from_millis(5));
			}
			// what fails because i stopped it is no failure
			assert_eq!(Activities::told(&mut cx), [(String::from("Stopped"), Standing::Over)]);
			assert_eq!(smol::block_on(answer), Some(Err(())));
		}
	}
}
