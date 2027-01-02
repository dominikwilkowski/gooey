use {
	super::{Finished, Loaded, NowWaits, Report, Running, Session},
	crate::vcs::{self, Done, Failure, Reach},
	gpui::Context,
	smol::channel::{self, Sender},
	std::{
		mem,
		time::{Duration, Instant},
	},
};

impl Session {
	/// the number of an undo entry that no journal has, so that the undo of something made up never takes back what
	/// i really did
	pub const NO_ENTRY: u64 = u64::MAX;
	/// how often it is looked whether something made up was stopped
	const LOOKS: Duration = Duration::from_millis(50);

	/// lets a change go on for this long and end like this, or until i stop it, without git and without touching
	/// the repository, while everything around it hears the same as of a real one
	pub fn pretend(
		&mut self,
		action: impl Into<vcs::Action>,
		ends: Option<(Duration, Result<Done, Failure>)>,
		cx: &mut Context<Self>,
	) -> u64 {
		let ticket = self.announce(&action.into(), cx);
		let clock = cx.background_executor().clone();
		let began = clock.now();
		let (stop, stopped) = channel::bounded(1);
		let mut real = self.take_turn(ticket, &stop, began);
		cx.spawn(async move |this, cx| {
			let mut covers = false;
			loop {
				clock.timer(Self::LOOKS).await;
				let elapsed = clock.now().saturating_duration_since(began);
				let goes_on = this.update(cx, |this, cx| {
					let is_stopped = stopped.try_recv().is_ok();
					let over = ends.as_ref().filter(|(after, _)| elapsed >= *after);
					let over = over.map(|(_, result)| result.clone());
					let result = if is_stopped { Some(Err(Failure::Stopped)) } else { over };
					let is_over = result.is_some() || this.open_activity(ticket).is_none();
					if !is_over && real.is_none() {
						real = this.take_turn(ticket, &stop, clock.now());
					}
					// a real change that began meanwhile is stopped by its own button again
					if (is_over || this.runs_since(ticket).is_none())
						&& let Some(real) = real.take()
					{
						this.stop = real;
					}
					if is_over && this.runs_since(ticket).is_some() {
						this.running = None;
					}
					if let Some(result) = result {
						this.end_pretended(ticket, result, cx);
					}
					if !covers && elapsed >= Self::COVERS {
						covers = true;
						cx.notify();
					}
					!is_over
				});
				if !goes_on.unwrap_or_default() {
					return;
				}
			}
		})
		.detach();
		ticket
	}

	/// has it run once nothing else does, and gives back what stops a real change, which has that back at the end
	/// only what runs covers the content and can be stopped, and a real change keeps its place
	fn take_turn(&mut self, ticket: u64, stop: &Sender<()>, now: Instant) -> Option<Sender<()>> {
		self.running.is_none().then(|| {
			self.running = Some(Running { ticket, since: now });
			mem::replace(&mut self.stop, stop.clone())
		})
	}

	/// ends it as the end of a real change does
	fn end_pretended(&mut self, ticket: u64, result: Result<Done, Failure>, cx: &mut Context<Self>) {
		let Some(activity) = self.open_activity(ticket) else {
			return;
		};
		let in_background = activity.reach == Reach::BackgroundFetch;
		self.ended(ticket, &result, cx);
		cx.emit(Finished { ticket, result: result.clone() });
		if in_background {
			return;
		}
		if result.is_err() {
			self.call_off_behind(ticket, cx);
		}
		let waits = matches!(result, Err(Failure::InConflict) | Ok(Done::AppliedWithConflicts { .. }));
		match result {
			Err(Failure::InConflict) => self.report = None,
			Err(error) => self.report_failure(error, cx),
			Ok(done) => {
				let mut activity = self.activity.iter();
				let activity = activity.find(|activity| activity.ticket == ticket);
				// what leaves nothing to take back has no undo in its card either
				let made = match done {
					Done::Quietly
					| Done::Widened
					| Done::NothingStashed
					| Done::NothingChanged
					| Done::NothingToUndo
					| Done::PulledFirst => &[][..],
					Done::Undone(_) | Done::UndoneHereOnly(_) | Done::UndoneTo { .. } | Done::GitSays(_) => &[],
					_ => &[Self::NO_ENTRY],
				};
				self.report = activity.and_then(|activity| Report::of(&done, activity, made)).map(Ok);
			}
		}
		if waits {
			cx.emit(NowWaits);
		}
		self.refresh(cx);
	}

	/// lets every view look as if git gave this answer to each of its questions, or none yet, until the next refresh
	pub fn pretend_answer(&mut self, error: Option<&Failure>, cx: &mut Context<Self>) {
		fn answer<Value>(error: Option<&Failure>) -> Loaded<Value> {
			error.map_or(Loaded::Loading, |error| Loaded::Failed(error.clone()))
		}
		self.refreshing = None;
		self.status = answer(error);
		self.references = answer(error);
		self.committer = answer(error);
		self.in_progress = answer(error);
		cx.notify();
	}
}

#[cfg(test)]
mod tests {
	use {
		crate::{
			git::{Action, Done, FetchFrom},
			sandbox::Sandbox,
			ui::{debug_screen::samples::Samples, session::Opened},
			vcs::Failure,
		},
		std::time::Duration,
	};

	impl Opened {
		/// lets some time go by for what is made up
		fn after(&mut self, seconds: u64) {
			for _ in 0..seconds * 10 {
				self.cx.executor().advance_clock(Duration::from_millis(100));
				self.cx.run_until_parked();
			}
		}

		fn pretend(&mut self, action: &Action, ends: Option<(Duration, Result<Done, Failure>)>) -> u64 {
			self.cx.update(|cx| self.session.update(cx, |session, cx| session.pretend(action.clone(), ends, cx)))
		}
	}

	#[test]
	fn pretend_test_what_never_ends_goes_on_until_it_is_stopped_and_leaves_nothing_behind() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("here", &[("file", b"1\n")]);
		let mut opened = Opened::new(&sandbox, &folder);
		let ticket = opened.pretend(&Action::Fetch(FetchFrom::default()), None);
		opened.after(5);
		assert!(opened.session.read_with(&opened.cx, |session, _| session.runs_since(ticket).is_some()));
		opened.cx.update(|cx| opened.session.update(cx, |session, cx| session.cancel_activity(ticket, cx)));
		opened.after(1);
		assert!(opened.session.read_with(&opened.cx, |session, _| session.runs_since(ticket).is_none()));
		// a real change goes through after it
		std::fs::write(folder.join("file"), "2\n").expect("written");
		let staged = opened.act(Action::StageAll);
		opened.until(|session| session.runs_since(staged).is_none());
		assert_eq!(sandbox.git(&folder, &["diff", "--cached", "--name-only"]).output, b"file\n");
	}

	#[test]
	fn pretend_test_every_action_and_every_end_is_taken_and_the_repository_stays_as_it_was() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("here", &[("file", b"1\n")]);
		let mut opened = Opened::new(&sandbox, &folder);
		let done = Samples::done().into_iter().map(Ok);
		let ends = done.chain(Samples::errors().into_iter().map(Err)).collect::<Vec<_>>();
		let mut actions = Samples::actions();
		let some = actions.clone();
		// every end once, and each action at least once
		actions.extend(some.into_iter().cycle().take(ends.len().saturating_sub(actions.len())));
		for (action, end) in actions.iter().zip(ends.iter().cycle()) {
			let ticket = opened.pretend(action, Some((Duration::ZERO, end.clone())));
			opened.after(1);
			let runs = opened.session.read_with(&opened.cx, |session, _| session.runs_since(ticket).is_some());
			assert!(!runs, "{action:?} {end:?}");
		}
		assert_eq!(sandbox.git(&folder, &["status", "--porcelain"]).output, b"");
		assert_eq!(sandbox.git(&folder, &["rev-list", "--all", "--count"]).output, b"1\n");
	}
}
