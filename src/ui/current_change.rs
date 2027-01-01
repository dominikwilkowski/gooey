use {
	super::{
		changeset::Changeset,
		copied::CopiedHash,
		history::{Badge, BadgeKind},
		message_images::MessageImages,
		message_view::MessageView,
		session::{Loaded, Refreshed, Session},
	},
	crate::vcs::{Branch, ChangeId, Details, Head, References},
	gpui::{
		AppContext, Context, Div, Entity, IntoElement, ParentElement, Pixels, Render, ScrollHandle, SharedString, Styled,
		Subscription, Task, Window, div, prelude::*, px,
	},
	gpui_component::{ActiveTheme, h_flex, scroll::ScrollableElement},
	std::ffi::OsStr,
};

/// what the working copy of jj is about: the change that every edit goes into, with its description
pub struct CurrentChange {
	session: Entity<Session>,
	/// the last answer stays until the next one is there, so that nothing flickers
	details: Loaded<Box<Details>>,
	/// the state of the repository that they were read in, or are being read in
	operation: Option<String>,
	images: Entity<MessageImages>,
	scroll: ScrollHandle,
	_reading: Option<Task<()>>,
	_refreshed: Subscription,
}

impl CurrentChange {
	pub fn new(session: Entity<Session>, cx: &mut Context<Self>) -> Self {
		let refreshed = cx.subscribe(&session, |this, _, _: &Refreshed, cx| this.read(cx));
		let repository = session.read(cx).repository.clone();
		let mut current = Self {
			session,
			details: Loaded::Loading,
			operation: None,
			images: cx.new(|_| MessageImages::new(repository)),
			scroll: ScrollHandle::new(),
			_reading: None,
			_refreshed: refreshed,
		};
		current.read(cx);
		current
	}

	/// reads what the change says and what it stands on, where that can be something else than before
	fn read(&mut self, cx: &mut Context<Self>) {
		let session = self.session.read(cx);
		let Some(Head::Change { commit, .. }) = session.status.ready().map(|status| &status.head) else {
			return;
		};
		if self.operation.is_some() && self.operation == session.operation {
			return;
		}
		self.operation.clone_from(&session.operation);
		let (repository, commit) = (session.repository.clone(), commit.clone());
		self._reading = Some(cx.spawn(async move |this, cx| {
			let read = cx.background_spawn(async move { repository.details(OsStr::new(&commit)).await });
			let details = read.await.map(Box::new);
			this
				.update(cx, |this, cx| {
					// it is asked for again with the next refresh
					if details.is_err() {
						this.operation = None;
					}
					this.details = details.into();
					cx.notify();
				})
				.ok();
		}));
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
	/// its description, which can be as long as a message of a commit
	fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
		let theme = cx.theme();
		let quiet = |words: String| div().text_color(theme.muted_foreground).child(words).into_any_element();
		let words = match &self.details {
			Loaded::Loading => quiet(String::from("Loading the description\u{2026}")),
			Loaded::Failed(error) => div().text_color(theme.danger).child(error.to_string()).into_any_element(),
			Loaded::Ready(details) => match String::from_utf8_lossy(&details.message).trim_end() {
				"" => {
					let none = div().debug_selector(|| String::from("no description"));
					none.child(quiet(String::from("(no description set)"))).into_any_element()
				}
				message => {
					let lines = SharedString::from(MessageView::with_its_lines(message));
					MessageView::of("current", lines, &self.images).into_any_element()
				}
			},
		};
		div()
			.debug_selector(|| String::from("description"))
			.relative()
			.flex_none()
			.border_b_1()
			.border_color(theme.border)
			.child(div().id("description").max_h(px(200.)).overflow_y_scroll().track_scroll(&self.scroll).p_3().child(words))
			.vertical_scrollbar(&self.scroll)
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
		shown.place("no description");
		// another change takes its place as soon as it is there, and its words show as well
		sandbox.jj(&folder, &["bookmark", "create", "mine", "--revision=@"]);
		sandbox.jj(&folder, &["describe", "--message=words"]);
		shown.settle();
		shown.place("0 after mine");
		shown.until("words", |shown| shown.cx.debug_bounds("no description").is_none().then_some(()));
		// an empty one without words is nothing that the bookmark is behind of, as in the sidebar
		sandbox.jj(&folder, &["new"]);
		shown.until("empty", |shown| shown.cx.debug_bounds("no description").map(drop));
		assert!(["0 after mine", "1 after mine"].iter().all(|words| shown.cx.debug_bounds(words).is_none()));
		fs::write(folder.join("file"), "1").expect("written");
		shown.settle();
		shown.place("1 after mine");
		for revset in ["@", "@-"] {
			shown.place(sandbox.shown_id(&folder, revset));
		}
		shown.place("no description");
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
