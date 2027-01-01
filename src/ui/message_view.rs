use {
	super::{copied::Copied, message_images::MessageImages, open_menu::OpenMenu},
	gpui::{
		App, AvailableSpace, Bounds, Entity, HighlightStyle, IntoElement, MouseMoveEvent, Pixels, Point, RenderOnce,
		SharedString, Window, div, prelude::*, px,
	},
	gpui_component::{
		ActiveTheme,
		text::{
			CaretAffinity, MarkdownExtensions, MarkdownNode, TextView, TextViewState, TextViewStyle, markdown_ast::Node,
		},
	},
	std::ops::Range,
};

/// a hash that stands somewhere in a message
#[derive(PartialEq)]
struct FoundHash {
	hash: String,
	/// the line of it that was pointed at, counted from the corner of the message, as a long hash can take two
	line: Bounds<Pixels>,
}

impl FoundHash {
	/// the hash that is drawn at a point of the window
	/// the view knows which part of the markdown it drew there, and the text that it drew decides what is a hash
	fn at(pointer: Point<Pixels>, message: &TextViewState) -> Option<Self> {
		let hit = message.source_offset_for_point(pointer)?;
		let text = message.rendered_text();
		let written = Self::digits_around(hit.offset(), text.source());
		let hash = text.source().get(written.clone())?;
		let drawn = text.range_for_source(written.clone())?;
		let (before, after) = text.as_str().split_at_checked(drawn.start)?;
		if !Self::is_whole(before, hash, after.strip_prefix(hash)?) {
			return None;
		}
		let row = message.bounds_for_source_offset(hit.offset(), hit.affinity())?;
		// both sides of every digit, of which those in the row that was pointed at make up the line
		let sides = written.flat_map(|digit| [(digit, CaretAffinity::Downstream), (digit + 1, CaretAffinity::Upstream)]);
		let sides = sides.filter_map(|(place, side)| message.bounds_for_source_offset(place, side));
		let line = sides.filter(|side| side.top() == row.top()).reduce(|line, side| line.union(&side))?;
		line.contains(&pointer).then(|| Self { hash: String::from(hash), line: line - message.bounds().origin })
	}

	/// the digits on both sides of a place in a text
	fn digits_around(place: usize, text: &str) -> Range<usize> {
		let place = place.min(text.len());
		let (before, after) = text.as_bytes().split_at(place);
		let is_digit = |byte: &&u8| matches!(byte, b'0'..=b'9' | b'a'..=b'f');
		let before = before.iter().rev().take_while(is_digit).count();
		place - before..place + after.iter().take_while(is_digit).count()
	}

	/// whether digits are a hash or the start of one, and not a number, a word or a part of one
	fn is_whole(before: &str, hash: &str, after: &str) -> bool {
		let is_long_enough = match hash.len() {
			40 | 64 => true,
			7..64 => {
				let is_number = |byte: u8| byte.is_ascii_digit();
				hash.bytes().any(is_number) && !hash.bytes().all(is_number)
			}
			_ => false,
		};
		// only what is known to end a word does, because a sign that can't be seen would hide the rest of the word
		let ends_word = |sign: char| match sign {
			'-' | '_' => false,
			'\u{2013}'..='\u{2026}' | '\u{ab}' | '\u{bb}' => true,
			sign => sign.is_whitespace() || sign.is_ascii_punctuation(),
		};
		is_long_enough
			&& before.chars().next_back().is_none_or(ends_word)
			&& after.chars().next().is_none_or(ends_word)
			// this sign turns the text after it around, so what is read there is not what is copied
			&& !before.contains('\u{202e}')
	}
}

/// what the pointer is over in a message
#[derive(Default)]
struct Pointed {
	hash: Option<FoundHash>,
	is_link: bool,
}

/// the message of a commit drawn as github draws it, amend and search use the message as the commit has it
#[derive(IntoElement)]
pub(super) struct MessageView {
	id: SharedString,
	lines: SharedString,
	images: Entity<MessageImages>,
}

impl MessageView {
	/// how many parts of a message can stand inside each other, each of which takes a piece of the stack of the
	/// thread that draws it, and a thread that runs out of it ends the app
	const DEEPEST: usize = 50;
	/// how deep a message may look before it is read, where the stack of the thread that reads it is in danger
	const DEEPEST_READ: usize = 600;

	/// the message comes from strangers, so html stays plain text and no image is fetched for it, which only
	/// the button of its images does
	pub fn of(id: &str, lines: SharedString, images: &Entity<MessageImages>) -> Self {
		Self { id: SharedString::from(format!("message-{id}")), lines, images: images.clone() }
	}

	/// what counts as markdown in a message, where a block that nests too deep stays plain text
	pub fn extensions() -> MarkdownExtensions {
		MarkdownExtensions::default().raw_html(false).block_parser(|block, context| {
			let text = context.node_source(block)?;
			Self::is_deeper(block, Self::DEEPEST).then(|| MarkdownNode::new("too-deep", ()).text(String::from(text)))
		})
	}

	fn is_deeper(node: &Node, levels: usize) -> bool {
		let mut children = node.children().into_iter().flatten();
		children.any(|child| levels == 0 || Self::is_deeper(child, levels - 1))
	}

	/// whether a message could nest so deep that no parser may see it, by the signs in each of its parts
	pub fn is_too_deep(message: &str) -> bool {
		let lines = message.lines().collect::<Vec<_>>();
		// a mark reaches neither over an empty line nor into the next item of a list, and nothing stays open for a
		// line that is not indented
		let begins = |before: &str, line: &str| {
			let text = line.trim_start();
			let (space, _) = line.split_at(line.len() - text.len());
			let is_item = matches!(text.as_bytes(), [b'-' | b'*' | b'+', b' ', _, ..]);
			(before.trim().is_empty() || is_item) && space.len() < 4 && !space.contains('\t')
		};
		let halves = |line: &&str| {
			let signs = line.bytes().zip(line.bytes().skip(1).chain(*b"\n"));
			let halves = signs.map(|pair| match pair {
				// an item also has its list around it
				(b'*' | b'-' | b'+' | b'.' | b')', b' ' | b'\t') => 4,
				(b'>', _) | (b'[', b'^') => 2,
				// one of them opens, and another one closes
				(b'*' | b'_' | b'~', _) => 1,
				_ => 0,
			});
			halves.sum::<usize>()
		};
		let mut parts = lines.chunk_by(|before, line| !begins(before, line));
		parts.any(|part| part.iter().map(halves).sum::<usize>() > 2 * Self::DEEPEST_READ)
	}

	/// a stranger's link could otherwise open a file or any app on this mac
	pub fn leads_to_the_web(address: &str) -> bool {
		let scheme = address.split_once("://").map(|(scheme, _)| scheme);
		scheme.is_some_and(|scheme| ["https", "http"].iter().any(|web| scheme.eq_ignore_ascii_case(web)))
	}

	/// markdown joins lines to one paragraph, but a commit message is written line by line and its last lines
	/// are often one name each, so every line ends with the two spaces that keep it a line
	/// a block of code keeps its lines by itself, and what is copied from it must not have more in it
	pub fn with_its_lines(message: &str) -> String {
		let lines = message.lines().map(str::trim_end);
		if Self::is_too_deep(message) {
			// what is indented is one block of code, whatever it holds
			return lines.map(|line| format!("\t{line}\n")).collect();
		}
		let mut open = None::<Fence>;
		let mut drawn = String::new();
		for line in lines {
			let before = open.filter(|fence| fence.goes_on(line));
			let fence = before.or_else(|| Fence::opened_by(line));
			drawn += line;
			drawn += if fence.is_some() { "\n" } else { "  \n" };
			open = fence.filter(|fence| before.is_none() || !fence.is_closed_by(line));
		}
		drawn
	}
}

/// the marks that a block of code began with
#[derive(Clone, Copy)]
struct Fence<'a> {
	marks: &'a str,
	/// whether it stands in a quote or in an item of a list, and ends with that at the latest
	is_inside: bool,
}

impl<'a> Fence<'a> {
	fn opened_by(line: &'a str) -> Option<Self> {
		let text = line.trim_start_matches(|sign: char| sign.is_ascii_digit() || " \t>-*+.)".contains(sign));
		let mark = text.chars().next().filter(|mark| "`~".contains(*mark))?;
		let name = text.trim_start_matches(mark);
		let marks = text.strip_suffix(name)?;
		// with another one of them behind it, this is code inside a line of text
		let is_fence = marks.len() >= 3 && !(mark == '`' && name.contains(mark));
		is_fence.then_some(Self { marks, is_inside: !line.trim_start().starts_with(mark) })
	}

	fn goes_on(&self, line: &str) -> bool {
		!self.is_inside || line.is_empty() || line.starts_with([' ', '\t', '>'])
	}

	fn is_closed_by(&self, line: &str) -> bool {
		let text = line.trim_start_matches([' ', '\t', '>']);
		text.starts_with(self.marks) && text.chars().all(|sign| self.marks.contains(sign))
	}
}

impl RenderOnce for MessageView {
	fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
		let Self { id, lines, images } = self;
		let message = window.use_keyed_state(id.clone(), cx, |window, cx| {
			let message = cx.new(|cx| TextViewState::markdown("", cx).hit_testable(true));
			// it only gets its extensions when it is laid out, and nothing may be read without them
			TextView::new(&message)
				.markdown_extensions(MessageImages::extensions(&images, px(0.), cx))
				.into_any_element()
				.layout_as_root(AvailableSpace::min_size(), window, cx);
			message
		});
		let message = message.read(cx).clone();
		message.update(cx, |message, cx| message.set_text(&lines, cx));
		let width = message.read(cx).bounds().size.width;
		let extensions = MessageImages::extensions(&images, width, cx);
		let pointed = window.use_keyed_state(id.clone(), cx, |_, _| Pointed::default());
		let copied = window.use_keyed_state(id.clone(), cx, |_, _| Copied::default());
		let (hint, word) = (copied.read(cx).hint(), copied.read(cx).word());
		let hash = match pointed.read(cx) {
			Pointed { hash: Some(found), is_link: false } => Some(
				div()
					.id(SharedString::from(found.hash.clone()))
					.debug_selector(|| String::from("hash"))
					.absolute()
					.left(found.line.left())
					.top(found.line.top())
					.w(found.line.size.width)
					.h(found.line.size.height)
					.cursor_pointer()
					.when_some(hint, |hash, hint| hash.tooltip(hint)),
			),
			_ => None,
		};
		let view = TextView::new(&message)
			.markdown_extensions(extensions)
			.image_source(MessageImages::source(&images))
			.style(TextViewStyle {
				// it would be as blue as an entry of a menu otherwise
				inline_code: HighlightStyle { background_color: Some(cx.theme().muted), ..HighlightStyle::default() },
				..TextViewStyle::default().heading_font_size(|level, _| match level {
					1 => px(16.),
					2 => px(14.5),
					_ => px(13.),
				})
			})
			.link(|link, _| Self::leads_to_the_web(&link.url).then(|| link.clone()))
			.link_tooltip(|address, window, cx| OpenMenu::hint(address.clone())(window, cx))
			.on_link_hover({
				let pointed = pointed.clone();
				move |address, _, cx| {
					pointed.update(cx, |pointed, cx| {
						pointed.is_link = address.is_some();
						cx.notify();
					});
				}
			})
			.selectable(true);
		div()
			.id(id)
			.on_mouse_move({
				let message = message.clone();
				move |event: &MouseMoveEvent, _, cx| {
					// a press that moves selects text
					let hash = match event.dragging() {
						true => None,
						false => FoundHash::at(event.position, message.read(cx)),
					};
					pointed.update(cx, |pointed, cx| {
						if pointed.hash != hash {
							pointed.hash = hash;
							cx.notify();
						}
					});
				}
			})
			// a click on a link ends at the link
			.on_click(move |event, window, cx| {
				let message = message.read(cx);
				if !message.selected_text().is_empty() {
					return;
				}
				// looked up again, because the text can have moved since the pointer did
				if let Some(found) = FoundHash::at(event.position(), message) {
					let below = found.line.bottom_left().map(Into::into);
					copied.update(cx, |copied, cx| {
						copied.copy(&found.hash, below, window, cx);
					});
				}
			})
			.child(view)
			.children(hash)
			.children(word)
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{Copied, FoundHash, MessageImages, MessageView},
		crate::sandbox::Sandbox,
		gpui::{
			AppContext, Context, Entity, InteractiveElement, IntoElement, Modifiers, MouseButton, ParentElement, Pixels,
			Point, Render, SharedString, Styled, TestAppContext, VisualTestContext, Window, div, point, px,
		},
		gpui_component::{
			Root,
			text::{TextView, TextViewState},
		},
		std::collections::BTreeSet,
	};

	const SHA_1: &str = "0123456789abcdef0123456789abcdef01234567";

	struct Pane(SharedString, Entity<MessageImages>);

	impl Render for Pane {
		fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
			div().debug_selector(|| String::from("message")).w(Self::WIDTH).child(MessageView::of(
				"commit",
				self.0.clone(),
				&self.1,
			))
		}
	}

	impl Pane {
		const WIDTH: Pixels = px(400.);

		fn shown(message: &str, app: &mut TestAppContext) -> VisualTestContext {
			app.update(gpui_component::init);
			let message = SharedString::from(MessageView::with_its_lines(message));
			let sandbox = Sandbox::new();
			let repository = sandbox.open(sandbox.root()).into();
			let (_, cx) = app.add_window_view(|window, cx| {
				let images = cx.new(|_| MessageImages::new(repository));
				// which is what lets text be selected
				Root::new(cx.new(|_| Self(message, images)), window, cx)
			});
			cx.run_until_parked();
			cx.clone()
		}

		/// places all over the message, close enough to meet every letter
		fn places(cx: &mut VisualTestContext) -> Vec<Point<Pixels>> {
			let bounds = cx.debug_bounds("message").expect("a message");
			let rows = (0..).map(|row| px(row as f32 * 7. + 3.));
			let rows = rows.take_while(|row| *row < bounds.size.height);
			let places = rows.flat_map(|row| {
				let columns = (0..).map(|column| px(column as f32 * 5. + 1.));
				let columns = columns.take_while(|column| *column < bounds.size.width);
				columns.map(move |column| bounds.origin + point(column, row))
			});
			places.collect()
		}

		fn copied(cx: &VisualTestContext) -> Option<String> {
			cx.read_from_clipboard()?.text()
		}

		/// where a click copies something, and what
		fn found(cx: &mut VisualTestContext) -> Vec<(Point<Pixels>, String)> {
			let mut found = Vec::new();
			for place in Self::places(cx) {
				cx.write_to_clipboard(gpui::ClipboardItem::new_string(String::new()));
				cx.simulate_mouse_move(place, None, Modifiers::none());
				cx.simulate_click(place, Modifiers::none());
				let copied = Self::copied(cx).unwrap_or_default();
				// what is offered and what is copied are never two things
				assert_eq!(cx.debug_bounds("hash").is_some(), !copied.is_empty());
				if !copied.is_empty() {
					found.push((place, copied));
				}
			}
			found
		}

		/// everything that clicks all over a message copy
		fn copies(message: &str) -> Vec<String> {
			let mut app = TestAppContext::single();
			let mut cx = Self::shown(message, &mut app);
			let found = Self::found(&mut cx).into_iter().map(|(_, hash)| hash);
			Vec::from_iter(BTreeSet::from_iter(found))
		}
	}

	/// a view that is drawn once, which is how its state gets its extensions
	struct Drawn(Option<TextView>);

	impl Render for Drawn {
		fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
			div().children(self.0.take())
		}
	}

	#[test]
	fn is_whole_test_only_a_hash_that_stands_alone_is_one() {
		let sha_256 = "0123456789abcdef".repeat(4);
		let is_whole = FoundHash::is_whole;
		for hash in [SHA_1, &sha_256, &"1".repeat(40), &"a".repeat(64), "0123abc", "abcdef0", &sha_256[..63]] {
			assert!(is_whole("", hash, ""), "{hash}");
		}
		// numbers, words, a hash too short and one too long
		for hash in [
			"",
			"012abc",
			"1234567",
			"20261226",
			"defaced",
			"effaced",
			&"1".repeat(39),
			&"a".repeat(63),
			&format!("{sha_256}0"),
		] {
			assert!(!is_whole("", hash, ""), "{hash}");
		}
		for (before, after) in [
			("(", ")"),
			("\"", "\""),
			("\u{201c}", "\u{201d}"),
			("#", "."),
			("a/b@", ","),
			("..", ".."),
			("\n", "\n"),
			("\u{2014}", "\u{2026}"),
			// a sign that turns the text around leaves alone what stands before it
			("", " \u{202e}see"),
		] {
			assert!(is_whole(before, "0123abc", after), "{before} {after}");
		}
		for (before, after) in [
			("g", ""),
			("", "g"),
			("A", ""),
			("", "F"),
			("_", ""),
			("", "-dirty"),
			("\u{e9}", ""),
			("", "\u{430}"),
			// a hash that looks whole, while signs that nobody sees cut a part of it off
			("4567\u{200b}", ""),
			("", "\u{ad}4567"),
			("", "\u{2060}4567"),
			("\u{feff}", ""),
			("", "\u{301}"),
			// what is read here is cba3210
			("\u{202e}", ""),
			("\u{202e}see ", ""),
		] {
			assert!(!is_whole(before, "0123abc", after), "{before:?} {after:?}");
		}
	}

	#[test]
	fn digits_around_test_every_place_of_a_hash_finds_it_and_no_other_place_does() {
		let text = "\u{e9} 0123abc\u{e9}F";
		for place in (0..text.len() + 9).filter(|place| ![1, 11].contains(place)) {
			let expected = match place {
				3..=10 => "0123abc",
				_ => "",
			};
			let found = FoundHash::digits_around(place, text);
			assert_eq!(text.get(found), Some(expected), "{place}");
		}
	}

	#[test]
	fn render_test_click_on_a_hash_copies_it_wherever_the_markdown_has_it() {
		let sha_256 = "0123456789abcdef".repeat(4);
		for (message, copied) in [
			(format!("Revert \"a\"\n\nThis reverts commit {SHA_1}."), vec![SHA_1]),
			(format!("see {sha_256}"), vec![&sha_256]),
			(
				String::from("# 1111aaa\n\n- 2222aaa\n- **3333aaa**, _4444aaa_\n\n> 5555aaa"),
				vec!["1111aaa", "2222aaa", "3333aaa", "4444aaa", "5555aaa"],
			),
			(String::from("| a | b |\n|---|---|\n| 1111aaa | 2222aaa |"), vec!["1111aaa", "2222aaa"]),
			(
				String::from("from `1111aaa` or `git show 2222aaa`\n\n```\npick 3333aaa\n```"),
				vec!["1111aaa", "2222aaa", "3333aaa"],
			),
			// prices and variables, which the parser first takes for a formula
			(String::from("from $5 at 1111aaa to $6, `2222aaa` in $a_b and $c_d"), vec!["1111aaa", "2222aaa"]),
			(String::from("caf\u{e9} \u{1f600} &amp; \\* 1111aaa..2222aaa"), vec!["1111aaa", "2222aaa"]),
		] {
			assert_eq!(Pane::copies(&message), copied, "{message}");
		}
	}

	#[test]
	fn render_test_deep_part_of_a_message_neither_ends_the_app_nor_takes_the_hashes_around_it() {
		// read without the limit, one of them takes more than the stack of this test
		for marks in [">", "**"] {
			let message = format!("0123abc\n\n{}\n\n1111aaa", marks.repeat(590));
			assert_eq!(Pane::copies(&message), ["0123abc", "1111aaa"], "{marks}");
		}
	}

	#[test]
	fn render_test_words_numbers_and_parts_of_a_hash_copy_nothing() {
		for message in [
			"",
			"effaced 1234567 0123ab g0123abc 0123ABC 0123abc-dirty",
			// one word where it is drawn, and never a part of it
			"0123abc**4567def**x",
			"&#48;123abc4x",
			"\\_0123abc",
			"![0123abc](https://a.example/0123abc)",
		] {
			assert_eq!(Pane::copies(message), [""; 0], "{message}");
		}
	}

	#[test]
	fn render_test_link_stays_a_link_and_none_passes_for_a_hash() {
		let address = format!("https://a.example/commit/{SHA_1}");
		for message in
			[address.clone(), format!("<{address}>"), format!("[0123abc]({address})"), format!("[`0123abc`]({address})")]
		{
			let mut app = TestAppContext::single();
			let mut cx = Pane::shown(&message, &mut app);
			for place in Pane::places(&mut cx) {
				cx.simulate_mouse_move(place, None, Modifiers::none());
				cx.simulate_click(place, Modifiers::none());
				assert!(cx.debug_bounds("hash").is_none(), "{message}");
			}
			assert_eq!(Pane::copied(&cx), None, "{message}");
			assert_eq!(cx.opened_url(), Some(address.clone()), "{message}");
		}
		// an address that can't be clicked is no link, so its words are words
		for address in ["gooey:4567def", "copy://4567def", "hash:4567def", "#4567def"] {
			for (words, copied) in [("click", vec![]), ("0123abc", vec!["0123abc"])] {
				let message = format!("[{words}]({address} \"4567def\")");
				assert_eq!(Pane::copies(&message), copied, "{message}");
			}
		}
	}

	#[test]
	fn render_test_text_is_still_selected_by_dragging_which_copies_nothing_by_itself() {
		let mut app = TestAppContext::single();
		let cx = &mut Pane::shown(&format!("commit {SHA_1} is it"), &mut app);
		let found = Pane::found(cx);
		let (first, last) = (found[0].0, found[found.len() / 2].0);
		cx.write_to_clipboard(gpui::ClipboardItem::new_string(String::from("mine")));
		// both ends are in the hash
		cx.simulate_mouse_down(first, MouseButton::Left, Modifiers::none());
		cx.simulate_mouse_move(last, MouseButton::Left, Modifiers::none());
		cx.simulate_mouse_up(last, MouseButton::Left, Modifiers::none());
		assert_eq!(Pane::copied(cx).as_deref(), Some("mine"));
		cx.simulate_keystrokes("cmd-c");
		let selected = Pane::copied(cx).expect("a clipboard");
		assert!(selected.len() > 5 && SHA_1.contains(&selected), "{selected}");
		// the next click is a click again
		cx.simulate_click(first, Modifiers::none());
		assert_eq!(Pane::copied(cx).as_deref(), Some(SHA_1));
	}

	#[test]
	fn render_test_hash_says_what_a_click_does_and_that_it_did_without_moving_anything() {
		let mut app = TestAppContext::single();
		let cx = &mut Pane::shown("commit 0123abc\n\nmore", &mut app);
		let bounds = cx.debug_bounds("message");
		let (place, _) = Pane::found(cx)[0];
		let quads = |cx: &mut VisualTestContext| {
			cx.run_until_parked();
			cx.update(|window, _| window.painted_quads().len())
		};
		let wait = |cx: &mut VisualTestContext| {
			cx.executor().advance_clock(Copied::LINGERS);
			quads(cx)
		};
		let away = point(px(300.), px(300.));
		cx.simulate_mouse_move(away, None, Modifiers::none());
		wait(cx);
		assert!(cx.debug_bounds("copied").is_none());
		let plain = quads(cx);
		// the tooltip comes after a moment
		for _ in 0..2 {
			cx.simulate_mouse_move(place, None, Modifiers::none());
		}
		let hash = cx.debug_bounds("hash").expect("a hash");
		assert!(hash.contains(&place));
		assert_eq!(quads(cx), plain);
		assert!(wait(cx) > plain);
		cx.simulate_click(place, Modifiers::none());
		// and stays when the pointer goes
		cx.simulate_mouse_move(away, None, Modifiers::none());
		let copied = cx.debug_bounds("copied").expect("the word");
		assert_eq!(copied.origin, hash.bottom_left());
		assert_eq!(cx.debug_bounds("message"), bounds);
		assert_eq!(wait(cx), plain);
		assert!(cx.debug_bounds("copied").is_none());
	}

	#[test]
	fn leads_to_the_web_test_only_web_addresses_can_be_clicked() {
		for address in ["https://a.b/c", "HTTP://a.b"] {
			assert!(MessageView::leads_to_the_web(address), "{address}");
		}
		for address in [
			"file:///etc/passwd",
			"ssh://a.b",
			"x-apple.systempreferences:",
			"javascript:alert(1)",
			"/etc",
			"relative/https://a.b",
			"",
		] {
			assert!(!MessageView::leads_to_the_web(address), "{address}");
		}
	}

	#[test]
	fn with_its_lines_test_names_at_the_end_of_a_message_do_not_run_together() {
		assert_eq!(
			MessageView::with_its_lines("subject\n\nbody\nmore\n\nSigned-off-by: a\nCo-authored-by: b"),
			"subject  \n  \nbody  \nmore  \n  \nSigned-off-by: a  \nCo-authored-by: b  \n"
		);
		assert_eq!(MessageView::with_its_lines(""), "");
		assert_eq!(MessageView::with_its_lines("a\r\nb"), "a  \nb  \n");
	}

	#[test]
	fn with_its_lines_test_code_that_only_looks_like_a_block_does_not_join_the_names_after_it() {
		assert_eq!(
			MessageView::with_its_lines("Use\n```cargo fmt``` first\n\nSigned-off-by: a\nCo-authored-by: b"),
			"Use  \n```cargo fmt``` first  \n  \nSigned-off-by: a  \nCo-authored-by: b  \n"
		);
	}

	#[test]
	fn with_its_lines_test_nothing_is_added_inside_a_block_of_code() {
		assert_eq!(
			MessageView::with_its_lines("a\n```rust\nlet x = 1;\n~~~\n\ny\n```\nb"),
			"a  \n```rust\nlet x = 1;\n~~~\n\ny\n```\nb  \n"
		);
		// a block that nobody closed goes on to the end, as in markdown
		assert_eq!(MessageView::with_its_lines("```\na\nb"), "```\na\nb\n");
		// fewer marks than it began with, or marks with a name behind them, are a part of it
		assert_eq!(MessageView::with_its_lines("````\n```\n````rust\na\n`````\nb"), "````\n```\n````rust\na\n`````\nb  \n");
	}

	#[test]
	fn with_its_lines_test_names_behind_a_block_in_a_list_or_a_quote_stay_on_their_lines() {
		let names = "Signed-off-by: a\nCo-authored-by: b";
		for block in [
			"- ```\n  a\n  ```\n",
			"1. ~~~\n   a\n   ~~~\n",
			"- a\n\n  ```\n  a\n  ```\n",
			"> ```\n> a\n> ```\n",
			// these end with the quote or the item, though nothing closes them
			"> ```\n> a\n\n",
			"- ```\n  a\n",
		] {
			let message = MessageView::with_its_lines(&format!("{block}{names}"));
			let names = "Signed-off-by: a  \nCo-authored-by: b  \n";
			assert!(message.ends_with(names), "{message:?}");
			assert!(message.contains(" a\n"), "{message:?}");
		}
	}

	#[test]
	fn extensions_test_message_that_nests_without_end_is_drawn_with_all_its_signs() {
		let mut app = TestAppContext::single();
		app.update(gpui_component::init);
		let around = |open: &str, close: &str, count| format!("{}a{}", open.repeat(count), close.repeat(count));
		// the parser reads the first two, and never sees the others
		for depth in [100, 590, 700, 20_000] {
			for message in [
				">".repeat(depth),
				"- ".repeat(depth / 2) + "a",
				"1) ".repeat(depth / 2) + "a",
				"[^a]: ".repeat(depth) + "a",
				around("**", "**", depth / 2),
				around("*a _b ", " b_ a*", depth / 2),
			] {
				let drawn = MessageView::with_its_lines(&message);
				let shown = app.new(|cx| TextViewState::markdown("", cx).selectable(true));
				let view = TextView::new(&shown).markdown_extensions(MessageView::extensions());
				app.add_window_view(|_, _| Drawn(Some(view)));
				shown.update(&mut app, |shown, cx| shown.set_text(&drawn, cx));
				app.run_until_parked();
				let copied = shown.update(&mut app, |shown, cx| {
					shown.select_all(cx);
					shown.selected_text()
				});
				// a note that nothing in the message names is not drawn, as on github
				if !message.starts_with("[^a]") || depth > 600 {
					assert_eq!(copied.trim(), message.trim(), "{depth}");
				}
			}
		}
	}

	#[test]
	fn is_too_deep_test_long_message_of_short_parts_is_still_markdown() {
		let line = "* [x] some_words, *more* of them.\n";
		for ordinary in [
			line.repeat(5000),
			format!("  {line}").repeat(5000),
			format!("a {line}\n").repeat(5000),
			format!("a {line}\r\n").repeat(5000),
			// what a commit touched, one below the other
			"src/ui/message_view.rs is changed.\n".repeat(500),
		] {
			assert!(!MessageView::is_too_deep(&ordinary));
		}
		for deep in [
			"- ".repeat(5000),
			"*a\n".repeat(5000),
			// neither begins an item, because it is too far in
			"     * *a\n".repeat(5000),
			"\t* *a\n".repeat(5000),
			// a list in a list in a list, with an empty line between them
			(0..400).map(|depth| format!("{}- a\n\n", "  ".repeat(depth))).collect(),
			(0..400).map(|depth| format!("{}- a\n\n", "\t".repeat(depth))).collect(),
		] {
			assert!(MessageView::is_too_deep(&deep));
		}
	}

	#[test]
	fn with_its_lines_test_command_copied_from_a_block_of_code_still_runs_in_a_terminal() {
		let mut app = TestAppContext::single();
		app.update(gpui_component::init);
		// a backslash only joins two lines when nothing stands behind it
		let code = "git log \\\n  --oneline";
		let message = MessageView::with_its_lines(&format!("Subject\n\n```\n{code}\n```"));
		let shown = app.new(|cx| TextViewState::markdown(&message, cx).selectable(true));
		app.run_until_parked();
		let copied = shown.update(&mut app, |shown, cx| {
			shown.select_all(cx);
			shown.selected_text()
		});
		assert!(copied.contains(code), "{copied:?}");
	}
}
