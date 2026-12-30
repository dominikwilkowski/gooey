use {
	super::{Gooey, main_window::MainWindow, session::Session},
	crate::settings::Settings,
	gpui::{App, Entity},
	std::{
		net::{Ipv4Addr, Ipv6Addr, UdpSocket},
		time::Duration,
	},
};

/// the fetch of an open repository that nobody asks for
pub struct BackgroundFetch;

impl BackgroundFetch {
	/// how long a repository that was just opened has to itself, for git to read what the window shows
	const READS: Duration = Duration::from_secs(3);
	/// how often it is looked whether it is time, so that another interval counts at once
	const LOOKS: Duration = Duration::from_secs(60);

	/// fetches soon after a repository was opened, and from then on in the interval of the settings,
	/// for as long as a window shows it
	pub fn begin(session: &Entity<Session>, cx: &mut App) {
		let may_fetch = |session: &_, cx: &_| Self::is_shown(session, cx) && Self::has_a_network();
		Self::repeat(session, may_fetch, cx);
	}

	/// whether a window has the repository open, which one that is put aside for another or for the list is not
	fn is_shown(session: &Entity<Session>, cx: &App) -> bool {
		let mut windows = cx.windows().into_iter();
		windows.any(|window| {
			let view = Gooey::view::<MainWindow>(window, cx);
			view.is_some_and(|view| view.read(cx).session() == Some(session))
		})
	}

	fn repeat(session: &Entity<Session>, may_fetch: fn(&Entity<Session>, &App) -> bool, cx: &mut App) {
		let session = session.downgrade();
		let fetching = cx.spawn(async move |cx| {
			cx.background_executor().timer(Self::READS).await;
			let mut waited = Duration::MAX;
			while let Some(session) = session.upgrade() {
				cx.update(|cx| {
					let interval = Settings::current(cx).fetches.duration();
					let is_due = interval.is_some_and(|interval| waited >= interval);
					// what can't be fetched now is looked at again a minute later
					if is_due && may_fetch(&session, cx) && session.update(cx, |session, cx| session.fetch_in_background(cx)) {
						waited = Duration::ZERO;
					}
				});
				drop(session);
				cx.background_executor().timer(Self::LOOKS).await;
				waited = waited.saturating_add(Self::LOOKS);
			}
		});
		fetching.detach();
	}

	/// whether there is a way out of this mac
	/// a socket of this kind sends nothing when it connects, the system only looks for a route to the address, which
	/// is one of those that are kept for examples and belong to nobody
	fn has_a_network() -> bool {
		let old =
			UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).and_then(|socket| socket.connect((Ipv4Addr::new(192, 0, 2, 1), 9)));
		let new = || {
			UdpSocket::bind((Ipv6Addr::UNSPECIFIED, 0))
				.and_then(|socket| socket.connect((Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 1), 9)))
		};
		old.is_ok() || new().is_ok()
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{super::session::Opened, BackgroundFetch},
		crate::{
			sandbox::Sandbox,
			settings::{FetchInterval, SettingsFile},
			ui::{Gooey, main_window::MainWindow},
		},
		gpui::TestAppContext,
		std::{
			thread,
			time::{Duration, Instant},
		},
	};

	impl Opened {
		/// lets some minutes go by, and waits for the fetch that may have begun in each of them
		fn wait(&mut self, minutes: usize) {
			for _ in 0..minutes {
				self.cx.executor().advance_clock(Duration::from_secs(60));
				self.until(|session| {
					let mut activity = session.activity.iter();
					activity.all(|activity| activity.result.is_some())
				});
			}
		}
	}

	#[test]
	fn repeat_test_interval_counts_from_the_last_fetch_and_another_one_counts_at_once() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("timed");
		let mut opened = Opened::new(&sandbox, &folder);
		let file = SettingsFile::open(sandbox.root().join("settings.json")).expect("settings");
		opened.cx.update(|cx| {
			cx.set_global(file.clone());
			BackgroundFetch::repeat(&opened.session, |_, _| true, cx);
		});
		let set = |interval: FetchInterval| file.edit(|settings| settings.fetches = interval);
		opened.cx.run_until_parked();
		assert_eq!(sandbox.fetches(), 0, "while the window still reads");
		// soon after it was opened, and then every ten minutes
		opened.wait(1);
		assert_eq!(sandbox.fetches(), 1);
		opened.wait(9);
		assert_eq!(sandbox.fetches(), 1);
		opened.wait(1);
		assert_eq!(sandbox.fetches(), 2);
		set(FetchInterval::Never);
		opened.wait(90);
		assert_eq!(sandbox.fetches(), 2);
		set(FetchInterval::FiveMinutes);
		opened.wait(1);
		assert_eq!(sandbox.fetches(), 3);
		opened.wait(4);
		assert_eq!(sandbox.fetches(), 3);
		opened.wait(1);
		assert_eq!(sandbox.fetches(), 4);
	}

	#[test]
	fn repeat_test_nothing_is_fetched_without_a_network_or_a_remote_or_after_the_window_closed() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("offline");
		let mut opened = Opened::new(&sandbox, &folder);
		opened.cx.update(|cx| BackgroundFetch::repeat(&opened.session, |_, _| false, cx));
		opened.wait(30);
		let alone = sandbox.committed("alone", &[("file", b"1\n")]);
		let mut without_remote = Opened::new(&sandbox, &alone);
		without_remote.cx.update(|cx| BackgroundFetch::repeat(&without_remote.session, |_, _| true, cx));
		without_remote.wait(30);
		let Opened { cx, session, .. } = Opened::new(&sandbox, &folder);
		cx.update(|cx| BackgroundFetch::repeat(&session, |_, _| true, cx));
		drop(session);
		cx.executor().advance_clock(Duration::from_secs(3600));
		cx.run_until_parked();
		assert_eq!(sandbox.fetches(), 0);
	}

	#[test]
	fn is_shown_test_repository_that_is_put_aside_is_not_until_it_comes_back() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("aside", &[("file", b"1\n")]);
		let gooey = Gooey::sandboxed(&sandbox);
		let mut cx = TestAppContext::single();
		cx.update(gpui_component::init);
		cx.update(|cx| {
			cx.bind_keys(Gooey::keys());
			gooey.show_window(Some(folder), cx);
		});
		cx.run_until_parked();
		let window = cx.windows()[0];
		let view = cx.update(|cx| Gooey::view::<MainWindow>(window, cx).expect("a window"));
		let began = Instant::now();
		let session = loop {
			cx.run_until_parked();
			if let Some(session) = view.read_with(&cx, |view, _| view.session().cloned()) {
				break session;
			}
			assert!(began.elapsed() < Duration::from_secs(60), "never open");
			thread::sleep(Duration::from_millis(5));
		};
		assert!(cx.update(|cx| BackgroundFetch::is_shown(&session, cx)));
		cx.simulate_keystrokes(window, "cmd-ctrl-r");
		assert!(!cx.update(|cx| BackgroundFetch::is_shown(&session, cx)));
	}
}
