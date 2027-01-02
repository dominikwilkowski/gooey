mod left_behind;
#[cfg(feature = "debug-screen")]
mod pretend;

use {
	super::{
		Gooey,
		announcement::Announcement,
		avatars::Avatars,
		describe_area::DescribeArea,
		own_settings::OwnSettingsChanged,
		question::{Answer, Question},
		signatures::Signatures,
	},
	crate::{
		activities::{Activities, Stops},
		command::Runner,
		git::{self, Action, Allowed, Committer, InProgress, Operation, PushTo, Repository, Resolved, Stopped},
		jj::{self, HeldBack, Saved, Target},
		settings::{Settings, SettingsFile},
		vcs::{self, Consequences, Described, Done, Failure, FileStatus, Head, Reach, References, Status, Tool, Undoable},
	},
	gpui::{App, AppContext, Context, Entity, EventEmitter, Task, WeakEntity, Window},
	gpui_component::WindowExt,
	gpui_kit_assets::IconName,
	smol::{
		Timer,
		channel::{self, Receiver, Sender},
		fs,
	},
	std::{
		collections::BTreeSet,
		ffi::{OsStr, OsString},
		mem,
		path::PathBuf,
		time::{Duration, Instant},
	},
};

/// something the app asked git for, in each state the interface has to draw
#[derive(Debug)]
pub enum Loaded<Value> {
	Loading,
	Ready(Value),
	Failed(Failure),
}

impl<Value> From<Result<Value, Failure>> for Loaded<Value> {
	fn from(result: Result<Value, Failure>) -> Self {
		match result {
			Ok(value) => Self::Ready(value),
			Err(error) => Self::Failed(error),
		}
	}
}

impl<Value> Loaded<Value> {
	pub fn ready(&self) -> Option<&Value> {
		match self {
			Self::Ready(value) => Some(value),
			Self::Loading | Self::Failed(_) => None,
		}
	}

	pub fn failure(&self) -> Option<&Failure> {
		match self {
			Self::Failed(failure) => Some(failure),
			Self::Loading | Self::Ready(_) => None,
		}
	}
}

/// the repository of the one tool that a question before a dialog is for
pub trait Asked: Sized {
	const TOOL: Tool;

	fn of(repository: &vcs::Repository) -> Option<Self>;
}

impl Asked for Repository {
	const TOOL: Tool = Tool::Git;

	fn of(repository: &vcs::Repository) -> Option<Self> {
		repository.git().cloned()
	}
}

impl Asked for jj::Repository {
	const TOOL: Tool = Tool::Jj;

	fn of(repository: &vcs::Repository) -> Option<Self> {
		repository.jj().cloned()
	}
}

/// a change that i asked for, for the part of the sidebar that says what goes on
pub struct Activity {
	/// the number of the change, by which it is stopped or cleared away
	pub ticket: u64,
	pub reach: Reach,
	/// what is said while it waits or runs, once it is over, and in front of what a failure is about
	words: [&'static str; 3],
	/// what it is about, such as the remote and, where only one is meant, the branch there
	pub what: String,
	/// the branch that a switch goes to, until git was asked anew what is checked out
	switches_to: Option<OsString>,
	/// whether something else can be checked out because of it
	moves_head: bool,
	/// whether a push that asks nothing can go somewhere else because of it
	moves_push: bool,
	stops: Stops,
	/// how it went, and nothing while it waits or runs
	pub result: Option<Result<Done, Failure>>,
}

impl Activity {
	fn new(ticket: u64, action: &vcs::Action, references: &References, undoing: &str) -> Self {
		let Described { reach, words, what } = action.described(references, undoing);
		let Consequences { switches_to, moves_head, moves_push, stops, .. } = action.consequences();
		Self { ticket, reach, words, what, switches_to, moves_head, moves_push, stops, result: None }
	}

	/// what the line about its failure begins with, which is its name
	fn called(&self) -> &'static str {
		let [.., failed] = self.words;
		failed.trim_end_matches(':').trim_end_matches(" failed")
	}

	/// whether it failed, which a stop of mine and a change that never began are not
	pub fn failed(&self) -> bool {
		let Some(Err(error)) = &self.result else {
			return false;
		};
		!matches!(error.cause(), Failure::Stopped | Failure::NotStarted)
	}

	/// what the sidebar says about it
	pub fn summary(&self) -> String {
		let [doing, done, failed] = self.words;
		let words = match &self.result {
			None => doing,
			// a pull that brought nothing leaves nothing to undo and says so by being quiet
			Some(Ok(Done::Quietly | Done::Stashed(_))) if self.reach == Reach::Pull => {
				return String::from("Already up to date");
			}
			Some(Ok(nothing @ (Done::NothingStashed | Done::NothingChanged))) => return nothing.to_string(),
			Some(Ok(_)) => done,
			// what was asked for went through, and only what goes with it did not: a hook, some of my own changes that
			// did not come back as they were, or the undo entry
			Some(Err(error))
				if error.went_through()
					|| matches!(error.cause(), Failure::BackInConflict | Failure::NotAllBack(_) | Failure::NotRecorded(_)) =>
			{
				done
			}
			Some(Err(error)) => match error.cause() {
				Failure::Stopped => return String::from("Stopped"),
				Failure::InConflict => return String::from("Stopped at a conflict"),
				// the change before it failed, and it was dropped without being tried
				Failure::NotStarted => return String::from("Not started"),
				_ => failed,
			},
		};
		match &self.what[..] {
			"" => String::from(words.trim_end_matches(':')),
			what => format!("{words} {what}"),
		}
	}

	/// how a change ended, in a sentence of its own for where nothing else is around it: a fetch, pull or push that
	/// i asked for however it went, and everything else only where it failed or stopped at a conflict
	/// nothing for one that i stopped or that never began
	pub fn outcome(&self) -> Option<String> {
		let result = self.result.as_ref()?;
		if result.is_err() && !self.failed() {
			return None;
		}
		let remote = match self.reach {
			Reach::Fetch | Reach::BackgroundFetch => Some(("fetch", "")),
			Reach::Pull => Some(("pull", " from ")),
			Reach::Push => Some(("push", " to ")),
			Reach::CheckOut | Reach::Index | Reach::Local => None,
		};
		// no name of a remote or a branch has a space in it
		let what = match (remote, self.what.split_once(" refs/heads/")) {
			(Some((_, joins)), Some((remote, branch))) => format!("{branch}{joins}{remote}"),
			_ => self.what.clone(),
		};
		let [doing, did, _] = self.words;
		let words = match result {
			Ok(Done::Quietly | Done::Stashed(_)) if self.reach == Reach::Pull => {
				return Some(self.summary());
			}
			// git calls a stash that fits only in part applied, which for me is a merge that stopped
			Ok(Done::AppliedWithConflicts { .. }) => {
				format!("{doing} {what} stopped at a conflict")
			}
			// what only changes something here shows by itself, and so does what nobody asked for
			Ok(_) if remote.is_none() || self.reach == Reach::BackgroundFetch => return None,
			Ok(_) => format!("{did} {what}"),
			Err(error) if error.is_of_a_hook_afterwards() => {
				format!("{}, but the post-checkout hook failed", self.summary())
			}
			Err(error) => match (error.cause(), remote) {
				(Failure::BackInConflict, _) => {
					format!("{did} {what}, but some of your changes conflict with it")
				}
				(Failure::NotAllBack(_), _) => {
					format!("{did} {what}, but some of your files are still in the stash")
				}
				(Failure::NotRecorded(_), _) => format!("{did} {what}"),
				(Failure::InConflict, _) => format!("{doing} {what} stopped at a conflict"),
				// a branch on a remote is deleted and renamed with a push too, which has words of its own, as has
				// everything that goes to no remote
				(_, Some((does, _))) if self.reach != Reach::Push || did == "Pushed" => {
					format!("Couldn't {does} {what}")
				}
				_ => self.summary(),
			},
		};
		Some(String::from(words.trim_end()))
	}
}

/// what the card at the bottom of the window says about a change that was made
#[derive(Clone, Debug, PartialEq)]
pub struct Report {
	pub words: String,
	/// what the button of the card starts to take the change back
	pub undo: Option<vcs::Action>,
}

impl Report {
	/// nothing for a change that did nothing, for one of what is staged unless more was staged than i picked, and
	/// for a push, which says how it went in the sidebar and has nothing to take back
	/// `made` has the numbers of the undo entries that the change left behind, the newest first
	fn of(done: &Done, activity: &Activity, made: &[u64]) -> Option<Self> {
		let words = match done {
			Done::Pushed | Done::PushedTo(_) => return None,
			Done::Quietly if made.is_empty() || activity.reach == Reach::Index => return None,
			Done::Widened
			// also where a change put mine aside and then found nothing to do
			| Done::Stashed(_)
			| Done::AppliedWithConflicts { .. }
			| Done::Pruned(_)
			| Done::StillTracked { .. }
			| Done::Undone(_)
			| Done::UndoneHereOnly(_)
			| Done::UndoneTo { .. }
			| Done::GitSays(_)
			| Done::SteppedBack(_)
			| Done::SteppedForward(_)
			| Done::NothingLeft { .. }
			| Done::NothingToUndo => done.to_string(),
			Done::WroteOver { .. } => format!("{}. {done}", activity.summary()),
			Done::Made { note, .. } => activity.summary() + note,
			_ => activity.summary(),
		};
		let undo = |entry: Option<&u64>| entry.map(|entry| Action::Undo(Some(*entry)).into());
		let undo = match done {
			Done::NothingLeft { next, .. } => undo(next.entries.first()),
			Done::SteppedBack(step) => Some(jj::Action::Redo(step.clone()).into()),
			Done::SteppedForward(step) | Done::Made { back: step, .. } => Some(jj::Action::Undo(step.clone()).into()),
			_ => undo(made.first()),
		};
		Some(Self { words, undo })
	}
}

/// the change that is running
struct Running {
	/// the number of the change
	ticket: u64,
	since: Instant,
}

/// one open repository and what git last said about it, shared by every view of that repository
pub struct Session {
	pub repository: vcs::Repository,
	/// the same one, for what shows of a commit
	pub details: vcs::Repository,
	pub status: Loaded<Status>,
	pub references: Loaded<References>,
	/// under which name the next commit is made
	pub committer: Loaded<Committer>,
	pub signatures: Entity<Signatures>,
	/// how the last change went, until the next one or until it is dismissed
	pub report: Option<Result<Report, Failure>>,
	/// the changes that wait, run or have just ended
	pub activity: Vec<Activity>,
	/// whether something else can have been checked out since git was asked what is
	head_moved: bool,
	/// what an undo would take back
	pub undoable: Undoable,
	/// what git has begun here and waits with, whoever began it
	pub in_progress: Loaded<Option<InProgress>>,
	/// the files whose conflict is solved and not committed yet
	pub solved: Vec<Resolved>,
	/// the message that git prepared for the commit that ends it
	pub prepared: Option<String>,
	/// what came of saving the files before the last refresh, which only jj does
	pub saved: Option<Result<Saved, HeldBack>>,
	/// the state that jj was read in, which is another one after everything that changes it
	pub operation: Option<String>,
	/// the revsets that jj has names for, and the last ones that were read where its settings can't be
	pub revsets: Option<jj::Revsets>,
	/// how often the app has written them, because a refresh that began before that still has the old ones
	revsets_written: usize,
	/// the fields for the description of the current change, which hold what was typed for it
	pub describing: Option<WeakEntity<DescribeArea>>,
	running: Option<Running>,
	/// the changes that were called off while they waited, which are let go of when their turn comes
	called_off: BTreeSet<u64>,
	/// how many changes were asked for, which numbers them
	tickets: u64,
	waiting: Sender<Waiting>,
	stop: Sender<()>,
	refreshing: Option<Task<()>>,
	/// whether i asked for the next refresh, which saves then also where jj doesn't by itself
	is_asked_for: bool,
	/// while the files of a stale workspace are brought up to date
	updating: Option<Task<()>>,
	/// while the jj of somebody else or the app itself is in the way of a save
	waits_for_others: Option<Task<()>>,
	/// while the remotes are asked which branch is their default, and since when
	asking: Option<(Task<()>, Instant)>,
	/// new branches that no view has heard of yet, until git was read again
	made_branches: Vec<OsString>,
	/// whether something changed while the running refresh was reading, which it may have missed
	missed_some: bool,
	/// how long the last refresh took
	read_for: Duration,
	/// hears of what is written in the repository, while that is in sight
	watching: Option<Task<()>>,
	is_out_of_sight: bool,
	/// what git was asked something for, while its answer is taken in without a pause
	/// `drops_question` tells by it whether i count on a question, and what it was about
	looked_for: Option<&'static str>,
	/// what git refused to say for a question while the repository was out of sight
	refused: Vec<Failure>,
	/// what a fetch or git did to changes of mine, as far as it was looked for
	left_behind: jj::Found,
	looking_back: Option<Task<()>>,
}

/// how one change went, for the view that asked for it and has something to do once it is over
pub struct Finished {
	/// what `act` gave back when the change was asked for
	pub ticket: u64,
	pub result: Result<Done, Failure>,
}

impl EventEmitter<Finished> for Session {}

/// a branch of mine has another name now, for the views that know it by the old one
pub struct Renamed {
	pub from: OsString,
	pub to: OsString,
}

impl EventEmitter<Renamed> for Session {}

/// a branch of mine or a tag is gone, named in full, for the views that have it picked
/// the change says so itself, because an undo can bring it back before git was read anew
pub struct Deleted(pub OsString);

impl EventEmitter<Deleted> for Session {}

/// there is a new branch of mine, for the view that keeps it in sight and goes to one that is checked out
/// said only once git was read anew, because the row that gets picked is in the list of branches from then on
pub struct Made(pub OsString);

impl EventEmitter<Made> for Session {}

/// what git says about the repository was read anew, for the views that show something of it
pub struct Refreshed;

impl EventEmitter<Refreshed> for Session {}

/// git refused something, and its own words are for the window to show
pub struct Refused(pub Failure);

impl EventEmitter<Refused> for Session {}

/// a change stopped on its way, and git waits now for what the working copy shows
pub struct NowWaits;

impl EventEmitter<NowWaits> for Session {}

/// a change in the queue, by its number, with what git answers to the question that comes before it
/// the answer never comes where a question to me takes the place of the change
/// a change of mine holds the session until its end was told, because its window can close before
type Waiting = (u64, vcs::Action, Receiver<Result<(), Failure>>, Option<Entity<Session>>);

impl Session {
	/// how long a change that has ended stays in the list
	const LINGERS: Duration = Duration::from_secs(5);
	/// a check out that runs for longer than this covers the content
	const COVERS: Duration = Duration::from_millis(500);

	pub fn new(repository: impl Into<vcs::Repository>, cx: &mut Context<Self>) -> Self {
		let repository = repository.into();
		let (waiting, asked) = channel::unbounded();
		let (stop, stopped) = channel::bounded(1);
		// each change has its own line
		Self::work(repository.told_elsewhere(), asked, stopped, cx);
		let details = repository.for_details();
		let mut session = Self {
			signatures: Signatures::new(details.clone(), cx),
			repository,
			details,
			status: Loaded::Loading,
			references: Loaded::Loading,
			committer: Loaded::Loading,
			report: None,
			activity: Vec::new(),
			head_moved: false,
			undoable: Undoable::default(),
			describing: None,
			in_progress: Loaded::Loading,
			solved: Vec::new(),
			prepared: None,
			saved: None,
			operation: None,
			revsets: None,
			revsets_written: 0,
			running: None,
			called_off: BTreeSet::new(),
			tickets: 0,
			waiting,
			stop,
			refreshing: None,
			is_asked_for: false,
			updating: None,
			waits_for_others: None,
			asking: None,
			made_branches: Vec::new(),
			missed_some: false,
			read_for: Duration::ZERO,
			watching: None,
			is_out_of_sight: false,
			looked_for: None,
			refused: Vec::new(),
			left_behind: jj::Found::default(),
			looking_back: None,
		};
		// they say who commits here, unless the repository does
		cx.observe_global::<OwnSettingsChanged>(Self::refresh).detach();
		// a program that i take the permission back from in any window must not run here either, whether this one is on
		// screen, put aside or only finishes what it began
		cx.observe_global::<SettingsFile>(Self::take_permissions).detach();
		session.refresh(cx);
		session
	}

	fn take_permissions(&mut self, cx: &mut Context<Self>) {
		self.repository.allow(Settings::current(cx).allowed);
	}

	/// runs the changes one after the other, in the order they were asked for, away from the window
	/// a change of mine is finished even when its window closes, and so are the ones that wait behind it
	fn work(repository: vcs::Repository, asked: Receiver<Waiting>, stopped: Receiver<()>, cx: &mut Context<Self>) {
		let working = cx.spawn(async move |this, cx| {
			while let Ok((ticket, action, answer, _kept)) = asked.recv().await {
				// a stop that came when nothing was running is not meant for this change
				while stopped.try_recv().is_ok() {}
				let Consequences { in_background, can_stop_at_a_conflict, makes_branch, makes_tree, renames, deletes, .. } =
					action.consequences();
				let running = Running { ticket, since: Instant::now() };
				let began = this.update(cx, |this, cx| {
					if this.called_off.remove(&ticket) {
						return false;
					}
					this.running = Some(running);
					cx.notify();
					// drawn again when a check out covers the content
					cx.spawn(async move |this, cx| {
						cx.background_executor().timer(Self::COVERS).await;
						this.update(cx, |_, cx| cx.notify()).ok();
					})
					.detach();
					true
				});
				match began {
					Ok(true) => {}
					Ok(false) => continue,
					Err(_) => break,
				}
				let may_begin = match Runner::unless_stopped(answer.recv(), &stopped, false).await {
					Some(Ok(answer)) => answer,
					None => Err(Failure::Stopped),
					Some(Err(_)) => {
						this
							.update(cx, |this, cx| {
								this.running = None;
								// a question took it out of the list, and what came since can be the answer to that
								// one that is still listed lost its window before it could ask
								if let Some(activity) = this.open_activity(ticket) {
									let reason = Failure::NotAsked(activity.called());
									this.call_off(ticket, reason, cx);
									this.call_off_behind(ticket, cx);
								}
								this.refresh(cx);
							})
							.ok();
						continue;
					}
				};
				let has_begun = may_begin.is_ok();
				let seen = this.read_with(cx, |this, _| {
					let ready = this.references.ready();
					ready.filter(|_| in_background).cloned()
				});
				let seen = seen.ok().flatten();
				let was_there = this.read_with(cx, |this, _| {
					let references = this.references.ready();
					let mut branches = references.iter().flat_map(|all| &all.branches);
					branches.any(|branch| Some(&branch.name) == makes_branch.as_ref())
				});
				let undoable = || {
					let repository = repository.clone();
					cx.background_spawn(async move { repository.undoable().await })
				};
				let before = undoable().await;
				let newest = before.entries.first().copied();
				let result = match may_begin {
					Ok(()) => {
						let (repository, stopped) = (repository.clone(), stopped.clone());
						let acting = async move { repository.apply_until(action, seen, &before, &stopped).await };
						match in_background {
							// it gives way to a change in another window, which must not depend on how busy this one is
							true => smol::spawn(acting).await,
							false => cx.background_spawn(acting).await,
						}
					}
					Err(refusal) => Err(refusal),
				};
				// a hook can fail once the worktree is there, and one that was there before keeps what i ticked
				let was_taken = matches!(result, Err(Failure::NotANewFolder));
				let made_tree = match makes_tree.filter(|_| has_begun && !was_taken) {
					Some(folder) => fs::canonicalize(folder).await.ok(),
					None => None,
				};
				let undoable = undoable().await;
				// a change that never began leaves nothing that waits, and git may hang when it is asked
				let may_wait = !in_background && has_begun && matches!(result, Err(_) | Ok(Done::AppliedWithConflicts { .. }));
				let waits = if may_wait {
					let repository = repository.clone();
					cx.background_spawn(async move { repository.in_progress_now().await }).await.ok().flatten()
				} else {
					None
				};
				this
					.update(cx, |this, cx| {
						// what waited before this change is no part of how it went
						let waits = waits.filter(|waits| this.waits() != Some(waits));
						let in_conflict =
							can_stop_at_a_conflict && waits.as_ref().is_some_and(|waits| waits.stopped == Stopped::Conflict);
						let result = match result {
							// the working copy says it better than git's words about a conflict
							Err(error) if in_conflict && error.is_from_tool() => Err(error.about(Failure::InConflict)),
							result => result,
						};
						this.running = None;
						if let Some(folder) = &made_tree {
							SettingsFile::forget_hooks(folder, cx);
						}
						this.ended(ticket, &result, cx);
						cx.emit(Finished { ticket, result: result.clone() });
						if let Some((from, to)) = renames.filter(|_| result.is_ok()) {
							cx.emit(Renamed { from, to });
						}
						if let Some(deleted) = deletes.filter(|_| result.is_ok()) {
							cx.emit(Deleted(deleted));
						}
						// a hook can fail once the branch is made and checked out, but one that was there is not new
						// where git waits now, as for changes of mine that came back in conflict, the working copy says
						// what to do and stays in sight
						let is_new = result.is_ok() || was_there.is_ok_and(|was_there| !was_there);
						if is_new && waits.is_none() {
							this.made_branches.extend(makes_branch);
						}
						// nothing was built on a fetch that nobody asked for
						if result.is_err() && !in_background {
							this.call_off_behind(ticket, cx);
						}
						let made = undoable.entries.iter().copied();
						let made = made.take_while(|entry| Some(*entry) > newest);
						let made = made.collect::<Vec<_>>();
						this.undoable = undoable;
						match result {
							// the card about the last thing that i did stays, with its undo button
							_ if in_background => {}
							Err(Failure::InConflict) => this.report = None,
							Err(error) => this.report_failure(error, cx),
							Ok(done) => {
								let mut activity = this.activity.iter();
								let activity = activity.find(|activity| activity.ticket == ticket);
								let report = activity.and_then(|activity| Report::of(&done, activity, &made));
								this.report = report.map(Ok);
							}
						}
						if waits.is_some() {
							cx.emit(NowWaits);
						}
						this.refresh(cx);
					})
					.ok();
			}
		});
		working.detach();
	}

	/// asks for a change of the repository and gives back the number under which its end is announced
	pub fn act(&mut self, action: impl Into<vcs::Action>, cx: &mut Context<Self>) -> u64 {
		let (answer, answered) = channel::bounded(1);
		answer.try_send(Ok(())).ok();
		self.queue(action.into(), answered, cx)
	}

	/// asks for a change that waits for an answer before it begins
	#[cfg(test)]
	pub fn act_once_told(
		&mut self,
		action: impl Into<vcs::Action>,
		cx: &mut Context<Self>,
	) -> Sender<Result<(), Failure>> {
		let (answer, answered) = channel::bounded(1);
		self.queue(action.into(), answered, cx);
		answer
	}

	/// fetches without a word from every remote that needs no click of mine for it, unless the last such fetch
	/// still goes on, and says whether there was something to fetch from
	pub fn fetch_in_background(&mut self, cx: &mut Context<Self>) -> bool {
		// a fetch in the background would not begin while the remotes are asked, so the next round makes it
		// in a repository of jj every fetch moves my bookmarks along, so there i ask for each one
		if self.asking.is_some() || self.repository.tool() == Tool::Jj {
			return false;
		}
		let references = self.references.ready();
		let has_remotes = references.is_some_and(|known| !known.fetched_unasked().is_empty());
		if has_remotes && self.background_fetch().is_none() {
			self.act(Action::FetchInBackground, cx);
		}
		has_remotes
	}

	/// asks the remotes which branch is their default and shows it, without a word where that fails
	pub fn ask_for_defaults(&mut self, cx: &mut Context<Self>) {
		let remotes = self.references.ready().map(|known| known.remotes.clone());
		let remotes = remotes.filter(|remotes| !remotes.is_empty());
		let (Some(remotes), None, Some(git)) = (remotes, &self.asking, self.repository.git()) else {
			return;
		};
		let repository = git.told_elsewhere();
		let asking = cx.spawn(async move |this, cx| {
			// it gives way to a change of mine, which must not depend on how busy the window is
			let asking = smol::spawn(async move { repository.ask_for_defaults(&remotes).await });
			let asked = asking.await;
			this
				.update(cx, |this, cx| {
					this.stop_asking(cx);
					if asked.is_ok() {
						this.refresh(cx);
					}
				})
				.ok();
		});
		self.asking = Some((asking, Instant::now()));
		cx.refresh_windows();
	}

	/// since when the remotes are asked which branch is their default
	pub fn asks_since(&self) -> Option<Instant> {
		self.asking.as_ref().map(|(_, since)| *since)
	}

	/// lets go of the question to the remotes, whether they have answered or not
	pub fn stop_asking(&mut self, cx: &mut Context<Self>) {
		self.asking = None;
		cx.refresh_windows();
	}

	/// the number of the fetch that nobody asked for, while it waits or runs
	fn background_fetch(&self) -> Option<u64> {
		let mut activity = self.activity.iter();
		let fetch = activity.find(|activity| activity.reach == Reach::BackgroundFetch && activity.result.is_none());
		fetch.map(|fetch| fetch.ticket)
	}

	/// what an undo that is asked for now takes back, in the words of the undo menu, and nothing while there is
	/// none to take back
	/// without words while a change is not over, because that one is the newest by the time the undo has its turn
	/// an undo of jj only takes back what it names, so there it rests until the change is over
	pub fn undoing(&self) -> Option<&str> {
		match self.is_busy() {
			true => self.repository.git().map(|_| ""),
			false => self.undoable.title.as_deref(),
		}
	}

	/// takes back the newest action, or in a repository of jj the step that the button names, and gives the number
	/// under which its end is announced
	pub fn undo(&mut self, cx: &mut Context<Self>) -> Option<u64> {
		let undo: vcs::Action = match &self.repository {
			vcs::Repository::Git(_) => Action::Undo(None).into(),
			vcs::Repository::Jj(_) => jj::Action::Undo(self.undoing().and(self.undoable.step.clone())?).into(),
		};
		Some(self.act(undo, cx))
	}

	/// lists a change from the moment it was asked for, also while git is asked something first or while it waits
	/// behind another one, and gives it its number
	fn announce(&mut self, action: &vcs::Action, cx: &mut Context<Self>) -> u64 {
		self.tickets += 1;
		let ticket = self.tickets;
		let nothing = References::default();
		let references = self.references.ready().unwrap_or(&nothing);
		let undoing = self.undoing().unwrap_or_default();
		let activity = Activity::new(ticket, action, references, undoing);
		// the sign of a failure in the background is there until the next try with a remote
		if !matches!(activity.reach, Reach::CheckOut | Reach::Index | Reach::Local) {
			self.activity.retain(|known| known.reach != Reach::BackgroundFetch || known.result.is_none());
		}
		self.activity.push(activity);
		cx.notify();
		// every window says what goes on, also the ones that show another repository
		cx.refresh_windows();
		ticket
	}

	/// gives a change its place behind the ones before it, also while git is asked something about it, or what is
	/// asked for meanwhile would run first
	fn queue(&mut self, action: vcs::Action, answer: Receiver<Result<(), Failure>>, cx: &mut Context<Self>) -> u64 {
		let ticket = self.announce(&action, cx);
		// an answer at once, for which the repository is not even read anew
		if action.tool() != self.repository.tool() {
			let refusal = Failure::OnlyIn(action.tool());
			self.call_off(ticket, refusal.clone(), cx);
			self.report_failure(refusal, cx);
			return ticket;
		}
		// a fetch that nobody asked for keeps nothing waiting, and is made another time
		if let Some(fetch) = self.background_fetch().filter(|fetch| *fetch != ticket) {
			self.cancel_activity(fetch, cx);
		}
		let kept = (!action.consequences().in_background).then(|| cx.entity());
		// the queue has no limit and lives as long as the session, so this can't fail
		self.waiting.try_send((ticket, action, answer, kept)).ok();
		ticket
	}

	/// what was asked for after a change was meant to come on top of it, as a push after a switch to another
	/// branch, and must not run on top of something else
	fn call_off_behind(&mut self, ticket: u64, cx: &mut Context<Self>) {
		let behind = self.activity.iter();
		let behind = behind.filter(|known| known.ticket > ticket && known.result.is_none());
		for ticket in behind.map(|known| known.ticket).collect::<Vec<_>>() {
			self.call_off(ticket, Failure::NotStarted, cx);
		}
	}

	/// lets go of a change that still waits, so that it never begins
	fn call_off(&mut self, ticket: u64, reason: Failure, cx: &mut Context<Self>) {
		let Some(activity) = self.open_activity(ticket) else {
			return;
		};
		activity.moves_head = false;
		self.called_off.insert(ticket);
		let result = Err(reason);
		self.ended(ticket, &result, cx);
		cx.emit(Finished { ticket, result });
	}

	/// a change that is not over yet
	fn open_activity(&mut self, ticket: u64) -> Option<&mut Activity> {
		let mut activity = self.activity.iter_mut();
		activity.find(|activity| activity.ticket == ticket && activity.result.is_none())
	}

	/// whether a branch is on its way to being checked out, until git was asked anew what is
	pub fn is_switching_to(&self, branch: &OsStr) -> bool {
		self
			.activity
			.iter()
			.any(|activity| activity.switches_to.as_deref() == Some(branch) && !matches!(activity.result, Some(Err(_))))
	}

	/// asks the tool something for a question and goes on with the answer once it is there
	/// what i asked for goes by its name in the app, and where nobody is left to hear the answer, i am told so
	#[track_caller]
	pub fn look<Opened: Asked, Looking, Found: Send + 'static>(
		this: &WeakEntity<Self>,
		what: &'static str,
		window: &mut Window,
		cx: &mut App,
		look: impl FnOnce(Opened) -> Looking,
		then: impl FnOnce(Found, &mut Window, &mut App) + 'static,
	) where
		Looking: Future<Output = Result<Found, Failure>> + Send + 'static,
	{
		let Ok(folder) = this.read_with(cx, |session, _| session.repository.folder().to_path_buf()) else {
			return;
		};
		let looking = Self::looking(this, what, window, cx, look, then);
		let heard = cx.spawn(async move |cx| {
			if let Err(error) = looking.await {
				cx.update(|cx| Announcement::failed(&folder, &error, cx));
			}
		});
		Gooey::ask_once(this.entity_id(), heard, window, cx);
	}

	/// the same for what goes on however often it is asked for
	/// the window or the session can be gone once git has answered, and what is lost with them is for the caller to
	/// tell
	pub fn looking<Opened: Asked, Looking, Found: Send + 'static>(
		this: &WeakEntity<Self>,
		what: &'static str,
		window: &mut Window,
		cx: &mut App,
		look: impl FnOnce(Opened) -> Looking,
		then: impl FnOnce(Found, &mut Window, &mut App) + 'static,
	) -> Task<Result<(), Failure>>
	where
		Looking: Future<Output = Result<Found, Failure>> + Send + 'static,
	{
		// the repository can have been closed behind a menu or a dialog, and then nothing is left to act on
		let asked = this.update(cx, |session, cx| {
			let opened = Opened::of(&session.repository);
			if opened.is_none() {
				session.report_failure(Failure::OnlyIn(Opened::TOOL), cx);
			}
			opened
		});
		let Ok(Some(repository)) = asked else {
			return Task::ready(Ok(()));
		};
		let this = this.clone();
		let look = cx.background_spawn(look(repository));
		window.spawn(cx, async move |cx| {
			let found = look.await;
			let refused = found.as_ref().err().cloned();
			let heard = cx.update(|window, cx| {
				this.update(cx, |session, _| session.looked_for = Some(what))?;
				match found {
					Ok(found) => then(found, window, cx),
					Err(error) => this.update(cx, |session, cx| session.give_up(error, cx))?,
				}
				this.update(cx, |session, _| session.looked_for = None).ok();
				Ok(())
			});
			let heard = heard.and_then(|heard| heard);
			heard.map_err(|_| refused.unwrap_or(Failure::NotAsked(what)))
		})
	}

	/// says why nothing came of what git was asked something for first, also where i left the repository meanwhile
	pub fn give_up(&mut self, error: Failure, cx: &mut Context<Self>) {
		if self.is_out_of_sight {
			Announcement::failed(self.repository.folder(), &error, cx);
			// the sheet about it opens when i come back, and the card stays until then by itself
			if error.is_from_tool() {
				self.refused.push(error.clone());
			}
		}
		self.report_failure(error, cx);
		// a refusal to run programs brings up the question about them
		self.refresh(cx);
	}

	/// whether a question would open over something else now, and then it is dropped
	/// where git was asked something for it first i am told, because by then i count on what i asked for
	pub fn drops_question(this: &WeakEntity<Self>, window: &mut Window, cx: &mut App) -> bool {
		let is_covered = window.has_active_dialog(cx);
		let drops = this.update(cx, |session, cx| {
			let drops = is_covered || session.is_out_of_sight;
			if let Some(what) = session.looked_for.filter(|_| drops) {
				session.give_up(Failure::NotAsked(what), cx);
			}
			drops
		});
		drops.unwrap_or_default()
	}

	/// opens files in the editor, about which nothing is asked
	pub fn edit(&self, files: Vec<PathBuf>, cx: &mut Context<Self>) {
		let repository = self.repository.clone();
		let opened = cx.background_spawn(async move { repository.open_in_editor(files).await });
		cx.spawn(async move |this, cx| {
			if let Err(error) = opened.await {
				this.update(cx, |session, cx| session.give_up(error, cx)).ok();
			}
		})
		.detach();
	}

	/// asks for a change, and before one that moves the files, while something is not committed, asks first whether
	/// that is put aside
	/// git is asked for it at this moment, because a file can have been changed since the last refresh, while jj keeps
	/// every edit in a change and has nothing to put aside
	pub fn begin(this: &WeakEntity<Self>, action: impl Into<vcs::Action>, window: &mut Window, cx: &mut App) {
		let action = match action.into() {
			vcs::Action::Git(action) => action,
			vcs::Action::Jj(action) => {
				let area = this.read_with(cx, |session, _| session.typed_for(&action)).ok().flatten();
				return match area {
					Some(area) => area.update(cx, |area, cx| area.take_along(action, window, cx)),
					None => Self::acting(this)(action.into(), cx),
				};
			}
		};
		let (answer, answered) = channel::bounded(1);
		let queued = vcs::Action::from(action.clone());
		let queued = this.update(cx, |session, cx| {
			let ticket = session.queue(queued, answered, cx);
			let queued = session.open_activity(ticket);
			(ticket, queued.map_or("", |activity| activity.called()))
		});
		let Ok((ticket, what)) = queued else {
			return;
		};
		let (session, act, asked) = (this.clone(), Self::acting(this), action.clone());
		// a refusal is an answer like the others here, because it ends the change in its turn
		let look = |repository: Repository| async move { Ok(repository.moves_changes(&asked).await) };
		let looking = Self::looking(this, what, window, cx, look, move |moves, window, cx| {
			if moves != Ok(true) {
				answer.try_send(moves.map(|_| ())).ok();
				return;
			}
			let asks = session.update(cx, |session, cx| {
				// stopped while git was asked
				session.open_activity(ticket)?;
				session.activity.retain(|activity| activity.ticket != ticket);
				session.call_off_behind(ticket, cx);
				cx.notify();
				Some(Question::stash(action))
			});
			if let Ok(Some(question)) = asks {
				question.ask(&session, window, cx, move |answer, _, cx| act(answer.action, cx));
			}
		});
		// a window that closes meanwhile ends the change in its turn, which is told like any other failure
		looking.detach();
	}

	/// the fields whose text has to go along when a new change begins on top of the current one, wherever that is
	/// asked for
	fn typed_for(&self, action: &jj::Action) -> Option<Entity<DescribeArea>> {
		let jj::Action::New(target) = action else {
			return None;
		};
		self.describing.as_ref().filter(|_| self.is_current(target))?.upgrade()
	}

	/// whether this is the change of jj that the files on the disk belong to
	pub fn is_current(&self, target: &Target) -> bool {
		let Some(Head::Change { commit, change, .. }) = self.status.ready().map(|status| &status.head) else {
			return false;
		};
		match target {
			Target::Current => true,
			Target::Change(letters) => letters == change,
			Target::Commit(hash) => hash == commit,
			Target::Latest | Target::Bookmark(_) | Target::RemoteBookmark { .. } | Target::Tag(_) => false,
		}
	}

	/// what a yes in a dialog does once nothing is left to ask
	pub(super) fn acting(this: &WeakEntity<Self>) -> impl Fn(vcs::Action, &mut App) + use<> {
		let this = this.clone();
		move |action, cx| {
			this.update(cx, |session, cx| session.act(action, cx)).ok();
		}
	}

	/// begins an action, after a yes where something is left to ask
	pub(super) fn act_after(
		this: &WeakEntity<Self>,
		action: Action,
		question: Option<Question>,
		window: &mut Window,
		cx: &mut App,
	) {
		let act = Self::acting(this);
		match question {
			None => act(action.into(), cx),
			Some(question) => question.ask(this, window, cx, move |answer, _, cx| act(answer.action, cx)),
		}
	}

	/// whether something else may be checked out by now than what git said last
	pub fn moves_head(&self) -> bool {
		self.head_moved || self.unfinished().any(|activity| activity.moves_head)
	}

	/// pushes the checked-out branch without a question where my settings leave none open, and asks otherwise
	/// behind a switch or a new tracking there is nothing to ask yet, because where it goes is only known once the
	/// push has its turn
	pub fn quick_push(this: &WeakEntity<Self>, window: &mut Window, cx: &mut App) {
		let moves =
			this.read_with(cx, |session, _| session.head_moved || session.unfinished().any(|activity| activity.moves_push));
		if moves.is_ok_and(|moves| moves) {
			return Self::begin(this, Action::QuickPush, window, cx);
		}
		let pushed = this.clone();
		let look = |repository: Repository| async move {
			match repository.place_to_push().await {
				Err(Failure::NowhereToPush) => Ok(None),
				push => push.map(Some),
			}
		};
		Self::look(this, "Push", window, cx, look, move |push, window, cx| match push {
			Some(push) => Self::begin(&pushed, Action::Push(push), window, cx),
			None => Self::ask_to_push(&pushed, window, cx),
		});
	}

	/// asks where the checked-out branch is pushed to
	pub fn ask_to_push(this: &WeakEntity<Self>, window: &mut Window, cx: &mut App) {
		let question = this.update(cx, |session, cx| {
			let question = Question::push(session.references.ready()?);
			if question.is_none() {
				session.give_up(Failure::NowhereToPush, cx);
			}
			question
		});
		if let Ok(Some(question)) = question {
			Self::ask(this, question, window, cx);
		}
	}

	/// asks which remote branch gets a commit and what is below it
	pub fn ask_to_push_to(this: &WeakEntity<Self>, commit: String, window: &mut Window, cx: &mut App) {
		let (session, asked) = (this.clone(), commit.clone());
		let look = |repository: Repository| async move { repository.is_built_on("HEAD", &asked).await };
		Self::look(this, "Push", window, cx, look, move |is_mine, window, cx| {
			let question = session.read_with(cx, |session, _| {
				let references = session.references.ready()?;
				// a commit of another branch has nothing to do with what the checked-out one follows
				let followed = is_mine.then(|| references.followed()).flatten();
				Some(Question::push_to(&commit, followed.map(|name| name.to_string_lossy().into_owned())))
			});
			if let Ok(Some(question)) = question {
				Self::ask(&session, question, window, cx);
			}
		});
	}

	/// shows what the remote loses before a push replaces what is there, and pushes at once where that is nothing
	fn ask_to_overwrite(this: &WeakEntity<Self>, push: PushTo, window: &mut Window, cx: &mut App) {
		let session = this.clone();
		let look = |repository: Repository| async move { repository.replaced_by_force_push(&push).await };
		Self::look(this, "Force Push", window, cx, look, move |overwrite, window, cx| {
			let question = Question::force_push(overwrite.clone());
			Self::act_after(&session, Action::ForcePush(overwrite), question, window, cx);
		});
	}

	/// asks a question about this repository, and begins what a yes to it starts
	pub fn ask(this: &WeakEntity<Self>, question: Question, window: &mut Window, cx: &mut App) {
		let references = this.read_with(cx, |session, _| session.references.ready().cloned());
		let question = question.among(references.ok().flatten().unwrap_or_default());
		let (session, this) = (this, this.clone());
		question.ask(session, window, cx, move |answer, window, cx| match answer {
			Answer { action: vcs::Action::Git(Action::Push(push)), forces: true, .. } => {
				Self::ask_to_overwrite(&this, push, window, cx)
			}
			Answer { action: vcs::Action::Git(Action::Rebase(onto, _)), .. } => Self::rebase(&this, onto, window, cx),
			Answer { action: vcs::Action::Git(Action::Reset { to, keeps_changes, .. }), .. } => {
				Self::reset(&this, to, keeps_changes, window, cx)
			}
			answer => Self::begin(&this, answer.action, window, cx),
		});
	}

	/// the check out that has been running for long
	pub fn covering(&self) -> Option<&Activity> {
		let running = self.running.as_ref()?;
		let mut activity = self.activity.iter();
		let activity = activity.find(|activity| activity.ticket == running.ticket)?;
		let covers = activity.reach == Reach::CheckOut && running.since.elapsed() >= Self::COVERS;
		covers.then_some(activity)
	}

	/// the changes that i asked for and that are not over, also the ones that still wait
	pub fn unfinished(&self) -> impl Iterator<Item = &Activity> {
		let activity = self.activity.iter();
		activity.filter(|activity| activity.result.is_none() && activity.reach != Reach::BackgroundFetch)
	}

	/// whether a change that i asked for is not over
	pub fn is_busy(&self) -> bool {
		self.unfinished().next().is_some()
	}

	/// stops the change that is running, as a hook that hangs would otherwise block everything after it
	fn stop(&mut self) {
		self.stop.try_send(()).ok();
	}

	/// what git waits with here, as far as that could be told
	pub fn waits(&self) -> Option<&InProgress> {
		self.in_progress.ready()?.as_ref()
	}

	/// whether a rebase stopped on its way and waits, while which nothing can be merged or rebased
	pub fn rebase_waits(&self) -> bool {
		self.waits().is_some_and(|waits| matches!(waits.operation, Operation::Rebase(_)))
	}

	/// the changed files, of which there are none to show while the status is being read or could not be read
	pub fn files(&self) -> &[FileStatus] {
		self.status.ready().map(|status| status.files.as_slice()).unwrap_or_default()
	}

	/// the files by name, where git lists the ones it doesn't track at the end
	fn sorted_by_name(mut status: Status) -> Status {
		let files = &mut status.files;
		files.sort_by_cached_key(|file| FileStatus::by_name(&file.path));
		status
	}

	/// whether there is still something to call off, which a change that is never stopped has only while it waits
	pub fn can_cancel(&self, activity: &Activity) -> bool {
		activity.result.is_none() && (activity.stops != Stops::Never || self.runs_since(activity.ticket).is_none())
	}

	/// calls a change off: the one that runs is stopped, unless half of it would be worse than all of it, and one that
	/// still waits never starts
	pub fn cancel_activity(&mut self, ticket: u64, cx: &mut Context<Self>) {
		let running = self.running.as_ref();
		if running.is_some_and(|running| running.ticket == ticket) {
			if self.open_activity(ticket).is_none_or(|activity| activity.stops != Stops::Never) {
				self.stop();
			}
		} else {
			let activity = self.open_activity(ticket);
			let moves_push = activity.is_some_and(|activity| activity.moves_push);
			self.call_off(ticket, Failure::Stopped, cx);
			// a push or a commit that was meant for the new branch must not end up on the old one
			if moves_push {
				self.call_off_behind(ticket, cx);
			}
		}
	}

	/// writes down how a change ended, unless that is written down already, and takes it out of the
	/// list a little later
	fn ended(&mut self, ticket: u64, result: &Result<Done, Failure>, cx: &mut Context<Self>) {
		let Some(activity) = self.open_activity(ticket) else {
			return;
		};
		if let Ok(Done::PushedTo(place)) = result {
			activity.what = place.to_string();
		}
		activity.result = Some(result.clone());
		let (in_background, failed) = (activity.reach == Reach::BackgroundFetch, activity.failed());
		self.head_moved |= activity.moves_head;
		cx.notify();
		cx.refresh_windows();
		if in_background && result.is_err() {
			// nobody closes a sheet about it, so the sign stays, and one that gave way leaves none
			if !failed {
				self.activity.retain(|activity| activity.ticket != ticket);
			}
			return;
		}
		// a refusal of git stands in a sheet, and the sign of it stays until that is closed
		// one of a repository that i left says nothing else until i come back
		if matches!(result, Err(error) if error.is_from_tool()) || (failed && self.is_out_of_sight) {
			return;
		}
		cx.spawn(async move |this, cx| {
			cx.background_executor().timer(Self::LINGERS).await;
			this.update(cx, |this, cx| this.forget_activity(ticket, cx)).ok();
		})
		.detach();
	}

	/// has what i called off about the commits in sight looked up when it is next drawn
	pub fn ask_again(this: &Entity<Self>, cx: &mut App) {
		Avatars::ask_again(cx);
		let signatures = this.read(cx).signatures.clone();
		signatures.update(cx, Signatures::ask_again);
	}

	/// takes a change that is over out of the list
	pub fn forget_activity(&mut self, ticket: u64, cx: &mut Context<Self>) {
		self.activity.retain(|activity| activity.ticket != ticket || activity.result.is_none());
		cx.notify();
		cx.refresh_windows();
	}

	/// since when a change runs, and nothing for one that waits or is over
	pub fn runs_since(&self, ticket: u64) -> Option<Instant> {
		let running = self.running.as_ref().filter(|running| running.ticket == ticket);
		running.map(|running| running.since)
	}

	/// the sheet with the words of git was closed, and with it goes what it was about
	pub fn refusal_was_read(&mut self, cx: &mut Context<Self>) {
		self.activity.retain(|activity| !matches!(&activity.result, Some(Err(error)) if error.is_from_tool()));
		cx.notify();
		cx.refresh_windows();
	}

	/// goes on out of sight, where nothing opens about it and nobody hears of what is written in it
	pub fn leave(&mut self) {
		self.stop_watching();
		self.waits_for_others = None;
		self.is_out_of_sight = true;
	}

	/// goes on after the repository was out of sight, and shows what git refused meanwhile
	pub fn come_back(&mut self, cx: &mut Context<Self>) {
		self.is_out_of_sight = false;
		// what git had no word in stands in the card, and its line only stayed for as long as that was out of sight
		self.activity.retain(|activity| match &activity.result {
			Some(Err(error)) => activity.reach == Reach::BackgroundFetch || error.is_from_tool(),
			_ => true,
		});
		self.signatures.update(cx, Signatures::forget);
		self.watch(cx);
		self.refresh(cx);
		let unread = self.activity.iter().find_map(|activity| {
			let error = activity.result.as_ref()?.as_ref().err()?;
			let is_mine = activity.reach != Reach::BackgroundFetch;
			(is_mine && error.is_from_tool()).then(|| error.clone())
		});
		for error in mem::take(&mut self.refused).into_iter().chain(unread) {
			cx.emit(Refused(error));
		}
	}

	/// says what went wrong with something that i did, in place of the card about what i did before it
	pub fn report_failure(&mut self, error: Failure, cx: &mut Context<Self>) {
		self.report = None;
		self.explain(error, cx);
	}

	/// shows a refusal of git in a sheet with its own words, and what gooey itself has to say in the card where the
	/// changes report
	/// the card about the last thing that i did stays beside a sheet, with its undo button, which is what a fetch in
	/// the background needs
	pub fn explain(&mut self, error: Failure, cx: &mut Context<Self>) {
		match error.is_from_tool() {
			true => cx.emit(Refused(error)),
			false => self.report = Some(Err(error)),
		}
		cx.notify();
	}

	pub fn dismiss_report(&mut self, cx: &mut Context<Self>) {
		self.report = None;
		cx.notify();
	}

	/// the programs this repository has come to name since it was opened, which need my permission before anything is read
	pub fn asks_for(&self) -> Option<&Allowed> {
		match (&self.status, &self.saved) {
			(Loaded::Failed(Failure::NamesPrograms(asked)), _)
			| (_, Some(Err(HeldBack::Failed(Failure::NamesPrograms(asked))))) => Some(asked),
			_ => None,
		}
	}

	/// refreshes by itself from now on when something is written in the repository, until it is put aside
	pub fn watch(&mut self, cx: &mut Context<Self>) {
		if self.watching.is_some() {
			return;
		}
		let (changed, changes) = channel::bounded(1);
		let watching = cx.background_spawn(self.repository.clone().watch(changed));
		self.watching = Some(cx.spawn(async move |this, cx| {
			while changes.recv().await.is_ok() {
				let looked = this.update(cx, |this, cx| {
					this.look_again(cx);
					this.read_for
				});
				let Ok(pause) = looked else {
					return;
				};
				// where something is written all the time, git reads for half of the time at most
				Timer::after(pause).await;
			}
			// the folder can't be watched, as one that is gone, and is tried again when i come back to the window
			drop(watching);
			this.update(cx, |this, _| this.watching = None).ok();
		}));
	}

	pub fn stop_watching(&mut self) {
		self.watching = None;
	}

	/// refreshes because something may have changed, or once more right after the refresh that is running
	/// a change that moves files is followed by a refresh of its own and shows nothing of what is half done
	pub fn look_again(&mut self, cx: &mut Context<Self>) {
		let running = self.running.as_ref();
		let mut activity = self.activity.iter();
		let running = running.and_then(|running| activity.find(|activity| activity.ticket == running.ticket));
		let goes_over_the_network =
			|activity: &Activity| matches!(activity.reach, Reach::Fetch | Reach::BackgroundFetch | Reach::Push);
		// what a command of jj writes can only be read well once it is done, because a look at it saves first
		let is_read_meanwhile = |activity| self.repository.git().is_some() && goes_over_the_network(activity);
		if !running.is_none_or(is_read_meanwhile) {
			return;
		}
		if self.refreshing.is_some() {
			self.missed_some = true;
		} else {
			self.refresh(cx);
		}
	}

	/// brings the files of a workspace up to what its change holds by now, and reads it anew
	pub fn update_stale(&mut self, cx: &mut Context<Self>) {
		let vcs::Repository::Jj(jj) = &self.repository else {
			return;
		};
		// a second click has nothing to add
		if self.updating.is_some() {
			return;
		}
		let jj = jj.clone();
		self.updating = Some(cx.spawn(async move |this, cx| {
			let updated = cx.background_spawn(async move { jj.update_stale().await }).await;
			this
				.update(cx, |this, cx| {
					this.updating = None;
					if let Err(error) = updated {
						this.report_failure(error, cx);
					}
					this.refresh_as_asked(cx);
				})
				.ok();
		}));
	}

	/// says what a save took, and saves as soon as what was in the way is done: the jj of somebody else, or the app
	/// itself for another window
	fn hear_of_save(&mut self, cx: &mut Context<Self>) {
		self.waits_for_others = None;
		match &self.saved {
			Some(Ok(saved)) => {
				if let Some(words) = saved.told() {
					let folder = self.repository.folder().to_path_buf();
					let key = format!("saved {}", folder.display());
					Activities::tell(key, IconName::RefreshCw, words, folder, cx);
				}
			}
			// one out of sight is read anyway once i come back to it
			Some(Err(HeldBack::OtherJj(others))) if !self.is_out_of_sight => {
				let others = others.clone();
				self.waits_for_others = Some(cx.spawn(async move |this, cx| {
					cx.background_spawn(async move { others.gone().await }).await;
					// it only was in the way of a save that the app does by itself or that i asked for
					this.update(cx, Self::refresh_as_asked).ok();
				}));
			}
			Some(Err(HeldBack::Busy)) if !self.is_out_of_sight => {
				let vcs::Repository::Jj(jj) = self.repository.clone() else {
					return;
				};
				self.waits_for_others = Some(cx.spawn(async move |this, cx| {
					// where it can't be told, the next refresh says why
					cx.background_spawn(async move { jj.until_free().await }).await.ok();
					this.update(cx, Self::refresh_as_asked).ok();
				}));
			}
			_ => {}
		}
	}

	/// a refresh that i ask for, which saves my files in a repository of jj whatever keeps the app from it by itself
	pub fn refresh_as_asked(&mut self, cx: &mut Context<Self>) {
		self.is_asked_for = true;
		self.refresh(cx);
	}

	/// takes over what jj says about its revsets right after the app has written them
	pub fn take_revsets(&mut self, revsets: jj::Revsets, cx: &mut Context<Self>) {
		self.revsets = Some(revsets);
		self.revsets_written += 1;
		self.refresh(cx);
		cx.notify();
	}

	/// a newer refresh replaces a running one, because only the latest answer is worth showing
	pub fn refresh(&mut self, cx: &mut Context<Self>) {
		// with jj a refresh also saves, and what came of that is said only once
		if self.refreshing.is_some() && self.repository.git().is_none() {
			self.missed_some = true;
			return;
		}
		let repository = self.repository.clone();
		let is_asked_for = mem::take(&mut self.is_asked_for);
		let revsets_written = self.revsets_written;
		let began = Instant::now();
		self.missed_some = false;
		self.refreshing = Some(cx.spawn(async move |this, cx| {
			let read = async move {
				match repository {
					vcs::Repository::Git(git) => (git.reading().await, None, None),
					vcs::Repository::Jj(jj) => {
						let jj::Reading { status, references, operation, undoable, revsets, saved } =
							jj.reading(is_asked_for).await;
						(git::Reading::of_another_tool(status, references, undoable), operation.ok(), Some((saved, revsets)))
					}
				}
			};
			let (read, operation, of_jj) = cx.background_spawn(read).await;
			// the window may have closed while git was running, and then nobody needs the answer
			this
				.update(cx, |this, cx| {
					this.status = read.status.map(Self::sorted_by_name).into();
					this.references = read.references.into();
					this.committer = read.committer.into();
					let (saved, revsets) = of_jj.unzip();
					(this.operation, this.saved) = (operation, saved);
					if let Some(revsets) = revsets.flatten().filter(|_| this.revsets_written == revsets_written) {
						this.revsets = Some(revsets);
					}
					this.hear_of_save(cx);
					this.look_back(cx);
					this.undoable = read.undoable;
					this.in_progress = read.in_progress.into();
					this.solved = read.solved;
					let ends_in_a_commit = match this.waits() {
						Some(waits) => waits.operation.ends_in_a_commit(),
						// a squash and a pick that only stages leave nothing but the message once they are solved, and
						// one that was left behind before is about something else
						None => this.prepared.is_some(),
					};
					this.prepared = read.prepared.filter(|_| ends_in_a_commit);
					// what is checked out now shows by itself
					let activity = this.activity.iter_mut();
					for over in activity.filter(|activity| activity.result.is_some()) {
						over.switches_to = None;
					}
					this.head_moved = false;
					this.refreshing = None;
					this.read_for = began.elapsed();
					cx.emit(Refreshed);
					for name in mem::take(&mut this.made_branches) {
						cx.emit(Made(name));
					}
					cx.notify();
					if mem::take(&mut this.missed_some) {
						this.look_again(cx);
					}
				})
				.ok();
		}));
	}
}

#[cfg(test)]
pub use tests::Opened;

#[cfg(test)]
mod tests {
	use {
		super::{Activities, Activity, Deleted, Finished, Refreshed, Refused, Report, Session, Stops},
		crate::{
			command::{Effect, Invocation},
			git::{
				Action, AtStake, Done, FetchFrom, Hooks, Lands, MergeCommit, NewBranch, NewPattern, NewTag, NewWorktree,
				OwnCommits, PatternFile, Pick, PullFrom, PushTo, Reach, Remote, Risk, SharedBranch, Side, SignOff, Solution,
				Stopped, TreeBranch, Upto,
			},
			jj::{self, HeldBack, Saved, Target},
			sandbox::Sandbox,
			vcs::{self, Failure, FileState, Head, LineKind, Place, References, Tool, Undoable},
		},
		gpui::{AppContext, Empty, Entity, TestAppContext},
		gpui_component::{Root, WindowExt},
		std::{
			cell::{Cell, RefCell},
			ffi::{OsStr, OsString},
			fs,
			net::TcpListener,
			path::{Path, PathBuf},
			rc::Rc,
			thread,
			time::{Duration, Instant},
		},
	};

	/// an open repository without a window, and what its session said
	pub struct Opened {
		pub cx: TestAppContext,
		pub session: Entity<Session>,
		ended: Rc<RefCell<Vec<Finished>>>,
		refused: Rc<RefCell<usize>>,
	}

	impl Opened {
		pub fn new(sandbox: &Sandbox, folder: &Path) -> Self {
			Self::with(sandbox.open(folder))
		}

		pub fn with(repository: impl Into<vcs::Repository>) -> Self {
			let mut cx = TestAppContext::single();
			let session = cx.new(|cx| Session::new(repository, cx));
			let ended = Rc::new(RefCell::new(Vec::new()));
			let refused = Rc::new(RefCell::new(0));
			let (endings, refusals) = (Rc::clone(&ended), Rc::clone(&refused));
			cx.update(|cx| {
				cx.subscribe(&session, move |_, finished: &Finished, _| {
					endings.borrow_mut().push(Finished { ticket: finished.ticket, result: finished.result.clone() });
				})
				.detach();
				cx.subscribe(&session, move |_, _: &Refused, _| *refusals.borrow_mut() += 1).detach();
			});
			let mut opened = Self { cx, session, ended, refused };
			opened.until(|session| session.references.ready().is_some());
			opened
		}

		/// waits for git, which runs outside of the clock of the test
		pub fn until(&mut self, done: impl Fn(&Session) -> bool) {
			let began = Instant::now();
			loop {
				self.cx.run_until_parked();
				if self.session.read_with(&self.cx, |session, _| done(session)) {
					return;
				}
				assert!(began.elapsed() < Duration::from_secs(60), "never done");
				thread::sleep(Duration::from_millis(5));
			}
		}

		pub fn act(&mut self, action: Action) -> u64 {
			self.session.update(&mut self.cx, |session, cx| session.act(action, cx))
		}

		/// asks for some actions of git in a repository of jj, each of which is over at once and has run nothing
		pub fn refuses(&mut self, sandbox: &Sandbox, actions: impl IntoIterator<Item = Action>) {
			let commands = sandbox.entries().len();
			for action in actions {
				let words = format!("{action:?}");
				let ticket = self.act(action);
				self.cx.run_until_parked();
				let ended = self.ended.borrow().iter().find(|ended| ended.ticket == ticket).map(|ended| ended.result.clone());
				assert_eq!(ended, Some(Err(Failure::OnlyIn(Tool::Git))), "{words}");
				assert_eq!(self.report(), Some(Err(Failure::OnlyIn(Tool::Git))), "{words}");
			}
			assert_eq!(sandbox.entries().len(), commands);
		}

		/// how a change ended
		pub fn result(&mut self, ticket: u64) -> Result<Done, Failure> {
			let ended = Rc::clone(&self.ended);
			let find = move || {
				let ended = ended.borrow();
				let ending = ended.iter().find(|ended| ended.ticket == ticket);
				ending.map(|ending| ending.result.clone())
			};
			let has_ended = find.clone();
			self.until(move |_| has_ended().is_some());
			find().expect("it ended")
		}

		fn report(&self) -> Option<Result<Report, Failure>> {
			self.session.read_with(&self.cx, |session, _| session.report.clone())
		}

		/// the kinds and the words of the lines in the sidebar
		fn listed(&self) -> Vec<(Reach, String)> {
			self
				.session
				.read_with(&self.cx, |session, _| session.activity.iter().map(|line| (line.reach, line.summary())).collect())
		}

		/// begins a fetch in the background from a server that takes the connection and never says a word, for as
		/// long as what this gives back is kept
		pub fn hanging(sandbox: &Sandbox, folder: &Path) -> (Self, u64, impl Sized + use<>) {
			let server = TcpListener::bind("127.0.0.1:0").expect("a free local port");
			let address = server.local_addr().expect("the address of the port");
			sandbox.set(folder, "remote.origin.url", format!("git://{address}/x"));
			let mut opened = Self::new(sandbox, folder);
			let fetch = opened.act(Action::FetchInBackground);
			server.set_nonblocking(true).expect("a port that is asked");
			let connected = RefCell::new(None);
			opened.until(|_| {
				let connection = server.accept().ok();
				let mut connected = connected.borrow_mut();
				*connected = connected.take().or(connection);
				connected.is_some()
			});
			(opened, fetch, (server, connected))
		}

		pub fn branch(name: &str) -> Action {
			Action::CreateBranch(NewBranch {
				name: OsString::from(name),
				start: OsString::from("main"),
				tracks: false,
				checks_out: false,
			})
		}
	}

	impl Sandbox {
		/// a repository on main with a branch named topic, each with a commit that its remote doesn't have, where a
		/// switch makes the first file that this returns and is held up until the second one is there
		/// git moves to the other branch only once all files are written
		pub fn with_slow_switch(&self, name: &str) -> (PathBuf, PathBuf, PathBuf) {
			let (folder, _) = self.with_remote(name);
			self.git(&folder, &["switch", "--quiet", "--create", "topic"]);
			let publish = ["push", "--quiet", "--set-upstream", "origin", "topic"];
			assert!(self.git(&folder, &publish).succeeded());
			self.commit(&folder, "file", "topic\n");
			self.git(&folder, &["switch", "--quiet", "main"]);
			self.commit(&folder, "untouched", "mine\n");
			let attributes = folder.join(".git/info");
			fs::create_dir_all(&attributes).expect("a folder");
			fs::write(attributes.join("attributes"), "file filter=slow\n").expect("written");
			let [began, goes_on] = ["began", "goes on"].map(|name| self.root().join(name));
			self.with_my_config(&format!(
				"[filter \"slow\"]\n\tsmudge = \"touch '{}'; {}; cat\"\n",
				began.display(),
				Self::waits_for(&goes_on)
			));
			(folder, began, goes_on)
		}
	}

	#[test]
	fn fetch_in_background_test_undo_after_it_takes_back_the_commit_that_i_made_before_it() {
		let sandbox = Sandbox::new();
		let (folder, elsewhere) = sandbox.with_remote("undone");
		let start = sandbox.text(&folder, &["rev-parse", "main"]);
		fs::write(folder.join("file"), "mine\n").expect("written");
		sandbox.git(&folder, &["add", "--all"]);
		let theirs = sandbox.pushed_from(&elsewhere, "file", "theirs\n");
		let mut opened = Opened::new(&sandbox, &folder);
		let commit = opened.act(Action::Commit(String::from("Mine"), SignOff::No, Hooks::Run));
		opened.result(commit).expect("a commit");
		opened.cx.run_until_parked();
		let said = opened.report();
		assert!(matches!(said, Some(Ok(_))), "{said:?}");
		let fetch = opened.act(Action::FetchInBackground);
		let fetched = opened.result(fetch);
		assert!(matches!(fetched, Ok(Done::Found(_))), "{fetched:?}");
		assert_eq!(opened.report(), said, "the undo button went away");
		let undo = opened.act(Action::Undo(None));
		assert_eq!(opened.result(undo), Ok(Done::Undone(String::from("Commit \u{201c}Mine\u{201d}"))));
		assert_eq!(sandbox.text(&folder, &["rev-parse", "main"]), start);
		assert_eq!(sandbox.text(&folder, &["rev-parse", "origin/main"]), theirs);
	}

	#[test]
	fn fetch_in_background_test_failure_opens_nothing_and_its_sign_stays_until_the_next_try() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("quiet");
		let remote = sandbox.root().join("quiet.git");
		let away = sandbox.root().join("away");
		fs::rename(&remote, &away).expect("moved");
		let mut opened = Opened::new(&sandbox, &folder);
		let branch = opened.act(Opened::branch("topic"));
		opened.result(branch).expect("a branch");
		let said = opened.report();
		let fetch = opened.act(Action::FetchInBackground);
		let fetched = opened.result(fetch);
		assert!(matches!(fetched, Err(Failure::Refused(_))), "{fetched:?}");
		assert_eq!((opened.report(), *opened.refused.borrow()), (said, 0));
		opened.cx.executor().advance_clock(Duration::from_secs(60));
		opened.cx.run_until_parked();
		let sign = String::from("Fetch failed: origin");
		assert_eq!(opened.listed(), [(Reach::BackgroundFetch, sign)]);
		fs::rename(&away, &remote).expect("moved back");
		let fetch = opened.act(Action::FetchInBackground);
		assert_eq!(opened.result(fetch), Ok(Done::Quietly));
		let fetched = String::from("Fetched origin");
		assert_eq!(opened.listed(), [(Reach::BackgroundFetch, fetched)]);
	}

	#[test]
	fn explain_test_look_at_a_failed_fetch_in_the_background_leaves_the_card_with_its_undo() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("explained");
		let remote = sandbox.root().join("explained.git");
		fs::remove_dir_all(remote).expect("removed");
		let mut opened = Opened::new(&sandbox, &folder);
		let branch = opened.act(Opened::branch("topic"));
		opened.result(branch).expect("a branch");
		let said = opened.report();
		assert!(matches!(said, Some(Ok(_))), "{said:?}");
		let fetch = opened.act(Action::FetchInBackground);
		let error = opened.result(fetch).expect_err("no remote");
		opened.session.update(&mut opened.cx, |session, cx| {
			session.explain(error, cx);
			assert_eq!(session.report, said);
			// what gooey itself has to say has no sheet
			session.explain(Failure::NotStarted, cx);
		});
		opened.cx.run_until_parked();
		assert_eq!(*opened.refused.borrow(), 1);
		assert_eq!(opened.report(), Some(Err(Failure::NotStarted)));
	}

	#[test]
	fn look_again_test_many_during_a_refresh_are_answered_by_one_more_that_sees_the_newest() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("again", &[("file", b"1\n")]);
		let mut opened = Opened::new(&sandbox, &folder);
		let refreshed = Rc::new(RefCell::new(0));
		let count = Rc::clone(&refreshed);
		let session = opened.session.clone();
		opened.cx.update(|cx| {
			cx.subscribe(&session, move |_, _: &Refreshed, _| *count.borrow_mut() += 1).detach();
		});
		opened.session.update(&mut opened.cx, |session, cx| {
			for _ in 0..5 {
				session.look_again(cx);
			}
		});
		fs::write(folder.join("new"), "x").expect("written");
		let seen = Rc::clone(&refreshed);
		opened.until(move |_| *seen.borrow() == 2);
		assert_eq!(opened.session.read_with(&opened.cx, |session, _| session.files().len()), 1);
		thread::sleep(Duration::from_secs(1));
		opened.cx.run_until_parked();
		assert_eq!(*refreshed.borrow(), 2);
	}

	#[test]
	fn watch_test_edit_shows_by_itself_and_nothing_once_it_was_put_aside() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("watched", &[("file", b"1\n")]);
		let mut opened = Opened::new(&sandbox, &folder);
		opened.session.update(&mut opened.cx, Session::watch);
		// the watcher starts beside everything else, so the file is written until it was heard
		let began = Instant::now();
		while opened.session.read_with(&opened.cx, |session, _| session.files().is_empty()) {
			// macos tells late of what is written while many builds run
			assert!(began.elapsed() < Duration::from_secs(300), "never shown");
			fs::write(folder.join("file"), format!("{:?}\n", began.elapsed())).expect("written");
			opened.cx.run_until_parked();
			thread::sleep(Duration::from_millis(200));
		}
		opened.session.update(&mut opened.cx, |session, _| session.stop_watching());
		opened.until(|session| session.refreshing.is_none());
		let before = sandbox.entries().len();
		fs::write(folder.join("later"), "x").expect("written");
		thread::sleep(Duration::from_secs(3));
		opened.cx.run_until_parked();
		assert_eq!(sandbox.entries().len(), before);
	}

	#[test]
	fn come_back_test_refusal_that_nobody_read_is_shown_again_and_no_other_end() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("aside", &[("file", b"1\n")]);
		Sandbox::with_hook(&folder, "pre-commit", "exit 1");
		let mut opened = Opened::new(&sandbox, &folder);
		let refusals = |opened: &mut Opened| {
			opened.session.update(&mut opened.cx, Session::come_back);
			opened.cx.run_until_parked();
			opened.refused.take()
		};
		assert_eq!(refusals(&mut opened), 0);
		fs::write(folder.join("file"), "2\n").expect("written");
		let staged = opened.act(Action::StageAll);
		opened.result(staged).expect("staged");
		opened.refused.take();
		assert_eq!(refusals(&mut opened), 0);
		let commit = opened.act(Action::Commit(String::from("no"), SignOff::No, Hooks::Run));
		opened.result(commit).expect_err("the hook says no");
		opened.refused.take();
		assert_eq!(refusals(&mut opened), 1);
		opened.session.update(&mut opened.cx, Session::refusal_was_read);
		assert_eq!(refusals(&mut opened), 0);
	}

	#[test]
	fn ended_test_failure_in_a_repository_that_i_left_stays_until_i_come_back_to_its_card() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("away", &[("file", b"1\n")]);
		let mut opened = Opened::new(&sandbox, &folder);
		// gooey itself says no to this one, for which a card opens and no sheet
		let nothing = || Action::Stage(vec![PathBuf::from("nowhere")]);
		let lines = |opened: &mut Opened| {
			opened.cx.executor().advance_clock(Session::LINGERS);
			opened.cx.run_until_parked();
			opened.listed().len()
		};
		let here = opened.act(nothing());
		let error = opened.result(here).expect_err("no such file");
		let is_from_git = error.is_from_tool();
		opened.session.update(&mut opened.cx, Session::refusal_was_read);
		assert_eq!(lines(&mut opened), 0);
		opened.session.update(&mut opened.cx, |session, _| session.leave());
		let away = opened.act(nothing());
		opened.result(away).expect_err("no such file");
		assert_eq!(lines(&mut opened), 1);
		opened.session.update(&mut opened.cx, Session::come_back);
		// the sheet with the words of git is still to be closed
		assert_eq!(lines(&mut opened), usize::from(is_from_git));
		assert!(matches!(opened.report(), Some(Err(_))) || is_from_git);
		opened.session.update(&mut opened.cx, |session, cx| session.forget_activity(away, cx));
		assert_eq!(lines(&mut opened), 0);
	}

	#[test]
	fn report_failure_test_refusal_of_what_i_did_takes_the_card_about_what_i_did_before_away() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("refused");
		let mut opened = Opened::new(&sandbox, &folder);
		let branch = opened.act(Opened::branch("topic"));
		opened.result(branch).expect("a branch");
		assert!(matches!(opened.report(), Some(Ok(_))));
		fs::remove_dir_all(sandbox.root().join("refused.git")).expect("removed");
		let fetch = opened.act(Action::FetchInBackground);
		let error = opened.result(fetch).expect_err("no remote");
		opened.session.update(&mut opened.cx, |session, cx| session.report_failure(error, cx));
		opened.cx.run_until_parked();
		assert_eq!(*opened.refused.borrow(), 1);
		assert_eq!(opened.report(), None);
	}

	#[test]
	fn undoing_test_fetch_in_the_background_leaves_the_undo_its_name_and_shows_nothing_but_its_line() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("named", &[("file", b"1\n")]);
		fs::write(folder.join("file"), "2\n").expect("written");
		sandbox.apply(&folder, Action::StageAll).expect("staged");
		let (opened, _, _server) = Opened::hanging(&sandbox, &folder);
		opened.session.read_with(&opened.cx, |session, _| {
			assert_eq!(session.undoing(), Some("Stage file"));
			assert!(!session.is_busy());
			assert!(session.covering().is_none());
			assert_eq!(session.report, None);
		});
		let line = String::from("Fetching origin");
		assert_eq!(opened.listed(), [(Reach::BackgroundFetch, line)]);
	}

	#[test]
	fn fetch_in_background_test_remote_that_would_write_into_my_branches_is_not_asked_and_not_named() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("left out");
		let everything = "+refs/heads/*:refs/heads/*";
		sandbox.git(&folder, &["config", "remote.origin.fetch", everything]);
		let line = |opened: &mut Opened| {
			let session = opened.session.clone();
			let begins = opened.cx.update(|cx| session.update(cx, |session, cx| session.fetch_in_background(cx)));
			let line = opened.listed().pop().map(|(_, line)| line);
			begins.then_some(line).flatten()
		};
		let mut opened = Opened::new(&sandbox, &folder);
		assert_eq!(line(&mut opened), None);
		opened.cx.run_until_parked();
		assert_eq!(sandbox.fetches(), 0);
		for (remote, words) in [("one", "Fetching one"), ("two", "Fetching 2 remotes")] {
			sandbox.git(&folder, &["remote", "add", remote, "../left out.git"]);
			let mut opened = Opened::new(&sandbox, &folder);
			assert_eq!(line(&mut opened).as_deref(), Some(words));
		}
	}

	#[test]
	fn begin_test_fetch_in_the_background_that_hangs_gives_way_to_a_switch_as_well() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("switched");
		let (mut opened, fetch, _server) = Opened::hanging(&sandbox, &folder);
		let session = opened.session.downgrade();
		opened.cx.add_empty_window().update(|window, cx| {
			let switch = Action::Switch(OsString::from("other"));
			Session::begin(&session, switch, window, cx);
		});
		assert_eq!(opened.result(fetch), Err(Failure::Stopped));
		opened.until(|session| session.report.is_some());
		assert_eq!(sandbox.text(&folder, &["branch", "--show-current"]), "other");
	}

	#[test]
	fn rebase_test_fetch_in_the_background_gives_way_and_a_conflict_opens_no_sheet_and_waits() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("stops");
		sandbox.commit(&folder, "file", "mine\n");
		let (mut opened, fetch, _server) = Opened::hanging(&sandbox, &folder);
		let session = opened.session.clone();
		opened.cx.update(|cx| {
			let onto = OsString::from("refs/heads/other");
			session.update(cx, |session, cx| session.act(Action::Rebase(onto, Risk::Main), cx));
		});
		assert_eq!(opened.result(fetch), Err(Failure::Stopped));
		opened.until(Session::rebase_waits);
		// the working copy says it, also to somebody who comes back to it later
		opened.session.update(&mut opened.cx, Session::come_back);
		opened.cx.run_until_parked();
		assert_eq!(opened.refused.take(), 0);
		assert_eq!(opened.report(), None);
	}

	#[test]
	fn fetch_in_background_test_rebase_that_waits_goes_on_waiting_as_it_was() {
		let sandbox = Sandbox::new();
		let (folder, elsewhere) = sandbox.with_remote("waits");
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "other"]);
		sandbox.commit(&folder, "file", "theirs\n");
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		sandbox.commit(&folder, "file", "mine\n");
		let rebase = Action::Rebase(OsString::from("refs/heads/other"), Risk::Main);
		let stopped = sandbox.apply(&folder, rebase);
		assert_eq!(stopped, Err(Failure::InConflict));
		let pushed = sandbox.pushed_from(&elsewhere, "new", "1\n");
		let branches = || sandbox.text(&folder, &["for-each-ref", "refs/heads"]);
		let before = (sandbox.snapshot(&folder), branches());
		let mut opened = Opened::new(&sandbox, &folder);
		let fetch = opened.act(Action::FetchInBackground);
		opened.result(fetch).expect("fetched");
		assert_eq!(sandbox.text(&folder, &["rev-parse", "origin/main"]), pushed);
		assert_eq!((sandbox.snapshot(&folder), branches()), before);
		opened.until(Session::rebase_waits);
	}

	#[test]
	fn work_test_conflict_of_every_kind_of_change_opens_no_sheet_and_offers_the_words_of_git() {
		for name in ["merge", "squash", "pick", "staged pick", "revert", "pull"] {
			let sandbox = Sandbox::new();
			let folder = sandbox.with_two_sides(name);
			let topic = OsString::from("refs/heads/topic");
			let theirs = sandbox.text(&folder, &["rev-parse", "topic~1"]);
			let pick = |lands| Action::CherryPick(vec![OsString::from(&theirs)], lands);
			let action = match name {
				"merge" => Action::Merge(topic.clone(), MergeCommit::WhenNeeded),
				"squash" => Action::Merge(topic.clone(), MergeCommit::Never),
				"pick" => pick(Lands::Committed),
				"staged pick" => pick(Lands::Staged),
				"revert" => Action::Revert(OsString::from("main~1"), Lands::Committed),
				_ => {
					sandbox.set(&folder, "remote.origin.url", ".");
					let every = "+refs/heads/*:refs/remotes/origin/*";
					sandbox.set(&folder, "remote.origin.fetch", every);
					sandbox.set(&folder, "pull.rebase", "false");
					let place = Place { remote: OsString::from("origin"), branch: OsString::from("refs/heads/topic") };
					Action::Pull(PullFrom { place: Some(place), ..PullFrom::default() })
				}
			};
			if name == "revert" {
				sandbox.commit(&folder, "file", "later\n");
			}
			let mut opened = Opened::new(&sandbox, &folder);
			opened.until(|session| session.status.ready().is_some());
			let ticket = opened.act(action);
			let result = opened.result(ticket);
			assert_eq!(result, Err(Failure::InConflict), "{name}");
			opened.until(|session| session.waits().is_some());
			assert_eq!((opened.refused.take(), opened.report()), (0, None), "{name}");
			opened.session.read_with(&opened.cx, |session, _| {
				let waits = session.waits().expect("it waits");
				assert_eq!(waits.files[0].0, Path::new("file"), "{name}");
				let prepared = session.prepared.clone().expect("a message");
				let (words, _) = prepared.split_once('\n').expect("a line");
				let wanted = match name {
					"merge" | "pull" => "Merge branch 'topic'",
					"squash" => "Squashed commit of the following:",
					"revert" => "Revert \"commit\"",
					_ => "commit",
				};
				assert_eq!(words, wanted, "{name}");
				assert!(!prepared.contains("Conflicts"), "{name}: {prepared}");
			});
		}
	}

	#[test]
	fn work_test_change_behind_one_that_failed_or_was_stopped_never_runs_and_the_next_one_does() {
		for is_stopped in [false, true] {
			let sandbox = Sandbox::new();
			let folder = sandbox.committed("queue", &[("file", b"1\n")]);
			fs::write(folder.join("file"), "2\n").expect("written");
			sandbox.git(&folder, &["add", "file"]);
			let (began, goes_on) = (sandbox.root().join("began"), sandbox.root().join("goes on"));
			let hook = format!("touch '{}'\n{}\nexit 1", began.display(), Sandbox::waits_for(&goes_on));
			Sandbox::with_hook(&folder, "pre-commit", &hook);
			let mut opened = Opened::new(&sandbox, &folder);
			let commit = opened.act(Action::Commit(String::from("refused"), SignOff::No, Hooks::Run));
			let behind = opened.act(Opened::branch("behind"));
			opened.until(|_| began.exists());
			if is_stopped {
				opened.session.update(&mut opened.cx, |session, cx| {
					session.cancel_activity(commit, cx);
				});
			} else {
				fs::write(&goes_on, "").expect("written");
			}
			let refused = opened.result(commit);
			assert_eq!(refused == Err(Failure::Stopped), is_stopped, "{refused:?}");
			assert!(refused.is_err(), "{refused:?}");
			assert_eq!(opened.result(behind), Err(Failure::NotStarted));
			let next = opened.act(Opened::branch("next"));
			assert!(opened.result(next).is_ok(), "{is_stopped}");
			let names = ["for-each-ref", "--format=%(refname:short)", "refs/heads"];
			assert_eq!(sandbox.text(&folder, &names), "main\nnext", "{is_stopped}");
		}
	}

	#[test]
	fn cancel_activity_test_change_that_still_waits_is_said_to_be_over_and_never_runs() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("called off", &[("file", b"1\n")]);
		fs::write(folder.join("file"), "2\n").expect("written");
		sandbox.git(&folder, &["add", "file"]);
		let goes_on = sandbox.root().join("goes on");
		let waits = Sandbox::waits_for(&goes_on);
		Sandbox::with_hook(&folder, "pre-commit", &waits);
		let mut opened = Opened::new(&sandbox, &folder);
		let commit = Action::Commit(String::from("mine"), SignOff::No, Hooks::Run);
		let commit = opened.act(commit);
		let behind = opened.act(Opened::branch("behind"));
		opened.session.update(&mut opened.cx, |session, cx| session.cancel_activity(behind, cx));
		assert_eq!(opened.result(behind), Err(Failure::Stopped));
		fs::write(&goes_on, "").expect("written");
		assert!(matches!(opened.result(commit), Ok(Done::Committed(_))));
		// what is asked for next has its turn after it, so it had every chance
		let next = opened.act(Opened::branch("next"));
		opened.result(next).expect("a branch");
		let names = ["for-each-ref", "--format=%(refname:short)", "refs/heads"];
		assert_eq!(sandbox.text(&folder, &names), "main\nnext");
		let ended = opened.ended.borrow();
		assert_eq!(ended.iter().filter(|ended| ended.ticket == behind).count(), 1);
	}

	#[test]
	fn cancel_activity_test_change_that_never_stops_goes_on() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("never stops", &[("file", b"1\n")]);
		fs::write(folder.join("file"), "2\n").expect("written");
		sandbox.git(&folder, &["add", "file"]);
		let (began, goes_on) = (sandbox.root().join("began"), sandbox.root().join("goes on"));
		let waits = format!("touch '{}'\n{}", began.display(), Sandbox::waits_for(&goes_on));
		Sandbox::with_hook(&folder, "pre-commit", &waits);
		let mut opened = Opened::new(&sandbox, &folder);
		let commit = || Action::Commit(String::from("mine"), SignOff::No, Hooks::Run);
		let [runs, waits] = [commit(), Opened::branch("behind")].map(|action| opened.act(action));
		opened.session.update(&mut opened.cx, |session, _| {
			session.activity.iter_mut().for_each(|activity| activity.stops = Stops::Never);
		});
		opened.until(|_| began.exists());
		opened.session.update(&mut opened.cx, |session, cx| {
			let can_cancel = session.activity.iter().map(|activity| session.can_cancel(activity));
			assert_eq!(can_cancel.collect::<Vec<_>>(), [false, true]);
			for ticket in [runs, waits] {
				session.cancel_activity(ticket, cx);
			}
		});
		// only the one that still waited is called off
		assert_eq!(opened.result(waits), Err(Failure::Stopped));
		fs::write(&goes_on, "").expect("written");
		assert!(matches!(opened.result(runs), Ok(Done::Committed(_))));
		assert_eq!(sandbox.text(&folder, &["for-each-ref", "--format=%(refname:short)", "refs/heads"]), "main");
	}

	#[test]
	fn begin_test_what_waits_behind_a_switch_whose_window_closed_before_it_could_ask_never_runs() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("unasked");
		let mut app = TestAppContext::single();
		let session = Session::of(&sandbox, &folder, &mut app);
		let window = app.add_empty_window();
		let behind = window.update(|window, cx| {
			let switch = Action::Switch(OsString::from("other"));
			Session::begin(&session.downgrade(), switch, window, cx);
			// it was meant to come on top of the switch
			let behind = session.update(cx, |session, cx| session.act(Opened::branch("behind"), cx));
			window.remove_window();
			behind
		});
		Session::until(&session, window, |session| {
			let mut activity = session.activity.iter();
			let behind = activity.find(|activity| activity.ticket == behind);
			behind.is_none_or(|behind| behind.result.is_some())
		});
		let names = ["for-each-ref", "--format=%(refname:short)", "refs/heads"];
		assert_eq!(sandbox.text(&folder, &names), "main\nother");
	}

	#[test]
	fn quick_push_test_click_behind_a_switch_that_still_runs_sends_the_branch_that_it_brings() {
		let sandbox = Sandbox::new();
		let (folder, began, goes_on) = sandbox.with_slow_switch("pushed");
		let at = |name: &'static str| sandbox.text(&folder, &["rev-parse", name]);
		let mut app = TestAppContext::single();
		app.update(gpui_component::init);
		let session = Session::of(&sandbox, &folder, &mut app);
		let (_, window) = app.add_window_view(|window, cx| Root::new(cx.new(|_| Empty), window, cx));
		window.update(|window, cx| {
			let switch = Action::Switch(OsString::from("topic"));
			Session::begin(&session.downgrade(), switch, window, cx);
		});
		Session::until(&session, window, |_| began.exists());
		assert_eq!(sandbox.text(&folder, &["branch", "--show-current"]), "main");
		window.update(|window, cx| Session::quick_push(&session.downgrade(), window, cx));
		Session::until(&session, window, |session| session.tickets == 2);
		// nobody can say yet where it goes
		assert_eq!(Session::lines(&session, window), ["Checking out topic", "Pushing HEAD"]);
		fs::write(goes_on, "").expect("written");
		Session::until(&session, window, |session| !session.is_busy());
		// it is known by now, and a push can't be undone
		assert_eq!(Session::lines(&session, window).last().map(String::as_str), Some("Pushed origin refs/heads/topic"));
		assert_eq!(
			sandbox.names_at("pushed.git"),
			format!("refs/heads/main {}\nrefs/heads/topic {}", at("main~1"), at("topic"))
		);
		// and once git was asked again it is named at once
		Session::until(&session, window, |session| !session.moves_head());
		window.update(|window, cx| Session::quick_push(&session.downgrade(), window, cx));
		Session::until(&session, window, |session| session.tickets == 3);
		let lines = Session::lines(&session, window);
		assert_eq!(lines.last().map(|line| line.contains("origin refs/heads/topic")), Some(true), "{lines:?}");
	}

	#[test]
	fn act_test_password_in_the_address_that_a_branch_follows_is_not_in_the_words_about_a_push() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("secret");
		// git itself writes such an address down for `git push --set-upstream <address>`
		let address = "http://me:HUNTER2@127.0.0.1:1/x";
		sandbox.set(&folder, "branch.main.remote", address);
		let push = smol::block_on(sandbox.open(&folder).place_to_push()).expect("a place");
		let mut opened = Opened::new(&sandbox, &folder);
		let ticket = opened.act(Action::Push(push));
		let place = "http://me:[removed]@127.0.0.1:1/x refs/heads/main";
		let waits = format!("Pushing {place}");
		assert_eq!(opened.listed(), [(Reach::Push, waits)]);
		opened.result(ticket).expect_err("nobody listens there");
		let failed = format!("Push failed: {place}");
		assert_eq!(opened.listed(), [(Reach::Push, failed)]);
	}

	#[test]
	fn quick_push_test_click_behind_a_new_tracking_that_still_waits_goes_to_the_remote_that_it_names() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("tracked");
		let clone = ["clone", "--quiet", "--bare", "tracked.git", "fork.git"];
		sandbox.git(sandbox.root(), &clone);
		sandbox.git(&folder, &["remote", "add", "fork", "../fork.git"]);
		sandbox.git(&folder, &["fetch", "--quiet", "fork"]);
		let before = sandbox.names_at("tracked.git");
		fs::write(folder.join("file"), "2\n").expect("written");
		sandbox.git(&folder, &["add", "file"]);
		let goes_on = sandbox.root().join("goes on");
		let waits = Sandbox::waits_for(&goes_on);
		Sandbox::with_hook(&folder, "pre-commit", &waits);
		let mut app = TestAppContext::single();
		let session = Session::of(&sandbox, &folder, &mut app);
		let window = app.add_empty_window();
		window.update(|window, cx| {
			let commit = Action::Commit(String::from("mine"), SignOff::No, Hooks::Run);
			session.update(cx, |session, cx| session.act(commit, cx));
			let session = session.downgrade();
			let track =
				Action::Track { branch: OsString::from("main"), followed: Some(OsString::from("refs/remotes/fork/main")) };
			Session::begin(&session, track, window, cx);
			Session::quick_push(&session, window, cx);
		});
		Session::until(&session, window, |session| session.tickets == 3);
		fs::write(goes_on, "").expect("written");
		Session::until(&session, window, |session| !session.is_busy());
		assert_eq!(sandbox.text(&folder, &["rev-parse", "--abbrev-ref", "main@{upstream}"]), "fork/main");
		// no undo takes a push back
		assert_eq!(sandbox.names_at("tracked.git"), before);
		assert_eq!(
			sandbox.names_at("fork.git"),
			format!("refs/heads/main {}", sandbox.text(&folder, &["rev-parse", "main"]))
		);
	}

	#[test]
	fn quick_push_test_click_behind_another_new_place_goes_there_and_nowhere_once_that_is_called_off() {
		let word = |text: &str| OsString::from(text);
		let renamed = || Action::RenameRemote { from: word("origin"), to: word("fork") };
		let followed = || {
			let mut push = PushTo::main();
			push.place.remote = word("fork");
			push.fetched_as = None;
			push.follows = true;
			Action::Push(push)
		};
		let tracked = || Action::Track { branch: word("main"), followed: Some(word("refs/remotes/fork/main")) };
		for (name, change, is_called_off, place) in [
			("renamed", renamed(), false, "first.git"),
			("followed", followed(), false, "fork.git"),
			("called off", tracked(), true, ""),
		] {
			let sandbox = Sandbox::new();
			let (folder, _) = sandbox.with_remote("first");
			let clone = ["clone", "--quiet", "--bare", "first.git", "fork.git"];
			sandbox.git(sandbox.root(), &clone);
			if name != "renamed" {
				sandbox.git(&folder, &["remote", "add", "fork", "../fork.git"]);
				sandbox.git(&folder, &["fetch", "--quiet", "fork"]);
			}
			let before = sandbox.names_at("first.git");
			fs::write(folder.join("file"), "2\n").expect("written");
			sandbox.git(&folder, &["add", "file"]);
			let goes_on = sandbox.root().join("goes on");
			let waits = Sandbox::waits_for(&goes_on);
			Sandbox::with_hook(&folder, "pre-commit", &waits);
			let mut app = TestAppContext::single();
			let session = Session::of(&sandbox, &folder, &mut app);
			let window = app.add_empty_window();
			window.update(|window, cx| {
				let change = session.update(cx, |session, cx| {
					let commit = Action::Commit(String::from("mine"), SignOff::No, Hooks::Run);
					session.act(commit, cx);
					session.act(change, cx)
				});
				Session::quick_push(&session.downgrade(), window, cx);
				if is_called_off {
					session.update(cx, |session, cx| session.cancel_activity(change, cx));
				}
			});
			Session::until(&session, window, |session| session.tickets == 3);
			fs::write(goes_on, "").expect("written");
			Session::until(&session, window, |session| !session.is_busy());
			let mine = sandbox.text(&folder, &["rev-parse", "main"]);
			for remote in ["first.git", "fork.git"] {
				let has = match remote == place {
					true => format!("refs/heads/main {mine}"),
					false => before.clone(),
				};
				assert_eq!(sandbox.names_at(remote), has, "{name}: {remote}");
			}
		}
	}

	#[test]
	fn quick_push_test_click_behind_a_switch_that_is_called_off_while_it_waits_sends_no_other_branch() {
		let sandbox = Sandbox::new();
		let (folder, began, goes_on) = sandbox.with_slow_switch("unsent");
		let before = sandbox.names_at("unsent.git");
		fs::write(folder.join("untouched"), "again\n").expect("written");
		sandbox.git(&folder, &["add", "untouched"]);
		let waits = format!("touch '{}'; {}", began.display(), Sandbox::waits_for(&goes_on));
		Sandbox::with_hook(&folder, "pre-commit", &waits);
		let mut app = TestAppContext::single();
		let session = Session::of(&sandbox, &folder, &mut app);
		let window = app.add_empty_window();
		let switch = window.update(|window, cx| {
			let switch = session.update(cx, |session, cx| {
				let commit = Action::Commit(String::from("mine"), SignOff::No, Hooks::Run);
				session.act(commit, cx);
				session.act(Action::Switch(OsString::from("topic")), cx)
			});
			// it is topic that is meant
			Session::quick_push(&session.downgrade(), window, cx);
			switch
		});
		Session::until(&session, window, |_| began.exists());
		session.update(window, |session, cx| session.cancel_activity(switch, cx));
		fs::write(goes_on, "").expect("written");
		Session::until(&session, window, |session| !session.is_busy());
		assert_eq!(sandbox.text(&folder, &["branch", "--show-current"]), "main");
		// no undo takes a push back
		assert_eq!(sandbox.names_at("unsent.git"), before);
	}

	#[test]
	fn quick_push_test_one_in_another_repository_right_after_it_does_not_take_its_place() {
		let sandbox = Sandbox::new();
		let mut app = TestAppContext::single();
		app.update(gpui_component::init);
		let sessions = ["one", "two"].map(|name| {
			let (folder, _) = sandbox.with_remote(name);
			sandbox.commit(&folder, "file", "mine\n");
			Session::of(&sandbox, &folder, &mut app)
		});
		let (_, window) = app.add_window_view(|window, cx| Root::new(cx.new(|_| Empty), window, cx));
		window.update(|window, cx| {
			for session in &sessions {
				Session::quick_push(&session.downgrade(), window, cx);
			}
		});
		for session in &sessions {
			Session::until(session, window, |session| session.tickets == 1 && !session.is_busy());
			assert_eq!(Session::lines(session, window), ["Pushed origin refs/heads/main"]);
		}
	}

	#[test]
	fn quick_push_test_switch_that_is_asked_for_right_after_it_does_not_change_what_is_sent() {
		let sandbox = Sandbox::new();
		let (folder, _, goes_on) = sandbox.with_slow_switch("named");
		fs::write(goes_on, "").expect("written");
		let at = |name: &'static str| sandbox.text(&folder, &["rev-parse", name]);
		let mut app = TestAppContext::single();
		app.update(gpui_component::init);
		let session = Session::of(&sandbox, &folder, &mut app);
		let (_, window) = app.add_window_view(|window, cx| Root::new(cx.new(|_| Empty), window, cx));
		window.update(|window, cx| {
			let session = session.downgrade();
			Session::quick_push(&session, window, cx);
			// it has its place in the queue before git said where the push goes
			let switch = Action::Switch(OsString::from("topic"));
			Session::begin(&session, switch, window, cx);
		});
		Session::until(&session, window, |session| session.tickets == 2 && !session.is_busy());
		assert_eq!(
			sandbox.names_at("named.git"),
			format!("refs/heads/main {}\nrefs/heads/topic {}", at("main"), at("topic~1"))
		);
	}

	#[test]
	fn moves_head_test_end_of_a_switch_is_not_enough_however_long_git_takes_to_be_read_anew() {
		for (hook, fails, stops) in
			[("exit 0", false, false), ("exit 1", true, false), ("touch began; exec sleep 600", true, true)]
		{
			let sandbox = Sandbox::new();
			let folder = sandbox.with_other_branch("moved");
			Sandbox::with_hook(&folder, "post-checkout", hook);
			let mut app = TestAppContext::single();
			let session = Session::of(&sandbox, &folder, &mut app);
			// a refresh that never comes to its end
			app.update(|cx| {
				cx.subscribe(&session, |session, _: &Finished, cx| {
					session.update(cx, |session, _| session.refreshing = None);
				})
				.detach();
			});
			let switch = Action::Switch(OsString::from("other"));
			let ticket = session.update(&mut app, |session, cx| session.act(switch, cx));
			if stops {
				Session::until(&session, &mut app, |_| folder.join("began").exists());
				session.update(&mut app, |session, cx| session.cancel_activity(ticket, cx));
			}
			Session::until(&session, &mut app, |session| !session.is_busy());
			assert_eq!(sandbox.text(&folder, &["branch", "--show-current"]), "other");
			let result = session.read_with(&app, |session, _| {
				let ended = session.activity.first();
				ended.and_then(|ended| ended.result.clone())
			});
			assert_eq!(matches!(result, Some(Err(_))), fails, "{hook}: {result:?}");
			let moves = |app: &TestAppContext| session.read_with(app, |session, _| session.moves_head());
			assert!(moves(&app), "{hook}");
			// the line goes by itself, or with the sheet that has the words of git
			app.executor().advance_clock(Session::LINGERS);
			app.run_until_parked();
			session.update(&mut app, Session::refusal_was_read);
			assert_eq!(Session::lines(&session, &app), [""; 0], "{hook}");
			assert!(moves(&app), "{hook}");
			session.update(&mut app, Session::refresh);
			Session::until(&session, &mut app, |session| session.refreshing.is_none());
			assert!(!moves(&app), "{hook}");
		}
	}

	#[test]
	fn moves_head_test_switch_that_never_began_moved_nothing() {
		let sandbox = Sandbox::new();
		let (folder, began, _goes_on) = sandbox.with_slow_switch("unmoved");
		let mut app = TestAppContext::single();
		let session = Session::of(&sandbox, &folder, &mut app);
		fs::write(folder.join("untouched"), "again\n").expect("written");
		sandbox.git(&folder, &["add", "untouched"]);
		let waits = format!("touch '{}'; exec sleep 600", began.display());
		Sandbox::with_hook(&folder, "pre-commit", &waits);
		let switch = || Action::Switch(OsString::from("topic"));
		let [commit, called_off, _] = session.update(&mut app, |session, cx| {
			let commit = Action::Commit(String::from("mine"), SignOff::No, Hooks::Run);
			[commit, switch(), switch()].map(|action| session.act(action, cx))
		});
		Session::until(&session, &mut app, |_| began.exists());
		let moves = |app: &TestAppContext| session.read_with(app, |session, _| session.moves_head());
		assert!(moves(&app));
		session.update(&mut app, |session, cx| {
			session.cancel_activity(called_off, cx);
			// as when the change before it fails
			session.call_off_behind(commit, cx);
		});
		assert!(!moves(&app));
		session.update(&mut app, |session, cx| session.cancel_activity(commit, cx));
		Session::until(&session, &mut app, |session| !session.is_busy());
	}

	#[test]
	fn begin_test_undo_asked_for_right_after_a_switch_never_takes_back_what_was_done_before_it() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("order");
		fs::write(folder.join("file"), "mine\n").expect("written");
		sandbox.git(&folder, &["add", "file"]);
		let mut app = TestAppContext::single();
		let session = Session::of(&sandbox, &folder, &mut app);
		let commit = Action::Commit(String::from("Mine"), SignOff::No, Hooks::Run);
		Session::done(&session, commit, &mut app);
		let mine = sandbox.text(&folder, &["rev-parse", "main"]);
		let window = app.add_empty_window();
		window.update(|window, cx| {
			let switch = Action::Switch(OsString::from("other"));
			Session::begin(&session.downgrade(), switch, window, cx);
			// the switch stands in the sidebar already, so it is the last thing that i did
			session.update(cx, |session, cx| session.act(Action::Undo(None), cx));
		});
		Session::until(&session, window, |session| !session.is_busy());
		assert_eq!(sandbox.text(&folder, &["rev-parse", "main"]), mine);
		assert_eq!(sandbox.text(&folder, &["branch", "--show-current"]), "main");
	}

	#[test]
	fn begin_test_changes_behind_a_switch_that_is_refused_while_git_is_asked_never_run() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("refused");
		let mut app = TestAppContext::single();
		let session = Session::of(&sandbox, &folder, &mut app);
		let names = ["for-each-ref", "--format=%(refname:short)", "refs/heads"];
		let start = sandbox.text(&folder, &names);
		// git can't say anymore what is changed, but it could still make a branch
		fs::write(folder.join(".git/index"), "no index").expect("written");
		let window = app.add_empty_window();
		window.update(|window, cx| {
			let switch = Action::Switch(OsString::from("other"));
			Session::begin(&session.downgrade(), switch, window, cx);
			session.update(cx, |session, cx| {
				session.act(Opened::branch("one"), cx);
				session.act(Opened::branch("two"), cx);
			});
		});
		Session::until(&session, window, |session| !session.is_busy());
		assert_eq!(sandbox.text(&folder, &names), start);
	}

	#[test]
	fn begin_test_undo_behind_a_switch_that_ends_in_a_question_takes_nothing_back() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("question");
		fs::write(folder.join("file"), "mine\n").expect("written");
		sandbox.git(&folder, &["add", "file"]);
		let mut app = TestAppContext::single();
		app.update(gpui_component::init);
		let session = Session::of(&sandbox, &folder, &mut app);
		let commit = Action::Commit(String::from("Mine"), SignOff::No, Hooks::Run);
		Session::done(&session, commit, &mut app);
		let mine = sandbox.text(&folder, &["rev-parse", "main"]);
		fs::write(folder.join("untracked"), "new\n").expect("written");
		let (_, window) = app.add_window_view(|window, cx| Root::new(cx.new(|_| Empty), window, cx));
		window.update(|window, cx| {
			let switch = Action::Switch(OsString::from("other"));
			Session::begin(&session.downgrade(), switch, window, cx);
			session.update(cx, |session, cx| session.act(Action::Undo(None), cx));
		});
		Session::until(&session, window, |session| !session.is_busy());
		assert!(window.update(|window, cx| window.has_active_dialog(cx)));
		let undo = session.read_with(window, |session, _| session.activity.last().map(Activity::summary));
		assert_eq!(undo.as_deref(), Some("Not started"));
		// what is asked for behind the question has its turn, so the undo had every chance
		Session::done(&session, Opened::branch("next"), window);
		assert_eq!(sandbox.text(&folder, &["rev-parse", "main"]), mine);
		assert_eq!(sandbox.text(&folder, &["branch", "--show-current"]), "main");
	}

	#[test]
	fn begin_test_what_is_asked_for_after_the_question_runs_although_another_change_still_did() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("answered");
		let goes_on = sandbox.root().join("goes on");
		let waits = Sandbox::waits_for(&goes_on);
		Sandbox::with_hook(&folder, "pre-commit", &waits);
		fs::write(folder.join("file"), "3\n").expect("written");
		sandbox.git(&folder, &["add", "file"]);
		let mut app = TestAppContext::single();
		app.update(gpui_component::init);
		let session = Session::of(&sandbox, &folder, &mut app);
		let (_, window) = app.add_window_view(|window, cx| Root::new(cx.new(|_| Empty), window, cx));
		window.update(|window, cx| {
			let commit = Action::Commit(String::from("mine"), SignOff::No, Hooks::Run);
			session.update(cx, |session, cx| session.act(commit, cx));
			let switch = Action::Switch(OsString::from("other"));
			Session::begin(&session.downgrade(), switch, window, cx);
		});
		// the question took the line of the switch out while the commit runs
		Session::until(&session, window, |session| session.activity.len() == 1);
		assert!(window.update(|window, cx| window.has_active_dialog(cx)));
		session.update(window, |session, cx| session.act(Opened::branch("after"), cx));
		fs::write(goes_on, "").expect("written");
		Session::until(&session, window, |session| !session.is_busy());
		assert_eq!(sandbox.text(&folder, &["show", "--no-patch", "--format=%s", "main"]), "mine");
		let names = ["for-each-ref", "--format=%(refname:short)", "refs/heads"];
		assert_eq!(sandbox.text(&folder, &names), "after\nmain\nother");
	}

	#[test]
	fn begin_test_switch_that_is_stopped_while_git_hangs_holds_nothing_up_that_i_ask_for_next() {
		let sandbox =
			Sandbox::with_program("case \"$*\" in *status*) [ ! -e ../hangs ] || exec sleep 600;; esac\nexec git \"$@\"");
		let folder = sandbox.with_other_branch("hangs here");
		let mut app = TestAppContext::single();
		let session = Session::of(&sandbox, &folder, &mut app);
		fs::write(sandbox.root().join("hangs"), "").expect("written");
		let window = app.add_empty_window();
		window.update(|window, cx| {
			let switch = Action::Switch(OsString::from("other"));
			Session::begin(&session.downgrade(), switch, window, cx);
		});
		Session::until(&session, window, |session| session.running.is_some());
		session.update(window, |session, cx| session.cancel_activity(1, cx));
		Session::until(&session, window, |session| !session.is_busy());
		Session::done(&session, Opened::branch("next"), window);
		let names = ["for-each-ref", "--format=%(refname:short)", "refs/heads"];
		assert_eq!(sandbox.text(&folder, &names), "main\nnext\nother");
		assert_eq!(sandbox.text(&folder, &["branch", "--show-current"]), "main");
	}

	#[test]
	fn work_test_refusal_while_something_waits_already_keeps_the_words_of_git() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_two_sides("waits");
		sandbox.stops(&folder, &["merge", "topic"]);
		let mut opened = Opened::new(&sandbox, &folder);
		opened.until(|session| session.waits().is_some());
		let commit = opened.act(Action::Commit(String::from("too early"), SignOff::No, Hooks::Run));
		let refused = opened.result(commit).expect_err("a file is in conflict");
		assert!(refused.is_from_tool(), "{refused:?}");
		assert_eq!(opened.refused.take(), 1);
	}

	#[test]
	fn work_test_failed_push_keeps_its_words_where_a_merge_stopped_in_a_terminal_unseen() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_two_sides("unseen");
		sandbox.set(&folder, "remote.origin.url", "../nowhere");
		let mut opened = Opened::new(&sandbox, &folder);
		sandbox.stops(&folder, &["merge", "topic"]);
		opened.session.read_with(&opened.cx, |session, _| {
			assert_eq!(session.waits(), None, "it is seen already");
		});
		let push = opened.act(Action::Push(PushTo {
			branch: OsString::from("refs/heads/main"),
			place: Place { remote: OsString::from("origin"), branch: OsString::from("refs/heads/main") },
			fetched_as: None,
			..PushTo::main()
		}));
		let refused = opened.result(push).expect_err("there is no such remote");
		assert!(refused.is_from_tool(), "{refused:?}");
		assert_eq!(opened.refused.take(), 1);
		opened.until(|session| session.waits().is_some());
	}

	#[test]
	fn work_test_change_that_is_refused_for_a_program_never_runs_it_to_see_what_waits() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_two_sides("planted");
		let mut opened = Opened::new(&sandbox, &folder);
		let ran = sandbox.plants_a_program(&folder);
		let rebase = Action::Rebase(OsString::from("refs/heads/topic"), Risk::NeverPushed);
		let rebase = opened.act(rebase);
		let refused = opened.result(rebase);
		assert!(matches!(refused, Err(Failure::NamesPrograms(_))), "{refused:?}");
		opened.until(|session| session.asks_for().is_some());
		assert!(!ran.exists(), "the program ran before anybody was asked");
	}

	#[test]
	fn work_test_conflict_behind_a_stash_that_was_made_first_still_names_the_stash() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_two_sides("kept");
		fs::write(folder.join("file"), "mine\n").expect("written");
		let mut opened = Opened::new(&sandbox, &folder);
		let merge = Action::Merge(OsString::from("refs/heads/topic"), MergeCommit::WhenNeeded);
		let aside =
			opened.act(Action::WithStash { message: String::from("put aside"), reapplies: true, then: Box::new(merge) });
		opened.result(aside).expect_err("a conflict");
		let kept = Failure::StashKept { message: String::from("put aside"), cause: Box::new(Failure::InConflict) };
		assert_eq!(opened.report(), Some(Err(kept)));
		assert_eq!(opened.refused.take(), 0);
	}

	#[test]
	fn work_test_stop_behind_a_stash_that_was_made_first_names_the_stash() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("stopped behind it");
		fs::write(folder.join("file"), "mine\n").expect("written");
		let reached = sandbox.root().join("reached");
		Sandbox::with_hook(&folder, "post-checkout", "[ \"$3\" = 1 ] || exit 0; touch ../reached; sleep 600");
		let mut opened = Opened::new(&sandbox, &folder);
		let switch = Box::new(Action::Switch(OsString::from("other")));
		let switch = Action::WithStash { message: String::from("put aside"), reapplies: true, then: switch };
		let switch = opened.act(switch);
		opened.until(|_| reached.exists());
		opened.session.update(&mut opened.cx, |session, cx| session.cancel_activity(switch, cx));
		let kept = Failure::StashKept { message: String::from("put aside"), cause: Box::new(Failure::Stopped) };
		assert_eq!(opened.result(switch), Err(kept));
		assert_eq!(sandbox.text(&folder, &["stash", "list", "--format=%gs"]), "On main: put aside");
	}

	#[test]
	fn work_test_stop_while_the_stashes_are_read_ends_the_change() {
		let hangs = "case \"$*\" in *\"stash list\"*) [ ! -e ../hangs ] || { touch ../reached; exec sleep 600; };; esac";
		let sandbox = Sandbox::with_program(&format!("{hangs}\nexec git \"$@\""));
		let folder = sandbox.with_other_branch("hangs there");
		fs::write(folder.join("file"), "mine\n").expect("written");
		let mut opened = Opened::new(&sandbox, &folder);
		let [hangs, reached] = ["hangs", "reached"].map(|name| sandbox.root().join(name));
		fs::write(&hangs, "").expect("written");
		let switch = Box::new(Action::Switch(OsString::from("other")));
		let switch = Action::WithStash { message: String::from("put aside"), reapplies: true, then: switch };
		let switch = opened.act(switch);
		opened.until(|_| reached.exists());
		opened.session.update(&mut opened.cx, |session, cx| session.cancel_activity(switch, cx));
		assert_eq!(opened.result(switch), Err(Failure::Stopped));
		fs::remove_file(hangs).expect("removed");
		// nothing was touched, and the next change has its turn
		assert_eq!(sandbox.text(&folder, &["branch", "--show-current"]), "main");
		assert_eq!(sandbox.text(&folder, &["stash", "list"]), "");
		assert_eq!(fs::read(folder.join("file")).expect("readable"), b"mine\n");
		let next = opened.act(Opened::branch("next"));
		assert!(opened.result(next).is_ok());
	}

	#[test]
	fn watch_test_conflict_that_begins_is_solved_and_ends_in_a_terminal_shows_by_itself() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_two_sides("outside");
		let mut opened = Opened::new(&sandbox, &folder);
		opened.until(|session| session.refreshing.is_none());
		opened.session.update(&mut opened.cx, Session::watch);
		let refreshed = Rc::new(RefCell::new(0));
		let counted = Rc::clone(&refreshed);
		opened.cx.update(|cx| {
			let count = move |_, _: &Refreshed, _: &mut _| *counted.borrow_mut() += 1;
			cx.subscribe(&opened.session, count).detach();
		});
		let waits = |opened: &mut Opened, seconds: u64| {
			let began = Instant::now();
			while began.elapsed() < Duration::from_secs(seconds) {
				opened.cx.run_until_parked();
				thread::sleep(Duration::from_millis(50));
			}
		};
		// the one that listens to the disk starts beside everything else, so a file that has no part in the merge
		// is written until it was heard
		let began = Instant::now();
		while opened.session.read_with(&opened.cx, |session, _| session.files().is_empty()) {
			assert!(began.elapsed() < Duration::from_secs(300), "never shown");
			fs::write(folder.join("beside"), format!("{:?}\n", began.elapsed())).expect("written");
			waits(&mut opened, 1);
		}
		sandbox.stops(&folder, &["merge", "topic"]);
		opened.until(|session| session.waits().is_some());
		// nothing is read again and again while nothing happens
		waits(&mut opened, 10);
		refreshed.take();
		waits(&mut opened, 5);
		assert_eq!(refreshed.take(), 0);
		fs::write(folder.join("file"), "both\n").expect("written");
		sandbox.git(&folder, &["add", "file"]);
		opened.until(|session| {
			let waits = session.waits().expect("the commit is still to be made");
			waits.stopped == Stopped::Solved
		});
		sandbox.git(&folder, &["commit", "--quiet", "--no-edit"]);
		opened.until(|session| session.waits().is_none());
		opened.session.read_with(&opened.cx, |session, _| {
			assert_eq!(session.prepared, None);
		});
	}

	#[test]
	fn act_test_fetch_in_the_background_that_hangs_or_waits_gives_way_to_what_i_ask_for() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("hangs", &[("file", b"1\n")]);
		let (mut opened, fetch, server) = Opened::hanging(&sandbox, &folder);
		let branch = opened.act(Opened::branch("first"));
		opened.result(branch).expect("a branch");
		assert_eq!(opened.result(fetch), Err(Failure::Stopped));
		// the fetch that gave way leaves no line, only what i asked for does
		let made = |name: &str| (Reach::Local, format!("Created branch {name}"));
		assert_eq!(opened.listed(), [made("first")]);
		drop(server);
		assert_eq!(sandbox.fetches(), 1);
		// one that waits behind a change of mine never begins once i ask for another one
		opened.act(Opened::branch("second"));
		opened.act(Action::FetchInBackground);
		let branch = opened.act(Opened::branch("third"));
		opened.result(branch).expect("a branch");
		assert_eq!(opened.listed(), ["first", "second", "third"].map(made));
		assert_eq!(sandbox.fetches(), 1);
		assert_eq!(sandbox.text(&folder, &["for-each-ref", "--format=%(refname:short)"]), "first\nmain\nsecond\nthird");
	}

	#[test]
	fn act_test_fetch_in_the_background_that_hangs_gives_way_to_every_action_of_a_stash() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("stashes", &[("file", b"1\n")]);
		fs::write(folder.join("file"), "2\n").expect("written");
		sandbox.git(&folder, &["stash", "push", "--quiet"]);
		let stash = sandbox.text(&folder, &["rev-parse", "stash@{0}"]);
		let save = Action::SaveStash { message: String::from("mine"), untracked: false, paths: Vec::new() };
		for (action, title) in
			[(Sandbox::applying(stash.clone()), "Apply stash"), (save, "Stash"), (Action::DeleteStash(stash), "Drop stash")]
		{
			let (mut opened, fetch, _server) = Opened::hanging(&sandbox, &folder);
			let acted = opened.act(action);
			opened.result(acted).expect("done");
			assert_eq!(opened.result(fetch), Err(Failure::Stopped), "{title}");
			assert!(matches!(opened.report(), Some(Ok(_))), "{title}");
			// the next one leaves the edit menu as it is
			let (opened, _, _server) = Opened::hanging(&sandbox, &folder);
			let named = |session: &Session, _: &_| session.undoing().map(String::from);
			let named = opened.session.read_with(&opened.cx, named);
			assert_eq!(named.as_deref(), Some(title));
		}
	}

	#[test]
	fn act_test_fetch_in_the_background_that_hangs_gives_way_to_what_has_no_screen_of_its_own_yet() {
		let sandbox = Sandbox::new().allowing_local_clones();
		let inner = sandbox.committed("inner", &[("file", b"1\n")]);
		let folder = sandbox.committed("many", &[("file", b"1\n")]);
		let add = ["submodule", "--quiet", "add"];
		sandbox.git_with(&folder, &add, &[inner.as_os_str(), OsStr::new("inner")]);
		sandbox.git(&folder, &["commit", "--quiet", "--message=a submodule"]);
		let first = OsString::from(sandbox.text(&folder, &["rev-parse", "main"]));
		sandbox.git(&folder, &["branch", "topic"]);
		sandbox.commit(&folder, "file", "2\n");
		sandbox.git(&folder, &["submodule", "--quiet", "deinit", "inner"]);
		let tree = sandbox.root().join("tree");
		let name = |name: &str| OsString::from(name);
		let fork = Remote { name: name("fork"), fetch: vec![String::from("/nowhere")], push: Vec::new() };
		let path = || PathBuf::from("inner");
		for (action, words) in [
			(Action::Reset { to: first, keeps_changes: true, asked: Risk::Main }, "Reset to "),
			(Action::AddRemote { name: name("fork"), address: name("/nowhere") }, "Added remote fork"),
			(Action::EditRemote { shown: fork, fetch: name("/elsewhere"), push: None }, "Edited remote fork"),
			(Action::RenameRemote { from: name("fork"), to: name("other") }, "Renamed remote fork to other"),
			(Action::RemoveRemote(name("other")), "Removed remote other"),
			(
				Action::CreateWorktree(NewWorktree { folder: tree.clone(), branch: TreeBranch::Existing(name("topic")) }),
				"Added worktree tree",
			),
			(Action::RemoveWorktree(tree, AtStake::default()), "Removed worktree tree"),
			(Action::InitializeSubmodule(path()), "Initialized submodule inner"),
			(Action::UpdateSubmodule(path()), "Updated submodule inner"),
		] {
			let (mut opened, fetch, _server) = Opened::hanging(&sandbox, &folder);
			let acted = opened.act(action);
			let result = opened.result(acted);
			assert!(result.is_ok(), "{words}: {result:?}");
			assert_eq!(opened.result(fetch), Err(Failure::Stopped), "{words}");
			let said = opened.session.read_with(&opened.cx, |session, _| {
				let mut activity = session.activity.iter();
				let activity = activity.find(|activity| activity.ticket == acted);
				activity.map(Activity::summary)
			});
			let said = said.expect("it has just ended");
			assert!(said.starts_with(words), "{words}: {said}");
			let card = opened.report();
			// a submodule that was just cloned shows by itself, and nothing takes a clone back
			if result == Ok(Done::Quietly) && words == "Updated submodule inner" {
				assert_eq!(card, None);
				continue;
			}
			let Some(Ok(card)) = card else {
				panic!("{words}: {card:?}");
			};
			assert_eq!(card.words, said);
			assert!(card.undo.is_some(), "{words}");
		}
		let merge = sandbox.with_two_sides("abort");
		sandbox.stops(&merge, &["merge", "topic"]);
		let shown = sandbox.waiting(&merge);
		let (mut opened, fetch, _server) = Opened::hanging(&sandbox, &merge);
		let abort = opened.act(Action::Abort(shown));
		assert_eq!(opened.result(abort), Ok(Done::Quietly));
		assert_eq!(opened.result(fetch), Err(Failure::Stopped));
	}

	#[test]
	fn work_test_fetch_in_the_background_ends_with_its_session_and_the_next_one_need_not_wait() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("reopened", &[("file", b"1\n")]);
		let (opened, _, _server) = Opened::hanging(&sandbox, &folder);
		let Opened { cx, session, .. } = opened;
		// as when a window closes, after which the app lets go of what nobody holds anymore
		cx.update(|_| drop(session));
		cx.run_until_parked();
		let mut reopened = Opened::new(&sandbox, &folder);
		let branch = reopened.act(Opened::branch("topic"));
		reopened.result(branch).expect("a branch");
	}

	#[test]
	fn act_test_change_that_waits_for_a_fetch_in_the_background_is_made_although_the_window_closed() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("closed", &[("file", b"1\n")]);
		let (mut opened, _, _server) = Opened::hanging(&sandbox, &folder);
		opened.act(Opened::branch("topic"));
		let Opened { cx, session, .. } = opened;
		let released = session.downgrade();
		// before the fetch had a moment to give way
		cx.update(|_| drop(session));
		let began = Instant::now();
		while released.upgrade().is_some() {
			cx.run_until_parked();
			assert!(began.elapsed() < Duration::from_secs(60), "never let go of");
			thread::sleep(Duration::from_millis(5));
		}
		assert_eq!(sandbox.text(&folder, &["for-each-ref", "--format=%(refname:short)"]), "main\ntopic");
	}

	#[test]
	fn fetch_in_background_test_one_that_is_still_loading_is_not_stopped_by_the_timer_of_the_next() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("slow", &[("file", b"1\n")]);
		// a large fetch over a slow line, which takes longer than the interval
		let (mut opened, fetch, server) = Opened::hanging(&sandbox, &folder);
		let session = opened.session.clone();
		opened.cx.update(|cx| {
			session.update(cx, |session, cx| session.fetch_in_background(cx));
		});
		opened.cx.run_until_parked();
		// the other side goes away, which ends a fetch that is still there with words of git
		drop(server);
		let ended = opened.result(fetch);
		assert!(matches!(ended, Err(Failure::Refused(_))), "{ended:?}");
	}

	#[test]
	fn act_test_fetch_in_the_background_that_hangs_in_one_window_does_not_hold_up_another_one() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("twice", &[("file", b"1\n")]);
		let (_first, _, _server) = Opened::hanging(&sandbox, &folder);
		let mut second = Opened::new(&sandbox, &folder);
		let branch = second.act(Opened::branch("topic"));
		second.result(branch).expect("a branch");
		assert_eq!(sandbox.text(&folder, &["for-each-ref", "--format=%(refname:short)"]), "main\ntopic");
	}

	#[test]
	fn fetch_in_background_test_news_of_one_remote_is_told_although_another_one_hangs() {
		let sandbox = Sandbox::new();
		let (folder, elsewhere) = sandbox.with_remote("two");
		sandbox.git(&folder, &["remote", "rename", "origin", "upstream"]);
		let theirs = sandbox.pushed_from(&elsewhere, "file", "2\n");
		// git asks the remotes one after the other, so the new commit is here once the second one is asked
		let (mut opened, fetch, _server) = Opened::hanging(&sandbox, &folder);
		assert_eq!(sandbox.text(&folder, &["rev-parse", "upstream/main"]), theirs);
		let branch = opened.act(Opened::branch("topic"));
		opened.result(branch).expect("a branch");
		let fetched = opened.result(fetch);
		assert!(matches!(fetched, Ok(Done::Found(_))), "{fetched:?}");
	}

	#[test]
	fn outcome_test_fetch_pull_and_push_are_told_however_they_went_and_everything_else_where_it_failed() {
		let told = |action: &Action, what: &str, result: Option<Result<Done, Failure>>| {
			let activity = Activity { what: String::from(what), result, ..Activity::of(action, &References::default()) };
			activity.outcome()
		};
		let fetch = Action::Fetch(FetchFrom::default());
		let pull = Action::Pull(PullFrom::default());
		let push = Action::Push(PushTo::main());
		let shown = SharedBranch {
			name: OsString::from("origin/topic"),
			place: Place { remote: OsString::from("origin"), branch: OsString::from("refs/heads/topic") },
			commit: String::new(),
			only_there: Vec::new(),
			is_partial: false,
			followers: Vec::new(),
			on_main: false,
		};
		let delete = Action::DeleteRemoteBranch(shown.clone());
		let rename = Action::RenameRemoteBranch(shown, OsString::from("new"));
		let on_the_remote = |action| Activity::of(action, &References::default()).what;
		let switch = Action::Switch(OsString::from("topic"));
		let commit = Action::Commit(String::from("mine"), SignOff::No, Hooks::Run);
		let merge = Action::Merge(OsString::from("refs/heads/topic"), MergeCommit::WhenNeeded);
		let apply = Action::ApplyStash { stash: String::from("abc"), staged: false, delete: false };
		let branch = "origin refs/heads/feature/x";
		let refused = || Some(Err(Failure::NotAsShown));
		for (action, what, result, words) in [
			(push.clone(), branch, Some(Ok(Done::Pushed)), Some("Pushed feature/x to origin")),
			(push.clone(), branch, refused(), Some("Couldn't push feature/x to origin")),
			(pull.clone(), branch, refused(), Some("Couldn't pull feature/x from origin")),
			(pull.clone(), branch, Some(Ok(Done::Quietly)), Some("Already up to date")),
			// only my changes were put aside, because the remote had nothing new
			(pull.clone(), branch, Some(Ok(Done::Stashed(1))), Some("Already up to date")),
			(fetch.clone(), "all remotes", Some(Ok(Done::Quietly)), Some("Fetched all remotes")),
			(pull.clone(), "", refused(), Some("Couldn't pull")),
			(delete.clone(), &on_the_remote(&delete), Some(Ok(Done::Quietly)), Some("Deleted topic on origin")),
			(delete.clone(), &on_the_remote(&delete), refused(), Some("Delete failed: topic on origin")),
			(rename.clone(), &on_the_remote(&rename), Some(Ok(Done::Quietly)), Some("Renamed topic to new on origin")),
			(rename.clone(), &on_the_remote(&rename), refused(), Some("Rename failed: topic to new on origin")),
			// only the settings here still have the old name
			(
				rename.clone(),
				&on_the_remote(&rename),
				Some(Err(Failure::StillFollowsTheOldName(Box::new(Failure::NotAsShown)))),
				Some("Renamed topic to new on origin"),
			),
			// it brought everything, and only its undo is missing
			(
				pull.clone(),
				branch,
				Some(Err(Failure::NotRecorded(Box::new(Failure::NotAsShown)))),
				Some("Pulled feature/x from origin"),
			),
			(push.clone(), branch, None, None),
			(push.clone(), branch, Some(Err(Failure::Stopped)), None),
			(push.clone(), branch, Some(Err(Failure::NotStarted)), None),
			// a fetch that nobody asked for is only told where it failed
			(Action::FetchInBackground, "origin", refused(), Some("Couldn't fetch origin")),
			(Action::FetchInBackground, "origin", Some(Ok(Done::Quietly)), None),
			(Action::FetchInBackground, "origin", Some(Err(Failure::Stopped)), None),
			// and so is everything that changes something here
			(switch.clone(), "topic", refused(), Some("Check Out failed: topic")),
			(switch.clone(), "topic", Some(Ok(Done::CheckedOut(1))), None),
			(switch.clone(), "topic", Some(Err(Failure::Stopped)), None),
			(
				switch,
				"topic",
				Some(Err(Failure::BackInConflict)),
				Some("Checked out topic, but some of your changes conflict with it"),
			),
			(commit.clone(), "", refused(), Some("Commit failed")),
			(commit.clone(), "", Some(Ok(Done::Committed(1))), None),
			(commit.clone(), "", Some(Err(Failure::Stopped)), None),
			(commit, "", Some(Err(Failure::NotStarted)), None),
			(merge.clone(), "topic", refused(), Some("Merge failed: topic")),
			(merge, "topic", Some(Err(Failure::InConflict)), Some("Merging topic stopped at a conflict")),
			(
				Action::Rebase(OsString::from("refs/heads/main"), Risk::NeverPushed),
				"main",
				refused(),
				Some("Rebase failed: main"),
			),
			(
				Action::SaveStash { message: String::new(), untracked: false, paths: Vec::new() },
				"",
				refused(),
				Some("Stash failed"),
			),
			(
				Action::CherryPick(vec![OsString::from("abc")], Lands::Committed),
				"abc",
				refused(),
				Some("Cherry-pick failed: abc"),
			),
			(Action::Revert(OsString::from("abc"), Lands::Committed), "abc", refused(), Some("Revert failed: abc")),
			(Action::StageAll, "all changes", refused(), Some("Stage failed: all changes")),
			// a stash that only fit in part ends like a merge that did, and one that fit is nobody's news
			(
				apply.clone(),
				"stash",
				Some(Ok(Done::AppliedWithConflicts { entry: 1, files: Vec::new(), left: Vec::new(), skipped: Vec::new() })),
				Some("Applying stash stopped at a conflict"),
			),
			(apply, "stash", Some(Ok(Done::Applied(1))), None),
		] {
			assert_eq!(told(&action, what, result).as_deref(), words);
		}
	}

	impl Report {
		/// what the button of a card starts for the newest change
		fn undo_of(undoable: &Undoable) -> Option<vcs::Action> {
			undoable.entries.first().map(|entry| Action::Undo(Some(*entry)).into())
		}
	}

	impl Activity {
		fn of(action: &Action, references: &References) -> Self {
			Self::new(1, &action.clone().into(), references, "")
		}

		fn ended(action: &Action, result: Result<Done, Failure>) -> Self {
			Self { result: Some(result), ..Self::of(action, &References::default()) }
		}
	}

	impl Session {
		pub fn of(sandbox: &Sandbox, folder: &Path, cx: &mut TestAppContext) -> Entity<Self> {
			let repository = sandbox.open(folder);
			let session = cx.new(|cx| Self::new(repository, cx));
			Self::until(&session, cx, |session| session.status.ready().is_some());
			session
		}

		fn until(session: &Entity<Self>, cx: &mut TestAppContext, is_so: impl Fn(&Self) -> bool) {
			let began = Instant::now();
			while !{
				cx.run_until_parked();
				session.read_with(cx, |session, _| is_so(session))
			} {
				assert!(began.elapsed() < Duration::from_secs(20), "it never was");
				thread::sleep(Duration::from_millis(5));
			}
		}

		/// a change from the moment it is asked for to its end
		fn done(session: &Entity<Self>, action: impl Into<vcs::Action>, cx: &mut TestAppContext) {
			let ticket = session.update(cx, |session, cx| session.act(action, cx));
			Self::until(session, cx, |session| {
				let mut activity = session.activity.iter();
				let ended = activity.find(|activity| activity.ticket == ticket);
				ended.is_none_or(|ended| ended.result.is_some())
			});
		}

		/// the lines of the sidebar
		fn lines(session: &Entity<Self>, cx: &TestAppContext) -> Vec<String> {
			session.read_with(cx, |session, _| session.activity.iter().map(Activity::summary).collect())
		}
	}

	#[test]
	fn summary_test_change_that_was_made_and_has_no_undo_is_not_said_to_have_failed() {
		let remove = Action::RemoveRemote(OsString::from("origin"));
		let unrecorded = Failure::NotRecorded(Box::new(Failure::RemoteBranchesNotKept));
		let made = Activity::ended(&remove, Err(unrecorded));
		assert_eq!(made.summary(), "Removed remote origin");
		assert!(made.failed(), "what git kept nothing of must not go unseen");
		let refused = Activity::ended(&remove, Err(Failure::NothingToSaveIn));
		assert_eq!(refused.summary(), "Remove Remote failed: origin");
	}

	#[test]
	fn summary_test_what_went_through_but_for_a_part_of_it_is_not_said_to_have_failed() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_two_sides("part");
		sandbox.stops(&folder, &["rebase", "topic"]);
		let abort = Action::Abort(sandbox.waiting(&folder));
		let in_the_way = Failure::UntrackedInTheWay(PathBuf::from("file"));
		let in_part = Err(Failure::AbortedInPart(Box::new(in_the_way)));
		let aborted = Activity::ended(&abort, in_part);
		assert_eq!(aborted.summary(), "Aborted rebase");
		assert!(aborted.failed(), "a file that is missing must not go unseen");
		let hook = || Failure::HookFailedAfterwards(Box::new(Failure::NothingToSaveIn));
		// also under the words about files that git wrote over on the way and about a stash that was made first
		let wrote_over = Failure::WroteOver { refusal: Box::new(hook()), files: vec![PathBuf::from("file")] };
		let kept = Failure::StashKept { message: String::from("mine"), cause: Box::new(hook()) };
		let switch = Action::Switch(OsString::from("topic"));
		let done = Activity::ended(&switch, Ok(Done::Quietly));
		for refusal in [hook(), wrote_over, kept] {
			let switched = Activity::ended(&switch, Err(refusal));
			assert_eq!(switched.summary(), done.summary());
			assert!(switched.failed(), "a hook that failed must not go unseen");
			// a notification stands alone, with nothing beside it that says so
			assert_eq!(switched.outcome().as_deref(), Some("Checked out topic, but the post-checkout hook failed"));
		}
	}

	#[test]
	fn act_test_every_change_has_a_line_from_the_start_until_five_seconds_after_its_end() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("slow", &[("file", b"1\n")]);
		let goes_on = sandbox.root().join("goes on");
		let mut app = TestAppContext::single();
		let session = Session::of(&sandbox, &folder, &mut app);
		let commit = |words: &str| Action::Commit(String::from(words), SignOff::No, Hooks::Run);
		fs::write(folder.join("file"), "2\n").expect("written");
		Session::done(&session, Action::StageAll, &mut app);
		Session::done(&session, commit("quick"), &mut app);
		// also what is over in a moment
		assert_eq!(Session::lines(&session, &app), ["Staged all changes", "Committed"]);
		app.executor().advance_clock(Session::LINGERS);
		app.run_until_parked();
		assert_eq!(Session::lines(&session, &app), [""; 0]);

		let waits = Sandbox::waits_for(&goes_on);
		Sandbox::with_hook(&folder, "pre-commit", &waits);
		fs::write(folder.join("file"), "3\n").expect("written");
		Session::done(&session, Action::StageAll, &mut app);
		app.executor().advance_clock(Session::LINGERS);
		app.run_until_parked();
		let [slow, behind] = session.update(&mut app, |session, cx| {
			let slow = session.act(commit("slow"), cx);
			[slow, session.act(Action::Switch(OsString::from("nowhere")), cx)]
		});
		Session::until(&session, &mut app, |session| session.runs_since(slow).is_some());
		// what waits behind it shows as well, and has not run for any time
		assert_eq!(session.read_with(&app, |session, _| session.runs_since(behind)), None);
		assert_eq!(Session::lines(&session, &app), ["Committing", "Checking out nowhere"]);
		fs::write(&goes_on, "").expect("written");
		Session::until(&session, &mut app, |session| {
			let mut activity = session.activity.iter();
			activity.all(|activity| activity.result.is_some())
		});
		let over = ["Committed", "Check Out failed: nowhere"];
		assert_eq!(Session::lines(&session, &app), over);
		app.executor().advance_clock(Duration::from_millis(4999));
		app.run_until_parked();
		assert_eq!(Session::lines(&session, &app), over);
		app.executor().advance_clock(Duration::from_millis(1));
		app.run_until_parked();
		// what git refused stays for as long as the sheet with its words is open
		assert_eq!(Session::lines(&session, &app), over[1..]);
		session.update(&mut app, Session::refusal_was_read);
		assert_eq!(Session::lines(&session, &app), [""; 0]);
	}

	#[test]
	fn undoing_test_undo_behind_a_running_change_is_not_called_by_the_name_of_the_one_before() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("behind", &[("file", b"1\n")]);
		let goes_on = sandbox.root().join("goes on");
		let mut app = TestAppContext::single();
		let session = Session::of(&sandbox, &folder, &mut app);
		fs::write(folder.join("file"), "2\n").expect("written");
		Session::done(&session, Action::StageAll, &mut app);
		let named = session.read_with(&app, |session, _| session.undoing().map(String::from));
		assert_eq!(named.as_deref(), Some("Stage file"));
		let waits = Sandbox::waits_for(&goes_on);
		Sandbox::with_hook(&folder, "pre-commit", &waits);
		session.update(&mut app, |session, cx| {
			session.act(Action::Commit(String::from("mine"), SignOff::No, Hooks::Run), cx);
			assert_eq!(session.undoing(), Some(""));
			session.act(Action::Undo(None), cx);
		});
		assert_eq!(Session::lines(&session, &app), ["Staged all changes", "Committing", "Undoing"]);
		fs::write(&goes_on, "").expect("written");
		Session::until(&session, &mut app, |session| {
			let mut activity = session.activity.iter();
			activity.all(|activity| activity.result.is_some())
		});
		// the commit is what was undone, and the staging is the next again
		assert_eq!(Session::lines(&session, &app), ["Staged all changes", "Committed", "Undone"]);
		let named = session.read_with(&app, |session, _| session.undoing().map(String::from));
		assert_eq!(named.as_deref(), Some("Stage file"));
	}

	#[test]
	fn work_test_only_a_delete_that_went_through_says_what_is_gone_and_names_it_in_full() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("gone");
		sandbox.git(&folder, &["branch", "side"]);
		sandbox.git(&folder, &["tag", "side"]);
		let mut app = TestAppContext::single();
		let session = Session::of(&sandbox, &folder, &mut app);
		let gone = Rc::new(RefCell::new(Vec::new()));
		let heard = Rc::clone(&gone);
		app.update(|cx| {
			let hear = move |_, Deleted(reference): &Deleted, _: &mut _| {
				heard.borrow_mut().push(reference.clone());
			};
			cx.subscribe(&session, hear).detach();
		});
		let word = |text: &str| OsString::from(text);
		let delete = |name: &str| Action::DeleteBranch(word(name), OwnCommits::Keep);
		let names = || {
			let names = ["for-each-ref", "--format=%(refname)", "refs/heads", "refs/tags"];
			sandbox.text(&folder, &names)
		};
		let all = "refs/heads/main\nrefs/heads/other\nrefs/heads/side\nrefs/tags/side";
		// git keeps a branch with commits that nothing else has, and deletes nothing that is not there
		Session::done(&session, delete("other"), &mut app);
		Session::done(&session, delete("none"), &mut app);
		Session::done(&session, Action::DeleteTag(word("none")), &mut app);
		assert_eq!(names(), all);
		assert_eq!(*gone.borrow(), [""; 0]);
		// a tag and a branch of the same name are not taken for each other
		Session::done(&session, Action::DeleteTag(word("side")), &mut app);
		assert_eq!(*gone.borrow(), ["refs/tags/side"]);
		Session::done(&session, delete("side"), &mut app);
		assert_eq!(*gone.borrow(), ["refs/tags/side", "refs/heads/side"]);
		assert_eq!(names(), "refs/heads/main\nrefs/heads/other");
		// what an undo brings back is not said to be gone again
		Session::done(&session, Action::Undo(None), &mut app);
		Session::done(&session, Action::Undo(None), &mut app);
		assert_eq!(names(), all);
		assert_eq!(gone.borrow().len(), 2);
	}

	#[test]
	fn begin_test_switch_that_is_stopped_while_git_is_asked_about_changes_never_happens() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("stopped");
		let mut app = TestAppContext::single();
		let session = Session::of(&sandbox, &folder, &mut app);
		let other = OsString::from("other");
		let is_switching = |cx: &TestAppContext| session.read_with(cx, |session, _| session.is_switching_to(&other));
		let window = app.add_empty_window();
		window.update(|window, cx| {
			let switch = Action::Switch(other.clone());
			Session::begin(&session.downgrade(), switch, window, cx);
		});
		// before git said anything
		assert!(is_switching(window));
		assert_eq!(Session::lines(&session, window), ["Checking out other"]);
		session.update(window, |session, cx| session.cancel_activity(1, cx));
		assert!(!is_switching(window));
		assert_eq!(Session::lines(&session, window), ["Stopped"]);
		Session::until(&session, window, |session| session.called_off.is_empty());
		// what is asked for next has its turn after it, so the switch had every chance
		Session::done(&session, Action::StageAll, window);
		assert_eq!(sandbox.text(&folder, &["branch", "--show-current"]), "main");
	}

	#[test]
	fn act_test_resolved_file_says_so_and_has_the_button() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_two_sides("resolved");
		sandbox.stops(&folder, &["merge", "topic"]);
		let shown = smol::block_on(sandbox.open(&folder).conflicted(Path::new("file")));
		let shown = shown.expect("readable").expect("lines");
		let resolve = || {
			let solution = Solution::Lines(shown.clone(), vec![Pick::There]);
			Action::Resolve(Box::new(solution))
		};
		let mut app = TestAppContext::single();
		let session = Session::of(&sandbox, &folder, &mut app);
		Session::done(&session, resolve(), &mut app);
		session.read_with(&app, |session, _| {
			let undo = Report::undo_of(&session.undoable);
			assert!(undo.is_some());
			let words = String::from("Resolved file");
			assert_eq!(session.report, Some(Ok(Report { words, undo })));
			assert_eq!(session.undoing(), Some("Resolve file"));
		});
		let refused = Activity::ended(&resolve(), Err(Failure::ChangedSince));
		assert_eq!(refused.summary(), "Resolve failed: file");
	}

	#[test]
	fn act_test_every_change_that_can_be_undone_but_staging_says_what_it_did_and_has_the_button() {
		let sandbox = Sandbox::with_trash();
		let folder = sandbox.with_other_branch("cards");
		let first = sandbox.text(&folder, &["rev-parse", "main"]);
		let word = |text: &str| OsString::from(text);
		let create = |name: &str, checks_out: bool| {
			Action::CreateBranch(NewBranch { name: word(name), start: word("refs/heads/other"), tracks: false, checks_out })
		};
		let file = || vec![PathBuf::from("file")];
		let commit = |words: &str| Action::Commit(String::from(words), SignOff::No, Hooks::Run);
		let stash = |sandbox: &Sandbox| sandbox.text(&folder, &["rev-parse", "stash@{0}"]);
		let mut app = TestAppContext::single();
		let session = Session::of(&sandbox, &folder, &mut app);
		let mut newest = None;
		let mut acts = |action: Action, words: Option<&str>| {
			Session::done(&session, action, &mut app);
			let (report, undoable) = session.read_with(&app, |session, _| (session.report.clone(), session.undoable.clone()));
			let entry = undoable.entries.first().copied();
			assert!(entry > newest, "{words:?}");
			newest = entry;
			let undo = Report::undo_of(&undoable);
			let words = words.map(String::from);
			assert_eq!(report, words.map(|words| Ok(Report { words, undo })));
			assert_eq!(sandbox.undoable(&folder), Ok(undoable.title));
		};
		acts(create("made", false), Some("Created branch made"));
		let (from, to) = (word("made"), word("named"));
		acts(Action::RenameBranch { from, to }, Some("Renamed made to named"));
		let tag = NewTag { name: word("v1"), revision: word("HEAD"), message: None };
		acts(Action::CreateTag(tag), Some("Created tag v1"));
		acts(Action::Switch(word("other")), Some("Checked out other"));
		acts(create("topic", true), Some("Created branch topic"));
		let merged = Action::Merge(word("refs/heads/other"), MergeCommit::WhenNeeded);
		acts(Action::CheckOut(word(&first)), Some(&format!("Checked out {}", &first[..8])));
		acts(merged, Some("Merged other"));
		acts(Action::Switch(word("main")), Some("Checked out main"));
		acts(Action::Rebase(word("refs/heads/other"), Risk::Main), Some("Rebased onto other"));
		acts(Action::DeleteBranch(word("named"), OwnCommits::GiveUp), Some("Deleted named"));
		acts(Action::DeleteTag(word("v1")), Some("Deleted v1"));
		fs::write(folder.join("file"), "mine\n").expect("written");
		// the lists of the files show what is staged, so no card says it, and command-z takes it back all the same
		acts(Action::Stage(file()), None);
		acts(Action::UnstageAll, None);
		acts(Action::StageAll, None);
		acts(Action::Unstage(file()), None);
		let shown = |side| {
			let diff = Sandbox::shown(&sandbox.open(&folder), side, "file");
			let lines = diff.lines(&[(LineKind::Added, b"mine"), (LineKind::Removed, b"2")]);
			(diff, lines)
		};
		let (diff, lines) = shown(Side::Unstaged);
		acts(Action::StageLines(diff, lines), None);
		let (diff, lines) = shown(Side::Staged);
		acts(Action::UnstageLines(diff, lines), None);
		acts(Action::Discard(file(), Upto::Index), Some("Discarded file"));
		acts(Action::Trash(file()), Some("Moved to Trash: file"));
		fs::write(folder.join("file"), "mine\n").expect("written");
		let save = Action::SaveStash { message: String::from("mine"), untracked: false, paths: Vec::new() };
		acts(save, Some("Stashed"));
		acts(Sandbox::applying(stash(&sandbox)), Some("Applied stash"));
		acts(Action::DeleteStash(stash(&sandbox)), Some("Dropped stash"));
		acts(Action::StageAll, None);
		acts(commit("mine"), Some("Committed"));
		let last = smol::block_on(sandbox.open(&folder).last_commit());
		let last = last.expect("read").expect("a commit");
		let amend = Action::Amend(String::from("better"), SignOff::No, Hooks::Run, last);
		acts(amend, Some("Amended"));
		let mine = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		acts(Action::Revert(word(&mine), Lands::Committed), Some(&format!("Reverted {}", &mine[..8])));
		acts(Action::CherryPick(vec![word(&mine)], Lands::Committed), Some(&format!("Cherry-picked {}", &mine[..8])));
		acts(Action::Ignore(NewPattern::Extension(word("log")), PatternFile::Exclude), Some("Ignored *.log"));
		// a change that finds nothing to do takes the card away and says nothing
		Session::done(&session, Action::UnstageAll, &mut app);
		session.read_with(&app, |session, _| {
			assert_eq!(session.report, None);
			assert_eq!(session.undoable.entries.first().copied(), newest);
		});
	}

	#[test]
	fn act_test_squash_that_only_staged_the_changes_is_not_called_a_merge() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("squash");
		let head = || sandbox.text(&folder, &["rev-parse", "HEAD"]);
		let start = head();
		let mut opened = Opened::new(&sandbox, &folder);
		let other = OsString::from("refs/heads/other");
		let squash = opened.act(Action::Merge(other, MergeCommit::Never));
		opened.result(squash).expect("squashed");
		assert_eq!(head(), start);
		let report = opened.report().expect("a card").expect("a success");
		assert_eq!(report.words, "Squashed other");
	}

	#[test]
	fn act_test_switch_over_a_file_that_git_ignores_names_it_in_the_report_whose_button_brings_it_back() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("reported");
		sandbox.git(&folder, &["checkout", "--quiet", "other"]);
		sandbox.commit(&folder, "env", "theirs\n");
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		Sandbox::ignoring(&folder, "env\n");
		fs::write(folder.join("env"), "nowhere else\n").expect("written");
		let start = sandbox.snapshot(&folder);
		let mut app = TestAppContext::single();
		let session = Session::of(&sandbox, &folder, &mut app);
		let mut reported = |action: vcs::Action| {
			Session::done(&session, action, &mut app);
			let report = session.read_with(&app, |session, _| session.report.clone());
			report.expect("a card").expect("it goes through")
		};
		let done = reported(Action::Switch(OsString::from("other")).into());
		// what was done, and what git wrote over on the way
		assert_eq!(
			done.words,
			"Checked out other. Git overwrote \u{201c}env\u{201d}, whose content wasn't in any commit. Undo brings the old content back"
		);
		let undone = reported(done.undo.expect("an undo button"));
		assert_eq!(undone.words, "Undone: Check out other");
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn act_test_undo_of_what_never_happened_changes_nothing_and_its_card_offers_the_one_before() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("died");
		let start = sandbox.snapshot(&folder);
		sandbox.apply(&folder, Action::Switch(OsString::from("other"))).expect("switched");
		let switched = sandbox.snapshot(&folder);
		sandbox.died_before(&folder, "Check out main");
		let mut app = TestAppContext::single();
		let session = Session::of(&sandbox, &folder, &mut app);
		let mut undone = |undo: vcs::Action| {
			Session::done(&session, undo, &mut app);
			let report = session.read_with(&app, |session, _| session.report.clone());
			report.expect("a card").expect("no refusal")
		};
		let card = undone(Action::Undo(None).into());
		assert_eq!(
			card.words,
			"\u{201c}Check out main\u{201d} never happened. Undo now takes back \u{201c}Check out other\u{201d}"
		);
		assert_eq!(sandbox.snapshot(&folder), switched);
		assert_eq!(undone(card.undo.expect("an undo button")).words, "Undone: Check out other");
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn act_test_staging_says_so_where_it_took_more_than_was_picked() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("widened", &[("file", b"a\nb")]);
		fs::write(folder.join("file"), "a\nb\nc\n").expect("written");
		let mut app = TestAppContext::single();
		let session = Session::of(&sandbox, &folder, &mut app);
		let diff = Sandbox::shown(&sandbox.open(&folder), Side::Unstaged, "file");
		let picked = diff.lines(&[(LineKind::Added, b"c")]);
		Session::done(&session, Action::StageLines(diff, picked), &mut app);
		session.read_with(&app, |session, _| {
			let undo = Report::undo_of(&session.undoable);
			assert!(undo.is_some());
			let words = Done::Widened.to_string();
			assert_eq!(session.report, Some(Ok(Report { words, undo })));
		});
	}

	#[test]
	fn act_test_switch_that_brought_changes_along_has_the_button_that_takes_all_of_it_back() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("along", &[("file", b"1\n"), ("mine", b"1\n")]);
		sandbox.git(&folder, &["branch", "other"]);
		let mut app = TestAppContext::single();
		let session = Session::of(&sandbox, &folder, &mut app);
		fs::write(folder.join("mine"), "2\n").expect("written");
		let start = sandbox.snapshot(&folder);
		let mut report = |branch: &str, reapplies: bool| {
			let switch = Action::WithStash {
				message: String::from("aside"),
				reapplies,
				then: Box::new(Action::Switch(OsString::from(branch))),
			};
			Session::done(&session, switch, &mut app);
			session.read_with(&app, |session, _| {
				let report = session.report.clone().expect("a card").expect("a switch");
				assert_eq!(session.undoable.title, Some(format!("Check out {branch}")));
				assert_eq!(report.undo, Report::undo_of(&session.undoable));
				(report.words, report.undo.expect("a button"))
			})
		};
		let (words, along) = report("other", true);
		assert_eq!(words, "Checked out other");
		// without the tick the stash stays, and the newest thing to take back is the switch
		let (words, alone) = report("main", false);
		assert_eq!(words, "Checked out main");
		let stashes = || sandbox.text(&folder, &["stash", "list", "--format=%gs"]);
		Session::done(&session, alone, &mut app);
		assert_eq!(stashes(), "On other: aside");
		Session::done(&session, Action::Undo(None), &mut app);
		Session::done(&session, along, &mut app);
		assert_eq!(sandbox.snapshot(&folder), start);
		assert_eq!(stashes(), "");
	}

	#[test]
	fn act_test_change_that_only_put_mine_aside_is_called_a_stash_by_the_card_with_its_button() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("nothing");
		let mut app = TestAppContext::single();
		let session = Session::of(&sandbox, &folder, &mut app);
		let thens = [Action::Pull(PullFrom::default()), Action::Switch(OsString::from("main"))];
		for (round, then) in thens.into_iter().enumerate() {
			// two stashes of the same bytes under the same words within one second are one commit to git, which
			// then adds nothing to its list, so each round puts something else aside
			fs::write(folder.join("file"), format!("mine {round}\n")).expect("written");
			let aside = Action::WithStash { message: String::from("aside"), reapplies: false, then: Box::new(then) };
			Session::done(&session, aside, &mut app);
			session.read_with(&app, |session, _| {
				let undo = Report::undo_of(&session.undoable);
				let words = String::from("Stashed");
				assert_eq!(session.report, Some(Ok(Report { words, undo })));
				assert_eq!(session.undoable.title.as_deref(), Some("Stash"));
			});
		}
		// the line of the pull is about the remote, which had nothing new
		session.read_with(&app, |session, _| {
			assert_eq!(session.activity[0].summary(), "Already up to date");
		});
	}

	#[test]
	fn summary_test_first_pull_that_brings_every_commit_is_not_called_up_to_date() {
		let sandbox = Sandbox::new();
		let (_, elsewhere) = sandbox.with_remote("first");
		let theirs = sandbox.text(&elsewhere, &["rev-parse", "HEAD"]);
		let empty = sandbox.repository("empty");
		let add = Invocation::git(Effect::Writes, &empty, &["remote", "add", "origin"]);
		let add = add.operand(sandbox.root().join("first.git"));
		assert!(sandbox.run(add.expect("a name")).succeeded());
		sandbox.git(&empty, &["config", "branch.main.remote", "origin"]);
		sandbox.git(&empty, &["config", "branch.main.merge", "refs/heads/main"]);
		let pull = Action::Pull(PullFrom::default());
		let pulled = || Activity::ended(&pull, sandbox.apply(&empty, pull.clone()));
		let first = pulled();
		assert_eq!(sandbox.text(&empty, &["rev-parse", "HEAD"]), theirs);
		// the second one finds nothing new, and only that one may say so
		assert_eq!([first.summary(), pulled().summary()], ["Pulled", "Already up to date"]);
	}

	#[test]
	fn summary_test_pull_that_puts_changes_aside_is_a_pull_and_a_stop_is_no_failure() {
		let pull = Action::WithStash {
			message: String::from("mine"),
			reapplies: false,
			then: Box::new(Action::Pull(PullFrom::default())),
		};
		assert_eq!(Activity::of(&pull, &References::default()).reach, Reach::Pull);
		let kept = |cause: Failure| {
			let result = Failure::StashKept { message: String::from("mine"), cause: Box::new(cause) };
			Activity::ended(&pull, Err(result)).summary()
		};
		assert_eq!(kept(Failure::Stopped), "Stopped");
		assert_eq!(kept(Failure::NoOneBranchToPull), "Pull failed");
	}

	#[test]
	fn summary_test_what_is_going_on_is_named_and_only_a_failure_has_the_warning_sign() {
		let main = Place { remote: OsString::from("origin"), branch: OsString::from("refs/heads/main") };
		let push = Action::Push(PushTo::main());
		let pull = Action::Pull(PullFrom { place: Some(main), rebases: false });
		let fetch = Action::Fetch(FetchFrom { remote: Some(OsString::from("origin")), prunes: true });
		for (action, result, words, failed) in [
			(&push, None, "Pushing origin refs/heads/main", false),
			(&pull, None, "Pulling origin refs/heads/main", false),
			(&push, Some(Ok(Done::Pushed)), "Pushed origin refs/heads/main", false),
			(&fetch, Some(Ok(Done::Pruned(1))), "Fetched origin", false),
			(&push, Some(Err(Failure::NotAsShown)), "Push failed: origin refs/heads/main", true),
			(&push, Some(Err(Failure::Stopped)), "Stopped", false),
			(&push, Some(Err(Failure::NotStarted)), "Not started", false),
		] {
			let activity = Activity { result, ..Activity::of(action, &References::default()) };
			assert_eq!((&activity.summary()[..], activity.failed()), (words, failed));
		}
	}

	#[test]
	fn watch_test_repository_where_nothing_happens_runs_no_command_after_a_refresh() {
		for kind in ["plain", "a split index", "a filter with files of its own"] {
			let sandbox = Sandbox::new();
			let folder = sandbox.committed(kind, &[("file", b"1\n")]);
			match kind {
				"a split index" => {
					sandbox.git(&folder, &["update-index", "--split-index"]);
				}
				"a filter with files of its own" => {
					// git's own filter for large files writes each file there first, also when git only reads
					let clean = "mkdir -p .git/lfs/tmp; cat > .git/lfs/tmp/$$; cat .git/lfs/tmp/$$; rm .git/lfs/tmp/$$";
					let filter = ["config", "--global", "filter.large.clean", clean];
					sandbox.git(&folder, &filter);
					fs::write(folder.join(".gitattributes"), "file filter=large\n").expect("written");
				}
				_ => {}
			}
			fs::write(folder.join("file"), "2\n").expect("written");
			let waits = |opened: &mut Opened, seconds: u64| {
				let began = Instant::now();
				while began.elapsed() < Duration::from_secs(seconds) {
					opened.cx.run_until_parked();
					thread::sleep(Duration::from_millis(50));
				}
				sandbox.entries().len()
			};
			let mut opened = Opened::new(&sandbox, &folder);
			opened.until(|session| session.refreshing.is_none());
			opened.session.update(&mut opened.cx, Session::watch);
			// macos tells late of what was written before
			waits(&mut opened, 5);
			opened.session.update(&mut opened.cx, |session, cx| session.look_again(cx));
			let before = waits(&mut opened, 15);
			assert_eq!(waits(&mut opened, 10), before, "{kind}: commands while nothing happens");
		}
	}

	#[test]
	fn stop_test_rename_on_a_remote_that_is_stopped_never_leaves_the_branch_there_under_both_names() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_shared_topic("between");
		let shown = smol::block_on(sandbox.open(&folder).shared_branch(OsStr::new("origin/topic")));
		let shown = shown.expect("a remote branch");
		let start = sandbox.names_at("between.git");
		// the network goes away once git has said what it would do
		let hangs = sandbox.root().join("hangs");
		let hook = format!("if [ -e \"$0.asked\" ]; then touch '{}'; sleep 30; fi\ntouch \"$0.asked\"", hangs.display());
		Sandbox::with_hook(&folder, "pre-push", &hook);
		let mut app = TestAppContext::single();
		let session = Session::of(&sandbox, &folder, &mut app);
		let rename = Action::RenameRemoteBranch(shown, OsString::from("new"));
		session.update(&mut app, |session, cx| session.act(rename, cx));
		Session::until(&session, &mut app, |_| hangs.exists());
		session.update(&mut app, |session, _| session.stop());
		Session::until(&session, &mut app, |session| !session.is_busy());
		assert_eq!(sandbox.names_at("between.git"), start);
		let report = session.read_with(&app, |session, _| session.report.clone());
		assert_eq!(report, Some(Err(Failure::Stopped)));
	}

	#[test]
	fn act_test_undo_of_a_switch_that_is_stopped_halfway_says_where_my_changes_are() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_other_branch("stopped halfway");
		fs::write(folder.join("file"), "1\n").expect("written");
		fs::write(folder.join("mine"), "1\n").expect("written");
		sandbox.git(&folder, &["add", "mine"]);
		let switch = Action::WithStash {
			message: String::from("aside"),
			reapplies: true,
			then: Box::new(Action::Switch(OsString::from("other"))),
		};
		sandbox.apply(&folder, switch).expect("switched");
		let reached = sandbox.root().join("reached");
		Sandbox::with_hook(&folder, "post-checkout", "[ \"$3\" = 1 ] || exit 0; touch ../reached; sleep 600");
		let mut opened = Opened::new(&sandbox, &folder);
		let undo = opened.act(Action::Undo(None));
		opened.until(|_| reached.exists());
		opened.session.update(&mut opened.cx, |session, cx| session.cancel_activity(undo, cx));
		let words = opened.result(undo).expect_err("stopped").to_string();
		// by then they are out of the files, and only the stash has them
		assert!(!folder.join("mine").exists());
		assert_eq!(sandbox.text(&folder, &["stash", "list", "--format=%gs"]), "On main: aside");
		assert!(words.contains("aside"), "{words}");
	}

	#[test]
	fn act_test_undo_to_here_that_is_stopped_says_what_was_undone_by_then() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("stopped later");
		sandbox.git(&folder, &["branch", "other"]);
		fs::write(folder.join("mine"), "1\n").expect("written");
		sandbox.git(&folder, &["add", "mine"]);
		let switch = Action::WithStash {
			message: String::from("aside"),
			reapplies: true,
			then: Box::new(Action::Switch(OsString::from("other"))),
		};
		sandbox.apply(&folder, switch).expect("switched");
		let commit = Action::Commit(String::from("mine"), SignOff::No, Hooks::Run);
		sandbox.apply(&folder, commit).expect("made");
		sandbox.git(&folder, &["push", "--quiet", "origin", "other"]);
		let ids = sandbox.open(&folder).past().expect("readable").into_iter();
		let ids = ids.map(|past| past.id).collect::<Vec<_>>();
		assert_eq!(ids.len(), 2);
		let reached = sandbox.root().join("reached");
		let hook = "[ \"$3\" = 1 ] || exit 0; touch ../reached; sleep 600";
		Sandbox::with_hook(&folder, "post-checkout", hook);
		let mut opened = Opened::new(&sandbox, &folder);
		let undo = opened.act(Action::UndoTo(ids));
		opened.until(|_| reached.exists());
		opened.session.update(&mut opened.cx, |session, cx| session.cancel_activity(undo, cx));
		assert_eq!(
			opened.result(undo),
			Err(Failure::UndoneUpTo {
				actions: 1,
				last: String::from("Commit \u{201c}mine\u{201d}"),
				here_only: true,
				refusal: Box::new(Failure::StashKept { message: String::from("aside"), cause: Box::new(Failure::Stopped) }),
			})
		);
	}

	#[test]
	fn session_test_repository_of_jj_is_read_and_has_nothing_of_what_only_git_has() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("read");
		sandbox.jj_commit(&folder, "first");
		fs::write(folder.join("b"), "1").expect("written");
		fs::write(folder.join("A"), "1").expect("written");
		let mut opened = Opened::with(sandbox.open_jj(&folder));
		opened.until(|session| session.refreshing.is_none());
		let state = opened.session.read_with(&opened.cx, |session, _| {
			assert_eq!(session.repository.tool(), Tool::Jj);
			assert!(matches!(&session.status.ready().expect("a status").head, Head::Change { .. }));
			assert!(session.files().iter().all(|file| matches!(file.state, FileState::InChange { .. })));
			assert_eq!(session.files().iter().map(|file| &file.path).collect::<Vec<_>>(), ["A", "b"].map(Path::new));
			assert!(matches!(&session.saved, Some(Ok(Saved { took_something: true, .. }))));
			assert!(!session.is_busy() && session.waits().is_none());
			assert_eq!(session.undoing(), Some("File edits"));
			assert!(session.undoable.entries.is_empty());
			assert!(session.solved.is_empty() && session.prepared.is_none());
			session.operation.clone().expect("a state")
		});
		// what comes later shows by itself, and it is another state
		opened.session.update(&mut opened.cx, Session::watch);
		// the listener starts beside everything else, so the file is written until it was heard
		let (began, written) = (Instant::now(), Cell::new(0));
		opened.until(|session| {
			if began.elapsed().as_secs() >= written.get() {
				written.set(written.get() + 1);
				fs::write(folder.join("c"), written.get().to_string()).expect("written");
			}
			session.files().len() == 3 && session.operation.as_ref() != Some(&state)
		});
	}

	#[test]
	fn act_test_no_action_of_git_ever_runs_in_a_repository_of_jj() {
		let sandbox = Sandbox::new();
		// with a remote, without which nothing would be fetched anyway
		let (folder, _) = sandbox.jj_clone();
		fs::write(folder.join("file"), "1").expect("written");
		let mut opened = Opened::with(sandbox.open_jj(&folder));
		opened.until(|session| session.refreshing.is_none());
		opened.refuses(
			&sandbox,
			[
				Action::StageAll,
				Action::Commit(String::from("words"), SignOff::No, Hooks::Run),
				Action::FetchInBackground,
				Action::QuickPush,
				Action::Switch("main".into()),
				Action::Undo(None),
			],
		);
		// and a question that comes before one is none that git is asked
		let commands = sandbox.entries().len();
		// the timer of the fetches in the background begins none and says nothing
		assert!(!opened.session.update(&mut opened.cx, Session::fetch_in_background));
		let session = opened.session.downgrade();
		opened.cx.update(gpui_component::init);
		let (_, window) = opened.cx.add_window_view(|window, cx| Root::new(cx.new(|_| Empty), window, cx));
		window.update(|window, cx| {
			Session::begin(&session, Action::Switch("main".into()), window, cx);
			Session::quick_push(&session, window, cx);
		});
		opened.cx.run_until_parked();
		assert_eq!(opened.report(), Some(Err(Failure::OnlyIn(Tool::Git))));
		assert!(!opened.session.read_with(&opened.cx, |session, _| session.is_busy()));
		assert_eq!(sandbox.entries().len(), commands);
	}

	#[test]
	fn refresh_test_one_that_i_ask_for_while_another_runs_still_saves() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("asked");
		sandbox.runner().save_when_asked(true);
		fs::write(folder.join("file"), "1").expect("written");
		let mut opened = Opened::with(sandbox.open_jj(&folder));
		opened.until(|session| session.refreshing.is_none());
		let saved = |opened: &Opened| opened.session.read_with(&opened.cx, |session, _| session.saved.clone());
		assert_eq!(saved(&opened), Some(Err(HeldBack::Setting)));
		opened.session.update(&mut opened.cx, |session, cx| {
			session.refresh(cx);
			session.refresh_as_asked(cx);
		});
		opened.until(|session| session.refreshing.is_none() && !session.missed_some);
		assert!(matches!(saved(&opened), Some(Ok(Saved { took_something: true, .. }))));
		// nor does one that comes by itself right after it take its place, and it counts for itself alone
		fs::write(folder.join("another"), "1").expect("written");
		opened.session.update(&mut opened.cx, |session, cx| {
			session.refresh_as_asked(cx);
			session.refresh(cx);
		});
		opened.until(|session| session.refreshing.is_none() && !session.missed_some);
		let nothing = Saved { took_something: false, imported: Vec::new(), left_out: Vec::new() };
		assert_eq!(saved(&opened), Some(Ok(nothing)));
		assert_eq!(opened.session.read_with(&opened.cx, |session, _| session.files().len()), 2);
		fs::write(folder.join("another"), "2").expect("written");
		opened.session.update(&mut opened.cx, Session::refresh);
		opened.until(|session| session.refreshing.is_none());
		assert_eq!(saved(&opened), Some(Err(HeldBack::Setting)));
	}

	#[test]
	fn watch_test_refresh_that_i_ask_for_is_not_out_of_date_by_what_it_wrote_itself() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("echo");
		sandbox.runner().save_when_asked(true);
		fs::write(folder.join("file"), "1").expect("written");
		let mut opened = Opened::with(sandbox.open_jj(&folder));
		opened.session.update(&mut opened.cx, |session, cx| {
			session.watch(cx);
			session.refresh_as_asked(cx);
		});
		let is_saved = |session: &Session| matches!(session.saved, Some(Ok(_)));
		opened.until(|session| session.files().len() == 1 && is_saved(session));
		// long enough for the disk to tell of it and for the refresh that follows
		let began = Instant::now();
		while began.elapsed() < Duration::from_secs(2) {
			opened.until(|session| session.refreshing.is_none());
			assert!(opened.session.read_with(&opened.cx, |session, _| is_saved(session)));
			thread::sleep(Duration::from_millis(20));
		}
		fs::write(folder.join("file"), "2").expect("written");
		opened.until(|session| session.saved == Some(Err(HeldBack::Setting)));
	}

	#[test]
	fn refresh_test_save_is_told_once_and_one_without_an_edit_says_nothing() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("told");
		fs::write(folder.join("file"), "1").expect("written");
		let mut opened = Opened::with(sandbox.open_jj(&folder));
		let told = |opened: &mut Opened| {
			opened.cx.update(|cx| Activities::all(cx).iter().map(|line| line.words.clone()).collect::<Vec<_>>())
		};
		opened.until(|session| session.refreshing.is_none());
		assert_eq!(told(&mut opened), ["Refreshed, saved your changes"]);
		opened.cx.executor().advance_clock(Activities::LINGERS);
		opened.cx.run_until_parked();
		assert_eq!(told(&mut opened), [""; 0]);
		opened.session.update(&mut opened.cx, Session::refresh);
		opened.until(|session| session.refreshing.is_none());
		assert_eq!(told(&mut opened), [""; 0]);
		// the words of jj about git are kept as they are
		sandbox.commit(&folder, "by git", "1\n");
		opened.session.update(&mut opened.cx, Session::refresh);
		opened.until(|session| session.refreshing.is_none());
		assert_eq!(told(&mut opened), ["Done importing changes from the underlying Git repo."]);
	}

	#[test]
	fn refresh_test_save_that_another_jj_holds_back_comes_as_soon_as_that_is_done() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("others");
		let mut other = sandbox.jj_in_terminal(&folder);
		fs::write(folder.join("file"), "1").expect("written");
		let mut opened = Opened::with(sandbox.open_jj(&folder));
		opened.until(|session| matches!(session.saved, Some(Err(HeldBack::OtherJj(_)))));
		// the editor goes away, and its jj with it
		fs::write(sandbox.root().join("may end"), "").expect("written");
		assert!(other.wait().expect("ended").success());
		opened.until(|session| matches!(session.saved, Some(Ok(_))) && session.files().len() == 1);
	}

	#[test]
	fn refresh_test_save_that_waits_for_the_app_itself_comes_as_soon_as_that_is_done() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("busy");
		// another window, which also ends without a word that could be heard
		let at_work = smol::block_on(sandbox.open(&folder).alone()).expect("nothing else is at work");
		fs::write(folder.join("file"), "1").expect("written");
		let mut opened = Opened::with(sandbox.open_jj(&folder));
		opened.until(|session| session.saved == Some(Err(HeldBack::Busy)));
		drop(at_work);
		opened.until(|session| matches!(session.saved, Some(Ok(_))) && session.files().len() == 1);
	}

	#[test]
	fn act_test_new_and_edit_of_jj_are_told_and_show_what_is_current_then() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("told");
		sandbox.jj_commit(&folder, "one");
		let (one, before) = (sandbox.jj_change(&folder, "@-"), sandbox.jj_change(&folder, "@"));
		let mut opened = Opened::with(sandbox.open_jj(&folder));
		let edit = jj::Action::Edit(Target::Change(one.clone()));
		let new = jj::Action::New(Target::Current);
		for (action, words) in [(edit, format!("Edited {}", &one[..8])), (new, String::from("Created a new change"))] {
			let ticket = opened.session.update(&mut opened.cx, |session, cx| session.act(action, cx));
			assert_eq!(opened.result(ticket), Ok(Done::Quietly));
			assert_eq!(opened.listed().last().map(|(_, told)| told.clone()), Some(words.clone()));
			let current = sandbox.jj_change(&folder, "@");
			assert_eq!(current == one, words.starts_with("Edited"));
			assert_ne!(current, before);
			opened.until(|session| {
				let head = session.status.ready().map(|status| &status.head);
				matches!(head, Some(Head::Change { change, .. }) if *change == current)
			});
		}
	}
}
