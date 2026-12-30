use {
	crate::command::{ActivityLog, Entry, LogError, Masked, Span, Standing},
	gpui::{SharedString, Task},
	jiff::civil::Date,
	smol::future,
	std::{
		collections::BTreeMap,
		fmt::{self, Display, Formatter, Write as _},
		ops::Range,
		sync::Arc,
	},
};

/// how long a command took, as short as a column has room for
pub struct Took(pub u64);

impl Display for Took {
	fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
		let seconds = self.0 / 1000;
		match seconds {
			0 => write!(formatter, "{} ms", self.0),
			1..60 => write!(formatter, "{seconds}.{} s", self.0 % 1000 / 100),
			_ => write!(formatter, "{} min {} s", seconds / 60, seconds % 60),
		}
	}
}

/// one thing that the window shows of a command once it is opened, with what can be endless at the end, so that
/// everything else is in sight before it
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Part {
	Command,
	Folder,
	Result,
	Input,
	Errors,
	Output,
}

impl Part {
	pub const ALL: [Self; 6] = [Self::Command, Self::Folder, Self::Result, Self::Input, Self::Errors, Self::Output];

	/// where the text of this part is, and nothing where nobody knows it, as for a command that has not ended
	pub fn source(self, entry: &Entry) -> Option<Source> {
		let held = |text: String| Some(Source::Held(text.into()));
		let logged = |span| Some(Source::Logged(entry.day, span));
		match self {
			Self::Command => held(String::from(entry.shown().command)),
			Self::Folder => held(String::from(entry.shown().folder)),
			Self::Result => held(match entry.end {
				Some(end) => format!("{} after {}", entry.standing(), Took(end.milliseconds)),
				None => entry.standing().to_string(),
			}),
			Self::Input => logged(entry.input),
			Self::Errors => logged(entry.end?.errors),
			Self::Output => logged(entry.end?.output),
		}
	}
}

impl Display for Part {
	fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
		formatter.write_str(match self {
			Self::Command => "Command",
			Self::Folder => "Folder",
			Self::Result => "Result",
			Self::Input => "Input",
			Self::Errors => "Errors",
			Self::Output => "Output",
		})
	}
}

/// where the bytes of a text are, of which nothing can be read before it is masked
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Source {
	/// words that have nothing secret in them anymore
	Held(Arc<str>),
	Logged(Date, Span),
}

impl Source {
	pub fn length(&self) -> u64 {
		match self {
			Self::Held(text) => text.len() as u64,
			Self::Logged(_, span) => span.length(),
		}
	}

	/// the text as it may be seen, which takes a look at all of it
	pub fn masked(&self, log: &ActivityLog) -> Result<Masked, LogError> {
		match self {
			Self::Held(text) => Ok(Masked::from(&text[..])),
			Self::Logged(day, span) => log.masked(*day, *span),
		}
	}
}

/// one line as the window draws it, which is a whole line of the text or as much of a long one as fits
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Line {
	/// where its bytes are in the text, together with the sign that ends it
	pub range: Range<u64>,
	pub shown: SharedString,
}

impl Line {
	/// a part of a text for the clipboard, with its tabs and line ends as they are, while a byte that is no text goes
	/// in by its number
	pub fn copied(text: &Masked, log: &ActivityLog, range: Range<u64>) -> Result<String, LogError> {
		let bytes = text.piece(log, range.start, range.end - range.start)?;
		Ok(match String::from_utf8(bytes) {
			Ok(text) => text,
			Err(error) => {
				let mut text = String::new();
				for chunk in error.as_bytes().utf8_chunks() {
					text.push_str(chunk.valid());
					Self::push_bytes(chunk.invalid(), &mut text);
				}
				text
			}
		})
	}

	const TAB: &'static str = "    ";
	/// how many columns a byte that is no text takes, as in `\xE9`
	const BYTE: usize = 4;
	/// how many columns the widest way to draw one sign takes, as in `\u{202e}`, which every line has room for
	const WIDEST: usize = 8;

	/// how many bytes the first line of a text takes, which is never none and never more than the columns and the
	/// sign that ends it
	/// a zero byte ends a line too, because that is how git ends a name or a field for a program
	fn length(text: &[u8], columns: usize) -> usize {
		let mut room = columns.max(Self::WIDEST);
		// a sign that is cut off at the end of this is past the last column
		let text = &text[..text.len().min(room + Self::WIDEST)];
		let mut length = 0;
		for chunk in text.utf8_chunks() {
			for character in chunk.valid().chars() {
				let Some(left) = room.checked_sub(Self::width(character)) else {
					return length;
				};
				room = left;
				length += character.len_utf8();
				if matches!(character, '\n' | '\0') {
					return length;
				}
			}
			for _ in chunk.invalid() {
				let Some(left) = room.checked_sub(Self::BYTE) else {
					return length;
				};
				room = left;
				length += 1;
			}
		}
		length
	}

	/// whether a sign has no look of its own, or turns the text around it, so that something else is read than what
	/// ran
	fn is_hidden(character: char) -> bool {
		character.is_control()
			|| matches!(
				character,
				'\u{ad}'
					| '\u{61c}' | '\u{200b}'..='\u{200f}'
					| '\u{2028}'..='\u{202e}'
					| '\u{2060}'..='\u{206f}'
					| '\u{feff}'
			)
	}

	/// how many columns a sign takes at most
	/// a sign outside of ascii counts as many as it has bytes, which no letter of any script is wider than
	fn width(character: char) -> usize {
		match character {
			'\n' => 0,
			'\t' => Self::TAB.len(),
			_ if character.is_ascii_control() => 2,
			_ if Self::is_hidden(character) => character.escape_unicode().len(),
			_ => character.len_utf8(),
		}
	}

	/// a text the way it is drawn, where every byte can be told: a sign that has no look of its own is drawn as the
	/// picture that unicode has for it or by its number, and so is a byte that is no text
	/// only the line end at the very end is left out, because the line says it itself
	pub fn drawn(text: &[u8]) -> SharedString {
		let mut drawn = String::with_capacity(text.len());
		for chunk in text.strip_suffix(b"\n").unwrap_or(text).utf8_chunks() {
			for character in chunk.valid().chars() {
				match character {
					'\t' => drawn.push_str(Self::TAB),
					'\x7F' => drawn.push('\u{2421}'),
					_ if character.is_ascii_control() => drawn.extend(char::from_u32(0x2400 + u32::from(character))),
					_ if Self::is_hidden(character) => drawn.extend(character.escape_unicode()),
					_ => drawn.push(character),
				}
			}
			Self::push_bytes(chunk.invalid(), &mut drawn);
		}
		drawn.into()
	}

	fn push_bytes(bytes: &[u8], text: &mut String) {
		for byte in bytes {
			// writing to a string never fails
			write!(text, r"\x{byte:02X}").ok();
		}
	}
}

/// a stretch of a text that is read and forgotten as a whole, so that of a huge text only the lines around the ones
/// in sight are in memory, and for every other one no more than where it is
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Chunk {
	at: u64,
	length: u64,
	pub lines: usize,
}

impl Chunk {
	const LINES: usize = 256;
	/// how much of a text is in memory while its lines are counted
	const PIECE: u64 = 4 * 1024 * 1024;
	/// a line is never longer than this, so that a piece always holds a chunk
	pub const MOST_COLUMNS: usize = 2000;

	fn begin(at: u64) -> Self {
		Self { at, length: 0, lines: 0 }
	}

	pub fn end(self) -> u64 {
		self.at + self.length
	}

	pub fn holds(self, byte: u64) -> bool {
		(self.at..self.end()).contains(&byte)
	}

	/// counts the lines of the next piece of a text, from the end of the last chunk that is known
	/// every chunk has the same number of lines but the last one of the text
	pub fn next(source: &Masked, log: &ActivityLog, from: u64, columns: usize) -> Result<Vec<Self>, LogError> {
		let bytes = source.piece(log, from, Self::PIECE)?;
		let is_last = from + bytes.len() as u64 >= source.length();
		let mut chunks = Vec::new();
		let mut chunk = Self::begin(from);
		let mut rest = &bytes[..];
		// what is left of a piece can hold half a line, and the next piece begins with that one again
		while !rest.is_empty() && (is_last || rest.len() > columns + Line::WIDEST) {
			let length = Line::length(rest, columns);
			chunk.length += length as u64;
			chunk.lines += 1;
			rest = &rest[length..];
			if chunk.lines == Self::LINES {
				chunks.push(chunk);
				chunk = Self::begin(chunk.end());
			}
		}
		if is_last && chunk.lines > 0 {
			chunks.push(chunk);
		}
		Ok(chunks)
	}

	/// counts on from the chunks that are known until a byte is among them, together with the chunk after it, so that
	/// a list of them is long enough to be scrolled there
	pub async fn count_to(
		byte: u64,
		mut chunks: Vec<Self>,
		source: &Masked,
		log: &ActivityLog,
		columns: usize,
	) -> Result<Counted, LogError> {
		loop {
			let place = chunks.partition_point(|chunk| chunk.end() <= byte);
			let end = chunks.last().map_or(0, |chunk| chunk.end());
			if let Some(chunk) = chunks.get(place)
				&& (place + 1 < chunks.len() || end == source.length())
			{
				let lines = chunk.read(source, log, columns)?;
				return Ok(Counted { chunks, columns, place, lines });
			}
			// another width can take the place of this one between two pieces
			future::yield_now().await;
			chunks.extend(Self::next(source, log, end, columns)?);
		}
	}

	pub fn read(self, source: &Masked, log: &ActivityLog, columns: usize) -> Result<Arc<[Line]>, LogError> {
		let bytes = source.piece(log, self.at, self.length)?;
		let mut lines = Vec::with_capacity(self.lines);
		let (mut at, mut rest) = (self.at, &bytes[..]);
		while !rest.is_empty() {
			let (line, left) = rest.split_at(Line::length(rest, columns));
			let end = at + line.len() as u64;
			lines.push(Line { range: at..end, shown: Line::drawn(line) });
			(at, rest) = (end, left);
		}
		Ok(lines.into())
	}
}

/// the chunks of a text up to some place, with the lines there
pub struct Counted {
	pub chunks: Vec<Chunk>,
	pub columns: usize,
	pub place: usize,
	pub lines: Arc<[Line]>,
}

/// the lines of a chunk that is in sight or was a moment ago
pub enum Lines {
	/// they come once the task is done, which goes with the chunk when it leaves the sight before that
	Reading {
		_task: Task<()>,
	},
	Read(Arc<[Line]>),
}

/// one part of an open command, with as much of its text as is known
pub struct Text {
	pub source: Option<Source>,
	/// the text as it is drawn, once all of it was looked through
	pub masked: Option<Masked>,
	pub chunks: Vec<Chunk>,
	/// the width that the chunks were counted for
	pub columns: usize,
	/// the width that they were last asked to be counted for, and none before that
	pub asked: Option<usize>,
	pub lines: BTreeMap<usize, Lines>,
	pub failure: Option<LogError>,
	/// the lines are counted for as long as this is there
	pub counting: Option<Task<()>>,
}

impl Text {
	/// how many chunks to both sides of the one that is read stay in memory
	const NEAR: usize = 4;

	pub fn new(source: Option<Source>) -> Self {
		Self {
			source,
			masked: None,
			chunks: Vec::new(),
			columns: 0,
			asked: None,
			lines: BTreeMap::new(),
			failure: None,
			counting: None,
		}
	}

	/// whether it has no line to show
	pub fn is_note(&self) -> bool {
		self.failure.is_some() || self.chunks.is_empty()
	}

	/// what stands in the place of a text that has no line to show
	pub fn note(&self, standing: Standing) -> String {
		match (&self.failure, &self.source) {
			(Some(error), _) => error.to_string(),
			(None, None) if standing == Standing::Running => String::from("The command is still running"),
			(None, None) => String::from("Unknown. The command's end wasn't logged"),
			(None, Some(source)) if source.length() == 0 => String::from("Nothing"),
			(None, Some(_)) => String::from("Loading\u{2026}"),
		}
	}

	/// where a line of a chunk begins, or the chunk as long as its lines are not read
	pub fn byte(&self, place: usize, line: usize) -> Option<u64> {
		match self.lines.get(&place) {
			Some(Lines::Read(lines)) => {
				let line = lines.get(line).or(lines.last())?;
				Some(line.range.start)
			}
			_ => self.chunks.get(place).map(|chunk| chunk.at),
		}
	}

	/// puts the chunks for another width in the place of the ones there are
	pub fn recount(&mut self, counted: Counted) {
		(self.chunks, self.columns) = (counted.chunks, counted.columns);
		self.lines = BTreeMap::from([(counted.place, Lines::Read(counted.lines))]);
	}

	/// notes that a chunk is being read, and forgets the ones that are far from it
	pub fn reading(&mut self, chunk: usize, task: Task<()>) {
		self.lines.retain(|other, _| other.abs_diff(chunk) <= Self::NEAR);
		self.lines.insert(chunk, Lines::Reading { _task: task });
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{Chunk, Line, Part, Text, Took},
		crate::{
			command::{Effect, Invocation, LogError, Masked, Runner, Standing},
			sandbox::{Random, Sandbox},
		},
		std::{fs, io::ErrorKind, ops::Range},
	};

	impl Sandbox {
		/// a command that printed these bytes, as the log holds them
		fn printed(&self, output: &[u8]) -> Masked {
			let log = self.runner().log();
			let show = Invocation::git(Effect::Reads, self.root(), &["show"]);
			let started = log.started(&show).expect("start written");
			log.finished(started, Some(0), output, b"").expect("end written");
			let entry = self.entries().pop().expect("an entry");
			let source = Part::Output.source(&entry).expect("a text");
			source.masked(log).expect("readable")
		}
	}

	impl Masked {
		/// every chunk of the text, counted piece by piece as the window does it
		fn chunks(&self, runner: &Runner, columns: usize) -> Vec<Chunk> {
			let mut chunks = Vec::<Chunk>::new();
			while chunks.last().map_or(0, |chunk| chunk.end()) < self.length() {
				let from = chunks.last().map_or(0, |chunk| chunk.end());
				let next = Chunk::next(self, runner.log(), from, columns).expect("readable");
				assert!(!next.is_empty(), "no end in sight at {from}");
				chunks.extend(next);
			}
			chunks
		}

		fn lines(&self, runner: &Runner, columns: usize) -> Vec<Line> {
			let mut lines = Vec::new();
			for chunk in self.chunks(runner, columns) {
				let read = chunk.read(self, runner.log(), columns).expect("readable");
				assert_eq!(read.len(), chunk.lines, "a chunk is as tall as was said");
				lines.extend(read.iter().cloned());
			}
			lines
		}
	}

	impl Line {
		fn shown(lines: &[Self]) -> Vec<&str> {
			lines.iter().map(|line| line.shown.as_ref()).collect()
		}
	}

	#[test]
	fn next_test_no_byte_of_any_text_is_left_out_or_shown_twice() {
		let sandbox = Sandbox::with_program("true");
		let runner = sandbox.runner();
		let mut random = Random(0x9E37_79B9);
		let alphabet = "abc \t\r\n\0\u{1b}\u{7f}\u{85}\u{200d}\u{202e}é漢🦀".as_bytes();
		for round in 0..60 {
			let length = random.next() as usize % 3000;
			let alphabet = [alphabet, b"\xFF\xC3\xF0"].concat();
			let bytes = random.bytes(&alphabet, length);
			let columns = Line::WIDEST + random.next() as usize % 60;
			let source = sandbox.printed(&bytes);
			assert_eq!(source.length(), length as u64);
			let chunks = source.chunks(runner, columns);
			let (last, whole) = chunks.split_last().map_or((None, &[][..]), |(last, whole)| (Some(last), whole));
			assert!(whole.iter().all(|chunk| chunk.lines == Chunk::LINES));
			assert!(last.is_none_or(|chunk| (1..=Chunk::LINES).contains(&chunk.lines)));
			let lines = source.lines(runner, columns);
			let mut end = 0;
			for line in &lines {
				assert_eq!(line.range.start, end, "round {round}");
				end = line.range.end;
				assert!(line.shown.chars().count() <= columns, "round {round}: {line:?}");
				let range = line.range.start as usize..line.range.end as usize;
				assert_eq!(line.shown, Line::drawn(&bytes[range.clone()]));
				// a line that goes on ends nowhere inside
				let inside = &bytes[range.start..range.end - 1];
				assert!(!inside.iter().any(|byte| matches!(byte, b'\n' | 0)));
			}
			assert_eq!(end, length as u64);
		}
	}

	#[test]
	fn next_test_text_longer_than_a_piece_has_the_same_lines_as_in_one_go() {
		let sandbox = Sandbox::with_program("true");
		// lines of every length up to one that alone is longer than a piece
		let mut text = String::new();
		for number in 0..90_000 {
			text.push_str(&format!("{number} é{}\n", "x".repeat(number % 90)));
		}
		text.push_str(&"y".repeat(Chunk::PIECE as usize + 1234));
		assert!(text.len() as u64 > 2 * Chunk::PIECE);
		let source = sandbox.printed(text.as_bytes());
		let lines = source.lines(sandbox.runner(), 100);
		let shown = Line::shown(&lines);
		let short = text.lines().take(90_000).collect::<Vec<_>>();
		assert!(shown[..90_000] == short[..]);
		let long = &shown[90_000..];
		assert!(long[..long.len() - 1].iter().all(|line| line.len() == 100));
		assert_eq!(long.concat().len(), Chunk::PIECE as usize + 1234);
	}

	#[test]
	fn next_test_text_that_is_gone_is_an_error_and_no_empty_text() {
		let sandbox = Sandbox::with_program("true");
		let source = sandbox.printed(b"gone in a moment");
		let day = sandbox.entries()[0].day;
		let data = sandbox.root().join(format!("log/{day}.data"));
		let log = sandbox.runner().log();
		let chunk = Chunk::next(&source, log, 0, 80).expect("readable")[0];
		fs::remove_file(data).expect("removed");
		let gone = LogError::Read(ErrorKind::NotFound);
		assert_eq!(Chunk::next(&source, log, 0, 80), Err(gone));
		assert_eq!(chunk.read(&source, log, 80), Err(gone));
		assert_eq!(Line::copied(&source, log, 0..4), Err(gone));
	}

	#[test]
	fn drawn_test_every_byte_can_be_told_from_the_others() {
		let cases: [(&[u8], &str); 13] = [
			(b"plain text\n", "plain text"),
			(b"windows\r\n", "windows\u{240d}"),
			(b"name\0", "name\u{2400}"),
			(b"a\tb", "a    b"),
			(b"\x1b[31mred", "\u{241b}[31mred"),
			(b"caf\xE9\xFF", r"caf\xE9\xFF"),
			("größe 漢字 🦀".as_bytes(), "größe 漢字 🦀"),
			(b"\x7f\x01", "\u{2421}\u{2401}"),
			("\u{85}".as_bytes(), r"\u{85}"),
			// without its number this reads as a branch named evil/main
			("\u{202e}niam/live".as_bytes(), r"\u{202e}niam/live"),
			("ma\u{200b}in".as_bytes(), r"ma\u{200b}in"),
			("\u{2066}a\u{2069}".as_bytes(), r"\u{2066}a\u{2069}"),
			("u\u{308}ber \u{feff}".as_bytes(), "u\u{308}ber \\u{feff}"),
		];
		for (bytes, shown) in cases {
			assert_eq!(Line::drawn(bytes), shown, "{bytes:?}");
		}
		// a command holds a line end in the middle, which one row has to show
		assert_eq!(Line::drawn(b"one\ntwo\n"), "one\u{240a}two");
	}

	#[test]
	fn length_test_line_ends_belong_to_the_line_they_end() {
		let sandbox = Sandbox::with_program("true");
		let shown = |text: &[u8]| {
			let source = sandbox.printed(text);
			let lines = source.lines(sandbox.runner(), 8);
			let shown = Line::shown(&lines).into_iter().map(String::from);
			shown.collect::<Vec<_>>()
		};
		assert_eq!(shown(b"12345678\n9"), ["12345678", "9"]);
		assert_eq!(shown(b"123456789\n"), ["12345678", "9"]);
		assert_eq!(shown(b"\n\na"), ["", "", "a"]);
		// no empty line comes after the last line end, and none is made up for a text without one
		assert_eq!(shown(b"a\n"), ["a"]);
		assert_eq!(shown(b"a"), ["a"]);
		assert_eq!(shown(b""), [""; 0]);
		assert_eq!(shown(b"one\0two\0"), ["one\u{2400}", "two\u{2400}"]);
	}

	#[test]
	fn copied_test_text_is_copied_as_it_is_and_a_byte_that_is_none_by_its_number() {
		let sandbox = Sandbox::with_program("true");
		let copied = |text: &[u8], range: Range<u64>| {
			let source = sandbox.printed(text);
			Line::copied(&source, sandbox.runner().log(), range).expect("readable")
		};
		assert_eq!(copied(b"a\tb\r\nc\n", 0..7), "a\tb\r\nc\n");
		assert_eq!(copied(b"a\tb\r\nc\n", 2..5), "b\r\n");
		assert_eq!(copied(b"caf\xE9 au lait", 0..12), r"caf\xE9 au lait");
		let held = Masked::from("git show");
		let log = sandbox.runner().log();
		assert_eq!(Line::copied(&held, log, 4..8).as_deref(), Ok("show"));
	}

	#[test]
	fn source_test_command_that_has_not_ended_says_so_and_one_without_output_says_nothing() {
		let sandbox = Sandbox::with_program("true");
		let log = sandbox.runner().log();
		let commit = Invocation::git(Effect::Writes, sandbox.root(), &["commit"]);
		let started = log.started(&commit.input(b"words".to_vec())).expect("written");
		let note = |part: Part| {
			let entry = sandbox.entries().pop().expect("an entry");
			Text::new(part.source(&entry)).note(entry.standing())
		};
		let entry = sandbox.entries().pop().expect("an entry");
		assert_eq!(entry.standing(), Standing::Running);
		assert_eq!(note(Part::Output), "The command is still running");
		assert_eq!(note(Part::Input), "Loading\u{2026}");
		drop(started);
		assert_eq!(note(Part::Errors), "Unknown. The command's end wasn't logged");
		let result = |part: Part| {
			let entry = sandbox.entries().pop().expect("an entry");
			let source = part.source(&entry).expect("a text");
			let text = source.masked(log).expect("readable");
			Line::copied(&text, log, 0..text.length()).expect("readable")
		};
		assert_eq!(result(Part::Result), "didn't finish");
		assert_eq!(result(Part::Input), "words");
		assert_eq!(result(Part::Command), "git commit");
		assert_eq!(result(Part::Folder), sandbox.root().to_string_lossy());
		sandbox.run(Invocation::git(Effect::Writes, sandbox.root(), &["add"]));
		assert_eq!(note(Part::Output), "Nothing");
		assert!(result(Part::Result).starts_with("exit code 0 after "));
	}

	#[test]
	fn fmt_test_duration_is_short_and_never_longer_than_it_was() {
		let written = [0, 999, 1000, 1990, 59_999, 60_000, 3_725_000];
		let written = written.map(|milliseconds| Took(milliseconds).to_string());
		assert_eq!(written, ["0 ms", "999 ms", "1.0 s", "1.9 s", "59.9 s", "1 min 0 s", "62 min 5 s"]);
	}
}
