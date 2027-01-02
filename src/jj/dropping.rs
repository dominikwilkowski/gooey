use {
	super::{Moved, Repository, Target},
	crate::{
		command::{Effect, Invocation},
		vcs::{Failure, Unreadable},
	},
	std::path::Path,
};

/// a change or a bookmark as it was shown when it was dragged or dropped on
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Place {
	pub target: Target,
	/// the commit that it stood at then
	pub commit: String,
}

/// what a drop is meant to do
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Way {
	/// a change goes along with everything on top of it, and a bookmark with its whole branch
	Rebase,
	Merge,
	/// only the bookmark goes there
	Move,
}

/// something that was dragged onto something else
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Dropped {
	pub way: Way,
	pub held: Place,
	pub onto: Place,
}

/// what would come of a drop
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Landing {
	Fits {
		/// how many more changes move than the one that is meant
		along: usize,
		/// whether jj refuses to move some of them by itself
		is_immutable: bool,
	},
	/// the bookmark would leave changes behind that it leads to now
	Sideways,
	/// it would go onto itself or onto something that moves with it
	OnTop,
	/// everything is the way it would be already
	Nothing,
}

/// one commit that a drop has to do with
struct Touched {
	/// whether it is in each of the sets that were asked about
	is_in: Vec<bool>,
	is_immutable: bool,
	/// whether it was replaced or abandoned, so that only its hash still leads to it
	is_hidden: bool,
	change: Vec<u8>,
}

impl Dropped {
	/// what a rebase is about
	pub fn moved(&self) -> Moved {
		match &self.held.target {
			bookmark @ Target::Bookmark(_) => Moved::Branch(bookmark.clone()),
			change => Moved::Source(change.clone()),
		}
	}

	/// the commits that would move, those that would be merged for nothing, or those that a bookmark leaves behind, and
	/// among them the ones that wouldn't stay where they are
	fn touches(&self) -> [String; 2] {
		let (held, onto) = (self.held.target.every(), self.onto.target.every());
		match self.way {
			Way::Rebase => {
				let moved = match self.moved() {
					Moved::Branch(_) => format!("({onto}..{held})::"),
					Moved::Source(_) | Moved::Immutable(_) => format!("{held}::"),
				};
				let stray = format!("roots({moved}) ~ ({onto}+ ~ merges())");
				[moved, stray]
			}
			Way::Merge => {
				let (held, onto) =
					(Repository::merged(&self.held.target.every()), Repository::merged(&self.onto.target.every()));
				[format!("({held} & ::{onto}) | ({onto} & ::{held})"), String::from("none()")]
			}
			Way::Move => [format!("{held} ~ ::{onto}"), String::from("none()")],
		}
	}
}

impl Repository {
	/// what would come of a drop right now, where nothing but the names of both sides is taken for granted
	pub async fn landing(&self, dropped: &Dropped) -> Result<Landing, Failure> {
		let Dropped { way, held, onto } = dropped;
		let shown = |place: &Place| format!("commit_id({})", place.commit);
		let [moved, stray] = dropped.touches();
		let sets = [held.target.every(), onto.target.every(), shown(held), shown(onto), moved, stray];
		let touched = self.touched(&sets).await?;
		let within = |set: usize| touched.iter().filter(move |commit| commit.is_in[set]);
		for (place, now, before) in [(held, 0, 2), (onto, 1, 3)] {
			// a bookmark in conflict can still be moved, which ends the conflict
			let can_be_torn = *way == Way::Move && now == 0;
			let is_shown = |commit: &Touched| !commit.is_hidden && within(before).any(|shown| shown.change == commit.change);
			let count = within(now).count();
			if !within(now).any(is_shown) || (count > 1 && !can_be_torn) {
				return Err(match place.target {
					Target::Change(_) | Target::Commit(_) => Failure::RewrittenSince,
					_ if count == 0 => Failure::NameGone,
					_ => Failure::MovedSince,
				});
			}
		}
		Ok(match way {
			Way::Rebase if within(4).any(|commit| commit.is_in[1]) => Landing::OnTop,
			Way::Rebase if within(5).next().is_none() => Landing::Nothing,
			Way::Rebase => Landing::Fits {
				along: within(4).count().saturating_sub(1),
				is_immutable: within(4).any(|commit| commit.is_immutable),
			},
			Way::Merge if within(4).next().is_some() => Landing::Nothing,
			Way::Move if within(0).all(|commit| commit.is_in[1]) => Landing::Nothing,
			Way::Move if within(4).next().is_some() => Landing::Sideways,
			Way::Merge | Way::Move => Landing::Fits { along: 0, is_immutable: false },
		})
	}

	/// every commit of some sets with the ones that it is in
	async fn touched(&self, sets: &[String]) -> Result<Vec<Touched>, Failure> {
		let is_in = sets.iter().map(|set| format!("self.contained_in({})", Invocation::quoted(set)));
		let flags = is_in.chain(["self.immutable()", "self.hidden()"].map(String::from));
		let flags = flags.map(|flag| format!("if({flag}, \"+\", \"-\")")).collect::<Vec<_>>();
		let template = format!("{} ++ \"\\0\" ++ change_id ++ \"\\0\"", flags.join(" ++ "));
		let every = sets.iter().map(|set| format!("({set})")).collect::<Vec<_>>().join(" | ");
		let log = |folder: &Path| {
			let log = Invocation::jj(Effect::Reads, folder, &["log", "--no-graph"]);
			log.option("--revisions", every).option("--template", template)
		};
		let listed = self.ask(log).await?;
		let touched = Self::fields(&listed, 2).map(|fields| {
			let [flags, change] = fields[..] else {
				return None;
			};
			let flags = flags.iter().map(|flag| *flag == b'+').collect::<Vec<_>>();
			let (is_in, &[is_immutable, is_hidden]) = flags.split_at_checked(sets.len())? else {
				return None;
			};
			Some(Touched { is_in: is_in.to_vec(), is_immutable, is_hidden, change: change.to_vec() })
		});
		touched.collect::<Option<_>>().ok_or(Failure::Unreadable(Unreadable::Log))
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{Dropped, Landing, Place, Way},
		crate::{
			jj::{Action, Moved, Naming, Target},
			sandbox::Sandbox,
			vcs::Failure,
		},
		std::{
			ffi::OsString,
			path::{Path, PathBuf},
		},
	};

	impl Landing {
		const HERE: Self = Self::with(0);

		const fn with(along: usize) -> Self {
			Self::Fits { along, is_immutable: false }
		}
	}

	impl Sandbox {
		fn jj_lands(&self, folder: &Path, way: Way, held: &Place, onto: &Place) -> Result<Landing, Failure> {
			let dropped = Dropped { way, held: held.clone(), onto: onto.clone() };
			smol::block_on(self.open_jj(folder).landing(&dropped))
		}

		fn jj_place(&self, folder: &Path, revset: &str) -> Place {
			Place { target: Target::Change(self.jj_change(folder, revset)), commit: self.jj_id(folder, revset) }
		}

		fn jj_named(&self, folder: &Path, name: &str) -> Place {
			Place { target: Target::Bookmark(OsString::from(name)), commit: self.jj_id(folder, name) }
		}

		/// two lines, each of which ends in a bookmark
		fn jj_named_lines(&self) -> PathBuf {
			let (folder, _) = self.jj_two_lines("named");
			self.jj(&folder, &["bookmark", "create", "first", "--revision=subject(one)"]);
			self.jj(&folder, &["bookmark", "create", "second", "--revision=subject(three)"]);
			folder
		}
	}

	#[test]
	fn landing_test_change_goes_anywhere_but_where_it_is_or_on_top_of_itself() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.jj_two_lines("lands");
		let place = |revset: &str| sandbox.jj_place(&folder, revset);
		let [base, one, two, three] = ["base", "one", "two", "three"].map(|name| place(&format!("subject({name})")));
		let root = place("root()");
		let current = place("@");
		for (way, held, onto, landing) in [
			(Way::Rebase, &two, &one, Landing::with(1)),
			(Way::Rebase, &three, &one, Landing::HERE),
			(Way::Rebase, &three, &root, Landing::HERE),
			(Way::Rebase, &three, &base, Landing::HERE),
			(Way::Rebase, &two, &two, Landing::OnTop),
			(Way::Rebase, &two, &three, Landing::OnTop),
			(Way::Rebase, &root, &three, Landing::OnTop),
			(Way::Rebase, &two, &base, Landing::Nothing),
			(Way::Rebase, &one, &base, Landing::Nothing),
			(Way::Merge, &one, &three, Landing::HERE),
			(Way::Merge, &current, &three, Landing::HERE),
			(Way::Merge, &two, &three, Landing::Nothing),
			(Way::Merge, &three, &two, Landing::Nothing),
			(Way::Merge, &three, &root, Landing::Nothing),
			// the empty current change is none of its own
			(Way::Merge, &current, &one, Landing::Nothing),
		] {
			assert_eq!(sandbox.jj_lands(&folder, way, held, onto), Ok(landing), "{way:?} {held:?} {onto:?}");
		}
		sandbox.jj(&folder, &["tag", "set", "v1", "--revision=subject(three)"]);
		let immutable = Landing::Fits { along: 1, is_immutable: true };
		assert_eq!(sandbox.jj_lands(&folder, Way::Rebase, &two, &one), Ok(immutable));
		assert_eq!(sandbox.jj_lands(&folder, Way::Rebase, &one, &three), Ok(Landing::with(1)));
	}

	#[test]
	fn landing_test_change_that_was_written_anew_is_still_meant_and_one_that_is_gone_or_doubled_is_not() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.jj_two_lines("since");
		let place = |revset: &str| sandbox.jj_place(&folder, revset);
		let (one, three) = (place("subject(one)"), place("subject(three)"));
		let old = Place { target: Target::Commit(three.commit.clone()), ..three.clone() };
		assert_eq!(sandbox.jj_lands(&folder, Way::Rebase, &old, &one), Ok(Landing::HERE));
		sandbox.jj(&folder, &["describe", "subject(three)", "--message=three again"]);
		assert_eq!(sandbox.jj_lands(&folder, Way::Rebase, &three, &one), Ok(Landing::HERE));
		// this very version is hidden now
		assert_eq!(sandbox.jj_lands(&folder, Way::Rebase, &old, &one), Err(Failure::RewrittenSince));
		assert_eq!(sandbox.jj_lands(&folder, Way::Merge, &one, &old), Err(Failure::RewrittenSince));
		sandbox.jj(&folder, &["abandon", "subject(exact:\"three again\")"]);
		for (held, onto) in [(&three, &one), (&one, &three)] {
			assert_eq!(sandbox.jj_lands(&folder, Way::Rebase, held, onto), Err(Failure::RewrittenSince));
		}
		let current = place("@");
		sandbox.jj_divergent(&folder);
		assert_eq!(sandbox.jj_lands(&folder, Way::Rebase, &current, &one), Err(Failure::RewrittenSince));
		let commit = sandbox.jj_id(&folder, "subject(here)");
		let version = Place { target: Target::Commit(commit.clone()), commit };
		let base = place("subject(base)");
		assert_eq!(sandbox.jj_lands(&folder, Way::Rebase, &version, &base), Ok(Landing::HERE));
	}

	#[test]
	fn landing_test_bookmark_brings_its_branch_and_is_only_moved_from_where_it_was_seen() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_named_lines();
		let place = |revset: &str| sandbox.jj_place(&folder, revset);
		let [first, second] = ["first", "second"].map(|name| sandbox.jj_named(&folder, name));
		let [base, one, two, three] = ["base", "one", "two", "three"].map(|name| place(&format!("subject({name})")));
		let lands = |way, held: &Place, onto: &Place| sandbox.jj_lands(&folder, way, held, onto);
		assert_eq!(lands(Way::Rebase, &second, &first), Ok(Landing::with(1)));
		assert_eq!(lands(Way::Rebase, &second, &base), Ok(Landing::Nothing));
		assert_eq!(lands(Way::Merge, &second, &first), Ok(Landing::HERE));
		assert_eq!(lands(Way::Move, &second, &three), Ok(Landing::Nothing));
		assert_eq!(lands(Way::Move, &second, &two), Ok(Landing::Sideways));
		assert_eq!(lands(Way::Move, &second, &one), Ok(Landing::Sideways));
		let current = place("@");
		assert_eq!(lands(Way::Move, &first, &current), Ok(Landing::HERE));
		sandbox.jj(&folder, &["bookmark", "set", "second", "--revision=subject(one)", "--allow-backwards"]);
		for way in [Way::Rebase, Way::Merge, Way::Move] {
			assert_eq!(lands(way, &second, &two), Err(Failure::MovedSince), "{way:?}");
		}
		// at two places at once it can go to one of them or to another one, and nothing else
		sandbox
			.jj(&folder, &["bookmark", "set", "second", "--revision=subject(two)", "--allow-backwards", "--at-operation=@-"]);
		let torn = Place { commit: one.commit.clone(), ..second.clone() };
		assert!(matches!(lands(Way::Move, &torn, &one), Ok(Landing::Sideways)));
		assert_eq!(lands(Way::Rebase, &torn, &three), Err(Failure::MovedSince));
		assert_eq!(lands(Way::Merge, &three, &torn), Err(Failure::MovedSince));
		// also by a menu, which would take all of its places otherwise
		let (states, other) = (sandbox.jj_states(&folder), second.target.clone());
		assert!(sandbox.jj_apply(&folder, Action::Merge { onto: Target::Latest, other }).is_err());
		assert_eq!(sandbox.jj_states(&folder), states);
		sandbox.jj(&folder, &["bookmark", "delete", "first"]);
		assert_eq!(lands(Way::Rebase, &first, &three), Err(Failure::NameGone));
		assert_eq!(lands(Way::Rebase, &three, &first), Err(Failure::NameGone));
	}

	#[test]
	fn apply_test_drop_goes_to_the_named_change_and_comes_back_in_one_step() {
		let sandbox = Sandbox::new();
		let folder = sandbox.jj_named_lines();
		let id = |revset: &str| sandbox.jj_id(&folder, revset);
		let [one, two, three] =
			["one", "two", "three"].map(|name| sandbox.jj_place(&folder, &format!("subject({name})")).target);
		let before = id("all() & subject(three)");
		// two other lines meet, and the current change is none of them
		let base = Target::Change(sandbox.jj_change(&folder, "subject(base)"));
		sandbox.jj_apply(&folder, Action::New(base)).expect("a change");
		let merge = Action::Merge { onto: one.clone(), other: three.clone() };
		sandbox.jj_apply(&folder, merge).expect("merged").back();
		assert_eq!(sandbox.jj_parents(&folder, "@"), [id("subject(one)"), id("subject(three)")]);
		sandbox.jj(&folder, &["undo"]);
		let to =
			|to: &Target, anyway| Action::Name(Naming::Move { name: OsString::from("second"), to: to.clone(), anyway });
		assert_eq!(sandbox.jj_apply(&folder, to(&two, false)), Err(Failure::MovedSince));
		sandbox.jj_apply(&folder, to(&two, true)).expect("moved").back();
		assert_eq!(id("second"), id("subject(two)"));
		sandbox.jj_apply(&folder, to(&three, false)).expect("moved").back();
		assert_eq!(id("second"), before);
		sandbox.jj(&folder, &["tag", "set", "v1", "--revision=subject(three)"]);
		let states = sandbox.jj_states(&folder);
		let plain = Action::Rebase { moved: Moved::Source(two.clone()), onto: one.clone() };
		assert!(sandbox.jj_apply(&folder, plain).is_err());
		assert_eq!(id("second"), before);
		let forced = Action::Rebase { moved: Moved::Immutable(two), onto: one };
		sandbox.jj_apply(&folder, forced).expect("rebased").back();
		assert_eq!(sandbox.jj_states(&folder), states + 1);
		assert_eq!(sandbox.jj_parents(&folder, "second-"), [id("subject(one)")]);
		assert_ne!(id("second"), before);
		// the tag stays on the old version
		assert_eq!(id("v1"), before);
	}
}
