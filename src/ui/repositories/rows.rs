use crate::{
	query::Query,
	repository::{Folder, ListError, Listed, Repositories},
};

/// one line of the list of repositories
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Row {
	Group { name: String, is_open: bool },
	Repository(Listed),
}

/// what is picked on the left, which is also what can be dragged there
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Picked {
	Group(String),
	Repository(Folder),
	/// the list of what my account has on github
	GitHub,
}

impl Row {
	/// the lines of the list: the groups with what is in them, and below them the repositories that are in none
	/// words leave only the repositories that have every one of them, also out of a group that is closed, and where
	/// none has, those that come near
	pub fn of(repositories: &Repositories, words: &str, is_open: impl Fn(&str) -> bool) -> Vec<Self> {
		let words = Query::new(words);
		let listed = repositories.listed().iter();
		let (found, _) = words.among(listed, |listed| &listed.name, Self::text);
		let members_of = |group: Option<&String>| {
			let members = found.iter().filter(|listed| listed.group.as_ref() == group);
			let members = members.map(|member| Self::Repository(Listed::clone(member)));
			members.collect::<Vec<_>>()
		};
		// the group with the closest one comes first while words are looked for
		let place = |group: Option<&String>| {
			let mut found = found.iter();
			let place = found.position(|listed| listed.group.as_ref() == group);
			place.filter(|_| !words.is_empty())
		};
		let mut groups = repositories.groups().iter().map(Some).collect::<Vec<_>>();
		groups.push(None);
		groups.sort_by_key(|group| place(*group));
		let mut rows = Vec::new();
		for group in groups {
			let members = members_of(group);
			let Some(name) = group else {
				rows.extend(members);
				continue;
			};
			// one without anything in it is there to be filled, and is nothing that words can find
			if !words.is_empty() && members.is_empty() {
				continue;
			}
			let is_open = !words.is_empty() || is_open(name);
			rows.push(Self::Group { name: name.clone(), is_open });
			if is_open {
				rows.extend(members);
			}
		}
		rows
	}

	/// what words are looked for in: the name, the group and the folder of a repository
	fn text(listed: &Listed) -> String {
		let group = listed.group.as_deref().unwrap_or_default();
		format!("{} {group} {}", listed.name, listed.folder)
	}

	pub fn picked(&self) -> Picked {
		match self {
			Self::Group { name, .. } => Picked::Group(name.clone()),
			Self::Repository(listed) => Picked::Repository(listed.folder.clone()),
		}
	}

	/// the group that the line is, or that it stands in
	fn group(&self) -> Option<&str> {
		match self {
			Self::Group { name, .. } => Some(name),
			Self::Repository(listed) => listed.group.as_deref(),
		}
	}

	/// a name that no group has yet
	pub fn new_group(repositories: &Repositories) -> String {
		let numbered = (2..).map(|number| format!("New Folder {number}"));
		let mut names = [String::from("New Folder")].into_iter().chain(numbered);
		names.find(|name| !repositories.groups().contains(name)).unwrap_or_default()
	}
}

impl Picked {
	/// puts what was dragged where it was dropped: before a repository and into the group of that one, to the end of
	/// a group, or out of every group at the end where it was dropped below the list
	/// a group stays whole and goes before the group that it was dropped on, or behind all others where it was
	/// dropped below the list, and stays where it is when it was dropped on a repository
	pub fn drop_onto(&self, onto: Option<&Row>, repositories: &mut Repositories) -> Result<(), ListError> {
		let group = onto.and_then(Row::group);
		match self {
			Self::Repository(folder) => {
				let before = match onto {
					Some(Row::Repository(listed)) => Some(&listed.folder),
					Some(Row::Group { .. }) | None => None,
				};
				repositories.set_group(folder, group)?;
				repositories.reorder(folder, before)
			}
			Self::Group(_) if matches!(onto, Some(Row::Repository(_))) => Ok(()),
			Self::Group(name) => repositories.reorder_group(name, group),
			Self::GitHub => Ok(()),
		}
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{Picked, Row},
		crate::repository::{Folder, Repositories},
	};

	impl Repositories {
		/// a, then b and d in a group with c in between, then e in another group
		fn grouped() -> Self {
			let mut repositories = Self::default();
			for (name, group) in [("a", None), ("b", Some("One")), ("c", None), ("d", Some("One")), ("e", Some("Two"))] {
				let folder = Folder::of(format!("/code/{name}"));
				repositories.add(folder.clone());
				assert_eq!(repositories.set_group(&folder, group), Ok(()));
			}
			repositories
		}

		/// the rows as they are read from top to bottom, where what is in a group stands behind a dash
		fn drawn(&self, words: &str, is_open: bool) -> Vec<String> {
			let rows = Row::of(self, words, |_| is_open).into_iter();
			let drawn = rows.map(|row| match row {
				Row::Group { name, is_open } => format!("{name} {is_open}"),
				Row::Repository(listed) if listed.group.is_some() => format!("- {}", listed.name),
				Row::Repository(listed) => listed.name,
			});
			drawn.collect()
		}

		fn row(&self, name: &str) -> Row {
			let mut rows = Row::of(self, "", |_| true).into_iter();
			let row = rows.find(|row| match row {
				Row::Group { name: group, .. } => group == name,
				Row::Repository(listed) => listed.name == name,
			});
			row.expect("a row")
		}
	}

	#[test]
	fn of_test_folders_stand_on_top_with_what_is_in_them_and_an_empty_one_is_there_too() {
		let mut repositories = Repositories::grouped();
		assert_eq!(repositories.add_group("Empty"), Ok(()));
		assert_eq!(repositories.drawn("", true), ["One true", "- b", "- d", "Two true", "- e", "Empty true", "a", "c"]);
		assert_eq!(repositories.drawn("", false), ["One false", "Two false", "Empty false", "a", "c"]);
		// words look for repositories, and nothing is in it
		assert_eq!(repositories.drawn("empty", true), [""; 0]);
	}

	#[test]
	fn of_test_words_find_what_is_in_a_closed_group_by_name_group_and_folder() {
		let repositories = Repositories::grouped();
		assert_eq!(repositories.drawn("two", false), ["Two true", "- e"]);
		assert_eq!(repositories.drawn("CODE/d", false), ["One true", "- d"]);
		assert_eq!(repositories.drawn("one two", false), [""; 0]);
	}

	#[test]
	fn of_test_typo_and_letters_with_gaps_find_a_repository_only_where_the_words_find_none() {
		let mut repositories = Repositories::default();
		for name in ["gooey", "gooes-away", "website"] {
			repositories.add(Folder::of(format!("/code/{name}")));
		}
		assert_eq!(repositories.drawn("gooey", true), ["gooey"]);
		assert_eq!(repositories.drawn("goeoy", true), ["gooey"]);
		assert_eq!(repositories.drawn("wbst", true), ["website"]);
		assert_eq!(repositories.drawn("wbx", true), [""; 0]);
	}

	#[test]
	fn of_test_whole_name_stands_first_also_above_the_groups_and_the_order_i_made_without_words() {
		let mut repositories = Repositories::default();
		for (name, group) in [
			("agooey", Some("One")),
			("my-gooey", Some("One")),
			("gooey-site", None),
			("g-o-o-e-y", None),
			("gooey", None),
			("a.gooey", Some("Two")),
		] {
			let folder = Folder::of(format!("/code/{name}"));
			repositories.add(folder.clone());
			assert_eq!(repositories.set_group(&folder, group), Ok(()));
		}
		assert_eq!(
			repositories.drawn("gooey", false),
			["gooey", "gooey-site", "One true", "- my-gooey", "- agooey", "Two true", "- a.gooey"]
		);
		let whole = repositories.drawn("", true);
		assert_eq!(
			whole,
			["One true", "- agooey", "- my-gooey", "Two true", "- a.gooey", "gooey-site", "g-o-o-e-y", "gooey"]
		);
	}

	#[test]
	fn new_group_test_never_gives_a_name_that_is_taken() {
		let mut repositories = Repositories::grouped();
		assert_eq!(Row::new_group(&repositories), "New Folder");
		for (name, group) in [("a", "New Folder"), ("c", "New Folder 2")] {
			let folder = Folder::of(format!("/code/{name}"));
			assert_eq!(repositories.set_group(&folder, Some(group)), Ok(()));
		}
		assert_eq!(Row::new_group(&repositories), "New Folder 3");
	}

	#[test]
	fn drop_onto_test_repository_lands_where_the_line_showed_it_and_none_is_lost() {
		let start = Repositories::grouped();
		let dropped = |name: &str, onto: Option<&str>| {
			let mut repositories = start.clone();
			let onto = onto.map(|onto| start.row(onto));
			let dragged = start.row(name).picked();
			let result = dragged.drop_onto(onto.as_ref(), &mut repositories);
			assert_eq!(result, Ok(()));
			assert_eq!(repositories.listed().len(), 5);
			repositories.drawn("", true)
		};
		let cases = [
			// before a repository, and into the folder of that one
			("a", Some("d"), "One true,- b,- a,- d,Two true,- e,c"),
			// out of its folder, before one that is in none
			("d", Some("a"), "One true,- b,Two true,- e,d,a,c"),
			("d", Some("c"), "One true,- b,Two true,- e,a,d,c"),
			// from one folder into another, and to its end
			("e", Some("One"), "One true,- b,- d,- e,Two true,a,c"),
			("c", Some("One"), "One true,- b,- d,- c,Two true,- e,a"),
			// within a folder, and to the end of it
			("d", Some("b"), "One true,- d,- b,Two true,- e,a,c"),
			("b", Some("One"), "One true,- d,- b,Two true,- e,a,c"),
			("d", Some("One"), "One true,- b,- d,Two true,- e,a,c"),
			// below the list, where a folder stays also when nothing is left in it
			("b", None, "One true,- d,Two true,- e,a,c,b"),
			("e", None, "One true,- b,- d,Two true,a,c,e"),
			// nowhere else
			("a", Some("a"), "One true,- b,- d,Two true,- e,a,c"),
			// a whole folder, before a folder, behind all folders and onto itself
			("Two", Some("One"), "Two true,- e,One true,- b,- d,a,c"),
			("One", None, "Two true,- e,One true,- b,- d,a,c"),
			("One", Some("One"), "One true,- b,- d,Two true,- e,a,c"),
			// not onto a repository, which shows no mark for it
			("Two", Some("d"), "One true,- b,- d,Two true,- e,a,c"),
			("One", Some("a"), "One true,- b,- d,Two true,- e,a,c"),
			("One", Some("d"), "One true,- b,- d,Two true,- e,a,c"),
		];
		for (name, onto, expected) in cases {
			assert_eq!(dropped(name, onto).join(","), expected, "{name} on {onto:?}");
		}
	}

	#[test]
	fn drop_onto_test_repository_that_left_the_list_meanwhile_changes_nothing() {
		let start = Repositories::grouped();
		let mut repositories = start.clone();
		let gone = Picked::Repository(Folder::of("/code/gone"));
		assert!(gone.drop_onto(None, &mut repositories).is_err());
		assert_eq!(repositories, start);
	}
}
