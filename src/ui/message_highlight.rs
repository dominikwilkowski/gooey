use {
	super::message_view::MessageView,
	gpui::{
		Context, Entity, FontStyle, FontWeight, HighlightStyle, IntoElement, ParentElement, Render, SharedString,
		StrikethroughStyle, Styled, Subscription, Window, div, prelude::*, px,
	},
	gpui_component::{
		ActiveTheme, Theme,
		input::{InputState, TextDecoration, TextareaState},
		text::{TextView, TextViewState, markdown_ast::Node},
	},
	std::{
		collections::BTreeMap,
		ops::Range,
		sync::{Arc, Mutex, PoisonError},
	},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Tint {
	Link,
	/// a quote, and the mark in front of an item of a list
	Quiet,
}

/// how the markdown around a piece of the message makes it look
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Look {
	bold: bool,
	italic: bool,
	struck: bool,
	code: bool,
	tint: Option<Tint>,
}

impl Look {
	/// the look of what stands inside a part of the tree
	fn inside(self, node: &Node) -> Self {
		match node {
			Node::Strong(_) | Node::Heading(_) => Self { bold: true, ..self },
			Node::Emphasis(_) => Self { italic: true, ..self },
			Node::Delete(_) => Self { struck: true, ..self },
			// the preview draws a block of math as a block of code
			Node::Code(_) | Node::InlineCode(_) | Node::Math(_) => Self { code: true, ..self },
			Node::Link(_) | Node::LinkReference(_) | Node::Image(_) | Node::ImageReference(_) | Node::Definition(_) => {
				Self { tint: Some(Tint::Link), ..self }
			}
			Node::Blockquote(_) => Self { tint: Some(Tint::Quiet), ..self },
			_ => self,
		}
	}

	fn style(self, theme: &Theme) -> HighlightStyle {
		HighlightStyle {
			color: self.tint.map(|tint| match tint {
				Tint::Link => theme.link,
				Tint::Quiet => theme.muted_foreground,
			}),
			font_weight: self.bold.then_some(FontWeight::BOLD),
			font_style: self.italic.then_some(FontStyle::Italic),
			background_color: self.code.then_some(theme.secondary),
			strikethrough: self.struck.then(|| StrikethroughStyle { thickness: px(1.), color: None }),
			..HighlightStyle::default()
		}
	}
}

/// what the parser found in one message
#[derive(Default)]
struct Marks {
	message: SharedString,
	/// where the blocks that were taken in begin and end
	read: BTreeMap<usize, usize>,
	/// the pieces that look different from plain text, none of which lies over another, because the fields draw
	/// those in no order that can be relied on
	pieces: Vec<(Range<usize>, Look)>,
}

impl Marks {
	/// takes in a block of the message
	/// the parser hands over the blocks inside a block once more, and reads a short message a second time
	fn take_in(&mut self, block: &Node, source: &str) {
		let Some(position) = block.position() else {
			return;
		};
		let (start, end) = (position.start.offset, position.end.offset);
		let before = self.read.range(..=start).next_back();
		let is_read = before.is_some_and(|(_, read)| *read > start);
		if !is_read && *self.message == *source {
			self.read.insert(start, end);
			self.cut(block, Look::default());
		}
	}

	/// cuts a part of the tree into pieces, where everything between its children is its own mark
	fn cut(&mut self, node: &Node, around: Look) {
		let Some(position) = node.position() else {
			return;
		};
		let inside = around.inside(node);
		let mark = match node {
			Node::ListItem(_) => Look { tint: Some(Tint::Quiet), ..inside },
			_ => inside,
		};
		let mut from = position.start.offset;
		for child in node.children().into_iter().flatten() {
			if let Some(position) = child.position() {
				self.add(from..position.start.offset, mark);
				self.cut(child, inside);
				from = position.end.offset;
			}
		}
		self.add(from..position.end.offset, mark);
	}

	fn add(&mut self, range: Range<usize>, look: Look) {
		if range.is_empty() || look == Look::default() {
			return;
		}
		match self.pieces.last_mut() {
			Some((last, same)) if last.end == range.start && *same == look => last.end = range.end,
			_ => self.pieces.push((range, look)),
		}
	}
}

/// draws the markdown of a commit message in the fields where it is written, with every mark still there
/// the message is read by the parser of the preview, in the form that the preview draws, so that both always agree
pub(super) struct MessageHighlight {
	subject: Entity<InputState>,
	description: Entity<TextareaState>,
	/// reads the message, a long one away from the window, and is never drawn with a text in it
	reader: Entity<TextViewState>,
	/// tells the reader where to leave its marks, for which it has to be drawn once
	first: Option<TextView>,
	marks: Arc<Mutex<Marks>>,
	message: SharedString,
	_subscriptions: [Subscription; 2],
}

impl MessageHighlight {
	pub fn new(subject: Entity<InputState>, description: Entity<TextareaState>, cx: &mut Context<Self>) -> Self {
		let reader = cx.new(|cx| TextViewState::markdown("", cx));
		let marks = Arc::<Mutex<Marks>>::default();
		let found = Arc::clone(&marks);
		let extensions = MessageView::extensions().block_parser(move |block, context| {
			let mut marks = found.lock().unwrap_or_else(PoisonError::into_inner);
			marks.take_in(block, context.source());
			None
		});
		Self {
			_subscriptions: [cx.observe(&reader, |this, _, cx| this.draw(cx)), cx.observe_global::<Theme>(Self::draw)],
			subject,
			description,
			first: Some(TextView::new(&reader).markdown_extensions(extensions)),
			reader,
			marks,
			message: SharedString::default(),
		}
	}

	/// the message in the form that the history draws it
	pub fn message(&self) -> &SharedString {
		&self.message
	}

	/// reads the message that the fields make, after every change of them
	pub fn read(&mut self, message: &str, cx: &mut Context<Self>) {
		self.message = SharedString::from(MessageView::with_its_lines(message.trim_end()));
		let mut marks = Marks::default();
		// a message that is drawn as it is has no marks
		if !MessageView::is_too_deep(message) {
			marks.message = self.message.clone();
		}
		*self.marks.lock().unwrap_or_else(PoisonError::into_inner) = marks;
		self.reader.update(cx, |reader, cx| {
			// a text that only got longer would be read from its last block on
			reader.set_text("", cx);
			reader.set_text(&self.message, cx);
		});
	}

	/// the lines of a text, each with the place where it begins
	fn lines(text: &str) -> impl Iterator<Item = (usize, &str)> {
		text.split('\n').scan(0, |next, line| {
			let start = *next;
			*next += line.len() + 1;
			Some((start, line))
		})
	}

	/// where a place in the message is in the description, of which the message leaves out the empty lines at the
	/// start and the spaces that end a line
	fn places(message: &str, description: &str) -> impl Fn(usize) -> usize + use<> {
		let is_empty = |(_, line): &(usize, &str)| line.trim().is_empty();
		let typed = Self::lines(description).skip_while(is_empty);
		let lines = Self::lines(message).skip(1).skip_while(is_empty).zip(typed);
		let lines = lines.map(|((drawn, line), (typed, _))| (drawn, typed, line.trim_end().len()));
		let lines = lines.collect::<Vec<_>>();
		move |place| {
			let line = lines.partition_point(|(drawn, ..)| *drawn <= place);
			let line = line.checked_sub(1).and_then(|line| lines.get(line));
			line.map_or(0, |(drawn, typed, length)| typed + (place - drawn).min(*length))
		}
	}

	fn draw(&mut self, cx: &mut Context<Self>) {
		// until a long message is read, the marks of the one before move along with what is typed
		if self.reader.read(cx).is_parsing() {
			return;
		}
		let place = Self::places(&self.message, &self.description.read(cx).value());
		let subject = self.message.split('\n').next().unwrap_or_default();
		let subject = subject.trim_end().as_bytes();
		// a field of one line holds no tab and no line end, which the subject of an amended commit can have
		let place_in_subject = |place: usize| {
			let before = subject.iter().take(place);
			before.filter(|sign| !b"\t\r".contains(sign)).count()
		};
		let theme = cx.theme();
		let marks = self.marks.lock().unwrap_or_else(PoisonError::into_inner);
		let pieces = marks.pieces.iter().map(|(range, look)| {
			let style = look.style(theme);
			let in_subject = place_in_subject(range.start)..place_in_subject(range.end);
			let in_description = place(range.start)..place(range.end);
			(TextDecoration::new(in_subject, style), TextDecoration::new(in_description, style))
		});
		let (in_subject, in_description) = pieces.unzip::<_, _, Vec<_>, Vec<_>>();
		drop(marks);
		self.subject.update(cx, |field, cx| field.set_decorations(in_subject, cx));
		self.description.update(cx, |field, cx| field.set_decorations(in_description, cx));
	}
}

impl Render for MessageHighlight {
	fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
		div().absolute().children(self.first.take())
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{Look, MessageHighlight, Tint},
		crate::{sandbox::Random, ui::message_view::MessageView},
		gpui::{
			AppContext, Context, Entity, IntoElement, ParentElement, Render, TestAppContext, VisualTestContext, Window, div,
		},
		gpui_component::{
			ActiveTheme, Theme, ThemeMode,
			input::{Input, InputState, TextDecoration, Textarea, TextareaState},
		},
		std::{env, process::Command, thread},
	};

	/// the two fields of a message with their highlight, as the commit area has them
	struct Fields {
		subject: Entity<InputState>,
		description: Entity<TextareaState>,
		highlight: Entity<MessageHighlight>,
	}

	impl Render for Fields {
		fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
			div().child(self.highlight.clone()).child(Input::new(&self.subject)).child(Textarea::new(&self.description))
		}
	}

	impl Fields {
		fn shown(app: &mut TestAppContext) -> (Entity<Self>, VisualTestContext) {
			app.update(gpui_component::init);
			let (fields, cx) = app.add_window_view(|window, cx| {
				let subject = cx.new(|cx| InputState::new(window, cx));
				let description = cx.new(|cx| TextareaState::new(window, cx));
				let (title, body) = (subject.clone(), description.clone());
				Self { highlight: cx.new(|cx| MessageHighlight::new(title, body, cx)), subject, description }
			});
			(fields, cx.clone())
		}

		/// fills the fields and reads the message that they make
		fn fill(&mut self, subject: &str, description: &str, window: &mut Window, cx: &mut Context<Self>) {
			let (title, body) = (String::from(subject), String::from(description));
			self.subject.update(cx, |field, cx| field.set_value(title, window, cx));
			self.description.update(cx, |field, cx| field.set_value(body, window, cx));
			self.read(cx);
		}

		fn read(&self, cx: &mut Context<Self>) {
			let subject = self.subject.read(cx).value();
			let description = self.description.read(cx).value();
			let message = format!("{subject}\n\n{description}");
			self.highlight.update(cx, |highlight, cx| highlight.read(&message, cx));
		}

		/// every piece of a text that is drawn differently from plain text, with its look in letters
		fn looks(value: &str, pieces: &[TextDecoration], theme: &Theme) -> Vec<(String, String)> {
			let looks = pieces.iter().map(|piece| {
				let style = piece.style;
				let marks = [
					('b', style.font_weight.is_some()),
					('i', style.font_style.is_some()),
					('s', style.strikethrough.is_some()),
					('c', style.background_color == Some(theme.secondary)),
					('l', style.color == Some(theme.link)),
					('q', style.color == Some(theme.muted_foreground)),
				];
				let marks = marks.into_iter().filter(|(_, is_there)| *is_there);
				(String::from(&value[piece.range.clone()]), marks.map(|(mark, _)| mark).collect())
			});
			looks.collect()
		}

		fn seen(&self, cx: &Context<Self>) -> [Vec<(String, String)>; 2] {
			let (subject, description) = (self.subject.read(cx), self.description.read(cx));
			[
				Self::looks(&subject.value(), subject.decorations(), cx.theme()),
				Self::looks(&description.value(), description.decorations(), cx.theme()),
			]
		}

		/// how the fields draw a message
		fn drawn(
			subject: &str,
			description: &str,
			view: &Entity<Self>,
			cx: &mut VisualTestContext,
		) -> [Vec<(String, String)>; 2] {
			view.update_in(cx, |fields, window, cx| {
				fields.fill(subject, description, window, cx);
			});
			cx.run_until_parked();
			view.update(cx, |fields, cx| fields.seen(cx))
		}

		fn pieces(pieces: &[(&str, &str)]) -> Vec<(String, String)> {
			let pieces = pieces.iter();
			pieces.map(|(text, look)| (String::from(*text), String::from(*look))).collect()
		}
	}

	#[test]
	fn draw_test_markdown_looks_as_github_draws_it_and_keeps_its_marks() {
		let mut app = TestAppContext::single();
		let (fields, mut cx) = Fields::shown(&mut app);
		let cases: [(&str, &[(&str, &str)]); 27] = [
			("a **some text** b", &[("**some text**", "b")]),
			("__some text__", &[("__some text__", "b")]),
			// spaces inside the stars make them plain stars on github
			("** some text **", &[]),
			("a * b * c, snake_case_name, 2 ** 3 ** 4", &[]),
			("*a* and _b_", &[("*a*", "i"), ("_b_", "i")]),
			("~~gone~~", &[("~~gone~~", "s")]),
			("**a *b* c**", &[("**a ", "b"), ("*b*", "bi"), (" c**", "b")]),
			("***a***", &[("*", "i"), ("**a**", "bi"), ("*", "i")]),
			("`a **b**` **", &[("`a **b**`", "c")]),
			("**`a`**", &[("**", "b"), ("`a`", "bc"), ("**", "b")]),
			("\\*\\*a\\*\\* \\`b\\`", &[]),
			("**a", &[]),
			("**a\nb** c", &[("**a\nb**", "b")]),
			("**a\n\nb**", &[]),
			("# One\ntwo", &[("# One", "b")]),
			("#no heading", &[]),
			("One\n---\ntwo", &[("One\n---", "b")]),
			("```rust\n**a**\n\n```\n**b**", &[("```rust\n**a**\n\n```", "c"), ("**b**", "b")]),
			("a\n\n    **code**", &[("    **code**", "c")]),
			("$$\n**a**\n$$", &[("$$\n**a**\n$$", "c")]),
			(
				"[a](https://a.b) https://c.d <https://e.f>",
				&[("[a](https://a.b)", "l"), ("https://c.d", "l"), ("<https://e.f>", "l")],
			),
			("![a](b.png) [c][d]\n\n[d]: https://e.f", &[("![a](b.png)", "l"), ("[c][d]", "l"), ("[d]: https://e.f", "l")]),
			("[no] [link][nowhere]", &[]),
			("> a **b** [c](d)\n> e", &[("> a ", "q"), ("**b**", "bq"), (" ", "q"), ("[c](d)", "l"), ("\n> e", "q")]),
			("- a\n- [x] **b**\n  1. c", &[("- ", "q"), ("- [x] ", "q"), ("**b**", "b"), ("\n  1. ", "q")]),
			("<b>**a**</b> <!-- c -->", &[("**a**", "b")]),
			("äöü **ü 🎉** é", &[("**ü 🎉**", "b")]),
		];
		for (description, expected) in cases {
			assert_eq!(
				Fields::drawn("Subject", description, &fields, &mut cx),
				[Vec::new(), Fields::pieces(expected)],
				"{description:?}"
			);
		}
	}

	#[test]
	fn draw_test_each_field_gets_what_was_typed_in_it() {
		let mut app = TestAppContext::single();
		let (fields, mut cx) = Fields::shown(&mut app);
		let bold = [("**b**", "b")];
		// the message leaves these empty lines and spaces out, and the marks stand where the text is
		let cases = [
			("a **b**", "\n \n\t\n**b** c  "),
			("  a **b**  ", "a   \n\n\n\nb **b**\n\n"),
			("**b**", "\r\n\r\na \r\n**b**\r\n"),
			("a **b**", "1  \n2\t\n3   \n**b**"),
		];
		for (subject, description) in cases {
			assert_eq!(
				Fields::drawn(subject, description, &fields, &mut cx),
				[Fields::pieces(&bold), Fields::pieces(&bold)],
				"{subject:?} {description:?}"
			);
		}
		assert_eq!(
			Fields::drawn("*a* `b`", "", &fields, &mut cx),
			[Fields::pieces(&[("*a*", "i"), ("`b`", "c")]), Vec::new()]
		);
		assert_eq!(Fields::drawn("", "**b**", &fields, &mut cx), [Vec::new(), Fields::pieces(&bold)]);
		// a block of code that begins in the subject goes on, in the preview as well
		assert_eq!(
			Fields::drawn("```", "**a**", &fields, &mut cx),
			[Fields::pieces(&[("```", "c")]), Fields::pieces(&[("**a**", "c")])]
		);
		assert_eq!(Fields::drawn("", " ", &fields, &mut cx), [Vec::new(), Vec::new()]);
	}

	#[test]
	fn draw_test_subject_of_a_commit_with_signs_that_the_field_drops_is_marked_at_its_letters() {
		let mut app = TestAppContext::single();
		let (fields, mut cx) = Fields::shown(&mut app);
		fields.update_in(&mut cx, |fields, window, cx| {
			fields.fill("a**b**🎉`c`🎉", "**d**", window, cx);
			let commit = "a\t**b**\t🎉`c`🎉\t\r\n\r\n**d**\n";
			fields.highlight.update(cx, |highlight, cx| highlight.read(commit, cx));
		});
		cx.run_until_parked();
		assert_eq!(
			fields.update(&mut cx, |fields, cx| fields.seen(cx)),
			[Fields::pieces(&[("**b**", "b"), ("`c`", "c")]), Fields::pieces(&[("**d**", "b")])]
		);
	}

	#[test]
	fn draw_test_every_key_is_seen_at_once() {
		let mut app = TestAppContext::single();
		let (fields, mut cx) = Fields::shown(&mut app);
		fields.update_in(&mut cx, |fields, window, cx| {
			fields.description.update(cx, |field, cx| field.focus(window, cx));
		});
		let keys: [(&str, &[(&str, &str)]); 7] =
			[("c", &[]), (" ", &[]), ("*", &[]), ("*", &[]), ("a", &[]), ("*", &[("*a*", "i")]), ("*", &[("**a**", "b")])];
		for (key, expected) in keys {
			cx.simulate_input(key);
			// nothing in the background has its turn in between
			fields.update(&mut cx, |fields, cx| fields.read(cx));
			let [_, seen] = fields.update(&mut cx, |fields, cx| fields.seen(cx));
			assert_eq!(seen, Fields::pieces(expected), "{key}");
		}
		let value = fields.read_with(&cx, |fields, cx| fields.description.read(cx).value());
		assert_eq!(value, "c **a**");
	}

	#[test]
	fn read_test_message_that_only_got_longer_keeps_the_marks_at_its_start() {
		let mut app = TestAppContext::single();
		let (fields, mut cx) = Fields::shown(&mut app);
		for description in ["**a**", "**a**\n\n**a**", "**a**\n\n**a**\n\n**a**"] {
			let count = description.split("\n\n").count();
			assert_eq!(
				Fields::drawn("Subject", description, &fields, &mut cx),
				[Vec::new(), Fields::pieces(&[("**a**", "b")].repeat(count))],
				"{description:?}"
			);
		}
	}

	#[test]
	fn draw_test_colors_follow_the_light_and_the_dark_look() {
		let mut app = TestAppContext::single();
		let (fields, mut cx) = Fields::shown(&mut app);
		let mut backgrounds = Vec::new();
		for mode in [ThemeMode::Light, ThemeMode::Dark, ThemeMode::Light] {
			if backgrounds.is_empty() {
				Fields::drawn("Subject", "`a` [b](c)\n> d", &fields, &mut cx);
			}
			cx.update(|window, cx| Theme::change(mode, Some(window), cx));
			cx.run_until_parked();
			let [_, seen] = fields.update(&mut cx, |fields, cx| fields.seen(cx));
			// the look is only named where the color is the one of the theme
			let expected = [("`a`", "c"), ("[b](c)", "l"), ("> d", "q")];
			assert_eq!(seen, Fields::pieces(&expected), "{mode:?}");
			backgrounds.push(cx.update(|_, cx| cx.theme().secondary));
		}
		assert_ne!(backgrounds[0], backgrounds[1]);
	}

	#[test]
	fn draw_test_long_message_keeps_its_marks_in_place_until_it_is_read_anew() {
		let mut app = TestAppContext::single();
		let (fields, mut cx) = Fields::shown(&mut app);
		let line = "- some *words* of a line with `code` in it\n";
		let description = format!("{}\nend", line.repeat(4000));
		let [_, seen] = Fields::drawn("Subject", &description, &fields, &mut cx);
		// three in a line, and the line end behind the last item
		assert_eq!(seen.len(), 4000 * 3 + 1);
		fields.update_in(&mut cx, |fields, window, cx| {
			fields.description.update(cx, |field, cx| field.focus(window, cx));
		});
		cx.simulate_input("**a** ");
		fields.update(&mut cx, |fields, cx| fields.read(cx));
		// the marks of before are still there, each at its own words, until the new ones come
		let [_, seen] = fields.update(&mut cx, |fields, cx| fields.seen(cx));
		assert_eq!(seen.len(), 4000 * 3 + 1);
		assert!(seen.iter().all(|(text, _)| { ["- ", "*words*", "`code`", "\n"].contains(&text.as_str()) }));
		cx.run_until_parked();
		let [_, seen] = fields.update(&mut cx, |fields, cx| fields.seen(cx));
		assert_eq!(seen[0], (String::from("**a**"), String::from("b")));
	}

	#[test]
	fn draw_test_random_text_gives_pieces_that_never_overlap_or_leave_the_field() {
		let mut app = TestAppContext::single();
		let (fields, mut cx) = Fields::shown(&mut app);
		let alphabet = [
			"*",
			"**",
			"_",
			"`",
			"```",
			"~~",
			"~",
			"[",
			"](",
			")",
			"!",
			"#",
			"# ",
			"> ",
			"- ",
			"1. ",
			"\n",
			"\n\n",
			"\n",
			" ",
			"  ",
			"\t",
			"a",
			"b",
			"ä",
			"🎉",
			"\r\n",
			"$",
			"$$",
			"|",
			"\\",
			"<b>",
			"[^1]",
			": ",
			"&amp;",
			"---",
			"    ",
			"https://a.b",
		];
		let mut random = Random(0x2545_f491_4f6c_dd1d);
		let mut text = |length: usize| {
			let words = (0..length).map(|_| alphabet[random.next() as usize % alphabet.len()]);
			words.collect::<String>()
		};
		for round in 0..600 {
			let (subject, description) = (text(6).replace(['\n', '\r', '\t'], ""), text(round % 60));
			Fields::drawn(&subject, &description, &fields, &mut cx);
			fields.update(&mut cx, |fields, cx| {
				for pieces in [fields.subject.read(cx).decorations(), fields.description.read(cx).decorations()] {
					let ranges = pieces.iter().map(|piece| piece.range.clone());
					let mut ranges = ranges.collect::<Vec<_>>();
					ranges.sort_by_key(|range| range.start);
					for pair in ranges.windows(2) {
						assert!(pair[0].end <= pair[1].start, "{pair:?} in {subject:?} {description:?}");
					}
				}
			});
		}
	}

	#[test]
	fn places_test_place_in_the_message_is_the_same_letter_in_the_description() {
		let description = "\n \n  one  \n\n\ntwo\t\nthree\n\n";
		let written = "Subject\n\n  one  \n\n\ntwo\t\nthree\n";
		let message = MessageView::with_its_lines(written.trim_end());
		let place = MessageHighlight::places(&message, description);
		for word in ["  one", "two", "three"] {
			let drawn = message.find(word).expect("a word");
			let typed = description.find(word).expect("a word");
			assert_eq!(place(drawn), typed, "{word}");
			assert_eq!(place(drawn + word.len()), typed + word.len(), "{word}");
			// the spaces that the message adds to a line are not in the field
			assert_eq!(place(drawn + word.len() + 2), typed + word.len(), "{word}");
		}
	}

	#[test]
	fn style_test_plain_text_is_left_alone() {
		let app = TestAppContext::single();
		app.update(gpui_component::init);
		app.update(|cx| {
			let theme = cx.theme();
			assert_eq!(Look::default().style(theme), Default::default());
			let link = Look { tint: Some(Tint::Link), ..Look::default() };
			assert_eq!(link.style(theme).color, Some(theme.link));
		});
	}

	/// the stack overflow ends the whole program, so the message is read by a second run of this one test, on
	/// the 512 KB that macos gives the threads that read a message away from the window
	#[test]
	fn read_test_long_message_with_a_line_of_many_quote_marks_does_not_end_the_app() {
		let marks = "GOOEY_TEST_QUOTE_MARKS";
		if let Ok(count) = env::var(marks) {
			let count = count.parse::<usize>().expect("a number");
			let mut app = TestAppContext::single();
			let (fields, mut cx) = Fields::shown(&mut app);
			let description = format!("{}\n\n{}", "word ".repeat(1000), ">".repeat(count));
			Fields::drawn("Subject", &description, &fields, &mut cx);
			return;
		}
		let name = String::from(thread::current().name().expect("the name of the test"));
		for count in ["1", "500"] {
			let read = Command::new(env::current_exe().expect("this program"))
				.args(["--exact", &name])
				.env(marks, count)
				.env("RUST_MIN_STACK", "524288")
				.output()
				.expect("it runs");
			let said = String::from_utf8_lossy(&read.stderr);
			assert!(read.status.success(), "{count} marks: {said}");
		}
	}
}
