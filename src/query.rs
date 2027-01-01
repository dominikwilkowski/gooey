use {
	crate::command::Redacted,
	icu_normalizer::{ComposingNormalizerBorrowed, DecomposingNormalizerBorrowed},
	std::{
		fmt::{self, Display, Formatter},
		ops::RangeInclusive,
	},
};

/// one word that is looked for
#[derive(Clone, Debug, PartialEq, Eq)]
struct Word {
	typed: String,
	folded: String,
}

impl Word {
	/// how many letters a word has that may have a typo, because a shorter one is like too many others and a longer
	/// one makes a pattern that nobody can read in the activity log
	const FORGIVEN: RangeInclusive<usize> = 4..=32;

	fn forgives(&self) -> bool {
		Self::FORGIVEN.contains(&self.typed.chars().count())
	}

	/// whether a folded text has this word with at most one typo: a letter that is wrong, missing or too many, or two
	/// neighbors that are swapped
	fn is_nearly_in(&self, text: &str) -> bool {
		text.char_indices().any(|(start, _)| {
			let (mut text, mut word) = (text[start..].chars(), self.folded.chars());
			loop {
				let (text_here, word_here) = (text.clone(), word.clone());
				let Some(wanted) = word.next() else {
					return true;
				};
				let found = text.next();
				if found == Some(wanted) {
					continue;
				}
				// one typo is all there is, so what follows the first difference has to be the same
				let is_wrong = text.as_str().starts_with(word.as_str());
				let is_too_many = text_here.as_str().starts_with(word.as_str());
				let is_missing = text.as_str().starts_with(word_here.as_str());
				let is_swapped =
					text.next() == Some(wanted) && word.next() == found && text.as_str().starts_with(word.as_str());
				return is_wrong || is_too_many || is_missing || is_swapped;
			}
		})
	}

	/// a text as a perl pattern that stands for nothing but itself
	fn escaped(text: impl IntoIterator<Item = char>) -> String {
		let mut pattern = String::new();
		for sign in text {
			// a sign that is no letter means only itself behind a backslash, whichever it is
			// but jj takes these two for the ends of a word there, and nobody takes them for anything without one
			if sign.is_ascii() && !sign.is_ascii_alphanumeric() && !matches!(sign, '<' | '>') {
				pattern.push('\\');
			}
			pattern.push(sign);
		}
		pattern
	}

	/// the pattern of `is_nearly_in`
	/// every way to go wrong shares what stands in front of it, because git is several times slower with a plain list
	fn with_a_typo(letters: &[char]) -> String {
		let [first, rest @ ..] = letters else {
			return String::new();
		};
		let whole = |letters: &[char]| Self::escaped(letters.iter().copied());
		let mut ways = vec![format!(".?{}", whole(rest)), format!(".{}", whole(letters))];
		if let [second, others @ ..] = rest {
			ways.push(whole(&[&[*second, *first], others].concat()));
			ways.push(format!("{}{}", whole(&[*first]), Self::with_a_typo(rest)));
		}
		format!("(?:{})", ways.join("|"))
	}

	/// the word with every accent as a part of its letter, and with every accent as a sign of its own
	fn spellings(&self) -> [String; 2] {
		let composed = ComposingNormalizerBorrowed::new_nfc().normalize(&self.typed);
		let decomposed = DecomposingNormalizerBorrowed::new_nfd().normalize(&self.typed);
		[composed.into_owned(), decomposed.into_owned()]
	}

	fn pattern(&self, forgives: bool) -> String {
		let [composed, decomposed] = self.spellings();
		if forgives && self.forgives() {
			Self::with_a_typo(&composed.chars().collect::<Vec<_>>())
		} else if composed == decomposed {
			Self::escaped(composed.chars())
		} else {
			let [one, other] = [composed, decomposed].map(|text| Self::escaped(text.chars()));
			format!("(?:{one}|{other})")
		}
	}
}

/// how close something is to what is looked for, the closest first
/// all that has the words as they are stands before all that only has something like them
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Closeness {
	/// the words are its whole name, or the last part of its path
	Whole,
	/// every word is a whole word of that part or the beginning of one
	Beginnings,
	Part,
	/// the same with the folders before that part
	PathBeginnings,
	PathPart,
	/// the words are not all in its name, and they are in what else is said about it
	Text,
	/// that part of its name has all letters in their order, with others in between
	Letters,
	PathLetters,
	Far,
}

/// what is looked for in a list: some words that all have to be there, in any order and in any case
/// only where nothing has them, a longer word may also have a typo
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Query {
	words: Vec<Word>,
	/// all of them, folded and with one space in between
	whole: String,
	/// whether a password or a token stands in it, which has to stay in one piece, or the activity log could not tell
	/// what it must not show
	is_secret: bool,
}

/// the words as they were typed, on one line
impl Display for Query {
	fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
		formatter.write_str(&self.words().collect::<Vec<_>>().join(" "))
	}
}

impl Query {
	pub fn new(typed: &str) -> Self {
		// an address ends at a space in one of the two, and not in the other
		let is_secret =
			Redacted::from_bytes(typed.as_bytes()).removed || Redacted::from_arguments(typed.as_bytes()).removed;
		let words = match is_secret {
			true => typed.lines().map(str::trim).collect::<Vec<_>>(),
			false => typed.split_whitespace().collect(),
		};
		let words = words.into_iter().filter(|word| !word.is_empty());
		let words = words.map(|word| Word { typed: String::from(word), folded: Self::folded(word) });
		let words = words.collect::<Vec<_>>();
		let folded = words.iter().map(|word| &word.folded[..]);
		Self { whole: folded.collect::<Vec<_>>().join(" "), words, is_secret }
	}

	pub fn is_empty(&self) -> bool {
		self.words.is_empty()
	}

	pub fn is_secret(&self) -> bool {
		self.is_secret
	}

	pub fn words(&self) -> impl Iterator<Item = &str> {
		self.words.iter().map(|word| &word.typed[..])
	}

	/// whether a second look can find more than the first one
	pub fn forgives(&self) -> bool {
		!self.is_secret && self.words.iter().any(Word::forgives)
	}

	/// what stands above a list in which nothing has the words
	pub fn similar(&self) -> String {
		format!("Nothing for \u{201c}{self}\u{201d}, showing similar")
	}

	/// a text without the difference between small and capital letters, and between an accent written as a sign of
	/// its own, as macos names a folder, and one that is part of its letter, as the keyboard types it
	fn folded(text: &str) -> String {
		// most names are plain, and there can be a hundred thousand of them
		if text.is_ascii() {
			return text.to_ascii_uppercase();
		}
		// some letters have two small forms and some two capital ones, and only both steps together make them one
		let folded = text.to_lowercase().to_uppercase();
		ComposingNormalizerBorrowed::new_nfc().normalize(&folded).into_owned()
	}

	/// whether a text has every word
	pub fn is_in(&self, text: &str) -> bool {
		self.is_empty() || self.is_in_folded(&Self::folded(text))
	}

	fn is_in_folded(&self, text: &str) -> bool {
		self.words.iter().all(|word| text.contains(&word.folded))
	}

	/// whether a text has every word when the longer ones may have a typo
	pub fn is_nearly_in(&self, text: &str) -> bool {
		if !self.forgives() {
			return false;
		}
		let text = Self::folded(text);
		self.words.iter().all(|word| match word.forgives() {
			true => word.is_nearly_in(&text),
			false => text.contains(&word.folded),
		})
	}

	/// the last part of a path, which counts more than its folders
	fn last(name: &str) -> &str {
		name.rsplit_once('/').map_or(name, |(_, last)| last)
	}

	/// how close something is by its name and by what else is said about it, without a look at typos
	fn closeness(&self, name: &str, text: impl FnOnce() -> String) -> Closeness {
		let name = &Self::folded(name)[..];
		let last = Self::last(name);
		let begin_words = |text: &str| {
			self.words.iter().all(|word| {
				let mut places = text.match_indices(&word.folded);
				places.any(|(place, _)| !text[..place].ends_with(char::is_alphanumeric))
			})
		};
		let has_letters = |text: &str| {
			let mut letters = text.chars();
			let mut wanted = self.words.iter().flat_map(|word| word.folded.chars());
			wanted.all(|wanted| letters.any(|letter| letter == wanted))
		};
		match () {
			_ if self.whole == last || self.whole == name => Closeness::Whole,
			_ if begin_words(last) => Closeness::Beginnings,
			_ if self.is_in_folded(last) => Closeness::Part,
			_ if begin_words(name) => Closeness::PathBeginnings,
			_ if self.is_in_folded(name) => Closeness::PathPart,
			_ if self.is_in(&text()) => Closeness::Text,
			_ if has_letters(last) => Closeness::Letters,
			_ if has_letters(name) => Closeness::PathLetters,
			_ => Closeness::Far,
		}
	}

	/// the places of the names that fit, the closest one first, and of two alike the one that came first
	pub fn closest<'names>(&self, names: impl Iterator<Item = &'names str> + Clone) -> Vec<usize> {
		self.sorted(names, |_| 0)
	}

	/// the places of the files that fit, the closest one first, and of two alike the shorter one is meant
	pub fn closest_files<'names>(&self, names: impl Iterator<Item = &'names str> + Clone) -> Vec<usize> {
		self.sorted(names, str::len)
	}

	fn sorted<'names>(&self, names: impl Iterator<Item = &'names str> + Clone, weigh: fn(&str) -> usize) -> Vec<usize> {
		if self.is_empty() {
			return (0..names.count()).collect();
		}
		let sorted = |closeness: &dyn Fn(&str) -> Closeness| {
			let names = names.clone().enumerate();
			let found = names.map(|(place, name)| (closeness(name), weigh(name), place));
			let mut found = found.filter(|(closeness, ..)| *closeness != Closeness::Far).collect::<Vec<_>>();
			found.sort_unstable();
			let places = found.into_iter().map(|(_, _, place)| place);
			places.collect::<Vec<_>>()
		};
		let found = sorted(&|name| self.closeness(name, String::new));
		if !found.is_empty() || !self.forgives() {
			return found;
		}
		sorted(&|name| match self.is_nearly_in(name) {
			true if self.is_nearly_in(Self::last(name)) => Closeness::Letters,
			true => Closeness::PathLetters,
			false => Closeness::Far,
		})
	}

	/// what has every word in its name or in its text, the closest one first, and only where nothing has, what comes
	/// near, with whether it came to that
	pub fn among<'list, Item: Copy>(
		&self,
		items: impl Iterator<Item = Item>,
		name: impl Fn(Item) -> &'list str,
		text: impl Fn(Item) -> String,
	) -> (Vec<Item>, bool) {
		if self.is_empty() {
			return (items.collect(), false);
		}
		let found = items.map(|item| (self.closeness(name(item), || text(item)), item));
		let mut found = found.collect::<Vec<_>>();
		found.sort_by_key(|(closeness, _)| *closeness);
		let exact = found.partition_point(|(closeness, _)| *closeness <= Closeness::Text);
		let is_similar = exact == 0;
		match is_similar {
			true => found.retain(|(closeness, item)| *closeness != Closeness::Far || self.is_nearly_in(&text(*item))),
			false => found.truncate(exact),
		}
		let is_similar = is_similar && !found.is_empty();
		let found = found.into_iter().map(|(_, item)| item);
		(found.collect(), is_similar)
	}

	/// the words as git and jj look for them, and whether they are patterns: they are as they were typed where each one
	/// has only one spelling, none may have a typo and git would not misread it, and a pattern never sees a sign of a
	/// word as anything but itself
	pub fn texts(&self, forgives: bool) -> (Vec<String>, bool) {
		let is_plain = self.words.iter().all(|word| {
			let [composed, decomposed] = word.spellings();
			// git takes two dashes for the end of its options, and quotes a plain text up to a `\E` in it
			composed == decomposed && word.typed != "--" && !word.typed.contains("\\E")
		});
		match self.is_secret || is_plain && !forgives {
			true => (self.words().map(String::from).collect(), false),
			false => (self.words.iter().map(|word| word.pattern(forgives)).collect(), true),
		}
	}

	/// the same with the option that tells git how to read them
	pub fn for_git(&self, forgives: bool) -> (&'static str, Vec<String>) {
		let (texts, are_patterns) = self.texts(forgives);
		(if are_patterns { "--perl-regexp" } else { "--fixed-strings" }, texts)
	}

	/// one pattern for a line that has all of the words
	pub fn person_for_git(&self, forgives: bool) -> String {
		let patterns = self.words.iter().map(|word| word.pattern(forgives));
		let ahead = patterns.map(|pattern| format!("(?=.*{pattern})"));
		format!("^{}.", ahead.collect::<String>())
	}
}

#[cfg(test)]
mod tests {
	use {super::Query, crate::sandbox::Random};

	impl Query {
		fn places(&self, names: &[&str]) -> Vec<usize> {
			self.closest(names.iter().copied())
		}
	}

	#[test]
	fn is_in_test_every_word_counts_in_any_order_and_case_and_however_an_accent_is_written() {
		for (typed, text, is_in) in [
			("", "anything", true),
			("parser FIX", "Fix the parser", true),
			("parser gone", "Fix the parser", false),
			// a line feed or two spaces are no part of what is looked for
			("  fix\nparser  ", "Fix the parser", true),
			("\u{dc}BER", "u\u{308}ber cool", true),
			("u\u{308}ber", "\u{dc}BER", true),
			("stra\u{df}e", "STRASSE", true),
			// a sign is that sign
			(".*", "anything", false),
			("a.c", "abc", false),
			// a typo is for the second look only
			("parsre", "Fix the parser", false),
		] {
			assert_eq!(Query::new(typed).is_in(text), is_in, "{typed:?} in {text}");
		}
	}

	#[test]
	fn is_nearly_in_test_one_typo_in_each_longer_word_and_none_in_a_short_one() {
		for (typed, text, is_near) in [
			// wrong, missing, too many, swapped
			("mergr", "fix the merge", true),
			("marge", "fix the merge", true),
			("mege", "fix the merge", true),
			("merrge", "fix the merge", true),
			("mergee", "merge", true),
			("emrge", "merge", true),
			("mrege", "MERGE", true),
			// two in one word, and one in each of two
			("mrgr", "merge", false),
			("mrege brnach", "merge a branch", true),
			("mrege tag", "merge a branch", false),
			// three letters have to be right, also beside a longer word
			("fxi", "fix", false),
			("mrege fxi", "fix the merge", false),
			("mrege fix", "fix the merge", true),
			// letters of several bytes are one letter each
			("\u{fc}bre", "\u{fc}ber", true),
			("uber", "\u{fc}ber", true),
			("wxyz", "", false),
		] {
			assert_eq!(Query::new(typed).is_nearly_in(text), is_near, "{typed} in {text}");
		}
	}

	#[test]
	fn is_nearly_in_test_random_typos_are_all_forgiven_wherever_they_are() {
		let mut random = Random(7);
		for _ in 0..2_000 {
			let mut below = |end: usize| random.next() as usize % end;
			let length = 4 + below(8);
			let (place, way) = (below(length), below(4));
			let mut letters = random.bytes(b"abcd", length + 1).into_iter().map(char::from);
			let other = letters.next().expect("a letter");
			let word = letters.collect::<Vec<_>>();
			let mut typed = word.clone();
			match way {
				0 => typed[place] = other,
				1 if length > 4 => drop(typed.remove(place)),
				2 => typed.insert(place, other),
				_ => typed.swap(place, (place + 1).min(length - 1)),
			}
			let [word, typed] = [word, typed].map(String::from_iter);
			let text = format!("ab {word} ba");
			assert!(Query::new(&typed).is_nearly_in(&text), "{typed} in {text}");
		}
	}

	#[test]
	fn closest_test_letters_with_gaps_fit_a_name_and_a_typo_only_where_nothing_else_does() {
		let names = ["gamma", "gooey", "my-repository", "dir/goo", "\u{dc}bung"];
		for (typed, places) in [
			("", &[0, 1, 2, 3, 4][..]),
			("gm", &[0]),
			("GY", &[1]),
			("yg", &[]),
			// each letter of the name answers for one letter only
			("gyy", &[]),
			("my rep", &[2]),
			("\u{fc}", &[4]),
			("goo", &[3, 1]),
			("dir", &[3]),
			// nothing has these letters in this order
			("goeoy", &[1]),
			("gamam", &[0]),
			("gooo", &[1, 3]),
		] {
			assert_eq!(Query::new(typed).places(&names), places, "{typed}");
		}
	}

	#[test]
	fn closest_test_of_two_alike_the_first_one_is_meant_and_of_two_files_the_shorter_one() {
		let names = ["gooey-site", "goo/other", "gooey"];
		let query = Query::new("goo");
		assert_eq!(query.places(&names), [0, 2, 1]);
		assert_eq!(query.closest_files(names.into_iter()), [2, 0, 1]);
	}

	#[test]
	fn closest_test_what_has_the_words_stands_above_everything_that_is_only_like_them() {
		// in the order that is wanted, where each one is longer than the ones after it wherever it can be, so that
		// neither its length nor its place could bring it up
		let names = [
			// the whole name, whatever folders it is in
			"a/very/long/way/down/to/the/File",
			"file",
			// a whole word, and the beginning of one
			"some-long-words-before-a-file",
			"another folder/files.rs",
			// a part of a word
			"a long profile",
			"profiles",
			// the same in the folders
			"some long file/x",
			"longprofile/x",
			// the letters with others in between, also at the very start and in the shortest name
			"f-i-l-e",
			"fixle",
			"fi/le",
		];
		let query = Query::new("file");
		let mut random = Random(5);
		for _ in 0..200 {
			let mut mixed = names.to_vec();
			for place in (1..mixed.len()).rev() {
				mixed.swap(place, random.next() as usize % (place + 1));
			}
			let tier = |name: &str| match names.iter().position(|other| *other == name) {
				Some(0 | 1) => 0,
				Some(2 | 3) => 1,
				Some(4 | 5) => 2,
				Some(6) => 3,
				Some(7) => 4,
				Some(8 | 9) => 5,
				_ => 6,
			};
			for found in [query.places(&mixed), query.closest_files(mixed.iter().copied())] {
				let tiers = found.iter().map(|place| tier(mixed[*place]));
				let tiers = tiers.collect::<Vec<_>>();
				assert_eq!(tiers, [0, 0, 1, 1, 2, 2, 3, 4, 5, 5, 6], "{mixed:?}");
			}
			// a list with more to say about each one leaves out what is only like the words
			let items = mixed.iter().copied().chain(["said"]);
			let text = |name: &str| match name {
				"said" => String::from("nothing but a file"),
				name => String::from(name),
			};
			let (found, is_similar) = query.among(items, |name| name, text);
			let tiers = found.iter().map(|name| match *name {
				"said" => 5,
				name => tier(name),
			});
			assert_eq!(tiers.collect::<Vec<_>>(), [0, 0, 1, 1, 2, 2, 3, 4, 5]);
			assert!(!is_similar);
		}
	}

	#[test]
	fn closest_test_name_with_all_words_goes_before_one_with_some_of_them_in_a_folder() {
		let names = ["my/site", "my-old-site", "my site", "site my"];
		assert_eq!(Query::new("my site").places(&names), [2, 1, 3, 0]);
	}

	#[test]
	fn closest_test_letters_count_in_their_order_and_in_any_case() {
		for (letters, name, fits) in [
			("", "gooey", true),
			("gy", "gooey", true),
			("GOO", "gooey", true),
			("yg", "gooey", false),
			// each letter of the name answers for one letter only
			("goooo", "gooey", false),
			("my rep", "my-repository", true),
			("\u{fc}", "\u{dc}bung", true),
			("a", "", false),
		] {
			let is_there = !Query::new(letters).places(&[name]).is_empty();
			assert_eq!(is_there, fits, "{letters} in {name}");
		}
	}

	#[test]
	fn among_test_what_only_comes_near_is_left_out_beside_a_real_hit_and_says_so_without_one() {
		let texts = ["merge main", "merger", "marge"];
		let found = |typed: &str| {
			let items = texts.iter().copied();
			Query::new(typed).among(items, |_| "", String::from)
		};
		assert_eq!(found("merge"), (vec!["merge main", "merger"], false));
		assert_eq!(found("main merge"), (vec!["merge main"], false));
		assert_eq!(found("mreger"), (vec!["merger"], true));
		assert_eq!(found("nowhere"), (vec![], false));
	}

	#[test]
	fn new_test_password_is_not_taken_apart_and_nothing_is_guessed_about_it() {
		for typed in ["clone https://me:hunter2 secret@example.com/x", "token: hunter2secret", "password=hunter2secret now"]
		{
			let query = Query::new(typed);
			assert_eq!(query.words().collect::<Vec<_>>(), [typed]);
			assert!(!query.forgives(), "{typed}");
		}
	}
}
