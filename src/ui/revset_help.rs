use {
	gpui::{App, FontWeight, HighlightStyle, IntoElement, ParentElement, Styled, StyledText, div, prelude::*},
	gpui_component::{ActiveTheme, v_flex},
	jj_revset_table::{Argument, Function, Kind, Table},
	std::ops::Range,
};

/// what is meant at the cursor of a revset, for somebody who has never written one
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Help {
	/// the function that the cursor is in, with the place of the argument that it is at
	signature: Option<(&'static str, Range<usize>)>,
	words: String,
	/// whether the next thing begins here, for which nothing was typed yet
	begins: bool,
}

impl Help {
	const BEGIN: &str = "Type a bookmark, a change ID or a function like mine(), or click one on the right.";

	/// whether jj compares a name of this kind with a pattern, which is the only thing that a pattern is
	pub fn is_pattern(kind: Kind) -> bool {
		!matches!(
			kind,
			Kind::Revset | Kind::ChangeId | Kind::CommitId | Kind::File | Kind::Date | Kind::Operation | Kind::Number
		)
	}

	/// what fits into an argument
	fn called(kinds: &[Kind]) -> Option<&'static str> {
		Some(match kinds.first()? {
			Kind::Revset => "Changes: @ for the current one, a bookmark, a change ID or another function.",
			Kind::Bookmark => "The name of a bookmark.",
			Kind::Tag => "The name of a tag.",
			Kind::ChangeId => "A change ID, or how it starts.",
			Kind::CommitId => "A commit ID, or how it starts.",
			Kind::Remote => "The name of a remote.",
			Kind::File => {
				"A file, or a folder with everything in it. With root-glob: in front it's a pattern, like \
				 root-glob:\"**/*.rs\". Combine several with | and &, and leave some out with ~."
			}
			Kind::Content => "Text in a line of a file.",
			Kind::Description => "Text in the description.",
			Kind::AuthorName | Kind::CommitterName if kinds.len() > 1 => "A name or an email.",
			Kind::AuthorName | Kind::CommitterName => "A name.",
			Kind::AuthorEmail | Kind::CommitterEmail => "An email.",
			Kind::Date => "A date with after: or before: in front, like yesterday, 2 weeks ago or 2027-01-31.",
			Kind::Operation => "An operation: @ is the last one and @- the one before.",
			Kind::Number => "A number.",
			_ => return None,
		})
	}

	fn about(function: &Function, argument: &Argument) -> Option<String> {
		let mut words = vec![Self::called(&argument.kinds)?];
		if argument.kinds.iter().copied().any(Self::is_pattern) {
			if function.name == "description" {
				words.push("jj ends each one with a line break.");
			}
			words.push("It has to be the whole text. For a part of it put a * on both sides, like *part*. It's no regex.");
		}
		if argument.optional {
			words.push("You can leave it out.");
		}
		Some(words.join(" "))
	}

	/// where an argument stands in the words that jj has for its function
	fn place(function: &Function, argument: &Argument) -> Range<usize> {
		let open = function.signature.find('(').unwrap_or_default();
		let start = function.signature[open..].find(argument.name).map_or(open, |start| open + start);
		start..start + argument.name.len()
	}

	pub fn is_inside(&self) -> bool {
		self.signature.is_some()
	}

	pub fn begins(&self) -> bool {
		self.begins
	}

	pub fn at(table: Option<&'static Table>, text: &str, cursor: usize) -> Self {
		let place = table.map(|table| table.place(text, cursor));
		// right in front of a word nothing is missing
		let has_room = text[cursor..].chars().next().is_none_or(|next| next.is_whitespace() || ")|&~,".contains(next));
		let begins = place.as_ref().is_some_and(|place| has_room && place.word.is_empty() && !place.kinds.is_empty());
		let inside = place.and_then(|place| place.function.zip(place.argument));
		let inside = inside.and_then(|(function, argument)| Some((function, argument, Self::about(function, argument)?)));
		match inside {
			Some((function, argument, words)) => {
				Self { signature: Some((function.signature, Self::place(function, argument))), words, begins }
			}
			None => Self { signature: None, words: String::from(Self::BEGIN), begins },
		}
	}

	/// what jj misses where a function has nothing in its parentheses, which it only counts
	pub fn missing(table: Option<&'static Table>, text: &str) -> Option<String> {
		let table = table?;
		let is_letter = |sign: char| sign.is_ascii_alphanumeric() || sign == '_';
		text.match_indices("()").find_map(|(end, _)| {
			let before = &text[..end];
			let name = &before[before.trim_end_matches(is_letter).len()..];
			let argument = table.function(name)?.arguments.first().filter(|argument| !argument.optional)?;
			let words = Self::called(&argument.kinds)?;
			Some(format!("{name}() needs something in the parentheses. {words}"))
		})
	}

	pub fn render(&self, cx: &App) -> impl IntoElement + use<> {
		let theme = cx.theme();
		let signature = self.signature.clone().map(|(signature, place)| {
			let looks =
				HighlightStyle { color: Some(theme.foreground), font_weight: Some(FontWeight::BOLD), ..Default::default() };
			div()
				.debug_selector(|| format!("expects {}", &signature[place.clone()]))
				.font_family(theme.mono_font_family.clone())
				.child(StyledText::new(signature).with_highlights([(place, looks)]))
		});
		v_flex().px_2().py_1().text_xs().text_color(theme.muted_foreground).children(signature).child(self.words.clone())
	}
}

#[cfg(test)]
mod tests {
	use super::{Help, Kind, Table};

	fn table() -> Option<&'static Table> {
		Some(Table::for_jj("0.48.0").expect("a table").table)
	}

	#[test]
	fn at_test_every_argument_of_every_function_says_what_goes_into_it() {
		for function in &table().expect("a table").functions {
			for (place, argument) in function.arguments.iter().enumerate() {
				let text = format!("{}({}", function.name, "x, ".repeat(place));
				let help = Help::at(table(), &text, text.len());
				let (signature, at) = help.signature.expect("a function");
				assert_eq!((signature, &signature[at]), (function.signature, argument.name), "{text}");
				assert_eq!(argument.optional, help.words.ends_with("You can leave it out."), "{text}");
			}
		}
		assert_eq!(
			Help::at(table(), "mine() & ", 9),
			Help { words: String::from(Help::BEGIN), begins: true, signature: None }
		);
		assert_eq!(Help::at(None, "author(", 7).signature, None);
		// what stands there already is not missing
		assert!(!Help::at(table(), "mine() & topic", 0).begins);
	}

	#[test]
	fn missing_test_only_a_function_that_needs_something_is_named() {
		let missing = |text: &str| Help::missing(table(), text);
		let expected =
			format!("ancestors() needs something in the parentheses. {}", Help::called(&[Kind::Revset]).unwrap());
		assert_eq!(missing("trunk()..ancestors()"), Some(expected));
		for text in ["trunk() | bookmarks()", "", "()", "\u{fc}()", "my_ancestors()", "ancestors(@)"] {
			assert_eq!(missing(text), None, "{text}");
		}
	}
}
