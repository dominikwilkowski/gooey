use std::fmt::{self, Display, Formatter};

/// how far a version is on its way, in the order that they come out
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Stage {
	/// a word and a number, as in `beta2`, which stands behind no number for the first one
	Before(String, u64),
	Final,
}

/// a version of the app, as in `1.2.3` or `1.2.3-beta1`
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Version {
	numbers: [u64; 3],
	stage: Stage,
	/// as the release spells it, which only ever holds letters, digits, dots and a dash
	name: String,
}

impl Version {
	/// the version that this app was built as
	pub fn current() -> Option<Self> {
		Self::parse(env!("CARGO_PKG_VERSION"))
	}

	/// reads the tag of a release or a version, and nothing where it is another kind of tag
	pub fn parse(tag: &str) -> Option<Self> {
		let name = tag.strip_prefix('v').unwrap_or(tag);
		let (numbers, stage) = match name.split_once('-') {
			Some((numbers, stage)) => (numbers, Self::stage(stage)?),
			None => (name, Stage::Final),
		};
		let mut numbers = numbers.split('.').map(Self::number);
		let three = [numbers.next()??, numbers.next()??, numbers.next()??];
		numbers.next().is_none().then(|| Self { numbers: three, stage, name: String::from(name) })
	}

	/// `beta2` and `beta.2` are the same, and both come before `beta10`, which as plain text they would not
	fn stage(stage: &str) -> Option<Stage> {
		let word = stage.trim_end_matches(|sign: char| sign.is_ascii_digit());
		let number = &stage[word.len()..];
		let word = word.strip_suffix('.').unwrap_or(word);
		let is_word = !word.is_empty() && word.bytes().all(|sign| sign.is_ascii_alphabetic());
		let number = if number.is_empty() { Some(0) } else { Self::number(number) };
		is_word.then_some(Stage::Before(String::from(word), number?))
	}

	fn number(digits: &str) -> Option<u64> {
		let is_plain = !digits.is_empty() && digits.bytes().all(|digit| digit.is_ascii_digit());
		is_plain.then(|| digits.parse::<u64>().ok())?
	}

	/// whether it is no beta or anything else that comes before the real one
	pub fn is_final(&self) -> bool {
		self.stage == Stage::Final
	}
}

impl Display for Version {
	fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
		formatter.write_str(&self.name)
	}
}

#[cfg(test)]
mod tests {
	use super::Version;

	impl Version {
		pub fn of(name: &str) -> Self {
			Self::parse(name).expect("a version")
		}
	}

	#[test]
	fn parse_test_each_version_comes_after_the_one_before_it() {
		let names =
			["0.9.9", "1.0.0-alpha", "1.0.0-beta1", "v1.0.0-beta.2", "1.0.0-beta10", "1.0.0-rc1", "v1.0.0", "1.0.10"];
		let versions = names.map(Version::of);
		assert!(versions.is_sorted_by(|before, after| before < after), "{versions:?}");
		assert_eq!(versions.map(|version| version.is_final()), [true, false, false, false, false, false, true, true]);
	}

	#[test]
	fn parse_test_other_tags_are_no_versions_and_nothing_strange_gets_into_an_address() {
		for tag in [
			"",
			"v",
			"nightly",
			"1.2",
			"1.2.3.4",
			"1.2.x",
			"vv1.2.3",
			"1..3",
			"+1.2.3",
			"1.2.3 ",
			"1.2.3-",
			"1.2.3-1",
			"1.2.3-beta1-2",
			"1.2.3-beta/../../4",
			"1.2.3-beta\"1",
			"1.2.3-b\u{e9}ta1",
			"1.2.99999999999999999999",
		] {
			assert_eq!(Version::parse(tag), None, "{tag:?}");
		}
	}

	#[test]
	fn current_test_app_knows_its_own_version() {
		let current = Version::current().expect("the version in Cargo.toml is one that an update can follow");
		assert_eq!(current.to_string(), env!("CARGO_PKG_VERSION"));
	}
}
