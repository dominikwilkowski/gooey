use {
	super::{Gooey, revset_view::RevsetView},
	crate::query::Query,
	gpui::{App, Context, ElementId, FontWeight, IntoElement, ParentElement, SharedString, Styled, div, prelude::*, px},
	gpui_component::{ActiveTheme, Icon, Sizable, h_flex, input::Input, v_flex},
	gpui_kit_assets::IconName,
	jj_revset_table::{Function, Table},
	std::{borrow::Cow, collections::BTreeSet},
};

/// what the list beside a revset is sorted into, by what somebody wants to find
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Category {
	Common,
	Combine,
	Around,
	Names,
	People,
	Content,
	State,
	One,
	/// what a jj has that this app doesn't know yet comes here too
	More,
}

/// one thing that can be written, which a click puts where the cursor is
#[derive(Clone, Debug, PartialEq, Eq)]
struct Entry {
	name: SharedString,
	/// what goes in front of the cursor, and what behind it
	before: &'static str,
	behind: &'static str,
	about: Cow<'static, str>,
	docs: String,
}

impl Category {
	const ALL: [Self; 9] = [
		Self::Common,
		Self::Combine,
		Self::Around,
		Self::Names,
		Self::People,
		Self::Content,
		Self::State,
		Self::One,
		Self::More,
	];
	/// what is there before i open or close any of them
	pub const OPEN: [Self; 2] = [Self::Common, Self::Combine];
	/// what is written most
	const COMMON: [(&'static str, &'static str, &'static str, &'static str); 7] = [
		("mine()", "mine()", "", "Changes you made"),
		("trunk()..", "trunk()..", "", "Everything that isn't in your main bookmark yet"),
		("bookmarks", "bookmarks(", ")", "Changes with a bookmark"),
		("remote_bookmarks", "remote_bookmarks(", ")", "Changes with a bookmark on a remote"),
		("conflicts()", "conflicts()", "", "Changes with a conflict"),
		("files", "files(", ")", "Changes to a file or a folder"),
		("author", "author(", ")", "Changes somebody made"),
	];
	const COMBINE: [(&'static str, &'static str, &'static str, &'static str); 3] = [
		("x & y", " & ", "", "And: changes that are in both, like mine() & conflicts()"),
		("x | y", " | ", "", "Or: changes that are in one of them, like bookmarks() | tags()"),
		("x ~ y", " ~ ", "", "But not: changes that are in the first and not in the second, like mine() ~ empty()"),
	];

	fn title(self) -> &'static str {
		match self {
			Self::Common => "Common",
			Self::Combine => "Combine Them",
			Self::Around => "Before and After a Change",
			Self::Names => "Bookmarks, Tags and Remotes",
			Self::People => "People and Dates",
			Self::Content => "Descriptions and Files",
			Self::State => "State of a Change",
			Self::One => "One Change or a Few",
			Self::More => "More",
		}
	}

	/// the functions of jj that belong here, by their names
	fn functions(self) -> &'static [&'static str] {
		match self {
			Self::Common | Self::Combine | Self::More => &[],
			Self::Around => &[
				"parents",
				"children",
				"ancestors",
				"descendants",
				"first_parent",
				"first_ancestors",
				"reachable",
				"connected",
				"heads",
				"roots",
				"fork_point",
				"merge_point",
			],
			Self::Names => &[
				"trunk",
				"bookmarks",
				"remote_bookmarks",
				"tracked_remote_bookmarks",
				"untracked_remote_bookmarks",
				"tags",
				"remote_tags",
				"tracked_remote_tags",
				"untracked_remote_tags",
			],
			Self::People => &[
				"mine",
				"author",
				"author_name",
				"author_email",
				"author_date",
				"committer",
				"committer_name",
				"committer_email",
				"committer_date",
			],
			Self::Content => &[
				"description",
				"subject",
				"files",
				"diff_lines",
				"diff_lines_added",
				"diff_lines_removed",
				"diff_contains",
				"empty",
			],
			Self::State => &[
				"conflicts",
				"divergent",
				"merges",
				"forks",
				"signed",
				"mutable",
				"immutable",
				"immutable_heads",
				"visible",
				"hidden",
				"visible_heads",
				"working_copies",
			],
			Self::One => &["change_id", "commit_id", "latest", "root", "all", "none", "at_operation"],
		}
	}

	/// the functions of a jj that belong here, in the order of this list
	fn of(self, table: &'static Table) -> Vec<&'static Function> {
		match self {
			Self::More => {
				let is_known = |name: &str| Self::ALL.into_iter().any(|category| category.functions().contains(&name));
				table.functions.iter().filter(|function| !is_known(function.name)).collect()
			}
			_ => self.functions().iter().filter_map(|name| table.function(name)).collect(),
		}
	}

	/// the page of a jj about revsets, at a function where the browser can go to some text, and else at their list
	fn docs(table: Option<&Table>, function: Option<&Function>, part: &str) -> String {
		let version = table.map_or(String::from("latest"), |table| format!("v{}", table.version));
		let page = format!("https://docs.jj-vcs.dev/{version}/revsets/");
		match function {
			None => format!("{page}#{part}"),
			Some(function) if function.alias => format!("{page}#built-in-aliases"),
			Some(function) => {
				let text = format!("{}:", function.signature).bytes().fold(String::new(), |text, byte| match byte {
					b'a'..=b'z' | b'0'..=b'9' | b'_' => text + &char::from(byte).to_string(),
					_ => format!("{text}%{byte:02X}"),
				});
				format!("{page}#functions:~:text={text}")
			}
		}
	}

	fn entries(self, table: Option<&'static Table>) -> Vec<Entry> {
		let fixed: &[_] = match self {
			Self::Common => &Self::COMMON,
			Self::Combine => &Self::COMBINE,
			_ => &[],
		};
		let fixed = fixed.iter().map(|(name, before, behind, about)| {
			let function = before.split_once('(').and_then(|(name, _)| table?.function(name));
			let docs = Self::docs(table, function, "operators");
			Entry { name: (*name).into(), before, behind, about: (*about).into(), docs }
		});
		let functions = table.into_iter().flat_map(|table| self.of(table)).map(|function| {
			let signature = function.signature;
			let (before, behind) = match function.arguments.is_empty() {
				true => (signature, ""),
				false => (signature.find('(').map_or(signature, |open| &signature[..=open]), ")"),
			};
			let about = function.description.replace('`', "").into();
			Entry { name: signature.into(), before, behind, about, docs: Self::docs(table, Some(function), "") }
		});
		fixed.chain(functions).collect()
	}

	/// everything that has the words, and each thing once, as some are in several categories
	fn found(query: &Query, table: Option<&'static Table>) -> Vec<Entry> {
		let mut seen = BTreeSet::new();
		// what jj says about a function goes before my own words
		let (fixed, functions) = Self::ALL.into_iter().partition::<Vec<_>, _>(|category| Self::OPEN.contains(category));
		let entries = functions.into_iter().chain(fixed).flat_map(|category| category.entries(table));
		let mut entries = entries.filter(|entry| seen.insert(entry.before)).collect::<Vec<_>>();
		entries.retain(|entry| query.is_in(&format!("{} {}", entry.name, entry.about)));
		entries
	}
}

impl Entry {
	fn render(self, place: ElementId, cx: &Context<RevsetView>) -> impl IntoElement + use<> {
		let theme = cx.theme();
		let Self { name, before, behind, about, docs } = self;
		let label = match behind.is_empty() || name.contains('(') {
			true => name.clone(),
			false => SharedString::from(format!("{name}()")),
		};
		let (selector, docs_selector) = (format!("write {name}"), format!("docs {name}"));
		let blue = theme.blue;
		v_flex()
			.id(place)
			.debug_selector(move || selector)
			.px_2()
			.py_2()
			.gap_1()
			.rounded_md()
			.hover(|row| row.bg(Gooey::hovered(cx)))
			.on_click(cx.listener(move |this, _, window, cx| this.insert(before, behind, window, cx)))
			.child(
				h_flex()
					.gap_2()
					.child(div().flex_1().min_w_0().font_family(theme.mono_font_family.clone()).text_sm().child(label))
					.child(
						div()
							.id("docs")
							.debug_selector(move || docs_selector)
							.flex_none()
							.text_xs()
							.text_color(blue)
							.cursor_pointer()
							.hover(|link| link.underline())
							.child("Docs")
							.on_click(move |_, _, cx| {
								// the row below would write it into the field
								cx.stop_propagation();
								cx.open_url(&docs);
							}),
					),
			)
			.child(div().text_xs().text_color(theme.muted_foreground).child(about.into_owned()))
	}
}

impl RevsetView {
	fn category(&self, category: Category, cx: &Context<Self>) -> Option<impl IntoElement + use<>> {
		let (title, is_open) = (category.title(), self.categories.contains(&category));
		let entries = category.entries(self.table);
		let count = entries.len();
		let arrow = if is_open { IconName::ChevronDown } else { IconName::ChevronRight };
		let heading = h_flex()
			.id(title)
			.debug_selector(move || format!("category {title}"))
			.mt_2()
			.px_2()
			.py_1()
			.gap_1()
			.rounded_md()
			.text_xs()
			.font_weight(FontWeight::SEMIBOLD)
			.text_color(cx.theme().muted_foreground)
			.hover(|row| row.bg(Gooey::hovered(cx)))
			.on_click(cx.listener(move |this, _, _, cx| {
				if !this.categories.remove(&category) {
					this.categories.insert(category);
				}
				cx.notify();
			}))
			.child(Icon::new(arrow).xsmall())
			.child(div().flex_1().child(title))
			.child(count.to_string());
		let rows = entries.into_iter().filter(|_| is_open).enumerate();
		let rows = rows.map(|(place, entry)| entry.render((title, place).into(), cx));
		(count > 0).then(|| v_flex().gap_1().child(heading).children(rows))
	}

	/// what can be written, in categories, or what has the words that are looked for
	pub(super) fn writable(&self, cx: &Context<Self>) -> impl IntoElement + use<> {
		let theme = cx.theme();
		let query = Query::new(&self.search.read(cx).value());
		let list = v_flex().id("writable").flex_1().min_h_0().overflow_y_scroll().px_1().pb_3();
		let list = match query.is_empty() {
			true => list.children(Category::ALL.into_iter().filter_map(|category| self.category(category, cx))),
			false => {
				let found = Category::found(&query, self.table);
				let nothing = found
					.is_empty()
					.then(|| div().p_2().text_sm().text_color(theme.muted_foreground).child("No function has these words"));
				let found = found.into_iter().enumerate();
				list.gap_1().pt_2().children(nothing).children(found.map(|(place, entry)| entry.render(place.into(), cx)))
			}
		};
		v_flex()
			.size_full()
			.child(
				h_flex()
					.flex_none()
					.h(px(32.))
					.px_3()
					.border_b_1()
					.border_color(theme.border)
					.font_weight(FontWeight::MEDIUM)
					.child("What You Can Write"),
			)
			.child(
				v_flex()
					.flex_none()
					.p_3()
					.pb_0()
					.gap_2()
					.child(Input::new(&self.search).small().aria_label("Search").cleanable(true))
					.child(Self::quiet("Click one to put it where the cursor is.", cx)),
			)
			.child(list)
	}

	fn quiet(words: &'static str, cx: &App) -> impl IntoElement + use<> {
		div().text_sm().text_color(cx.theme().muted_foreground).child(words)
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{Category, Query, Table},
		std::collections::BTreeSet,
	};

	#[test]
	fn of_test_every_function_of_every_known_jj_is_in_one_category() {
		for table in Table::all() {
			let sorted = Category::ALL.into_iter().flat_map(|category| category.of(table)).map(|function| function.name);
			let sorted = sorted.collect::<Vec<_>>();
			let all = table.functions.iter().map(|function| function.name).collect::<BTreeSet<_>>();
			assert_eq!((sorted.len(), sorted.iter().copied().collect::<BTreeSet<_>>()), (table.functions.len(), all));
		}
		// a typo would put one of them under more, where nobody looks for it
		let more = Category::More.of(Table::for_jj("0.48.0").expect("a table").table);
		let more = more.iter().map(|function| function.name).collect::<Vec<_>>();
		let expected = ["bisect", "exactly", "present", "coalesce", "builtin_log", "builtin_immutable_heads"];
		assert_eq!(more, expected);
	}

	#[test]
	fn found_test_what_is_in_several_categories_comes_once() {
		let table = Some(Table::for_jj("0.48.0").expect("a table").table);
		let found = |words: &str| {
			let found = Category::found(&Query::new(words), table).into_iter();
			found.map(|entry| String::from(&*entry.name)).collect::<Vec<_>>()
		};
		assert_eq!(found("mine()").iter().filter(|name| *name == "mine()").count(), 1);
		assert_eq!(found("conflicts()").iter().filter(|name| *name == "conflicts()").count(), 1);
		assert_eq!(found("main bookmark"), ["trunk().."]);
		assert_eq!(found("zzzz"), [""; 0]);
	}

	#[test]
	fn docs_test_link_leads_to_the_version_and_the_function() {
		let table = Table::for_jj("0.48.0").expect("a table").table;
		let docs = |name: &str| Category::docs(Some(table), table.function(name), "operators");
		let page = "https://docs.jj-vcs.dev/v0.48.0/revsets/";
		assert_eq!(docs("parents"), format!("{page}#functions:~:text=parents%28x%2C%20%5Bdepth%5D%29%3A"));
		assert_eq!(docs("trunk"), format!("{page}#built-in-aliases"));
		assert_eq!(docs("none of them"), format!("{page}#operators"));
		assert_eq!(Category::docs(None, None, "operators"), "https://docs.jj-vcs.dev/latest/revsets/#operators");
	}
}
