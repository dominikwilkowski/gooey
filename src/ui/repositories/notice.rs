use {
	super::{RepositoriesView, rows::Picked},
	crate::{
		repository::{Folder, Listed, Move, RemovedGroup},
		ui::Gooey,
	},
	gpui::{AnyElement, App, Context, Div, IntoElement, ParentElement, Styled, Text, div, prelude::*, px},
	gpui_component::{
		ActiveTheme, Sizable,
		button::{Button, ButtonVariants},
		h_flex,
		progress::Progress,
		v_flex,
	},
};

/// what the button of a notice does
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Offer {
	/// opens what was just made
	Open(Folder),
	/// lists a repository again, before the one that it stood before
	PutBack(Listed, Option<Folder>),
	/// brings a folder of the list back, with what was in it
	PutGroupBack(RemovedGroup),
	/// moves a repository back to where it was
	MoveBack(Move),
}

/// how something ended that no repository can report, because it was about the list or about a new one
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Notice {
	pub text: String,
	pub failed: bool,
	pub offer: Option<Offer>,
}

impl Notice {
	pub fn done(text: String, offer: Option<Offer>) -> Self {
		Self { text, failed: false, offer }
	}

	pub fn failed(text: impl ToString) -> Self {
		Self { text: text.to_string(), failed: true, offer: None }
	}
}

impl RepositoriesView {
	/// the notices and the move that runs, which stand over the lower edge of whatever is on screen
	pub fn cards(&self, cx: &Context<Self>) -> Option<AnyElement> {
		let theme = cx.theme();
		let moving = self.moving.as_ref().map(|moving| {
			let text = format!("Moving \u{201c}{}\u{201d} to \u{201c}{}\u{201d}\u{2026}", moving.from, moving.to);
			let bar = Progress::new("moving").xsmall().loading(true).value(100.);
			Self::card(cx).child(v_flex().min_w_0().gap_1p5().child(text).child(bar))
		});
		// the last one is on top, where it is in sight without scrolling
		let notices = self.notices.iter().enumerate().rev();
		let notices = notices.map(|(index, notice)| {
			let text = div()
				.id(("notice", index))
				.min_w_0()
				.max_h(px(120.))
				.overflow_y_scroll()
				.when(notice.failed, |text| text.text_color(theme.danger))
				.child(Text::new("words".into(), notice.text.clone().into()));
			let offer = notice.offer.as_ref().map(|offer| {
				let label = match offer {
					Offer::Open(_) => "Open",
					Offer::PutBack(..) | Offer::PutGroupBack(_) | Offer::MoveBack(_) => "Undo",
				};
				Button::new(("take-offer", index))
					.label(label)
					.small()
					// one move at a time
					.when(matches!(offer, Offer::MoveBack(_)), |button| {
						button.when(self.moving.is_some(), |button| button.invisible())
					})
					.on_click(cx.listener(move |this, _, _, cx| this.take(index, cx)))
			});
			let dismiss = Button::new(("dismiss-notice", index))
				.label("Dismiss")
				.small()
				.custom(Gooey::quiet(cx))
				.on_click(cx.listener(move |this, _, _, cx| this.dismiss(index, cx)));
			Self::card(cx).child(text).children(offer).child(dismiss)
		});
		let cards = moving.into_iter().chain(notices).collect::<Vec<_>>();
		(!cards.is_empty()).then(|| {
			v_flex()
				.id("notices")
				.min_w_0()
				// as many as i like, and most of what is below them stays in reach
				.max_h(px(200.))
				.overflow_y_scroll()
				// room for the shadows, which would be cut off
				.px_2()
				.pb_2()
				.mb_neg_2()
				.items_center()
				.gap_2()
				.children(cards)
				.into_any_element()
		})
	}

	pub fn card(cx: &App) -> Div {
		let theme = cx.theme();
		h_flex()
			// a click on the card must not reach the row below it
			.occlude()
			.min_w_0()
			.max_w(px(640.))
			.px_3()
			.py_1p5()
			.gap_2()
			.rounded_lg()
			.border_1()
			.border_color(theme.border)
			.bg(theme.popover)
			.shadow_md()
	}

	pub(super) fn notify(&mut self, notice: Notice, cx: &mut Context<Self>) {
		self.notices.push(notice);
		cx.notify();
	}

	pub(super) fn dismiss(&mut self, index: usize, cx: &mut Context<Self>) {
		if index < self.notices.len() {
			self.notices.remove(index);
		}
		cx.notify();
	}

	/// has the buttons of the earlier notices mean what stood in a folder where it is now
	/// only the last move of a repository can be undone, because whatever stands at a place in between is not it
	pub(super) fn follow_notices(&mut self, from: &Folder, to: &Folder) {
		let follow = |folder: &mut Folder| {
			if let Some(arrived) = folder.carried_along(from, to) {
				*folder = arrived;
			}
		};
		for notice in &mut self.notices {
			match &mut notice.offer {
				Some(Offer::MoveBack(back)) if back.from == *from => notice.offer = None,
				Some(Offer::MoveBack(back)) => {
					follow(&mut back.from);
					// what just left the very place that this one goes back to is another repository
					if back.to != *from {
						follow(&mut back.to);
					}
				}
				Some(Offer::PutBack(listed, before)) => {
					follow(&mut listed.folder);
					before.iter_mut().for_each(follow);
				}
				Some(Offer::Open(folder)) => follow(folder),
				// the list itself knows where the repositories of a group went
				Some(Offer::PutGroupBack(_)) | None => {}
			}
		}
	}

	/// does what the button of a notice says, and with that the notice is dealt with
	pub(super) fn take(&mut self, index: usize, cx: &mut Context<Self>) {
		let offer = self.notices.get(index);
		let Some(offer) = offer.and_then(|notice| notice.offer.clone()) else {
			return;
		};
		self.dismiss(index, cx);
		match offer {
			Offer::Open(folder) => self.open(&folder, cx),
			Offer::PutBack(listed, before) => {
				let folder = listed.folder.clone();
				self.change(
					move |settings| {
						let repositories = &mut settings.repositories;
						repositories.put_back(listed, before.as_ref())
					},
					cx,
				);
				self.look(cx);
				self.pick(Picked::Repository(folder), cx);
			}
			Offer::PutGroupBack(removed) => {
				let group = Picked::Group(removed.name.clone());
				self.change(|settings| settings.repositories.put_group_back(removed), cx);
				self.pick(group, cx);
			}
			Offer::MoveBack(back) => self.carry_out(back, cx),
		}
	}
}
