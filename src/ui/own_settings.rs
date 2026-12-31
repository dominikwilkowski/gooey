use {
	super::{Gooey, preferences::Preferences, setting_changes::SettingChanges},
	crate::{
		activities::{Activities, Job, Stops, Work},
		git::{Done, GitError, Setup, Signing, Undoable},
	},
	gpui::{
		App, AppContext, Context, Entity, Global, IntoElement, ParentElement, Render, SharedString, Styled, Task, Text,
		Window, div, prelude::*,
	},
	gpui_component::{ActiveTheme, Disableable, Sizable, button::Button, v_flex},
	gpui_kit_assets::IconName,
	std::sync::Arc,
};

/// tells every view that my own git settings or the allowed signers are other ones now
pub struct OwnSettingsChanged;

impl Global for OwnSettingsChanged {}

/// what the tabs of the preferences change in my own git settings and in the list of allowed signers, with the undo of
/// it, which is apart from the one of every repository
pub struct OwnSettings {
	/// nothing without an activity log, because then no command runs
	signing: Option<Signing>,
	undoable: Undoable,
	failure: Option<SharedString>,
	looking: Option<Task<()>>,
}

impl OwnSettings {
	pub fn new(signing: Option<Signing>, cx: &mut App) -> Entity<Self> {
		cx.new(|cx| {
			cx.observe_global::<OwnSettingsChanged>(Self::look).detach();
			let mut own = Self { signing, undoable: Undoable::default(), failure: None, looking: None };
			own.look(cx);
			own
		})
	}

	pub fn signing(&self) -> Option<Signing> {
		self.signing.clone()
	}

	/// looks what an undo would take back
	fn look(&mut self, cx: &mut Context<Self>) {
		let Some(signing) = self.signing() else {
			return;
		};
		let undoable = cx.background_spawn(async move { signing.undoable() });
		self.looking = Some(cx.spawn(async move |this, cx| {
			let undoable = undoable.await;
			// the tab may be closed by now
			this
				.update(cx, |this, cx| {
					this.undoable = undoable;
					cx.notify();
				})
				.ok();
		}));
	}

	fn fail(&mut self, failure: Option<GitError>, cx: &mut Context<Self>) {
		self.failure = failure.map(|error| SharedString::from(error.to_string()));
		cx.notify();
	}

	/// changes something away from the window, tells every view, and says whether it went through
	/// the task has to be kept or detached, and only a detached one goes on when the window closes meanwhile
	pub fn change<Changing>(
		&mut self,
		cx: &mut Context<Self>,
		change: impl FnOnce(Signing) -> Changing + Send + 'static,
	) -> Task<bool>
	where
		Changing: Future<Output = Result<Done, GitError>> + Send + 'static,
	{
		let Some(signing) = self.signing() else {
			return Task::ready(false);
		};
		// the undo names the newest change, which will be another one, so it waits for what is read afterwards
		self.looking = None;
		self.undoable.entries.clear();
		cx.notify();
		let job = Job {
			key: "own-settings".into(),
			icon: IconName::Settings,
			doing: String::from("Changing your Git settings"),
			failed: String::from("Couldn't change your Git settings"),
			stops: Stops::Never,
			// the window that asked for it says why
			explain: None,
		};
		let runner = Arc::clone(&signing.runner);
		let begin = move |work: Work| change(signing.through(work.runner()));
		let changing = Activities::start(job, &runner, cx, begin, |_| String::from("Changed your Git settings"));
		cx.spawn(async move |this, cx| {
			let changed = changing.await;
			let went_through = matches!(changed, Some(Ok(_)));
			cx.update(|cx| {
				let mut failure = changed.and_then(Result::err);
				this.update(cx, |this, cx| this.fail(failure.take(), cx)).ok();
				// a tab that is gone took nothing of it, so the window says it
				Preferences::tell(failure, cx);
				cx.set_global(OwnSettingsChanged);
			});
			went_through
		})
	}

	/// asks something away from the window and hands the answer on, or says why there is none
	/// what is answered gets the settings themselves, because a sheet can stay open longer than the tab that asked,
	/// and its button still has to do what it says
	pub fn ask<Asked: Send + 'static, Asking>(
		this: &Entity<Self>,
		window: &mut Window,
		cx: &mut App,
		ask: impl FnOnce(Signing) -> Asking,
		answered: impl FnOnce(Asked, Entity<Self>, &mut Window, &mut App) + 'static,
	) where
		Asking: Future<Output = Result<Asked, GitError>> + Send + 'static,
	{
		let Some(signing) = this.read(cx).signing() else {
			return;
		};
		let (own, this) = (this.entity_id(), this.downgrade());
		let asking = cx.background_spawn(ask(signing));
		let looking = window.spawn(cx, async move |cx| {
			let asked = asking.await;
			// the window may be closed by now
			cx.update(|window, cx| {
				// a sheet about a tab that is gone would stand over another one
				let Some(this) = this.upgrade() else {
					return;
				};
				let (asked, failure) = match asked {
					Ok(asked) => (Some(asked), None),
					Err(error) => (None, Some(error)),
				};
				this.update(cx, |this, cx| this.fail(failure, cx));
				if let Some(asked) = asked {
					answered(asked, this, window, cx);
				}
			})
			.ok();
		});
		Gooey::ask_once(own, looking, window, cx);
	}

	/// shows what a change would write into my own settings, and writes it after a yes
	pub fn propose<Asking>(this: &Entity<Self>, window: &mut Window, cx: &mut App, ask: impl FnOnce(Signing) -> Asking)
	where
		Asking: Future<Output = Result<Setup, GitError>> + Send + 'static,
	{
		Self::ask(this, window, cx, ask, |setup, this, window, cx| {
			SettingChanges::ask(setup, window, cx, move |setup, cx| {
				let write = move |signing: Signing| async move { signing.set_up(&setup).await };
				this.update(cx, |this, cx| this.change(cx, write).detach());
			});
		});
	}
}

impl Render for OwnSettings {
	fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
		let failure = match &self.signing {
			Some(_) => self.failure.clone(),
			None => Some("Gooey doesn't run Git without its activity log".into()),
		};
		let failure = failure.map(|failure| {
			let words = Text::new("own-settings-failure".into(), failure);
			div().text_sm().text_color(cx.theme().danger).child(words)
		});
		let newest = self.undoable.entries.first().copied();
		let undo = (self.undoable != Undoable::default()).then(|| {
			let title = format!("Undo {}", self.undoable.title);
			Button::new("undo-own-settings")
				.debug_selector(|| String::from("undo-own-settings"))
				.label(String::from(title.trim_end()))
				.small()
				.disabled(newest.is_none())
				.on_click(cx.listener(move |this, _, _, cx| {
					this.change(cx, move |signing| async move { signing.undo(newest).await }).detach()
				}))
		});
		v_flex().items_start().gap_2().children(failure).children(undo)
	}
}

#[cfg(test)]
mod tests {
	use super::OwnSettings;

	impl OwnSettings {
		pub fn failed(&self) -> bool {
			self.failure.is_some()
		}
	}
}
