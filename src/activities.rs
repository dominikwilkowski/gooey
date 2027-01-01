#[cfg(feature = "debug-screen")]
mod pretend;

use {
	crate::command::{Report, Reported, Runner, Subject},
	gpui::{App, AppContext, Global, SharedString, Task},
	gpui_kit_assets::IconName,
	smol::{
		Timer,
		channel::{self, Receiver, Sender},
		future::{self, FutureExt},
	},
	std::{
		path::PathBuf,
		sync::Arc,
		time::{Duration, Instant},
	},
};

/// what lets something of the app run a program
/// only the list of what goes on makes one, and what runs without one is told by the runner itself, so nothing runs
/// that nobody can see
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
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Stops {
	/// in the middle of whatever it does, because that leaves nothing half done
	#[default]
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
	/// the repository it is about, where it began without a line of its own there
	pub folder: Option<PathBuf>,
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

/// commands that run for the same reason and right after each other or at once, which i didn't ask for by name
struct Burst {
	subject: Subject,
	since: Instant,
	/// the ones that run now, each with when it began
	runs: Vec<(Reported, Instant)>,
	/// when the last one ended, as long as no other follows
	quiet_since: Option<Instant>,
}

impl Burst {
	/// what is over sooner is not worth a line, because the app reads all the time
	const SHOWS_AFTER: Duration = Duration::from_millis(500);
	/// how long the next command can take to follow, because each one waits for what the last one said
	const GAP: Duration = Duration::from_millis(150);

	fn key(&self) -> SharedString {
		match &self.subject {
			Subject::Details(folder) => format!("details {}", folder.display()).into(),
			Subject::Repository(folder) => format!("reads {}", folder.display()).into(),
			Subject::Settings => "reads settings".into(),
			Subject::GitHub => "reads github".into(),
			Subject::Images => "reads images".into(),
		}
	}

	fn icon(&self) -> IconName {
		match self.subject {
			Subject::Details(_) => IconName::GitCommitHorizontal,
			Subject::Repository(_) => IconName::FolderGit2,
			Subject::Settings => IconName::Settings,
			Subject::GitHub => IconName::Github,
			Subject::Images => IconName::Image,
		}
	}

	fn folder(&self) -> Option<PathBuf> {
		match &self.subject {
			Subject::Details(folder) | Subject::Repository(folder) => Some(folder.clone()),
			Subject::Settings | Subject::GitHub | Subject::Images => None,
		}
	}

	/// a view without the rest of its details is still a view, while anything else would be left half empty
	fn stops(&self) -> Stops {
		match self.subject {
			Subject::Details(_) => Stops::AtOnce,
			Subject::Repository(_) | Subject::Settings | Subject::GitHub | Subject::Images => Stops::Never,
		}
	}

	/// one command that takes long goes by its name, and many short ones by what they are for
	fn words(&self, now: Instant) -> String {
		let mut runs = self.runs.iter();
		let slow = runs.find(|(_, since)| now.saturating_duration_since(*since) >= Self::SHOWS_AFTER);
		String::from(match (&self.subject, slow) {
			(Subject::Details(_), _) => "Getting details about the commit",
			(Subject::GitHub, _) => "Asking GitHub",
			(Subject::Images, _) => "Loading images",
			(Subject::Repository(_) | Subject::Settings, Some((slow, _))) => return format!("Running {}", slow.name),
			(Subject::Repository(_), None) => "Reading the repository",
			(Subject::Settings, None) => "Reading your Git settings",
		})
	}
}

/// what goes on in the whole app without a repository around it, and the only way to do such a thing
#[derive(Default)]
pub struct Activities {
	/// the last one that began at the end
	all: Vec<Activity>,
	/// what the app runs by itself, most of which is over before it gets a line
	bursts: Vec<Burst>,
	/// how many there were, which numbers them
	tickets: u64,
	/// the one whose commands show here, for calling off what has no work of its own
	watched: Option<Runner>,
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
			folder: None,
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
		let work = Work { runner: Arc::new(runner.told_elsewhere()), stopped: stopped.clone() };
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

	/// says for a moment what came of something in a repository that was over before it was worth a line
	pub fn tell(key: String, icon: IconName, words: String, folder: PathBuf, cx: &mut App) {
		let (key, since) = (SharedString::from(key), cx.background_executor().now());
		let all = &mut cx.default_global::<Self>().all;
		all.retain(|activity| activity.key != key);
		all.push(Activity {
			// no thing that i began has this number
			ticket: 0,
			key: key.clone(),
			icon,
			words,
			standing: Standing::Over,
			since,
			explain: None,
			folder: Some(folder),
			stops: Stops::Never,
			is_stopped: false,
			stop: channel::bounded(1).0,
			ended: channel::bounded(1).1,
		});
		cx.refresh_windows();
		cx.spawn(async move |cx| {
			cx.background_executor().timer(Self::LINGERS).await;
			// one that took its place stays for as long as any other
			cx.update(|cx| Self::remove(cx, |activity| activity.key == key && activity.since == since));
		})
		.detach();
	}

	/// shows whatever a runner and its copies run without a line of its own, once it takes a while
	pub fn watch(runner: &Runner, cx: &mut App) {
		let reports = runner.reports();
		cx.default_global::<Self>().watched = Some(runner.clone());
		cx.spawn(async move |cx| {
			while let Ok(report) = reports.recv().await {
				cx.update(|cx| Self::hear(report, cx));
			}
		})
		.detach();
	}

	fn hear(report: Report, cx: &mut App) {
		let now = cx.background_executor().now();
		let Self { bursts, all, .. } = cx.default_global::<Self>();
		let (subject, wait) = match report {
			Report::Began(command) => {
				let subject = command.subject.clone();
				let burst = match bursts.iter().position(|burst| burst.subject == subject) {
					Some(place) => &mut bursts[place],
					None => {
						bursts.push(Burst { subject: subject.clone(), since: now, runs: Vec::new(), quiet_since: None });
						bursts.last_mut().expect("it was just added")
					}
				};
				burst.quiet_since = None;
				burst.runs.push((command, now));
				// what begins after i stopped the ones before it can be stopped as well
				let key = burst.key();
				if let Some(line) = all.iter_mut().find(|activity| activity.key == key) {
					line.is_stopped = false;
				}
				(subject, Burst::SHOWS_AFTER)
			}
			Report::Ended(number) => {
				let runs = |burst: &Burst| burst.runs.iter().position(|(command, _)| command.number == number);
				let found = bursts.iter_mut().find_map(|burst| Some((runs(burst)?, burst)));
				let Some((place, burst)) = found else {
					return;
				};
				burst.runs.remove(place);
				if !burst.runs.is_empty() {
					return;
				}
				burst.quiet_since = Some(now);
				(burst.subject.clone(), Burst::GAP)
			}
		};
		cx.spawn(async move |cx| {
			cx.background_executor().timer(wait).await;
			cx.update(|cx| Self::look(&subject, cx));
		})
		.detach();
	}

	/// brings the line of a burst up to date, which has none at first and none once it is over
	fn look(subject: &Subject, cx: &mut App) {
		let now = cx.background_executor().now();
		let activities = cx.default_global::<Self>();
		let Some(place) = activities.bursts.iter().position(|burst| burst.subject == *subject) else {
			return;
		};
		let burst = &activities.bursts[place];
		let key = burst.key();
		let shown = activities.all.iter_mut().find(|activity| activity.key == key);
		if let Some(quiet_since) = burst.quiet_since {
			// the next command can still follow, and what it was doing until now stays true for that long
			if now.saturating_duration_since(quiet_since) < Burst::GAP {
				return;
			}
			let had_a_line = shown.is_some();
			activities.bursts.remove(place);
			if had_a_line {
				Self::remove(cx, |activity| activity.key == key);
			}
			return;
		}
		if now.saturating_duration_since(burst.since) < Burst::SHOWS_AFTER {
			return;
		}
		let words = burst.words(now);
		match shown {
			Some(activity) if activity.words == words => return,
			Some(activity) => activity.words = words,
			None => {
				let activity = Activity {
					// no thing that i began has this number
					ticket: 0,
					key,
					icon: burst.icon(),
					words,
					standing: Standing::Runs,
					since: burst.since,
					explain: None,
					folder: burst.folder(),
					stops: burst.stops(),
					is_stopped: false,
					stop: channel::bounded(1).0,
					ended: channel::bounded(1).1,
				};
				activities.all.push(activity);
			}
		}
		cx.refresh_windows();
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
		let folder = Self::change(
			cx,
			|activity| activity.key == key && activity.can_stop(),
			|activity| {
				activity.stop.try_send(()).ok();
				activity.is_stopped = true;
				activity.folder.clone()
			},
		);
		// only what the app runs by itself has a folder, and nobody waits there for the word above
		if let (Some(folder), Some(runner)) = (folder.flatten(), &cx.default_global::<Self>().watched) {
			runner.stop_details(&folder);
		}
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
		super::{Activities, Activity, Burst, Job, Standing, Stops, Work},
		crate::{
			command::{Effect, Invocation, Report, Reported, Runner, Subject},
			sandbox::Sandbox,
		},
		gpui::{Task, TestAppContext},
		gpui_kit_assets::IconName,
		smol::{channel, future},
		std::{
			fs,
			path::{Path, PathBuf},
			sync::Arc,
			thread,
			time::Duration,
		},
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

		/// takes a report as if the runner had made it
		pub fn hears(cx: &mut TestAppContext, number: u64, began: Option<(Subject, &str)>) {
			let report = match began {
				Some((subject, name)) => Report::Began(Reported { number, subject, name: String::from(name) }),
				None => Report::Ended(number),
			};
			cx.update(|cx| Self::hear(report, cx));
			cx.run_until_parked();
		}

		/// what every window says after so many more milliseconds
		pub fn words_after(cx: &mut TestAppContext, milliseconds: u64) -> Vec<String> {
			cx.executor().advance_clock(Duration::from_millis(milliseconds));
			Self::told(cx).into_iter().map(|(words, _)| words).collect()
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

	impl Burst {
		fn repository() -> Subject {
			Subject::Repository(PathBuf::from("/repository"))
		}

		fn details() -> Subject {
			Subject::Details(PathBuf::from("/repository"))
		}
	}

	#[test]
	fn hear_test_what_is_over_soon_has_no_line_and_one_slow_command_goes_by_its_name() {
		let mut cx = TestAppContext::single();
		Activities::hears(&mut cx, 1, Some((Burst::repository(), "git status")));
		assert!(Activities::words_after(&mut cx, 499).is_empty());
		Activities::hears(&mut cx, 1, None);
		assert!(Activities::words_after(&mut cx, 1000).is_empty());
		// the time of the one before does not count for the next
		Activities::hears(&mut cx, 2, Some((Burst::repository(), "git log")));
		assert!(Activities::words_after(&mut cx, 499).is_empty());
		assert_eq!(Activities::words_after(&mut cx, 1), ["Running git log"]);
		assert!(cx.update(|cx| Activities::all(cx).iter().all(|activity| !activity.can_stop())));
		Activities::hears(&mut cx, 2, None);
		assert_eq!(Activities::words_after(&mut cx, 149), ["Running git log"]);
		assert!(Activities::words_after(&mut cx, 1).is_empty());
	}

	#[test]
	fn hear_test_short_commands_in_a_row_are_one_line_that_outlasts_the_gaps_between_them() {
		let mut cx = TestAppContext::single();
		for number in 1..=5 {
			Activities::hears(&mut cx, number, Some((Burst::repository(), "git status")));
			assert!(Activities::words_after(&mut cx, 80).is_empty(), "{number}");
			Activities::hears(&mut cx, number, None);
			assert!(Activities::words_after(&mut cx, 10).is_empty(), "{number}");
		}
		Activities::hears(&mut cx, 6, Some((Burst::repository(), "git diff")));
		assert_eq!(Activities::words_after(&mut cx, 80), ["Reading the repository"]);
		Activities::hears(&mut cx, 7, Some((Burst::repository(), "git log")));
		assert_eq!(Activities::words_after(&mut cx, 420), ["Running git diff"]);
		Activities::hears(&mut cx, 6, None);
		Activities::hears(&mut cx, 7, None);
		assert!(Activities::words_after(&mut cx, 150).is_empty());
	}

	#[test]
	fn hear_test_everything_about_a_commit_is_one_line_beside_the_one_of_its_repository() {
		let mut cx = TestAppContext::single();
		for (number, name) in [(1, "curl"), (2, "git cat-file"), (3, "gh")] {
			Activities::hears(&mut cx, number, Some((Burst::details(), name)));
		}
		// what begins at the very same moment has no order
		assert!(Activities::words_after(&mut cx, 1).is_empty());
		Activities::hears(&mut cx, 4, Some((Burst::repository(), "git blame")));
		let both = ["Getting details about the commit", "Running git blame"];
		assert_eq!(Activities::words_after(&mut cx, 500), both);
		Activities::hears(&mut cx, 1, None);
		Activities::hears(&mut cx, 2, None);
		assert_eq!(Activities::words_after(&mut cx, 1000), both);
		Activities::hears(&mut cx, 3, None);
		assert_eq!(Activities::words_after(&mut cx, 150), ["Running git blame"]);
	}

	#[test]
	fn stop_test_details_that_i_stopped_can_be_stopped_again_once_more_of_them_begin() {
		let sandbox = Sandbox::new();
		let mut cx = TestAppContext::single();
		cx.update(|cx| Activities::watch(sandbox.runner(), cx));
		let can_stop = |cx: &mut TestAppContext| cx.update(|cx| Activities::all(cx).iter().any(Activity::can_stop));
		let details = sandbox.runner().for_details(Path::new("/repository"));
		let hangs = details.until_stopped(future::pending::<()>());
		Activities::hears(&mut cx, 1, Some((Burst::details(), "curl")));
		assert_eq!(Activities::words_after(&mut cx, 500), ["Getting details about the commit"]);
		assert!(can_stop(&mut cx));
		cx.update(|cx| Activities::stop("details /repository", cx));
		assert_eq!(smol::block_on(hangs), None);
		assert!(!can_stop(&mut cx));
		Activities::hears(&mut cx, 2, Some((Burst::details(), "curl")));
		assert!(can_stop(&mut cx));
		Activities::hears(&mut cx, 1, None);
		Activities::hears(&mut cx, 2, None);
		assert!(Activities::words_after(&mut cx, 150).is_empty());
	}

	#[test]
	fn watch_test_real_command_that_hangs_gets_a_line_and_one_with_a_line_gets_no_second_one() {
		let sandbox = Sandbox::with_program(&Sandbox::waits_while(":"));
		let mut cx = TestAppContext::single();
		cx.executor().allow_parking();
		cx.update(|cx| Activities::watch(sandbox.runner(), cx));
		let hangs = |runner: Arc<Runner>, folder: PathBuf| async move {
			let hangs = Invocation::git(Effect::Reads, &folder, &["status"]);
			drop(runner.run(hangs).await);
			Ok(0)
		};
		let folder = sandbox.root().join("repository");
		fs::create_dir(&folder).expect("a folder");
		let inside = folder.clone();
		let shown = Activities::begin_as(Job::counting(Stops::AtOnce), &sandbox, &mut cx, move |work| {
			hangs(Arc::clone(work.runner()), inside)
		});
		let alone = smol::spawn(hangs(Arc::clone(sandbox.runner()), folder));
		let is_heard = |cx: &mut TestAppContext| {
			cx.run_until_parked();
			cx.update(|cx| cx.default_global::<Activities>().bursts.iter().any(|burst| !burst.runs.is_empty()))
		};
		while !is_heard(&mut cx) {
			thread::sleep(Duration::from_millis(5));
		}
		assert_eq!(Activities::words_after(&mut cx, 500), ["Counting", "Running git status"]);
		drop((shown, alone));
		cx.update(|cx| Activities::stop("test", cx));
		while is_heard(&mut cx) {
			thread::sleep(Duration::from_millis(5));
		}
		assert_eq!(Activities::words_after(&mut cx, 150), ["Stopped"]);
	}
}
