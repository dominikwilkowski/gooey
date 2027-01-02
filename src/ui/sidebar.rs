use {
	super::Gooey,
	crate::{
		git::Action,
		jj::Named,
		vcs::{Branch, Commit, Gone, Head, Immutable, References, Waiting},
	},
	gpui::{FontWeight, Hsla, IntoElement, ParentElement, Styled, div, prelude::*, px, rgb, white},
	gpui_component::{Icon, Sizable, h_flex},
	gpui_kit_assets::IconName,
	std::{
		ffi::{OsStr, OsString},
		os::unix::ffi::OsStrExt,
	},
};

impl Waiting {
	/// the arrows: up and away for what is to be pushed, down and here for what is to be pulled
	pub fn icon(self) -> IconName {
		match self {
			Self::ToPush => IconName::ArrowUpRight,
			Self::ToPull => IconName::ArrowDownLeft,
		}
	}
}

/// one thing that a sidebar row says at its right, all of it in the pill but for the default branch
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mark {
	/// this is what is checked out
	Head,
	/// so many commits wait to be pushed or to be pulled
	Commits(Waiting, usize),
	/// so many files have changes
	Files(usize),
	Stashes(usize),
	/// git waits here for me to go on, or the current change of jj has files in conflict
	Waits,
	/// a remote names this branch as its default, or the one that this branch of mine follows, which stands
	/// in a quiet word of its own
	Default,
	/// so many changes lead from a bookmark of jj to the current one, in quiet words of their own
	Behind(usize),
	/// jj refuses to change what this stands for, which the lock at the end of the row says
	Immutable(Immutable),
	/// a bookmark of jj that was moved here and elsewhere, with the warning sign at the end of the row
	InConflict,
	/// it was deleted here and is still on a remote, in quiet words of their own
	Gone,
}

impl Mark {
	/// nothing is counted for a branch that follows none or one that is gone, and a zero says nothing
	fn of(branch: &Branch, references: &References) -> Vec<Self> {
		let counts = branch.upstream.as_ref().and_then(|upstream| upstream.ahead_behind);
		let (ahead, behind) = counts.unwrap_or_default();
		let commits = [(Waiting::ToPush, ahead), (Waiting::ToPull, behind)]
			.into_iter()
			.filter(|(_, count)| *count > 0)
			.map(|(waiting, count)| Self::Commits(waiting, count));
		let head = branch.is_head.then_some(Self::Head);
		let followed = branch.upstream.as_ref().filter(|_| branch.follows.is_some());
		let default = followed.and_then(|followed| Self::default_at(&followed.name, references));
		let behind = (branch.behind > 0).then_some(Self::Behind(branch.behind));
		let of_jj = behind.into_iter().chain(branch.immutable.map(Self::Immutable));
		let of_jj = of_jj.chain(branch.also_at.as_ref().map(|_| Self::InConflict));
		head.into_iter().chain(commits).chain(default).chain(of_jj).collect()
	}

	/// the sign at the end of the row with what it means, where a conflict says more than a lock
	pub fn sign(marks: &[Self], trunk: Option<&str>) -> Option<(IconName, String)> {
		if marks.contains(&Self::InConflict) {
			return Some((IconName::TriangleAlert, String::from("Moved here and elsewhere, so it's in conflict")));
		}
		marks.iter().find_map(|mark| match mark {
			Self::Immutable(immutable) => Some((IconName::Lock, immutable.reason(trunk))),
			_ => None,
		})
	}

	/// how far a bookmark is behind, or that it is gone, in quiet words
	pub fn behind(marks: &[Self], color: Hsla) -> Option<impl IntoElement + use<>> {
		let behind = marks.iter().find_map(|mark| match mark {
			Self::Behind(count) => Some(format!("{count} behind")),
			Self::Gone => Some(String::from("deleted")),
			_ => None,
		});
		behind.map(|behind| div().flex_none().text_xs().text_color(color).child(behind))
	}

	fn default_at(theirs: &OsStr, references: &References) -> Option<Self> {
		let mut defaults = references.defaults.iter();
		defaults.any(|default| default == theirs).then_some(Self::Default)
	}

	/// the dark pill, where a thin line in the color around it stands between two marks
	pub fn pill(marks: &[Self], around: Hsla) -> Option<impl IntoElement + use<>> {
		let words = marks.iter().filter_map(|mark| match mark {
			Self::Head => Some((None, String::from("HEAD"))),
			Self::Commits(waiting, count) => Some((Some(waiting.icon()), count.to_string())),
			Self::Files(count) | Self::Stashes(count) => Some((None, count.to_string())),
			Self::Waits => Some((Some(IconName::TriangleAlert), String::new())),
			Self::Default | Self::Behind(_) | Self::Immutable(_) | Self::InConflict | Self::Gone => None,
		});
		let parts = words.enumerate().map(|(index, (icon, words))| {
			h_flex()
				.px_1p5()
				.when(index > 0, |part| part.border_l_1().border_color(around))
				.children(icon.map(|icon| Icon::new(icon).xsmall()))
				.child(words)
		});
		let parts = parts.collect::<Vec<_>>();
		(!parts.is_empty()).then(|| {
			h_flex()
				.flex_none()
				.rounded_full()
				.bg(rgb(Gooey::PILL))
				.text_xs()
				.font_weight(FontWeight::SEMIBOLD)
				.text_color(white())
				.children(parts)
		})
	}

	/// the quiet word at the end of the row of a default branch, which goes where the pill leaves no room for it
	pub fn label(marks: &[Self], color: Hsla) -> Option<impl IntoElement + use<>> {
		let height = px(18.);
		marks.contains(&Self::Default).then(|| {
			// what doesn't fit beside the empty part goes to a second line, which is cut off
			h_flex()
				.flex_wrap()
				.justify_end()
				.min_w_0()
				.h(height)
				.overflow_hidden()
				.flex_shrink(if marks.len() > 1 { 1000. } else { 0. })
				// the gap of the row goes with the word
				.ml(px(-6.))
				.child(div().w(px(0.)).h(height))
				.child(
					div()
						.debug_selector(|| String::from("default"))
						.h(height)
						.ml(px(6.))
						.px_1p5()
						.rounded_full()
						.border_1()
						// a part of the color of the word, because the lines of the theme are as gray as the sidebar
						// and as a picked row
						.border_color(color.opacity(0.4))
						.text_xs()
						.text_color(color)
						.child("default"),
				)
		})
	}
}

/// what a row of the branches or the remotes stands for
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BranchKind {
	/// a branch of mine, which can be checked out by its name
	Local(OsString),
	/// a branch on a remote
	Remote,
	/// a remote itself, above its branches
	Server(OsString),
	Tag(OsString),
	/// the commit that is checked out while no branch is
	Commit,
	/// a name that was deleted here with jj and is still on a remote
	Gone(Gone),
}

/// a branch, a tag or a remote as the sidebar lists it
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BranchRow {
	pub name: String,
	/// the name in full, or the hash of a commit, by which the history of the row is asked for
	pub reference: OsString,
	pub marks: Vec<Mark>,
	pub kind: BranchKind,
}

impl BranchRow {
	/// the branch that a double click or the menu checks out, and none where that would lead nowhere
	pub fn checks_out(&self) -> Option<Action> {
		match &self.kind {
			BranchKind::Local(branch) if !self.marks.contains(&Mark::Head) => Some(Action::Switch(branch.clone())),
			BranchKind::Tag(_) => Some(Action::CheckOut(self.reference.clone())),
			_ => None,
		}
	}

	/// my own branches, and above them the commit that is checked out while no branch is
	pub fn local(head: Option<&Head>, references: &References) -> Vec<Self> {
		let detached = head.and_then(|head| match head {
			Head::Detached { commit } => Some(Self {
				name: String::from(Commit::short(commit)),
				reference: OsString::from(commit),
				marks: vec![Mark::Head],
				kind: BranchKind::Commit,
			}),
			Head::Unborn { .. } | Head::Branch { .. } | Head::Change { .. } => None,
		});
		let branches = references.branches.iter().map(|branch| Self {
			name: branch.name.to_string_lossy().into_owned(),
			reference: References::full("refs/heads", &branch.name),
			marks: Mark::of(branch, references),
			kind: BranchKind::Local(branch.name.clone()),
		});
		detached.into_iter().chain(branches).chain(Self::gone(references, false)).collect()
	}

	/// the tags, and those that are only left on a remote
	pub fn tags(references: &References) -> Vec<Self> {
		let tags = references.tags.iter().map(|tag| Self::tag(&tag.name, tag.immutable));
		tags.chain(Self::gone(references, true)).collect()
	}

	/// the bookmarks or the tags that were deleted here with jj and are still on a remote
	fn gone(references: &References, are_tags: bool) -> impl Iterator<Item = Self> {
		let gone = references.gone.iter().filter(move |gone| matches!(gone.name, Named::Tag(_)) == are_tags);
		gone.map(|gone| Self {
			name: gone.name.name().to_string_lossy().into_owned(),
			reference: OsString::new(),
			marks: vec![Mark::Gone],
			kind: BranchKind::Gone(gone.clone()),
		})
	}

	/// the name of a remote branch as git has it, with its remote in front
	pub fn short(&self) -> Option<OsString> {
		let short = self.reference.as_bytes().strip_prefix(b"refs/remotes/")?;
		Some(OsStr::from_bytes(short).to_owned())
	}

	/// what a dialog gets for the row, where a tag says that it is one, because a branch can have its name
	pub fn revision(&self) -> String {
		match self.kind {
			BranchKind::Tag(_) => format!("tags/{}", self.name),
			_ => self.name.clone(),
		}
	}

	/// the name with the folders that the tree puts it in, where a tag has one more for all that stands before
	/// the first dot with a digit right before it, as `v1/v1.2.3` and `2026/2026.12`
	pub fn path(&self) -> String {
		let start = self.name.rfind('/').map_or(0, |slash| slash + 1);
		let (folders, last) = self.name.split_at(start);
		let mut starts = last.match_indices('.').map(|(dot, _)| &last[..dot]);
		let major = starts.find(|start| start.ends_with(|sign: char| sign.is_ascii_digit()));
		match (&self.kind, major) {
			(BranchKind::Tag(_), Some(major)) => format!("{folders}{major}/{last}"),
			_ => self.name.clone(),
		}
	}

	/// where the row stands in its tree: in each folder the folders come first, then what is loose there, both by
	/// letters whatever their case
	/// the commit that is checked out without a branch stands above all of it
	pub fn order(&self) -> Vec<(bool, String, String)> {
		if self.kind == BranchKind::Commit {
			return Vec::new();
		}
		let path = self.path();
		let parts = path.split('/');
		let mut order = parts.map(|part| (false, part.to_lowercase(), String::from(part))).collect::<Vec<_>>();
		if let Some((is_loose, ..)) = order.last_mut() {
			*is_loose = self.is_loose();
		}
		order
	}

	/// whether it is one of the many below a heading, where a remote stands for its branches also without any
	pub fn is_loose(&self) -> bool {
		!matches!(self.kind, BranchKind::Server(_) | BranchKind::Commit)
	}

	pub fn tag(name: &OsStr, immutable: Option<Immutable>) -> Self {
		Self {
			name: name.to_string_lossy().into_owned(),
			reference: References::full("refs/tags", name),
			marks: Vec::from_iter(immutable.map(Mark::Immutable)),
			kind: BranchKind::Tag(OsString::from(name)),
		}
	}

	/// a remote, which has no history of its own to ask for
	pub fn server(name: &OsStr) -> Self {
		Self {
			name: name.to_string_lossy().into_owned(),
			reference: OsString::new(),
			marks: Vec::new(),
			kind: BranchKind::Server(OsString::from(name)),
		}
	}

	/// the remote branches, and among them each remote that none of them belongs to, because nothing was fetched yet
	pub fn remote(references: &References) -> Vec<Self> {
		let branches = references.remote_branches.iter().map(|branch| Self {
			name: branch.name.to_string_lossy().into_owned(),
			reference: References::full("refs/remotes", &branch.name),
			marks: Mark::default_at(&branch.name, references)
				.into_iter()
				.chain(branch.immutable.map(Mark::Immutable))
				.collect(),
			kind: BranchKind::Remote,
		});
		let mut rows = branches.collect::<Vec<_>>();
		let has_branches = |remote: &Self| {
			let names = rows.iter().map(|row| row.name.strip_prefix(&remote.name));
			names.flatten().any(|rest| rest.starts_with('/'))
		};
		let mut empty = Vec::from_iter(references.remotes.iter().map(|name| Self::server(name)));
		empty.retain(|remote| !has_branches(remote));
		rows.append(&mut empty);
		rows
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{BranchKind, BranchRow, Mark},
		crate::{
			git::Action,
			sandbox::Sandbox,
			vcs::{Branch, Immutable, References, Waiting},
		},
		gpui_kit_assets::IconName,
		std::{
			ffi::{OsStr, OsString},
			path::Path,
		},
	};

	impl BranchRow {
		/// a row as text, with a line between two marks as the pill has it
		fn drawn(&self) -> String {
			let marks = self.marks.iter().map(|mark| match mark {
				Mark::Head => String::from("HEAD"),
				Mark::Commits(Waiting::ToPush, count) => format!("\u{2197}{count}"),
				Mark::Commits(Waiting::ToPull, count) => format!("\u{2199}{count}"),
				Mark::Files(count) | Mark::Stashes(count) => count.to_string(),
				Mark::Waits => String::from("!"),
				Mark::Default => String::from("default"),
				Mark::Behind(count) => format!("{count} behind"),
				Mark::Immutable(_) => String::from("lock"),
				Mark::InConflict => String::from("conflict"),
				Mark::Gone => String::from("deleted"),
			});
			format!("{} [{}]", self.name, marks.collect::<Vec<_>>().join("|"))
		}

		fn in_repository(sandbox: &Sandbox, folder: &Path) -> Vec<Self> {
			let repository = sandbox.open(folder);
			let references = smol::block_on(repository.references()).expect("references");
			let status = smol::block_on(repository.status()).expect("a status");
			Self::local(Some(&status.head), &references)
		}

		fn drawn_in(sandbox: &Sandbox, folder: &Path) -> Vec<String> {
			let rows = Self::in_repository(sandbox, folder);
			rows.iter().map(Self::drawn).collect()
		}
	}

	#[test]
	fn local_test_pills_say_what_is_checked_out_and_count_what_waits_and_never_a_zero() {
		let sandbox = Sandbox::new();
		let (folder, elsewhere) = sandbox.with_remote("pills");
		// even with the remote, and one that follows nothing
		sandbox.git(&folder, &["branch", "--no-track", "plain"]);
		assert_eq!(BranchRow::drawn_in(&sandbox, &folder), ["main [HEAD]", "plain []"]);
		sandbox.git(&folder, &["branch", "--track", "left", "origin/main"]);
		sandbox.commit(&folder, "mine", "1\n");
		sandbox.commit(&folder, "mine", "2\n");
		assert_eq!(BranchRow::drawn_in(&sandbox, &folder), ["left []", "main [HEAD|\u{2197}2]", "plain []"]);
		sandbox.pushed_from(&elsewhere, "theirs", "1\n");
		sandbox.git(&folder, &["fetch", "--quiet"]);
		// some versions of git ask for the default branch in a fetch by themselves
		sandbox.git(&folder, &["remote", "set-head", "origin", "main"]);
		assert_eq!(
			BranchRow::drawn_in(&sandbox, &folder),
			["left [\u{2199}1|default]", "main [HEAD|\u{2197}2|\u{2199}1|default]", "plain []"]
		);
		// the counts of a branch stay beside it when another one is checked out
		sandbox.git(&folder, &["checkout", "--quiet", "plain"]);
		assert_eq!(
			BranchRow::drawn_in(&sandbox, &folder),
			["left [\u{2199}1|default]", "main [\u{2197}2|\u{2199}1|default]", "plain [HEAD]"]
		);
		// and nothing can be counted against a branch that is gone
		sandbox.git(&folder, &["update-ref", "-d", "refs/remotes/origin/main"]);
		assert_eq!(BranchRow::drawn_in(&sandbox, &folder), ["left []", "main []", "plain [HEAD]"]);
	}

	#[test]
	fn default_at_test_the_branch_of_the_remote_and_every_one_of_mine_that_follows_it_say_so() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("default");
		let theirs = |folder: &Path| {
			let references = smol::block_on(sandbox.open(folder).references());
			let rows = BranchRow::remote(&references.expect("references"));
			rows.iter().map(BranchRow::drawn).collect::<Vec<_>>()
		};
		sandbox.git(&folder, &["push", "--quiet", "origin", "main:master"]);
		sandbox.git(&folder, &["branch", "--track", "mine", "origin/master"]);
		// of the same name as the default, and it follows nothing, or a branch of my own
		sandbox.git(&folder, &["branch", "--no-track", "master"]);
		sandbox.git(&folder, &["branch", "--track", "local", "master"]);
		assert_eq!(theirs(&folder), ["origin/main []", "origin/master []"]);
		sandbox.git(&folder, &["remote", "set-head", "origin", "master"]);
		assert_eq!(theirs(&folder), ["origin/main []", "origin/master [default]"]);
		assert_eq!(BranchRow::drawn_in(&sandbox, &folder), ["local []", "main [HEAD]", "master []", "mine [default]"]);
		sandbox.git(&folder, &["remote", "set-head", "origin", "main"]);
		assert_eq!(BranchRow::drawn_in(&sandbox, &folder), ["local []", "main [HEAD|default]", "master []", "mine []"]);
	}

	#[test]
	fn local_test_commit_without_a_branch_stands_above_the_branches_and_checks_nothing_out() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("detached");
		// nothing is listed before the first commit
		assert_eq!(BranchRow::in_repository(&sandbox, &folder), []);
		sandbox.commit(&folder, "file", "1\n");
		sandbox.git(&folder, &["branch", "a/first"]);
		sandbox.git(&folder, &["checkout", "--quiet", "--detach"]);
		let commit = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		let rows = BranchRow::in_repository(&sandbox, &folder);
		assert_eq!(
			rows.iter().map(BranchRow::drawn).collect::<Vec<_>>(),
			[format!("{} [HEAD]", &commit[..8]), String::from("a/first []"), String::from("main []")]
		);
		let kinds = rows.iter().map(|row| row.kind.clone());
		assert_eq!(
			kinds.collect::<Vec<_>>(),
			[BranchKind::Commit, BranchKind::Local(OsString::from("a/first")), BranchKind::Local(OsString::from("main"))]
		);
		let checks_out = rows.iter().map(|row| match row.checks_out() {
			Some(Action::Switch(branch)) => Some(branch),
			None => None,
			other => panic!("{other:?}"),
		});
		assert_eq!(checks_out.collect::<Vec<_>>(), [None, Some(OsString::from("a/first")), Some(OsString::from("main"))]);
	}

	#[test]
	fn remote_test_only_a_remote_that_no_branch_belongs_to_has_a_row_of_its_own() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("remotes");
		// neither takes the branch of the one whose name starts like its own
		for remote in ["orig", "origin-2", "a/b"] {
			sandbox.git(&folder, &["remote", "add", remote, "nowhere"]);
		}
		let references = smol::block_on(sandbox.open(&folder).references()).expect("references");
		let mut rows = BranchRow::remote(&references);
		rows.sort_by(|one, other| one.name.cmp(&other.name));
		let rows = rows.iter().map(|row| (&row.name[..], &row.kind));
		let server = |name: &str| BranchKind::Server(OsString::from(name));
		assert_eq!(
			rows.collect::<Vec<_>>(),
			[
				("a/b", &server("a/b")),
				("orig", &server("orig")),
				("origin-2", &server("origin-2")),
				("origin/main", &BranchKind::Remote),
			]
		);
	}

	#[test]
	fn checks_out_test_nothing_for_a_remote_branch_and_for_the_branch_that_is_checked_out() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("double click");
		sandbox.git(&folder, &["branch", "topic"]);
		let references = smol::block_on(sandbox.open(&folder).references()).expect("references");
		let remote = BranchRow::remote(&references);
		assert_eq!(remote.len(), 1);
		assert!(remote[0].checks_out().is_none());
		let local = BranchRow::in_repository(&sandbox, &folder);
		assert_eq!(local[0].name, "main");
		assert!(local[0].checks_out().is_none());
		assert!(matches!(
			local[1].checks_out(),
			Some(Action::Switch(branch)) if branch == "topic"
		));
	}

	#[test]
	fn path_test_only_a_version_among_the_tags_gets_a_folder_however_many_numbers_it_has() {
		let path = |name: &str| BranchRow::tag(OsStr::new(name), None).path();
		for (name, expected) in [
			("v1.2.3", "v1/v1.2.3"),
			("v10.0", "v10/v10.0"),
			("v1.0-rc.1", "v1/v1.0-rc.1"),
			("app/v1.5", "app/v1/v1.5"),
			("v1.0/linux", "v1.0/linux"),
			("v1", "v1"),
			("v.1", "v.1"),
			("vim.1", "vim.1"),
			("v1a.2", "v1a.2"),
			("v\u{661}.2", "v\u{661}.2"),
			("1", "1"),
			("1.2", "1/1.2"),
			("1.2.3", "1/1.2.3"),
			("1.2.3.4", "1/1.2.3.4"),
			("v1.2.3.4.5", "v1/v1.2.3.4.5"),
			("1.2.3.4.5.6", "1/1.2.3.4.5.6"),
			("2026.12", "2026/2026.12"),
			("V1.2", "V1/V1.2"),
			("release-2.0", "release-2/release-2.0"),
			("release-2.0-rc.1", "release-2/release-2.0-rc.1"),
			("app@3.1.0+build.7", "app@3/app@3.1.0+build.7"),
			// the dot of a name in front is none of the version
			("node.js-v18.2", "node.js-v18/node.js-v18.2"),
			("release.2.0", "release.2/release.2.0"),
			("nightly", "nightly"),
			("logo.svg", "logo.svg"),
			("x-rc.1", "x-rc.1"),
			// the folder is the slash's, and only what stands behind the last one is looked at
			("release-1.2/linux", "release-1.2/linux"),
			("1.2/3.4", "1.2/3/3.4"),
			("caf\u{e9}/v2.", "caf\u{e9}/v2/v2."),
		] {
			assert_eq!(path(name), expected, "{name}");
		}
		// a branch of that name stands where its slashes put it
		let branch =
			BranchRow { kind: BranchKind::Local(OsString::from("v1.2")), ..BranchRow::tag(OsStr::new("v1.2"), None) };
		assert_eq!(branch.path(), "v1.2");
	}

	#[test]
	fn local_test_bookmark_says_how_far_behind_it_is_and_a_conflict_wins_over_the_lock() {
		let bookmark = |behind, immutable, also_at| Branch {
			name: "mine".into(),
			commit: String::new(),
			upstream: None,
			follows: None,
			is_head: false,
			immutable,
			also_at,
			behind,
			is_below: false,
		};
		for (bookmark, drawn, sign) in [
			(bookmark(0, None, None), "mine []", None),
			(bookmark(2, None, None), "mine [2 behind]", None),
			(
				bookmark(0, Some(Immutable::InTrunk), None),
				"mine [lock]",
				Some((IconName::Lock, "Already in main, so it's immutable")),
			),
			(
				bookmark(0, Some(Immutable::Theirs), None),
				"mine [lock]",
				Some((IconName::Lock, "Someone else's, so it's immutable")),
			),
			(
				bookmark(0, Some(Immutable::BySettings), None),
				"mine [lock]",
				Some((IconName::Lock, "Immutable by your jj settings")),
			),
			(
				bookmark(1, Some(Immutable::InTrunk), Some(Vec::new())),
				"mine [1 behind|lock|conflict]",
				Some((IconName::TriangleAlert, "Moved here and elsewhere, so it's in conflict")),
			),
		] {
			let references = References { branches: vec![bookmark], ..References::default() };
			let rows = BranchRow::local(None, &references);
			assert_eq!(rows.iter().map(BranchRow::drawn).collect::<Vec<_>>(), [drawn]);
			let found = Mark::sign(&rows[0].marks, Some("main"));
			assert_eq!(found.as_ref().map(|(sign, words)| (*sign, words.as_str())), sign, "{drawn}");
		}
		assert_eq!(BranchRow::tag(OsStr::new("v1"), Some(Immutable::BySettings)).drawn(), "v1 [lock]");
	}
}
