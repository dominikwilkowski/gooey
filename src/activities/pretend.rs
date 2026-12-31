use {
	super::Activities,
	crate::command::{Report, Reported, Subject},
	gpui::{App, AppContext},
	std::{
		sync::atomic::{AtomicU64, Ordering},
		time::Duration,
	},
};

impl Activities {
	/// has a command run for a while that the app would run by itself, where none is started
	pub fn pretend_reading(subject: Subject, name: &str, lasts: Duration, cx: &mut App) {
		// counted from the other end, where no real command ever gets to
		static NEXT: AtomicU64 = AtomicU64::new(u64::MAX);
		let number = NEXT.fetch_sub(1, Ordering::Relaxed);
		let over = cx.background_executor().timer(lasts);
		let over = match (&subject, &cx.default_global::<Self>().watched) {
			(Subject::Details(folder), Some(runner)) => {
				let stopped = runner.for_details(folder).until_stopped(over);
				cx.background_spawn(async move {
					stopped.await;
				})
			}
			_ => over,
		};
		Self::hear(Report::Began(Reported { number, subject, name: String::from(name) }), cx);
		cx.spawn(async move |cx| {
			over.await;
			cx.update(|cx| Self::hear(Report::Ended(number), cx));
		})
		.detach();
	}
}
