use {
	crate::command::Runner,
	gpui::{App, AppContext, Global, Task},
	gpui_kit_assets::IconName,
	smol::{
		channel::{self, Sender},
		future,
	},
	std::{sync::Arc, time::Duration},
};

/// what lets something of the app run a program
/// only the list of what goes on makes one, so whoever takes one can't run anything that nobody sees
#[derive(Debug)]
pub struct Work(Arc<Runner>);

impl Work {
	pub fn runner(&self) -> &Runner {
		&self.0
	}
}

/// something the app is about to do, in the words that it shows with
pub struct Job {
	/// what tells it from everything else that goes on
	/// starting something under the name of an earlier one takes the place of that one
	pub key: &'static str,
	pub icon: IconName,
	pub doing: String,
	pub failed: String,
	/// says why it failed, once i ask
	pub explain: fn(&mut App),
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
	pub key: &'static str,
	pub icon: IconName,
	/// what is said about it as it stands now
	pub words: String,
	pub standing: Standing,
	pub explain: fn(&mut App),
	/// ends it, also by going away
	stop: Sender<()>,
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

	/// does something away from the interface, where every window shows it and can call it off
	/// it goes on without the answer that is given back, which is nothing where it was called off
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
		let Job { key, icon, doing, failed, explain } = job;
		let (stop, stopped) = channel::bounded(1);
		let activities = cx.default_global::<Self>();
		activities.tickets += 1;
		let ticket = activities.tickets;
		activities.all.retain(|activity| activity.key != key);
		activities.all.push(Activity { ticket, key, icon, words: doing, standing: Standing::Runs, explain, stop });
		cx.refresh_windows();
		let work = Work(Arc::clone(runner));
		let working = cx.background_spawn(async move {
			let stopped = async {
				stopped.recv().await.ok();
				None
			};
			// letting go of the work ends every program that it runs
			future::or(async { Some(begin(work).await) }, stopped).await
		});
		let (tell, told) = channel::bounded(1);
		cx.spawn(async move |cx| {
			let result = working.await;
			let (words, standing) = match &result {
				None => (String::from("Stopped"), Standing::Over),
				Some(Ok(value)) => (done(value), Standing::Over),
				Some(Err(_)) => (failed, Standing::Failed),
			};
			cx.update(|cx| Self::change(ticket, cx, |activity| (activity.words, activity.standing) = (words, standing)));
			tell.try_send(result).ok();
			// a failure stays until i saw it
			if standing == Standing::Over {
				cx.background_executor().timer(Self::LINGERS).await;
				cx.update(|cx| Self::remove(cx, |activity| activity.ticket == ticket));
			}
		})
		.detach();
		cx.spawn(async move |_| told.recv().await.ok().flatten())
	}

	fn change(ticket: u64, cx: &mut App, change: impl FnOnce(&mut Activity)) {
		let mut all = cx.default_global::<Self>().all.iter_mut();
		if let Some(activity) = all.find(|activity| activity.ticket == ticket) {
			change(activity);
			cx.refresh_windows();
		}
	}

	fn remove(cx: &mut App, goes: impl Fn(&Activity) -> bool) {
		cx.default_global::<Self>().all.retain(|activity| !goes(activity));
		cx.refresh_windows();
	}

	/// calls off what runs under this name
	pub fn stop(key: &str, cx: &mut App) {
		let mut all = cx.default_global::<Self>().all.iter();
		if let Some(activity) = all.find(|activity| activity.key == key) {
			// a second click has nothing to add to the first one
			activity.stop.try_send(()).ok();
		}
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
		super::{Activities, Job, Standing, Work},
		crate::sandbox::Sandbox,
		gpui::{Task, TestAppContext},
		gpui_kit_assets::IconName,
		smol::future,
		std::sync::Arc,
	};

	impl Work {
		/// something that a test does without an app around it
		pub fn unseen(sandbox: &Sandbox) -> Self {
			Self(Arc::clone(sandbox.runner()))
		}
	}

	impl Activities {
		fn begin(
			sandbox: &Sandbox,
			cx: &mut TestAppContext,
			work: impl Future<Output = Result<u32, ()>> + Send + 'static,
		) -> Task<Option<Result<u32, ()>>> {
			let job = Job {
				key: "test",
				icon: IconName::Github,
				doing: String::from("Counting"),
				failed: String::from("Couldn't count"),
				explain: |_| {},
			};
			cx.update(|cx| Self::start(job, sandbox.runner(), cx, |_| work, |count| format!("Counted {count}")))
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
}
