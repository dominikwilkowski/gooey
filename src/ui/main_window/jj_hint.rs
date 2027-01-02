use {
	super::{Loaded, MainWindow, Open, Session},
	crate::{
		ui::{bar::Bar, switching::Switching},
		vcs::{Switch, Tool},
	},
	gpui::{AnyElement, AppContext, Context, Entity, InteractiveElement, IntoElement, ParentElement, Styled, div},
	gpui_component::{
		button::{Button, ButtonVariants},
		v_flex,
	},
	std::sync::Arc,
};

/// the question whether to go on with jj in a repository of git that somebody works on with it
impl MainWindow {
	/// looks for the changes of jj once, right after a repository was opened
	pub(super) fn look_for_jj(&self, session: &Entity<Session>, cx: &mut Context<Self>) {
		let Some(git) = session.read(cx).repository.git().cloned() else {
			return;
		};
		let (look, session) = (cx.background_spawn(async move { Switch::is_worth_asking(&git).await }), session.clone());
		cx.spawn(async move |this, cx| {
			let is_worth_asking = look.await;
			this
				.update(cx, |this, cx| {
					if let Some(open) = this.open_of(&session) {
						open.hints_at_jj = is_worth_asking;
						cx.notify();
					}
				})
				.ok();
		})
		.detach();
	}

	/// the view of a repository, below that question while it is not answered
	pub(super) fn below_the_hint(&self, open: &Open, cx: &Context<Self>) -> AnyElement {
		let content = self.content(open);
		if !open.hints_at_jj {
			return content;
		}
		let uses = Button::new("hint-use")
			.debug_selector(|| String::from("bar Use Jujutsu"))
			.label("Use Jujutsu")
			.primary()
			.on_click(cx.listener(|this, _, window, cx| {
				if let Some(open) = this.ready() {
					let repository = &open.session.read(cx).repository;
					let (folder, runner) = (repository.folder().to_path_buf(), Arc::clone(repository.runner()));
					Switching::ask(cx.entity_id(), folder, Tool::Jj, runner, window, cx, |_| {});
				}
			}));
		let dismiss = Button::new("hint-dismiss")
			.debug_selector(|| String::from("bar Dismiss"))
			.label("Dismiss")
			.on_click(cx.listener(|this, _, _, cx| this.dismiss_jj(cx)));
		let words = "This repository has changes made with Jujutsu. Do you want to use it here?";
		let bar = Bar::question(words, [uses, dismiss]);
		v_flex().size_full().child(bar).child(div().flex_1().min_h_0().child(content)).into_any_element()
	}

	fn dismiss_jj(&mut self, cx: &mut Context<Self>) {
		let Some(Loaded::Ready(open)) = &mut self.open else {
			return;
		};
		open.hints_at_jj = false;
		cx.notify();
		let session = open.session.clone();
		let folder = open.folder(cx);
		let dismissed = cx.background_spawn(async move { Switch::dismiss(&folder).await });
		cx.spawn(async move |_, cx| {
			if let Err(error) = dismissed.await {
				session.update(cx, |session, cx| session.report_failure(error, cx));
			}
		})
		.detach();
	}
}
