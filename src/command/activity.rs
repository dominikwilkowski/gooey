use {
	super::{Effect, Invocation, Program, Redacted, Shown, masked::Hiding},
	crate::query::Query,
	jiff::{ToSpan, ZonedDateTime, civil::Date},
	serde::{Deserialize, Deserializer, Serialize},
	serde_json::value::RawValue,
	smol::channel::{self, Receiver, Sender},
	std::{
		cmp::Reverse,
		collections::{BTreeSet, HashMap},
		ffi::OsStr,
		fmt::{self, Debug, Display, Formatter, Write as _},
		fs::{self, DirBuilder, File, OpenOptions, Permissions},
		io::{self, BufRead, BufReader, BufWriter, ErrorKind, Read, Seek, SeekFrom, Write},
		ops::Range,
		os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
		path::{Path, PathBuf},
		sync::{
			Arc, Mutex, MutexGuard, OnceLock,
			atomic::{AtomicU64, Ordering},
		},
		time::Instant,
	},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LogError {
	Write(ErrorKind),
	Read(ErrorKind),
}

impl Display for LogError {
	fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
		match self {
			Self::Write(kind) => write!(formatter, "Couldn't write the activity log: {kind}"),
			Self::Read(kind) => write!(formatter, "Couldn't read the activity log: {kind}"),
		}
	}
}

impl std::error::Error for LogError {}

/// where one piece of a command's input or output sits in a day's data file
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Span {
	offset: u64,
	length: u64,
	/// the number that the disk has for that file, because a day that is cut gets another file, where the same place
	/// belongs to another command
	#[serde(skip)]
	file: u64,
}

impl Span {
	pub fn length(self) -> u64 {
		self.length
	}

	/// a part of the span, cut off at its end, so that a huge output never has to be in memory at once
	pub fn piece(self, from: u64, length: u64) -> Self {
		let from = from.min(self.length);
		Self { offset: self.offset.saturating_add(from), length: length.min(self.length - from), ..self }
	}
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Record {
	Started(Entry),
	Finished { id: u64, removed: bool, end: End },
}

impl Record {
	/// the line of an index that holds it
	fn line(&self) -> Result<Vec<u8>, LogError> {
		// the newline comes first, so a line torn by a crash can't swallow the record after it
		let mut line = vec![b'\n'];
		serde_json::to_writer(&mut line, self).map_err(|error| LogError::Write(io::Error::from(error).kind()))?;
		Ok(line)
	}
}

/// one command as the activity window lists it
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
	pub id: u64,
	#[serde(skip)]
	pub day: Date,
	/// milliseconds since 1970
	pub at: i64,
	/// the folder and the command as they ran, also with a password in them, so no window may have either from here
	/// but from `shown`
	pub folder: String,
	pub command: String,
	pub effect: Effect,
	/// whether a password or a token is hidden where the entry is shown, or was taken out of an old one
	pub removed: bool,
	/// whether the log has all of it as it was, which it has not where a build before 2026-12-29 took something out
	#[serde(default)]
	pub is_whole: bool,
	/// which word of the command is a secret although nothing in it says so, counted from the last one
	#[serde(default, skip_serializing_if = "Option::is_none")]
	secret: Option<usize>,
	pub arguments: Span,
	pub input: Span,
	/// missing when the app crashed or the command was cancelled before it ended
	#[serde(skip)]
	pub end: Option<End>,
	/// whether this app was still waiting for the command when the entry was read
	#[serde(skip)]
	running: bool,
	/// made when the entry comes into sight, because a day can have more commands than could be looked through
	#[serde(skip)]
	hiding: OnceLock<Option<Hiding>>,
}

impl Entry {
	pub fn standing(&self) -> Standing {
		match self.end {
			Some(End { exit: Some(code), .. }) => Standing::Exited(code),
			Some(End { exit: None, .. }) => Standing::Stopped,
			None if self.running => Standing::Running,
			None => Standing::Unfinished,
		}
	}

	/// the command and its folder without a password or a token in them, for every window and for the clipboard
	pub fn shown(&self) -> Shown<'_> {
		let (command, folder) = match self.hiding() {
			Some(hiding) => (&hiding.command, &hiding.folder),
			None => (&self.command, &self.folder),
		};
		Shown { command, folder }
	}

	fn hiding(&self) -> Option<&Hiding> {
		self.hiding.get_or_init(|| Hiding::new(&self.command, &self.folder, self.secret)).as_ref()
	}

	/// the folder as it is shown, for whoever needs that of every command of a long day
	pub fn shown_folder(folder: &str) -> String {
		Hiding::folder(folder).to_string()
	}

	/// the command for a shell that is in another folder
	pub fn with_folder(&self) -> String {
		let shown = self.shown();
		format!("cd {} && {}", ShellWord(shown.folder.as_bytes()), shown.command)
	}

	/// the command from the name of its program on, without the settings of this one command that stand before it
	pub fn without_settings(&self) -> &str {
		let mut rest = self.shown().command;
		while let Some(end) = Self::word(rest)
			&& Self::variable(&rest[..end]).is_some()
		{
			rest = &rest[end + 1..];
		}
		rest
	}

	/// the name of the variable that a word sets, with its equals sign
	pub(super) fn variable(word: &str) -> Option<&str> {
		let (name, _) = word.split_once('=')?;
		let mut signs = name.chars();
		let is_name = signs.all(|sign| sign.is_ascii_uppercase() || sign.is_ascii_digit() || sign == '_');
		is_name.then(|| &word[..=name.len()])
	}

	/// how long the first word of a command is, which ends at a space that no quote is around, and nothing for the
	/// last word
	pub(super) fn word(command: &str) -> Option<usize> {
		let (mut is_quoted, mut is_escaped) = (false, false);
		command.find(|sign| {
			let was_escaped = is_escaped;
			is_escaped = !is_quoted && !was_escaped && sign == '\\';
			is_quoted ^= !was_escaped && sign == '\'';
			!is_quoted && !was_escaped && sign == ' '
		})
	}
}

/// what became of a command, in the words of the activity window
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Standing {
	Running,
	Unfinished,
	/// a signal killed the command or it could not be started
	Stopped,
	Exited(i32),
}

impl Standing {
	/// whether the window shows it in red, which goes by the code alone, as only the command knows what it meant
	pub fn is_red(self) -> bool {
		matches!(self, Self::Exited(code) if code != 0)
	}
}

impl Display for Standing {
	fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
		match self {
			Self::Running => formatter.write_str("running"),
			Self::Unfinished => formatter.write_str("didn't finish"),
			Self::Stopped => formatter.write_str("stopped or not started"),
			// a code other than zero is often an answer and no failure, as when a setting is not there
			Self::Exited(code) => write!(formatter, "exit code {code}"),
		}
	}
}

/// which commands the activity window lists, while all of them stay in the log
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Filter {
	search: Query,
	/// whether what only comes near the search is listed
	forgives: bool,
	folder: Option<String>,
	hides_reads: bool,
}

impl Filter {
	/// the repository is the folder its commands ran in, which is compared the way it is shown, because that is how it
	/// is picked from a menu and how an old log holds it
	pub fn new(search: &str, repository: Option<&Path>, hides_reads: bool) -> Self {
		Self {
			search: Query::new(search),
			forgives: false,
			folder: repository.map(|path| Entry::shown_folder(&path.to_string_lossy())),
			hides_reads,
		}
	}

	/// the filter for a log in which nothing has the words, and nothing where that could not list more
	pub fn forgiving(&self) -> Option<Self> {
		self.search.forgives().then(|| Self { forgives: true, ..self.clone() })
	}

	/// looks at what is shown, or a search could be used to guess a password letter by letter
	pub fn shows(&self, entry: &Entry) -> bool {
		let is_found = || {
			let Shown { command, folder } = entry.shown();
			// an apostrophe is quoted for the shell there, and nobody types it that way
			let plain = command.replace(ShellWord::APOSTROPHE, "'");
			// no word has a line feed in it, so none is found across two of these
			let text = format!("{command}\n{plain}\n{folder}");
			match self.forgives {
				true => self.search.is_nearly_in(&text),
				false => self.search.is_in(&text),
			}
		};
		!(self.hides_reads && entry.effect == Effect::Reads)
			&& self.folder.as_ref().is_none_or(|folder| *folder == Entry::shown_folder(&entry.folder))
			&& (self.search.is_empty() || is_found())
	}
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct End {
	/// missing when a signal killed the command or it could not be started
	pub exit: Option<i32>,
	pub milliseconds: u64,
	pub output: Span,
	pub errors: Span,
}

/// how old the days of the log are at least that go, when i clear them myself or when the log is kept for only so long
/// from the shortest to the longest, which the longer of two goes by
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Age {
	Month,
	Quarter,
	Year,
}

impl Age {
	pub const ALL: [Self; 3] = [Self::Month, Self::Quarter, Self::Year];

	/// the first day that stays
	pub fn before(self, today: Date) -> Date {
		today.saturating_sub(match self {
			Self::Month => 30.days(),
			Self::Quarter => 90.days(),
			Self::Year => 1.year(),
		})
	}

	/// for how long the settings say that the log is kept, which is forever where they say nothing or something
	/// that this app does not know, because a shorter length than i chose clears what i wanted to keep
	pub fn read<'file, From: Deserializer<'file>>(file: From) -> Result<Option<Self>, From::Error> {
		// taken as it is written, because a number that is too large for any number can't even be read as one
		let written = Box::<RawValue>::deserialize(file)?;
		Ok(serde_json::from_str(written.get()).ok())
	}
}

impl Display for Age {
	/// the age as it stands in a sentence, and with `#` as the choice in a menu
	fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
		let (in_a_sentence, in_a_menu) = match self {
			Self::Month => ("30 days", "30 Days"),
			Self::Quarter => ("90 days", "90 Days"),
			Self::Year => ("a year", "1 Year"),
		};
		formatter.write_str(match formatter.alternate() {
			true => in_a_menu,
			false => in_a_sentence,
		})
	}
}

/// what stays of a day once everything older than a command is cleared
#[derive(Debug, Default)]
struct Cut {
	/// the lines of the new index
	index: Vec<u8>,
	/// where the bytes of the new data file lie in the old one, in the order that they get
	pieces: Vec<Span>,
	/// how long the new data file is
	length: u64,
	/// how many commands go
	gone: usize,
	/// how many older commands stay, because they may still run
	staying: usize,
}

impl Cut {
	/// takes the commands of a day newest first, as they are listed, and the command up to which it is cleared, or
	/// none for a day before that command, where every command is older, and fails if the command is not among them
	/// an older command without an end stays while this app waits for it, as its end is yet to be written
	/// on the day of the command it also stays when this app never started it, because a second running app may
	/// wait for it, which nobody can tell from a command that a crash cut off
	fn new(entries: &[Entry], until: Option<u64>, mine: &Range<u64>) -> Result<Self, LogError> {
		let newer = match until {
			Some(id) => {
				let place = entries.iter().position(|entry| entry.id == id);
				place.ok_or(LogError::Read(ErrorKind::NotFound))? + 1
			}
			None => 0,
		};
		let mut cut = Self::default();
		// the oldest first, as they were written, so that two commands of one instant keep their order
		for (listed, entry) in entries.iter().enumerate().rev() {
			if listed >= newer {
				let may_run = entry.running || (until.is_some() && !mine.contains(&entry.id));
				if entry.end.is_some() || !may_run {
					cut.gone += 1;
					continue;
				}
				cut.staying += 1;
			}
			let started =
				Record::Started(Entry { arguments: cut.keep(entry.arguments), input: cut.keep(entry.input), ..entry.clone() });
			cut.index.extend(started.line()?);
			if let Some(end) = entry.end {
				let finished = Record::Finished {
					id: entry.id,
					removed: entry.removed,
					end: End { output: cut.keep(end.output), errors: cut.keep(end.errors), ..end },
				};
				cut.index.extend(finished.line()?);
			}
		}
		Ok(cut)
	}

	/// where a piece of the old data file lies in the new one
	fn keep(&mut self, piece: Span) -> Span {
		let kept = Span { offset: self.length, length: piece.length, ..Span::default() };
		// an index that was damaged can name more bytes than any file holds
		self.length = self.length.saturating_add(piece.length);
		self.pieces.push(piece);
		kept
	}
}

/// the two files of one day, open to be appended to
#[derive(Debug)]
struct Files {
	day: Date,
	data: File,
	index: File,
}

/// says for how long the log is kept, where no age is forever
struct Keeping(Box<dyn Fn() -> Option<Age> + Send>);

impl Debug for Keeping {
	fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
		formatter.write_str("Keeping")
	}
}

/// what only one may have at a time: whoever appends, clears, or asks which commands still run
#[derive(Debug, Default)]
struct Writing {
	/// the commands this app waits for, each with the day whose files hold its start
	running: BTreeSet<(Date, u64)>,
	/// whom to ask for how long the log is kept, which is forever with nobody to ask
	kept: Option<Keeping>,
	/// the newest day this app wrote to, so that only the first entry of a day looks for days that are too old
	looked: Option<Date>,
	/// the files of the day that was written last, which stay open, because macos writes the last page of a file
	/// to the disk each time the file is closed, some ten kilobytes for a line of a few hundred bytes
	open: Option<Files>,
}

/// proof that the start of a command was written, needed to write its end
#[derive(Debug)]
pub struct Started {
	id: u64,
	day: Date,
	at: Instant,
	writing: Arc<Mutex<Writing>>,
	changed: Sender<()>,
}

impl Drop for Started {
	fn drop(&mut self) {
		// whoever waited for the command is gone, with or without an end in the log
		if let Ok(mut writing) = self.writing.lock() {
			writing.running.remove(&(self.day, self.id));
		}
		self.changed.try_send(()).ok();
	}
}

/// quotes an argument the way a shell needs it, so a copied command can be pasted and run
pub(crate) struct ShellWord<'word>(pub(crate) &'word [u8]);

impl ShellWord<'_> {
	const APOSTROPHE: &str = r"'\''";

	/// the bytes that a shell reads in a word which was written here
	pub(super) fn read(word: &str) -> Vec<u8> {
		let mut bytes = Vec::with_capacity(word.len());
		let (mut rest, mut is_quoted) = (word.as_bytes(), false);
		while let [sign, after @ ..] = rest {
			rest = after;
			match (is_quoted, sign, after) {
				(false, b'$', [b'\'', b'\\', b'x', high, low, b'\'', after @ ..]) => {
					let digit = |sign: &u8| char::from(*sign).to_digit(16).unwrap_or_default();
					bytes.push((digit(high) * 16 + digit(low)) as u8);
					rest = after;
				}
				(false, b'\\', [sign, after @ ..]) => {
					bytes.push(*sign);
					rest = after;
				}
				(_, b'\'', _) => is_quoted = !is_quoted,
				_ => bytes.push(*sign),
			}
		}
		bytes
	}

	/// writes bytes by their numbers, in the middle of a word in quotes
	fn spell(bytes: &[u8], formatter: &mut Formatter<'_>) -> fmt::Result {
		for byte in bytes {
			write!(formatter, r"'$'\x{byte:02X}''")?;
		}
		Ok(())
	}
}

impl Display for ShellWord<'_> {
	fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
		let plain = |character: char| character.is_ascii_alphanumeric() || "_@%+=:,./-".contains(character);
		// zsh reads a word that starts with an equals sign as the path of a program, and so an equals sign after a
		// colon in the value of a setting
		if let Ok(word) = str::from_utf8(self.0)
			&& !word.is_empty()
			&& !word.starts_with('=')
			&& !word.contains(":=")
			&& word.chars().all(plain)
		{
			return formatter.write_str(word);
		}
		formatter.write_char('\'')?;
		for chunk in self.0.utf8_chunks() {
			// a byte that is no text goes in by its number, or the copied command would name another file, and so
			// does a control character, which would act on the terminal that it is pasted into
			for part in chunk.valid().split_inclusive(char::is_control) {
				let text = part.trim_end_matches(char::is_control);
				formatter.write_str(&text.replace('\'', Self::APOSTROPHE))?;
				Self::spell(&part.as_bytes()[text.len()..], formatter)?;
			}
			Self::spell(chunk.invalid(), formatter)?;
		}
		formatter.write_char('\'')
	}
}

/// the audit log on disk: one index file with a line per event and one data file with the raw bytes, per day
#[derive(Debug)]
pub struct ActivityLog {
	pub(super) folder: PathBuf,
	/// the number of the first command of this session, with which the numbers of two running apps stay apart
	first_id: u64,
	next_id: AtomicU64,
	/// offsets into the data file are only right while one writer appends at a time and nobody removes the file, so
	/// this is held for every write and for clearing, and whoever holds it to read knows which commands without an
	/// end still run
	writing: Arc<Mutex<Writing>>,
	/// holds one word at most, that something was written since the last look, so nobody who writes ever waits for
	/// whoever looks
	changes: (Sender<()>, Receiver<()>),
}

impl ActivityLog {
	const PRIVATE_FOLDER: u32 = 0o700;
	const PRIVATE_FILE: u32 = 0o600;
	/// the names of the new index and the new outputs of a day while it is cut, which are no files of the log yet
	const NEW: [&str; 2] = ["index.new", "data.new"];
	/// how many bytes of the outputs that stay are copied at once when a day is cut
	const AT_ONCE: usize = 1 << 20;

	pub fn open(folder: &Path) -> Result<Self, LogError> {
		DirBuilder::new().recursive(true).mode(Self::PRIVATE_FOLDER).create(folder).map_err(Self::write_error)?;
		// a folder from an older run may be readable by others
		fs::set_permissions(folder, Permissions::from_mode(Self::PRIVATE_FOLDER)).map_err(Self::write_error)?;
		let first_id = u64::try_from(ZonedDateTime::now().timestamp().as_microsecond()).unwrap_or_default();
		Ok(Self {
			folder: folder.to_path_buf(),
			first_id,
			next_id: AtomicU64::new(first_id),
			writing: Arc::default(),
			changes: channel::bounded(1),
		})
	}

	/// where the log is written, which is a place that nobody who watches a repository may listen to
	pub fn folder(&self) -> &Path {
		&self.folder
	}

	/// hears about every command that starts or ends, for the one window that shows the log
	pub fn changes(&self) -> Receiver<()> {
		self.changes.1.clone()
	}

	/// from here on the first entry of each day lets go of the days that are older than the log is kept for
	/// the length is asked for then and not handed over, because i can choose another one at any time
	pub fn keep_for(&self, kept: impl Fn() -> Option<Age> + Send + 'static) {
		// a lock that is lost writes no entry either
		if let Ok(mut writing) = self.writing.lock() {
			writing.kept = Some(Keeping(Box::new(kept)));
		}
	}

	pub fn started(&self, invocation: &Invocation) -> Result<Started, LogError> {
		let now = ZonedDateTime::now();
		let mut started = Started {
			id: self.next_id.fetch_add(1, Ordering::Relaxed),
			day: now.date(),
			at: Instant::now(),
			writing: Arc::clone(&self.writing),
			changed: self.changes.0.clone(),
		};
		let words = invocation.arguments();
		let arguments = words.join(OsStr::new("\0"));
		// the app treats file names as names, and a copied command must do the same in a terminal
		let program = match &invocation.program {
			Program::Git if invocation.takes_paths() => String::from("GIT_LITERAL_PATHSPECS=1 git"),
			Program::Candidate(file) | Program::Gpg(file) => ShellWord(file.as_os_str().as_encoded_bytes()).to_string(),
			program => program.to_string(),
		};
		// a setting of this one command is a part of it, so it stands in front in the way a terminal takes it,
		// numbered from the start, because a terminal has none of the settings that every command of the app gets
		let settings = invocation.settings.iter().enumerate();
		let settings = settings.flat_map(|(number, (name, value))| {
			[("KEY", name), ("VALUE", value)].map(|(part, text)| {
				let word = ShellWord(text.as_encoded_bytes());
				format!("GIT_CONFIG_{part}_{number}={word}")
			})
		});
		let count = invocation.settings.len();
		let count = (count > 0).then(|| format!("GIT_CONFIG_COUNT={count}"));
		// and so is what the command finds in its environment alone, such as no config of mine, or a copied command
		// would list that config in a terminal
		let environment = invocation.environment.iter();
		let environment = environment.map(|(name, value)| format!("{name}={}", ShellWord(value.as_encoded_bytes())));
		let command = environment
			.chain(count)
			.chain(settings)
			.chain([program])
			.chain(words.iter().map(|word| ShellWord(word.as_encoded_bytes()).to_string()))
			.collect::<Vec<_>>()
			.join(" ");
		let mut entry = Entry {
			id: started.id,
			day: started.day,
			at: now.timestamp().as_millisecond(),
			folder: invocation.folder.to_string_lossy().into_owned(),
			command,
			effect: invocation.effect,
			removed: false,
			is_whole: true,
			secret: Self::secret(invocation),
			arguments: Span::default(),
			input: Span::default(),
			end: None,
			running: true,
			hiding: OnceLock::new(),
		};
		entry.removed = entry.hiding().is_some() || Redacted::from_bytes(&invocation.input).removed;
		let mut writing = self.writing.lock().map_err(|_| LogError::Write(ErrorKind::Other))?;
		writing.running.insert((started.day, started.id));
		self.record(writing, started.day, [arguments.as_encoded_bytes(), &invocation.input], |[arguments, input]| {
			Record::Started(Entry { arguments, input, ..entry })
		})?;
		// the command runs from here on, and storing a large input takes longer than many commands
		started.at = Instant::now();
		started.changed.try_send(()).ok();
		Ok(started)
	}

	pub fn finished(&self, started: Started, exit: Option<i32>, output: &[u8], errors: &[u8]) -> Result<(), LogError> {
		// before anything else, or the search for secrets in a large output would count as the command's time
		let milliseconds = u64::try_from(started.at.elapsed().as_millis()).unwrap_or(u64::MAX);
		// the files hold what came back as it was, and only the sign in the row has to know now
		let removed = [output, errors].map(|bytes| Redacted::from_bytes(bytes).removed);
		let writing = self.writing.lock().map_err(|_| LogError::Write(ErrorKind::Other))?;
		self.record(writing, started.day, [output, errors], |[output_span, errors_span]| Record::Finished {
			id: started.id,
			removed: removed.contains(&true),
			end: End { exit, milliseconds, output: output_span, errors: errors_span },
		})
	}

	/// the days that have a log, newest first
	pub fn days(&self) -> Result<Vec<Date>, LogError> {
		let files = self.files()?.into_iter();
		let mut days = files.filter_map(|(day, path)| (path == self.file(day, "index")).then_some(day)).collect::<Vec<_>>();
		days.sort_unstable_by_key(|day| Reverse(*day));
		Ok(days)
	}

	/// the days that clearing the ones before a date removes, also one whose commands are gone and whose outputs are
	/// left from a clearing that failed halfway
	pub fn days_before(&self, before: Date) -> Result<BTreeSet<Date>, LogError> {
		let days = self.files()?.into_iter().map(|(day, _)| day);
		Ok(days.filter(|day| *day < before).collect())
	}

	/// the commands of one day, newest first
	pub fn entries(&self, day: Date) -> Result<Vec<Entry>, LogError> {
		// a cut that still runs is waited for, and what a crash left of one is put right before the day is read
		if Self::NEW.iter().any(|new| self.file(day, new).exists()) {
			self.locked(day, None)?;
		}
		// before the index is opened, so that a cut in between can only make a text unreadable and never another one
		let file = fs::metadata(self.file(day, "data")).map_or(0, |data| data.ino());
		let index = match File::open(self.file(day, "index")) {
			// a day that was cleared since it was listed has no commands, which is no failure
			Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
			index => index.map_err(Self::read_error)?,
		};
		// both at the same instant, or a command that ends while the file is read would look unfinished
		let (length, running) = {
			let writing = self.writing.lock().map_err(|_| LogError::Read(ErrorKind::Other))?;
			let length = index.metadata().map_err(Self::read_error)?.len();
			(length, writing.running.clone())
		};
		let mut entries = Self::listed(day, index.take(length), &running)?;
		for entry in &mut entries {
			let end = entry.end.iter_mut();
			let end = end.flat_map(|end| [&mut end.output, &mut end.errors]);
			for span in end.chain([&mut entry.arguments, &mut entry.input]) {
				span.file = file;
			}
		}
		Ok(entries)
	}

	/// the commands that the lines of an index hold, newest first
	fn listed(day: Date, index: impl Read, running: &BTreeSet<(Date, u64)>) -> Result<Vec<Entry>, LogError> {
		let mut entries = Vec::<Entry>::new();
		let mut ends = HashMap::new();
		for line in BufReader::new(index).split(b'\n') {
			match serde_json::from_slice::<Record>(&line.map_err(Self::read_error)?) {
				Ok(Record::Started(entry)) => entries.push(entry),
				Ok(Record::Finished { id, removed, end }) => {
					ends.insert(id, (removed, end));
				}
				// a line that doesn't parse is the torn last write of a crash, and skipping it keeps the rest
				// readable
				Err(_) => {}
			}
		}
		for entry in &mut entries {
			entry.day = day;
			entry.running = running.contains(&(day, entry.id));
			if let Some((removed, end)) = ends.get(&entry.id) {
				entry.removed |= removed;
				entry.end = Some(*end);
			}
		}
		// two running apps and an edit can leave the lines in another order than the commands started in
		entries.reverse();
		entries.sort_by_key(|entry| Reverse(entry.at));
		Ok(entries)
	}

	/// whether a command with exactly these arguments was ever started, in this session or in a past one
	/// an older build took passwords and tokens out of what it wrote, so there any other one in the same place reads the
	/// same, and that is proof enough, because the undo of such a command must work too
	/// this log is outside of every repository, so nothing that a repository brings along can claim it
	pub fn has_started(&self, invocation: &Invocation) -> Result<bool, LogError> {
		let words = invocation.arguments().into_iter();
		let words = words.map(|word| word.as_encoded_bytes().to_vec());
		let words = words.collect::<Vec<_>>();
		let (whole, masked) = (words.join(&0), Hiding::masked(&words, Self::secret(invocation)).bytes);
		let mut proven = Ok(false);
		for day in self.days()? {
			// what can't be read hides no proof that stands elsewhere, and is a failure only where nothing proves it
			let entries = self.entries(day).unwrap_or_else(|error| {
				proven = Err(error);
				Vec::new()
			});
			for entry in entries {
				let arguments = match entry.is_whole {
					true => &whole,
					false => &masked,
				};
				// what jj is told names no folder, so the one that it ran in is a part of the proof
				let is_elsewhere = invocation.program == Program::Jj && entry.folder != invocation.folder.to_string_lossy();
				if is_elsewhere || entry.arguments.length != arguments.len() as u64 {
					continue;
				}
				match self.bytes(day, entry.arguments) {
					Ok(bytes) if bytes == *arguments => return Ok(true),
					// bytes that are gone are no proof, and every other failure may be over the next time
					Ok(_) | Err(LogError::Read(ErrorKind::NotFound | ErrorKind::UnexpectedEof)) => {}
					Err(error) => proven = Err(error),
				}
			}
		}
		proven
	}

	/// which word of a command was given as a secret, counted from the last one, because the words that the log writes
	/// in front of the program are no arguments
	fn secret(invocation: &Invocation) -> Option<usize> {
		let place = invocation.secret_argument()?;
		invocation.arguments().len().checked_sub(place)
	}

	/// how many bytes the whole log takes
	pub fn size(&self) -> Result<u64, LogError> {
		self.size_before(Date::MAX)
	}

	/// how many bytes clearing the days before a date would free
	pub fn size_before(&self, before: Date) -> Result<u64, LogError> {
		// a file that is cleared between listing it and measuring it would look like a failure
		let _reading = self.writing.lock().map_err(|_| LogError::Read(ErrorKind::Other))?;
		let files = self.files()?.into_iter();
		files
			.filter(|(day, _)| *day < before)
			.map(|(_, path)| Ok(fs::metadata(path).map_err(Self::read_error)?.len()))
			.sum()
	}

	/// removes the days before a date for good, only ever because i said yes to it
	/// a command that this app still waits for keeps its line, on a day that is cut down to such commands
	/// with the days goes the proof that the undo of a removed working tree asks for
	pub fn clear(&self, before: Date) -> Result<(), LogError> {
		let mut writing = self.writing.lock().map_err(|_| LogError::Write(ErrorKind::Other))?;
		let cleared = self.clear_to(&mut writing, before, None);
		// the window that shows the log may not be the one that asked, and a failure can come when some days are gone
		self.changes.0.try_send(()).ok();
		cleared
	}

	/// removes the days before one, and of that day everything older than a command where one is named
	/// a day before it on which this app still waits for a command is cut down to such commands
	fn clear_to(&self, writing: &mut Writing, day: Date, until: Option<u64>) -> Result<(), LogError> {
		let waited = writing.running.range(..(day, 0));
		let waited = waited.map(|(started, _)| *started).collect::<BTreeSet<_>>();
		// the whole days go first, as they need no new file, which frees space on a disk that is too full for a cut
		self.remove(writing, |old| old < day && !waited.contains(&old))?;
		let cuts = waited.into_iter().map(|day| (day, None));
		for (day, until) in cuts.chain(until.map(|id| (day, Some(id)))) {
			let (_locked, renames) = self.cut(writing, day, until)?;
			for (new, name) in renames {
				fs::rename(new, name).map_err(Self::write_error)?;
			}
		}
		Ok(())
	}

	/// removes the files of the days that go
	fn remove(&self, writing: &mut Writing, goes: impl Fn(Date) -> bool) -> Result<(), LogError> {
		// a file that is still open keeps its bytes on the disk after its name is gone
		writing.open.take_if(|open| goes(open.day));
		let mut files = self.files()?;
		// the index of a day goes before its data, or a failure in between would leave commands listed whose
		// bytes are gone, and before what a cut left beside it, which is taken for a part of the day while the
		// index stands
		files.sort_unstable_by_key(|(day, path)| (*day, *path == self.file(*day, "index")));
		for (day, path) in files.into_iter().rev() {
			if goes(day) {
				fs::remove_file(path).map_err(Self::write_error)?;
			}
		}
		Ok(())
	}

	/// the numbers of the commands that this app started, each of which it waits for or knows to be over
	fn mine(&self) -> Range<u64> {
		self.first_id..self.next_id.load(Ordering::Relaxed)
	}

	/// how many commands go when everything older than one command is cleared, and how many bytes that frees
	pub fn older(&self, day: Date, id: u64) -> Result<(usize, u64), LogError> {
		let mine = self.mine();
		let before = self.days_before(day)?.into_iter();
		let (mut commands, mut kept) = (0, 0_u64);
		for (day, until) in before.map(|day| (day, None)).chain([(day, Some(id))]) {
			let cut = Cut::new(&self.entries(day)?, until, &mine)?;
			commands += cut.gone;
			// a day before it that nothing stays of goes with its files, and so does what no line of them names
			if until.is_some() || cut.staying > 0 {
				kept = kept.saturating_add(cut.length).saturating_add(cut.index.len() as u64);
			}
		}
		let whole = self.size_before(day.tomorrow().unwrap_or(Date::MAX))?;
		Ok((commands, whole.saturating_sub(kept)))
	}

	/// how many commands older than one command stay when the others are cleared, because they may still run
	pub fn staying(&self, day: Date, id: u64) -> Result<usize, LogError> {
		let cut = Cut::new(&self.entries(day)?, Some(id), &self.mine())?;
		let writing = self.writing.lock().map_err(|_| LogError::Read(ErrorKind::Other))?;
		Ok(cut.staying + writing.running.range(..(day, 0)).count())
	}

	/// removes everything older than one command for good, only ever because i asked for it: of its own day the
	/// older commands with all that they were sent and printed, and the days before it as clear does
	/// a command that may still run keeps its line, also on a day before, which is cut down to such commands then
	pub fn clear_until(&self, day: Date, id: u64) -> Result<(), LogError> {
		// looked for before anything goes, so that a command that is not there anymore clears nothing
		if !self.entries(day)?.iter().any(|entry| entry.id == id) {
			return Err(LogError::Read(ErrorKind::NotFound));
		}
		let mut writing = self.writing.lock().map_err(|_| LogError::Write(ErrorKind::Other))?;
		self.clear_to(&mut writing, day, Some(id))
	}

	/// writes what stays of a day into new files beside it, and hands over the two renames that put them in the
	/// place of the old ones, in their order, so the day is the old one or the new one at every moment and never
	/// half of each
	/// with them comes the lock that every record waits for, also the ones of a second running app, which is to be
	/// kept until the names lead to the new files, so that no line is written into a file that is about to go
	fn cut(
		&self,
		writing: &mut Writing,
		day: Date,
		until: Option<u64>,
	) -> Result<(Files, [(PathBuf, PathBuf); 2]), LogError> {
		let [index, data] = ["index", "data"].map(|extension| self.file(day, extension));
		let [new_index, new_data] = Self::NEW.map(|new| self.file(day, new));
		// a day that was cleared since would come back empty, because its files are made in order to lock them
		if !index.exists() {
			return Err(LogError::Read(ErrorKind::NotFound));
		}
		// the open files of the day are closed with the lock, which frees the bytes of the old ones
		let locked = self.locked(day, writing.open.take())?;
		let listed = File::open(&index).map_err(Self::read_error)?;
		let listed = Self::listed(day, listed, &writing.running)?;
		let cut = Cut::new(&listed, until, &self.mine())?;
		let create = |path: &Path| {
			let mut file = OpenOptions::new();
			let file = file.write(true).create(true).truncate(true);
			let file = file.mode(Self::PRIVATE_FILE).open(path);
			file.map_err(Self::write_error)
		};
		// the index is whole before there are any outputs, which mend counts on
		let mut lines = create(&new_index)?;
		lines.write_all(&cut.index).and_then(|()| lines.sync_all()).map_err(Self::write_error)?;
		let (old, new) = (File::open(&data).map_err(Self::read_error)?, create(&new_data)?);
		let mut kept = BufWriter::with_capacity(Self::AT_ONCE, &new);
		// a piece without a byte may stand where no file can be asked for one
		for piece in cut.pieces.iter().filter(|piece| piece.length > 0) {
			(&old).seek(SeekFrom::Start(piece.offset)).map_err(Self::read_error)?;
			let copied = io::copy(&mut (&old).take(piece.length), &mut kept);
			if copied.map_err(Self::write_error)? < piece.length {
				return Err(LogError::Read(ErrorKind::UnexpectedEof));
			}
		}
		kept.flush().and_then(|()| new.sync_all()).map_err(Self::write_error)?;
		Ok((locked, [(new_index, index), (new_data, data)]))
	}

	/// puts right what is left of a cut that never came to its end, as after a crash, and says whether there was
	/// something
	/// a cut gives the new index its name first, so new outputs alone belong to an index that is in its place
	/// already, and with a new index still beside them neither of the two was ever in use
	fn mend(&self, day: Date) -> Result<bool, LogError> {
		let [index, data] = Self::NEW.map(|new| self.file(day, new));
		let mended = match (index.exists(), data.exists()) {
			(false, false) => return Ok(false),
			(false, true) => fs::rename(data, self.file(day, "data")),
			(true, false) => fs::remove_file(index),
			// the outputs go first, or a crash in between would leave them looking as if their index were in place
			(true, true) => fs::remove_file(data).and_then(|()| fs::remove_file(index)),
		};
		mended.map(|()| true).map_err(Self::write_error)
	}

	/// the stored bytes of one span, complete however large it is and with every password in them, so everybody who
	/// shows them asks for `masked`
	pub(super) fn bytes(&self, day: Date, span: Span) -> Result<Vec<u8>, LogError> {
		let length = usize::try_from(span.length).map_err(|_| LogError::Read(ErrorKind::OutOfMemory))?;
		let mut data = File::open(self.file(day, "data")).map_err(Self::read_error)?;
		let metadata = data.metadata().map_err(Self::read_error)?;
		if metadata.ino() != span.file {
			return Err(LogError::Read(ErrorKind::NotFound));
		}
		// a corrupt index must not make the app reserve memory for bytes that aren't there
		let available = metadata.len();
		if span.offset.checked_add(span.length).is_none_or(|end| end > available) {
			return Err(LogError::Read(ErrorKind::UnexpectedEof));
		}
		let mut bytes = vec![0; length];
		data.seek(SeekFrom::Start(span.offset)).map_err(Self::read_error)?;
		data.read_exact(&mut bytes).map_err(Self::read_error)?;
		Ok(bytes)
	}

	/// whoever writes hands over the lock, and it is free again once the system has the record, which is before
	/// the command starts, with a write of its own for every piece and nothing held back in the app
	/// the first record of a day then lets go of the days that fell out of the time the log is kept for
	fn record(
		&self,
		mut writing: MutexGuard<'_, Writing>,
		day: Date,
		pieces: [&[u8]; 2],
		record: impl FnOnce([Span; 2]) -> Record,
	) -> Result<(), LogError> {
		// taken out for as long as the record is written, so that a failure closes the files, which gives their
		// lock back and has the next record open them anew
		let mut open = self.locked(day, writing.open.take())?;
		let mut offset = open.data.metadata().map_err(Self::write_error)?.len();
		let spans = pieces.map(|piece| {
			let span = Span { offset, length: piece.len() as u64, ..Span::default() };
			offset += span.length;
			span
		});
		for piece in pieces {
			open.data.write_all(piece).map_err(Self::write_error)?;
		}
		open.index.write_all(&record(spans).line()?).map_err(Self::write_error)?;
		open.data.unlock().map_err(Self::write_error)?;
		writing.open = Some(open);
		// a day gets too old when a new one begins, so every other entry compares two dates and reads no folder
		if writing.looked.is_none_or(|looked| looked < day) {
			writing.looked = Some(day);
			if let Some(age) = writing.kept.as_ref().and_then(|kept| (kept.0)()) {
				// the entry is written, and what can't be cleared now is tried again with the next day
				self.clear_to(&mut writing, age.before(day), None).ok();
			}
		}
		Ok(())
	}

	/// the files of a day, the ones that are open already where they will do, with the lock that every writer
	/// waits for: a second running app appends to the same files, and the lock keeps its bytes out of a record
	/// whether the names still lead to the files is looked at under the lock and not before it, because whoever cuts
	/// a day keeps the lock until its new files have the names
	fn locked(&self, day: Date, open: Option<Files>) -> Result<Files, LogError> {
		let mut open = open.filter(|open| open.day == day);
		loop {
			let files = match open.take() {
				Some(files) => files,
				None => Files { day, data: self.append_to(day, "data")?, index: self.append_to(day, "index")? },
			};
			files.data.lock().map_err(Self::write_error)?;
			if self.still_names(&files) && !self.mend(day)? {
				return Ok(files);
			}
		}
	}

	/// whether the names of a day still lead to its open files, which they do not once a file was cleared or
	/// another one took its place, and a record written then would be where nobody finds it
	fn still_names(&self, open: &Files) -> bool {
		let place = |metadata: io::Result<fs::Metadata>| {
			let metadata = metadata.ok()?;
			Some((metadata.dev(), metadata.ino()))
		};
		let files = [(&open.data, "data"), (&open.index, "index")];
		files.into_iter().all(|(file, extension)| {
			let named = place(fs::metadata(self.file(open.day, extension)));
			named.is_some() && named == place(file.metadata())
		})
	}

	fn append_to(&self, day: Date, extension: &str) -> Result<File, LogError> {
		OpenOptions::new()
			.append(true)
			.create(true)
			.mode(Self::PRIVATE_FILE)
			.open(self.file(day, extension))
			.map_err(Self::write_error)
	}

	/// every file of the log with its day, in no order
	fn files(&self) -> Result<Vec<(Date, PathBuf)>, LogError> {
		let mut files = Vec::new();
		for file in fs::read_dir(&self.folder).map_err(Self::read_error)? {
			let path = file.map_err(Self::read_error)?.path();
			let name = path.file_name().and_then(OsStr::to_str);
			let day = name.and_then(|name| name.split_once('.')?.0.parse::<Date>().ok());
			// a date can be written in more ways than the one the log uses, and what a cut left behind when the app
			// was killed takes room and goes with its day like the rest
			if let Some(day) = day
				&& (["index", "data"].iter().chain(&Self::NEW)).any(|extension| self.file(day, extension) == path)
			{
				files.push((day, path));
			}
		}
		Ok(files)
	}

	fn file(&self, day: Date, extension: &str) -> PathBuf {
		self.folder.join(format!("{day}.{extension}"))
	}

	fn write_error(error: io::Error) -> LogError {
		LogError::Write(error.kind())
	}

	fn read_error(error: io::Error) -> LogError {
		LogError::Read(error.kind())
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{ActivityLog, Age, End, Entry, Filter, LogError, Record, ShellWord, Span, Standing, Started},
		crate::{
			command::{Effect, Invocation},
			git::Repository,
			sandbox::{Random, Sandbox},
			settings::{Settings, SettingsFile},
		},
		jiff::{
			ToSpan, ZonedDateTime,
			civil::{Date, date},
		},
		std::{
			ffi::OsStr,
			fs::{self, File, OpenOptions, Permissions},
			io::{ErrorKind, Write},
			mem,
			os::unix::{
				ffi::OsStrExt,
				fs::{FileExt, MetadataExt, PermissionsExt},
			},
			path::{Path, PathBuf},
			sync::{
				Arc, OnceLock,
				atomic::{AtomicUsize, Ordering},
			},
			thread,
			time::{Duration, Instant},
		},
	};

	#[test]
	fn is_red_test_only_a_command_that_ended_with_another_code_than_zero() {
		for code in [1, 128, -1] {
			assert!(Standing::Exited(code).is_red(), "{code}");
		}
		for standing in [Standing::Exited(0), Standing::Running, Standing::Unfinished, Standing::Stopped] {
			assert!(!standing.is_red(), "{standing}");
		}
	}

	#[test]
	fn has_started_test_only_a_command_with_all_the_same_arguments_counts_also_after_a_restart() {
		let sandbox = Sandbox::new();
		let command = |options: &[&'static str], name: &str| {
			let command = Invocation::git(Effect::Writes, sandbox.root(), options);
			command.operand(name).expect("a name")
		};
		let secret = "https://dominik:hunter2@example.com/tree";
		let log = ActivityLog::open(&sandbox.root().join("other log")).expect("log");
		assert_eq!(log.has_started(&command(&["remove"], "/tree")), Ok(false));
		for name in ["/tree", secret] {
			log.started(&command(&["remove"], name)).expect("written");
		}
		let reopened = ActivityLog::open(&sandbox.root().join("other log")).expect("log");
		for (asked, expected) in [
			(command(&["remove"], "/tree"), true),
			(command(&["remove"], secret), true),
			// it reads the same in a window and is another command
			(command(&["remove"], "https://dominik:hunter3@example.com/tree"), false),
			(command(&["remove"], "/tres"), false),
			(command(&["remove"], "/tree/in"), false),
			(command(&["remove", "--force"], "/tree"), false),
			(command(&["create"], "/tree"), false),
		] {
			assert_eq!(reopened.has_started(&asked), Ok(expected), "{asked:?}");
		}
	}

	#[test]
	fn started_test_value_that_was_given_as_a_secret_is_in_the_file_and_in_no_window_also_after_a_restart() {
		let sandbox = Sandbox::new();
		let set = |value: &str| {
			let set = Invocation::git(Effect::Writes, sandbox.root(), &["config", "--add"]);
			let set = set.operand("remote.other.apitoken").expect("a name");
			set.secret(value)
		};
		// words in front of the program are no arguments, and one of them holds a space
		let odd = set("HUNTER3").setting("some.name", "a b");
		let log = sandbox.runner().log();
		for command in [set("HUNTER3"), odd] {
			log.started(&command).expect("written");
		}
		assert!(sandbox.log_holds(b"remote.other.apitoken HUNTER3"));
		assert!(sandbox.log_holds(b"remote.other.apitoken\0HUNTER3"));
		let command = "git config --add --end-of-options remote.other.apitoken '[removed]'";
		let reopened = ActivityLog::open(&sandbox.root().join("log")).expect("log");
		let day = reopened.days().expect("days")[0];
		let mut entries = reopened.entries(day).expect("entries").into_iter();
		let mut next = || entries.next().expect("an entry");
		let (odd, plain) = (next(), next());
		assert_eq!((plain.shown().command, plain.removed), (command, true));
		assert_eq!((odd.without_settings(), odd.removed), (command, true));
		assert!(!sandbox.log_shows(b"HUNTER3"));
		// the undo of another value has to find out that it is not this one
		for (value, expected) in [("HUNTER3", true), ("another value", false)] {
			assert_eq!(reopened.has_started(&set(value)), Ok(expected), "{value}");
		}
	}

	#[test]
	fn shown_test_secret_in_which_a_password_is_found_keeps_everything_beside_it() {
		let sandbox = Sandbox::new();
		let log = sandbox.runner().log();
		// only the first one has something that is known, and the name of the setting gives the others away
		for (value, kept) in [
			("https://me:HUNTER2@host.example/r.git", "'https://me:[removed]@host.example/r.git'"),
			("HUNTER2", "'[removed]'"),
			("", "'[removed]'"),
		] {
			let set = Invocation::git(Effect::Writes, sandbox.root(), &["config", "--add"]);
			let set = set.operand("remote.other.apitoken").expect("a name");
			log.started(&set.secret(value)).expect("written");
			let entries = sandbox.entries();
			let entry = entries.last().expect("an entry");
			let command = format!("git config --add --end-of-options remote.other.apitoken {kept}");
			assert_eq!((entry.shown().command, entry.removed), (command.as_str(), true));
		}
		assert!(sandbox.log_holds(b"HUNTER2"));
		assert!(!sandbox.log_shows(b"HUNTER2"));
	}

	/// every way a command, its input or its output can hold a secret, with what is left of it
	const SECRETS: [(&str, &str); 11] = [
		("https://me:HUNTER2@host.example/r.git", "https://me:[removed]@host.example/r.git"),
		// the shell needs quotes around these, and one of them ends in the middle of the password
		("https://me:HUNT'ER2@host.example/r.git", "https://me:[removed]@host.example/r.git"),
		("https://me:HUNT ER2@host.example/r.git", "https://me:[removed]@host.example/r.git"),
		("https://ghp_16C7e42F292c6912E7710c838347Ae178B4a@host.example/r", "https://[removed]@host.example/r"),
		("ghs_1234567_eyJhbGciOiJSUzI1NiJ9.PAYLOAD.SIGNATURE", "[removed]"),
		("--password=HUNTER2", "--password=[removed]"),
		("password=HUNT ER2", "password=[removed]"),
		("http.extraheader=Authorization: Basic SFVOVEVSMg==", "http.extraheader=Authorization: Basic [removed]"),
		("https://host.example/r?access_token=HUNTER2&x=1", "https://host.example/r?access_token=[removed]&x=1"),
		(
			"-----BEGIN OPENSSH PRIVATE KEY-----\nHUNTER2\n-----END OPENSSH PRIVATE KEY-----",
			"-----BEGIN OPENSSH PRIVATE KEY-----[removed]-----END OPENSSH PRIVATE KEY-----",
		),
		("github.token=HUNTER2", "github.token=[removed]"),
	];

	#[test]
	fn shown_test_secret_in_any_part_of_a_command_is_in_the_file_and_in_nothing_that_is_shown() {
		for (secret, left) in SECRETS {
			let sandbox = Sandbox::with_program("true");
			let folder = sandbox.root().join(secret);
			let show = || Invocation::git(Effect::Reads, sandbox.root(), &["show"]);
			let quoted = ShellWord(left.as_bytes());
			// what the app adds to every command that takes the names of files
			let unasked = "GIT_CONFIG_KEY_0=core.precomposeUnicode GIT_CONFIG_VALUE_0=false ";
			let unasked = format!("GIT_CONFIG_COUNT=1 {unasked}");
			let log = sandbox.runner().log();
			let shown = |command: Invocation| {
				drop(log.started(&command).expect("written"));
				let entry = sandbox.entries().pop().expect("an entry");
				assert!(entry.removed, "{secret:?}");
				entry.shown().command.replace(&unasked, "")
			};
			let after = shown(show().paths([secret, "a file"]));
			assert_eq!(after, format!("GIT_LITERAL_PATHSPECS=1 git show -- {quoted} 'a file'"));
			let set = shown(show().setting("some.name", secret));
			assert_eq!(set, format!("GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=some.name GIT_CONFIG_VALUE_0={quoted} git show"));
			drop(log.started(&Invocation::git(Effect::Reads, &folder, &["status"])).expect("written"));
			assert!(sandbox.log_holds(&serde_json::to_vec(&folder).expect("a name")));
			let started = log.started(&show().input(secret.as_bytes().to_vec())).expect("written");
			log.finished(started, Some(0), secret.as_bytes(), secret.as_bytes()).expect("written");
			let entry = sandbox.entries().pop().expect("an entry");
			let end = entry.end.expect("an end");
			assert!(entry.removed, "{secret:?}");
			for span in [entry.input, end.output, end.errors] {
				assert_eq!(log.bytes(entry.day, span), Ok(Vec::from(secret)));
			}
			for part in ["HUNTER2", "HUNT", "ER2", "ghp_", "SFVOVE", "PAYLOAD"] {
				assert!(!sandbox.log_shows(part.as_bytes()), "{part} of {secret:?}");
			}
		}
	}

	#[test]
	fn piece_test_secret_that_is_cut_in_two_by_a_piece_or_a_line_is_hidden_whole() {
		let sandbox = Sandbox::with_program("true");
		let log = sandbox.runner().log();
		for (secret, _) in SECRETS {
			let text = format!("before {secret}\nafter");
			let show = Invocation::git(Effect::Reads, sandbox.root(), &["show"]);
			let started = log.started(&show).expect("written");
			log.finished(started, Some(0), text.as_bytes(), b"").expect("written");
			let entry = sandbox.entries().pop().expect("an entry");
			let masked = log.masked(entry.day, entry.end.expect("an end").output);
			let masked = masked.expect("readable");
			let whole = masked.piece(log, 0, masked.length()).expect("readable");
			let text = String::from_utf8_lossy(&whole);
			assert!(text.contains("[removed]"), "{text}");
			for length in 1..masked.length() {
				let pieces = (0..masked.length()).step_by(length as usize);
				let pieces = pieces.map(|from| masked.piece(log, from, length).expect("readable"));
				assert_eq!(pieces.collect::<Vec<_>>().concat(), whole);
			}
		}
		assert!(!sandbox.log_shows(b"HUNTER2"));
	}

	#[test]
	fn piece_test_text_from_before_a_day_was_cut_shows_no_password_of_another_command() {
		let sandbox = Sandbox::with_program("true");
		let log = sandbox.runner().log();
		for text in ["gone\n", "a line of the open command\n", "https://me:HUNTER2@host.example/r.git\n"] {
			let show = Invocation::git(Effect::Reads, sandbox.root(), &["show"]);
			let started = log.started(&show).expect("written");
			log.finished(started, Some(0), text.repeat(20).as_bytes(), b"").expect("written");
		}
		let entry = &sandbox.entries()[1];
		let masked = log.masked(entry.day, entry.end.expect("an end").output);
		let masked = masked.expect("readable");
		log.clear_until(entry.day, entry.id).expect("cut");
		// a failure is an answer too, and what belongs to another command is none
		let shown = masked.piece(log, 0, masked.length()).unwrap_or_default();
		let shown = String::from_utf8_lossy(&shown);
		assert!(!shown.contains("HUNTER2"), "{shown}");
	}

	#[test]
	fn masked_test_place_from_before_a_day_was_cut_is_not_looked_up_in_the_new_file() {
		let sandbox = Sandbox::with_program("true");
		let log = sandbox.runner().log();
		// the place of the second one begins in the middle of a password of the third one once the first one is gone,
		// where nothing tells that it is one
		for text in ["a text that goes by", "a line", "https://me:HUNTER2@host.example/r.git"] {
			let show = Invocation::git(Effect::Reads, sandbox.root(), &["show"]);
			let started = log.started(&show).expect("written");
			log.finished(started, Some(0), text.as_bytes(), b"").expect("written");
		}
		let output = |entry: &Entry| entry.end.expect("an end").output;
		let entry = sandbox.entries()[1].clone();
		log.clear_until(entry.day, entry.id).expect("cut");
		let gone = Err(LogError::Read(ErrorKind::NotFound));
		assert_eq!(log.masked(entry.day, output(&entry)), gone);
		let entry = &sandbox.entries()[0];
		let masked = log.masked(entry.day, output(entry)).expect("readable");
		assert_eq!(masked.piece(log, 0, u64::MAX), Ok(b"a line".to_vec()));
	}

	#[test]
	fn shown_test_setting_with_more_than_one_line_hides_its_own_secret_and_nothing_beside_it() {
		let key = "-----BEGIN OPENSSH PRIVATE KEY-----";
		for (value, left) in [
			(String::from("token: HUNTER2\nx"), String::from(r"'token: [removed]'$'\x0A''x'")),
			(format!("{key}\nHUNTER2"), format!("'{key}[removed]'")),
		] {
			let sandbox = Sandbox::with_program("true");
			let show = Invocation::git(Effect::Reads, sandbox.root(), &["show"]);
			sandbox.run(show.setting("some.name", value));
			assert_eq!(
				sandbox.entries()[0].shown().command,
				format!("GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=some.name GIT_CONFIG_VALUE_0={left} git show")
			);
		}
	}

	#[test]
	fn read_test_word_that_was_quoted_for_a_shell_comes_back_byte_by_byte() {
		let mut random = Random(0x51AB);
		for _ in 0..3000 {
			let length = random.next() as usize % 12;
			let word = random.bytes(b"a='\\$ x0A\n\xFF\xC3\xA9\"\0", length);
			let quoted = ShellWord(&word).to_string();
			assert_eq!(ShellWord::read(&quoted), word, "{quoted}");
		}
	}

	#[test]
	fn shown_test_random_words_of_a_command_without_a_secret_are_shown_as_they_are() {
		let mut random = Random(0xC0DE);
		for _ in 0..3000 {
			let words = (0..random.next() % 5).map(|_| {
				let length = random.next() as usize % 9;
				ShellWord(&random.bytes(b"ab='\\$ \n\xFF", length)).to_string()
			});
			let command = words.collect::<Vec<_>>().join(" ");
			let entry = Entry::sample(1, 1, &command);
			assert_eq!(entry.shown().command, command);
			// a mark for a word that is not there must not hide another one or end the app
			let marked = Entry { secret: Some(random.next() as usize % 9), ..entry };
			let _ = marked.shown();
		}
	}

	#[test]
	fn entries_test_line_of_an_older_build_reads_as_it_did_and_is_searched_through_a_mask_too() {
		let sandbox = Sandbox::with_program("true");
		let removed = "git clone --end-of-options 'https://me:[removed]@host.example/r.git'";
		// the second one is a token of a kind that the build of that day did not know
		let missed = "git push 'https://me:HUNTER2@host.example/r.git'";
		let nothing = r#"{"offset":0,"length":0}"#;
		let lines = [(1, removed, true), (2, missed, false)].map(|(id, command, removed)| {
			format!(
				r#"{{"started":{{"id":{id},"at":{id},"folder":"/trees/[removed]","command":"{command}","effect":"writes","removed":{removed},"arguments":{nothing},"input":{nothing}}}}}"#
			)
		});
		fs::write(sandbox.log_file(&format!("{DAY}.index")), lines.join("\n")).expect("written");
		let entries = sandbox.runner().log().entries(DAY).expect("entries");
		let shown = entries.iter().map(|entry| {
			let shown = entry.shown();
			(shown.command, shown.folder, entry.removed, entry.is_whole)
		});
		assert_eq!(
			shown.collect::<Vec<_>>(),
			[
				("git push 'https://me:[removed]@host.example/r.git'", "/trees/[removed]", false, false),
				(removed, "/trees/[removed]", true, false),
			]
		);
	}

	#[test]
	fn has_started_test_command_that_reads_the_same_with_its_secret_taken_out_is_proof_in_an_old_entry_alone() {
		let removal = |path: &str| {
			let command = Invocation::git(Effect::Writes, Path::new("/"), &["worktree", "remove"]);
			command.operand(path).expect("a path")
		};
		let first = "worktree\0remove\0--end-of-options\0/trees/token=";
		for (kept, is_whole, others) in [
			(format!("{first}first"), true, false),
			// both were the same bytes in the log of that day, which is the price of an undo that works for the first
			(format!("{first}[removed]"), false, true),
		] {
			let sandbox = Sandbox::new();
			let log = sandbox.runner().log();
			let writing = log.writing.lock().expect("a lock");
			let written = log.record(writing, DAY, [kept.as_bytes(), b""], |[arguments, input]| {
				Record::Started(Entry { arguments, input, is_whole, ..Entry::sample(1, 1, "git worktree remove") })
			});
			assert_eq!(written, Ok(()));
			for (path, expected) in [
				("/trees/token=first", true),
				("/trees/token=second", others),
				("/trees/[removed]", false),
				("/other/token=first", false),
				("/trees/token", false),
			] {
				assert_eq!(log.has_started(&removal(path)), Ok(expected), "{path}");
			}
		}
	}

	#[test]
	fn clear_test_command_that_stays_keeps_its_secret_and_the_mark_for_it() {
		let sandbox = Sandbox::new();
		let log = sandbox.runner().log();
		let set = Invocation::git(Effect::Writes, sandbox.root(), &["config"]);
		let set = set.secret("HUNTER3").input(b"password=HUNTER2".to_vec());
		let started = log.started(&set).expect("written");
		let day = started.day;
		log.clear(day.tomorrow().expect("a day")).expect("cleared");
		log.finished(started, Some(0), b"", b"").expect("written");
		let entry = sandbox.entries().pop().expect("an entry");
		assert_eq!(entry.shown().command, "git config --end-of-options '[removed]'");
		assert!(entry.removed && entry.is_whole);
		assert_eq!(log.has_started(&set), Ok(true));
		assert!(sandbox.log_holds(b"HUNTER3") && sandbox.log_holds(b"HUNTER2"));
	}

	#[test]
	fn has_started_test_folder_that_is_named_like_something_taken_out_is_found_where_nothing_was() {
		let sandbox = Sandbox::new();
		let removal = |path: &str| {
			let command = Invocation::git(Effect::Writes, sandbox.root(), &["worktree", "remove"]);
			command.operand(path).expect("a path")
		};
		let log = sandbox.runner().log();
		log.started(&removal("/trees/[removed]")).expect("written");
		assert_eq!(log.has_started(&removal("/trees/[removed]")), Ok(true));
	}

	#[test]
	fn has_started_test_day_that_can_not_be_read_hides_no_proof_of_an_older_day() {
		let sandbox = Sandbox::new();
		let removal = |path: &str| {
			let command = Invocation::git(Effect::Writes, sandbox.root(), &["worktree", "remove"]);
			command.operand(path).expect("a path")
		};
		let log = sandbox.runner().log();
		log.started(&removal("/trees/one")).expect("written");
		// a newer day, which is looked at first and stays closed to me
		let newer = log.days().expect("days")[0].tomorrow().expect("a day");
		let closed = sandbox.log_file(&format!("{newer}.index"));
		fs::write(&closed, b"\n").expect("written");
		fs::set_permissions(&closed, Permissions::from_mode(0o000)).expect("closed");
		assert_eq!(log.has_started(&removal("/trees/one")), Ok(true));
		// what no other day proves may still stand on the closed one
		assert_eq!(log.has_started(&removal("/trees/two")), Err(LogError::Read(ErrorKind::PermissionDenied)));
	}

	#[test]
	fn has_started_test_day_that_can_not_be_read_for_a_moment_is_a_failure_and_no_answer() {
		let sandbox = Sandbox::new();
		let removal = |path: &str| {
			let command = Invocation::git(Effect::Writes, sandbox.root(), &["worktree", "remove"]);
			command.operand(path).expect("a path")
		};
		let log = sandbox.runner().log();
		// one more command with as many bytes, so the one that is asked for is not the first that is looked at
		for path in ["/trees/one", "/trees/two"] {
			log.started(&removal(path)).expect("written");
		}
		let day = log.days().expect("days")[0];
		let data = sandbox.root().join(format!("log/{day}.data"));
		let mode = |mode: u32| {
			fs::set_permissions(&data, Permissions::from_mode(mode)).expect("a mode that can be set");
		};
		mode(0o000);
		let unreadable = log.has_started(&removal("/trees/one"));
		mode(0o600);
		assert_eq!(unreadable, Err(LogError::Read(ErrorKind::PermissionDenied)));
		assert_eq!(log.has_started(&removal("/trees/one")), Ok(true));
		// bytes that are gone for good never come back, so they are no proof and hold nobody up
		File::create(&data).expect("emptied");
		assert_eq!(log.has_started(&removal("/trees/one")), Ok(false));
		fs::remove_file(&data).expect("removed");
		assert_eq!(log.has_started(&removal("/trees/one")), Ok(false));
	}

	#[test]
	fn clear_test_window_that_did_not_ask_for_it_hears_that_days_are_gone() {
		let sandbox = Sandbox::new();
		let log = sandbox.runner().log();
		log.started(&Invocation::git(Effect::Reads, sandbox.root(), &["status"])).expect("written");
		let changes = log.changes();
		assert!(changes.try_recv().is_ok(), "the start of a command is heard");
		assert!(changes.try_recv().is_err());
		log.clear(Date::MAX).expect("cleared");
		assert!(changes.try_recv().is_ok());
		// also when it failed, which can be after some days went
		fs::remove_dir(sandbox.root().join("log")).expect("an empty folder");
		assert_eq!(log.clear(Date::MAX), Err(LogError::Read(ErrorKind::NotFound)));
		assert!(changes.try_recv().is_ok());
	}

	#[test]
	fn read_test_length_that_is_missing_or_makes_no_sense_keeps_the_log_forever_and_the_rest_of_the_file_stays() {
		let sandbox = Sandbox::new();
		let file = sandbox.root().join("settings.json");
		for (written, kept) in [
			// as every version before wrote the file
			("", None),
			(r#""log_kept": null,"#, None),
			(r#""log_kept": "Month","#, Some(Age::Month)),
			(r#""log_kept": "Quarter","#, Some(Age::Quarter)),
			(r#""log_kept": "Year","#, Some(Age::Year)),
			// a length that can't be understood may have been longer than any that is guessed for it
			(r#""log_kept": "Forever","#, None),
			(r#""log_kept": "month","#, None),
			(r#""log_kept": "TwoWeeks","#, None),
			(r#""log_kept": "","#, None),
			(r#""log_kept": 30,"#, None),
			(r#""log_kept": 0,"#, None),
			(r#""log_kept": -1,"#, None),
			(r#""log_kept": 1e999,"#, None),
			(r#""log_kept": 99999999999999999999999999,"#, None),
			(r#""log_kept": ["Month"],"#, None),
			(r#""log_kept": {"Month": 1},"#, None),
		] {
			let json = format!("{{{written} \"lines_unasked\": true}}");
			fs::write(&file, json).expect("written");
			let loaded = Settings::load(&file);
			let loaded = loaded.map(|loaded| (loaded.log_kept, loaded.lines_unasked));
			assert_eq!(loaded, Ok((kept, true)), "{written}");
		}
		assert!(!sandbox.root().join("settings.json.broken").exists());
		// settings that are damaged or can't be read at all say nothing about it either
		fs::write(&file, b"{\"log_kept\": \"Month\", \"lines_unasked\": tr").expect("written");
		let damaged = SettingsFile::open(file.clone()).expect("opened");
		assert_eq!(damaged.newest().log_kept, None);
		assert_eq!(SettingsFile::nowhere().newest().log_kept, None);
		// and the one that i chose is there after a restart, while fresh settings keep everything
		assert_eq!(Settings::default().log_kept, None);
		for log_kept in Age::ALL.map(Some) {
			let chosen = Settings { log_kept, ..Settings::default() };
			chosen.save(&file).expect("saved");
			assert_eq!(Settings::load(&file), Ok(chosen));
		}
	}

	#[test]
	fn before_test_first_day_that_stays_is_never_today() {
		let today = date(2028, 2, 29);
		let first = Age::ALL.map(|age| age.before(today));
		assert_eq!(first, [date(2028, 1, 30), date(2027, 12, 1), date(2027, 2, 28)]);
	}

	#[test]
	fn fmt_test_age_reads_as_a_part_of_a_sentence_and_as_a_choice_in_a_menu() {
		let written = Age::ALL.map(|age| (age.to_string(), format!("{age:#}")));
		let expected = [("30 days", "30 Days"), ("90 days", "90 Days"), ("a year", "1 Year")];
		assert_eq!(written, expected.map(|(sentence, menu)| (String::from(sentence), String::from(menu))));
	}

	const DAY: Date = date(2026, 12, 25);

	impl Entry {
		fn sample(id: u64, at: i64, command: &str) -> Self {
			Self {
				id,
				day: DAY,
				at,
				folder: String::from("/repository"),
				command: String::from(command),
				effect: Effect::Writes,
				removed: false,
				is_whole: true,
				secret: None,
				arguments: Span::default(),
				input: Span::default(),
				end: None,
				running: false,
				hiding: OnceLock::new(),
			}
		}
	}

	impl End {
		fn sample(milliseconds: u64) -> Self {
			Self { exit: Some(0), milliseconds, output: Span::default(), errors: Span::default() }
		}
	}

	impl ActivityLog {
		/// logs a command that prints what its own arguments say
		fn log_echo(&self, output: &str) {
			let invocation = Invocation::git(Effect::Reads, &self.folder, &["show"]).paths([output]);
			let started = self.started(&invocation).expect("start written");
			self.finished(started, Some(0), output.as_bytes(), b"").expect("end written");
		}

		/// writes the start of a command on a day of my choosing, as the first one after midnight is written
		fn start_on(&self, day: Date, id: u64) -> Result<(), LogError> {
			let writing = self.writing.lock().expect("a lock");
			self.record(writing, day, [b"", b""], |[arguments, input]| {
				Record::Started(Entry { arguments, input, ..Entry::sample(id, 0, "command") })
			})
		}

		fn log_echoes(&self, name: &str) {
			for count in 0..300 {
				self.log_echo(&format!("{name} {count} ").repeat(50));
			}
		}

		/// how many of these echoes show the bytes of another command, or none
		fn mixed_up(&self, entries: &[Entry]) -> usize {
			let ended = entries.iter().filter(|entry| entry.standing() != Standing::Running);
			ended
				.filter(|entry| {
					let output = entry.end.and_then(|end| self.bytes(entry.day, end.output).ok()).unwrap_or_default();
					let expected = [b"show\0--\0", &output[..]].concat();
					self.bytes(entry.day, entry.arguments).ok() != Some(expected)
				})
				.count()
		}
	}

	impl Sandbox {
		fn log_file(&self, name: &str) -> PathBuf {
			self.root().join("log").join(name)
		}

		/// an index file with these records, as an edit or a copy from elsewhere could leave it
		fn write_log_day(&self, day: Date, records: &[Record]) {
			let mut index = Vec::new();
			for record in records {
				index.push(b'\n');
				serde_json::to_writer(&mut index, record).expect("a record");
			}
			fs::write(self.log_file(&format!("{day}.index")), index).expect("written");
		}

		fn logged_commands(&self, day: Date) -> Vec<String> {
			let entries = self.runner().log().entries(day).expect("a readable day");
			entries.into_iter().map(|entry| entry.command).collect()
		}

		/// what the echoes of the log printed, the oldest first, read by somebody who has none of its files open
		fn echoed(&self) -> Vec<String> {
			let (log, entries) = (self.runner().log(), self.entries());
			assert_eq!(log.mixed_up(&entries), 0);
			let outputs = entries.iter().map(|entry| {
				let output = entry.end.expect("an end").output;
				log.bytes(entry.day, output).expect("an output")
			});
			outputs.map(|output| String::from_utf8(output).expect("letters")).collect()
		}

		/// the day and the number of the echo that printed this one word
		fn echo(&self, output: &str) -> (Date, u64) {
			let command = format!("git show -- {output}");
			let mut entries = self.entries().into_iter();
			let entry = entries.find(|entry| entry.without_settings() == command);
			entry.map(|entry| (entry.day, entry.id)).expect("an echo")
		}

		/// the names of the files in the folder of the log
		fn log_files(&self) -> Vec<String> {
			let files = fs::read_dir(self.root().join("log")).expect("the log folder");
			let names = files.map(|file| file.expect("a file").file_name());
			let mut names = names.map(|name| name.into_string().expect("a plain name")).collect::<Vec<_>>();
			names.sort_unstable();
			names
		}

		/// how the commands of the log stand, the newest first
		fn standings(log: &ActivityLog) -> Vec<String> {
			let days = log.days().expect("days").into_iter();
			days.flat_map(|day| log.entries(day).expect("a readable day")).map(|entry| entry.standing().to_string()).collect()
		}
	}

	#[test]
	fn started_test_command_that_reads_file_names_from_its_input_is_copied_with_literal_names() {
		let sandbox = Sandbox::new();
		let repository = sandbox.repository("stars");
		for name in ["*.txt", "a.txt"] {
			fs::write(repository.join(name), "x").expect("write");
		}
		let options = ["add", "--pathspec-from-file=-", "--pathspec-file-nul"];
		let add = Invocation::git(Effect::Writes, &repository, &options).input(b"*.txt".to_vec());
		assert!(sandbox.run(add).succeeded());
		// run again in a terminal without this prefix, the star would take the other file along
		let copied = sandbox.entries().pop().expect("an entry").command;
		assert!(copied.starts_with("GIT_LITERAL_PATHSPECS=1 git add "), "{copied}");
		assert_eq!(sandbox.text(&repository, &["ls-files"]), "*.txt");
	}

	#[test]
	fn without_settings_test_row_starts_with_the_program_whatever_a_setting_holds() {
		let sandbox = Sandbox::with_program("true");
		for value in ["plain", "a b", "it's git x", "'", "\\ '", " git ", ""] {
			let show = Invocation::git(Effect::Writes, sandbox.root(), &["show", "A=1"]);
			sandbox.run(show.setting("some.name", value));
			let entry = sandbox.entries().pop().expect("an entry");
			assert!(entry.command.starts_with("GIT_CONFIG_COUNT=1 "));
			assert_eq!(entry.without_settings(), "git show A=1", "{value:?}");
		}
		// a byte that is no text has a way of its own to be quoted
		let odd = OsStr::from_bytes(b"caf\xE9 'git x");
		let show = Invocation::git(Effect::Writes, sandbox.root(), &["show"]);
		sandbox.run(show.setting("some.name", odd));
		let entry = sandbox.entries().pop().expect("an entry");
		assert_eq!(entry.without_settings(), "git show");
		for whole in ["git", "git commit", ""] {
			assert_eq!(Entry::sample(1, 1, whole).without_settings(), whole);
		}
	}

	#[test]
	fn changes_test_every_start_and_every_end_is_heard_and_nobody_has_to_listen() {
		let sandbox = Sandbox::with_program("true");
		let log = sandbox.runner().log();
		let look = Invocation::git(Effect::Reads, sandbox.root(), &["status"]);
		// far more than one word fits, and none of the commands waits for somebody to hear it
		for _ in 0..3 {
			sandbox.run(look.clone());
		}
		let changes = log.changes();
		assert!(changes.try_recv().is_ok());
		assert!(changes.try_recv().is_err());
		let started = log.started(&look).expect("start written");
		assert!(changes.try_recv().is_ok());
		log.finished(started, Some(0), b"", b"").expect("written");
		assert!(changes.try_recv().is_ok());
		let started = log.started(&look).expect("start written");
		assert!(changes.try_recv().is_ok());
		// whoever waited for this one gave up
		drop(started);
		assert!(changes.try_recv().is_ok());
		assert_eq!(Sandbox::standings(log)[0], "didn't finish");
	}

	#[test]
	fn size_before_test_says_what_clearing_the_same_days_frees() {
		let sandbox = Sandbox::with_program("true");
		let log = sandbox.runner().log();
		let days = [1, 2, 3].map(|before| DAY - before.days());
		for (day, length) in days.into_iter().zip([1000, 200, 30]) {
			for kind in ["index", "data"] {
				let file = sandbox.log_file(&format!("{day}.{kind}"));
				fs::write(file, vec![b'x'; length]).expect("written");
			}
		}
		assert_eq!(log.size_before(days[2]), Ok(0));
		assert_eq!(log.size_before(days[1]), Ok(60));
		let (whole, freed) = (log.size().expect("a size"), log.size_before(days[0]));
		assert_eq!((whole, freed), (2460, Ok(460)));
		log.clear(days[0]).expect("cleared");
		assert_eq!(log.size(), Ok(2000));
	}

	#[test]
	fn open_test_log_is_readable_by_my_user_only() {
		let sandbox = Sandbox::with_program("true");
		let log_folder = sandbox.root().join("log");
		fs::set_permissions(&log_folder, Permissions::from_mode(0o755)).expect("loosened permissions");
		let reopened = ActivityLog::open(&log_folder).expect("log opens");
		reopened.started(&Invocation::git(Effect::Reads, sandbox.root(), &["status"])).expect("start written");
		let mode_of = |path: &Path| fs::metadata(path).expect("metadata").permissions().mode() & 0o777;
		assert_eq!(mode_of(&log_folder), 0o700);
		let files =
			fs::read_dir(&log_folder).expect("log folder").map(|file| file.expect("file").path()).collect::<Vec<_>>();
		assert_eq!(files.len(), 2, "{files:?}");
		for file in files {
			assert_eq!(mode_of(&file), 0o600, "{}", file.display());
		}
	}

	#[test]
	fn entries_test_garbage_lines_do_not_hide_the_rest() {
		let sandbox = Sandbox::with_program("true");
		sandbox.run(Invocation::git(Effect::Reads, sandbox.root(), &["first"]));
		let day = sandbox.entries()[0].day;
		let index = sandbox.root().join(format!("log/{day}.index"));
		let mut damaged = OpenOptions::new().append(true).open(&index).expect("index");
		damaged.write_all(b"\n\xFF\xFE garbage\n\n{}\n[1,2]\n{\"finished\":{\"id\":99}}\n").expect("damage written");
		sandbox.run(Invocation::git(Effect::Reads, sandbox.root(), &["second"]));
		let commands = sandbox.entries().into_iter().map(|entry| (entry.command, entry.end.is_some())).collect::<Vec<_>>();
		assert_eq!(commands, [(String::from("git first"), true), (String::from("git second"), true)]);
	}

	#[test]
	fn entries_test_write_torn_by_a_crash_does_not_swallow_the_next_command() {
		let sandbox = Sandbox::with_program("true");
		sandbox.run(Invocation::git(Effect::Reads, sandbox.root(), &["first"]));
		let day = sandbox.entries()[0].day;
		let index = sandbox.root().join(format!("log/{day}.index"));
		let mut torn = OpenOptions::new().append(true).open(&index).expect("index");
		torn.write_all(b"\n{\"started\":{\"id\":1,\"at\":17").expect("half a line, as a crash leaves it");
		sandbox.run(Invocation::git(Effect::Writes, sandbox.root(), &["second"]));
		let commands = sandbox.entries().into_iter().map(|entry| (entry.command, entry.end.is_some())).collect::<Vec<_>>();
		assert_eq!(commands, [(String::from("git first"), true), (String::from("git second"), true)]);
	}

	#[test]
	fn bytes_test_span_outside_the_file_is_an_error_not_a_crash() {
		let sandbox = Sandbox::with_program("echo output");
		sandbox.run(Invocation::git(Effect::Reads, sandbox.root(), &["first"]));
		let entry = &sandbox.entries()[0];
		let index = sandbox.root().join(format!("log/{}.index", entry.day));
		let honest = String::from_utf8_lossy(&fs::read(&index).expect("index")).into_owned();
		let lying = honest.replace("\"length\":7", "\"length\":18446744073709551615");
		assert_ne!(honest, lying, "The test must really damage the index");
		fs::write(&index, lying).expect("index with a lying span");
		let span = sandbox.entries()[0].end.expect("end").output;
		assert_eq!(sandbox.runner().log().bytes(entry.day, span), Err(LogError::Read(ErrorKind::UnexpectedEof)));
	}

	#[test]
	fn shows_test_search_and_menu_of_folders_can_not_find_what_is_hidden() {
		let sandbox = Sandbox::with_program("true");
		let token = "ghp_16C7e42F292c6912E7710c838347Ae178B4a";
		let folder = sandbox.root().join(token);
		fs::create_dir(&folder).expect("folder");
		let clone = Invocation::git(Effect::Reads, &folder, &["clone"]);
		let clone = clone.operand("https://me:HUNT'ER2@host.example/r.git");
		sandbox.run(clone.expect("an address"));
		let entry = &sandbox.entries()[0];
		assert!(sandbox.log_holds(token.as_bytes()));
		assert!(entry.shown().folder.ends_with("/[removed]"), "{entry:?}");
		// not letter by letter either
		for (search, found) in [
			("H", true),
			("HUNT", false),
			("ER2", false),
			("me:h", false),
			("ghp_", false),
			("16C7", false),
			("me:[removed]@host", true),
		] {
			let filter = Filter::new(search, None, false);
			assert_eq!(filter.shows(entry), found, "{search}");
		}
	}

	#[test]
	fn started_test_setting_of_one_command_is_copied_with_it_and_shows_no_secret() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("copied setting");
		// a name and a value with everything in them that a shell would take for something else, and a value in
		// which zsh alone finds the name of a program
		let name = "branch.a=b c'd.mergeoptions";
		for value in ["it's; here $HOME", "a:=ls"] {
			let get = Invocation::git(Effect::Reads, &folder, &["config", "--get"]).operand(name);
			sandbox.runner().log().started(&get.expect("a name").setting(name, value)).expect("start written");
			let copied = sandbox.entries().pop().expect("an entry").command;
			// pasted into the shell of a mac, with the real git, the command reads the setting it was given
			let zsh = Sandbox::with_git(PathBuf::from("/bin/zsh"));
			let script = format!("cd '{}' && {copied}", folder.display());
			let printed = zsh.run(Invocation::git(Effect::Reads, zsh.root(), &["-f"]).option("-c", script));
			assert_eq!(String::from_utf8_lossy(&printed.output), format!("{value}\n"), "{copied}");
		}
		// a token in a value is as secret as one among the words of the command
		let token = "ghp_16C7e42F292c6912E7710c838347Ae178B4a";
		let fetch = Invocation::git(Effect::Reads, &folder, &["status"]);
		let address = format!("https://user:{token}@example.com/repository.git");
		sandbox.run(fetch.setting("remote.origin.url", address));
		let entry = sandbox.entries().pop().expect("an entry");
		assert!(entry.command.contains("GIT_CONFIG_KEY_0=remote.origin.url"), "{}", entry.command);
		assert!(entry.removed);
		assert!(sandbox.log_holds(token.as_bytes()));
		assert!(!sandbox.log_shows(token.as_bytes()));
	}

	#[test]
	fn started_test_copied_command_means_the_same_in_the_shell_of_a_mac() {
		let sandbox = Sandbox::with_git(PathBuf::from("/bin/zsh"));
		let names = [
			"=ls",
			"~",
			"a=~",
			"=",
			"%1",
			"a^b",
			"#x",
			"[a]",
			"{a,b}",
			"!x",
			"",
			"*",
			"$HOME",
			"it's",
			"\\",
			"+x",
			"-",
			"a\nb",
			"a\tb",
			"\u{1b}[31m",
			"ünï",
		]
		.map(str::as_bytes);
		let mut wrong = Vec::new();
		for name in names.into_iter().chain([&b"caf\xe9 \xff'\\"[..]]) {
			let add = Invocation::git(Effect::Reads, sandbox.root(), &["add"]);
			sandbox.runner().log().started(&add.paths([OsStr::from_bytes(name)])).expect("start written");
			let copied = sandbox.entries().pop().expect("an entry").command;
			// a function stands in for git and prints the arguments that the shell hands over
			let script = format!("git() {{ printf '%s\\0' \"$@\" }}\n{copied}");
			let printed = sandbox.run(Invocation::git(Effect::Reads, sandbox.root(), &["-f"]).option("-c", script)).output;
			// a control character in the copied text would act on the terminal instead of being a part of the name
			if printed != [b"add\0--\0", name, b"\0"].concat() || copied.contains(char::is_control) {
				wrong.push((copied, String::from_utf8_lossy(&printed).into_owned()));
			}
		}
		assert_eq!(wrong, []);
	}

	#[test]
	fn record_test_two_running_apps_do_not_mix_up_their_outputs() {
		let sandbox = Sandbox::with_program("true");
		let folder = sandbox.root().join("log");
		let first = ActivityLog::open(&folder).expect("log opens");
		// identifiers start at the current microsecond, so this keeps the two apart
		thread::sleep(Duration::from_millis(20));
		let second = ActivityLog::open(&folder).expect("log opens");
		thread::scope(|scope| {
			scope.spawn(|| first.log_echoes("first"));
			scope.spawn(|| second.log_echoes("second"));
		});
		let entries = sandbox.entries();
		assert_eq!(entries.len(), 600);
		assert_eq!(sandbox.runner().log().mixed_up(&entries), 0);
	}

	#[test]
	fn started_test_line_is_in_its_file_when_the_call_returns_and_an_app_that_is_killed_loses_none() {
		let sandbox = Sandbox::with_program("true");
		let log = ActivityLog::open(&sandbox.root().join("log")).expect("log opens");
		for number in 0..100 {
			let name = format!("probe-{number}");
			let show = Invocation::git(Effect::Reads, sandbox.root(), &["show"]).paths([&name]);
			let started = log.started(&show).expect("start written");
			// read by its name, as another program reads it, while the log has the file open
			let index = sandbox.log_file(&format!("{}.index", started.day));
			let index = fs::read(index).expect("an index");
			let newest = index.rsplit(|byte| *byte == b'\n').next();
			let newest = serde_json::from_slice::<Record>(newest.expect("a line"));
			let Ok(Record::Started(entry)) = newest else { panic!("the last line is no start: {name}") };
			assert!(entry.command.ends_with(&name), "{}", entry.command);
			// a command that is killed together with the app
			mem::forget(started);
		}
		// a killed app closes no file itself and hands over nothing that it still held back
		mem::forget(log);
		let arguments = sandbox.entries().into_iter().map(|entry| {
			let log = sandbox.runner().log();
			log.bytes(entry.day, entry.arguments).expect("arguments")
		});
		let expected = (0..100).map(|number| format!("show\0--\0probe-{number}").into_bytes());
		assert_eq!(arguments.collect::<Vec<_>>(), expected.collect::<Vec<_>>());
	}

	#[test]
	fn started_test_command_reads_its_own_start_from_the_file_however_many_went_before() {
		let sandbox = Sandbox::with_program("cat \"$(dirname \"$0\")\"/log/*.index");
		for number in 0..5 {
			let name = format!("probe-{number}");
			let show = Invocation::git(Effect::Reads, sandbox.root(), &["show"]).paths([&name]);
			let seen = String::from_utf8(sandbox.run(show).output).expect("letters");
			// its own start, and the end of every command before it and not yet its own
			assert_eq!(seen.matches("{\"started\":").count(), number + 1, "{seen}");
			assert_eq!(seen.matches("{\"finished\":").count(), number, "{seen}");
			assert!(seen.contains(&name), "{seen}");
		}
	}

	#[test]
	fn record_test_file_that_was_removed_or_replaced_since_takes_no_record_out_of_sight() {
		let sandbox = Sandbox::with_program("true");
		let folder = sandbox.root().join("log");
		let log = ActivityLog::open(&folder).expect("log opens");
		let files = || {
			let files = fs::read_dir(&folder).expect("the log folder");
			let files = files.map(|file| file.expect("a file").path());
			files.collect::<Vec<_>>()
		};
		log.log_echo("first");
		assert_eq!(files().len(), 2);
		// as the keep-time of another running app removes a day
		for file in files() {
			fs::remove_file(file).expect("removed");
		}
		log.log_echo("after a removal");
		assert_eq!(sandbox.echoed(), ["after a removal"]);
		// as clear in the window of another running app
		let other_app = ActivityLog::open(&folder).expect("log opens");
		assert_eq!(other_app.clear(Date::MAX), Ok(()));
		log.log_echo("after the clear of another app");
		assert_eq!(sandbox.echoed(), ["after the clear of another app"]);
		// as a backup that is put back, or anything else that saves a file by giving a new one its name
		for file in files() {
			let copy = folder.join("copy");
			fs::copy(&file, &copy).expect("copied");
			fs::rename(copy, file).expect("replaced");
		}
		log.log_echo("after a replacement");
		assert_eq!(sandbox.echoed(), ["after the clear of another app", "after a replacement"]);
		assert_eq!(log.clear(Date::MAX), Ok(()));
		log.log_echo("after my own clear");
		assert_eq!(sandbox.echoed(), ["after my own clear"]);
		// and what is made anew is as private as what was there
		let modes = files().into_iter().map(|file| {
			let mode = fs::metadata(file).expect("a file").permissions().mode();
			mode & 0o777
		});
		assert_eq!(modes.collect::<Vec<_>>(), [0o600, 0o600]);
	}

	#[test]
	fn record_test_file_that_was_closed_to_everybody_since_takes_the_record_under_its_name() {
		let sandbox = Sandbox::with_program("true");
		let folder = sandbox.root().join("log");
		let log = ActivityLog::open(&folder).expect("log opens");
		log.log_echo("first");
		let files = fs::read_dir(&folder).expect("the log folder");
		let files = files.map(|file| file.expect("a file").path());
		let files = files.collect::<Vec<_>>();
		for mode in [0o000, 0o600] {
			for file in &files {
				fs::set_permissions(file, Permissions::from_mode(mode)).expect("a mode");
			}
			log.log_echo(&format!("under mode {mode:o}"));
		}
		assert_eq!(sandbox.echoed(), ["first", "under mode 0", "under mode 600"]);
	}

	#[test]
	fn record_test_first_record_after_midnight_goes_to_the_files_of_the_new_day() {
		let sandbox = Sandbox::with_program("true");
		let log = sandbox.runner().log();
		let next = DAY.tomorrow().expect("a day");
		// the last one is the end of a command that began before midnight
		for (id, day) in [(1, DAY), (2, DAY), (3, next), (4, next), (5, DAY)] {
			let name = format!("command {id}");
			let writing = log.writing.lock().expect("a lock");
			let written = log.record(writing, day, [name.as_bytes(), b""], |[arguments, input]| {
				Record::Started(Entry { arguments, input, ..Entry::sample(id, id as i64, &name) })
			});
			assert_eq!(written, Ok(()));
		}
		let listed = |day| {
			let entries = log.entries(day).expect("a readable day").into_iter();
			let listed = entries.map(|entry| {
				let arguments = log.bytes(day, entry.arguments).expect("arguments");
				(entry.command, String::from_utf8(arguments).expect("letters"))
			});
			listed.collect::<Vec<_>>()
		};
		let named = |ids: &[u64]| {
			let names = ids.iter().map(|id| format!("command {id}"));
			names.map(|name| (name.clone(), name)).collect::<Vec<_>>()
		};
		assert_eq!(listed(DAY), named(&[5, 2, 1]));
		assert_eq!(listed(next), named(&[4, 3]));
	}

	#[test]
	fn started_test_first_command_of_a_day_lets_go_of_the_days_that_are_older_than_the_log_is_kept() {
		let today = ZonedDateTime::now().date();
		let ago = |days: &[i64]| Vec::from_iter(days.iter().map(|days| today - days.days()));
		let every = [29, 30, 31, 89, 90, 91, 364, 400];
		for (told, left) in [
			(Some(Some(Age::Month)), &[0, 29, 30][..]),
			(Some(Some(Age::Quarter)), &[0, 29, 30, 31, 89, 90]),
			(Some(Some(Age::Year)), &[0, 29, 30, 31, 89, 90, 91, 364]),
			// forever, and a log that nobody told for how long it is kept
			(Some(None), &[0, 29, 30, 31, 89, 90, 91, 364, 400]),
			(None, &[0, 29, 30, 31, 89, 90, 91, 364, 400]),
		] {
			let sandbox = Sandbox::with_program("true");
			let log = sandbox.runner().log();
			for day in ago(&every) {
				fs::write(sandbox.log_file(&format!("{day}.index")), "\n").expect("written");
				fs::write(sandbox.log_file(&format!("{day}.data")), "").expect("written");
			}
			if let Some(kept) = told {
				log.keep_for(move || kept);
			}
			// nothing goes before a command is added
			assert_eq!(log.days(), Ok(ago(&every)));
			log.log_echo("first");
			assert_eq!(log.days(), Ok(ago(left)), "{told:?}");
			// with the days go their outputs, and the command that was added is whole
			assert_eq!(sandbox.log_files().len(), left.len() * 2, "{told:?}");
			assert_eq!(sandbox.echoed(), ["first"]);
		}
	}

	#[test]
	fn record_test_only_the_first_entry_of_a_day_looks_at_the_folder_for_days_that_are_too_old() {
		let sandbox = Sandbox::with_program("true");
		let log = sandbox.runner().log();
		let asked = Arc::new(AtomicUsize::new(0));
		let count = Arc::clone(&asked);
		log.keep_for(move || {
			count.fetch_add(1, Ordering::Relaxed);
			Some(Age::Month)
		});
		let (before, old) = (DAY - 1.day(), DAY - 31.days());
		let plant = || fs::write(sandbox.log_file(&format!("{old}.index")), "\n").expect("written");
		plant();
		assert_eq!(log.start_on(DAY, 1), Ok(()));
		assert_eq!(asked.load(Ordering::Relaxed), 1);
		assert_eq!(log.days(), Ok(vec![DAY]));
		// a day that is too old and turns up later stays for as long as nobody lists the folder
		plant();
		for id in 2..200 {
			assert_eq!(log.start_on(DAY, id), Ok(()));
		}
		// the end of a command that began before midnight is written to its own day, which is no new one
		assert_eq!(log.start_on(before, 200), Ok(()));
		assert_eq!(log.start_on(DAY, 201), Ok(()));
		assert_eq!(asked.load(Ordering::Relaxed), 1);
		assert_eq!(log.days(), Ok(vec![DAY, before, old]));
		let next = DAY.tomorrow().expect("a day");
		assert_eq!(log.start_on(next, 202), Ok(()));
		assert_eq!(asked.load(Ordering::Relaxed), 2);
		assert_eq!(log.days(), Ok(vec![next, DAY, before]));
		assert_eq!(log.entries(DAY).map(|entries| entries.len()), Ok(200));
	}

	#[test]
	fn record_test_day_that_is_too_old_keeps_the_line_of_a_command_that_still_runs() {
		let sandbox = Sandbox::with_program("true");
		let log = sandbox.runner().log();
		log.keep_for(|| Some(Age::Month));
		// a clone that began before the clock was set forward, and one of that day that is over
		let old = DAY - 40.days();
		let records = [1, 2].map(|id| Record::Started(Entry::sample(id, 1, "clone")));
		sandbox.write_log_day(old, &records);
		fs::write(sandbox.log_file(&format!("{old}.data")), "").expect("written");
		log.writing.lock().expect("a lock").running.insert((old, 1));
		let started = Started {
			id: 1,
			day: old,
			at: Instant::now(),
			writing: Arc::clone(&log.writing),
			changed: log.changes.0.clone(),
		};
		assert_eq!(log.start_on(DAY, 3), Ok(()));
		assert_eq!(log.days(), Ok(vec![DAY, old]));
		let standings = |day| {
			let entries = log.entries(day).expect("a readable day").into_iter();
			Vec::from_iter(entries.map(|entry| (entry.id, entry.standing().to_string())))
		};
		assert_eq!(standings(old), [(1, String::from("running"))]);
		// its end is written to the day that is too old, which stays for it
		assert_eq!(log.finished(started, Some(3), b"late", b""), Ok(()));
		assert_eq!(standings(old), [(1, String::from("exit code 3"))]);
		// and goes with the first entry of the next day
		assert_eq!(log.start_on(DAY.tomorrow().expect("a day"), 4), Ok(()));
		assert_eq!(log.days().map(|days| days.contains(&old)), Ok(false));
	}

	#[test]
	fn record_test_folder_that_can_not_be_listed_takes_the_entry_all_the_same() {
		let sandbox = Sandbox::with_program("true");
		let log = sandbox.runner().log();
		log.keep_for(|| Some(Age::Month));
		let old = DAY - 31.days();
		fs::write(sandbox.log_file(&format!("{old}.index")), "\n").expect("written");
		let folder = sandbox.root().join("log");
		// files in it can be written by their names, and nobody can read which ones there are
		fs::set_permissions(&folder, Permissions::from_mode(0o300)).expect("a closed folder");
		let written = log.start_on(DAY, 1);
		fs::set_permissions(&folder, Permissions::from_mode(0o700)).expect("an open folder");
		assert_eq!(written, Ok(()));
		assert_eq!(log.days(), Ok(vec![DAY, old]));
		assert_eq!(log.entries(DAY).map(|entries| entries.len()), Ok(1));
	}

	#[test]
	fn entries_test_newest_command_comes_first_whatever_the_order_in_the_file() {
		let sandbox = Sandbox::with_program("true");
		let starts = [(1, 500, "e"), (2, 100, "a"), (3, 300, "c"), (4, 300, "d")];
		let records = starts.map(|(id, at, name)| Record::Started(Entry::sample(id, at, name)));
		sandbox.write_log_day(DAY, &records);
		// of two commands in the same instant, the one written last is the newer one
		assert_eq!(sandbox.logged_commands(DAY), ["e", "d", "c", "a"]);
	}

	#[test]
	fn entries_test_end_belongs_to_its_command_wherever_its_line_stands() {
		let sandbox = Sandbox::with_program("true");
		let finished = |id| Record::Finished { id, removed: id == 2, end: End::sample(id * 10) };
		sandbox.write_log_day(
			DAY,
			&[
				finished(2),
				Record::Started(Entry::sample(1, 1, "a")),
				finished(99),
				Record::Started(Entry::sample(2, 2, "b")),
				Record::Started(Entry::sample(3, 3, "c")),
				finished(1),
			],
		);
		let log = sandbox.runner().log();
		let ends = log.entries(DAY).expect("a readable day").into_iter();
		let ends = ends.map(|entry| (entry.command, entry.removed, entry.end));
		assert_eq!(
			ends.collect::<Vec<_>>(),
			[
				(String::from("c"), false, None),
				(String::from("b"), true, Some(End::sample(20))),
				(String::from("a"), false, Some(End::sample(10))),
			]
		);
	}

	#[test]
	fn entries_test_day_with_200_000_commands_is_read_without_quadratic_work() {
		let sandbox = Sandbox::with_program("true");
		let count = 200_000;
		let command = "git status --porcelain=v2 -z --branch --untracked-files=all";
		// every start stands before every end, which is the worst case for a search from line to line
		let starts = (0..count).map(|id| Record::Started(Entry::sample(id, id as i64, command)));
		let ends = (0..count).map(|id| Record::Finished { id, removed: false, end: End::sample(id) });
		sandbox.write_log_day(DAY, &starts.chain(ends).collect::<Vec<_>>());
		let started = Instant::now();
		let entries = sandbox.runner().log().entries(DAY).expect("a readable day");
		let reading = started.elapsed();
		let filter = Filter::new("PORCELAIN=V2", None, false);
		let shown = entries.iter().filter(|entry| filter.shows(entry)).count();
		assert_eq!(shown, 200_000);
		assert!(entries.iter().all(|entry| entry.end == Some(End::sample(entry.id))));
		// quadratic work would take minutes, so this bound is far from a timing test
		assert!(reading.as_secs() < 40, "reading took {reading:?}");
	}

	#[test]
	fn entries_test_line_of_100_megabytes_is_complete_and_hides_nothing() {
		let sandbox = Sandbox::with_program("true");
		let long = "x".repeat(100_000_000);
		sandbox.write_log_day(
			DAY,
			&[Record::Started(Entry::sample(1, 1, "before")), Record::Started(Entry::sample(2, 2, &long))],
		);
		let index = sandbox.log_file(&format!("{DAY}.index"));
		let mut index = OpenOptions::new().append(true).open(index).expect("index");
		// the same length once more, this time as a line that is no record
		index.write_all(b"\n").expect("written");
		index.write_all(long.as_bytes()).expect("written");
		index.write_all(b"\n").expect("written");
		let after = Record::Started(Entry::sample(3, 3, "after"));
		serde_json::to_writer(&mut index, &after).expect("written");
		let commands = sandbox.logged_commands(DAY);
		assert_eq!(commands.len(), 3);
		assert_eq!([&commands[0], &commands[2]], ["after", "before"]);
		assert!(commands[1] == long, "the long command is not complete");
	}

	#[test]
	fn entries_test_random_damage_never_ends_the_app() {
		let sandbox = Sandbox::with_program("echo output");
		sandbox.run(Invocation::git(Effect::Reads, sandbox.root(), &["first"]));
		let day = sandbox.entries()[0].day;
		let index = sandbox.log_file(&format!("{day}.index"));
		let honest = fs::read(&index).expect("index");
		let mut random = Random(7);
		for _ in 0..3000 {
			let mut damaged = honest.clone();
			for _ in 0..=random.next() % 4 {
				let place = random.next() as usize % damaged.len();
				damaged[place] = b"0123456789\"{}[]:,-\n\0\xFF"[random.next() as usize % 21];
			}
			damaged.truncate(1 + random.next() as usize % damaged.len());
			fs::write(&index, damaged).expect("written");
			let log = sandbox.runner().log();
			for entry in log.entries(day).expect("a readable day") {
				let ends = entry.end.iter().flat_map(|end| [end.output, end.errors]);
				for span in ends.chain([entry.arguments, entry.input]) {
					if let Ok(bytes) = log.bytes(day, span) {
						assert_eq!(bytes.len() as u64, span.length());
					}
				}
			}
		}
	}

	#[test]
	fn standing_test_running_command_is_not_reported_as_one_that_did_not_finish() {
		let sandbox = Sandbox::with_program("true");
		let log = sandbox.runner().log();
		let fetch = Invocation::git(Effect::Writes, sandbox.root(), &["fetch"]);
		let started = log.started(&fetch).expect("start written");
		assert_eq!(Sandbox::standings(log), ["running"]);
		log.finished(started, Some(1), b"", b"").expect("end written");
		assert_eq!(Sandbox::standings(log), ["exit code 1"]);
		// a cancelled command is dropped before its end is written
		drop(log.started(&fetch).expect("start written"));
		assert_eq!(Sandbox::standings(log), ["didn't finish", "exit code 1"]);
		let started = log.started(&fetch).expect("start written");
		log.finished(started, None, b"", b"").expect("end written");
		assert_eq!(Sandbox::standings(log), ["stopped or not started", "didn't finish", "exit code 1"]);
	}

	#[test]
	fn standing_test_command_that_a_crash_cut_off_did_not_finish_in_the_next_session() {
		let sandbox = Sandbox::with_program("true");
		let push = Invocation::git(Effect::Writes, sandbox.root(), &["push"]);
		sandbox.run(push.clone());
		// a killed app never gets to clean up
		mem::forget(sandbox.runner().log().started(&push).expect("written"));
		let next_session = ActivityLog::open(&sandbox.root().join("log")).expect("log opens");
		assert_eq!(Sandbox::standings(&next_session), ["didn't finish", "exit code 0"]);
	}

	#[test]
	fn standing_test_reading_while_commands_run_never_calls_one_unfinished() {
		let sandbox = Sandbox::with_program("true");
		let log = sandbox.runner().log();
		let status = Invocation::git(Effect::Reads, sandbox.root(), &["status"]);
		thread::scope(|scope| {
			let running = scope.spawn(|| {
				for _ in 0..3000 {
					let started = log.started(&status).expect("start written");
					log.finished(started, Some(0), b"", b"").expect("end written");
				}
			});
			while !running.is_finished() {
				for day in log.days().expect("days") {
					for entry in log.entries(day).expect("a readable day") {
						assert_ne!(entry.standing(), Standing::Unfinished);
					}
				}
			}
		});
	}

	#[test]
	fn days_test_only_the_names_that_the_log_gives_count_as_days() {
		let sandbox = Sandbox::with_program("true");
		for name in [
			"2026-12-25.index",
			"2025-01-31.index",
			"2026-02-01.index",
			// each of these would list a day twice or list one that can't be opened
			"20261225.index",
			"2026-12-24T10:00.index",
			"2026-12-23.index.bak",
			"2026-12-22.INDEX",
			"2026-12-21 copy.index",
			"2026-02-30.index",
			"2026-12-20.data",
			".index",
			"index",
		] {
			fs::write(sandbox.log_file(name), "").expect("written");
		}
		assert_eq!(sandbox.runner().log().days(), Ok(vec![DAY, date(2026, 2, 1), date(2025, 1, 31)]));
	}

	#[test]
	fn bytes_test_pieces_make_up_the_whole_output_and_nothing_else() {
		let sandbox = Sandbox::with_program("printf 'left out'");
		sandbox.run(Invocation::git(Effect::Reads, sandbox.root(), &["before"]));
		let output = Random(3).bytes(&(0..=255).collect::<Vec<u8>>(), 10_007);
		let log = sandbox.runner().log();
		let show = Invocation::git(Effect::Reads, sandbox.root(), &["show"]);
		let started = log.started(&show).expect("start written");
		log.finished(started, Some(0), &output, b"errors").expect("end written");
		let entry = sandbox.entries().pop().expect("an entry");
		let span = entry.end.expect("an end").output;
		assert_eq!(span.length(), 10_007);
		let piece = |from, length| log.bytes(entry.day, span.piece(from, length));
		let mut joined = Vec::new();
		for from in (0..span.length()).step_by(1000) {
			joined.extend(piece(from, 1000).expect("a piece"));
		}
		assert!(joined == output, "the pieces are not the output");
		// behind the end there is nothing, also not what another part of the entry holds
		assert_eq!(piece(10_007, 1000), Ok(Vec::new()));
		assert_eq!(piece(u64::MAX, u64::MAX), Ok(Vec::new()));
	}

	#[test]
	fn bytes_test_piece_of_an_output_larger_than_4_gigabytes_is_read_alone() {
		let sandbox = Sandbox::with_program("true");
		let size = 5_000_000_000;
		// a file with a hole takes no room on the disk
		let data = File::create(sandbox.log_file(&format!("{DAY}.data"))).expect("data");
		data.set_len(size).expect("a large file");
		data.write_all_at(b"the end", size - 7).expect("written");
		let span = Span { offset: 0, length: size, file: data.metadata().expect("metadata").ino() };
		let log = sandbox.runner().log();
		assert_eq!(log.bytes(DAY, span.piece(size - 9, 1_000_000)), Ok(b"\0\0the end".to_vec()));
	}

	#[test]
	fn bytes_test_data_that_was_cut_off_is_shown_up_to_the_cut() {
		let sandbox = Sandbox::with_program("printf 0123456789");
		sandbox.run(Invocation::git(Effect::Reads, sandbox.root(), &["show"]));
		let entry = sandbox.entries().pop().expect("an entry");
		let span = entry.end.expect("an end").output;
		let file = sandbox.log_file(&format!("{}.data", entry.day));
		let data = OpenOptions::new().write(true).open(&file).expect("data");
		let length = data.metadata().expect("metadata").len();
		data.set_len(length - 4).expect("cut off");
		let log = sandbox.runner().log();
		assert_eq!(log.bytes(entry.day, span.piece(0, 6)), Ok(b"012345".to_vec()));
		let missing = Err(LogError::Read(ErrorKind::UnexpectedEof));
		assert_eq!(log.bytes(entry.day, span.piece(6, 4)), missing);
		assert_eq!(log.bytes(entry.day, span), missing);
		// an edited index can name a place that no file has, or more bytes than the memory can hold
		for (offset, length) in [(u64::MAX, 10), (0, 1 << 60)] {
			let nowhere = Span { offset, length, ..span }.piece(5, u64::MAX);
			assert_eq!(log.bytes(entry.day, nowhere), missing);
		}
		// without the file the commands are still listed
		fs::remove_file(&file).expect("removed");
		assert_eq!(sandbox.logged_commands(entry.day), ["git show"]);
		assert_eq!(log.bytes(entry.day, span), Err(LogError::Read(ErrorKind::NotFound)));
	}

	#[test]
	fn shows_test_search_looks_at_the_command_and_the_folder_and_past_upper_case() {
		let entry = Entry {
			folder: String::from("/Users/me/Über uns"),
			..Entry::sample(1, 1, "git commit '--message=Fix 100% of [it]\nSecond line'")
		};
		for (search, found) in [
			("", true),
			("COMMIT", true),
			("über UNS", true),
			("100% of [IT]", true),
			("second", true),
			(".*", false),
			// the words count, in any order, and not the space around them
			("commit  ", true),
			("second COMMIT \u{fc}ber", true),
			("commit third", false),
			// the end of one and the start of the other are not one text
			("unsgit", false),
		] {
			let filter = Filter::new(search, None, false);
			assert_eq!(filter.shows(&entry), found, "{search:?}");
		}
	}

	#[test]
	fn forgiving_test_typo_lists_the_command_and_a_hidden_password_is_still_not_found() {
		let clone = "git clone https://me:hunter2@example.com/r.git";
		let entry = Entry::sample(1, 1, clone);
		assert!(entry.shown().command.contains("[removed]"));
		let forgiving = |search: &str| Filter::new(search, None, false).forgiving();
		for (search, found) in [("cloen", true), ("huntre2", false), ("hunter", false)] {
			let filter = forgiving(search).expect("a word that is long enough");
			assert_eq!(filter.shows(&entry), found, "{search}");
			assert!(!Filter::new(search, None, false).shows(&entry), "{search}");
		}
		// nothing more could be listed for these
		assert_eq!(forgiving("git"), None);
		assert_eq!(forgiving(""), None);
	}

	#[test]
	fn shows_test_repository_is_found_by_its_folder_as_the_log_wrote_it() {
		let sandbox = Sandbox::with_program("true");
		let folders = [
			sandbox.root().join("app"),
			sandbox.root().join("app 2"),
			sandbox.root().join("app/inside"),
			sandbox.root().join("APP"),
			// names that the log can't hold as they are
			sandbox.root().join(OsStr::from_bytes(b"odd \xFF\n name")),
			sandbox.root().join("ghp_16C7e42F292c6912E7710c838347Ae178B4a"),
		];
		let log = sandbox.runner().log();
		for folder in &folders {
			let status = Invocation::git(Effect::Reads, folder, &["status"]);
			drop(log.started(&status).expect("start written"));
		}
		let entries = sandbox.entries();
		for (number, folder) in folders.iter().enumerate() {
			// asked for by the folder of a repository, or by what another entry says
			for wanted in [folder.as_path(), Path::new(&entries[number].folder)] {
				let filter = Filter::new("", Some(wanted), false);
				let shown = entries.iter().map(|entry| filter.shows(entry));
				let expected = (0..folders.len()).map(|other| other == number);
				assert_eq!(shown.collect::<Vec<_>>(), expected.collect::<Vec<_>>(), "{wanted:?}");
			}
		}
	}

	#[test]
	fn shows_test_commands_that_only_read_are_hidden_and_stay_in_the_log() {
		let sandbox = Sandbox::with_program("true");
		for (effect, option) in [(Effect::Reads, "status"), (Effect::Writes, "commit"), (Effect::Reads, "log")] {
			sandbox.run(Invocation::git(effect, sandbox.root(), &[option]));
		}
		let shown = |filter: Filter| {
			let entries = sandbox.entries().into_iter();
			entries.filter(|entry| filter.shows(entry)).map(|entry| entry.command).collect::<Vec<_>>()
		};
		assert_eq!(shown(Filter::new("", None, true)), ["git commit"]);
		assert_eq!(shown(Filter::default()), ["git status", "git commit", "git log"]);
		// all parts of a filter count at once
		let root = Some(sandbox.root());
		assert_eq!(shown(Filter::new("log", root, true)), Vec::<String>::new());
		assert_eq!(shown(Filter::new("log", root, false)), ["git log"]);
	}

	#[test]
	fn size_test_counts_every_file_of_the_log_and_no_other() {
		let sandbox = Sandbox::with_program("true");
		let log = sandbox.runner().log();
		assert_eq!(log.size(), Ok(0));
		for (name, length) in [
			("2026-12-25.index", 5),
			("2026-12-25.data", 70),
			// an output can lose the index it belongs to and still takes room
			("2026-12-24.data", 900),
			("notes.txt", 10_000),
			("20261225.data", 10_000),
		] {
			fs::write(sandbox.log_file(name), "x".repeat(length)).expect("written");
		}
		assert_eq!(log.size(), Ok(975));
	}

	#[test]
	fn size_test_what_a_killed_app_left_of_a_cut_takes_room_too() {
		let sandbox = Sandbox::with_program("true");
		for (name, length) in [
			("2026-12-25.index.new", 4),
			("2026-12-25.data.new", 30),
			("2026-12-25.data.newer", 500),
			("2026-12-25.new", 5_000),
		] {
			fs::write(sandbox.log_file(name), "x".repeat(length)).expect("written");
		}
		assert_eq!(sandbox.runner().log().size(), Ok(34));
	}

	#[test]
	fn clear_test_removes_the_days_before_a_date_and_nothing_else() {
		let sandbox = Sandbox::with_program("true");
		for name in [
			"2025-12-31.index",
			"2025-12-31.data",
			"2026-12-23.data",
			"2026-12-24.index",
			"2026-12-25.index",
			"2026-12-25.data",
			"2026-12-26.index",
			"notes.txt",
			"20240101.index",
		] {
			fs::write(sandbox.log_file(name), "").expect("written");
		}
		let left = || {
			let files = fs::read_dir(sandbox.root().join("log")).expect("log folder");
			let names = files.map(|file| file.expect("a file").file_name());
			let mut names = names.map(|name| name.into_string().expect("a plain name")).collect::<Vec<_>>();
			names.sort_unstable();
			names
		};
		// the log is kept forever, so opening it takes nothing away
		let log = ActivityLog::open(&sandbox.root().join("log")).expect("log opens");
		assert_eq!(left().len(), 9);
		assert_eq!(log.clear(DAY), Ok(()));
		assert_eq!(left(), ["20240101.index", "2026-12-25.data", "2026-12-25.index", "2026-12-26.index", "notes.txt"]);
	}

	#[test]
	fn clear_test_command_that_runs_meanwhile_ends_without_harm() {
		let sandbox = Sandbox::with_program("printf output");
		let log = sandbox.runner().log();
		let fetch = Invocation::git(Effect::Writes, sandbox.root(), &["fetch"]);
		let started = log.started(&fetch).expect("start written");
		let day = started.day;
		assert_eq!(log.clear(day.tomorrow().expect("a day")), Ok(()));
		// this app still waits for it, so its line stays and gets its end
		assert_eq!(Sandbox::standings(log), ["running"]);
		assert_eq!(log.finished(started, Some(0), b"late", b""), Ok(()));
		assert_eq!(sandbox.logged_commands(day), ["git fetch"]);
		sandbox.run(fetch);
		let outputs = sandbox.entries().into_iter().map(|entry| {
			let output = entry.end.expect("an end").output;
			log.bytes(entry.day, output).expect("an output")
		});
		assert_eq!(outputs.collect::<Vec<_>>(), [&b"late"[..], b"output"]);
		for name in [format!("{day}.index"), format!("{day}.data")] {
			let mode = fs::metadata(sandbox.log_file(&name)).expect("a file");
			assert_eq!(mode.permissions().mode() & 0o777, 0o600, "{name}");
		}
	}

	#[test]
	fn clear_test_commands_logged_meanwhile_keep_their_own_outputs() {
		let sandbox = Sandbox::with_program("true");
		let log = sandbox.runner().log();
		thread::scope(|scope| {
			let writers = ["first", "second", "third", "fourth"].map(|name| scope.spawn(move || log.log_echoes(name)));
			while !writers.iter().all(|writer| writer.is_finished()) {
				assert_eq!(log.clear(Date::MAX), Ok(()));
				for day in log.days().expect("days") {
					let entries = log.entries(day).expect("a readable day");
					assert_eq!(log.mixed_up(&entries), 0);
				}
			}
		});
	}

	#[test]
	fn clear_test_day_that_stays_listed_keeps_its_data() {
		let sandbox = Sandbox::with_program("true");
		// the folder gives its files in no certain order, so one day alone could pass by luck
		for day in DAY.series(1.day()).take(20) {
			let data = sandbox.log_file(&format!("{day}.data"));
			fs::write(&data, "output").expect("written");
			// a folder in its place is an index that can't be removed
			let index = sandbox.log_file(&format!("{day}.index"));
			fs::create_dir(&index).expect("a folder");
			assert_eq!(sandbox.runner().log().clear(Date::MAX), Err(LogError::Write(ErrorKind::PermissionDenied)));
			assert!(data.exists(), "{day} is listed without its data");
			fs::remove_file(data).expect("removed");
			fs::remove_dir(index).expect("removed");
		}
	}

	#[test]
	fn finished_test_time_to_store_a_large_output_is_not_counted_as_the_command() {
		let sandbox = Sandbox::with_program("true");
		let log = sandbox.runner().log();
		let output = b"a line of an output\n".repeat(1_000_000);
		let clock = Instant::now();
		let show = Invocation::git(Effect::Reads, sandbox.root(), &["show"]);
		let started = log.started(&show).expect("start written");
		let took = clock.elapsed();
		log.finished(started, Some(0), &output, b"").expect("end written");
		let end = sandbox.entries().pop().and_then(|entry| entry.end);
		let logged = Duration::from_millis(end.expect("an end").milliseconds);
		// the margin is for a mac under load
		assert!(logged < took + Duration::from_millis(500), "a command that ran for {took:?} is listed with {logged:?}");
	}

	#[test]
	fn clear_test_command_that_ends_afterwards_brings_no_empty_day_back() {
		let sandbox = Sandbox::with_program("true");
		let log = sandbox.runner().log();
		// as a clone that started before midnight and still runs when i clear the days before today
		let clone = Invocation::git(Effect::Writes, sandbox.root(), &["clone"]);
		let started = log.started(&clone).expect("start written");
		let day = started.day;
		assert_eq!(log.clear(day.tomorrow().expect("a day")), Ok(()));
		log.finished(started, Some(0), b"output", b"").expect("end written");
		let mut empty = log.days().expect("days");
		empty.retain(|day| log.entries(*day).expect("a readable day").is_empty());
		assert_eq!(empty, []);
	}

	#[test]
	fn size_test_clearing_at_the_same_time_is_no_failure() {
		let sandbox = Sandbox::with_program("true");
		let log = sandbox.runner().log();
		let days = DAY.series(1.day()).take(200).collect::<Vec<_>>();
		thread::scope(|scope| {
			let clearing = scope.spawn(|| {
				for _ in 0..20 {
					for day in &days {
						sandbox.write_log_day(*day, &[]);
					}
					assert_eq!(log.clear(Date::MAX), Ok(()));
				}
			});
			while !clearing.is_finished() {
				assert_eq!(log.size().err(), None);
			}
		});
	}

	#[test]
	fn shows_test_name_with_an_apostrophe_is_found_the_way_i_type_it() {
		let sandbox = Sandbox::with_program("true");
		let add = Invocation::git(Effect::Writes, sandbox.root(), &["add"]);
		sandbox.run(add.paths(["what's new.txt"]));
		let entry = sandbox.entries().pop().expect("an entry");
		assert!(Filter::new("what's new", None, false).shows(&entry), "{}", entry.command);
	}

	#[test]
	fn shows_test_greek_word_is_found_in_a_longer_one() {
		let entry = Entry::sample(1, 1, "git switch ΟΔΟΣΗΜΑΝΣΗ");
		assert!(Filter::new("οδοσ", None, false).shows(&entry));
		assert!(Filter::new("ΟΔΟΣ", None, false).shows(&entry));
	}

	#[test]
	fn shows_test_folder_made_in_the_finder_is_found_by_its_umlaut() {
		let sandbox = Sandbox::new();
		// macos writes an umlaut in the name of a new folder as two signs, and the keyboard types it as one
		let folder = sandbox.repository("U\u{308}ber uns");
		let runner = Arc::clone(sandbox.runner());
		let repository = smol::block_on(Repository::open(&folder, runner, &[])).expect("opens");
		smol::block_on(repository.status()).expect("a status");
		let entry = sandbox.entries().pop().expect("an entry");
		assert!(Filter::new("\u{fc}ber", None, false).shows(&entry), "{:?}", entry.folder);
	}

	#[test]
	fn started_test_copied_command_keeps_a_name_that_is_not_unicode() {
		let sandbox = Sandbox::with_git(PathBuf::from("/bin/zsh"));
		// a name from a system that writes latin 1, which the index holds and a mac disk can't
		let name = OsStr::from_bytes(b"caf\xE9.txt");
		sandbox
			.runner()
			.log()
			.started(&Invocation::git(Effect::Reads, sandbox.root(), &["rm"]).paths([name]))
			.expect("start written");
		let copied = sandbox.entries().pop().expect("an entry").command;
		let script = format!("git() {{ printf '%s\\0' \"$@\" }}\n{copied}");
		let printed = sandbox.run(Invocation::git(Effect::Reads, sandbox.root(), &["-f"]).option("-c", script)).output;
		assert_eq!(OsStr::from_bytes(&printed), OsStr::from_bytes(b"rm\0--\0caf\xE9.txt\0"), "{copied}");
	}

	#[test]
	fn started_test_time_to_store_a_large_input_is_not_counted_as_the_command() {
		let sandbox = Sandbox::with_program("true");
		let log = sandbox.runner().log();
		let add = Invocation::git(Effect::Writes, sandbox.root(), &["hash-object"]);
		let add = add.input(b"a line of an input\n".repeat(500_000));
		let started = log.started(&add).expect("start written");
		log.finished(started, Some(0), b"", b"").expect("end written");
		let end = sandbox.entries().pop().and_then(|entry| entry.end);
		let logged = Duration::from_millis(end.expect("an end").milliseconds);
		// the margin is for a mac under load
		assert!(logged < Duration::from_millis(500), "a command that ended at once is listed with {logged:?}");
	}

	#[test]
	fn clear_test_command_that_ends_afterwards_leaves_no_output_that_nothing_leads_to() {
		let sandbox = Sandbox::with_program("true");
		let log = sandbox.runner().log();
		let clone = Invocation::git(Effect::Writes, sandbox.root(), &["clone"]);
		let started = log.started(&clone).expect("start written");
		assert_eq!(log.clear(Date::MAX), Ok(()));
		// the day is cut down to the old command by the time it ends, and has a newer one
		sandbox.run(Invocation::git(Effect::Reads, sandbox.root(), &["status"]));
		log.finished(started, Some(0), b"output", b"").expect("no failure");
		let entries = sandbox.entries();
		let output = entries[0].end.expect("an end").output;
		assert_eq!(log.bytes(entries[0].day, output), Ok(b"output".to_vec()));
		// and every byte of the outputs is one that a line leads to
		let led_to = entries.iter().flat_map(|entry| {
			let end = entry.end.expect("an end");
			[entry.arguments, entry.input, end.output, end.errors]
		});
		let stored = fs::metadata(sandbox.log_file(&format!("{}.data", entries[0].day)));
		assert_eq!(led_to.map(Span::length).sum::<u64>(), stored.expect("the outputs").len());
	}

	#[test]
	fn clear_test_cleared_day_is_held_open_no_longer_so_that_its_space_is_free() {
		let sandbox = Sandbox::with_program("true");
		let log = sandbox.runner().log();
		log.log_echo("first");
		let files = fs::read_dir(sandbox.root().join("log")).expect("the log folder");
		let cleared = files.map(|file| file.and_then(|file| file.metadata()).expect("a file").ino()).collect::<Vec<_>>();
		assert_eq!(cleared.len(), 2);
		assert_eq!(log.clear(Date::MAX), Ok(()));
		// a file without a name keeps its bytes on the disk for as long as somebody has it open
		// other tests open and close files of their own meanwhile, which may be gone before they are looked at
		let open = fs::read_dir("/dev/fd").expect("the open files of the tests");
		let held =
			open.filter_map(|file| fs::metadata(file.ok()?.path()).ok()).filter(|file| cleared.contains(&file.ino()));
		assert_eq!(held.count(), 0);
	}

	#[test]
	fn clear_test_command_that_still_runs_keeps_its_line_and_gets_its_end_when_its_day_is_too_old() {
		let sandbox = Sandbox::with_program("true");
		let log = sandbox.runner().log();
		// a clone that began before the clock was set forward by a year, and still runs
		let today = date(2028, 1, 1);
		let day = Age::Year.before(today) - 1.day();
		sandbox.write_log_day(day, &[Record::Started(Entry::sample(1, 1, "clone"))]);
		fs::write(sandbox.log_file(&format!("{day}.data")), "").expect("written");
		log.writing.lock().expect("a lock").running.insert((day, 1));
		let started =
			Started { id: 1, day, at: Instant::now(), writing: Arc::clone(&log.writing), changed: log.changes.0.clone() };
		assert_eq!(Sandbox::standings(log), ["running"]);
		assert_eq!(log.clear(Age::Year.before(today)), Ok(()));
		assert_eq!(Sandbox::standings(log), ["running"]);
		log.finished(started, Some(3), b"late", b"").expect("end written");
		assert_eq!(Sandbox::standings(log), ["exit code 3"]);
	}

	#[test]
	fn clear_test_what_a_killed_app_left_of_a_cut_goes_with_its_day() {
		// killed before the new files got their names, and after the first of them did
		for renamed in [0, 1] {
			let sandbox = Sandbox::with_program("true");
			let log = ActivityLog::open(&sandbox.root().join("log")).expect("log opens");
			log.log_echo("one");
			log.log_echo("two");
			let (day, id) = sandbox.echo("two");
			{
				let mut writing = log.writing.lock().expect("a lock");
				let (_locked, renames) = log.cut(&mut writing, day, Some(id)).expect("written");
				for (new, name) in renames.iter().take(renamed) {
					fs::rename(new, name).expect("renamed");
				}
			}
			mem::forget(log);
			// the app starts again, and nobody looks at the day before it is too old to be kept
			assert_eq!(sandbox.runner().log().clear(Date::MAX), Ok(()));
			assert_eq!(sandbox.log_files(), [""; 0], "{renamed} renamed");
		}
	}

	#[test]
	fn clear_test_day_that_could_not_be_cleared_still_gets_the_ends_of_its_commands() {
		let sandbox = Sandbox::with_program("true");
		let log = sandbox.runner().log();
		let clone = Invocation::git(Effect::Writes, sandbox.root(), &["clone"]);
		let started = log.started(&clone).expect("start written");
		let folder = sandbox.root().join("log");
		fs::set_permissions(&folder, Permissions::from_mode(0o500)).expect("a locked folder");
		let cleared = log.clear(Date::MAX);
		fs::set_permissions(&folder, Permissions::from_mode(0o700)).expect("an open folder");
		assert_eq!(cleared, Err(LogError::Write(ErrorKind::PermissionDenied)));
		log.finished(started, Some(0), b"", b"").expect("end written");
		assert_eq!(Sandbox::standings(log), ["exit code 0"]);
	}

	#[test]
	fn shows_test_letter_with_two_small_or_two_capital_forms_is_found_by_each() {
		for (command, search) in [
			("git switch ΟΔΟΣ", "οδος"),
			("git switch οδος", "ΟΔΟΣ"),
			("git switch STRAẞE", "straße"),
			("git switch straße", "STRAẞE"),
		] {
			let entry = Entry::sample(1, 1, command);
			assert!(Filter::new(search, None, false).shows(&entry), "{search} in {command}");
		}
	}

	#[test]
	fn clear_until_test_everything_older_goes_and_the_command_with_all_newer_ones_stays() {
		let sandbox = Sandbox::with_program("true");
		let log = ActivityLog::open(&sandbox.root().join("log")).expect("log opens");
		for name in ["one", "two", "three", "four", "five"] {
			log.log_echo(name);
		}
		let (day, id) = sandbox.echo("three");
		// two days before it, one of them with outputs alone, as a clearing that failed halfway leaves it
		let before = [day - 1.day(), day - 400.days()];
		let old = [1, 2].map(|id| Record::Started(Entry::sample(id, id as i64, "old")));
		sandbox.write_log_day(before[0], &old);
		for (day, outputs) in before.into_iter().zip(["outputs", "left over"]) {
			fs::write(sandbox.log_file(&format!("{day}.data")), outputs).expect("written");
		}
		// and outputs in the day itself that no line names
		let data = sandbox.log_file(&format!("{day}.data"));
		let mut orphaned = OpenOptions::new().append(true).open(&data).expect("data");
		orphaned.write_all(&[b'x'; 5000]).expect("written");
		let size = log.size().expect("a size");
		let (commands, bytes) = log.older(day, id).expect("counted");
		assert_eq!(commands, 4);
		assert_eq!(log.clear_until(day, id), Ok(()));
		assert_eq!(sandbox.echoed(), ["three", "four", "five"]);
		assert_eq!(log.days(), Ok(vec![day]));
		// each of the three has its arguments and what it printed, and nothing else is left
		let left = fs::metadata(&data).expect("data").len();
		assert_eq!(left, 3 * 8 + 2 * (5 + 4 + 4));
		assert_eq!(log.size(), Ok(size - bytes));
		let names = [format!("{day}.data"), format!("{day}.index")];
		assert_eq!(sandbox.log_files(), names);
		for name in names {
			let mode = fs::metadata(sandbox.log_file(&name)).expect("a file");
			assert_eq!(mode.permissions().mode() & 0o777, 0o600, "{name}");
		}
		// the oldest command has nothing older, and clearing up to it changes nothing
		assert_eq!(log.older(day, id), Ok((0, 0)));
		assert_eq!(log.clear_until(day, id), Ok(()));
		assert_eq!(sandbox.echoed(), ["three", "four", "five"]);
		assert_eq!(log.size(), Ok(size - bytes));
	}

	#[test]
	fn clear_until_test_older_command_that_still_runs_keeps_its_line_and_gets_its_end() {
		let sandbox = Sandbox::with_program("true");
		let log = sandbox.runner().log();
		log.log_echo("gone");
		let fetch = Invocation::git(Effect::Writes, sandbox.root(), &["fetch"]);
		let started = log.started(&fetch).expect("start written");
		log.log_echo("here");
		let (day, id) = sandbox.echo("here");
		assert_eq!(log.older(day, id).map(|(commands, _)| commands), Ok(1));
		assert_eq!(log.clear_until(day, id), Ok(()));
		assert_eq!(Sandbox::standings(log), ["exit code 0", "running"]);
		log.finished(started, Some(3), b"late", b"").expect("end written");
		assert_eq!(Sandbox::standings(log), ["exit code 0", "exit code 3"]);
		let fetched = sandbox.entries().remove(0);
		let output = fetched.end.expect("an end").output;
		assert_eq!(log.bytes(day, output), Ok(b"late".to_vec()));
		assert!(!sandbox.log_holds(b"gone"));
	}

	#[test]
	fn clear_until_test_older_command_that_another_running_app_waits_for_keeps_its_line() {
		let sandbox = Sandbox::with_program("true");
		let folder = sandbox.root().join("log");
		let log = ActivityLog::open(&folder).expect("log opens");
		log.log_echo("gone");
		// identifiers start at the current microsecond, so this keeps the apps apart
		thread::sleep(Duration::from_millis(20));
		let other_app = ActivityLog::open(&folder).expect("log opens");
		let fetch = Invocation::git(Effect::Writes, sandbox.root(), &["fetch"]);
		let started = other_app.started(&fetch).expect("start written");
		log.log_echo("here");
		let (day, id) = sandbox.echo("here");
		assert_eq!(log.older(day, id).map(|(commands, _)| commands), Ok(1));
		assert_eq!(log.clear_until(day, id), Ok(()));
		// this app can't tell it from a command that a crash cut off
		assert_eq!(Sandbox::standings(&log), ["exit code 0", "didn't finish"]);
		other_app.finished(started, Some(3), b"late", b"").expect("end written");
		assert_eq!(Sandbox::standings(&log), ["exit code 0", "exit code 3"]);
		let fetched = sandbox.entries().remove(0);
		let output = fetched.end.expect("an end").output;
		assert_eq!(log.bytes(day, output), Ok(b"late".to_vec()));
		assert!(!sandbox.log_holds(b"gone"));
	}

	#[test]
	fn record_test_day_that_another_running_app_cut_since_takes_the_record_under_its_names() {
		let sandbox = Sandbox::with_program("true");
		let folder = sandbox.root().join("log");
		let log = ActivityLog::open(&folder).expect("log opens");
		log.log_echo("gone");
		log.log_echo("here");
		let (day, id) = sandbox.echo("here");
		thread::sleep(Duration::from_millis(20));
		let other_app = ActivityLog::open(&folder).expect("log opens");
		assert_eq!(other_app.clear_until(day, id), Ok(()));
		// the files that this app has open are the old ones, which no name leads to anymore
		log.log_echo("after");
		other_app.log_echo("last");
		assert_eq!(sandbox.echoed(), ["here", "after", "last"]);
	}

	#[test]
	fn clear_until_test_no_line_is_lost_that_this_app_or_another_one_writes_meanwhile() {
		let sandbox = Sandbox::with_program("true");
		let folder = sandbox.root().join("log");
		let log = ActivityLog::open(&folder).expect("log opens");
		log.log_echo("here");
		let (day, id) = sandbox.echo("here");
		let other_apps = [20, 40].map(|pause| {
			// identifiers start at the current microsecond, so this keeps the apps apart
			thread::sleep(Duration::from_millis(pause));
			ActivityLog::open(&folder).expect("log opens")
		});
		let writers = [(&log, "first"), (&log, "second"), (&other_apps[0], "third"), (&other_apps[1], "fourth")];
		thread::scope(|scope| {
			let writers = writers.map(|(log, name)| scope.spawn(move || log.log_echoes(name)));
			while !writers.iter().all(|writer| writer.is_finished()) {
				assert_eq!(log.clear_until(day, id), Ok(()));
				// a cut after the other would leave the writers no time, and each one asks the disk to write at once
				thread::sleep(Duration::from_millis(10));
			}
		});
		let echoed = sandbox.echoed();
		assert_eq!(echoed.len(), 1201);
		for (_, name) in writers {
			let written = echoed.iter().filter(|echo| echo.starts_with(name));
			let expected = (0..300).map(|count| format!("{name} {count} ").repeat(50));
			assert!(written.eq(expected.collect::<Vec<_>>().iter()), "{name}");
		}
	}

	#[test]
	fn cut_test_crash_at_any_moment_leaves_the_old_day_or_the_new_one_and_never_half() {
		let moments = [
			"the new index is half written",
			"the new outputs are half written",
			"both are written",
			"the new index has its name",
			"both have their names",
		];
		for (moment, name) in moments.into_iter().enumerate() {
			let sandbox = Sandbox::with_program("true");
			let log = ActivityLog::open(&sandbox.root().join("log")).expect("log opens");
			for name in ["one", "two", "three"] {
				log.log_echo(name);
			}
			let (day, id) = sandbox.echo("two");
			{
				let mut writing = log.writing.lock().expect("a lock");
				let (_locked, renames) = log.cut(&mut writing, day, Some(id)).expect("written");
				let half = |file: &Path| {
					let file = OpenOptions::new().write(true).open(file).expect("a file");
					let length = file.metadata().expect("metadata").len();
					file.set_len(length / 2).expect("cut off");
				};
				match moment {
					0 => {
						half(&renames[0].0);
						fs::remove_file(&renames[1].0).expect("removed");
					}
					1 => half(&renames[1].0),
					_ => {
						for (new, name) in renames.iter().take(moment - 2) {
							fs::rename(new, name).expect("renamed");
						}
					}
				}
			}
			// an app that is killed closes nothing itself and cleans nothing up
			mem::forget(log);
			let mut expected = match moment {
				0..=2 => vec!["one", "two", "three"],
				_ => vec!["two", "three"],
			};
			assert_eq!(sandbox.echoed(), expected, "{name}");
			// the next command of the day stands with the others, and nothing of the cut is left beside them
			sandbox.runner().log().log_echo("four");
			expected.push("four");
			assert_eq!(sandbox.echoed(), expected, "{name}");
			let names = [format!("{day}.data"), format!("{day}.index")];
			assert_eq!(sandbox.log_files(), names, "{name}");
		}
	}

	#[test]
	fn clear_until_test_command_that_is_not_there_anymore_clears_nothing() {
		let sandbox = Sandbox::with_program("true");
		let log = sandbox.runner().log();
		log.log_echo("one");
		log.log_echo("two");
		let (day, id) = sandbox.echo("two");
		let before = day - 1.day();
		sandbox.write_log_day(before, &[Record::Started(Entry::sample(1, 1, "old"))]);
		fs::write(sandbox.log_file(&format!("{before}.data")), "outputs").expect("written");
		let (size, files) = (log.size(), sandbox.log_files());
		let gone = Err(LogError::Read(ErrorKind::NotFound));
		for (day, id) in [(day, id + 1000), (before, id), (day - 2.days(), id)] {
			assert_eq!(log.older(day, id), gone);
			assert_eq!(log.clear_until(day, id).err(), gone.err());
		}
		assert_eq!(sandbox.logged_commands(day).len(), 2);
		assert_eq!(sandbox.logged_commands(before), ["old"]);
		assert_eq!(log.size(), size);
		assert_eq!(sandbox.log_files(), files);
	}

	#[test]
	fn clear_until_test_outputs_that_are_not_all_there_stop_it_and_the_day_stays_as_it_was() {
		let sandbox = Sandbox::with_program("true");
		let log = sandbox.runner().log();
		for name in ["one", "two", "three"] {
			log.log_echo(name);
		}
		let (day, id) = sandbox.echo("two");
		let [index, data] = ["index", "data"].map(|kind| sandbox.log_file(&format!("{day}.{kind}")));
		// the last command lost a part of what it printed
		let cut_off = OpenOptions::new().write(true).open(&data).expect("data");
		let length = cut_off.metadata().expect("metadata").len();
		cut_off.set_len(length - 2).expect("cut off");
		let files = [&index, &data].map(|file| fs::read(file).expect("a file"));
		assert_eq!(log.clear_until(day, id), Err(LogError::Read(ErrorKind::UnexpectedEof)));
		assert_eq!(sandbox.logged_commands(day).len(), 3);
		assert_eq!([&index, &data].map(|file| fs::read(file).expect("a file")), files);
		assert_eq!(sandbox.log_files().len(), 2);
	}

	#[test]
	fn clear_until_test_random_damage_never_ends_the_app_and_what_stays_is_what_it_was() {
		let sandbox = Sandbox::with_program("true");
		let log = sandbox.runner().log();
		for name in ["one", "two", "three", "four"] {
			log.log_echo(name);
		}
		let day = sandbox.entries()[0].day;
		let [index, data] = ["index", "data"].map(|kind| sandbox.log_file(&format!("{day}.{kind}")));
		let honest = [&index, &data].map(|file| fs::read(file).expect("a file"));
		// every command with what the log reads for each of its parts, and whether all of that is there
		// a part without a byte is all there wherever the index says it is, also behind the end of the file
		let contents = |entries: &[Entry]| {
			let mut is_whole = true;
			let contents = entries.iter().map(|entry| {
				let ends = entry.end.iter().flat_map(|end| [end.output, end.errors]);
				let spans = ends.chain([entry.arguments, entry.input]);
				let parts = spans.map(|span| {
					let part = log.bytes(day, span);
					is_whole &= part.is_ok() || span.length() == 0;
					part.unwrap_or_default()
				});
				(entry.command.clone(), parts.collect::<Vec<_>>())
			});
			(contents.collect::<Vec<_>>(), is_whole)
		};
		let mut random = Random(11);
		let mut cleared = 0;
		for _ in 0..300 {
			let mut damaged = honest[0].clone();
			for _ in 0..random.next() % 3 {
				let place = random.next() as usize % damaged.len();
				damaged[place] = b"0123456789\"{}[]:,-\n\0\xFF"[random.next() as usize % 21];
			}
			fs::write(&index, &damaged).expect("written");
			fs::write(&data, &honest[1]).expect("written");
			let entries = log.entries(day).expect("a readable day");
			if entries.is_empty() {
				continue;
			}
			let place = random.next() as usize % entries.len();
			let id = entries[place].id;
			// the first command with this number is the one that is meant
			let place = entries.iter().position(|entry| entry.id == id);
			let place = place.expect("listed");
			// with it stays every older command that lost its end and is none of this app, as it may still run in
			// another one
			let mine = log.mine();
			let stays = entries
				.iter()
				.enumerate()
				.filter(|(listed, entry)| *listed <= place || (entry.end.is_none() && !mine.contains(&entry.id)));
			let stays = stays.map(|(_, entry)| entry.clone()).collect::<Vec<_>>();
			let (stays, is_whole) = contents(&stays);
			let cleared_it = log.clear_until(day, id);
			assert_eq!(cleared_it.is_ok(), is_whole, "{cleared_it:?}");
			if is_whole {
				let left = log.entries(day).expect("a readable day");
				assert_eq!(contents(&left), (stays, true));
				cleared += 1;
			} else {
				assert_eq!(fs::read(&index).expect("an index"), damaged);
				assert_eq!(fs::read(&data).expect("data"), honest[1]);
			}
		}
		assert!(cleared > 150, "only {cleared} were cleared");
	}

	#[test]
	fn clear_until_test_old_files_of_the_day_are_held_open_no_longer_so_that_their_space_is_free() {
		let sandbox = Sandbox::with_program("true");
		let log = sandbox.runner().log();
		log.log_echo("gone");
		log.log_echo("here");
		let (day, id) = sandbox.echo("here");
		let files = fs::read_dir(sandbox.root().join("log")).expect("the log folder");
		let old = files.map(|file| file.and_then(|file| file.metadata()).expect("a file").ino()).collect::<Vec<_>>();
		assert_eq!(old.len(), 2);
		assert_eq!(log.clear_until(day, id), Ok(()));
		// a file without a name keeps its bytes on the disk for as long as somebody has it open
		// other tests open and close files of their own meanwhile, which may be gone before they are looked at
		let open = fs::read_dir("/dev/fd").expect("the open files of the tests");
		let held = open.filter_map(|file| fs::metadata(file.ok()?.path()).ok()).filter(|file| old.contains(&file.ino()));
		assert_eq!(held.count(), 0);
	}

	#[test]
	fn clear_until_test_older_command_that_was_cancelled_goes_as_nobody_waits_for_it() {
		let sandbox = Sandbox::with_program("true");
		let log = sandbox.runner().log();
		// a background fetch that gave way, which this very app knows it waits for no longer
		let fetch = Invocation::git(Effect::Writes, sandbox.root(), &["fetch"]);
		drop(log.started(&fetch).expect("start written"));
		log.log_echo("here");
		assert_eq!(Sandbox::standings(log), ["exit code 0", "didn't finish"]);
		let (day, id) = sandbox.echo("here");
		assert_eq!(log.older(day, id).map(|(commands, _)| commands), Ok(1));
		assert_eq!(log.clear_until(day, id), Ok(()));
		assert_eq!(Sandbox::standings(log), ["exit code 0"]);
	}

	#[test]
	fn clear_until_test_command_that_runs_since_the_day_before_keeps_its_line_and_gets_its_end() {
		let sandbox = Sandbox::with_program("true");
		let log = sandbox.runner().log();
		log.log_echo("here");
		let (day, id) = sandbox.echo("here");
		// a clone that began before midnight and still runs
		let before = day - 1.day();
		sandbox.write_log_day(before, &[Record::Started(Entry::sample(1, 1, "clone"))]);
		fs::write(sandbox.log_file(&format!("{before}.data")), "").expect("written");
		log.writing.lock().expect("a lock").running.insert((before, 1));
		let started = Started {
			id: 1,
			day: before,
			at: Instant::now(),
			writing: Arc::clone(&log.writing),
			changed: log.changes.0.clone(),
		};
		assert_eq!(Sandbox::standings(log), ["exit code 0", "running"]);
		assert_eq!(log.clear_until(day, id), Ok(()));
		log.finished(started, Some(3), b"late", b"").expect("end written");
		assert_eq!(Sandbox::standings(log), ["exit code 0", "exit code 3"]);
	}

	#[test]
	fn clear_until_test_days_before_go_also_when_the_day_of_the_command_can_not_be_cut() {
		let sandbox = Sandbox::with_program("true");
		let log = sandbox.runner().log();
		log.log_echo("one");
		log.log_echo("two");
		let (day, id) = sandbox.echo("two");
		let before = day - 1.day();
		sandbox.write_log_day(before, &[Record::Started(Entry::sample(1, 1, "old"))]);
		fs::write(sandbox.log_file(&format!("{before}.data")), "outputs").expect("written");
		// the command lost a part of what it printed, which stops the cut as a full disk does
		let data = sandbox.log_file(&format!("{day}.data"));
		let cut_off = OpenOptions::new().write(true).open(&data).expect("data");
		let length = cut_off.metadata().expect("metadata").len();
		cut_off.set_len(length - 2).expect("cut off");
		assert_eq!(log.clear_until(day, id), Err(LogError::Read(ErrorKind::UnexpectedEof)));
		// the day that could not be cut is whole, and the space of the day before is free
		assert_eq!(sandbox.logged_commands(day).len(), 2);
		let names = [format!("{day}.data"), format!("{day}.index")];
		assert_eq!(sandbox.log_files(), names);
	}

	#[test]
	fn older_test_day_before_with_a_running_command_is_counted_the_way_it_is_cleared() {
		let sandbox = Sandbox::with_program("true");
		let log = sandbox.runner().log();
		log.log_echo("here");
		let (day, id) = sandbox.echo("here");
		// a command that ended and a clone that began before midnight and still runs
		let before = day - 1.day();
		let span = |offset, length| Span { offset, length, ..Span::default() };
		let old = Entry { arguments: span(0, 3), ..Entry::sample(1, 1, "old") };
		let end = End { output: span(3, 4), ..End::sample(1) };
		let clone = Entry { arguments: span(7, 5), ..Entry::sample(2, 2, "clone") };
		let ended = Record::Finished { id: 1, removed: false, end };
		let records = [Record::Started(old), ended, Record::Started(clone)];
		sandbox.write_log_day(before, &records);
		fs::write(sandbox.log_file(&format!("{before}.data")), "oldgoneclone").expect("written");
		log.writing.lock().expect("a lock").running.insert((before, 2));
		let size = log.size().expect("a size");
		let (commands, bytes) = log.older(day, id).expect("counted");
		assert_eq!((commands, log.staying(day, id)), (1, Ok(1)));
		assert_eq!(log.clear_until(day, id), Ok(()));
		assert_eq!(log.size(), Ok(size - bytes));
		let left = log.entries(before).expect("a readable day");
		let standings = left.iter().map(|entry| (&entry.command[..], entry.standing()));
		assert_eq!(standings.collect::<Vec<_>>(), [("clone", Standing::Running)]);
		assert_eq!(log.bytes(before, left[0].arguments), Ok(b"clone".to_vec()));
		assert!(!sandbox.log_holds(b"gone"));
	}

	#[test]
	fn staying_test_counts_what_runs_and_what_another_session_left_and_not_what_was_cancelled() {
		let sandbox = Sandbox::with_program("true");
		let log = sandbox.runner().log();
		let fetch = Invocation::git(Effect::Writes, sandbox.root(), &["fetch"]);
		drop(log.started(&fetch).expect("start written"));
		let _fetching = log.started(&fetch).expect("start written");
		log.log_echo("here");
		let (day, id) = sandbox.echo("here");
		// a push of a session before this one, which a crash cut off or a second running app still waits for
		let push = Record::Started(Entry::sample(1, 1, "push"));
		let index = sandbox.log_file(&format!("{day}.index"));
		let mut index = OpenOptions::new().append(true).open(index).expect("index");
		index.write_all(&push.line().expect("a line")).expect("written");
		assert_eq!(log.older(day, id).map(|(commands, _)| commands), Ok(1));
		assert_eq!(log.staying(day, id), Ok(2));
		assert_eq!(log.clear_until(day, id), Ok(()));
		let left = ["exit code 0", "running", "didn't finish"];
		assert_eq!(Sandbox::standings(log), left);
		// what is left of the older ones can't go, and the question still knows that they are there
		assert_eq!(log.older(day, id), Ok((0, 0)));
		assert_eq!(log.staying(day, id), Ok(2));
	}
}
