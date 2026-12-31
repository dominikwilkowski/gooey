use {
	super::Activities,
	crate::command::{Report, Reported, Subject},
	gpui::App,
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
		Self::hear(Report::Began(Reported { number, subject, name: String::from(name) }), cx);
		cx.spawn(async move |cx| {
			cx.background_executor().timer(lasts).await;
			cx.update(|cx| Self::hear(Report::Ended(number), cx));
		})
		.detach();
	}
}
