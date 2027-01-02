use {
	super::question::{Field, Question},
	crate::{
		git::Remote,
		jj::{self, Named, Naming, Remoting, Target},
	},
	std::ffi::{OsStr, OsString},
};

/// the questions about the bookmarks, the tags and the remotes of jj
impl Question {
	/// asks what a new bookmark or tag is called, where `place` names the change that it stands at
	pub fn create_name(name: Named, target: Target, place: &str) -> Self {
		let (title, confirm) = match name {
			Named::Bookmark(_) => ("Create New Bookmark", "Create Bookmark"),
			Named::Tag(_) => ("Create New Tag", "Create Tag"),
		};
		Self {
			fields: vec![(Field::Name, String::new())],
			..Self::plain(
				title,
				format!("Creates a {} at {place}.", name.kind()),
				confirm,
				jj::Action::Name(Naming::Create { name, target }),
			)
		}
	}

	/// asks before a bookmark goes where its own changes are not, which `place` names
	pub fn move_bookmark(name: &OsStr, to: Target, place: &str) -> Self {
		Self::plain(
			"Move Bookmark Backwards or Sideways?",
			format!(
				"\u{201c}{}\u{201d} isn't below {place}. Once it's moved, it no longer leads to the changes it's at now. Undo takes it back.",
				name.display()
			),
			"Move Bookmark",
			jj::Action::Name(Naming::Move { name: name.to_owned(), to, anyway: true }),
		)
	}

	pub fn rename_bookmark(name: &OsStr, is_on_a_remote: bool) -> Self {
		let there = match is_on_a_remote {
			true => " It keeps the old name on the remote until you push the deletion.",
			false => "",
		};
		Self {
			fields: vec![(Field::Name, name.to_string_lossy().into_owned())],
			..Self::plain(
				"Rename Bookmark",
				format!("Renames the bookmark \u{201c}{}\u{201d}.{there}", name.display()),
				"Rename",
				jj::Action::Name(Naming::Rename { from: name.to_owned(), to: name.to_owned() }),
			)
		}
	}

	/// asks before a name goes here, where a box has these remotes lose it too
	pub fn delete_name(name: Named, remotes: Vec<OsString>) -> Self {
		let (title, confirm) = match name {
			Named::Bookmark(_) => ("Delete Bookmark", "Delete Bookmark"),
			Named::Tag(_) => ("Delete Tag", "Delete Tag"),
		};
		let (here, stays) = match name {
			Named::Bookmark(_) => ("", "Its changes stay."),
			Named::Tag(_) => (" in this repository only", "The change it's on stays."),
		};
		let there = remotes.iter().map(|remote| format!("\u{201c}{}\u{201d}", remote.display())).collect::<Vec<_>>();
		let there = match (&name, &there[..]) {
			(Named::Bookmark(_), []) => String::new(),
			// one that came with git instead of jj can be on a remote without jj knowing of it
			(Named::Tag(_), []) => String::from(" If you pushed the tag before, the remote still has it."),
			(_, [one]) => format!(" {one} keeps the {} until you push the deletion.", name.kind()),
			(_, several) => format!(" {} keep the {} until you push the deletion.", several.join(" and "), name.kind()),
		};
		let here = if remotes.is_empty() { here } else { " in this repository" };
		let text = format!("Deletes the {} \u{201c}{}\u{201d}{here}. {stays}{there}", name.kind(), name.name().display());
		Self::plain(title, text, confirm, jj::Action::Name(Naming::Delete { name, remotes }))
	}

	/// warns before a bookmark goes from its remote, and from here where it is here as well
	pub fn delete_remote_bookmark(name: &OsStr, remote: &OsStr, is_here: bool) -> Self {
		let here = if is_here { " It's deleted here too." } else { "" };
		Self {
			is_final: true,
			..Self::plain(
				"Delete Bookmark on the Remote?",
				format!(
					"\u{201c}{}\u{201d} will be deleted from the remote \u{201c}{}\u{201d}, for everyone who uses it.{here}",
					name.display(),
					remote.display()
				),
				"Delete Remote Bookmark",
				jj::Action::Name(Naming::Delete { name: Named::Bookmark(name.to_owned()), remotes: vec![remote.to_owned()] }),
			)
		}
	}

	/// asks which remote a tag goes to, where a bookmark has a view of its own that shows what it brings
	pub fn push_tag_jj(name: &OsStr, remote: &OsStr) -> Self {
		let name = Named::Tag(name.to_owned());
		Self {
			fields: vec![(Field::Remote, remote.to_string_lossy().into_owned())],
			..Self::plain(
				"Push Tag",
				format!(
					"Pushes the tag \u{201c}{}\u{201d} to the remote you pick. If the remote has it at another commit, it's moved there too.",
					name.name().display()
				),
				"Push Tag",
				jj::Action::Name(Naming::Push { name, remote: remote.to_owned(), deletes: false }),
			)
		}
	}

	pub fn add_remote_jj() -> Self {
		let nothing = OsString::new;
		Self {
			action: jj::Action::Remote(Remoting::Add { name: nothing(), address: nothing() }).into(),
			..Self::add_remote()
		}
	}

	/// the same as in git, where nothing of an address that stays is given to jj
	pub fn edit_remote_jj(remote: Remote) -> Self {
		let edit = Remoting::Edit { name: remote.name.clone(), fetch: None, push: None };
		Self {
			action: jj::Action::Remote(edit).into(),
			..Self::edit_remote(remote, " jj can't take the push URL away again, only change it.")
		}
	}

	pub fn rename_remote_jj(name: &OsStr) -> Self {
		let rename = Remoting::Rename { from: name.to_owned(), to: name.to_owned() };
		Self {
			fields: vec![(Field::Name, name.to_string_lossy().into_owned())],
			..Self::plain(
				"Rename Remote",
				"Renames the remote. Its bookmarks here get the new name too. Undo doesn't bring the old name back, but you can rename it again.",
				"Rename",
				jj::Action::Remote(rename),
			)
		}
	}

	pub fn remove_remote_jj(name: &OsStr) -> Self {
		Self {
			is_final: true,
			..Self::plain(
				"Remove Remote",
				format!(
					"Removes the remote \u{201c}{}\u{201d} and its bookmarks from this repository. Nothing changes on the remote itself. Undo doesn't bring its URL back.",
					name.display()
				),
				"Remove Remote",
				jj::Action::Remote(Remoting::Remove(name.to_owned())),
			)
		}
	}

	/// what a yes to one of the questions about names starts, and nothing while a name is missing or is the old one
	pub(super) fn with_names(&self, naming: &Naming, texts: &[&str], pushes_deletion: bool) -> Option<Naming> {
		let typed = || self.written(Field::Name, texts).filter(|name| !name.is_empty()).map(OsString::from);
		Some(match naming {
			Naming::Create { name, target } => {
				let name = match name {
					Named::Bookmark(_) => Named::Bookmark(typed()?),
					Named::Tag(_) => Named::Tag(typed()?),
				};
				Naming::Create { name, target: target.clone() }
			}
			Naming::Rename { from, .. } => Naming::Rename { from: from.clone(), to: typed().filter(|to| to != from)? },
			Naming::Delete { name, .. } if !pushes_deletion => Naming::Delete { name: name.clone(), remotes: Vec::new() },
			Naming::Push { name, deletes, .. } => {
				let remote = OsString::from(self.references.remote(self.written(Field::Remote, texts)?)?);
				Naming::Push { name: name.clone(), remote, deletes: *deletes }
			}
			naming => naming.clone(),
		})
	}

	/// the same for the questions about remotes
	pub(super) fn with_remotes(&self, remoting: &Remoting, texts: &[&str]) -> Option<Remoting> {
		let typed = |field| self.written(field, texts).filter(|text| !text.is_empty()).map(OsString::from);
		Some(match remoting {
			Remoting::Add { .. } => Remoting::Add { name: typed(Field::Name)?, address: typed(Field::Address)? },
			Remoting::Edit { name, .. } => {
				let shown = |field| self.fields.iter().find(|(asked, _)| *asked == field).map(|(_, shown)| shown);
				// jj takes no address away, so a field that is emptied is none that it can do something with
				let changed = |field| match typed(field) {
					None if shown(field).is_some_and(|shown| !shown.is_empty()) => None,
					address => Some(address.filter(|address| shown(field).is_some_and(|shown| **address != **shown))),
				};
				let (fetch, push) = (changed(Field::Address)?, changed(Field::PushAddress)?);
				if fetch.is_none() && push.is_none() {
					return None;
				}
				Remoting::Edit { name: name.clone(), fetch, push }
			}
			Remoting::Rename { from, .. } => {
				Remoting::Rename { from: from.clone(), to: typed(Field::Name).filter(|to| to != from)? }
			}
			Remoting::Remove(name) => Remoting::Remove(name.clone()),
		})
	}
}

#[cfg(test)]
mod tests {
	use {
		super::*,
		crate::{sandbox::Sandbox, vcs::Action},
	};

	impl Naming {
		fn asked(self) -> Option<Action> {
			Some(jj::Action::Name(self).into())
		}
	}

	#[test]
	fn with_names_test_nothing_is_chosen_without_a_new_name() {
		let create = Question::create_name(Named::Tag(OsString::new()), Target::Latest, "your latest change");
		assert_eq!(create.chosen(&[], &[""]), None);
		let made = Naming::Create { name: Named::Tag(OsString::from("v1")), target: Target::Latest };
		assert_eq!(create.chosen(&[], &["v1"]), made.asked());
		let rename = Question::rename_bookmark(OsStr::new("old"), true);
		assert_eq!((rename.chosen(&[], &["old"]), rename.chosen(&[], &[""])), (None, None));
		let renamed = Naming::Rename { from: OsString::from("old"), to: OsString::from("new") };
		assert_eq!(rename.chosen(&[], &["new"]), renamed.asked());
	}

	#[test]
	fn with_names_test_remotes_lose_a_name_only_with_the_box_ticked_or_where_that_was_the_question() {
		let (name, remotes) = (Named::Bookmark(OsString::from("topic")), vec![OsString::from("origin")]);
		let deleted = |remotes: &[OsString]| Naming::Delete { name: name.clone(), remotes: remotes.to_vec() }.asked();
		let both = Question::delete_name(name.clone(), remotes.clone());
		assert_eq!(both.chosen(&[], &[]), deleted(&[]));
		assert_eq!(both.chosen(&[true], &[]), deleted(&remotes));
		let here = Question::delete_name(name.clone(), Vec::new());
		assert!(here.tick_boxes(&[]).is_empty());
		let text = |name: Named, remotes: &[&str]| {
			String::from(&*Question::delete_name(name, remotes.iter().map(OsString::from).collect()).text)
		};
		let tag = || Named::Tag(OsString::from("v1"));
		assert_eq!(
			text(tag(), &[]),
			"Deletes the tag \u{201c}v1\u{201d} in this repository only. The change it's on stays. If you pushed the tag before, the remote still has it."
		);
		assert_eq!(
			text(tag(), &["origin", "fork"]),
			"Deletes the tag \u{201c}v1\u{201d} in this repository. The change it's on stays. \u{201c}origin\u{201d} and \u{201c}fork\u{201d} keep the tag until you push the deletion."
		);
		assert_eq!(text(name.clone(), &[]), "Deletes the bookmark \u{201c}topic\u{201d}. Its changes stay.");
		assert_eq!(here.chosen(&[], &[]), deleted(&[]));
		let there = Question::delete_remote_bookmark(OsStr::new("topic"), OsStr::new("origin"), true);
		assert!(there.tick_boxes(&[]).is_empty());
		assert_eq!(there.chosen(&[], &[]), deleted(&remotes));
	}

	#[test]
	fn with_remotes_test_only_an_address_that_changed_is_given_to_jj() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.jj_clone();
		let references = sandbox.jj_references(&folder);
		let remote =
			Remote { name: OsString::from("origin"), fetch: vec![String::from("a")], push: vec![String::from("p")] };
		let question = Question::edit_remote_jj(remote).among(references);
		let edit = |fetch: Option<&str>, push: Option<&str>| {
			let [fetch, push] = [fetch, push].map(|address| address.map(OsString::from));
			Some(Action::from(jj::Action::Remote(Remoting::Edit { name: OsString::from("origin"), fetch, push })))
		};
		assert_eq!(question.chosen(&[], &["a", "p"]), None);
		assert_eq!(question.chosen(&[], &["b", "p"]), edit(Some("b"), None));
		assert_eq!(question.chosen(&[], &["a", "c"]), edit(None, Some("c")));
		// jj takes none away
		assert_eq!((question.chosen(&[], &["", "c"]), question.chosen(&[], &["b", ""])), (None, None));
	}
}
