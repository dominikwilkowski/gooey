use {
	super::{Gooey, Undo, message_highlight::MessageHighlight, message_images::MessageImages, message_view::MessageView},
	crate::vcs::{self, Tool},
	gpui::{
		App, AppContext, Context, Div, Entity, EventEmitter, FocusHandle, Focusable, IntoElement, ParentElement, Pixels,
		SharedString, Styled, Subscription, Window, div, prelude::*, px,
	},
	gpui_component::{
		ActiveTheme, Selectable, Sizable,
		button::{Button, ButtonVariants},
		h_flex,
		input::{self, Input, InputState, Textarea, TextareaState},
		scroll::ScrollableElement,
		v_flex,
	},
};

/// what stands below the subject
enum Tab {
	/// the field of the description
	Write,
	/// the message as the history will draw it, with the images that were loaded for it
	Preview(Entity<MessageImages>),
}

/// the message in the fields is another one now
pub struct Edited;

/// the two fields of a message with its preview, for the view that says what the message is for
pub struct MessageEditor {
	repository: vcs::Repository,
	subject: Entity<InputState>,
	description: Entity<TextareaState>,
	pub(super) highlight: Entity<MessageHighlight>,
	tab: Tab,
	/// the message that the fields were filled with, where what is written takes its place
	began_with: Option<String>,
	/// the fields and what the view has put below them, which stay in sight while the keyboard is in any of them
	focus: FocusHandle,
	_subscriptions: [Subscription; 3],
}

impl EventEmitter<Edited> for MessageEditor {}

impl MessageEditor {
	/// the preview is as tall as the six lines of the description, so that nothing moves between the two
	const HEIGHT: Pixels = px(114.);

	pub fn new(repository: vcs::Repository, window: &mut Window, cx: &mut Context<Self>) -> Self {
		// jj has one word for both
		let [first, rest] = match repository.tool() {
			Tool::Git => ["Commit Subject", "Commit Body"],
			Tool::Jj => ["Description", "More of It"],
		};
		let subject = cx.new(|cx| InputState::new(window, cx).placeholder(first));
		let description = cx.new(|cx| TextareaState::new(window, cx).rows(6).placeholder(rest));
		let (title, body) = (subject.clone(), description.clone());
		let highlight = cx.new(|cx| MessageHighlight::new(title, body, cx));
		let focus = cx.focus_handle();
		Self {
			_subscriptions: [
				// the size of the fields depends on where the cursor is
				cx.subscribe(&subject, |this, _, event, cx| this.edited(event, cx)),
				cx.subscribe(&description, |this, _, event, cx| this.edited(event, cx)),
				cx.on_focus_out(&focus, window, |_, _, _, cx| cx.notify()),
			],
			repository,
			subject,
			description,
			highlight,
			tab: Tab::Write,
			began_with: None,
			focus,
		}
	}

	/// the message as git gets it: the subject, and the description after an empty line when there is one
	pub fn message(subject: &str, description: &str) -> String {
		// empty lines before the description would only widen the gap, while the indentation of its first line is kept
		let lines = description.trim_end().lines().skip_while(|line| line.trim().is_empty());
		match lines.collect::<Vec<_>>().join("\n") {
			description if description.is_empty() => format!("{subject}\n"),
			description => format!("{subject}\n\n{description}\n"),
		}
	}

	/// the subject and the description that the fields show for the message of a commit
	pub fn fields(message: &str) -> (String, String) {
		let (subject, rest) = message.split_once('\n').unwrap_or((message, ""));
		let description = rest.trim_start_matches('\n').trim_end();
		// a field of one line holds no tab and no line end, and drops them from what it is given, so a subject
		// that kept them would never be what the field shows, and would count as edited from the start
		(subject.replace(['\r', '\t'], ""), String::from(description))
	}

	/// the message that takes the place of another one: that one for as long as the fields show it, so that an amend
	/// which only adds what is staged keeps every word of it, and otherwise what the fields hold
	fn amended(last: &str, subject: &str, description: &str) -> String {
		let (shown_subject, shown_description) = Self::fields(last);
		match shown_subject == subject && shown_description == description {
			true => String::from(last),
			false => Self::message(subject, description),
		}
	}

	/// the subject and the description as they stand in the fields
	pub fn typed(&self, cx: &App) -> (String, String) {
		(String::from(self.subject.read(cx).value()), String::from(self.description.read(cx).value()))
	}

	/// the message that the fields stand for
	pub fn written(&self, cx: &App) -> String {
		let (subject, description) = self.typed(cx);
		match &self.began_with {
			Some(before) => Self::amended(before, &subject, &description),
			None => Self::message(&subject, &description),
		}
	}

	/// puts a subject and a description into the fields, with the message whose place they take where there is one
	pub fn fill(
		&mut self,
		(subject, description): &(String, String),
		began_with: Option<String>,
		window: &mut Window,
		cx: &mut Context<Self>,
	) {
		self.began_with = began_with;
		self.subject.update(cx, |field, cx| field.set_value(subject.clone(), window, cx));
		self.description.update(cx, |field, cx| field.set_value(description.clone(), window, cx));
		self.read(cx);
	}

	/// leaves the fields as they are for a message that came to be the one whose place they take
	pub fn replaces(&mut self, message: String) {
		self.began_with = Some(message);
	}

	/// puts more into the fields while i type, and the cursor stays where it is
	pub fn fill_up(&mut self, typed: &(String, String), window: &mut Window, cx: &mut Context<Self>) {
		let cursor = self.description.read(cx).selected_range();
		self.fill(typed, self.began_with.clone(), window, cx);
		self.description.update(cx, |field, cx| field.set_selected_range(cursor, cx));
	}

	fn edited(&mut self, event: &input::InputEvent, cx: &mut Context<Self>) {
		if let input::InputEvent::Change = event {
			self.read(cx);
		}
		cx.notify();
	}

	/// takes in what the fields hold now
	fn read(&mut self, cx: &mut Context<Self>) {
		let message = self.written(cx);
		self.highlight.update(cx, |highlight, cx| highlight.read(&message, cx));
		// nobody asked for the images of another text yet
		if let Tab::Preview(_) = self.tab {
			self.tab = self.preview(cx);
		}
		cx.emit(Edited);
		cx.notify();
	}

	fn preview(&self, cx: &mut Context<Self>) -> Tab {
		let repository = self.repository.clone();
		Tab::Preview(cx.new(|_| MessageImages::new(repository)))
	}

	fn previewed(message: SharedString, images: &Entity<MessageImages>, cx: &Context<Self>) -> impl IntoElement + use<> {
		let theme = cx.theme();
		let content = match message.is_empty() {
			true => div().text_color(theme.muted_foreground).child("Nothing to preview").into_any_element(),
			// a name of its own for each message, because a long one shows what had the name before until it is read
			false => {
				let name = format!("preview-{}", images.entity_id());
				MessageView::of(&name, message, images).into_any_element()
			}
		};
		div()
			.id("preview")
			.h(Self::HEIGHT)
			.p_2()
			.border_1()
			.border_color(theme.input)
			.rounded(theme.radius)
			.overflow_y_scrollbar()
			.child(content)
	}

	fn show_preview(&mut self, window: &mut Window, cx: &mut Context<Self>) {
		// a second click must not take away the images that were loaded
		if let Tab::Write = self.tab {
			self.tab = self.preview(cx);
		}
		// the field goes out of sight, and the keyboard must not go with it
		if self.description.focus_handle(cx).is_focused(window) {
			self.focus.focus(window, cx);
		}
		cx.notify();
	}

	fn show_field(&mut self, window: &mut Window, cx: &mut Context<Self>) {
		self.tab = Tab::Write;
		// the subject is in sight all the time, so a cursor in it never went away
		if !self.subject.focus_handle(cx).is_focused(window) {
			self.description.update(cx, |field, cx| field.focus(window, cx));
		}
		cx.notify();
	}

	/// back to the fields once the message has done its work, wherever the keyboard is by then
	pub fn end_preview(&mut self, cx: &mut Context<Self>) {
		self.tab = Tab::Write;
		cx.notify();
	}

	/// whether the keyboard is in here, where an undo means what was typed
	pub fn has_focus(&self, window: &Window, cx: &App) -> bool {
		self.focus.contains_focused(window, cx)
	}

	pub fn focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
		self.subject.update(cx, |subject, cx| subject.focus(window, cx));
	}

	/// whether there is a reason to show more than the subject
	pub fn is_open(&self, window: &Window, cx: &App) -> bool {
		let is_preview = matches!(self.tab, Tab::Preview(_));
		self.has_focus(window, cx) || !self.description.read(cx).value().is_empty() || is_preview
	}

	/// the fields, below which the view puts what else belongs to the message
	pub fn form(&self, is_open: bool, cx: &mut Context<Self>) -> Div {
		let is_preview = matches!(self.tab, Tab::Preview(_));
		let tab = |label: &'static str, selected: bool| {
			// the tab key goes from the subject to the description
			Button::new(label).label(label).custom(Gooey::quiet(cx)).xsmall().selected(selected).tab_stop(false)
		};
		let write = tab("Write", !is_preview).on_click(cx.listener(|this, _, window, cx| this.show_field(window, cx)));
		let preview = tab("Preview", is_preview).on_click(cx.listener(|this, _, window, cx| this.show_preview(window, cx)));
		let tabs = h_flex().justify_between().child(h_flex().gap_1().child(write).child(preview));
		let (tabs, description) = match &self.tab {
			Tab::Write => (tabs, Textarea::new(&self.description).into_any_element()),
			Tab::Preview(images) => {
				let message = self.highlight.read(cx).message().clone();
				let preview = Self::previewed(message, images, cx).into_any_element();
				(tabs.child(images.clone()), preview)
			}
		};
		v_flex()
			.gap_2()
			// a click on a tick box must not close the area before it arrives
			.track_focus(&self.focus)
			// undo from the menu means the text while the cursor is in it, as the key does
			.on_action(|_: &Undo, window, cx| window.dispatch_action(Box::new(input::Undo), cx))
			.child(self.highlight.clone())
			.child(Input::new(&self.subject))
			.when(is_open, |fields| fields.child(tabs).child(description))
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{MessageEditor, Tab},
		crate::ui::message_images::MessageImages,
		gpui::{App, Entity, Focusable, Window},
	};

	impl MessageEditor {
		/// the images of the preview, where it shows
		pub fn images(&self) -> Option<&Entity<MessageImages>> {
			match &self.tab {
				Tab::Write => None,
				Tab::Preview(images) => Some(images),
			}
		}

		pub fn is_in_subject(&self, window: &Window, cx: &App) -> bool {
			self.subject.focus_handle(cx).is_focused(window)
		}

		/// the pieces of both fields that do not look like plain text
		pub fn marked(&self, cx: &App) -> Vec<String> {
			let (subject, description) = (self.subject.read(cx), self.description.read(cx));
			let (title, body) = (subject.value(), description.value());
			let title = subject.decorations().iter().map(|piece| &title[piece.range.clone()]);
			let body = description.decorations().iter().map(|piece| &body[piece.range.clone()]);
			title.chain(body).map(String::from).collect()
		}
	}

	#[test]
	fn message_test_subject_and_description_are_separated_and_kept_as_typed() {
		let cases = [
			(("Subject", ""), "Subject\n"),
			(("Subject", " \n\t\n"), "Subject\n"),
			(("Subject", "Body"), "Subject\n\nBody\n"),
			// what the description is indented with stays, what is empty around it goes
			(
				("Subject", "\n \n\tindented first line\n\nsecond paragraph  \n\n"),
				"Subject\n\n\tindented first line\n\nsecond paragraph\n",
			),
			(("# not a comment", "# neither"), "# not a comment\n\n# neither\n"),
		];
		for ((subject, description), expected) in cases {
			assert_eq!(MessageEditor::message(subject, description), expected, "{subject:?} {description:?}");
		}
	}

	#[test]
	fn fields_test_message_of_a_commit_is_split_where_the_fields_would_put_it_together_again() {
		let cases = [
			("", ("", "")),
			("Subject", ("Subject", "")),
			("Subject\n", ("Subject", "")),
			("Subject\n\nBody\n", ("Subject", "Body")),
			("Subject\n\n\tindented\n\nsecond  \n\n", ("Subject", "\tindented\n\nsecond")),
			// a first paragraph of two lines has no place in a field of one line, so its rest goes below
			("one\ntwo\n\nthree\n", ("one", "two\n\nthree")),
			("# hash\n\n# hash\n", ("# hash", "# hash")),
		];
		for (message, (subject, description)) in cases {
			assert_eq!(MessageEditor::fields(message), (String::from(subject), String::from(description)), "{message:?}");
		}
	}

	#[test]
	fn amended_test_message_that_was_not_edited_stays_as_the_commit_has_it_to_the_letter() {
		// each of these would come out changed if the fields put it together again
		for last in ["one\ntwo\n\nthree\n", "Subject\n\n\n\nBody\n", "Subject\nBody", "Subject  \n\nBody\n\n\n"] {
			let (subject, description) = MessageEditor::fields(last);
			assert_eq!(MessageEditor::amended(last, &subject, &description), last, "{last:?}");
			assert_ne!(MessageEditor::message(&subject, &description), last, "{last:?}");
		}
		// an edit in either field is what the commit gets, put together as for any commit
		assert_eq!(MessageEditor::amended("one\ntwo\n\nthree\n", "one!", "two\n\nthree"), "one!\n\ntwo\n\nthree\n");
		assert_eq!(MessageEditor::amended("Subject\n\nBody\n", "Subject", ""), "Subject\n");
	}

	#[test]
	fn amended_test_subject_with_a_tab_that_the_field_can_not_hold_stays_as_the_commit_has_it() {
		// a field of one line drops line breaks and tabs from whatever it is filled with, as `normalize_input` of
		// gpui-base does, so it never gives back what it was given here
		let held = |subject: &str| subject.replace(['\n', '\r', '\t'], "");
		for last in ["Fix\tthe table\n\nBody\n", "Subject\r\n\r\nBody\r\n"] {
			let (subject, description) = MessageEditor::fields(last);
			assert_eq!(MessageEditor::amended(last, &held(&subject), &description), last, "{last:?}");
		}
	}

	#[test]
	fn fields_test_subject_is_what_a_field_of_one_line_holds_of_it() {
		let cases = [
			("Fix\tthe table\n\nBody\n", ("Fixthe table", "Body")),
			("\tSubject\t\n", ("Subject", "")),
			// the line ends of windows stay in the description, which holds any sign
			("Subject\r\n\r\nBody\twith a tab\r\nmore\r\n", ("Subject", "\r\nBody\twith a tab\r\nmore")),
		];
		for (message, (subject, description)) in cases {
			assert_eq!(MessageEditor::fields(message), (String::from(subject), String::from(description)), "{message:?}");
		}
	}
}
