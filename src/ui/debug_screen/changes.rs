use {
	super::{DebugWindow, Picker, samples::Samples},
	crate::{
		git::{Action, Done, FetchFrom, PullFrom},
		vcs::{self, Failure},
	},
	gpui::{App, Context, IntoElement, ParentElement, Render, Styled, Window, div, px},
	gpui_component::{h_flex, select::Select, v_flex},
	std::time::Duration,
};

/// the page that has a change of the open repository end in every way there is, without git
pub struct ChangesPage {
	action: Picker,
	/// how it ends, where the first one is never
	end: Picker,
	after: Picker,
}

impl ChangesPage {
	const AFTER: [Duration; 5] =
		[Duration::ZERO, Duration::from_secs(1), Duration::from_secs(3), Duration::from_secs(10), Duration::from_secs(60)];
	const BEHIND: usize = 3;

	pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
		let actions = Self::actions().map(|action| Self::name(&action)).collect::<Vec<_>>();
		let done = Samples::done().into_iter().map(|done| format!("Done: {}", Samples::titled(&done)));
		let failed = Samples::errors().into_iter().map(|error| format!("Failed: {}", Samples::titled(&error)));
		let ends = [String::from("Never, until it's stopped")].into_iter().chain(done).chain(failed);
		let after = Self::AFTER.map(|after| match after.as_secs() {
			0 => String::from("At once"),
			seconds => format!("After {seconds} s"),
		});
		Self {
			action: DebugWindow::picker(actions, window, cx),
			end: DebugWindow::picker(ends, window, cx),
			after: DebugWindow::picker(after, window, cx),
		}
	}

	/// the ones of both tools, because what an open repository shows of them is the same code
	fn actions() -> impl Iterator<Item = vcs::Action> {
		let of_git = Samples::actions().into_iter().map(vcs::Action::Git);
		of_git.chain(Samples::jj_actions().into_iter().map(vcs::Action::Jj))
	}

	fn name(action: &vcs::Action) -> String {
		match action {
			vcs::Action::Git(action) => Samples::name(action),
			vcs::Action::Jj(action) => format!("jj: {}", Samples::name(action)),
		}
	}

	/// the end at this place of the list
	pub fn end(place: usize) -> Option<Result<Done, Failure>> {
		let done = Samples::done().into_iter().map(Ok);
		let mut ends = done.chain(Samples::errors().into_iter().map(Err));
		ends.nth(place.checked_sub(1)?)
	}

	fn fire(action: impl Into<vcs::Action>, after: Duration, end: Option<Result<Done, Failure>>, cx: &mut App) {
		let action = action.into();
		let words = Self::name(&action);
		DebugWindow::in_repository(cx, |session, _, cx| {
			let ends = end.map(|end| (after, end));
			session.update(cx, |session, cx| session.pretend(action, ends, cx));
		});
		DebugWindow::say(format!("Fired {words}"), cx);
	}

	/// one of the most wanted ones, with one click
	fn ready_made(
		label: &'static str,
		action: fn() -> Action,
		seconds: u64,
		end: fn() -> Result<Done, Failure>,
	) -> impl IntoElement {
		DebugWindow::button(label, move |_, cx| Self::fire(action(), Duration::from_secs(seconds), Some(end()), cx))
	}
}

impl Render for ChangesPage {
	fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
		let row = |label: &'static str, picker: &Picker| {
			let select = Select::new(picker).accessibility_label(label).menu_width(px(560.));
			let label = div().flex_none().w(px(70.)).text_right().child(label);
			h_flex().gap_3().child(label).child(div().flex_1().min_w_0().child(select))
		};
		let picked = |this: &Self, cx: &App| {
			let action = Self::actions().nth(DebugWindow::picked(&this.action, cx));
			let after = Self::AFTER[DebugWindow::picked(&this.after, cx)];
			action.map(|action| (action, after, Self::end(DebugWindow::picked(&this.end, cx))))
		};
		let one = DebugWindow::button("Fire", |_, _| {}).on_click(cx.listener(move |this, _, _, cx| {
			if let Some((action, after, end)) = picked(this, cx) {
				Self::fire(action, after, end, cx);
			}
		}));
		let many = DebugWindow::button("Fire with 3 Behind It", |_, _| {}).on_click(cx.listener(move |this, _, _, cx| {
			if let Some((action, after, end)) = picked(this, cx) {
				Self::fire(action, after, end.clone(), cx);
				for behind in 1..=Self::BEHIND {
					let later = after + DebugWindow::MOMENT * behind as u32;
					Self::fire(Action::StageAll, later, end.as_ref().map(|_| Ok(Done::Quietly)), cx);
				}
			}
		}));
		let only =
			DebugWindow::button("Only Show Its End", |_, _| {}).on_click(cx.listener(|this, _, _, cx| {
				match Self::end(DebugWindow::picked(&this.end, cx)) {
					Some(Err(error)) => DebugWindow::in_repository(cx, |session, _, cx| {
						session.update(cx, |session, cx| session.explain(error, cx));
					}),
					Some(Ok(done)) => DebugWindow::say(done.to_string(), cx),
					None => DebugWindow::say("It never ends, so there's nothing to show", cx),
				}
			}));
		let fetch = || Action::Fetch(FetchFrom::default());
		let pull = || Action::Pull(PullFrom::default());
		let check_out = || Action::Switch("feature/login".into());
		v_flex()
			.child(
				DebugWindow::section(
					"Any Action, Any End",
					"The open repository shows it like a real one, but neither Git nor jj runs and nothing changes. Some pairs can't happen for real.",
					cx,
				)
				.child(row("Action:", &self.action))
				.child(row("Ends:", &self.end))
				.child(row("When:", &self.after))
				.child(DebugWindow::wrapped().pl(px(82.)).child(one).child(many).child(only)),
			)
			.child(
				DebugWindow::section("Ready-made", "", cx).child(
					DebugWindow::wrapped()
						.child(Self::ready_made("Fetch", fetch, 3, || Ok(Done::Quietly)))
						.child(Self::ready_made("Fetch Can't Log In", fetch, 2, || Err(Samples::login_failure())))
						.child(Self::ready_made(
							"Background Fetch Finds News",
							|| Action::FetchInBackground,
							2,
							|| Ok(Done::Found(Samples::news())),
						))
						.child(Self::ready_made(
							"Background Fetch Fails",
							|| Action::FetchInBackground,
							2,
							|| Err(Samples::login_failure()),
						))
						.child(Self::ready_made("Pull Hits a Conflict", pull, 2, || Err(Failure::InConflict)))
						.child(Self::ready_made("Push Is Rejected", Samples::push, 3, || Err(Samples::rejected())))
						.child(Self::ready_made("Slow Check Out", check_out, 8, || Ok(Done::Quietly)))
						.child(Self::ready_made("Check Out Hook Fails", check_out, 2, || {
							Err(Failure::HookFailedAfterwards(Box::new(Samples::refused("The hook says no\n"))))
						}))
						.child(Self::ready_made("Commit Can't Sign", Samples::commit, 1, || Err(Samples::not_signed()))),
				),
			)
	}
}
