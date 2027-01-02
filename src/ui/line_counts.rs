use {
	super::{
		changeset::Changeset,
		open_menu::OpenMenu,
		session::{Refreshed, Session},
	},
	crate::vcs::{FileState, LineCounts},
	gpui::{App, Context, Entity, IntoElement, Render, SharedString, Subscription, Task, Window, div, prelude::*, px},
	gpui_component::{ActiveTheme, h_flex},
};

impl LineCounts {
	fn in_words(self) -> String {
		let added = Changeset::counted(self.added, "addition", "additions");
		format!("{added} and {}", Changeset::counted(self.removed, "deletion", "deletions"))
	}

	/// both numbers and five squares that say at a glance which kind there is more of
	pub fn render(self, cx: &App) -> impl IntoElement + use<> {
		let theme = cx.theme();
		let [added, removed] = self.squares();
		let squares = (0..Self::SQUARES).map(|place| {
			let color = match place {
				_ if place < added => theme.green,
				_ if place < added + removed => theme.red,
				_ => theme.border,
			};
			div().flex_none().size(px(8.)).rounded(px(2.)).bg(color)
		});
		h_flex()
			.id("line-counts")
			.debug_selector(move || format!("+{} -{}", self.added, self.removed))
			.flex_none()
			.gap_1p5()
			.text_xs()
			.font_family(theme.mono_font_family.clone())
			.child(div().text_color(theme.green).child(SharedString::from(format!("+{}", self.added))))
			.child(div().text_color(theme.red).child(SharedString::from(format!("-{}", self.removed))))
			.child(h_flex().gap_0p5().children(squares))
			.tooltip(OpenMenu::hint(self.in_words()))
	}
}

/// the line below the buttons that says how much goes into the next commit, or is in the current change of jj
pub struct WorkingLines {
	session: Entity<Session>,
	/// the last answer stays until the next one is there, so that nothing flickers
	counts: Option<LineCounts>,
	/// the state of the repository that they were read in, which only jj has a name for
	operation: Option<String>,
	reading: Option<Task<()>>,
	_subscriptions: [Subscription; 2],
}

impl WorkingLines {
	pub fn new(session: &Entity<Session>, cx: &mut App) -> Entity<Self> {
		cx.new(|cx| {
			let mut lines = Self {
				_subscriptions: [
					cx.subscribe(session, |this: &mut Self, _, _: &Refreshed, cx| this.read(cx)),
					cx.observe(session, |_, _, cx| cx.notify()),
				],
				session: session.clone(),
				counts: None,
				operation: None,
				reading: None,
			};
			lines.read(cx);
			lines
		})
	}

	/// how many files go into the commit, or are changed by the current change
	fn files(&self, cx: &App) -> usize {
		let files = self.session.read(cx).files().iter();
		let counts = |state: FileState| state.has_staged() || matches!(state, FileState::InChange { change: Some(_), .. });
		files.filter(|file| counts(file.state)).count()
	}

	fn read(&mut self, cx: &mut Context<Self>) {
		if self.files(cx) == 0 {
			(self.counts, self.operation, self.reading) = (None, None, None);
			return cx.notify();
		}
		let session = self.session.read(cx);
		if self.operation.is_some() && self.operation == session.operation {
			return;
		}
		self.operation.clone_from(&session.operation);
		let repository = session.repository.clone();
		self.reading = Some(cx.spawn(async move |this, cx| {
			let counts = cx.background_spawn(async move { repository.working_lines().await }).await;
			this
				.update(cx, |this, cx| {
					// no numbers are better than old ones, and the diff of a file says what is wrong
					// they are asked for again with the next refresh
					if counts.is_err() {
						this.operation = None;
					}
					this.counts = counts.ok();
					cx.notify();
				})
				.ok();
		}));
	}
}

impl Render for WorkingLines {
	fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
		let session = self.session.read(cx);
		let done = if session.repository.jj().is_some() { "changed" } else { "staged" };
		let words = session.status.ready().map(|_| match self.files(cx) {
			0 => format!("No files {done}"),
			files => format!("{} {done}", Changeset::counted(files, "file", "files")),
		});
		let counts = self.counts.filter(|_| self.files(cx) > 0);
		let told = words.clone().unwrap_or_default();
		let words = div().min_w_0().truncate().text_xs().text_color(cx.theme().muted_foreground).children(words);
		let words = words.debug_selector(|| told);
		// as high without any words, so that the files below don't move once they are there
		h_flex().h(px(16.)).justify_between().gap_2().child(words).children(counts.map(|counts| counts.render(cx)))
	}
}

#[cfg(test)]
mod tests {
	use {
		crate::{sandbox::Sandbox, ui::main_window::Shown},
		gpui::{Modifiers, TestAppContext},
		std::fs,
	};

	impl Shown<'_> {
		#[track_caller]
		fn tells(&mut self, words: &'static str, counts: Option<&'static str>) {
			self.until(words, |shown| {
				let has_counts = counts.is_none_or(|counts| shown.cx.debug_bounds(counts).is_some());
				(has_counts && shown.cx.debug_bounds(words).is_some()).then_some(())
			});
		}
	}

	#[test]
	fn read_test_git_counts_only_what_is_staged() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("staged", &[("file", b"1\n2\n")]);
		fs::write(folder.join("file"), "1\n3\n4\n").expect("written");
		fs::write(folder.join("new"), "1\n").expect("written");
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(&sandbox, &folder, &mut app);
		shown.tells("No files staged", None);
		shown.click("stage all", Modifiers::none());
		shown.tells("2 files staged", Some("+3 -1"));
		shown.click("unstage all", Modifiers::none());
		shown.tells("No files staged", None);
		assert!(shown.cx.debug_bounds("+3 -1").is_none());
	}

	#[test]
	fn read_test_jj_counts_the_current_change_and_begins_anew_with_the_next_one() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.jj_clone();
		sandbox.jj(&folder, &["new"]);
		fs::write(folder.join("new"), "1\n2\n").expect("written");
		let mut app = TestAppContext::single();
		let mut shown = Shown::with_jj(&sandbox, &folder, &mut app);
		shown.cx.simulate_keystrokes("cmd-2");
		shown.tells("1 file changed", Some("+2 -0"));
		shown.click("new change", Modifiers::none());
		shown.tells("No files changed", None);
		assert!(shown.cx.debug_bounds("+2 -0").is_none());
	}
}
