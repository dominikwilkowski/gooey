use {
	super::{
		CloseGroup, OpenGroup, OpenPicked,
		hosted::{CloneWanted, Hosted, News, OrderWanted},
	},
	crate::{
		github::{Account, HostedOrder, HostedRepository, Owner, Unanswered},
		ui::{
			Gooey, SelectNext, SelectPrevious,
			avatars::Avatars,
			copied::CopyButton,
			history::{Badge, BadgeKind},
			open_menu::DropdownMenu,
		},
	},
	gpui::{
		AnyElement, App, ClickEvent, Context, Div, FontWeight, InteractiveElement, IntoElement, ParentElement, Render,
		Role, SharedString, StatefulInteractiveElement, Styled, Text, Window, div, img, prelude::FluentBuilder, px, rgb,
		transparent_black, uniform_list, white,
	},
	gpui_base::ScrollBounce,
	gpui_component::{
		ActiveTheme, Icon, Sizable, button::Button, h_flex, input::Input, menu::PopupMenuItem, progress::Progress,
		scroll::ScrollableElement, v_flex,
	},
	gpui_kit_assets::IconName,
	std::ops::Range,
};

impl Hosted {
	pub(super) const ROW: f32 = 44.;
	/// a picture and a little air above and below it
	const OWNER: f32 = Account::SIDE + 8.;
	const OWNERS: f32 = 220.;
	/// how wide the bar is that runs in the middle of an empty list
	const BAR: f32 = 240.;
	/// and the one that stands in for the button that brings more
	const MORE: f32 = 64.;

	/// the bar that runs back and forth for as long as github takes, which nobody can tell
	fn bar(id: &'static str) -> Progress {
		Progress::new(id).xsmall().loading(true).value(100.)
	}

	/// one line that says what is read, and the bar below it
	fn waits(id: &'static str, words: impl Into<SharedString>, cx: &Context<Self>) -> Div {
		v_flex()
			.gap_1p5()
			.text_xs()
			.text_color(cx.theme().muted_foreground)
			.child(div().max_w_full().truncate().child(words.into()))
			.child(Self::bar(id))
	}

	fn owner_row(&self, index: usize, owner: &Owner, cx: &mut Context<Self>) -> impl IntoElement + use<> {
		let is_picked = self.owner == *owner;
		let (icon, account) = match owner {
			Owner::Me => (IconName::CircleUser, self.account.as_ref()),
			Owner::Organization(name) => {
				let mut named = self.named.iter();
				let account = named.find(|named| named.name == *name);
				(IconName::Building2, account)
			}
			Owner::Others => (IconName::Users, None),
		};
		let picture = account.and_then(Account::picture);
		let picture = picture.and_then(|address| Avatars::at(address, &self.pictures, cx));
		// the icon stands in a square as large as a picture, so nothing moves when one comes
		let square = h_flex().flex_none().size(px(Account::SIDE)).justify_center();
		let square = match picture {
			Some(picture) => square.child(img(picture).size_full().rounded_sm()),
			None => square.child(Icon::new(icon)),
		};
		let name = SharedString::from(owner.to_string());
		let clicked = owner.clone();
		h_flex()
			.id(index)
			.debug_selector(|| format!("owner {name}"))
			.role(Role::ListItem)
			.aria_label(name.clone())
			.h(px(Self::OWNER))
			.w_full()
			.px_2()
			.gap_2()
			.rounded_md()
			.when(is_picked, |row| row.bg(rgb(Gooey::SELECTED)).text_color(white()))
			.when(!is_picked, |row| row.hover(|row| row.bg(Gooey::hovered(cx))))
			.on_click(cx.listener(move |this, _, window, cx| {
				this.owners_focus.focus(window, cx);
				this.pick_owner(clicked.clone(), window, cx);
			}))
			.child(square)
			.child(div().flex_1().min_w_0().truncate().child(name))
	}

	fn owners_list(&self, cx: &Context<Self>) -> impl IntoElement + use<> {
		// the organizations will stand below my account, and until they are known the bar stands there
		let waits = self.names_first();
		let rows = cx.processor(move |this: &mut Self, range: Range<usize>, _, cx| {
			let rows = range.filter_map(|index| {
				let place = match index {
					1 if waits => {
						let words = "Loading your organizations\u{2026}";
						let told = Self::waits("naming", words, cx);
						let row = told.debug_selector(|| String::from("naming"));
						let row = row.h(px(Self::OWNER)).w_full().px_2().justify_center();
						return Some(row.into_any_element());
					}
					index if waits && index > 1 => index - 1,
					index => index,
				};
				let owner = this.owners().nth(place)?;
				Some(this.owner_row(index, owner, cx).into_any_element())
			});
			rows.collect::<Vec<_>>()
		});
		let news = self.naming.failure.as_ref().map(|failure| {
			// the ones of before stay, and what has a command or an address that fixes it shows that
			if failure.remedy().is_none() && !self.organizations.is_empty() {
				let quiet = cx.theme().muted_foreground;
				let told = "Couldn't refresh your organizations";
				return div().text_xs().text_color(quiet).child(told);
			}
			let try_again = Button::new("name-again").label("Try Again").small();
			Self::failed(failure, cx).child(try_again.on_click(cx.listener(|this, _, _, cx| this.read_organizations(cx))))
		});
		let count = self.owners().count() + usize::from(waits);
		let owners = uniform_list("owner-rows", Gooey::with_room(count, Self::OWNER), rows)
			.track_scroll(&self.owners_scroll)
			.size_full();
		let list = div()
			.id("owners")
			.key_context("Repositories")
			.track_focus(&self.owners_focus)
			.on_action(cx.listener(|this, _: &SelectNext, window, cx| this.pick_neighbor(true, window, cx)))
			.on_action(cx.listener(|this, _: &SelectPrevious, window, cx| {
				this.pick_neighbor(false, window, cx);
			}))
			.on_action(cx.listener(|this, _: &OpenPicked, window, cx| this.focus(window, cx)))
			.on_action(cx.listener(|this, _: &OpenGroup, window, cx| this.focus(window, cx)))
			.relative()
			.flex_1()
			.min_h_0()
			.p_1()
			.child(ScrollBounce::new("bounce", &self.owners_scroll, owners))
			.vertical_scrollbar(&self.owners_scroll);
		v_flex()
			.flex_none()
			.w(px(Self::OWNERS))
			.h_full()
			.border_r_1()
			.border_color(cx.theme().border)
			.child(list)
			.children(news.map(|news| news.flex_none().p_2()))
	}

	fn row(&self, hosted: &HostedRepository, index: usize, cx: &Context<Self>) -> impl IntoElement + use<> {
		let theme = cx.theme();
		// while the keyboard stands on the button below the list, no row is the selected one
		let is_picked = !self.on_more && self.picked.as_ref() == Some(&hosted.address);
		let quiet = match is_picked {
			true => white(),
			false => theme.muted_foreground,
		};
		// the owner is said beside the list, unless it holds those of many people
		let name = match (&self.owner, hosted.name.split_once('/')) {
			(Owner::Me | Owner::Organization(_), Some((_, name))) => String::from(name),
			_ => hosted.name.clone(),
		};
		// the label of a remote branch in the history, which is as gray
		let private = hosted.is_private.then(|| {
			let label = Badge { kind: BadgeKind::Remote, name: SharedString::from("Private") };
			label.render(cx).flex_none()
		});
		let name = h_flex().gap_1p5().child(div().min_w_0().truncate().child(SharedString::from(name))).children(private);
		// without a description the name stands in the middle of the row
		let description = hosted.description.clone();
		let description = description.filter(|description| !description.trim().is_empty());
		let description = description
			.map(|description| div().text_xs().truncate().text_color(quiet).child(SharedString::from(description)));
		let words = v_flex().flex_1().min_w_0().child(name).children(description);
		let (picked, wanted) = (hosted.address.clone(), hosted.address.clone());
		let clone =
			Button::new(("clone", index)).label("Clone\u{2026}").small().on_click(cx.listener(move |_, _, _, cx| {
				cx.stop_propagation();
				cx.emit(CloneWanted(wanted.clone()));
			}));
		h_flex()
			.id(index)
			.debug_selector(|| format!("hosted {}", hosted.name))
			.role(Role::ListItem)
			.aria_label(hosted.name.clone())
			.h(px(Self::ROW))
			.w_full()
			.px_3()
			.gap_2()
			.border_b_1()
			.when(is_picked, |row| row.bg(rgb(Gooey::SELECTED)).text_color(white()))
			.when(!is_picked, |row| row.border_color(theme.border).hover(|row| row.bg(Gooey::hovered(cx))))
			.on_click(cx.listener(move |this, click: &ClickEvent, window, cx| {
				this.focus.focus(window, cx);
				(this.picked, this.on_more) = (Some(picked.clone()), false);
				if click.click_count() == 2 {
					cx.emit(CloneWanted(picked.clone()));
				}
				cx.notify();
			}))
			.child(words)
			.child(clone)
	}

	/// the order that every owner is listed in, which the settings keep
	fn order_menu(&self, cx: &Context<Self>) -> impl IntoElement + use<> {
		let (chosen, this) = (self.order, cx.weak_entity());
		Button::new("order")
			.debug_selector(|| String::from("order"))
			.label(format!("Order: {chosen}"))
			.small()
			.dropdown_caret(true)
			.tooltip("Change the order of the repositories")
			.dropdown_menu(move |menu, _, _| {
				HostedOrder::ALL.into_iter().fold(menu, |menu, order| {
					let this = this.clone();
					let item = PopupMenuItem::new(order.to_string()).checked(order == chosen);
					menu.item(item.on_click(move |_, _, cx: &mut App| {
						// the window may be closed by the time the menu is clicked
						this
							.update(cx, |this, cx| {
								this.order_by(order, cx);
								cx.emit(OrderWanted(order));
							})
							.ok();
					}))
				})
			})
	}

	fn heading(&self, cx: &Context<Self>) -> impl IntoElement + use<> {
		let theme = cx.theme();
		h_flex()
			.flex_none()
			.h(px(40.))
			.px_3()
			.gap_2()
			.border_b_1()
			.border_color(theme.border)
			.child(Icon::new(IconName::Github).small())
			.child(div().flex_1().font_weight(FontWeight::MEDIUM).child("GitHub"))
			.child(
				div()
					.w(px(220.))
					.min_w(px(80.))
					.child(Input::new(&self.words).small().prefix(Icon::new(IconName::Search).xsmall()).cleanable(true)),
			)
			.child(self.order_menu(cx))
			.child(Button::new("reload").label("Reload").small().on_click(cx.listener(|this, _, _, cx| this.refresh(cx))))
	}

	/// why there was no answer, and the command or the address that puts it right, which is for me to use
	fn failed(failure: &Unanswered, cx: &Context<Self>) -> Div {
		let theme = cx.theme();
		let remedy = failure.remedy().map(|remedy| {
			let remedy = SharedString::from(String::from(remedy));
			h_flex()
				.max_w_full()
				.gap_2()
				.px_3()
				.py_1p5()
				.rounded_md()
				.bg(theme.muted)
				.font_family(theme.mono_font_family.clone())
				.child(div().min_w_0().child(Text::new("remedy".into(), remedy.clone())))
				.child(CopyButton::new("copy-remedy", "Copy", remedy))
		});
		// the other ones say it all themselves, and this one has the words of gh or of the system
		let (failed, color) = match failure {
			Unanswered::Failed(_) => (Some("Couldn't read this from GitHub"), theme.danger),
			_ => (None, theme.muted_foreground),
		};
		v_flex()
			.items_start()
			.gap_2()
			.text_xs()
			.children(failed)
			.child(div().text_color(color).child(Text::new("failure".into(), failure.to_string().into())))
			.children(remedy)
	}

	/// what there is to say about the list, below it or in its place
	fn told(&self, news: News<'_>, cx: &Context<Self>) -> Div {
		let line = |words: String| {
			h_flex()
				.gap_2()
				.text_xs()
				.text_color(cx.theme().muted_foreground)
				.child(div().min_w_0().child(Text::new("told".into(), words.into())))
		};
		// the keyboard gets here from the last row, and a line shows that it has
		let ring = match self.on_more {
			true => rgb(Gooey::SELECTED).into(),
			false => transparent_black(),
		};
		match news {
			// the bar stands where the button stood
			News::Waits(words) => line(words).child(div().flex_none().w(px(Self::MORE)).child(Self::bar("more"))),
			News::Failed(failure) => Self::failed(failure, cx).child(
				Button::new("try-again").label("Try Again").small().on_click(cx.listener(|this, _, _, cx| this.try_again(cx))),
			),
			News::Listed(words, goes_on) => line(words).children(goes_on.then(|| {
				let more = Button::new("load-more")
					.debug_selector(|| String::from("load more"))
					.label("Load More")
					.xsmall()
					.on_click(cx.listener(|this, _, _, cx| this.read_on(cx)));
				div().flex_none().p_0p5().rounded_md().border_2().border_color(ring).child(more)
			})),
		}
	}

	fn repositories_list(&self, cx: &Context<Self>) -> impl IntoElement + use<> {
		let news = self.news(cx);
		let count = self.listed.len();
		let rows = cx.processor(|this: &mut Self, range: Range<usize>, _, cx| {
			let listed = this.listed.iter().enumerate();
			let listed = listed.skip(range.start).take(range.len());
			listed.map(|(index, hosted)| this.row(hosted, index, cx)).collect::<Vec<_>>()
		});
		let list = div()
			.id("hosted-list")
			.debug_selector(|| String::from("hosted list"))
			.key_context("Repositories")
			.track_focus(&self.focus)
			.on_action(cx.listener(|this, _: &SelectNext, _, cx| this.select_neighbor(true, cx)))
			.on_action(cx.listener(|this, _: &SelectPrevious, _, cx| this.select_neighbor(false, cx)))
			.on_action(cx.listener(|this, _: &CloseGroup, window, cx| {
				this.owners_focus.focus(window, cx);
			}))
			.on_action(cx.listener(Self::clone_picked))
			.relative()
			.flex_1()
			.min_h_0();
		let column = v_flex().flex_1().min_w_0().h_full();
		if count == 0 {
			// as long as nothing of the owner is known, what is read stands in the middle of its room
			let told = match news {
				News::Waits(words) => v_flex().size_full().items_center().justify_center().p_3().child(
					Self::waits("first-page", words, cx)
						.debug_selector(|| String::from("first page"))
						.w(px(Self::BAR))
						.max_w_full()
						.items_center(),
				),
				news => self.told(news, cx).p_3(),
			};
			return column.child(list.child(told));
		}
		let rows = uniform_list("hosted", Gooey::with_room(count, Self::ROW), rows).track_scroll(&self.scroll).size_full();
		let list = list.child(ScrollBounce::new("bounce", &self.scroll, rows)).vertical_scrollbar(&self.scroll);
		let foot = self
			.told(news, cx)
			.flex_none()
			// as high as the button needs, so that nothing moves when the bar takes its place
			.min_h(px(36.))
			.px_3()
			.py_1()
			.border_t_1()
			.border_color(cx.theme().border);
		column.child(list).child(foot)
	}

	/// everything that gh can't do without its command, in the middle of the screen
	fn remedy(failure: &Unanswered, cx: &Context<Self>) -> AnyElement {
		let told = Self::failed(failure, cx).max_w(px(360.)).items_center().text_center().text_sm().gap_3().child(
			Button::new("ask-again").label("Try Again").small().on_click(cx.listener(|this, _, _, cx| this.refresh(cx))),
		);
		v_flex().size_full().items_center().justify_center().p_4().child(told).into_any_element()
	}

	/// says where running clones show that github is asked about what is on screen already, in the way of the
	/// lines there
	pub fn refreshing(&self, cx: &App) -> Option<AnyElement> {
		let line = h_flex()
			.h(px(20.))
			.gap_1p5()
			.text_sm()
			.text_color(cx.theme().muted_foreground)
			.child(Icon::new(IconName::Github).small())
			.child(div().flex_1().truncate().child("Refreshing GitHub\u{2026}"));
		let told = v_flex()
			.debug_selector(|| String::from("refreshing github"))
			.px_4()
			.pt_1()
			.gap_1()
			.child(line)
			.child(Self::bar("refreshing-github"));
		self.refreshes().then(|| told.into_any_element())
	}
}

impl Render for Hosted {
	fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
		let content = match self.shut() {
			Some(failure) => Self::remedy(failure, cx),
			None => h_flex()
				.size_full()
				.items_start()
				.child(self.owners_list(cx))
				.child(self.repositories_list(cx))
				.into_any_element(),
		};
		v_flex().size_full().child(self.heading(cx)).child(div().flex_1().min_h_0().child(content))
	}
}
