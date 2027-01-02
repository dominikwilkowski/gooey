use {
	super::{Field, Immutable, Upstream},
	crate::{command::Redacted, jj::Named},
	std::{
		ffi::{OsStr, OsString},
		fmt::{self, Display, Formatter},
		os::unix::ffi::{OsStrExt, OsStringExt},
		path::PathBuf,
	},
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Branch {
	pub name: OsString,
	pub commit: String,
	pub upstream: Option<Upstream>,
	/// where the branch that it follows is on its remote, and nothing for one that follows a branch of my own
	pub follows: Option<Place>,
	/// whether this is the branch that is checked out
	pub is_head: bool,
	/// why jj refuses to change the commit, which git never does
	pub immutable: Option<Immutable>,
	/// the other places of a bookmark of jj that was moved here and elsewhere, and nothing where it is in no conflict
	/// empty where it was deleted on one side
	pub also_at: Option<Vec<String>>,
	/// how many changes lead from a bookmark of jj to the current one, which bookmarks don't follow by themselves
	pub behind: usize,
	/// whether the current change of jj stands on top of it, or right there
	pub is_below: bool,
}

/// a branch on a remote, named with its remote in front as in `origin/main`
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct RemoteBranch {
	pub name: OsString,
	pub commit: String,
	pub immutable: Option<Immutable>,
	/// whether a bookmark of jj with the same name goes along with it
	pub is_tracked: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Tag {
	pub name: OsString,
	/// the tag object for an annotated tag, the commit for a lightweight one
	pub object: String,
	/// what the tag leads to in the end, which is the commit that the history shows the tag at
	pub commit: String,
	pub immutable: Option<Immutable>,
	/// the remotes that have it too, as far as jj knows
	pub remotes: Vec<OsString>,
}

/// a name that was deleted here with jj and is still there on these remotes, until that is pushed too
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Gone {
	pub name: Named,
	pub remotes: Vec<OsString>,
}

/// one of the folders that share a repository of jj, each with a current change of its own
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Workspace {
	pub name: OsString,
	/// missing where jj never wrote it down, as in a repository that an old jj made
	pub folder: Option<PathBuf>,
	/// the commit of its current change
	pub commit: String,
	/// whether this is the one that was opened
	pub is_current: bool,
}

/// every name that a repository has, sorted by its bytes as git lists them, which the searches here count on
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct References {
	pub branches: Vec<Branch>,
	pub remote_branches: Vec<RemoteBranch>,
	/// the names of the remote branches that a remote names as its default, as far as git was told
	pub defaults: Vec<OsString>,
	pub tags: Vec<Tag>,
	/// every remote, also one that nothing was fetched from yet, which git lists with a command of its own
	pub remotes: Vec<OsString>,
	/// under which names the settings have a fetch leave here what the remotes have
	pub mappings: Vec<Mapping>,
	/// the first remote that is a repository on github.com, as github names it: `owner/name`
	pub github_name: Option<String>,
	/// the workspaces of jj
	pub workspaces: Vec<Workspace>,
	/// what was deleted here with jj and not on every remote yet
	pub gone: Vec<Gone>,
}

impl References {
	/// what stands in front of the name of a remote branch where one of my own has the same name, which git takes too
	const THEIRS: &'static str = "remotes/";

	/// the name in full of a branch or a tag
	pub fn full(kind: &str, name: &OsStr) -> OsString {
		[kind.as_ref(), name].join("/".as_ref())
	}

	/// what the lists show under a name, and nothing where they show two alike, because nobody can say which one is
	/// meant
	/// only names that are no text can look alike, by the sign that stands in for their bytes
	pub fn only<Found>(mut alike: impl Iterator<Item = Found>) -> Option<Found> {
		alike.next().filter(|_| alike.next().is_none())
	}

	/// the branch of mine that goes by a name as the lists show it
	pub fn mine(&self, shown: &str) -> Option<&OsStr> {
		let mine = self.branches.iter().map(|branch| branch.name.as_os_str());
		Self::only(mine.filter(|name| name.to_string_lossy() == shown))
	}

	/// the tag that goes by a name as the lists show it
	pub fn tag(&self, shown: &str) -> Option<&OsStr> {
		let tags = self.tags.iter().map(|tag| tag.name.as_os_str());
		Self::only(tags.filter(|name| name.to_string_lossy() == shown))
	}

	/// the name of the trunk of jj without its remote, and nothing where it is no bookmark of one
	pub fn trunk(&self) -> Option<&str> {
		Some(self.defaults.first()?.to_str()?.split_once('/')?.1)
	}

	/// the names in full of the bookmarks of jj that stand for one commit, mine first
	pub fn single_bookmarks(&self) -> Vec<OsString> {
		// one in conflict stands at two places
		let mine = self.branches.iter().filter(|bookmark| bookmark.also_at.is_none());
		let mine = mine.map(|bookmark| Self::full("refs/heads", &bookmark.name));
		mine.chain(self.remote_branches.iter().map(|theirs| Self::full("refs/remotes", &theirs.name))).collect()
	}

	/// the remote that goes by a name as the lists show it
	pub fn remote(&self, shown: &str) -> Option<&OsStr> {
		let remotes = self.remotes.iter().map(OsString::as_os_str);
		Self::only(remotes.filter(|name| name.to_string_lossy() == shown))
	}

	/// the names in full of the branches that go by a name as the lists show it, where one of my own comes before one
	/// of a remote, as it does for git
	fn branches_like(&self, shown: &str) -> Vec<OsString> {
		let mine = self.branches.iter().map(|branch| &branch.name);
		let mine = mine.filter(|name| name.to_string_lossy() == shown);
		let mine = mine.map(|name| Self::full("refs/heads", name)).collect();
		let theirs = |shown: &str| {
			let theirs = self.remote_branches.iter().map(|branch| &branch.name);
			let theirs = theirs.filter(|name| name.to_string_lossy() == shown);
			let theirs = theirs.map(|name| Self::full("refs/remotes", name));
			theirs.collect::<Vec<_>>()
		};
		let in_front = shown.strip_prefix(Self::THEIRS);
		let found = [mine, theirs(shown), in_front.map(theirs).unwrap_or_default()];
		let mut found = found.into_iter().filter(|alike| !alike.is_empty());
		found.next().unwrap_or_default()
	}

	/// the name in full of the branch that goes by a name as the lists show it
	pub fn branch(&self, shown: &str) -> Option<OsString> {
		Self::only(self.branches_like(shown).into_iter())
	}

	/// what is written in a field for a commit, where a branch goes by its name in full and anything else, such as a tag
	/// or a hash, by the words as they are
	pub fn revision(&self, written: &str) -> Option<OsString> {
		let alike = self.branches_like(written);
		if alike.is_empty() {
			return Some(OsString::from(written));
		}
		Self::only(alike.into_iter())
	}

	/// how the lists show a branch that is named in full, so that `branch` finds this one again and no other
	pub fn shown(&self, full: &OsStr) -> Option<String> {
		let short = |kind: &[u8]| full.as_bytes().strip_prefix(kind).map(OsStr::from_bytes);
		if let Some(mine) = short(b"refs/heads/") {
			return Some(mine.to_string_lossy().into_owned());
		}
		let theirs = short(b"refs/remotes/")?;
		// git lists the names in order
		let mine = self.branches.binary_search_by(|mine| mine.name.as_os_str().cmp(theirs));
		let front = mine.map_or("", |_| Self::THEIRS);
		Some(format!("{front}{}", theirs.to_string_lossy()))
	}

	/// the branch that is checked out
	pub fn head(&self) -> Option<&Branch> {
		self.branches.iter().find(|branch| branch.is_head)
	}

	/// the name of the remote branch that the checked-out branch follows, and none while there is no such branch
	/// here: it is gone, was never fetched, or is one of my own
	pub fn followed(&self) -> Option<&OsStr> {
		let head = self.head()?;
		head.follows.as_ref()?;
		let followed = &head.upstream.as_ref()?.name;
		let mut there = self.remote_branches.iter();
		let found = there.find(|there| there.name == *followed)?;
		Some(&found.name)
	}

	/// the remotes that are fetched from without a click of mine
	/// one whose settings have a fetch write into my own branches is not, because that can take commits from me that
	/// are nowhere else, and nothing brings them back
	pub fn fetched_unasked(&self) -> Vec<&OsStr> {
		let remotes = self.remotes.iter().map(OsString::as_os_str);
		remotes.filter(|remote| !self.moves_mine(remote)).collect()
	}

	/// whether a fetch from a remote can move branches of mine
	pub fn moves_mine(&self, remote: &OsStr) -> bool {
		self.mappings.iter().any(|known| known.moves_mine(remote))
	}

	/// the name in full of the branch that the checked-out branch follows, which can be one of my own
	pub fn follows(&self) -> Option<OsString> {
		if let Some(theirs) = self.followed() {
			return Some(Self::full("refs/remotes", theirs));
		}
		let head = self.head().filter(|head| head.follows.is_none())?;
		let mine = &head.upstream.as_ref()?.name;
		let mut branches = self.branches.iter();
		let is_there = branches.any(|branch| branch.name == *mine);
		is_there.then(|| Self::full("refs/heads", mine))
	}

	/// the branch on a remote that goes by a name as the lists show it
	pub fn theirs(&self, shown: &str) -> Option<&RemoteBranch> {
		let branches = self.remote_branches.iter();
		Self::only(branches.filter(|branch| branch.name.to_string_lossy() == shown))
	}

	/// the place that a remote branch stands for, by the name that the lists show
	pub fn place(&self, shown: &str) -> Option<Place> {
		self.place_of(self.theirs(shown)?)
	}

	/// the name that a branch of a remote has there, by the name that the lists show
	/// it is empty where it is not text, because a branch of mine would get the sign that stands in for a byte
	pub fn own_name(&self, shown: &str) -> Option<String> {
		let place = self.place(shown)?;
		let own = place.branch.as_bytes().strip_prefix(b"refs/heads/")?;
		Some(str::from_utf8(own).map(String::from).unwrap_or_default())
	}

	/// whether a fetch keeps a branch of a remote up to date, by its name in full, without which git lets no branch
	/// follow it
	pub fn is_fetched(&self, full: &OsStr) -> bool {
		let mut places = self.mappings.iter().map(|known| known.place(full.as_bytes()));
		places.any(|place| place.is_some())
	}

	/// the remote and the branch there that a remote branch stands for, and nothing where that can't be told
	pub fn place_of(&self, branch: &RemoteBranch) -> Option<Place> {
		let branch = &branch.name;
		// a setting of the remote can give a branch another name here, and git knows the real one of the followed one
		if let Some(Branch { upstream: Some(upstream), follows: Some(place), .. }) = self.head()
			&& upstream.name == *branch
		{
			return Some(place.clone());
		}
		let here = [b"refs/remotes/", branch.as_bytes()].concat();
		let mut places = self.mappings.iter().filter_map(|known| known.place(&here));
		if let Some(place) = places.next() {
			// where two settings fill the same name, nobody can say which of the two places it came from
			return places.all(|other| other == place).then_some(place);
		}
		// the name of a remote can hold a slash as that of a branch can, and one can start like another
		let places = self.remotes.iter().filter_map(|remote| {
			let branch = branch.as_bytes().strip_prefix(remote.as_bytes())?;
			Some((remote, branch.strip_prefix(b"/")?))
		});
		let (remote, branch) = places.max_by_key(|(remote, _)| remote.len())?;
		Some(Place { remote: remote.clone(), branch: OsString::from_vec([b"refs/heads/", branch].concat()) })
	}
}

/// a branch on a remote
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Place {
	pub remote: OsString,
	/// in full, as in `refs/heads/topic`
	pub branch: OsString,
}

impl Display for Place {
	/// as a window says it, because a branch can follow an address in the place of a remote, with a password in it
	fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
		let remote = Redacted::from_arguments(self.remote.as_bytes());
		write!(formatter, "{remote} {}", self.branch.display())
	}
}

/// a setting of a remote that says under which name a fetch leaves here what the remote has
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Mapping {
	pub(crate) remote: OsString,
	/// a name on the remote, where a star stands for the part that both names share
	pub(crate) there: Vec<u8>,
	pub(crate) here: Vec<u8>,
}

impl Mapping {
	/// whether a fetch from this remote can move a branch of mine through it
	/// git takes a name that isn't in full for one of mine, so whatever doesn't say otherwise counts
	pub fn moves_mine(&self, remote: &OsStr) -> bool {
		const MINE: &[u8] = b"refs/heads/";
		let start = self.here.split(|byte| *byte == b'*').next();
		let start = start.unwrap_or_default();
		let is_pattern = start.len() < self.here.len();
		self.remote == remote
			&& !self.here.is_empty()
			&& (!start.starts_with(b"refs/") || start.starts_with(MINE) || is_pattern && MINE.starts_with(start))
	}

	/// the place that a name here in full was fetched from
	pub fn place(&self, here: &[u8]) -> Option<Place> {
		let there = Self::mapped(&self.here, here, &self.there)?;
		// git guesses the rest of a name that is not in full, and that guess is not made here
		there.starts_with(b"refs/").then(|| Place { remote: self.remote.clone(), branch: OsString::from_vec(there) })
	}

	/// the remote that a fetch writes a name here in full from
	pub(crate) fn written_from(&self, here: &[u8]) -> Option<&OsStr> {
		Self::mapped(&self.here, here, &self.there).map(|_| self.remote.as_os_str())
	}

	/// the name in full under which a fetch leaves a place here
	pub(crate) fn name_of(&self, place: &Place) -> Option<Vec<u8>> {
		let there = Self::mapped(&self.there, place.branch.as_bytes(), &self.here);
		there.filter(|_| self.remote == place.remote)
	}

	/// the other name for one that fits a pattern
	fn mapped(pattern: &[u8], name: &[u8], other: &[u8]) -> Option<Vec<u8>> {
		let Some((before, after)) = Field::split_once(pattern, b"*") else {
			return (pattern == name).then(|| other.to_vec());
		};
		let part = name.strip_prefix(before)?.strip_suffix(after)?;
		let (before, after) = Field::split_once(other, b"*")?;
		Some([before, part, after].concat())
	}
}
