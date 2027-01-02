use {
	super::{Gooey, revset_help::Help},
	crate::{
		command::Invocation,
		jj::Revsets,
		query::Query,
		vcs::{Commit, References},
	},
	gpui::{
		App, Context, Div, Entity, Focusable, IntoElement, MouseButton, ParentElement, Render, Role, SharedString, Styled,
		Subscription, Task, Window, deferred, div, prelude::*, px, relative, rgb, white,
	},
	gpui_component::{
		ActiveTheme, Icon, Sizable, h_flex,
		input::{Enter, Escape, IndentInline, InputEvent, InputState, MoveDown, MoveUp},
		v_flex,
	},
	gpui_kit_assets::IconName,
	jj_revset_table::{Function, Kind, Place, Table},
	std::{collections::BTreeSet, ffi::OsString, ops::Range, sync::Arc},
};

/// what a name stands for, which decides how it is written into a revset
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum What {
	/// the current change or one beside it, which has a sign and no name
	Sign,
	Function,
	Revset,
	Bookmark,
	Tag,
	Remote,
	Person,
	File,
	Folder,
	Change,
	/// how a text is compared
	Pattern,
	Date,
	Number,
	Operation,
}

impl What {
	fn icon(self) -> IconName {
		match self {
			Self::Sign => IconName::AtSign,
			Self::Function => IconName::SquareFunction,
			Self::Revset => IconName::List,
			Self::Bookmark => IconName::Bookmark,
			Self::Tag => IconName::Tag,
			Self::Remote => IconName::Server,
			Self::Person => IconName::User,
			Self::File => IconName::File,
			Self::Folder => IconName::Folder,
			Self::Change => IconName::GitCommitHorizontal,
			Self::Pattern => IconName::TextQuote,
			Self::Date => IconName::Calendar,
			Self::Number => IconName::Hash,
			Self::Operation => IconName::RotateCcwClock,
		}
	}
}

/// everything that can be named in a revset
#[derive(Default)]
pub struct Names {
	pub table: Option<&'static Table>,
	/// each with whether it takes something, and what it finds
	functions: Vec<(String, bool, String)>,
	revsets: Vec<String>,
	bookmarks: Vec<String>,
	/// the ones of the remotes as a name with its remote
	remote_bookmarks: Vec<(String, String)>,
	tags: Vec<String>,
	remotes: Vec<String>,
	people: Vec<String>,
	files: Arc<Vec<String>>,
	/// the latest ones come first
	changes: Arc<Vec<Commit>>,
}

/// one name that fits
#[derive(Clone, Debug, PartialEq, Eq)]
struct Name {
	what: What,
	label: SharedString,
	/// what is written for it
	text: String,
	/// what it is, in a few words
	about: SharedString,
	/// whether the cursor goes in front of its last sign, where something is still to be written
	is_open: bool,
}

/// the names that fit at the cursor, for a text in which it stood at a place
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Offer {
	names: Vec<Name>,
	text: SharedString,
	cursor: usize,
	/// what a name replaces
	word: Range<usize>,
	/// whether the function is done with it, so that what follows goes behind its parenthesis
	is_last: bool,
	/// whether nothing was typed that asks for these, so that the key for them is still the one for the next field
	is_unasked: bool,
}

impl Names {
	/// how many names show at once
	const OFFERED: usize = 8;
	/// how many of these changes show before anything of them was typed
	const LATEST: usize = 5;
	/// how a text can be compared, with what the cursor goes into
	const PATTERNS: [(&str, &str); 4] = [
		("substring", "has it somewhere"),
		("exact", "is just that"),
		("glob", "with * and ? for anything else"),
		("regex", "a regular expression"),
	];
	/// what a file can be looked for with besides its name, where the cursor goes in front of the last quote
	const FILESETS: [(&str, &str); 2] =
		[("root-glob:\"\"", "with * and ** for anything else"), ("root-file:\"\"", "only a file, never a folder")];
	/// how many folders show before all the files
	const FOLDERS: usize = 3;
	const DATES: [(&str, &str); 4] = [
		("after:\"yesterday\"", "since yesterday"),
		("after:\"1 week ago\"", "in the last seven days"),
		("before:\"1 month ago\"", "older than a month"),
		("after:\"\"", "since a date"),
	];
	const NUMBERS: [(&str, &str); 3] = [("1", ""), ("2", ""), ("10", "")];
	const OPERATIONS: [(&str, &str); 2] = [("@", "the last operation"), ("@-", "the one before")];
	/// what a revset can begin with, for somebody who doesn't know yet what to type
	const SIGNS: [(&str, &str); 2] = [("@", "the current change"), ("@-", "its parent")];
	const STARTERS: [&str; 3] = ["trunk", "mine", "bookmarks"];

	pub fn new(
		table: Option<&'static Table>,
		revsets: Option<&Revsets>,
		references: Option<&References>,
		people: &BTreeSet<String>,
		files: &Arc<Vec<String>>,
		changes: &Arc<Vec<Commit>>,
	) -> Self {
		let (files, changes) = (files.clone(), changes.clone());
		let mut names = Self { table, people: people.iter().cloned().collect(), files, changes, ..Self::default() };
		let known = table.into_iter().flat_map(|table| &table.functions);
		names.functions.extend(known.map(Self::function));
		if let Some(revsets) = revsets {
			names.revsets.extend(revsets.all.iter().filter_map(|revset| revset.name.clone()));
			for function in revsets.functions() {
				let (name, takes) = function.split_once('(').unwrap_or((function, ")"));
				if !names.functions.iter().any(|(known, ..)| known == name) {
					names.functions.push((String::from(name), takes != ")", String::from("your own")));
				}
			}
		}
		if let Some(references) = references {
			// a name that is no text can't be written into a revset
			let text = |name: &OsString| name.to_str().map(String::from);
			names.bookmarks.extend(references.branches.iter().filter_map(|branch| text(&branch.name)));
			names.tags.extend(references.tags.iter().filter_map(|tag| text(&tag.name)));
			names.remotes.extend(references.remotes.iter().filter_map(text));
			let theirs = references.remote_branches.iter().filter_map(|branch| {
				let (remote, name) = branch.name.to_str()?.split_once('/')?;
				Some((String::from(name), String::from(remote)))
			});
			names.remote_bookmarks.extend(theirs);
		}
		names
	}

	fn function(function: &Function) -> (String, bool, String) {
		(String::from(function.name), !function.arguments.is_empty(), function.description.replace('`', ""))
	}

	/// a name as it stands alone in a revset, in quotes where jj would read something else
	/// quotes also keep a bookmark from being taken for the revset with its name
	fn plain(&self, name: &str) -> String {
		let is_sign = |sign: char| sign.is_ascii_alphanumeric() || sign == '_';
		let is_plain = name.split(['-', '.', '+', '/']).all(|part| !part.is_empty() && part.chars().all(is_sign));
		match is_plain && !self.revsets.iter().any(|revset| revset == name) {
			true => String::from(name),
			false => Invocation::quoted(name),
		}
	}

	/// a name for a function that takes a pattern, in which some signs stand for others
	fn pattern(&self, name: &str, has_kind: bool) -> String {
		match !has_kind && name.contains(['*', '?', '[', ']', '{', '}', '\\']) {
			true => format!("exact:{}", Invocation::quoted(name)),
			false => self.plain(name),
		}
	}

	/// a path inside of a pattern, where each sign stands for itself
	fn literal(path: &str) -> String {
		let signs = path.chars().map(|sign| match sign {
			'*' | '?' | '[' | '{' | '}' | '\\' => format!("[{sign}]"),
			_ => String::from(sign),
		});
		signs.collect()
	}

	/// the changes that an id can be finished to, or that have the words where only an id fits
	fn ids(&self, place: &Place, typed: &str) -> Vec<Name> {
		let takes = |kind: Kind| place.kinds.contains(&kind);
		let (by_change, by_commit) = (takes(Kind::ChangeId), takes(Kind::CommitId));
		// a single letter can begin anything
		if !by_change && !by_commit && !(takes(Kind::Revset) && typed.len() > 1) {
			return Vec::new();
		}
		let query = Query::new(typed);
		let names = self.changes.iter().filter_map(|change| {
			let (whole, short) = match by_commit {
				true => (&*change.hash, String::from(change.hash.get(..12)?)),
				// jj takes the number of a version only outside of the function
				false if by_change => (change.change()?, change.revision.as_ref()?.change.short().letters),
				false => (change.change()?, change.revision.as_ref()?.change.short().to_string()),
			};
			let has_words = (by_change || by_commit) && query.is_in(&change.words());
			(whole.starts_with(typed) || has_words).then(|| Name {
				what: What::Change,
				label: short.clone().into(),
				text: short,
				about: change.words().into(),
				is_open: false,
			})
		});
		names.take(if typed.is_empty() { Self::LATEST } else { Self::OFFERED }).collect()
	}

	/// the folders, the files and the patterns that fit, behind what says of which kind the name is or without that
	fn filesets(&self, typed: &str, kind: Option<&str>) -> Vec<Name> {
		let query = Query::new(typed);
		let name = |what: What, label: String, text: String, about: &'static str, is_open: bool| Name {
			what,
			label: label.into(),
			text,
			about: about.into(),
			is_open,
		};
		// the terminal can use the revset from any folder, so the path says where it begins
		// behind the name of a pattern the path has to be one, which says of a folder that everything in it is meant
		let is_in_pattern = kind.is_some_and(|kind| kind.ends_with("glob") || kind.ends_with("glob-i"));
		let path = |path: &str, inside: &str| match kind {
			Some(_) if is_in_pattern => Invocation::quoted(&format!("{}{inside}", Self::literal(path))),
			Some(_) => Invocation::quoted(path),
			None => format!("root:{}", Invocation::quoted(path)),
		};
		let is_closed = [['[', ']'], ['{', '}']].map(|signs| signs.map(|sign| typed.matches(sign).count()));
		let is_closed = is_closed.iter().all(|[open, closed]| open == closed);
		// brackets are also in the names of files
		let is_glob = typed.contains(['*', '?']) || (is_closed && typed.contains('{') && typed.contains(','));
		let mut patterns = Vec::new();
		if kind.is_none() {
			// a short word can begin too much
			let fits = |pattern: &str| typed.is_empty() || (typed.len() > 2 && pattern.contains(typed));
			let fixed = Self::FILESETS.into_iter().filter(|(pattern, _)| fits(pattern));
			patterns.extend(
				fixed.map(|(pattern, about)| name(What::Pattern, String::from(pattern), String::from(pattern), about, true)),
			);
			// jj refuses one that isn't closed yet
			if !typed.is_empty() && (is_closed || !is_glob) {
				let (inside, about) = match is_glob {
					true => (String::from(typed), "every path like that"),
					false => (format!("**/*{}*", Self::literal(typed)), "every file with it in its name"),
				};
				let pattern = format!("root-glob:{}", Invocation::quoted(&inside));
				patterns.push(name(What::Pattern, pattern.clone(), pattern, about, false));
			}
		}
		if is_glob {
			return patterns;
		}
		let files = self.files.iter().map(String::as_str);
		let mut folders = Vec::new();
		// these only ever mean a file
		if !kind.is_some_and(|kind| kind.ends_with("file")) {
			let ends = files.clone().flat_map(|file| file.match_indices('/').map(|(end, _)| &file[..end]));
			let all = ends.collect::<BTreeSet<_>>().into_iter().collect::<Vec<_>>();
			let found = match typed.is_empty() {
				true => (0..all.len()).filter(|place| !all[*place].contains('/')).collect::<Vec<_>>(),
				false => query.closest_files(all.iter().copied()),
			};
			folders.extend(found.into_iter().take(Self::FOLDERS).map(|place| {
				name(What::Folder, format!("{}/", all[place]), path(all[place], "/**"), "with everything in it", false)
			}));
		}
		let room = Self::OFFERED.saturating_sub(folders.len() + patterns.len());
		let found = query.closest_files(files).into_iter().take(room);
		let found = found.map(|place| &self.files[place]);
		folders.extend(found.map(|file| name(What::File, file.clone(), path(file, ""), "", false)));
		folders.extend(patterns);
		folders
	}

	/// what fits where the cursor stands, the closest first
	fn offer(&self, text: &str, cursor: usize) -> Offer {
		let mut offer = Offer { text: String::from(text).into(), cursor, ..Offer::default() };
		let Some(place) = self.table.map(|table| table.place(text, cursor)) else {
			return offer;
		};
		offer.word = place.word.clone();
		let takes = |kind: Kind| place.kinds.contains(&kind);
		// anything can begin a revset, so before the first letter only what most of them begin with is offered
		let is_start = takes(Kind::Revset) && place.typed.is_empty();
		offer.is_unasked = is_start && place.function_name.is_none();
		offer.is_last = place.function.is_some_and(|function| function.arguments.last() == place.argument);
		// a name behind `exact:` and the like only needs its quotes
		let has_kind = text[..place.word.start].trim_end().ends_with(':');
		let is_called = text[place.word.end..].starts_with('(');
		let mut fitting = Vec::<Name>::new();
		let mut add_all = |what: What, label: &str, text: String, about: &str, is_open: bool| {
			if !fitting.iter().any(|name| name.text == text) {
				let (label, about) = (String::from(label).into(), String::from(about).into());
				fitting.push(Name { what, label, text, about, is_open });
			}
		};
		if is_start {
			for (sign, about) in Self::SIGNS {
				add_all(What::Sign, sign, String::from(sign), about, false);
			}
		}
		if takes(Kind::Revset) {
			let functions = self.functions.iter().filter(|(name, ..)| !is_start || Self::STARTERS.contains(&&**name));
			for (name, takes_something, about) in functions {
				let text = if is_called { name.clone() } else { format!("{name}()") };
				add_all(What::Function, &format!("{name}()"), text, about, *takes_something && !is_called);
			}
		}
		let mut add = |what: What, label: &str, text: String| add_all(what, label, text, "", false);
		if takes(Kind::Revset) {
			for name in &self.revsets {
				add(What::Revset, name, name.clone());
			}
			for name in &self.bookmarks {
				add(What::Bookmark, name, self.plain(name));
			}
			for (name, remote) in &self.remote_bookmarks {
				add(What::Bookmark, &format!("{name}@{remote}"), format!("{}@{}", self.plain(name), self.plain(remote)));
			}
			for name in &self.tags {
				add(What::Tag, name, self.plain(name));
			}
		}
		if takes(Kind::Bookmark) {
			let is_remote = place.function_name.is_some_and(|name| name.contains("remote_bookmarks"));
			let on_remotes = self.remote_bookmarks.iter().map(|(name, _)| name).filter(|_| is_remote);
			for name in self.bookmarks.iter().filter(|_| !is_remote).chain(on_remotes) {
				add(What::Bookmark, name, self.pattern(name, has_kind));
			}
		}
		if takes(Kind::Tag) {
			self.tags.iter().for_each(|name| add(What::Tag, name, self.pattern(name, has_kind)));
		}
		if takes(Kind::Remote) {
			self.remotes.iter().for_each(|name| add(What::Remote, name, self.pattern(name, has_kind)));
		}
		let names = takes(Kind::AuthorName) || takes(Kind::CommitterName);
		let emails = takes(Kind::AuthorEmail) || takes(Kind::CommitterEmail);
		for name in self.people.iter().filter(|name| if name.contains('@') { emails } else { names }) {
			add(What::Person, name, self.pattern(name, has_kind));
		}
		if takes(Kind::Date) && !has_kind {
			for (text, about) in Self::DATES {
				add_all(What::Date, text, String::from(text), about, text.ends_with("\"\""));
			}
		}
		let query = Query::new(&place.typed);
		let pick = |names: &mut dyn Iterator<Item = (usize, &str)>| {
			// the ones that go on as it was typed come first
			let typed = place.typed.to_lowercase();
			let (mut first, rest) =
				names.partition::<Vec<_>, _>(|(_, name)| !typed.is_empty() && name.to_lowercase().starts_with(&typed));
			first.extend(rest);
			first.into_iter().map(|(place, _)| place).collect::<Vec<_>>()
		};
		let labels = fitting.iter().map(|name| &*name.label);
		let order = match query.is_empty() {
			true => (0..fitting.len()).collect::<Vec<_>>(),
			false => pick(&mut query.closest(labels.clone()).into_iter().map(|place| (place, &*fitting[place].label))),
		};
		offer.names = order.into_iter().map(|place| fitting[place].clone()).collect();
		if takes(Kind::File) {
			let kind = text[..place.word.start].trim_end().strip_suffix(':').filter(|_| has_kind);
			offer.names.extend(self.filesets(&place.typed, kind));
		}
		// where only an id fits all the words before the cursor look for it, although jj takes none of them
		if takes(Kind::ChangeId) || takes(Kind::CommitId) {
			let start = text[..cursor].rfind(['(', ',']).map_or(0, |open| open + 1);
			offer.word.start = cursor - text[start..cursor].trim_start().len();
			offer.names.extend(self.ids(&place, &text[offer.word.start..cursor]));
		} else {
			offer.names.extend(self.ids(&place, &place.typed));
		}
		// behind the name of a bookmark comes its remote and nothing else
		let is_remote = text[..place.word.start].ends_with('@');
		if place.kinds.iter().copied().any(Help::is_pattern) && !has_kind && !is_remote {
			let is_description = place.function_name == Some("description");
			let patterns = Self::PATTERNS.into_iter().map(|(kind, about)| {
				// the word is what to look for, or the start of one of these
				let is_kind = place.typed.len() > 2 && kind.starts_with(&*place.typed);
				let inside = if is_kind { "" } else { &*place.typed };
				let mut text = format!("{kind}:{}", Invocation::quoted(inside));
				// jj ends each description with a line break, which has to be in there too
				if is_description && !inside.is_empty() && !inside.ends_with('*') {
					text.insert_str(
						text.len() - 1,
						match kind {
							"exact" => "\\n",
							"glob" => "*",
							_ => "",
						},
					);
				}
				let (label, about) = (text.clone().into(), about.into());
				Name { what: What::Pattern, label, text, about, is_open: inside.is_empty() }
			});
			let mut patterns = patterns.collect::<Vec<_>>();
			patterns.sort_by_key(|name| !name.is_open);
			offer.names.extend(patterns);
		}
		// half of a number is one too, which a key must not make longer
		if place.typed.is_empty() {
			let numbers = Self::NUMBERS.into_iter().filter(|_| takes(Kind::Number)).map(|name| (What::Number, name));
			let operations = Self::OPERATIONS.into_iter().filter(|_| takes(Kind::Operation));
			let fixed = numbers.chain(operations.map(|name| (What::Operation, name)));
			offer.names.extend(fixed.map(|(what, (text, about))| Name {
				what,
				label: text.into(),
				text: text.into(),
				about: about.into(),
				is_open: false,
			}));
		}
		// what stands there already is no news
		let written = &text[place.word];
		offer.names.retain(|name| name.text != written);
		offer.names.truncate(Self::OFFERED);
		offer
	}
}

/// where the keys go and what stands there
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Typing {
	text: SharedString,
	cursor: usize,
	is_focused: bool,
}

/// the list below the field of a revset, with what goes where the cursor is and the names that fit there
pub struct Suggestions {
	input: Entity<InputState>,
	names: Arc<Names>,
	/// what the list is for, and until it changes a list that was closed stays closed
	seen: Typing,
	help: Help,
	offer: Offer,
	/// whether the last thing i did was a key and no move of the cursor
	is_typed: bool,
	/// whether i closed it or took a name
	is_closed: bool,
	selected: Option<usize>,
	_looking: Task<()>,
	_following: [Subscription; 2],
}

impl Suggestions {
	pub fn new(input: Entity<InputState>, window: &mut Window, cx: &mut Context<Self>) -> Self {
		let text = input.read(cx).value();
		Self {
			// a move of the cursor only tells that something is new, and the field getting the keys only what it is
			_following: [
				cx.observe_in(&input, window, |this, _, window, cx| this.follow(window, cx)),
				cx.subscribe_in(&input, window, |this, _, _: &InputEvent, window, cx| this.follow(window, cx)),
			],
			input,
			names: Arc::default(),
			seen: Typing { text, ..Typing::default() },
			help: Help::default(),
			offer: Offer::default(),
			is_typed: false,
			is_closed: false,
			selected: None,
			_looking: Task::ready(()),
		}
	}

	/// takes what there is to name by now
	pub fn know(&mut self, names: Names, cx: &mut Context<Self>) {
		self.names = Arc::new(names);
		self.look(cx);
	}

	fn typing(&self, window: &Window, cx: &App) -> Typing {
		let input = self.input.read(cx);
		Typing { text: input.value(), cursor: input.cursor(), is_focused: input.focus_handle(cx).is_focused(window) }
	}

	fn follow(&mut self, window: &mut Window, cx: &mut Context<Self>) {
		let now = self.typing(window, cx);
		if now == self.seen {
			return;
		}
		self.is_typed = now.text != self.seen.text;
		(self.seen, self.is_closed, self.selected) = (now, false, None);
		self.look(cx);
	}

	fn look(&mut self, cx: &mut Context<Self>) {
		let (text, cursor, names) = (self.seen.text.clone(), self.seen.cursor, self.names.clone());
		self.help = Help::at(names.table, &text, cursor);
		// a repository can have many files
		let offer = cx.background_spawn(async move { names.offer(&text, cursor) });
		self._looking = cx.spawn(async move |this, cx| {
			let offer = offer.await;
			// the view may be closed by now
			this
				.update(cx, |this, cx| {
					this.offer = offer;
					cx.notify();
				})
				.ok();
		});
		cx.notify();
	}

	/// the list is there while i type, and also where i come back to the parentheses of a function
	/// at a name that is done nothing comes up before the next key
	fn is_shown(&self) -> bool {
		let is_wanted = self.is_typed || self.help.is_inside() || self.help.begins();
		let has_any = self.help.is_inside() || !self.offer.names.is_empty();
		self.seen.is_focused && !self.is_closed && is_wanted && has_any
	}

	fn close(&mut self, _: &mut Window, cx: &mut Context<Self>) -> bool {
		let was_shown = self.is_shown();
		self.is_closed = true;
		cx.notify();
		was_shown
	}

	/// the one that the key for the first one puts in, which is for the next field where i typed nothing yet
	fn first(&self) -> Option<usize> {
		self.selected.or((!self.offer.is_unasked).then_some(0))
	}

	fn take_first(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
		self.first().is_some_and(|place| self.take(place, window, cx))
	}

	fn take_selected(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
		self.selected.is_some_and(|place| self.take(place, window, cx))
	}

	/// puts a name in and says whether it did
	fn take(&mut self, place: usize, window: &mut Window, cx: &mut Context<Self>) -> bool {
		let Some(name) = self.offer.names.get(place).filter(|_| self.is_shown()).cloned() else {
			return false;
		};
		// the names are for another text or another place where the keys were faster than the list
		let now = self.typing(window, cx);
		if now.text != self.offer.text || now.cursor != self.offer.cursor {
			return false;
		}
		let (word, is_last) = (self.offer.word.clone(), self.offer.is_last);
		self.input.update(cx, |input, cx| {
			input.set_selected_range(word, cx);
			input.replace(name.text, window, cx);
			let end = input.cursor();
			let next = match name.is_open {
				true => end - 1,
				false if is_last && input.value()[end..].starts_with(')') => end + 1,
				false => end,
			};
			input.set_selected_range(next..next, cx);
		});
		self.selected = None;
		// what goes into the parentheses is the next thing to offer
		if !name.is_open {
			(self.seen, self.is_closed) = (self.typing(window, cx), true);
		}
		cx.notify();
		true
	}

	fn go_up(&mut self, _: &mut Window, cx: &mut Context<Self>) -> bool {
		self.selected = self.selected.and_then(|place| place.checked_sub(1));
		cx.notify();
		self.is_shown()
	}

	fn go_down(&mut self, _: &mut Window, cx: &mut Context<Self>) -> bool {
		let last = self.offer.names.len().checked_sub(1);
		self.selected = last.map(|last| self.selected.map_or(0, |place| last.min(place + 1)));
		cx.notify();
		self.is_shown()
	}

	/// the field with the list below it, where the keys are for the list first
	pub fn below(list: &Entity<Self>, field: impl IntoElement) -> Div {
		type Act = fn(&mut Suggestions, &mut Window, &mut Context<Suggestions>) -> bool;
		let asks = |act: Act| {
			let list = list.clone();
			move |window: &mut Window, cx: &mut App| {
				if list.update(cx, |list, cx| act(list, window, cx)) {
					cx.stop_propagation();
				}
			}
		};
		let (up, down) = (asks(Self::go_up), asks(Self::go_down));
		let (tab, enter, escape) = (asks(Self::take_first), asks(Self::take_selected), asks(Self::close));
		div()
			.relative()
			.capture_action(move |_: &MoveUp, window, cx| up(window, cx))
			.capture_action(move |_: &MoveDown, window, cx| down(window, cx))
			.capture_action(move |_: &IndentInline, window, cx| tab(window, cx))
			.capture_action(move |_: &Enter, window, cx| enter(window, cx))
			.capture_action(move |_: &Escape, window, cx| escape(window, cx))
			.child(field)
			// it lies over what is below, which would move with each key otherwise
			.child(div().absolute().top_full().left_0().w_full().child(deferred(list.clone())))
	}

	fn row(&self, place: usize, name: &Name, cx: &Context<Self>) -> impl IntoElement + use<> {
		let theme = cx.theme();
		let is_selected = self.selected == Some(place);
		let quiet = if is_selected { white() } else { theme.muted_foreground };
		// it stands beside the one that the key puts in
		let key = (self.first() == Some(place)).then(|| {
			let key = div().debug_selector(move || format!("tab takes {place}")).flex_none().px_1().rounded_sm();
			key.border_1().border_color(quiet.opacity(0.5)).text_xs().text_color(quiet).child("Tab")
		});
		let (label, about) = (name.label.clone(), name.about.clone());
		let selector = format!("suggestion {label}");
		h_flex()
			.id(place)
			.debug_selector(move || selector)
			.role(Role::ListItem)
			.aria_label(label.clone())
			.h(px(26.))
			.px_2()
			.gap_2()
			.rounded_sm()
			.map(|row| match is_selected {
				true => row.bg(rgb(Gooey::SELECTED)).text_color(white()),
				false => row.hover(|row| row.bg(Gooey::hovered(cx))),
			})
			.on_click(cx.listener(move |this, _, window, cx| {
				this.take(place, window, cx);
			}))
			.child(Icon::new(name.what.icon()).xsmall().text_color(quiet))
			// a long name has to end somewhere, and it says more than what stands beside it
			.child(div().flex_none().max_w(relative(0.7)).truncate().font_family(theme.mono_font_family.clone()).child(label))
			.child(div().flex_1().truncate().text_xs().text_color(quiet).child(about))
			.children(key)
	}
}

impl Render for Suggestions {
	fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
		let list = self.is_shown().then(|| {
			let has_help = self.help.is_inside() || self.offer.is_unasked;
			let rows = self.offer.names.iter().enumerate();
			let theme = cx.theme();
			v_flex()
				.debug_selector(|| String::from("suggestions"))
				.mt_1()
				.p_1()
				.rounded_md()
				.border_1()
				.border_color(theme.border)
				.bg(theme.popover)
				.text_color(theme.popover_foreground)
				.shadow_lg()
				.text_sm()
				.occlude()
				// a click on a name leaves the cursor where it is
				.on_mouse_down(MouseButton::Left, |_, window, _| window.prevent_default())
				.children(has_help.then(|| self.help.render(cx)))
				.children(rows.map(|(place, name)| self.row(place, name, cx)).collect::<Vec<_>>())
		});
		div().children(list)
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{Names, Table, What},
		crate::{
			sandbox::Sandbox,
			vcs::{ChangeId, Commit, Revision},
		},
		std::{fs, sync::Arc},
	};

	impl Names {
		fn sample() -> Self {
			let text = |names: &[&str]| names.iter().copied().map(String::from).collect::<Vec<_>>();
			let table = Table::for_jj("0.48.0").expect("a table").table;
			Self {
				table: Some(table),
				functions: table.functions.iter().map(Names::function).collect(),
				revsets: text(&["team", "taken"]),
				bookmarks: text(&["main", "feature/x-1", "odd name", "taken", "a{b}"]),
				remote_bookmarks: ["main", "theirs"].map(|name| (String::from(name), String::from("origin"))).to_vec(),
				tags: text(&["v1.0"]),
				remotes: text(&["origin", "fork"]),
				people: text(&["Ann \"A\" Lee", "ann@example.invalid", "bot[bot]"]),
				files: Arc::new(text(&["src/main.rs", "src/a b.rs", "main"])),
				changes: Arc::new(
					["kwab", "zxcv", "kwrt", "mnop", "qrst", "uvwx"]
						.map(|letters| Commit {
							hash: letters.replace(|_| true, "a1").repeat(5),
							subject: format!("about {letters}").into(),
							revision: Some(Box::new(Revision {
								change: ChangeId { letters: letters.repeat(8), unique: 3, offset: None },
								immutable: None,
								is_empty: false,
								is_conflicted: false,
								is_hidden: false,
								is_below: false,
							})),
							..Commit::default()
						})
						.to_vec(),
				),
			}
		}

		/// what a text becomes with the first name, where a bar stands for the cursor
		fn first(&self, text: &str) -> Option<String> {
			let (before, behind) = text.split_once('|').expect("a cursor");
			let text = [before, behind].concat();
			let offer = self.offer(&text, before.len());
			let name = offer.names.first()?;
			Some([&text[..offer.word.start], &name.text, &text[offer.word.end..]].concat())
		}
	}

	#[test]
	fn offer_test_name_gets_the_quotes_that_jj_needs_and_replaces_the_whole_word() {
		let names = Names::sample();
		for (typed, expected) in [
			("mai|", Some("main")),
			("fea|", Some("feature/x-1")),
			("odd|", Some("\"odd name\"")),
			// the revset with this name comes first, and the bookmark only with quotes
			("take|", Some("taken")),
			("bookmarks(take|)", Some("bookmarks(\"taken\")")),
			("bookmarks(a{|", Some("bookmarks(exact:\"a{b}\"")),
			("bookmarks(exact:a{|)", Some("bookmarks(exact:\"a{b}\")")),
			("remote_bookmarks(main, remote=f|)", Some("remote_bookmarks(main, remote=fork)")),
			("author(Ann|)", Some("author(\"Ann \\\"A\\\" Lee\")")),
			("author(\"bot|\") & x", Some("author(exact:\"bot[bot]\") & x")),
			("files(src/a|)", Some("files(root:\"src/a b.rs\")")),
			// a folder stands for what is in it, and a sign of a pattern makes it one
			("files(|)", Some("files(root:\"src\")")),
			("files(sr|)", Some("files(root:\"src\")")),
			("files(src & ~ma|)", Some("files(src & ~root:\"main\")")),
			("files(root-file:sr|)", Some("files(root-file:\"src/a b.rs\")")),
			("files(*.rs|)", Some("files(root-glob:\"*.rs\")")),
			("files(glob|)", Some("files(root-glob:\"\")")),
			("files(nowhere|)", Some("files(root-glob:\"**/*nowhere*\")")),
			("diff_lines(x, sr|)", Some("diff_lines(x, root:\"src\")")),
			("files(root:src/a|)", Some("files(root:\"src/a b.rs\")")),
			("conf|", Some("conflicts()")),
			("auth|(x)", Some("author(x)")),
			("v1|", Some("v1.0")),
			("|", Some("@")),
			("ancestors(|)", Some("ancestors(@)")),
			("main |", None),
			("zzzz|", None),
			// the start of an id, and what a change is about where only an id fits
			("kwr|", Some("kwrtkwrt")),
			("change_id(|)", Some("change_id(kwabkwab)")),
			("change_id(about mn|)", Some("change_id(mnopmnop)")),
			("commit_id(|)", Some("commit_id(a1a1a1a1a1a1)")),
			// a word alone would have to be the whole description
			("description(ma|)", Some("description(substring:\"ma\")")),
			("description(|)", Some("description(substring:\"\")")),
			("description(reg|)", Some("description(regex:\"\")")),
			("description(exact:ma|)", None),
			("author_date(|)", Some("author_date(after:\"yesterday\")")),
			("latest(mine(), |)", Some("latest(mine(), 1)")),
			("latest(mine(), 1|)", None),
			("at_operation(|, @)", Some("at_operation(@, @)")),
		] {
			assert_eq!(names.first(typed).as_deref(), expected, "{typed}");
		}
	}

	#[test]
	fn filesets_test_jj_finds_with_each_of_them_what_the_list_says() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("filesets");
		let files = ["[id]/x{y", "foo/bar/baz", "foobar", "odd \"name\".rs", "src/a.rs", "src/foo", "src/inner/b.rs"];
		for file in files {
			fs::create_dir_all(folder.join(file).parent().expect("a folder")).expect("made");
			fs::write(folder.join(file), file).expect("written");
			sandbox.jj(&folder, &["commit", &*format!("--message={file}").leak()]);
		}
		let names = Names { files: Arc::new(files.map(String::from).to_vec()), ..Names::sample() };
		for (typed, label, expected) in [
			("fo", "foo/", &["foo/bar/baz"][..]),
			("foo", "foobar", &["foobar"]),
			("foo", "root-glob:\"**/*foo*\"", &["foobar", "src/foo"]),
			("src/inn", "src/inner/", &["src/inner/b.rs"]),
			("odd", "odd \"name\".rs", &["odd \"name\".rs"]),
			("**/*.rs", "root-glob:\"**/*.rs\"", &["odd \"name\".rs", "src/a.rs", "src/inner/b.rs"]),
			("src ~ inner", "src/inner/", &["src/a.rs", "src/foo"]),
			("root-glob:\"src/inn", "src/inner/", &["src/inner/b.rs"]),
			("root-glob:\"[id", "[id]/", &["[id]/x{y"]),
			("root-glob:\"x{", "[id]/x{y", &["[id]/x{y"]),
			("[id", "[id]/", &["[id]/x{y"]),
			("x{", "[id]/x{y", &["[id]/x{y"]),
		] {
			let text = format!("files({typed}");
			let offer = names.offer(&text, text.len());
			let name = offer.names.iter().find(|name| name.label == label);
			let name = name.unwrap_or_else(|| panic!("{label} for {typed} in {:?}", offer.names));
			let revset = [&text[..offer.word.start], &name.text, ")"].concat();
			let log = ["log", "--no-graph", "--template=description", "--revisions", &*revset.clone().leak()];
			let mut found = sandbox.jj(&folder, &log).output.split(|byte| *byte == b'\n').map(Vec::from).collect::<Vec<_>>();
			found.retain(|line| !line.is_empty());
			found.sort_unstable();
			let found = found.into_iter().map(|line| String::from_utf8(line).expect("text")).collect::<Vec<_>>();
			assert_eq!(found, expected, "{revset}");
		}
	}

	#[test]
	fn offer_test_names_that_begin_with_it_come_first_and_never_more_than_fit() {
		let names = Names::sample();
		let labels = |typed: &str| {
			names
				.offer(typed, typed.len())
				.names
				.iter()
				.map(|name| (name.what, String::from(&*name.label)))
				.collect::<Vec<_>>()
		};
		let found = labels("re");
		assert_eq!(found.len(), Names::OFFERED);
		assert!(found[0].1.starts_with("re"), "{found:?}");
		assert_eq!(labels("main"), [(What::Bookmark, String::from("main@origin"))]);
		// inside of a function with one kind of name all of them are there before the first letter
		let remotes = [(What::Remote, String::from("origin")), (What::Remote, String::from("fork"))];
		assert_eq!(labels("remote_bookmarks(remote=")[..2], remotes);
		assert_eq!(labels("change_id(").len(), Names::LATEST);
		assert_eq!(Names::default().offer("mai", 3).names.len(), 0);
	}

	#[test]
	fn offer_test_names_are_only_of_the_kind_that_fits_there() {
		let mut names = Names::sample();
		let revision = Arc::make_mut(&mut names.changes)[0].revision.as_mut().expect("of jj");
		// one of two versions, which jj takes with its number everywhere but in the function
		revision.change.offset = Some(0);
		for (text, fits, does_not) in [
			("bookmarks(", "main", "theirs"),
			("remote_bookmarks(", "theirs", "feature/x-1"),
			("author_name(", "Ann \"A\" Lee", "ann@example.invalid"),
			("author_email(", "ann@example.invalid", "Ann \"A\" Lee"),
			("change_id(kwab", "kwabkwab", "kwabkwab/0"),
			("kwab", "kwabkwab/0", "kwabkwab"),
		] {
			let labels = names.offer(text, text.len()).names.into_iter().map(|name| name.label).collect::<Vec<_>>();
			assert!(labels.iter().any(|label| *label == fits), "{text} {labels:?}");
			assert!(labels.iter().all(|label| *label != does_not), "{text} {labels:?}");
		}
		let behind_a_name = names.offer("main@or", 7).names;
		assert!(behind_a_name.iter().all(|name| name.what == What::Remote), "{behind_a_name:?}");
	}

	#[test]
	fn offer_test_each_pattern_for_a_whole_description_finds_it() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_repository("described");
		sandbox.jj_commit(&folder, "fix bug");
		let text = "description(\"fix bug";
		let offer = Names::sample().offer(text, text.len());
		let patterns = offer.names.iter().filter(|name| name.what == What::Pattern).collect::<Vec<_>>();
		assert!(patterns.len() > 2, "{patterns:?}");
		for name in patterns {
			let revset = [&text[..offer.word.start], &name.text, ")"].concat();
			assert_eq!(sandbox.jj_id(&folder, &revset), sandbox.jj_id(&folder, "@-"), "{revset}");
		}
	}
}
