use {
	super::Gooey,
	crate::{command::Invocation, jj::Revsets, query::Query, vcs::References},
	gpui::{App, Context, Entity, ParentElement, SharedString, Styled, Task, Window, div, prelude::*, rgb, white},
	gpui_component::{
		ActiveTheme, Icon, IndexPath, Sizable, h_flex,
		input::InputState,
		list::{ListDelegate, ListItem, ListState},
	},
	gpui_kit_assets::IconName,
	jj_revset_table::{Kind, Table},
	std::{collections::BTreeSet, ffi::OsString, mem, ops::Range, sync::Arc},
};

/// what a name stands for, which decides how it is written into a revset
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum What {
	/// with whether it takes something
	Function(bool),
	Revset,
	Bookmark,
	Tag,
	Remote,
	Person,
	File,
}

impl What {
	fn icon(self) -> IconName {
		match self {
			Self::Function(_) => IconName::SquareFunction,
			Self::Revset => IconName::List,
			Self::Bookmark => IconName::Bookmark,
			Self::Tag => IconName::Tag,
			Self::Remote => IconName::Server,
			Self::Person => IconName::User,
			Self::File => IconName::File,
		}
	}
}

/// everything that can be named in a revset
#[derive(Default)]
pub struct Names {
	pub table: Option<&'static Table>,
	/// each with whether it takes something
	functions: Vec<(String, bool)>,
	revsets: Vec<String>,
	bookmarks: Vec<String>,
	/// the ones of the remotes as a name with its remote
	remote_bookmarks: Vec<(String, String)>,
	tags: Vec<String>,
	remotes: Vec<String>,
	people: Vec<String>,
	files: Arc<Vec<String>>,
}

/// one name that fits
#[derive(Clone, Debug, PartialEq, Eq)]
struct Name {
	what: What,
	label: SharedString,
	/// what is written for it
	text: String,
}

/// the names that fit at the cursor, for a text in which it stood at a place
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Offer {
	names: Vec<Name>,
	text: SharedString,
	cursor: usize,
	/// what a name replaces
	word: Range<usize>,
}

impl Names {
	/// how many names show at once
	const OFFERED: usize = 5;

	pub fn new(
		table: Option<&'static Table>,
		revsets: Option<&Revsets>,
		references: Option<&References>,
		people: &BTreeSet<String>,
		files: &Arc<Vec<String>>,
	) -> Self {
		let mut names = Self { table, people: people.iter().cloned().collect(), files: files.clone(), ..Self::default() };
		let known = table.into_iter().flat_map(|table| &table.functions);
		names.functions.extend(known.map(|function| (String::from(function.name), !function.arguments.is_empty())));
		if let Some(revsets) = revsets {
			names.revsets.extend(revsets.all.iter().filter_map(|revset| revset.name.clone()));
			for function in revsets.functions() {
				let (name, takes) = function.split_once('(').unwrap_or((function, ")"));
				if !names.functions.iter().any(|(known, _)| known == name) {
					names.functions.push((String::from(name), takes != ")"));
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

	/// what fits where the cursor stands, the closest first
	fn offer(&self, text: &str, cursor: usize) -> Offer {
		let mut offer = Offer { text: String::from(text).into(), cursor, ..Offer::default() };
		let Some(place) = self.table.map(|table| table.place(text, cursor)) else {
			return offer;
		};
		offer.word = place.word.clone();
		let takes = |kind: Kind| place.kinds.contains(&kind);
		// anything can begin a revset, so nothing is offered before the first letter
		if takes(Kind::Revset) && place.typed.is_empty() {
			return offer;
		}
		// a name behind `exact:` and the like only needs its quotes
		let has_kind = text[..place.word.start].trim_end().ends_with(':');
		let is_called = text[place.word.end..].starts_with('(');
		let mut fitting = Vec::<Name>::new();
		let mut add = |what: What, label: &str, text: String| {
			if !fitting.iter().any(|name| name.text == text) {
				fitting.push(Name { what, label: String::from(label).into(), text });
			}
		};
		if takes(Kind::Revset) {
			for (name, takes_something) in &self.functions {
				let text = if is_called { name.clone() } else { format!("{name}()") };
				add(What::Function(*takes_something && !is_called), name, text);
			}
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
			for name in self.bookmarks.iter().chain(self.remote_bookmarks.iter().map(|(name, _)| name)) {
				add(What::Bookmark, name, self.pattern(name, has_kind));
			}
		}
		if takes(Kind::Tag) {
			self.tags.iter().for_each(|name| add(What::Tag, name, self.pattern(name, has_kind)));
		}
		if takes(Kind::Remote) {
			self.remotes.iter().for_each(|name| add(What::Remote, name, self.pattern(name, has_kind)));
		}
		let people = [Kind::AuthorName, Kind::AuthorEmail, Kind::CommitterName, Kind::CommitterEmail];
		if people.into_iter().any(takes) {
			self.people.iter().for_each(|name| add(What::Person, name, self.pattern(name, has_kind)));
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
			let files = self.files.iter().map(String::as_str);
			let order = match query.is_empty() {
				true => (0..self.files.len().min(Self::OFFERED)).collect::<Vec<_>>(),
				false => query.closest_files(files),
			};
			offer.names.extend(order.into_iter().take(Self::OFFERED + 1).map(|place| {
				let file = &self.files[place];
				// the terminal can use the revset from any folder, so the path says where it begins
				let text = Invocation::quoted(file);
				let text = if has_kind { text } else { format!("root:{text}") };
				Name { what: What::File, label: file.clone().into(), text }
			}));
		}
		// what stands there already is no news
		let written = &text[place.word];
		offer.names.retain(|name| name.text != written);
		offer.names.truncate(Self::OFFERED);
		offer
	}
}

/// the list below the field of a revset, with the names that fit at the cursor
pub struct Suggestions {
	input: Entity<InputState>,
	pub names: Arc<Names>,
	offer: Offer,
	/// the text that a name was just put into, for which nothing comes up again
	done: Option<SharedString>,
	selected: Option<usize>,
}

impl Suggestions {
	pub fn new(input: Entity<InputState>) -> Self {
		Self { input, names: Arc::default(), offer: Offer::default(), done: None, selected: None }
	}

	/// takes the names away, without which a key would put in one that isn't in sight anymore
	pub fn close(&mut self) {
		self.offer = Offer::default();
	}

	/// puts the name in that is selected, or else the first one, and says whether it did
	pub fn take(&mut self, window: &mut Window, cx: &mut App) -> bool {
		let offer = mem::take(&mut self.offer);
		let Some(name) = offer.names.get(self.selected.take().unwrap_or_default()).cloned() else {
			return false;
		};
		// the names are for another text or another place where the keys were faster than the list
		let input = self.input.read(cx);
		if input.value() != offer.text || input.cursor() != offer.cursor {
			return false;
		}
		let takes_something = name.what == What::Function(true);
		let text = [&offer.text[..offer.word.start], &name.text, &offer.text[offer.word.end..]].concat();
		// what goes into the parentheses is the next thing to offer
		self.done = (!takes_something).then(|| text.into());
		self.input.update(cx, |input, cx| {
			input.set_selected_range(offer.word, cx);
			input.replace(name.text, window, cx);
			if takes_something {
				let inside = input.cursor() - 1;
				input.set_selected_range(inside..inside, cx);
			}
		});
		true
	}
}

impl ListDelegate for Suggestions {
	type Item = ListItem;

	fn perform_search(&mut self, _: &str, window: &mut Window, cx: &mut Context<ListState<Self>>) -> Task<()> {
		let input = self.input.read(cx);
		let (text, cursor, names) = (input.value(), input.cursor(), self.names.clone());
		if self.done.as_ref() == Some(&text) {
			self.offer = Offer::default();
			return Task::ready(());
		}
		self.done = None;
		// a repository can have many files
		let offer = cx.background_spawn(async move { names.offer(&text, cursor) });
		cx.spawn_in(window, async move |list, cx| {
			let offer = offer.await;
			// the view may be closed by now
			list
				.update(cx, |list, cx| {
					list.delegate_mut().offer = offer;
					cx.notify();
				})
				.ok();
		})
	}

	fn items_count(&self, _: usize, _: &App) -> usize {
		self.offer.names.len()
	}

	fn item_accessibility_label(&self, place: IndexPath, _: &App) -> Option<SharedString> {
		self.offer.names.get(place.row).map(|name| name.label.clone())
	}

	fn render_item(&mut self, place: IndexPath, _: &mut Window, cx: &mut Context<ListState<Self>>) -> Option<Self::Item> {
		let name = self.offer.names.get(place.row)?;
		let is_selected = self.selected == Some(place.row);
		let theme = cx.theme();
		let quiet = if is_selected { white() } else { theme.muted_foreground };
		let label = match name.what {
			What::Function(_) => SharedString::from(format!("{}()", name.label)),
			_ => name.label.clone(),
		};
		// the first one is there for a key, and the others for the arrows
		let key = (place.row == 0).then(|| {
			div().flex_none().px_1().rounded_sm().border_1().border_color(quiet.opacity(0.5)).text_xs().child("Tab")
		});
		let row = h_flex()
			.w_full()
			.gap_2()
			.child(Icon::new(name.what.icon()).xsmall().text_color(quiet))
			.child(div().flex_1().truncate().font_family(theme.mono_font_family.clone()).text_sm().child(label.clone()))
			.children(key.map(|key| key.text_color(quiet)));
		let item = ListItem::new(place.row).debug_selector(move || format!("suggestion {label}")).child(row);
		Some(item.when(is_selected, |item| item.bg(rgb(Gooey::SELECTED)).text_color(white())))
	}

	fn set_selected_index(&mut self, place: Option<IndexPath>, _: &mut Window, cx: &mut Context<ListState<Self>>) {
		self.selected = place.map(|place| place.row);
		cx.notify();
	}

	fn confirm(&mut self, _: bool, window: &mut Window, cx: &mut Context<ListState<Self>>) {
		self.take(window, cx);
	}

	/// escape closes the list, and tab is for the next field again
	fn cancel(&mut self, _: &mut Window, _: &mut Context<ListState<Self>>) {
		self.close();
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{Names, Table, What},
		std::sync::Arc,
	};

	impl Names {
		fn sample() -> Self {
			let text = |names: &[&str]| names.iter().copied().map(String::from).collect::<Vec<_>>();
			let table = Table::for_jj("0.48.0").expect("a table").table;
			Self {
				table: Some(table),
				functions: table
					.functions
					.iter()
					.map(|function| (String::from(function.name), !function.arguments.is_empty()))
					.collect(),
				revsets: text(&["team", "taken"]),
				bookmarks: text(&["main", "feature/x-1", "odd name", "taken", "a{b}"]),
				remote_bookmarks: vec![(String::from("main"), String::from("origin"))],
				tags: text(&["v1.0"]),
				remotes: text(&["origin", "fork"]),
				people: text(&["Ann \"A\" Lee", "ann@example.invalid", "bot[bot]"]),
				files: Arc::new(text(&["src/main.rs", "src/a b.rs", "main"])),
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
			("files(root:src/a|)", Some("files(root:\"src/a b.rs\")")),
			("conf|", Some("conflicts()")),
			("auth|(x)", Some("author(x)")),
			("v1|", Some("v1.0")),
			("|", None),
			("main |", None),
			("description(ma|)", None),
			("zzzz|", None),
		] {
			assert_eq!(names.first(typed).as_deref(), expected, "{typed}");
		}
	}

	#[test]
	fn offer_test_names_that_begin_with_it_come_first_and_never_more_than_five() {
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
		assert_eq!(labels("remote_bookmarks(remote=").len(), 2);
		assert_eq!(Names::default().offer("mai", 3).names.len(), 0);
	}
}
