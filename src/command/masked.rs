use {
	super::{ActivityLog, Entry, LogError, Redacted, Span, activity::ShellWord},
	jiff::civil::Date,
	std::sync::Arc,
};

/// the words of a command as every window has them, while the log holds them as they ran
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Shown<'entry> {
	pub command: &'entry str,
	pub folder: &'entry str,
}

/// the same words where something is hidden in them, which few commands need
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Hiding {
	pub command: String,
	pub folder: String,
}

impl Hiding {
	/// nothing where every word may be shown as it is
	/// a word that is a secret by its place alone is counted from the last one, as in `masked`
	pub fn new(command: &str, folder: &str, secret: Option<usize>) -> Option<Self> {
		let shown_command = Self::command(command, secret);
		let shown_folder = Self::folder(folder);
		(shown_command.is_some() || shown_folder.removed).then(|| Self {
			command: shown_command.unwrap_or_else(|| String::from(command)),
			folder: shown_folder.to_string(),
		})
	}

	/// a folder name can hold a token too, as in a clone made from a url with one
	pub fn folder(folder: &str) -> Redacted {
		Redacted::from_arguments(folder.as_bytes())
	}

	/// looks at the words as the program got them, because the quotes of the shell can cut a password in two
	fn command(command: &str, secret: Option<usize>) -> Option<String> {
		let mut written = Vec::new();
		let mut rest = command;
		while let Some(end) = Entry::word(rest) {
			written.push(&rest[..end]);
			rest = &rest[end + 1..];
		}
		written.push(rest);
		let words = written.iter().map(|word| ShellWord::read(word));
		let words = words.collect::<Vec<_>>();
		let settings = written.iter().map_while(|word| Entry::variable(word));
		let (settings, arguments) = words.split_at(settings.count());
		// a setting is looked at by itself, because one with a line feed would read as a record of git's list
		let masked = settings.iter().map(|word| Redacted::from_arguments(word));
		let masked = masked.chain([Self::masked(arguments, secret)]);
		let masked = masked.collect::<Vec<_>>();
		if !masked.iter().any(|masked| masked.removed) {
			return None;
		}
		let parts = masked.iter().flat_map(|masked| masked.bytes.split(|byte| *byte == 0));
		let parts = parts.enumerate();
		let parts = parts.map(|(place, part)| match written.get(place) {
			Some(word) if words[place] == part => String::from(*word),
			Some(word) => {
				let name = Entry::variable(word).unwrap_or_default();
				let value = part.strip_prefix(name.as_bytes()).unwrap_or(part);
				format!("{}{}", &name[..part.len() - value.len()], ShellWord(value))
			}
			None => ShellWord(part).to_string(),
		});
		Some(parts.collect::<Vec<_>>().join(" "))
	}

	/// words with a zero byte between them, without what is secret in them
	/// in a word that is a secret by its place, counted from the last one, the filter may find nothing, and then all
	/// of it goes
	pub fn masked(words: &[Vec<u8>], secret: Option<usize>) -> Redacted {
		let mut words = words.to_vec();
		let place = secret.and_then(|secret| words.len().checked_sub(secret));
		if let Some(word) = place.and_then(|place| words.get_mut(place))
			&& !Redacted::from_arguments(word).removed
		{
			*word = Redacted::MARKER.to_vec();
		}
		let masked = Redacted::from_arguments(&words.join(&0));
		Redacted { removed: masked.removed || secret.is_some(), ..masked }
	}
}

/// a text that a window may show, copy or read aloud
/// the log is looked through for secrets as a whole before any part of it is handed out, because half a password
/// looks like any other word
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Masked(Place);

#[derive(Clone, Debug, PartialEq, Eq)]
enum Place {
	/// what is left of a text with something hidden in it
	Held(Arc<[u8]>),
	/// a text with nothing to hide, of which every part is read when it is wanted
	Logged(Date, Span),
}

impl From<&str> for Masked {
	/// takes words that are masked already, or that the app says itself
	fn from(words: &str) -> Self {
		Self(Place::Held(words.as_bytes().into()))
	}
}

impl Masked {
	pub fn length(&self) -> u64 {
		match &self.0 {
			Place::Held(text) => text.len() as u64,
			Place::Logged(_, span) => span.length(),
		}
	}

	/// a part of the text, cut off at its end
	pub fn piece(&self, log: &ActivityLog, from: u64, length: u64) -> Result<Vec<u8>, LogError> {
		match &self.0 {
			Place::Held(text) => {
				let place = |at: u64| usize::try_from(at).unwrap_or(usize::MAX).min(text.len());
				let range = place(from)..place(from.saturating_add(length));
				Ok(text[range].to_vec())
			}
			Place::Logged(day, span) => log.bytes(*day, span.piece(from, length)),
		}
	}
}

impl ActivityLog {
	/// what was sent to a command or came back from it, the only way out of the log for either
	pub fn masked(&self, day: Date, span: Span) -> Result<Masked, LogError> {
		let masked = Redacted::from_bytes(&self.bytes(day, span)?);
		Ok(Masked(match masked.removed {
			true => Place::Held(masked.bytes.into()),
			false => Place::Logged(day, span),
		}))
	}
}
