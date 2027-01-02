use {
	crate::table::{Argument, Function, Kind, Table},
	std::ops::Range,
};

/// where the cursor stands in a revset, and what fits there
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub struct Place<'table, 'text> {
	/// the name in front of the parenthesis that the cursor is in, also if the table doesn't know it
	pub function_name: Option<&'text str>,
	/// the function that the cursor is in, none outside of all functions and for the aliases of a user
	pub function: Option<&'table Function>,
	/// the argument that the cursor is in, none if the function has no such argument
	pub argument: Option<&'table Argument>,
	/// the kinds of names that fit, empty if none does, for example behind a finished name, or if that isn't known
	pub kinds: &'table [Kind],
	/// what was typed of the name up to the cursor, without its quote and with `\"` and `\\` resolved
	pub typed: String,
	/// the bytes that a picked name replaces, including the quotes and the rest of the name behind the cursor
	pub word: Range<usize>,
}

// parentheses that aren't closed yet, without a name if they only group something
struct Call<'text> {
	name: Option<&'text str>,
	index: usize,
	argument_start: usize,
	label: Option<&'text str>,
}

// jj's own parser refuses a text that isn't finished, so this only follows quotes, parentheses and names
#[derive(Default)]
struct Scan<'text> {
	calls: Vec<Call<'text>>,
	word: Option<usize>,
	quote: Option<char>,
	// behind the @ of name@remote
	remote: bool,
	// behind something finished, where only an operator can follow
	finished: bool,
}

impl<'text> Scan<'text> {
	fn new(text: &'text str) -> Self {
		let mut scan = Self::default();
		let mut letters = text.char_indices().peekable();
		while let Some((index, letter)) = letters.next() {
			if let Some(quote) = scan.quote {
				if letter == '\\' && quote == '"' {
					letters.next();
				} else if letter == quote {
					scan.end_word(true);
				}
				continue;
			}
			match letter {
				'"' | '\'' => {
					scan.word = Some(index);
					scan.quote = Some(letter);
				}
				'(' => {
					let name = scan.word.map(|start| &text[start..index]).filter(|name| Self::is_function_name(name));
					scan.calls.push(Call { name, index: 0, argument_start: index + 1, label: None });
					scan.end_word(false);
				}
				')' => {
					scan.calls.pop();
					scan.end_word(true);
				}
				',' => {
					if let Some(call) = scan.calls.last_mut() {
						*call = Call { name: call.name, index: call.index + 1, argument_start: index + 1, label: None };
					}
					scan.end_word(false);
				}
				'=' => {
					if let Some(call) = scan.calls.last_mut() {
						call.label = Some(text[call.argument_start..index].trim());
					}
					scan.end_word(false);
				}
				'@' => {
					let named = scan.word.is_some() || text[..index].ends_with(['"', '\'']);
					scan.end_word(!named);
					scan.remote = named;
				}
				'.' if letters.next_if(|(_, next)| *next == '.').is_some() => scan.end_word(false),
				':' | '|' | '&' | '~' => scan.end_word(false),
				// x- and x+ are finished if x is, but a name can also go on behind them
				'-' | '+' if scan.word.is_none() => {}
				_ if letter.is_whitespace() => {
					if scan.word.is_some() || scan.remote {
						scan.end_word(true);
					}
				}
				_ => {
					scan.word.get_or_insert(index);
				}
			}
		}
		scan
	}

	fn end_word(&mut self, finished: bool) {
		self.word = None;
		self.quote = None;
		self.remote = false;
		self.finished = finished;
	}

	fn is_function_name(name: &str) -> bool {
		!name.starts_with(|letter: char| letter.is_ascii_digit())
			&& name.chars().all(|letter| letter.is_ascii_alphanumeric() || letter == '_')
	}

	// how much of the text behind the cursor still belongs to the name
	fn rest_of_word(&self, rest: &str) -> usize {
		match (self.word, self.quote) {
			(None, _) => 0,
			(Some(_), Some(quote)) => Self::rest_of_quote(rest, quote),
			(Some(_), None) => {
				let end =
					rest.find(|letter: char| letter.is_whitespace() || "\"'()|&~,=@:".contains(letter)).unwrap_or(rest.len());
				let word = &rest[..end];
				let word = word.split_once("..").map_or(word, |(name, _)| name);
				// main- is the parent of main
				word.trim_end_matches(['-', '+', '.']).len()
			}
		}
	}

	// a quote that was only just opened would otherwise reach up to the next one, which belongs to another name
	fn rest_of_quote(rest: &str, opened: char) -> usize {
		let mut quote = Some(opened);
		let mut end = None;
		let mut letters = rest.char_indices();
		while let Some((index, letter)) = letters.next() {
			match quote {
				Some('"') if letter == '\\' => {
					letters.next();
				}
				Some(open) if letter == open => {
					end.get_or_insert(index + 1);
					quote = None;
				}
				None if matches!(letter, '"' | '\'') => quote = Some(letter),
				_ => {}
			}
		}
		end.filter(|_| quote.is_none()).unwrap_or(0)
	}
}

impl Table {
	/// what fits at the cursor, which is a position in bytes, and the text can be half-typed
	pub fn place<'text>(&self, text: &'text str, cursor: usize) -> Place<'_, 'text> {
		let cursor = text.floor_char_boundary(cursor);
		let (before, rest) = text.split_at(cursor);
		let scan = Scan::new(before);
		let start = scan.word.unwrap_or(cursor);
		let typed = match scan.quote {
			Some('"') => before[start + 1..].replace("\\\"", "\"").replace("\\\\", "\\"),
			Some(_) => String::from(&before[start + 1..]),
			None => String::from(&before[start..]),
		};

		let call = scan.calls.iter().rfind(|call| call.name.is_some());
		let function = call.and_then(|call| self.function(call.name?));
		let argument = call.zip(function).and_then(|(call, function)| match call.label {
			Some(label) => function.arguments.iter().find(|argument| argument.label == Some(label)),
			None => {
				function.arguments.get(call.index).or_else(|| function.arguments.last().filter(|argument| argument.repeated))
			}
		});
		let fitting: &[Kind] = match (call, argument) {
			(None, _) => &[Kind::Revset],
			(Some(_), Some(argument)) => argument.kinds.as_slice(),
			(Some(_), None) => &[],
		};
		let kinds: &[Kind] = match fitting {
			_ if scan.finished && scan.word.is_none() => &[],
			// name@remote is only known where a revset is
			_ if scan.remote && fitting.contains(&Kind::Revset) => &[Kind::Remote],
			_ if scan.remote => &[],
			_ => fitting,
		};
		Place {
			function_name: call.and_then(|call| call.name),
			function,
			argument,
			kinds,
			typed,
			word: start..cursor + scan.rest_of_word(rest),
		}
	}
}

#[cfg(test)]
mod tests {
	use crate::table::{Kind, Table};

	// the cursor is where the ¦ is, and what comes back is the function, the argument, the kinds, what was typed
	// and the text that a picked name replaces
	fn place(marked: &str) -> (Option<&str>, Option<&'static str>, Vec<Kind>, String, String) {
		let cursor = marked.find('¦').unwrap();
		let text = marked.replace('¦', "");
		let place = Table::for_jj("0.48.0").unwrap().table.place(&text, cursor);
		let name = place.function_name.map(|name| &marked[marked.find(name).unwrap()..][..name.len()]);
		let word = String::from(&text[place.word]);
		(name, place.argument.map(|argument| argument.name), place.kinds.to_vec(), place.typed, word)
	}

	fn fits(marked: &str) -> Vec<Kind> {
		place(marked).2
	}

	fn typed(marked: &str) -> (String, String) {
		let (_, _, _, typed, word) = place(marked);
		(typed, word)
	}

	fn pair(typed: &str, word: &str) -> (String, String) {
		(String::from(typed), String::from(word))
	}

	#[test]
	fn place_test_half_typed_calls() {
		assert_eq!(
			place("bookmarks(ex¦"),
			(Some("bookmarks"), Some("pattern"), vec![Kind::Bookmark], String::from("ex"), String::from("ex"))
		);
		assert_eq!(
			place("remote_bookmarks(¦"),
			(Some("remote_bookmarks"), Some("name_pattern"), vec![Kind::Bookmark], String::new(), String::new())
		);
		assert_eq!(
			place("heads(a | author(\"b¦"),
			(
				Some("author"),
				Some("pattern"),
				vec![Kind::AuthorName, Kind::AuthorEmail],
				String::from("b"),
				String::from("\"b")
			)
		);
	}

	#[test]
	fn place_test_outside_of_functions() {
		for text in ["¦", "ma¦", "a | ¦", "a..¦", "::¦", "heads(x) & ma¦", "(a | ¦", "~¦", "x-¦"] {
			assert_eq!((place(text).0, fits(text)), (None, vec![Kind::Revset]), "{text}");
		}
		assert_eq!(typed("a..ma¦"), pair("ma", "ma"));
		assert_eq!(typed("a::ma¦"), pair("ma", "ma"));
	}

	#[test]
	fn place_test_which_argument() {
		assert_eq!(fits("remote_bookmarks(a, or¦"), [Kind::Remote]);
		assert_eq!(fits("remote_bookmarks(remote=or¦"), [Kind::Remote]);
		assert_eq!(fits("remote_bookmarks(a, remote = \"or¦"), [Kind::Remote]);
		assert_eq!(fits("remote_bookmarks(nosuch=or¦"), []);
		assert_eq!(fits("parents(heads(a, b), ¦"), [Kind::Number]);
		assert_eq!(fits("parents(x, 1, ¦"), []);
		assert_eq!(fits("coalesce(a, b, c¦"), [Kind::Revset]);
		assert_eq!(fits("at_operation(@-, bookmarks(¦"), [Kind::Bookmark]);
		assert_eq!(fits("at_operation(@-, ¦"), [Kind::Revset]);
		assert_eq!(fits("diff_lines(\"a, (b\", sr¦"), [Kind::File]);
	}

	#[test]
	fn place_test_patterns_and_groups_stay_in_the_argument() {
		for text in ["bookmarks(exact:ma¦", "bookmarks(~glob:\"ma¦", "bookmarks((a | b) & (ma¦", "bookmarks(a | (ma¦)"]
		{
			assert_eq!(fits(text), [Kind::Bookmark], "{text}");
			assert_eq!(typed(text).0, "ma", "{text}");
		}
	}

	#[test]
	fn place_test_nothing_fits_behind_a_finished_name() {
		for text in ["main ¦", "heads(x)¦", "heads(x)-¦", "author(\"b\"¦", "@¦", "@-¦", "default@ ¦"] {
			assert_eq!(fits(text), [], "{text}");
		}
	}

	#[test]
	fn place_test_remote_behind_the_at_sign() {
		assert_eq!(fits("main@or¦"), [Kind::Remote]);
		assert_eq!(fits("heads(\"it's\"@¦"), [Kind::Remote]);
		assert_eq!(typed("heads(main@or¦)"), pair("or", "or"));
		assert_eq!(fits("main@origin | ma¦"), [Kind::Revset]);
		assert_eq!(fits("author(me@exam¦"), []);
	}

	#[test]
	fn place_test_odd_names() {
		assert_eq!(typed("bookmarks(feature/v1.2-rc¦"), pair("feature/v1.2-rc", "feature/v1.2-rc"));
		assert_eq!(typed("bookmarks(\"it's (a, b) \\\"c\\\\¦"), pair("it's (a, b) \"c\\", "\"it's (a, b) \\\"c\\\\"));
		assert_eq!(typed("bookmarks('a\\\"b¦"), pair("a\\\"b", "'a\\\"b"));
		assert_eq!(typed("files(\"Übergröße/日本¦"), pair("Übergröße/日本", "\"Übergröße/日本"));
		assert_eq!(fits("bookmarks(\"heads(x\", ¦"), []);
	}

	#[test]
	fn place_test_word_reaches_behind_the_cursor() {
		assert_eq!(typed("heads(ma¦in)"), pair("ma", "main"));
		assert_eq!(typed("heads(fe¦ature/a-b--)"), pair("fe", "feature/a-b"));
		assert_eq!(typed("ma¦in..other"), pair("ma", "main"));
		assert_eq!(typed("ma¦in@origin"), pair("ma", "main"));
		assert_eq!(typed("author(\"b¦ob s\") | x"), pair("b", "\"bob s\""));
		assert_eq!(typed("heads(¦main)"), pair("", ""));
		assert_eq!(typed("author(\"b¦) | author(\"c\")"), pair("b", "\"b"));
	}

	#[test]
	fn place_test_functions_nobody_knows() {
		let (name, argument, kinds, ..) = place("heads(mine_too(a, b¦");
		assert_eq!((name, argument, kinds), (Some("mine_too"), None, vec![]));
		assert_eq!(fits("heads(mine_too(a, b) | c¦"), [Kind::Revset]);
	}

	#[test]
	fn place_test_every_cursor_in_broken_text() {
		let table = Table::for_jj("0.48.0").unwrap().table;
		for text in ["))((,,==@@..::", "\"\\", "'ü\"@(=", "a(b)c\"d'e\\\"f", "é@日(本,\\", "...::.-+", "\"\\é"] {
			for cursor in 0..text.len() + 2 {
				let place = table.place(text, cursor);
				assert!(text.get(place.word.clone()).is_some(), "{text} at {cursor}: {place:?}");
			}
		}
	}
}
