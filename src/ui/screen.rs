use {
	super::{
		evolution_view::EvolutionView,
		push_view::{Closed, PushView, PushWanted},
		repair_view::RepairView,
		resolve_view::{ResolveView, ResolveWanted},
		revset_view::RevsetView,
		rewrite_view::{RewriteView, Way},
		session::Session,
	},
	crate::{
		jj::{About, Revset, Target},
		vcs::Details,
	},
	gpui::{
		AnyElement, App, AppContext, Context, Div, Entity, EntityId, EventEmitter, FontWeight, IntoElement, ParentElement,
		Render, Styled, StyledText, Subscription, Window, div, prelude::*, px,
	},
	gpui_component::{ActiveTheme, Icon, Sizable, h_flex},
	gpui_kit_assets::IconName,
	std::{collections::BTreeSet, ffi::OsStr},
};

/// what a screen is about
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Topic {
	/// what of a change goes to a remote, or of my latest one
	Push(Option<PushWanted>),
	Rewrite(Way, Target),
	Resolve(ResolveWanted),
	/// the versions that a change had
	Evolution(Target),
	/// something that waits for a decision
	Repair(About),
	/// a revset that is changed or else a new one, and the people that it can name
	Revset {
		before: Option<Revset>,
		people: BTreeSet<String>,
	},
}

/// a screen was asked for somewhere, for the window that shows the repository
pub struct ScreenWanted(pub Topic);

impl EventEmitter<ScreenWanted> for Session {}

/// something that takes the place of the views of a repository until it is done
#[derive(Clone)]
pub enum Screen {
	Push(Entity<PushView>),
	Rewrite(Entity<RewriteView>),
	Resolve(Entity<ResolveView>),
	Evolution(Entity<EvolutionView>),
	Repair(Entity<RepairView>),
	Revset(Entity<RevsetView>),
}

impl Screen {
	pub fn new(topic: Topic, session: Entity<Session>, window: &mut Window, cx: &mut App) -> Self {
		match topic {
			Topic::Push(wanted) => Self::Push(cx.new(|cx| PushView::new(session, wanted, window, cx))),
			Topic::Rewrite(way, change) => Self::Rewrite(cx.new(|cx| RewriteView::new(session, way, change, window, cx))),
			Topic::Resolve(wanted) => Self::Resolve(cx.new(|cx| ResolveView::new(session, wanted, window, cx))),
			Topic::Evolution(change) => Self::Evolution(cx.new(|cx| EvolutionView::new(session, change, window, cx))),
			Topic::Repair(about) => Self::Repair(cx.new(|cx| RepairView::new(session, about, window, cx))),
			Topic::Revset { before, people } => {
				Self::Revset(cx.new(|cx| RevsetView::new(session, before, people, window, cx)))
			}
		}
	}

	pub fn id(&self) -> EntityId {
		match self {
			Self::Push(view) => view.entity_id(),
			Self::Rewrite(view) => view.entity_id(),
			Self::Resolve(view) => view.entity_id(),
			Self::Evolution(view) => view.entity_id(),
			Self::Repair(view) => view.entity_id(),
			Self::Revset(view) => view.entity_id(),
		}
	}

	pub fn element(&self) -> AnyElement {
		match self {
			Self::Push(view) => view.clone().into_any_element(),
			Self::Rewrite(view) => view.clone().into_any_element(),
			Self::Resolve(view) => view.clone().into_any_element(),
			Self::Evolution(view) => view.clone().into_any_element(),
			Self::Repair(view) => view.clone().into_any_element(),
			Self::Revset(view) => view.clone().into_any_element(),
		}
	}

	pub fn on_closed<View: Render>(
		&self,
		window: &Window,
		cx: &mut Context<View>,
		closed: fn(&mut View, EntityId, &mut Window, &mut Context<View>),
	) -> Subscription {
		match self {
			Self::Push(view) => Self::hear(view, window, cx, closed),
			Self::Rewrite(view) => Self::hear(view, window, cx, closed),
			Self::Resolve(view) => Self::hear(view, window, cx, closed),
			Self::Evolution(view) => Self::hear(view, window, cx, closed),
			Self::Repair(view) => Self::hear(view, window, cx, closed),
			Self::Revset(view) => Self::hear(view, window, cx, closed),
		}
	}

	fn hear<Shown: EventEmitter<Closed>, View: Render>(
		view: &Entity<Shown>,
		window: &Window,
		cx: &mut Context<View>,
		closed: fn(&mut View, EntityId, &mut Window, &mut Context<View>),
	) -> Subscription {
		cx.subscribe_in(view, window, move |this, view, _: &Closed, window, cx| closed(this, view.entity_id(), window, cx))
	}

	/// whether it has asked for something that isn't over yet
	pub fn is_sending(&self, cx: &App) -> bool {
		match self {
			Self::Push(view) => view.read(cx).is_sending(),
			Self::Rewrite(view) => view.read(cx).is_sending(),
			Self::Resolve(_) | Self::Evolution(_) => false,
			Self::Repair(view) => view.read(cx).is_solving(),
			Self::Revset(view) => view.read(cx).is_saving(),
		}
	}

	/// what was written in it and has to be in sight now
	pub fn written(&self, cx: &App) -> Option<Revset> {
		match self {
			Self::Revset(view) => view.read(cx).written(cx),
			_ => None,
		}
	}

	/// whether the keyboard is in a message, where an undo means what was typed
	pub fn is_typing(&self, window: &Window, cx: &App) -> bool {
		matches!(self, Self::Rewrite(view) if view.read(cx).is_typing(window, cx))
	}

	/// gives way to something else, and says whether it has to be there again as i left it
	pub fn leave(&self, cx: &mut App) -> bool {
		match self {
			Self::Rewrite(view) => {
				view.update(cx, |view, _| view.leave());
				true
			}
			Self::Resolve(view) => view.read(cx).has_picks(cx),
			Self::Revset(view) => view.read(cx).is_unsaved(cx),
			Self::Push(_) | Self::Evolution(_) | Self::Repair(_) => false,
		}
	}

	/// has the keyboard where it is needed, and goes on where i left it if i did
	pub fn resume(&self, topic: &Topic, window: &mut Window, cx: &mut App) {
		match (self, topic) {
			(Self::Rewrite(view), _) => view.update(cx, |view, cx| view.resume(window, cx)),
			(Self::Resolve(view), Topic::Resolve(wanted)) => {
				view.update(cx, |view, cx| view.resume(wanted.path.as_ref(), window, cx));
			}
			_ => {}
		}
	}

	pub fn is_for(&self, topic: &Topic, cx: &App) -> bool {
		match (self, topic) {
			(Self::Rewrite(view), Topic::Rewrite(way, change)) => view.read(cx).is_for(*way, change, cx),
			(Self::Resolve(view), Topic::Resolve(wanted)) => view.read(cx).is_about(&wanted.target),
			(Self::Repair(view), Topic::Repair(about)) => view.read(cx).is_about(about),
			// a second click must not take away what was typed
			(Self::Revset(view), Topic::Revset { before, .. }) => view.read(cx).before() == before.as_ref(),
			_ => false,
		}
	}

	/// what stands above a screen that is about one change
	pub fn heading(icon: IconName, title: &'static str, change: Option<&Details>, cx: &App) -> Div {
		let theme = cx.theme();
		let change = change.and_then(|details| {
			let change = &details.revision.as_ref()?.change;
			let id = change.short();
			let id = StyledText::new(id.to_string()).with_highlights(id.looks(theme.blue));
			let id = div().flex_none().font_family(theme.mono_font_family.clone()).text_xs().child(id);
			let first = details.message.split(|byte| *byte == b'\n').next().unwrap_or_default();
			let words = change.described(OsStr::new(String::from_utf8_lossy(first).as_ref()));
			let words = div().min_w_0().truncate().child(words);
			Some(h_flex().min_w_0().gap_2().child(id.text_color(theme.muted_foreground)).child(words))
		});
		h_flex()
			.flex_none()
			.h(px(32.))
			.px_3()
			.gap_2()
			.border_b_1()
			.border_color(theme.border)
			.child(Icon::new(icon).small())
			.child(div().debug_selector(|| format!("heading {title}")).font_weight(FontWeight::MEDIUM).child(title))
			.children(change)
	}
}
