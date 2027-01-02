use {
	super::{
		push_view::Closed,
		session::{Finished, Session},
	},
	crate::vcs::DraftFile,
	gpui::{App, AppContext, Context, Entity, EventEmitter, Subscription, Task},
	smol::channel::{self, Receiver},
	std::{mem, time::Duration},
};

/// what was typed for a message that isn't written yet, on its way to the disk, for the day the app ends without a
/// word
pub struct Draft {
	file: DraftFile,
	/// waits until i stop typing to write the draft down
	keeping: Option<Task<()>>,
	/// the read or the last write of the draft, which the next write waits for, with the draft that was last read
	/// from the disk or written there, which a write that failed leaves as it was
	writing: Task<(String, String)>,
	/// whether the fields have taken in what the disk had
	pub is_restored: bool,
}

impl Draft {
	/// for how long nothing is typed before the draft is written down
	pub const TYPED: Duration = Duration::from_millis(500);

	/// asks the disk for the draft of the last time, which comes through the channel
	pub fn new(file: DraftFile, cx: &App) -> (Self, Receiver<(String, String)>) {
		let (found, restored) = channel::bounded(1);
		let from = file.clone();
		let writing = cx.background_spawn(async move {
			let draft = from.read();
			found.try_send(draft.clone()).ok();
			draft
		});
		(Self { file, keeping: None, writing, is_restored: false }, restored)
	}

	/// the draft of the last time behind what i typed before the disk had it ready, so that neither is lost
	/// joining them once more changes nothing
	pub fn joined(typed: &(String, String), kept: &(String, String)) -> (String, String) {
		let is_begun = typed.0 == kept.0 && kept.1.starts_with(&typed.1);
		if is_begun || *typed == Default::default() {
			return kept.clone();
		}
		let parts = [&typed.1, &kept.0, &kept.1].map(String::as_str);
		let parts = parts.into_iter().filter(|part| !part.is_empty());
		(typed.0.clone(), parts.collect::<Vec<_>>().join("\n\n"))
	}

	/// writes the draft down where it is another one than the disk has, away from the window
	/// a disk that refuses it changes nothing for the fields, which still hold it, and the next write tries again
	pub fn keep(&mut self, now: (String, String), cx: &App) {
		let (file, is_restored) = (self.file.clone(), self.is_restored);
		let before = mem::replace(&mut self.writing, Task::ready(Default::default()));
		self.writing = cx.background_spawn(async move {
			// in turn, or a message that is in a commit by now could be written after it was removed
			let was = before.await;
			// a window can close before its fields have what the disk had
			let now = match is_restored {
				true => now,
				false => Self::joined(&now, &file.read()),
			};
			match was == now || file.keep(&was, &now).is_ok() {
				true => now,
				false => was,
			}
		});
	}

	/// writes the draft down for the last time, and gives back what is still being written
	/// one whose message is in a commit by now is not brought back where its file is gone
	pub fn keep_the_last(&mut self, mine: (String, String), is_committed: bool, cx: &App) -> Task<(String, String)> {
		self.keep(mine.clone(), cx);
		let last = mem::replace(&mut self.writing, Task::ready(Default::default()));
		if is_committed {
			return last;
		}
		let file = self.file.clone();
		cx.background_spawn(async move {
			let (kept, nothing) = (last.await, Default::default());
			// a commit in another window can have taken the file away, which held the message of that window by then
			let is_gone = mine != nothing && file.read() == nothing;
			match is_gone && file.keep(&nothing, &mine).is_ok() {
				true => mine,
				false => kept,
			}
		})
	}

	/// takes a text off the disk that was written down for the last time, once the change that makes use of it is over
	/// `is_used` says so when it hears of the end, because nobody else is left to hear of it
	pub fn forget_after(
		file: DraftFile,
		last: Task<(String, String)>,
		ticket: u64,
		session: &Entity<Session>,
		is_used: impl Fn(&Entity<Session>, &Finished, &mut App) -> bool + 'static,
		cx: &mut App,
	) {
		let mut last = Some(last);
		let hear = move |session: Entity<Session>, finished: &Finished, cx: &mut App| {
			let Some(last) = last.take_if(|_| finished.ticket == ticket) else {
				return;
			};
			let (file, is_used) = (file.clone(), is_used(&session, finished, cx));
			let write = async move {
				let kept = last.await;
				if is_used {
					file.keep(&kept, &Default::default()).ok();
				}
			};
			cx.background_spawn(write).detach();
		};
		cx.subscribe(session, hear).detach();
	}

	/// lets the view write its draft down once nothing was typed for a moment
	pub fn keep_soon<View: 'static>(&mut self, cx: &mut Context<View>, keep: fn(&mut View, &mut Context<View>)) {
		self.keeping = Some(cx.spawn(async move |this, cx| {
			cx.background_executor().timer(Self::TYPED).await;
			// a write that has begun is not called off by the next key
			this.update(cx, keep).ok();
		}));
	}
}

/// a screen whose words are there again after the app ended, until they were made use of or called off
pub trait Typing: EventEmitter<Closed> + Sized + 'static {
	/// what it writes down, which is nothing before it is known what the words are for and once it is over
	fn draft(&mut self) -> &mut Option<Draft>;

	/// what is to outlive the screen, and nothing where nothing was typed
	fn unwritten(&self, cx: &App) -> (String, String);

	/// the change of the session that makes use of the words right now
	fn sending(&self) -> Option<(u64, Entity<Session>)>;

	/// has the words outlive the screen where that goes away without being over
	fn outlive(cx: &mut Context<Self>) -> [Subscription; 3] {
		[
			cx.subscribe_self(|this: &mut Self, _: &Closed, cx| {
				// what i never got to see is no text that i called off
				if let Some(mut draft) = this.draft().take_if(|draft| draft.is_restored) {
					draft.keep_the_last(Default::default(), true, cx).detach();
				}
			}),
			cx.on_release(|this, cx| {
				let Some((file, last)) = this.keep_the_last(cx) else {
					return;
				};
				match this.sending() {
					Some((ticket, session)) => {
						Draft::forget_after(file, last, ticket, &session, |_, finished, _| finished.result.is_ok(), cx);
					}
					None => last.detach(),
				}
			}),
			cx.on_app_quit(|this, cx| {
				let last = this.keep_the_last(cx);
				async move {
					if let Some((_, last)) = last {
						last.await;
					}
				}
			}),
		]
	}

	fn keep_the_last(&mut self, cx: &mut App) -> Option<(DraftFile, Task<(String, String)>)> {
		let now = self.unwritten(cx);
		let mut draft = self.draft().take()?;
		Some((draft.file.clone(), draft.keep_the_last(now, draft.is_restored, cx)))
	}

	/// writes the words down once nothing was typed for a moment
	fn keep_soon(&mut self, cx: &mut Context<Self>) {
		if let Some(draft) = self.draft() {
			draft.keep_soon(cx, |this: &mut Self, cx| {
				let now = this.unwritten(cx);
				if let Some(draft) = this.draft() {
					draft.keep(now, cx);
				}
			});
		}
	}
}
