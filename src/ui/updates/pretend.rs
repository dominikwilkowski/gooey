use {
	super::{Stage, Updates},
	crate::{
		activities::Activities,
		update::{Update, UpdateError, Version},
	},
	gpui::App,
	std::{path::PathBuf, time::Duration},
};

/// what an update can have come to
#[derive(Clone, Debug)]
pub enum Pretended {
	Quiet,
	/// github is asked, and says after a moment that there is nothing
	Checking,
	Unchecked(UpdateError),
	/// a new version, which this app can put in its place or not
	Found {
		can_install: bool,
	},
	/// it is on its way, until i stop it
	Downloading,
	NotInstalled(UpdateError),
	/// it starts from this place with the next start
	Installed(PathBuf),
}

impl Updates {
	/// no release will ever have it, so nothing real is found under it
	const NEVER: &'static str = "99.0.0";
	const MOMENT: Duration = Duration::from_secs(3);

	/// shows an update as it would stand then
	pub fn pretend(pretended: Pretended, cx: &mut App) {
		let Some(version) = Version::parse(Self::NEVER).filter(|_| cx.has_global::<Self>()) else {
			return;
		};
		let update = |can_install| Update::pretend(version.clone(), can_install);
		Activities::stop(Self::KEY, cx);
		let stage = match pretended {
			Pretended::Quiet => {
				Activities::dismiss(Self::KEY, cx);
				Stage::Quiet
			}
			Pretended::Checking => {
				Self::pretend_work("Checking for updates\u{2026}", Some(Self::MOMENT), cx);
				Stage::Quiet
			}
			Pretended::Downloading => {
				Self::pretend_work(&format!("Downloading Gooey {version}\u{2026}"), None, cx);
				Stage::Quiet
			}
			Pretended::Unchecked(error) => Stage::Unchecked(error),
			Pretended::Found { can_install } => Stage::Found(update(can_install)),
			Pretended::NotInstalled(error) => Stage::NotInstalled(update(true), error),
			Pretended::Installed(app) => Stage::Installed(update(true), app),
		};
		Self::tell(stage, cx);
	}

	fn pretend_work(doing: &str, ends: Option<Duration>, cx: &mut App) {
		let runner = cx.global::<Self>().runner.clone();
		let job = Self::job(String::from(doing), String::from("Couldn't check for updates"));
		let clock = cx.background_executor().clone();
		let work = async move |_| {
			match ends {
				Some(ends) => clock.timer(ends).await,
				None => std::future::pending().await,
			}
			Ok::<_, UpdateError>(())
		};
		Activities::start(job, &runner, cx, work, |()| String::from("No updates found")).detach();
	}
}
