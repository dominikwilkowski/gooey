use {
	super::{
		Gooey,
		dropping::{Carried, Look, Spot},
		question::{Field, Question},
		row_menu::Outline,
		session::Session,
		sidebar::{BranchKind, BranchRow, Mark},
		stashes::DraggedStash,
	},
	crate::vcs::Commit,
	gpui::{
		AnyWindowHandle, App, Bounds, Context, Div, DragMoveEvent, FontWeight, Global, IntoElement, Modifiers,
		ParentElement, Pixels, Point, Render, SharedString, Styled, WeakEntity, Window, canvas, div, point, prelude::*, px,
		rgb, white,
	},
	gpui_component::{ActiveTheme, Icon, Sizable, h_flex, v_flex},
	gpui_kit_assets::IconName,
	std::{rc::Rc, time::Duration},
};

/// something that is on its way from one list to another
#[derive(Clone, Debug)]
pub enum Dragged {
	/// a branch or a tag
	Row(BranchRow),
	Commit(Commit),
	/// a change or a bookmark of jj
	InJj(Carried),
}

/// a place in the sidebar that something can be dropped on, or in jj one in the history too
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Target {
	WorkingCopy,
	/// the headings, for something new below them
	Branches,
	Tags,
	Row(BranchRow),
	/// a change or a bookmark of jj
	Spot(Spot),
}

impl Dragged {
	/// the dialog that a drop opens, filled in, and nothing for a place that does not take it
	/// with option held, what would be merged is what is rebased onto
	pub fn dropped_on(&self, target: &Target, option: bool, rebase_waits: bool) -> Option<Question> {
		// a merge and a rebase have to wait while a rebase does
		let joins = |question: Question| (!rebase_waits).then_some(question);
		match (self, target) {
			(Self::Commit(commit), Target::WorkingCopy) => Some(Question::cherry_pick(&commit.hash)),
			(Self::Commit(commit), Target::Branches) => Some(Question::create_branch(&commit.hash)),
			(Self::Commit(commit), Target::Tags) => Some(Question::create_tag(&commit.hash)),
			(Self::Commit(_), Target::Row(_)) | (Self::InJj(_), _) | (_, Target::Spot(_)) => None,
			(Self::Row(row), Target::Row(target)) => {
				let is_head = target.marks.contains(&Mark::Head);
				match (&row.kind, &target.kind) {
					// the marks of a row can change while it is held
					_ if row.reference == target.reference => None,
					(BranchKind::Local(_) | BranchKind::Remote, BranchKind::Local(_)) if is_head && option => {
						joins(Question::rebase(&row.name).about(row.reference.clone()))
					}
					(BranchKind::Local(_), BranchKind::Local(_)) if is_head => joins(Question::merge(&row.name)),
					(BranchKind::Remote, BranchKind::Local(_)) if is_head => Some(Question::pull_from(&row.name)),
					(BranchKind::Local(_), BranchKind::Remote) => Some(Question::push_branch(&row.name, &target.name)),
					(BranchKind::Local(_), BranchKind::Server(_)) => {
						Some(Question::publish(&row.name).with(Field::Remote, &target.name))
					}
					(BranchKind::Tag(_), BranchKind::Server(_)) => {
						Some(Question::publish_tag(&row.name).with(Field::Remote, &target.name))
					}
					_ => None,
				}
			}
			(Self::Row(row), target) => match (&row.kind, target) {
				(BranchKind::Remote, Target::WorkingCopy) => Some(Question::pull_from(&row.name)),
				(BranchKind::Remote, Target::Branches) => Some(Question::track(&row.name).about(row.reference.clone())),
				(BranchKind::Local(_) | BranchKind::Tag(_), Target::Branches) => {
					Some(Question::create_branch(&row.revision()).about(row.reference.clone()))
				}
				(BranchKind::Local(_) | BranchKind::Remote, Target::Tags) => {
					Some(Question::create_tag(&row.revision()).about(row.reference.clone()))
				}
				_ => None,
			},
		}
	}

	/// what is drawn under the pointer, which took hold of its row at this place
	pub fn held_at(&self, place: Point<Pixels>, window: &Window, cx: &mut App) -> Held {
		DropPlace::begin(window, cx);
		cx.default_global::<Drag>().held = Some(self.clone());
		Held { dragged: self.clone(), place, look: None, said: None }
	}
}

/// what a row or a heading of the sidebar does with something that is dragged
#[derive(PartialEq)]
pub struct DropPlace {
	pub target: Target,
	/// the line around it while it would take what is dragged, and nothing where all of it turns blue
	pub outline: Option<Outline>,
	pub rebase_waits: bool,
	pub session: WeakEntity<Session>,
}

/// what is known while something is dragged
#[derive(Default)]
struct Drag {
	/// the one that it began in
	window: Option<AnyWindowHandle>,
	/// the place that the pointer is over, found out anew for each picture right before what is dragged is drawn, so
	/// that the words on it are never those of the place before
	over: Option<Rc<DropPlace>>,
	/// the place that would take it
	lit: Option<Rc<DropPlace>>,
	/// the keys that were held when the words beside the pointer were drawn
	said_with: Modifiers,
	/// whether jj is still asked about that place, which is lit by its last answer and takes nothing until the next one
	waits: bool,
	/// the keys that are held, by the last word of them
	/// while the pointer rests, gpui repeats its last move all the time with the keys that were held back then, and
	/// the keys that the window knows are those of the last event
	keys: Modifiers,
	/// the ones that the last move told of
	moved_with: Modifiers,
	/// what is held, whose row turns pale
	held: Option<Dragged>,
}

impl Global for Drag {}

impl DropPlace {
	/// something was just taken hold of, and nothing is left of what was dragged before
	pub fn begin(window: &Window, cx: &mut App) {
		let keys = window.modifiers();
		cx.set_global(Drag { window: Some(window.window_handle()), keys, moved_with: keys, ..Drag::default() });
	}

	/// whether something is dragged in this window
	/// gpui draws it in every window that is drawn meanwhile, and one that knows nothing of the place under the pointer
	/// would take its light away again and again
	pub fn is_drag_of(window: &Window, cx: &App) -> bool {
		cx.try_global::<Drag>().is_some_and(|drag| drag.window == Some(window.window_handle()))
	}

	/// a key went down or up, or can have while another app was in front
	pub fn set_keys(keys: Modifiers, cx: &mut App) {
		cx.default_global::<Drag>().keys = keys;
	}

	/// the keys that are held right now
	pub fn keys(cx: &App) -> Modifiers {
		cx.try_global::<Drag>().map(|drag| drag.keys).unwrap_or_default()
	}

	fn held<'app>(window: &Window, cx: &'app App) -> Option<&'app Dragged> {
		let is_here = cx.has_active_drag() && Self::is_drag_of(window, cx);
		cx.try_global::<Drag>().filter(|_| is_here)?.held.as_ref()
	}

	/// whether this is what is held
	pub fn holds(spot: &Spot, window: &Window, cx: &App) -> bool {
		matches!(Self::held(window, cx), Some(Dragged::InJj(carried)) if carried.spot.is(spot))
	}

	/// whether a row can't take the branch or the tag that is held, with option or without it, as it can't take itself
	/// jj has to be asked about every place, so that there only the row of what is held is known to be one
	pub fn refuses(&self, window: &Window, cx: &App) -> bool {
		match (Self::held(window, cx), &self.target) {
			(Some(held @ Dragged::Row(_)), Target::Row(_)) => {
				[false, true].iter().all(|option| held.dropped_on(&self.target, *option, self.rebase_waits).is_none())
			}
			(Some(_), Target::Spot(spot)) => Self::holds(spot, window, cx),
			_ => false,
		}
	}

	/// gpui leaves out a key that changed back while another app was in front, and then only a move tells of it
	/// a repeated move has the keys of the one before, so it never says anything new
	pub fn moved(moved: &DragMoveEvent<Dragged>, _: &mut Window, cx: &mut App) {
		let keys = moved.event.modifiers;
		let drag = cx.default_global::<Drag>();
		if drag.moved_with != keys {
			drag.moved_with = keys;
			drag.keys = keys;
		}
	}

	/// the place under the pointer, asked for once in each picture
	pub fn take_over(cx: &mut App) -> Option<Rc<Self>> {
		cx.default_global::<Drag>().over.take()
	}

	/// lights up the place that takes what is dragged and no other one
	/// the rows are made before anybody knows what the pointer is over, so a change shows in one more picture
	pub fn light(lit: Option<Rc<Self>>, window: &Window, cx: &mut App) {
		let drag = cx.default_global::<Drag>();
		drag.waits = false;
		drag.said_with = drag.keys;
		if drag.lit != lit {
			drag.lit = lit;
			window.defer(cx, |window, _| window.refresh());
		}
	}

	/// jj is asked about the place under the pointer, which stays lit for that long if it was
	pub fn wait(over: Option<Rc<Self>>, window: &Window, cx: &mut App) {
		let was_lit = over.filter(|over| over.was_lit(cx));
		Self::light(was_lit, window, cx);
		cx.default_global::<Drag>().waits = true;
	}

	/// whether a drop does here what the words beside the pointer say, which a key can have changed since they were drawn
	pub fn takes(&self, cx: &App) -> bool {
		let drag = cx.global::<Drag>();
		self.was_lit(cx) && !drag.waits && drag.said_with == drag.keys
	}

	pub fn is_lit(&self, cx: &App) -> bool {
		cx.has_active_drag() && self.was_lit(cx)
	}

	/// the same while it is dropped, where nothing is dragged anymore
	pub fn was_lit(&self, cx: &App) -> bool {
		cx.try_global::<Drag>().is_some_and(|drag| drag.lit.as_deref() == Some(self))
	}

	/// the dialog that a drop opens here right now
	fn question(&self, dragged: &Dragged, cx: &App) -> Option<Question> {
		dragged.dropped_on(&self.target, Self::keys(cx).alt, self.rebase_waits)
	}

	/// turns blue while it would take what is dragged, and opens the dialog or does it once it is dropped there
	pub fn on<Place>(self, place: Place, cx: &App) -> Place
	where
		Place: FluentBuilder + InteractiveElement + ParentElement + Styled,
	{
		let is_lit = self.is_lit(cx);
		let this = Rc::new(self);
		let taking = Rc::clone(&this);
		let outline = this.outline;
		let applies = (this.target == Target::WorkingCopy).then(|| this.session.clone());
		let look = canvas(
			move |bounds, window, cx| {
				let shown = bounds.intersect(&window.content_mask().bounds);
				if !cx.has_active_drag() {
					// the library drags the line beside the sidebar in its own way, and no place may turn blue again then
					cx.default_global::<Drag>().lit = None;
				} else if Self::is_drag_of(window, cx) && shown.contains(&window.mouse_position()) {
					cx.default_global::<Drag>().over = Some(this);
				}
			},
			|_, (), _, _| {},
		);
		place
			.child(look.absolute().inset_0())
			.when(is_lit, |place| match outline {
				Some(outline) => place.child(outline.line()),
				None => place.bg(rgb(Gooey::SELECTED)).text_color(white()),
			})
			.on_drop(move |dragged: &Dragged, window, cx| {
				if let Dragged::InJj(carried) = dragged {
					return carried.drop_on(&taking, window, cx);
				}
				if let Some(question) = taking.question(dragged, cx) {
					Session::ask(&taking.session, question, window, cx);
				}
			})
			.when_some(applies, |place, session| {
				place.on_drop(move |stash: &DraggedStash, window, cx| stash.drop_on(&session, window, cx))
			})
	}
}

/// how a list scrolls for as long as something is held at one of its edges
#[derive(Default)]
pub struct EdgeScroll {
	/// how far each step of it goes
	step: Option<Pixels>,
	goes_on: bool,
}

impl EdgeScroll {
	/// how close to an edge the pointer has to hold something for the list to scroll
	const EDGE: f32 = 28.;
	const STEP: f32 = 6.;
	pub const PAUSE: Duration = Duration::from_millis(16);

	/// how far the list scrolls at a time while something is held at this place
	pub fn step(pointer: Point<Pixels>, list: Bounds<Pixels>) -> Option<Pixels> {
		let edge = px(Self::EDGE);
		let is_beside = pointer.x < list.left() || pointer.x > list.right();
		if is_beside {
			None
		} else if pointer.y < list.top() + edge {
			Some(px(Self::STEP))
		} else if pointer.y > list.bottom() - edge {
			Some(px(-Self::STEP))
		} else {
			None
		}
	}

	/// where a list is after such a step, which goes as far as the list does
	pub fn moved(offset: Point<Pixels>, max_offset: Point<Pixels>, step: Pixels) -> Point<Pixels> {
		point(offset.x, (offset.y + step).clamp(-max_offset.y, px(0.)))
	}

	/// goes on with the list of a view until what is held is somewhere else or let go
	pub fn follow<View: 'static>(
		view: &mut View,
		moved: &DragMoveEvent<Dragged>,
		of: fn(&mut View) -> &mut Self,
		scroll: fn(&View, Pixels),
		cx: &mut Context<View>,
	) {
		let this = of(view);
		this.step = Self::step(moved.event.position, moved.bounds);
		if this.step.is_none() || this.goes_on {
			return;
		}
		this.goes_on = true;
		cx.spawn(async move |view, cx| {
			loop {
				let goes_on = view.update(cx, |view, cx| {
					let this = of(view);
					let step = this.step.filter(|_| cx.has_active_drag());
					this.goes_on = step.is_some();
					if let Some(step) = step {
						scroll(view, step);
						cx.notify();
					}
					step.is_some()
				});
				// the window can be gone too
				if !matches!(goes_on, Ok(true)) {
					return;
				}
				cx.background_executor().timer(Self::PAUSE).await;
			}
		})
		.detach();
	}
}

/// the words beside the pointer
#[derive(Clone)]
pub struct HeldLabel {
	pub icon: IconName,
	/// what a drop does here
	pub does: Option<&'static str>,
	pub name: SharedString,
	/// a second line that says more about it
	pub hint: Option<SharedString>,
}

/// what is dragged, as it follows the pointer
pub struct Held {
	dragged: Dragged,
	place: Point<Pixels>,
	pub(super) look: Option<Look>,
	/// the last words, which stay while jj is asked for the next ones
	pub(super) said: Option<HeldLabel>,
}

impl Held {
	/// the words just beside the pointer that took hold of a row at this place
	/// a row can be as wide as the window, so it stays where it is
	pub fn beside_pointer(label: HeldLabel, place: Point<Pixels>, cx: &App) -> Div {
		let theme = cx.theme();
		let HeldLabel { icon, does, name, hint } = label;
		let said = does.iter().map(|does| SharedString::from(*does)).chain([name.clone()]).collect::<Vec<_>>().join(" ");
		let does = does.map(|does| {
			div()
				.flex_none()
				.px_1p5()
				.rounded_sm()
				.border_1()
				.border_color(theme.muted_foreground.opacity(0.4))
				.bg(theme.muted_foreground.opacity(0.15))
				.text_xs()
				.font_weight(FontWeight::SEMIBOLD)
				.child(does)
		});
		let words = div().min_w_0().truncate().when(hint.is_some(), |words| words.font_weight(FontWeight::SEMIBOLD));
		div().pl(place.x + px(12.)).pt(place.y + px(4.)).child(
			v_flex()
				.debug_selector(|| format!("held {said}"))
				.justify_center()
				.px_2()
				.map(|label| match hint {
					Some(_) => label.max_w(px(460.)).py_1(),
					None => label.max_w(px(260.)).h(px(24.)),
				})
				.rounded_md()
				.border_1()
				.border_color(theme.border)
				.bg(theme.popover)
				.text_color(theme.foreground)
				.text_size(theme.font_size)
				.shadow_md()
				.child(
					h_flex()
						.gap_1p5()
						.child(Icon::new(icon).small().text_color(theme.muted_foreground))
						.children(does)
						.child(words.child(name)),
				)
				.children(hint.map(|hint| {
					let line = div().debug_selector(|| format!("hint {hint}")).truncate().text_xs();
					line.text_color(theme.muted_foreground).child(hint)
				})),
		)
	}
}

impl Render for Held {
	fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
		if !DropPlace::is_drag_of(window, cx) {
			return div();
		}
		let (icon, name) = match &self.dragged {
			Dragged::InJj(carried) => {
				let label = self.words_in_jj(&carried.clone(), window, cx);
				return Self::beside_pointer(label, self.place, cx);
			}
			Dragged::Row(row) => match row.kind {
				BranchKind::Tag(_) => (IconName::Tag, row.name.clone()),
				_ => (IconName::GitBranch, row.name.clone()),
			},
			Dragged::Commit(commit) => {
				let subject = commit.subject.to_string_lossy();
				let name = format!("{} {subject}", Commit::short(&commit.hash));
				(IconName::GitCommitHorizontal, name)
			}
		};
		let over = DropPlace::take_over(cx);
		let over = over.and_then(|over| Some((over.question(&self.dragged, cx)?, over)));
		let (question, lit) = over.unzip();
		DropPlace::light(lit, window, cx);
		// what a drop does here, in the word of the dialog that it opens
		let does = question.map(|question| question.title);
		Self::beside_pointer(HeldLabel { icon, does, name: name.into(), hint: None }, self.place, cx)
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{Drag, Dragged, DropPlace, Target},
		crate::{
			git::Action,
			sandbox::Sandbox,
			ui::{
				question::{Field, Question},
				sidebar::{BranchKind, BranchRow, Mark},
			},
			vcs::{Commit, References, Waiting},
		},
		gpui::{App, Empty, TestAppContext, WeakEntity},
		std::{
			ffi::{OsStr, OsString},
			rc::Rc,
		},
	};

	impl DropPlace {
		pub fn is_any_lit(cx: &App) -> bool {
			cx.try_global::<Drag>().is_some_and(|drag| drag.lit.is_some())
		}
	}

	impl Target {
		fn local(name: &str, marks: Vec<Mark>) -> BranchRow {
			BranchRow {
				name: String::from(name),
				reference: References::full("refs/heads", OsStr::new(name)),
				marks,
				kind: BranchKind::Local(OsString::from(name)),
			}
		}

		fn remote(name: &str) -> BranchRow {
			BranchRow {
				name: String::from(name),
				reference: References::full("refs/remotes", OsStr::new(name)),
				marks: Vec::new(),
				kind: BranchKind::Remote,
			}
		}

		fn all() -> [(&'static str, Self); 8] {
			[
				("working copy", Self::WorkingCopy),
				("branches", Self::Branches),
				("tags", Self::Tags),
				("head", Self::Row(Self::local("main", vec![Mark::Head]))),
				("local", Self::Row(Self::local("local", Vec::new()))),
				("remote branch", Self::Row(Self::remote("origin/there"))),
				("remote", Self::Row(BranchRow::server(OsStr::new("fork")))),
				("tag", Self::Row(BranchRow::tag(OsStr::new("old"), None))),
			]
		}
	}

	impl Dragged {
		/// each place that takes it, with the title of the dialog that opens there and what is filled in
		fn takers(&self, option: bool, rebase_waits: bool) -> Vec<String> {
			let taken = Target::all().into_iter().filter_map(|(place, target)| {
				let question = self.dropped_on(&target, option, rebase_waits)?;
				let fields = question.fields.iter().map(|(_, holds)| holds.as_str());
				let fields = fields.collect::<Vec<_>>().join(", ");
				Some(format!("{place}: {} ({fields})", question.title))
			});
			taken.collect()
		}
	}

	#[test]
	fn wait_test_only_the_place_that_was_lit_stays_so_and_takes_nothing_before_the_answer() {
		let mut app = TestAppContext::single();
		let window = app.add_window(|_, _| Empty);
		let place = |target| {
			let (outline, session) = (None, WeakEntity::new_invalid());
			Some(Rc::new(DropPlace { target, outline, rebase_waits: false, session }))
		};
		let (here, there) = (place(Target::Tags), place(Target::Branches));
		window
			.update(&mut app, |_, window, cx| {
				let now = |cx: &App| here.as_ref().map(|here| (here.was_lit(cx), here.takes(cx)));
				DropPlace::begin(window, cx);
				DropPlace::light(here.clone(), window, cx);
				assert_eq!(now(cx), Some((true, true)));
				DropPlace::wait(here.clone(), window, cx);
				assert_eq!(now(cx), Some((true, false)));
				DropPlace::light(here.clone(), window, cx);
				assert_eq!(now(cx), Some((true, true)));
				DropPlace::wait(there, window, cx);
				assert_eq!(now(cx), Some((false, false)));
				assert!(!DropPlace::is_any_lit(cx));
			})
			.expect("still open");
	}

	#[test]
	fn dropped_on_test_every_pair_of_the_table_opens_its_dialog_and_no_other_place_takes_anything() {
		let local = Dragged::Row(Target::local("topic", Vec::new()));
		assert_eq!(
			local.takers(false, false),
			[
				"branches: Create New Branch (, topic)",
				"tags: Create New Tag (, topic, )",
				"head: Merge (topic)",
				"remote branch: Push Branch (topic, origin/there)",
				"remote: Push Branch (topic, fork, topic)",
			]
		);
		let remote = Dragged::Row(Target::remote("origin/topic"));
		assert_eq!(
			remote.takers(false, false),
			[
				"working copy: Pull (origin/topic)",
				"branches: Track Remote Branch (origin/topic, topic)",
				"tags: Create New Tag (, origin/topic, )",
				"head: Pull (origin/topic)",
			]
		);
		let tag = Dragged::Row(BranchRow::tag(OsStr::new("v1"), None));
		assert_eq!(tag.takers(false, false), ["branches: Create New Branch (, tags/v1)", "remote: Push Tag (v1, fork)",]);
		let commit = Dragged::Commit(Commit { hash: "0123456789abcdef".repeat(4), ..Commit::default() });
		let hash = "0123456789abcdef".repeat(4);
		assert_eq!(
			commit.takers(false, false),
			[
				String::from("working copy: Cherry-Pick Commit ()"),
				format!("branches: Create New Branch (, {hash})"),
				format!("tags: Create New Tag (, {hash}, )"),
			]
		);
		let picked = commit.dropped_on(&Target::WorkingCopy, false, false);
		assert!(matches!(
			picked.as_ref().and_then(|question: &Question| question.action.git()),
			Some(Action::CherryPick(hashes, _)) if *hashes == [OsString::from(&hash)]
		));
	}

	#[test]
	fn dropped_on_test_option_turns_only_what_joins_the_checked_out_branch_into_a_rebase() {
		for (dragged, others) in
			[(Dragged::Row(Target::local("topic", Vec::new())), 4), (Dragged::Row(Target::remote("origin/topic")), 3)]
		{
			let (plain, held) = (dragged.takers(false, false), dragged.takers(true, false));
			let changed = plain.iter().zip(&held).filter(|(one, other)| one != other);
			let changed = changed.map(|(_, held)| held.as_str()).collect::<Vec<_>>();
			assert_eq!(changed.len(), 1, "{changed:?}");
			assert!(changed[0].starts_with("head: Rebase ("), "{changed:?}");
			assert_eq!(held.len(), others + 1);
		}
	}

	#[test]
	fn dropped_on_test_only_merge_and_rebase_wait_for_a_rebase_and_nothing_goes_onto_itself() {
		let commit = Dragged::Commit(Commit::default());
		let local = Dragged::Row(Target::local("topic", Vec::new()));
		let remote = Dragged::Row(Target::remote("origin/topic"));
		for option in [false, true] {
			for dragged in [&commit, &local, &remote] {
				let mut expected = dragged.takers(option, false);
				expected.retain(|taker| !taker.contains(": Merge (") && !taker.contains(": Rebase ("));
				assert_eq!(dragged.takers(option, true), expected);
			}
		}
		let head = Target::local("main", vec![Mark::Head]);
		let onto_itself = Dragged::Row(head.clone()).dropped_on(&Target::Row(head), false, false);
		assert!(onto_itself.is_none());
	}

	#[test]
	fn dropped_on_test_branch_whose_pill_changed_while_it_was_held_does_not_go_onto_itself() {
		// a refresh in the middle of the drag brought a commit to push, or the branch was checked out in a terminal
		for (held, now) in
			[(vec![Mark::Head], vec![Mark::Head, Mark::Commits(Waiting::ToPush, 1)]), (Vec::new(), vec![Mark::Head])]
		{
			let target = Target::Row(Target::local("topic", now));
			for option in [false, true] {
				let held = Dragged::Row(Target::local("topic", held.clone()));
				let asked = held.dropped_on(&target, option, false);
				assert_eq!(asked.map(|question| question.title), None, "{option}");
			}
		}
	}

	#[test]
	fn dropped_on_test_remote_branch_is_meant_where_one_of_mine_has_the_same_name() {
		let sandbox = Sandbox::new();
		let (folder, elsewhere) = sandbox.with_remote("same");
		// a branch of mine that git branch origin/main made by mistake, and the remote moved on since
		sandbox.git(&folder, &["branch", "--no-track", "origin/main"]);
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "topic"]);
		sandbox.commit(&folder, "mine", "1\n");
		sandbox.pushed_from(&elsewhere, "theirs", "1\n");
		sandbox.git(&folder, &["fetch", "--quiet"]);
		let theirs = sandbox.text(&folder, &["rev-parse", "refs/remotes/origin/main"]);
		let references = smol::block_on(sandbox.open(&folder).references()).expect("references");
		let head = Target::Row(Target::local("topic", vec![Mark::Head]));
		for (target, option, made) in [(head, true, "HEAD~1"), (Target::Tags, false, "v1")] {
			let remote = Dragged::Row(Target::remote("origin/main"));
			let question = remote.dropped_on(&target, option, false);
			let question = question.expect("a dialog").among(references.clone());
			// a yes to the dialog as it opens, where only a new name has to be written
			let texts = question.fields.iter().map(|(field, holds)| match field {
				Field::Name => "v1",
				_ => holds.as_str(),
			});
			let action = question.answered(&[], &texts.collect::<Vec<_>>());
			let done = sandbox.apply(&folder, action.expect("nothing is missing"));
			assert!(done.is_ok(), "{done:?}");
			let made = sandbox.text(&folder, &["rev-parse", made]);
			assert_eq!(made, theirs, "{}", question.title);
		}
	}
}
