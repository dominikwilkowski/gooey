use {
	super::{
		Gooey,
		open_menu::{Hinted, OpenMenu},
	},
	crate::vcs::ChangeId,
	gpui::{
		AnyView, App, ClickEvent, ClipboardItem, Context, ElementId, FontWeight, HighlightStyle, Hsla, IntoElement, Length,
		Point, RenderOnce, SharedString, Styled, Task, Text, Window, anchored, deferred, div, point, prelude::*, px,
		relative,
	},
	gpui_base::SelectableText,
	gpui_component::{
		ActiveTheme, Sizable,
		button::{Button, ButtonVariants},
		h_flex,
		tooltip::Tooltip,
	},
	gpui_kit_assets::IconName,
	std::{ops::Range, rc::Rc, time::Duration},
};

/// a command for a terminal, with a button that copies it
#[derive(IntoElement)]
pub(super) struct CopiedLine {
	id: &'static str,
	command: SharedString,
	/// the whole command, where the line has only room for its start
	whole: Option<Whole>,
}

/// makes a command that can be long only when it is copied
type Whole = Rc<dyn Fn(&App) -> SharedString>;

impl CopiedLine {
	pub fn new(id: &'static str, command: SharedString) -> Self {
		Self { id, command, whole: None }
	}

	/// shows no more of a command than one line has room for, and copies all of it
	pub fn in_one_line(mut self, whole: impl Fn(&App) -> SharedString + 'static) -> Self {
		self.whole = Some(Rc::new(whole));
		self
	}
}

impl RenderOnce for CopiedLine {
	fn render(self, _: &mut Window, cx: &mut App) -> impl IntoElement {
		let theme = cx.theme();
		let id = self.id;
		h_flex()
			.w_full()
			.items_start()
			.gap_1()
			.px_2()
			.py_1()
			.rounded(theme.radius)
			.bg(theme.muted)
			.child(
				div()
					.debug_selector(|| format!("command {id}"))
					.flex_1()
					.min_w_0()
					.pt_1()
					.text_xs()
					.font_family(theme.mono_font_family.clone())
					.when(self.whole.is_some(), |line| line.truncate())
					.child(Text::new(id.into(), self.command.clone())),
			)
			.child(CopyButton { whole: self.whole, ..CopyButton::new(id, "Copy the command", self.command) })
	}
}

/// the button of the component library that copies, with the colors of a quiet one
#[derive(IntoElement)]
pub(super) struct CopyButton {
	id: ElementId,
	purpose: &'static str,
	copied: SharedString,
	whole: Option<Whole>,
}

impl CopyButton {
	pub fn new(id: impl Into<ElementId>, purpose: &'static str, copied: impl Into<SharedString>) -> Self {
		Self { id: id.into(), purpose, copied: copied.into(), whole: None }
	}
}

impl RenderOnce for CopyButton {
	fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
		// a tick stands in the button for a moment after a click
		let fading = window.use_keyed_state(self.id.clone(), cx, |_, _| None::<Task<()>>);
		let selector = format!("copy {}", self.id);
		let icon = match fading.read(cx) {
			Some(_) => IconName::Check,
			None => IconName::Copy,
		};
		Button::new(self.id)
			.icon(icon)
			.custom(Gooey::quiet(cx))
			.xsmall()
			.named(self.purpose)
			.debug_selector(|| selector)
			.on_click(move |_, _, cx| {
				cx.stop_propagation();
				let copied = match &self.whole {
					Some(whole) => whole(cx),
					None => self.copied.clone(),
				};
				cx.write_to_clipboard(ClipboardItem::new_string(String::from(&*copied)));
				fading.update(cx, |fading, cx| {
					*fading = Some(cx.spawn(async move |fading, cx| {
						cx.background_executor().timer(Copied::LINGERS).await;
						fading
							.update(cx, |fading, cx| {
								*fading = None;
								cx.notify();
							})
							.ok();
					}));
					cx.notify();
				});
			})
	}
}

/// says that a hash was copied, at the hash and for a moment
#[derive(Default)]
pub(super) struct Copied(Option<(Point<Length>, AnyView, Task<()>)>);

impl Copied {
	pub const LINGERS: Duration = Duration::from_millis(1500);

	/// whether this selected text and was no click, because shift was held or the pointer moved this many points
	pub fn selects_text(event: &ClickEvent) -> bool {
		Self::is_drag(event) || matches!(event, ClickEvent::Mouse(mouse) if mouse.down.modifiers.shift)
	}

	/// the same where a click with shift means something else
	pub fn is_drag(event: &ClickEvent) -> bool {
		matches!(event, ClickEvent::Mouse(mouse) if (mouse.up.position - mouse.down.position).magnitude() > 3.)
	}

	/// copies the hash and says so at this place, counted from the element that the word is drawn in
	pub fn copy(&mut self, hash: &str, place: Point<Length>, window: &mut Window, cx: &mut Context<Self>) {
		cx.write_to_clipboard(ClipboardItem::new_string(String::from(hash)));
		let word = Gooey::tooltip(Tooltip::new("Copied").m_0(), cx).build(window, cx);
		let fading = cx.spawn(async move |this, cx| {
			cx.background_executor().timer(Self::LINGERS).await;
			this
				.update(cx, |this, cx| {
					this.0 = None;
					cx.notify();
				})
				.ok();
		});
		self.0 = Some((place, word, fading));
		cx.notify();
	}

	/// what a hash says under the pointer, which is nothing while the word that it was copied stands there
	pub fn hint(&self) -> Option<impl Fn(&mut Window, &mut App) -> AnyView + use<>> {
		self.0.is_none().then(|| OpenMenu::hint("Click to copy"))
	}

	/// the word itself, above everything and without taking room from anything
	pub fn word(&self) -> Option<impl IntoElement + use<>> {
		let (place, word, _) = self.0.as_ref()?;
		let word = div().debug_selector(|| String::from("copied")).child(word.clone());
		Some(div().absolute().left(place.x).top(place.y).child(deferred(anchored().snap_to_window().child(word))))
	}
}

impl ChangeId {
	/// the letters that are enough to name it are bold, as in the log of jj
	pub fn looks(&self, color: Hsla) -> [(Range<usize>, HighlightStyle); 1] {
		let bold = HighlightStyle { color: Some(color), font_weight: Some(FontWeight::BOLD), ..HighlightStyle::default() };
		[(0..self.unique.min(self.letters.len()), bold)]
	}
}

/// a hash of the commit details, of which a click copies the whole even where only its start is shown
#[derive(Clone, Debug, IntoElement)]
pub(super) struct CopiedHash {
	shown: SharedString,
	whole: SharedString,
	/// the change that it is the id of
	change: Option<ChangeId>,
}

impl CopiedHash {
	pub fn new(shown: &str, whole: &str) -> Self {
		Self {
			shown: SharedString::from(String::from(shown)),
			whole: SharedString::from(String::from(whole)),
			change: None,
		}
	}

	/// a change id, of which a click copies all letters
	pub fn change(change: &ChangeId, is_short: bool) -> Self {
		let shown = if is_short { change.short() } else { change.clone() };
		Self { change: Some(change.clone()), ..Self::new(&shown.to_string(), &change.to_string()) }
	}

	#[cfg(test)]
	pub fn shown(&self) -> &str {
		&self.shown
	}
}

impl RenderOnce for CopiedHash {
	fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
		let copied = window.use_keyed_state(self.whole.clone(), cx, |_, _| Copied::default());
		let (hint, word) = (copied.read(cx).hint(), copied.read(cx).word());
		div()
			.id(self.whole.clone())
			.debug_selector(|| format!("hash {}", self.shown))
			.cursor_pointer()
			.when_some(hint, |hash, hint| hash.tooltip(hint))
			.on_click(move |event, window, cx| {
				if Copied::selects_text(event) {
					return;
				}
				let below = point(px(0.).into(), relative(1.).into());
				copied.update(cx, |copied, cx| copied.copy(&self.whole, below, window, cx));
			})
			.child({
				let looks = self.change.iter().flat_map(|change| change.looks(cx.theme().blue));
				SelectableText::new("words", self.shown).highlights(looks).in_paint_order()
			})
			.children(word)
	}
}
