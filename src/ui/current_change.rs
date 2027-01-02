use {
	super::{
		changeset::Changeset,
		copied::CopiedHash,
		describe_area::DescribeArea,
		history::{Badge, BadgeKind},
		session::{Loaded, Refreshed, Session},
	},
	crate::vcs::{Branch, ChangeId, Details, Failure, Head, References},
	gpui::{
		App, AppContext, Context, Div, Entity, FocusHandle, IntoElement, ParentElement, Pixels, Render, SharedString,
		Styled, Subscription, Task, Window, div, prelude::*, px,
	},
	gpui_component::{ActiveTheme, h_flex, v_flex},
	std::ffi::OsStr,
};

/// what the working copy of jj is about: the change that every edit goes into, with its description
pub struct CurrentChange {
	session: Entity<Session>,
	/// the last answer stays until the next one is there, so that nothing flickers
	details: Loaded<Box<Details>>,
	/// the state of the repository that they were read in, or are being read in
	operation: Option<String>,
	/// its description, in fields that go with it once another change takes its place
	area: Option<Entity<DescribeArea>>,
	/// where the keyboard goes when it was in those
	afterwards: FocusHandle,
	_reading: Option<Task<()>>,
	_refreshed: Subscription,
}

impl CurrentChange {
	pub fn new(session: Entity<Session>, afterwards: FocusHandle, window: &mut Window, cx: &mut Context<Self>) -> Self {
		let refreshed = cx.subscribe_in(&session, window, |this, _, _: &Refreshed, window, cx| this.read(window, cx));
		let mut current = Self {
			session,
			details: Loaded::Loading,
			operation: None,
			area: None,
			afterwards,
			_reading: None,
			_refreshed: refreshed,
		};
		current.read(window, cx);
		current
	}

	/// reads what the change says and what it stands on, where that can be something else than before
	fn read(&mut self, window: &mut Window, cx: &mut Context<Self>) {
		let session = self.session.read(cx);
		let Some(Head::Change { commit, .. }) = session.status.ready().map(|status| &status.head) else {
			return;
		};
		if self.operation.is_some() && self.operation == session.operation {
			return;
		}
		self.operation.clone_from(&session.operation);
		let (repository, commit) = (session.repository.clone(), commit.clone());
		self._reading = Some(cx.spawn_in(window, async move |this, cx| {
			let read = cx.background_spawn(async move { repository.details(OsStr::new(&commit)).await });
			let details = read.await.map(Box::new);
			this.update_in(cx, |this, window, cx| this.take_in(details, window, cx)).ok();
		}));
	}

	fn take_in(&mut self, details: Result<Box<Details>, Failure>, window: &mut Window, cx: &mut Context<Self>) {
		match &details {
			// it is asked for again with the next refresh
			Err(_) => self.operation = None,
			Ok(details) => {
				let change = details.revision.as_ref().map(|revision| &revision.change.letters);
				match self.area.as_ref().filter(|area| Some(area.read(cx).change()) == change.map(String::as_str)) {
					Some(area) => area.update(cx, |area, cx| area.take_in(details, window, cx)),
					None => {
						if let Some(area) = &self.area {
							area.update(cx, |area, cx| area.leave(window, cx));
						}
						self.area = DescribeArea::new(&self.session, details, true, self.afterwards.clone(), window, cx);
						let area = self.area.as_ref().map(Entity::downgrade);
						self.session.update(cx, |session, _| session.describing = area);
					}
				}
			}
		}
		self.details = details.into();
		cx.notify();
	}

	pub fn area(&self) -> Option<&Entity<DescribeArea>> {
		self.area.as_ref()
	}

	pub fn has_focus(&self, window: &Window, cx: &App) -> bool {
		self.area.as_ref().is_some_and(|area| area.read(cx).has_focus(window, cx))
	}

	/// the bookmark that the change stands at or after, and how many changes after it, which is the closest one
	fn closest<'names>(references: &'names References, commit: &str) -> Option<(usize, &'names Branch)> {
		let after = references.branches.iter().filter(|branch| branch.behind > 0);
		let after = after.map(|branch| (branch.behind, branch));
		let here = references.branches.iter().find(|branch| branch.commit == commit).map(|branch| (0, branch));
		here.or_else(|| after.min_by_key(|(behind, _)| *behind))
	}

	const HEADING: Pixels = px(24.);

	/// the change and what it is on top of, at the top of the list of its files
	pub fn heading(&self, cx: &Context<impl Render>) -> Option<Div> {
		let theme = cx.theme();
		let session = self.session.read(cx);
		let Head::Change { commit, change, unique } = &session.status.ready()?.head else {
			return None;
		};
		let details = self.details.ready();
		// the number of one of several versions is only known from there
		let known = details.filter(|details| details.hash == *commit).and_then(|details| details.revision.as_ref());
		let change = match known {
			Some(revision) => revision.change.clone(),
			None => ChangeId { letters: change.clone(), unique: *unique, offset: None },
		};
		let parents = details.into_iter().flat_map(|details| &details.parents);
		let parents = parents.filter_map(|parent| Some(CopiedHash::change(&parent.change.as_ref()?.0, true)));
		let parents = parents.collect::<Vec<_>>();
		let on_top = (!parents.is_empty()).then(|| {
			h_flex()
				.debug_selector(|| String::from("on top of"))
				.flex_none()
				.h(Self::HEADING)
				.gap_1p5()
				.text_color(theme.muted_foreground)
				.child(div().flex_none().child("on top of"))
				.children(parents)
		});
		let closest = session.references.ready().and_then(|references| Self::closest(references, commit));
		let closest = closest.map(|(after, branch)| {
			let name = SharedString::from(branch.name.to_string_lossy().into_owned());
			let words = (after > 0).then(|| format!("{} after", Changeset::counted(after, "change", "changes")));
			h_flex()
				.debug_selector(|| format!("{after} after {name}"))
				.flex_none()
				.h(Self::HEADING)
				.ml_auto()
				.gap_1p5()
				.text_xs()
				.text_color(theme.muted_foreground)
				.children(words)
				.child(Badge { kind: BadgeKind::Branch, name }.render(cx))
		});
		let id = h_flex()
			.debug_selector(|| String::from("current change id"))
			.flex_none()
			.h(Self::HEADING)
			.child(CopiedHash::change(&change, true));
		// what has no room goes into a second line that nobody sees, so that no id or name is cut in the middle
		let parts = h_flex().debug_selector(|| String::from("change heading")).flex_1().min_w_0().h(Self::HEADING);
		Some(
			parts
				.flex_wrap()
				.content_start()
				.overflow_hidden()
				.gap_x_1p5()
				.text_sm()
				.child(id)
				.children(on_top)
				.children(closest),
		)
	}
}

impl Render for CurrentChange {
	fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
		let theme = cx.theme();
		let words = match &self.details {
			Loaded::Loading => Some((theme.muted_foreground, String::from("Loading the description\u{2026}"))),
			Loaded::Failed(error) => Some((theme.danger, error.to_string())),
			Loaded::Ready(_) => None,
		};
		// the fields stay beside a failure, because what was typed is in them
		v_flex()
			.flex_none()
			.children(words.map(|(color, words)| div().p_3().text_color(color).child(words)))
			.children(self.area.clone())
	}
}

#[cfg(test)]
mod tests {
	use {
		super::CurrentChange,
		crate::{
			sandbox::Sandbox,
			ui::main_window::Shown,
			vcs::{Branch, References},
		},
		gpui::TestAppContext,
		std::{ffi::OsString, fs, path::Path},
	};

	impl Sandbox {
		/// what a hash on screen is found by, for a change that a revset stands for
		fn shown_id(&self, folder: &Path, revset: &str) -> &'static str {
			format!("hash {}", &self.jj_change(folder, revset)[..8]).leak()
		}
	}

	#[test]
	fn heading_test_change_on_top_of_its_parent() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.jj_clone();
		let mut app = TestAppContext::single();
		let mut shown = Shown::with_jj(&sandbox, &folder, &mut app);
		shown.cx.simulate_keystrokes("cmd-2");
		for revset in ["@", "@-"] {
			shown.place(sandbox.shown_id(&folder, revset));
		}
		shown.place("on top of");
		shown.described(["", ""]);
		// another change takes its place as soon as it is there, and its words show as well
		sandbox.jj(&folder, &["bookmark", "create", "mine", "--revision=@"]);
		sandbox.jj(&folder, &["describe", "--message=words"]);
		shown.settle();
		shown.place("0 after mine");
		shown.described(["words", ""]);
		// an empty one without words is nothing that the bookmark is behind of, as in the sidebar
		sandbox.jj(&folder, &["new"]);
		shown.described(["", ""]);
		assert!(["0 after mine", "1 after mine"].iter().all(|words| shown.cx.debug_bounds(words).is_none()));
		fs::write(folder.join("file"), "1").expect("written");
		shown.settle();
		shown.place("1 after mine");
		for revset in ["@", "@-"] {
			shown.place(sandbox.shown_id(&folder, revset));
		}
		shown.described(["", ""]);
	}

	#[test]
	fn heading_test_merge_stands_on_all_of_its_parents() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.jj_clone();
		sandbox.jj_conflict(&folder);
		let mut app = TestAppContext::single();
		let mut shown = Shown::with_jj(&sandbox, &folder, &mut app);
		shown.cx.simulate_keystrokes("cmd-2");
		for revset in ["@", "left", "right"] {
			shown.place(sandbox.shown_id(&folder, revset));
		}
	}

	#[test]
	fn heading_test_part_without_room_goes_away_whole() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.jj_clone();
		let mut app = TestAppContext::single();
		let mut shown = Shown::with_jj(&sandbox, &folder, &mut app);
		shown.cx.simulate_keystrokes("cmd-2");
		sandbox.jj(&folder, &["bookmark", "create", "near", "--revision=@"]);
		shown.settle();
		let bounds = |shown: &mut Shown, part: &'static str| shown.until(part, |shown| shown.cx.debug_bounds(part));
		let heading = bounds(&mut shown, "change heading");
		for part in ["current change id", "on top of", "0 after near"] {
			let place = bounds(&mut shown, part);
			assert!(place.top() == heading.top() && place.right() <= heading.right(), "{part}: {place:?}, {heading:?}");
		}
		const LONG: &str = "a-bookmark-whose-name-is-so-long-that-nothing-else-has-room-beside-it";
		sandbox.jj(&folder, &["bookmark", "rename", "near", LONG]);
		shown.settle();
		let place = bounds(&mut shown, format!("0 after {LONG}").leak());
		assert!(place.top() >= heading.bottom(), "{place:?}, {heading:?}");
		assert_eq!(bounds(&mut shown, "on top of").top(), heading.top());
	}

	#[test]
	fn closest_test_bookmark_right_here_comes_first_and_then_the_nearest_one() {
		let branch = |name: &str, commit: &str, behind| Branch {
			name: OsString::from(name),
			commit: String::from(commit),
			upstream: None,
			follows: None,
			is_head: false,
			immutable: None,
			also_at: None,
			behind,
			is_below: false,
		};
		let mut references = References::default();
		assert!(CurrentChange::closest(&references, "here").is_none());
		// one that the change isn't after has nothing to say about it
		references.branches = vec![branch("elsewhere", "other", 0), branch("far", "a", 3), branch("near", "b", 1)];
		let closest = |references: &References| {
			let (after, branch) = CurrentChange::closest(references, "here").expect("a bookmark");
			(after, branch.name.to_string_lossy().into_owned())
		};
		assert_eq!(closest(&references), (1, String::from("near")));
		references.branches.push(branch("at it", "here", 0));
		assert_eq!(closest(&references), (0, String::from("at it")));
	}
}
