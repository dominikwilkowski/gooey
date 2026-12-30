use {
	super::{Done, Field, GitError, Repository, Warnings},
	crate::{
		command::{Effect, Invocation, Redacted},
		undo::{Entry, JournalError, Kind, RemoteReference, RemoteSetting, State},
	},
	std::{
		collections::{BTreeMap, BTreeSet},
		ffi::{OsStr, OsString},
		os::unix::ffi::OsStrExt,
	},
};

/// a remote as the repository's own settings describe it, for the interface
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Remote {
	pub name: OsString,
	/// the addresses that a fetch reads from, of which git uses the first, each without the password or the
	/// token that it may hold
	pub fetch: Vec<String>,
	/// the addresses of their own that a push goes to, and none where a push goes where a fetch reads from
	pub push: Vec<String>,
}

impl Remote {
	/// the remotes that a list of settings has, in the order of their names
	fn parse(listing: &[u8]) -> Vec<Self> {
		let mut remotes = BTreeMap::<&[u8], Self>::new();
		for (setting, value) in Repository::each_setting(listing) {
			let parts = setting.strip_prefix(b"remote.").and_then(Field::split_setting);
			let Some((name, key)) = parts.filter(|(name, _)| !name.is_empty()) else {
				continue;
			};
			let remote = remotes.entry(name).or_insert_with(|| Self {
				name: OsStr::from_bytes(name).to_owned(),
				fetch: Vec::new(),
				push: Vec::new(),
			});
			let shown = Redacted::from_arguments(value).bytes;
			let shown = String::from_utf8_lossy(&shown).into_owned();
			let addresses = match key {
				b"url" => &mut remote.fetch,
				b"pushurl" => &mut remote.push,
				_ => continue,
			};
			// an empty address takes out the ones before it and is none itself
			if value.is_empty() {
				addresses.clear();
			} else {
				addresses.push(shown);
			}
		}
		remotes.into_values().collect()
	}

	/// the settings of a list by their names, each name with its values in the order git has them
	fn by_name(settings: &[RemoteSetting]) -> BTreeMap<&[u8], Vec<&RemoteSetting>> {
		let mut by_name = BTreeMap::<_, Vec<_>>::new();
		for setting in settings {
			by_name.entry(&setting.name[..]).or_default().push(setting);
		}
		by_name
	}

	/// the remote branches of a state by their names, of which the state of an edit has none
	fn branches_by_name(references: &Option<Vec<RemoteReference>>) -> BTreeMap<&[u8], &RemoteReference> {
		let references = references.iter().flatten();
		// what only points at a remote branch holds nothing, and the app itself asks for the default one again
		references
			.filter(|reference| reference.points_at.is_empty())
			.map(|reference| (&reference.name[..], reference))
			.collect()
	}

	/// the names under which what is there now is neither what an action found nor what it left
	/// what is as the action found it is back already, by hand or by an undo that stopped halfway, and what is
	/// as the action left it is the undo's to put back, so only a third thing is somebody else's
	fn changed_since<'name, Value: PartialEq>(
		was: &BTreeMap<&'name [u8], Value>,
		left: &BTreeMap<&'name [u8], Value>,
		is: &BTreeMap<&'name [u8], Value>,
	) -> BTreeSet<&'name [u8]> {
		let names = was.keys().chain(left.keys()).chain(is.keys());
		let since = names.filter(|name| {
			let is = is.get(*name);
			is != was.get(*name) && is != left.get(*name)
		});
		since.copied().collect()
	}

	/// whether some of these names in full differ in nothing but upper and lower case, or in that for a folder on
	/// the way to them, which this disk takes for one file or one folder
	fn are_spelled_in_two_ways<'name>(names: impl Iterator<Item = &'name [u8]>) -> bool {
		let mut spellings = BTreeMap::new();
		let mut parts = names.flat_map(|name| {
			let ends = (0..=name.len()).filter(|end| name.get(*end).is_none_or(|byte| *byte == b'/'));
			ends.map(|end| &name[..end])
		});
		parts.any(|part| {
			let folded =
				str::from_utf8(part).map_or_else(|_| part.to_ascii_lowercase(), |text| text.to_lowercase().into_bytes());
			*spellings.entry(folded).or_insert(part) != part
		})
	}

	/// the folder of the remote branches of a remote, as a name in full
	fn folder(name: &[u8]) -> Vec<u8> {
		[b"refs/remotes/", name].concat()
	}
}

/// what goes with a remote that is removed or gets another name, for the question before it
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GoesWithRemote {
	/// its remote branches here that git removes with it, as the lists show them
	pub branches: Vec<OsString>,
	/// the branches of mine that follow one of its branches or are pushed to it
	pub followers: Vec<OsString>,
	/// why there would be no undo for a removal, and nothing where there is one
	pub no_undo: Option<GitError>,
	/// the same for another name, as far as it can be said before the name is known
	pub no_undo_of_a_rename: Option<GitError>,
}

impl Repository {
	/// what removing or renaming a remote takes along here, and whether an undo could bring it back
	pub async fn goes_with_remote(&self, name: &OsStr) -> Result<GoesWithRemote, GitError> {
		let remote = name.as_bytes();
		let names = [remote.to_vec()];
		let State::Remotes { settings, branches, .. } = self.remote_state(&names, true).await? else {
			return Err(GitError::Journal(JournalError::Damaged));
		};
		let uses = settings
			.iter()
			.filter(|setting| setting.value == remote)
			.filter_map(|setting| RemoteSetting::branch_of(&setting.name));
		let uses = uses.collect::<BTreeSet<_>>();
		let followers = branches.iter().filter(|branch| uses.contains(&branch[..]));
		let mappings = self.mappings().await?;
		let listed = self.listed_under("refs/remotes").await?.into_iter();
		let own = listed.filter(|listed| {
			// git goes by the mappings and not by the names, and leaves what another remote writes too
			let written = mappings.iter();
			let written = written.filter_map(|known| known.written_from(&listed.name));
			// the head of a remote only points at another one of its branches
			listed.points_at.is_empty() && written.collect::<BTreeSet<_>>().into_iter().eq([name])
		});
		let own = own.map(|listed| {
			let name = listed.name.strip_prefix(b"refs/remotes/");
			OsStr::from_bytes(name.unwrap_or(&listed.name)).to_owned()
		});
		let can_be_renamed = self.can_come_back(remote, None).await?;
		let can_be_removed = can_be_renamed && self.maps_into_its_own(remote).await?;
		let unkept = GitError::RemoteBranchesNotKept;
		Ok(GoesWithRemote {
			branches: own.collect(),
			followers: followers.map(|branch| OsStr::from_bytes(branch).to_owned()).collect(),
			no_undo: (!can_be_removed).then(|| unkept.clone()),
			no_undo_of_a_rename: (!can_be_renamed).then_some(unkept),
		})
	}

	/// the remotes of the repository with their addresses, for the interface
	pub async fn remotes(&self) -> Result<Vec<Remote>, GitError> {
		Ok(Remote::parse(&self.own_settings().await?))
	}

	/// makes a remote, for which git writes settings and asks nobody at the address
	/// remote branches that an older remote of the name left behind pass for its own, as they do for git
	pub(super) async fn add_remote(&self, name: &OsStr, address: &OsStr) -> Result<Done, GitError> {
		Self::takes_address(address)?;
		let add = Invocation::git(Effect::Writes, &self.folder, &["remote", "add"]);
		let add = add.operand(name)?.operand(address)?;
		let title = format!("Add remote {}", name.display());
		let before = self.remote_state(&[name.as_bytes().to_vec()], true).await?;
		self.change(Kind::Created, title, before, self.succeed(add)).await?;
		Ok(Done::Quietly)
	}

	/// gives a remote the addresses that a dialog has at its end, where an address that is still as the dialog
	/// showed it at its start was not edited and stays as it is, with the secret that the list did not show
	pub(super) async fn edit_remote(
		&self,
		shown: &Remote,
		fetch: &OsStr,
		push: Option<&OsStr>,
	) -> Result<Done, GitError> {
		let name = &shown.name;
		let edited = name.as_bytes();
		let is_shown = |address: &OsStr, shown: &[String]| {
			let first = shown.first();
			first.is_some_and(|shown| address == shown.as_str())
		};
		let git = |options: &[&'static str]| Invocation::git(Effect::Writes, &self.folder, options);
		// git gives a remote one address in place of the one it has and refuses where it has several, and what an
		// edit that stops after its first half has written is in its undo entry
		let mut edits = Vec::new();
		match push {
			Some(push) if !is_shown(push, &shown.push) => {
				Self::takes_address(push)?;
				let set = git(&["remote", "set-url", "--push"]);
				edits.push(set.operand(name)?.operand(push)?);
			}
			None if !shown.push.is_empty() => {
				let setting = [b"remote.", edited, b".pushurl"].concat();
				let unset = git(&["config", "--local", "--unset-all"]);
				edits.push(unset.operand(OsStr::from_bytes(&setting))?);
			}
			_ => {}
		}
		if !is_shown(fetch, &shown.fetch) {
			Self::takes_address(fetch)?;
			let set = git(&["remote", "set-url"]);
			edits.push(set.operand(name)?.operand(fetch)?);
		}
		let before = self.remote_state(&[edited.to_vec()], false).await?;
		let title = format!("Edit remote {}", name.display());
		let edit = async {
			for edit in edits {
				self.succeed(edit).await?;
			}
			Ok(())
		};
		self.change(Kind::Configured, title, before, edit).await?;
		Ok(Done::Quietly)
	}

	/// gives a remote another name, which git also gives to its remote branches and to what the branches say about
	/// following it
	pub(super) async fn rename_remote(&self, from: &OsStr, to: &OsStr) -> Result<Done, GitError> {
		let rename = Invocation::git(Effect::Writes, &self.folder, &["remote", "rename"]);
		let rename = rename.operand(from)?.operand(to)?;
		let (old, new) = (from.as_bytes(), to.as_bytes());
		if !self.can_come_back(old, Some(new)).await? {
			return self.without_undo(rename).await;
		}
		let title = format!("Rename remote {} to {}", from.display(), to.display());
		let before = self.remote_state(&[old.to_vec(), new.to_vec()], true).await?;
		self.change(Kind::Renamed, title, before, self.succeed(rename)).await?;
		Ok(Done::Quietly)
	}

	/// removes a remote, with which git removes its remote branches and what the branches say about following it
	/// the commits of the remote branches are kept for as long as the undo entry lives
	pub(super) async fn remove_remote(&self, name: &OsStr) -> Result<Done, GitError> {
		let remove = Invocation::git(Effect::Writes, &self.folder, &["remote", "remove"]);
		let remove = remove.operand(name)?;
		let removed = name.as_bytes();
		if !(self.can_come_back(removed, None).await? && self.maps_into_its_own(removed).await?) {
			return self.without_undo(remove).await;
		}
		let before = self.remote_state(&[removed.to_vec()], true).await?;
		let title = format!("Delete remote {}", name.display());
		let entry = self.change(Kind::Deleted, title, before, self.succeed(remove)).await?;
		Ok(entry.map_or(Done::Quietly, Done::Deleted))
	}

	/// has git rename or remove a remote of which an undo could not bring everything back, and says so
	/// an undo entry would promise more than it can keep, so there is none
	async fn without_undo(&self, change: Invocation) -> Result<Done, GitError> {
		self.succeed(change).await?;
		Err(GitError::NotRecorded(Box::new(GitError::RemoteBranchesNotKept)))
	}

	/// whether the mappings of a remote write its remote branches under its own name and nowhere else, where an
	/// undo entry would not know of what git removes with the remote
	/// git goes by every mapping of the remote that it finds, also in my own settings and in a file that the
	/// settings include, so this look does too
	async fn maps_into_its_own(&self, remote: &[u8]) -> Result<bool, GitError> {
		let every = Invocation::git(Effect::Reads, &self.folder, &Self::EVERY_SETTING);
		let listing = Self::read(&self.runner, every, Warnings::SpoilTheAnswer).await?;
		let among = &b"refs/remotes/"[..];
		let own = [&Remote::folder(remote)[..], b"/"].concat();
		let mappings =
			Self::each_setting(&listing).filter(|(name, _)| RemoteSetting::key_of(name, remote) == Some(b"fetch"));
		let mut places = mappings.map(|(_, mapping)| {
			// what is fetched goes to the place after the colon, and nowhere without one
			Field::split_once(mapping, b":").map_or(&b""[..], |(_, place)| place)
		});
		Ok(places.all(|place| {
			// a star stands for anything, so what is in front of it says whether the place can be a remote branch
			let start = place.split(|byte| *byte == b'*').next().unwrap_or(place);
			let reaches = start.starts_with(among) || (start.len() < place.len() && among.starts_with(start));
			!reaches || start.starts_with(&own)
		}))
	}

	/// what the repository knows about some remotes, in the form the undo journal compares
	/// an edit changes the settings of the remote itself and nothing else, so its state is without what the
	/// branches say and without the remote branches, and what happens to those since is nothing to its undo
	pub(super) async fn remote_state(&self, names: &[Vec<u8>], with_branches: bool) -> Result<State, GitError> {
		let listing = self.own_settings().await?;
		let is_recorded = if with_branches { RemoteSetting::is_about } else { RemoteSetting::is_of };
		let settings = Self::each_setting(&listing)
			.filter(|(name, _)| is_recorded(name, names))
			.map(|(name, value)| RemoteSetting::recorded(name.to_vec(), value));
		// git writes a setting that comes back at the end of its part of the file, so the place of a name says
		// nothing, and only the values of one name have an order
		let mut settings = settings.collect::<Vec<_>>();
		settings.sort_by(|one, other| one.name.cmp(&other.name));
		let (branches, references) = if with_branches {
			let followers =
				settings.iter().filter_map(|setting| RemoteSetting::branch_of(&setting.name)).collect::<BTreeSet<_>>();
			let listed = self.listed().await?;
			let branches = listed.iter().map(|listed| Self::short(&listed.name));
			let branches = branches.filter(|branch| followers.contains(branch));
			(branches.map(<[u8]>::to_vec).collect(), Some(self.remote_branches_of(names).await?))
		} else {
			(Vec::new(), None)
		};
		Ok(State::Remotes { names: names.to_vec(), settings, branches, references })
	}

	/// the remote branches of some remotes as they are
	async fn remote_branches_of(&self, names: &[Vec<u8>]) -> Result<Vec<RemoteReference>, GitError> {
		let listed = self.listed_under("refs/remotes").await?;
		// one that points at anything but a remote branch of these remotes, such as a branch of mine, is not written
		// down, because an entry that could bring one back could also be made to plant one
		let kept = listed.into_iter().filter(|listed| {
			RemoteReference::is_under(&listed.name, names)
				&& (listed.points_at.is_empty() || RemoteReference::is_under(&listed.points_at, names))
		});
		let references =
			kept.map(|listed| RemoteReference { name: listed.name, commit: listed.object, points_at: listed.points_at });
		Ok(references.collect())
	}

	/// takes back an action that added, edited, renamed or removed a remote
	pub(super) async fn put_remotes_back(&self, entry: &Entry, after: &State, now: &State) -> Result<Done, GitError> {
		let stale = || GitError::UndoStale(entry.title.clone());
		let damaged = GitError::Journal(JournalError::Damaged);
		let (
			State::Remotes { names, settings: before, branches, references },
			State::Remotes { settings: left, references: moved, .. },
			State::Remotes { settings: found, references: listed, .. },
		) = (&entry.before, after, now)
		else {
			return Err(damaged);
		};
		// what a fetch or a push did since to the remote branches that an undo moves or brings back would be
		// overwritten, and so would a remote branch that is new, of which the entry of an edit has none
		let [was, kept, is] = [references, moved, listed].map(Remote::branches_by_name);
		if !Remote::changed_since(&was, &kept, &is).is_empty() {
			return Err(stale());
		}
		// another address since would be overwritten, and so would what a branch says where the action changed it
		// what a branch says that the action left alone is somebody else's, and stays whatever became of it since
		let [was, kept, is] = [before, left, found].map(|settings| Remote::by_name(settings));
		let mut theirs = Remote::changed_since(&was, &kept, &is);
		// of a setting that the action changed, an undo that stopped halfway has put the first values back
		theirs.retain(|name| {
			let begun = was.get(name).zip(is.get(name));
			was.get(name) == kept.get(name) || !begun.is_some_and(|(was, is)| was.starts_with(is))
		});
		let mut since = theirs.iter();
		if since.any(|name| was.get(name) != kept.get(name) || RemoteSetting::is_of(name, names)) {
			return Err(stale());
		}
		// whatever uses a new remote since would go on using it when it is gone
		let mut uses = found.iter().filter(|setting| names.contains(&setting.value));
		if entry.kind == Kind::Created && uses.any(|setting| theirs.contains(&setting.name[..])) {
			return Err(stale());
		}
		// what a branch said that is gone or has another name since would go to the next branch of its name
		let listed_now = self.listed().await?;
		let is_gone = |branch: &[u8]| {
			let mut listed = listed_now.iter();
			branches.iter().any(|known| known == branch) && listed.all(|listed| Self::short(&listed.name) != branch)
		};
		let mut changed = was.iter().filter(|(name, values)| kept.get(*name) != Some(values));
		if changed.any(|(name, _)| RemoteSetting::branch_of(name).is_some_and(is_gone)) {
			return Err(stale());
		}
		// without their commits the remote branches can never come back
		let commits = references.iter().flatten();
		let commits = commits.map(|reference| &reference.commit);
		if !self.holds(commits).await? {
			return Err(stale());
		}
		let has = |settings: &[RemoteSetting], remote: &[u8]| {
			let mut settings = settings.iter();
			settings.any(|setting| RemoteSetting::key_of(&setting.name, remote).is_some())
		};
		// a remote that was made since may have its remote branches where this disk would keep the ones of a
		// remote that comes back, which is in its own way nowhere, also not when an undo that stopped halfway has
		// put it back already
		let remotes = self.remotes().await?;
		for name in names.iter().filter(|name| !has(left, name)) {
			let others = remotes.iter();
			let others = others.filter(|other| other.name.as_bytes() != &name[..]);
			if !self.stands_apart(name, others)? {
				return Err(stale());
			}
		}
		// git moves the remote branches back, together with what it wrote down about each of them, unless an undo
		// that stopped halfway has done that already
		if let (Kind::Renamed, [old, new]) = (entry.kind, &names[..])
			&& has(found, new)
		{
			let back = Invocation::git(Effect::Writes, &self.folder, &["remote", "rename"]);
			let back = back.as_spelled().operand(OsStr::from_bytes(new));
			let back = back.and_then(|back| back.operand(OsStr::from_bytes(old)));
			self.succeed(back.map_err(|_| stale())?).await?;
			self.pack_misspelled(&entry.before).await?;
		}
		let State::Remotes { settings: present, references: listed, .. } =
			self.remote_state(names, references.is_some()).await?
		else {
			return Err(damaged);
		};
		self.put_remote_settings_back(before, &present, &theirs).await?;
		if let (Some(references), Some(listed)) = (references, &listed) {
			self.put_references_back(references, listed).await?;
		}
		self.journal().retire(entry.id)?;
		Ok(Done::Undone(entry.title.clone()))
	}

	/// makes the settings exactly what they were, name by name, while every other setting stays as it is, and so
	/// does one that is somebody else's
	async fn put_remote_settings_back(
		&self,
		before: &[RemoteSetting],
		present: &[RemoteSetting],
		theirs: &BTreeSet<&[u8]>,
	) -> Result<(), GitError> {
		let (wanted, present) = (Remote::by_name(before), Remote::by_name(present));
		let every = wanted.keys().chain(present.keys()).copied();
		let differing =
			every.filter(|name| wanted.get(name) != present.get(name) && !theirs.contains(name)).collect::<BTreeSet<_>>();
		let values = |name: &[u8]| wanted.get(name).into_iter().flatten();
		let git = |options: &[&'static str]| Invocation::git(Effect::Writes, &self.folder, options).as_spelled();
		for name in differing {
			let setting = OsStr::from_bytes(name);
			let mut values = values(name);
			// the first value takes the place of whatever is there in one step, so that a setting which has a value
			// before and after is never without one in between
			let first = match values.next() {
				Some(first) => {
					let replace = git(&["config", "--local", "--replace-all"]).operand(setting)?;
					Self::with_value_of(replace, first)
				}
				None => git(&["config", "--local", "--unset-all"]).operand(setting)?,
			};
			self.succeed(first).await?;
			for value in values {
				let add = git(&["config", "--local", "--add"]).operand(setting)?;
				self.succeed(Self::with_value_of(add, value)).await?;
			}
		}
		Ok(())
	}

	/// brings the remote branches back that are gone, where there is none, all of them or none, and one that only
	/// points at another after the one it points at
	async fn put_references_back(
		&self,
		references: &[RemoteReference],
		listed: &[RemoteReference],
	) -> Result<(), GitError> {
		let gone = references.iter().filter(|reference| listed.iter().all(|listed| listed.name != reference.name));
		let (pointers, own) = gone.partition::<Vec<_>, _>(|gone| !gone.points_at.is_empty());
		if !own.is_empty() {
			let creates = own.iter().flat_map(|reference| {
				let commit = reference.commit.as_bytes();
				[b"create ", &reference.name[..], b"\0", commit, b"\0"].concat()
			});
			let options = ["update-ref", "--no-deref", "--stdin", "-z"];
			let again = Invocation::git(Effect::Writes, &self.folder, &options);
			self.succeed(again.input(creates.collect())).await?;
		}
		for pointer in pointers {
			let again = Invocation::git(Effect::Writes, &self.folder, &["symbolic-ref"])
				.as_spelled()
				.operand(OsStr::from_bytes(&pointer.name))?
				.operand(OsStr::from_bytes(&pointer.points_at))?;
			self.succeed(again).await?;
		}
		Ok(())
	}

	/// whether an undo can tell the remote branches of a remote that is removed, or that gets a new name, from all
	/// others and bring them back as they are
	/// git moves and removes whatever is in the folder of the remote, and the undo of a rename moves back whatever
	/// is in the folder of the new name
	async fn can_come_back(&self, remote: &[u8], new: Option<&[u8]>) -> Result<bool, GitError> {
		let remotes = self.remotes().await?;
		let others = remotes.iter().filter(|other| other.name.as_bytes() != remote);
		if !self.stands_apart(remote, others)? {
			return Ok(false);
		}
		let listed = self.listed_under("refs/remotes").await?;
		if let Some(new) = new {
			let mut listed = listed.iter();
			if listed.any(|listed| RemoteReference::is_under(&listed.name, &[new]))
				|| !self.stands_apart(new, remotes.iter())?
			{
				return Ok(false);
			}
		}
		let own = listed.iter().filter(|listed| RemoteReference::is_under(&listed.name, &[remote]));
		let mut targets = own.clone().map(|listed| &listed.points_at);
		let stay_inside = targets.all(|target| target.is_empty() || RemoteReference::is_under(target, &[remote]));
		// a clone writes the remote branches into one file, where names stay apart that no two files can have
		let names = own.map(|listed| &listed.name[..]);
		Ok(stay_inside && !Remote::are_spelled_in_two_ways(names))
	}

	/// whether this disk keeps the remote branches of a name that is not there apart from the ones of every remote
	/// that is: two remotes of one name, of names that differ only in their case, or of which one is a folder of
	/// the other, would have their remote branches in the same files
	fn stands_apart<'remote>(
		&self,
		name: &[u8],
		remotes: impl Iterator<Item = &'remote Remote>,
	) -> Result<bool, GitError> {
		for other in remotes.map(|remote| remote.name.as_bytes()) {
			if !self.are_apart(&Remote::folder(other), &Remote::folder(name))? {
				return Ok(false);
			}
		}
		Ok(true)
	}

	/// refuses an address with the mark in it that the list of remotes shows where a secret is
	/// the mark is the app's own and no part of an address, and written back it would take the place of a secret
	fn takes_address(address: &OsStr) -> Result<(), GitError> {
		let mut windows = address.as_bytes().windows(Redacted::MARKER.len());
		if windows.any(|window| window == Redacted::MARKER) {
			return Err(GitError::MarkInAddress);
		}
		Ok(())
	}
}

#[cfg(test)]
mod tests {
	use {
		super::Remote,
		crate::{
			command::{Effect, Invocation, InvocationError},
			git::{Action, Allowed, Done, GitError, NamedProgram, Repository},
			sandbox::{Random, Sandbox},
			undo::{Journal, Kind, State},
		},
		serde_json::Value,
		std::{
			ffi::{OsStr, OsString},
			fs,
			os::unix::ffi::OsStringExt,
			path::Path,
			sync::Arc,
		},
	};

	impl Sandbox {
		fn add_remote(name: &str, address: &str) -> Action {
			Action::AddRemote { name: OsString::from(name), address: OsString::from(address) }
		}

		/// what a dialog asks for that is opened now, with the remote as it is listed, and closed with these
		/// addresses
		fn edit_remote(&self, folder: &Path, name: &str, fetch: &str, push: Option<&str>) -> Action {
			let mut listed = self.listed_remotes(folder).into_iter();
			let shown = listed.find(|remote| remote.name == name);
			Action::EditRemote {
				shown: shown.unwrap_or_else(|| Remote::of(name, &[], &[])),
				fetch: OsString::from(fetch),
				push: push.map(OsString::from),
			}
		}

		fn rename_remote(from: &str, to: &str) -> Action {
			Action::RenameRemote { from: OsString::from(from), to: OsString::from(to) }
		}

		fn remove_remote(name: &str) -> Action {
			Action::RemoveRemote(OsString::from(name))
		}

		/// a mapping that writes the branches of a remote among the remote branches of the name mirror
		const MIRRORED: &'static str = "+refs/heads/*:refs/remotes/mirror/*";

		/// fetches with that mapping written where git reads it and the repository's own list of settings has
		/// nothing of it, and removes the remote, with which git removes what no undo entry would know of
		fn says_what_is_mirrored_is_gone(&self, folder: &Path) {
			self.git(folder, &["fetch", "--quiet", "origin"]);
			let start = self.remote_state(folder);
			assert!(start.1.contains("refs/remotes/mirror/main"), "{}", start.1);
			assert!(!start.0.join("\n").contains("mirror"), "{:?}", start.0);
			assert_eq!(self.apply(folder, Self::remove_remote("origin")), Self::no_undo());
			assert_eq!(self.remote_branches(folder), "");
			assert_eq!(self.undoable(folder), Ok(None));
		}

		/// what the app says after git took along remote branches that no undo could bring back as they were
		fn no_undo() -> Result<Done, GitError> {
			Err(GitError::NotRecorded(Box::new(GitError::RemoteBranchesNotKept)))
		}

		/// a git that fails at the command whose number a file names, counted from when the file is written
		const STOPS_AT_A_COMMAND: &'static str = "stop=\"$(dirname \"$0\")/stop\"\nif [ -f \"$stop\" ]; then\n\tleft=$(($(cat \"$stop\") - 1))\n\techo \"$left\" > \"$stop\"\n\tif [ \"$left\" = 0 ]; then echo 'fatal: stopped here' >&2; exit 1; fi\nfi\nexec git \"$@\"";

		/// tries an undo that fails at its command of this number, and says whether the undo needed that many
		fn undo_stopped_at(&self, folder: &Path, number: u32) -> (Result<Done, GitError>, bool) {
			let stop = self.root().join("stop");
			fs::write(&stop, number.to_string()).expect("written");
			let undone = self.apply(folder, Action::Undo(None));
			let left = fs::read_to_string(&stop).expect("readable");
			fs::remove_file(&stop).expect("removed");
			(undone, left.trim().parse::<i64>().expect("a number") <= 0)
		}

		/// one action of each kind for a repository that has the remote origin, each with the words its undo says
		fn every_kind(&self, folder: &Path) -> [(Action, &'static str); 4] {
			let edit = self.edit_remote(folder, "origin", "../edited.git", Some("../pushed.git"));
			[
				(Self::add_remote("second", "../second.git"), "Add remote second"),
				(edit, "Edit remote origin"),
				(Self::rename_remote("origin", "upstream"), "Rename remote origin to upstream"),
				(Self::remove_remote("origin"), "Delete remote origin"),
			]
		}

		fn remote_state(&self, folder: &Path) -> (Vec<String>, String) {
			(self.sorted_settings(folder), self.remote_branches(folder))
		}

		/// every setting of the repository, each as its name, a line feed and its value, in the order of the
		/// names, because git writes a setting that comes back at the end of its part of the file
		fn sorted_settings(&self, folder: &Path) -> Vec<String> {
			let listing = self.git(folder, &["config", "--local", "--null", "--list"]);
			let listing = String::from_utf8_lossy(&listing.output).into_owned();
			let mut settings = listing.split_terminator('\0').map(String::from).collect::<Vec<_>>();
			settings.sort();
			settings
		}

		/// every remote branch with its commit and with the remote branch that it only points at
		fn remote_branches(&self, folder: &Path) -> String {
			let format = "--format=%(refname)=%(objectname)=%(symref)";
			self.text(folder, &["for-each-ref", format, "refs/remotes"])
		}

		fn listed_remotes(&self, folder: &Path) -> Vec<Remote> {
			smol::block_on(self.open(folder).remotes()).expect("a list of remotes")
		}

		/// a remote made the way a terminal makes it, with whatever address
		fn remote_from_a_terminal(&self, folder: &Path, name: &str, address: &str) {
			let add =
				Invocation::git(Effect::Writes, folder, &["remote", "add"]).operand(name).and_then(|add| add.operand(address));
			assert!(self.run(add.expect("names")).succeeded());
		}

		/// forgets the commands that a test ran itself, which the log has as they were typed
		pub(in crate::git) fn empty_the_log(&self) {
			for file in fs::read_dir(self.root().join("log")).expect("the log folder") {
				fs::write(file.expect("a log file").path(), b"").expect("emptied");
			}
		}

		/// whether some bytes stand anywhere in what the undo journal of a repository keeps, where it writes
		/// bytes as lists of numbers
		pub(crate) fn journal_holds(folder: &Path, wanted: &[u8]) -> bool {
			let entries = fs::read_dir(folder.join(".git/gooey/undo")).expect("the journal");
			let mut entries = entries.map(|entry| fs::read(entry.expect("an entry").path()));
			entries.any(|entry| {
				let entry = serde_json::from_slice::<Value>(&entry.expect("readable"));
				Self::value_holds(&entry.expect("an entry is json"), wanted)
			})
		}

		fn value_holds(value: &Value, wanted: &[u8]) -> bool {
			let found = |bytes: &[u8]| bytes.windows(wanted.len()).any(|window| window == wanted);
			match value {
				Value::String(text) => found(text.as_bytes()),
				Value::Array(items) => {
					let bytes = items.iter().filter_map(Value::as_u64);
					let bytes = bytes.filter_map(|byte| u8::try_from(byte).ok());
					found(&bytes.collect::<Vec<_>>()) || items.iter().any(|item| Self::value_holds(item, wanted))
				}
				Value::Object(fields) => fields.values().any(|field| Self::value_holds(field, wanted)),
				_ => false,
			}
		}
	}

	impl Remote {
		fn of(name: &str, fetch: &[&str], push: &[&str]) -> Self {
			Self {
				name: OsString::from(name),
				fetch: fetch.iter().map(|address| String::from(*address)).collect(),
				push: push.iter().map(|address| String::from(*address)).collect(),
			}
		}
	}

	#[test]
	fn add_remote_test_remote_is_there_before_the_first_commit_and_undo_leaves_no_trace() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("empty");
		let start = (sandbox.sorted_settings(&folder), sandbox.snapshot(&folder));
		let address = "git@host.example:owner/repo.git";
		assert_eq!(sandbox.apply(&folder, Sandbox::add_remote("origin", address)), Ok(Done::Quietly));
		assert_eq!(sandbox.listed_remotes(&folder), [Remote::of("origin", &[address], &[])]);
		// the remote branches go where every fetch of the app expects them
		assert_eq!(
			sandbox.text(&folder, &["config", "--get-all", "remote.origin.fetch"]),
			"+refs/heads/*:refs/remotes/origin/*"
		);
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Add remote origin"))));
		assert_eq!((sandbox.sorted_settings(&folder), sandbox.snapshot(&folder)), start);
		assert_eq!(sandbox.listed_remotes(&folder), []);
		assert_eq!(sandbox.undoable(&folder), Ok(None));
	}

	#[test]
	fn add_remote_test_names_that_git_would_read_as_something_else_or_that_are_taken_add_nothing() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("names");
		let start = (sandbox.sorted_settings(&folder), sandbox.remote_branches(&folder));
		// who refuses each name: the app before git sees it, for the reason given, or git in its own words
		let option = Some(GitError::Invocation(InvocationError::OperandLooksLikeOption));
		let empty = Some(GitError::Invocation(InvocationError::EmptyOperand));
		let refused = [
			("-x", option.clone()),
			("--mirror=push", option.clone()),
			("-", option),
			("", empty),
			("a b", None),
			("a..b", None),
			("x.lock", None),
			("line\nfeed", None),
			("a:b", None),
			("*", None),
			("a?b", None),
			("a[b", None),
			("a~1", None),
			("a^", None),
			("a\\b", None),
			("@{-1}", None),
			("/x", None),
			("x/", None),
			(".", None),
			(".hidden", None),
			("origin", None),
		];
		for (name, by_the_app) in refused {
			for action in [Sandbox::add_remote(name, "../names.git"), Sandbox::rename_remote("origin", name)] {
				let answer = sandbox.apply(&folder, action.clone());
				match (&answer, &by_the_app) {
					(Err(GitError::Refused(_)), None) => {}
					(Err(refusal), Some(expected)) if refusal == expected => {}
					_ => panic!("{action:?}: {answer:?}"),
				}
				assert_eq!((sandbox.sorted_settings(&folder), sandbox.remote_branches(&folder)), start, "{action:?}");
			}
		}
		// git refuses this one for a new remote only
		let inside = sandbox.apply(&folder, Sandbox::add_remote("origin/fork", "../names.git"));
		assert!(matches!(inside, Err(GitError::Refused(_))), "{inside:?}");
		assert_eq!(sandbox.remote_state(&folder), start);
		assert_eq!(sandbox.undoable(&folder), Ok(None));
		// odd and still a name that git and this disk take as it is written
		let fine = [&b"caf\xC3\xA9"[..], b"\xFF\xFE", b"team/fork", b"+plus", b"@", b"v2.0", b"password-store"];
		for name in fine {
			let name = OsString::from_vec(name.to_vec());
			let added = Action::AddRemote { name: name.clone(), address: OsString::from("../names.git") };
			assert_eq!(sandbox.apply(&folder, added), Ok(Done::Quietly), "{name:?}");
			let listed = smol::block_on(sandbox.open(&folder).remotes()).expect("a list");
			let found = listed.iter().find(|remote| remote.name == name);
			assert_eq!(found.map(|remote| &remote.fetch[..]), Some(&[String::from("../names.git")][..]), "{name:?}");
			let moved = Action::RenameRemote { from: name.clone(), to: OsString::from("moved") };
			assert_eq!(sandbox.apply(&folder, moved), Ok(Done::Quietly), "{name:?}");
			let removed = sandbox.apply(&folder, Sandbox::remove_remote("moved"));
			assert!(matches!(removed, Ok(Done::Deleted(_))), "{name:?}: {removed:?}");
			for _ in 0..3 {
				let undone = sandbox.apply(&folder, Action::Undo(None));
				assert!(matches!(undone, Ok(Done::Undone(_))), "{name:?}: {undone:?}");
			}
			assert_eq!((sandbox.sorted_settings(&folder), sandbox.remote_branches(&folder)), start, "{name:?}");
		}
	}

	#[test]
	fn add_remote_test_name_that_this_disk_can_not_tell_from_a_remote_is_added_as_git_adds_it() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("spellings");
		let start = sandbox.remote_state(&folder);
		assert_eq!(sandbox.apply(&folder, Sandbox::add_remote("ORIGIN", "../other.git")), Ok(Done::Quietly));
		assert_eq!(sandbox.listed_remotes(&folder).len(), 2);
		// the undo takes the new one and leaves the one that was there with its remote branches
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Add remote ORIGIN"))));
		assert_eq!(sandbox.remote_state(&folder), start);
	}

	#[test]
	fn add_remote_test_address_that_looks_like_an_option_is_never_given_to_git() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("options");
		let ran = sandbox.root().join("ran");
		let start = sandbox.sorted_settings(&folder);
		let addresses = [
			String::from("-x"),
			String::from("--mirror=fetch"),
			format!("--upload-pack=touch {}", ran.display()),
			String::from("-oProxyCommand=evil"),
			String::new(),
		];
		for address in &addresses {
			for action in [
				Sandbox::add_remote("second", address),
				sandbox.edit_remote(&folder, "origin", address, None),
				sandbox.edit_remote(&folder, "origin", "../options.git", Some(address)),
			] {
				let refused = sandbox.apply(&folder, action.clone());
				assert!(matches!(refused, Err(GitError::Invocation(_))), "{action:?}: {refused:?}");
				assert_eq!(sandbox.sorted_settings(&folder), start, "{action:?}");
			}
		}
		assert!(!ran.exists());
		assert_eq!(sandbox.undoable(&folder), Ok(None));
	}

	#[test]
	fn add_remote_test_address_with_a_password_or_a_token_is_written_as_typed_and_shown_nowhere() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("secret address");
		let start = sandbox.sorted_settings(&folder);
		let shown = sandbox.listed_remotes(&folder)[0].fetch[0].clone();
		let config = folder.join(".git/config");
		let secret = [
			"https://somebody:HUNTER2@host.example/owner/repo.git",
			"https://ghp_HUNTER2abcdefghijklmnopqrstuvwxyz@host.example/owner/repo.git",
			"https://host.example/owner/repo.git?access_token=HUNTER2",
		];
		for address in secret {
			// git takes such an address, and where it goes is mine to say
			for (action, title) in [
				(Sandbox::add_remote("second", address), "Add remote second"),
				(sandbox.edit_remote(&folder, "origin", address, None), "Edit remote origin"),
				(sandbox.edit_remote(&folder, "origin", &shown, Some(address)), "Edit remote origin"),
			] {
				assert_eq!(sandbox.apply(&folder, action.clone()), Ok(Done::Quietly), "{action:?}");
				// read from the file itself, so that the test puts the address in no log
				let written = fs::read_to_string(&config).expect("readable");
				assert!(written.contains(&format!(" = {address}\n")), "{written}");
				// the undo notes keep it, and the list of what can be undone shows the mark in its place
				assert!(Sandbox::journal_holds(&folder, address.as_bytes()), "{action:?}");
				let past = format!("{:?}", sandbox.open(&folder).past());
				assert!(past.contains(title) && !past.contains("HUNTER2"), "{past}");
				assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from(title))), "{action:?}");
				assert_eq!(sandbox.sorted_settings(&folder), start, "{action:?}");
				assert!(!sandbox.log_shows(b"HUNTER2"), "in the log: {action:?}");
			}
		}
		// a password with a space in it is kept like any other, while the log knows none of that form in a list of
		// settings, also not of a remote that a terminal made
		let spaced = "ssh://somebody:HUNTER2 with a space@host.example/owner/repo.git";
		assert_eq!(sandbox.apply(&folder, Sandbox::add_remote("second", spaced)), Ok(Done::Quietly));
		let written = fs::read_to_string(&config).expect("readable");
		assert!(written.contains(&format!(" = {spaced}\n")), "{written}");
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Add remote second"))));
		assert!(Sandbox::journal_holds(&folder, spaced.as_bytes()));
		// what the list of remotes shows in place of a secret is the app's own mark and no address
		let marked = "https://[removed]@host.example/owner/repo.git";
		for action in [
			Sandbox::add_remote("second", marked),
			sandbox.edit_remote(&folder, "origin", marked, None),
			sandbox.edit_remote(&folder, "origin", &shown, Some(marked)),
		] {
			assert_eq!(sandbox.apply(&folder, action.clone()), Err(GitError::MarkInAddress), "{action:?}");
			assert_eq!(sandbox.sorted_settings(&folder), start, "{action:?}");
		}
		// a name to log in with is no secret, and neither is a folder
		let plain = [
			"https://somebody@host.example/owner/repo.git",
			"ssh://git@host.example:2222/owner/repo.git",
			"git@host.example:owner/repo.git",
			"file:///a folder/with a space.git",
			"../relative folder.git",
			"../a\ttab.git",
		];
		for address in plain {
			assert_eq!(sandbox.apply(&folder, Sandbox::add_remote("second", address)), Ok(Done::Quietly), "{address}");
			assert_eq!(sandbox.text(&folder, &["config", "--get", "remote.second.url"]), address);
			assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Add remote second"))));
		}
	}

	#[test]
	fn add_remote_test_address_that_names_a_program_is_asked_about_before_git_could_start_it() {
		let sandbox = Sandbox::new();
		let ran = sandbox.root().join("ran");
		let command = format!("ext::sh -c 'touch {}'", ran.display());
		let fetch = "https://host.example/repo.git";
		for (setting, address) in
			[("remote.origin.url", command.as_str()), ("remote.origin.pushurl", "evil://host.example/repo")]
		{
			let folder = sandbox.committed(setting, &[("file", b"1\n")]);
			let action = if setting == "remote.origin.url" {
				Sandbox::add_remote("origin", address)
			} else {
				sandbox.remote_from_a_terminal(&folder, "origin", fetch);
				sandbox.edit_remote(&folder, "origin", fetch, Some(address))
			};
			let start = sandbox.sorted_settings(&folder);
			// it is written as in a terminal, which starts nothing
			let repository = sandbox.open(&folder);
			assert_eq!(smol::block_on(repository.apply(action)), Ok(Done::Quietly));
			assert_eq!(sandbox.text(&folder, &["config", "--get", setting]), address);
			// and nothing comes after it before i allowed the program, neither here nor for an app that opens it
			let asked = Allowed {
				folder: folder.clone(),
				programs: vec![NamedProgram { setting: String::from(setting), program: String::from(address) }],
			};
			assert_eq!(smol::block_on(repository.apply(Action::Undo(None))), Err(GitError::NamesPrograms(asked.clone())));
			let open = |allowed: &[Allowed]| {
				let opened = Repository::open(&folder, Arc::clone(sandbox.runner()), allowed);
				smol::block_on(opened)
			};
			assert_eq!(open(&[]).map(drop), Err(GitError::NamesPrograms(asked.clone())));
			let allowed = open(&[asked]).expect("allowed");
			let undone = smol::block_on(allowed.apply(Action::Undo(None)));
			assert!(matches!(undone, Ok(Done::Undone(_))), "{undone:?}");
			assert_eq!(sandbox.sorted_settings(&folder), start);
		}
		assert!(!ran.exists(), "the program ran");
	}

	#[test]
	fn rename_remote_test_everything_that_hangs_on_the_name_moves_along_and_undo_moves_it_back() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("moves");
		sandbox.git(&folder, &["remote", "set-head", "origin", "main"]);
		sandbox.git(&folder, &["config", "remote.pushDefault", "origin"]);
		// a branch that already says it uses a remote of the new name, which git would take along on the way back
		sandbox.git(&folder, &["config", "branch.early.remote", "upstream"]);
		let commit = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		let start = (sandbox.sorted_settings(&folder), sandbox.remote_branches(&folder), sandbox.snapshot(&folder));
		assert_eq!(sandbox.apply(&folder, Sandbox::rename_remote("origin", "upstream")), Ok(Done::Quietly));
		assert_eq!(
			sandbox.remote_branches(&folder),
			format!("refs/remotes/upstream/HEAD={commit}=refs/remotes/upstream/main\nrefs/remotes/upstream/main={commit}=")
		);
		for (setting, value) in [
			("branch.main.remote", "upstream"),
			("remote.pushdefault", "upstream"),
			("remote.upstream.fetch", "+refs/heads/*:refs/remotes/upstream/*"),
		] {
			assert_eq!(sandbox.text(&folder, &["config", "--local", "--get", setting]), value);
		}
		assert_eq!(sandbox.listed_remotes(&folder)[0].name, OsStr::new("upstream"));
		assert_eq!(
			sandbox.apply(&folder, Action::Undo(None)),
			Ok(Done::Undone(String::from("Rename remote origin to upstream")))
		);
		assert_eq!((sandbox.sorted_settings(&folder), sandbox.remote_branches(&folder), sandbox.snapshot(&folder)), start);
	}

	#[test]
	fn rename_remote_test_name_inside_the_folder_of_the_old_one_has_no_undo() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("moves inside");
		let mine = sandbox.snapshot(&folder);
		// git does this, although the remote branches of the two names share a folder on the way
		assert_eq!(sandbox.apply(&folder, Sandbox::rename_remote("origin", "origin/fork")), Sandbox::no_undo());
		assert_eq!(sandbox.listed_remotes(&folder)[0].name, OsStr::new("origin/fork"));
		assert_eq!(sandbox.snapshot(&folder), mine);
		assert_eq!(sandbox.undoable(&folder), Ok(None));
	}

	#[test]
	fn remove_remote_test_words_that_are_no_remote_of_exactly_that_name_change_nothing() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("words");
		sandbox.remote_from_a_terminal(&folder, "second", "../words.git");
		let start = (sandbox.sorted_settings(&folder), sandbox.remote_branches(&folder));
		for name in [
			"-x",
			"--all",
			"",
			"nothing of that name",
			"nothing",
			"ORIGIN",
			"origin/",
			"origin/main",
			"refs/remotes/origin",
			"origin second",
			"*",
			"main",
			"pushdefault",
		] {
			for action in [
				Sandbox::remove_remote(name),
				Sandbox::rename_remote(name, "third"),
				sandbox.edit_remote(&folder, name, "../elsewhere.git", None),
			] {
				let refused = sandbox.apply(&folder, action.clone());
				assert!(matches!(refused, Err(GitError::Refused(_) | GitError::Invocation(_))), "{action:?}: {refused:?}");
				assert_eq!((sandbox.sorted_settings(&folder), sandbox.remote_branches(&folder)), start, "{action:?}");
			}
		}
		assert_eq!(sandbox.undoable(&folder), Ok(None));
	}

	#[test]
	fn remove_remote_test_remote_that_branches_follow_comes_back_with_everything_after_a_cleanup() {
		let sandbox = Sandbox::new();
		let (folder, elsewhere) = sandbox.with_remote("removed");
		// a commit that only a remote branch holds here
		sandbox.git(&elsewhere, &["checkout", "--quiet", "-b", "topic"]);
		sandbox.commit(&elsewhere, "file", "theirs\n");
		sandbox.git(&elsewhere, &["push", "--quiet", "origin", "topic"]);
		sandbox.git(&folder, &["fetch", "--quiet", "origin"]);
		sandbox.git(&folder, &["remote", "set-head", "origin", "main"]);
		// everything that can hang on a remote
		for (setting, value) in [
			("remote.origin.pushurl", "../removed.git"),
			("remote.origin.prune", "true"),
			("remote.pushDefault", "origin"),
			("branch.main.pushRemote", "origin"),
			("branch.main.description", "stays where it is"),
			("branch.away.remote", "another"),
		] {
			sandbox.git(&folder, &["config", setting, value]);
		}
		// a branch whose name has a word in it that the activity log takes for the name of a secret
		sandbox.git(&folder, &["branch", "--quiet", "--track", "password-reset", "origin/main"]);
		// a second mapping in front of the first, in an order that means something to git
		sandbox.git(&folder, &["config", "--unset-all", "remote.origin.fetch"]);
		for mapping in ["+refs/heads/t*:refs/remotes/origin/t*", "+refs/heads/*:refs/remotes/origin/*"] {
			sandbox.git(&folder, &["config", "--add", "remote.origin.fetch", mapping]);
		}
		let mappings = ["config", "--get-all", "remote.origin.fetch"];
		let start = (
			sandbox.sorted_settings(&folder),
			sandbox.remote_branches(&folder),
			sandbox.text(&folder, &mappings),
			sandbox.text(&folder, &["rev-parse", "main@{upstream}"]),
			sandbox.snapshot(&folder),
		);
		assert_eq!(start.1.lines().count(), 3, "{}", start.1);
		let removed = sandbox.apply(&folder, Sandbox::remove_remote("origin"));
		assert!(matches!(removed, Ok(Done::Deleted(_))), "{removed:?}");
		assert_eq!(sandbox.listed_remotes(&folder), []);
		assert_eq!(sandbox.remote_branches(&folder), "");
		// git also forgets what the branches said about the remote, and nothing else
		let left = sandbox.sorted_settings(&folder);
		let left = left
			.iter()
			.filter(|setting| setting.starts_with("branch.") || setting.starts_with("remote."))
			.collect::<Vec<_>>();
		assert_eq!(left, ["branch.away.remote\nanother", "branch.main.description\nstays where it is"]);
		assert_eq!(sandbox.text(&folder, &["rev-parse", "password-reset"]), sandbox.text(&folder, &["rev-parse", "main"]));
		// nothing but the app holds the commit of the remote branch now
		sandbox.git(&folder, &["reflog", "expire", "--expire=now", "--all"]);
		sandbox.git(&folder, &["gc", "--quiet", "--prune=now"]);
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Delete remote origin"))));
		assert_eq!(
			(
				sandbox.sorted_settings(&folder),
				sandbox.remote_branches(&folder),
				sandbox.text(&folder, &mappings),
				sandbox.text(&folder, &["rev-parse", "main@{upstream}"]),
				sandbox.snapshot(&folder),
			),
			start
		);
	}

	#[test]
	fn remove_remote_test_commits_that_are_gone_leave_the_undo_refused_as_a_whole() {
		let sandbox = Sandbox::new();
		let (folder, elsewhere) = sandbox.with_remote("gone");
		sandbox.pushed_from(&elsewhere, "file", "theirs\n");
		sandbox.git(&folder, &["fetch", "--quiet", "origin"]);
		let removed = sandbox.apply(&folder, Sandbox::remove_remote("origin"));
		assert!(matches!(removed, Ok(Done::Deleted(_))), "{removed:?}");
		// somebody removes the references of the app and cleans up
		let pins = sandbox.text(&folder, &["for-each-ref", "--format=%(refname)", "refs/gooey"]);
		let unpin = Invocation::git(Effect::Writes, &folder, &["update-ref", "-d"]);
		assert!(sandbox.run(unpin.operand(pins).expect("a name")).succeeded());
		sandbox.git(&folder, &["reflog", "expire", "--expire=now", "--all"]);
		sandbox.git(&folder, &["gc", "--quiet", "--prune=now"]);
		let left = (sandbox.sorted_settings(&folder), sandbox.remote_branches(&folder));
		assert_eq!(
			sandbox.apply(&folder, Action::Undo(None)),
			Err(GitError::UndoStale(String::from("Delete remote origin")))
		);
		// a remote that came back without its remote branches would look as if it had none
		assert_eq!((sandbox.sorted_settings(&folder), sandbox.remote_branches(&folder)), left);
	}

	#[test]
	fn remove_remote_test_remote_branch_that_points_at_a_branch_of_mine_has_no_undo_and_mine_stays() {
		for action in [Sandbox::remove_remote("origin"), Sandbox::rename_remote("origin", "upstream")] {
			let sandbox = Sandbox::new();
			let (folder, _) = sandbox.with_remote("pointer");
			let pointer = ["symbolic-ref", "refs/remotes/origin/HEAD", "refs/heads/main"];
			sandbox.git(&folder, &pointer);
			let mine = sandbox.snapshot(&folder);
			// an undo entry that brought such a pointer back would be one that the journal refuses to read, and git
			// itself gives up on the rename
			let done = sandbox.apply(&folder, action.clone());
			assert!(done == Sandbox::no_undo() || matches!(done, Err(GitError::Refused(_))), "{action:?}: {done:?}");
			assert_eq!(sandbox.snapshot(&folder), mine, "{action:?}");
			assert_eq!(sandbox.undoable(&folder), Ok(None));
		}
	}

	#[test]
	fn edit_remote_test_remote_whose_head_points_at_a_branch_of_mine_takes_an_address_and_gives_it_back() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("pointer edited");
		sandbox.git(&folder, &["symbolic-ref", "refs/remotes/origin/HEAD", "refs/heads/main"]);
		let start = sandbox.remote_state(&folder);
		// an address is no remote branch, and neither the edit nor its undo moves or brings back one
		let edit = sandbox.edit_remote(&folder, "origin", "../elsewhere.git", None);
		assert_eq!(sandbox.apply(&folder, edit), Ok(Done::Quietly));
		assert_eq!(sandbox.listed_remotes(&folder), [Remote::of("origin", &["../elsewhere.git"], &[])]);
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Edit remote origin"))));
		assert_eq!(sandbox.remote_state(&folder), start);
	}

	#[test]
	fn rename_remote_test_hook_that_refuses_halfway_leaves_what_undo_can_put_back() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("refused rename");
		sandbox.git(&folder, &["remote", "set-head", "origin", "main"]);
		let start = (sandbox.sorted_settings(&folder), sandbox.remote_branches(&folder));
		// a hook that lets no remote branch move, which git asks after it has given the settings the new name
		let script = "while read old new name; do case \"$name\" in refs/remotes/*) exit 1;; esac; done";
		Sandbox::with_hook(&folder, "reference-transaction", script);
		let refused = sandbox.apply(&folder, Sandbox::rename_remote("origin", "upstream"));
		assert!(matches!(refused, Err(GitError::Refused(_))), "{refused:?}");
		assert_ne!(sandbox.sorted_settings(&folder), start.0, "git no longer stops halfway, and this test attacks nothing");
		assert_eq!(
			sandbox.apply(&folder, Action::Undo(None)),
			Ok(Done::Undone(String::from("Rename remote origin to upstream")))
		);
		assert_eq!((sandbox.sorted_settings(&folder), sandbox.remote_branches(&folder)), start);
	}

	#[test]
	fn remove_remote_test_remote_that_keeps_its_branches_under_another_name_has_no_undo() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("kept elsewhere");
		sandbox.git(&folder, &["config", "--add", "remote.origin.fetch", Sandbox::MIRRORED]);
		sandbox.git(&folder, &["fetch", "--quiet", "origin"]);
		let branches = sandbox.remote_branches(&folder);
		assert!(branches.contains("refs/remotes/mirror/main"), "{branches}");
		// git removes the branches under the other name too, and no undo entry would know of them
		assert_eq!(sandbox.apply(&folder, Sandbox::remove_remote("origin")), Sandbox::no_undo());
		assert_eq!(sandbox.remote_state(&folder), (sandbox.sorted_settings(&folder), String::new()));
		assert_eq!(sandbox.listed_remotes(&folder), []);
		assert_eq!(sandbox.undoable(&folder), Ok(None));
		// a mapping to tags is none to remote branches, and git leaves the tags where they are
		let (folder, _) = sandbox.with_remote("kept here");
		sandbox.git(&folder, &["config", "--unset-all", "remote.origin.fetch"]);
		for mapping in ["+refs/heads/*:refs/remotes/origin/*", "+refs/tags/*:refs/tags/*", "refs/heads/main"] {
			sandbox.git(&folder, &["config", "--add", "remote.origin.fetch", mapping]);
		}
		sandbox.git(&folder, &["tag", "v1"]);
		// and an address is no mapping, whatever stands after its colon
		let address = "host.example:refs/remotes/mirror.git";
		sandbox.git(&folder, &["config", "remote.origin.pushurl", address]);
		let removed = sandbox.apply(&folder, Sandbox::remove_remote("origin"));
		assert!(matches!(removed, Ok(Done::Deleted(_))), "{removed:?}");
		assert_eq!(sandbox.text(&folder, &["for-each-ref", "--format=%(refname)", "refs/tags"]), "refs/tags/v1");
	}

	#[test]
	fn remove_remote_test_mapping_that_reaches_the_remote_branches_of_other_names_has_no_undo() {
		for mapping in [
			"+refs/*:refs/*",
			"+refs/heads/*:refs/rem*",
			"+refs/heads/*:refs/*/gone/main",
			"+refs/heads/*:refs/remotes/*",
			"+refs/heads/*:refs/remotes/orig*",
			"refs/heads/main:refs/remotes/gone/main",
		] {
			let sandbox = Sandbox::new();
			let (folder, _) = sandbox.with_remote("wide mapping");
			// a remote branch of no remote, which git removes with a remote that has a mapping to its name
			sandbox.git(&folder, &["update-ref", "refs/remotes/gone/main", "HEAD"]);
			sandbox.git(&folder, &["config", "--add", "remote.origin.fetch", mapping]);
			let mine = sandbox.snapshot(&folder);
			assert_eq!(sandbox.apply(&folder, Sandbox::remove_remote("origin")), Sandbox::no_undo(), "{mapping}");
			assert_eq!(sandbox.listed_remotes(&folder), [], "{mapping}");
			assert_eq!(sandbox.snapshot(&folder), mine, "{mapping}");
			assert_eq!(sandbox.undoable(&folder), Ok(None), "{mapping}");
		}
	}

	#[test]
	fn edit_remote_test_addresses_change_where_the_dialog_changed_them_and_undo_puts_them_back() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("edited");
		let start = sandbox.sorted_settings(&folder);
		let shown = sandbox.listed_remotes(&folder)[0].fetch[0].clone();
		let push = "git@host.example:owner/repo.git";
		// only the address for pushing is new
		assert_eq!(sandbox.apply(&folder, sandbox.edit_remote(&folder, "origin", &shown, Some(push))), Ok(Done::Quietly));
		assert_eq!(sandbox.listed_remotes(&folder), [Remote::of("origin", &[&shown], &[push])]);
		// both change in one step: another address to fetch from, and none of its own for pushing
		let fetch = "https://host.example/owner/repo.git";
		assert_eq!(sandbox.apply(&folder, sandbox.edit_remote(&folder, "origin", fetch, None)), Ok(Done::Quietly));
		assert_eq!(sandbox.listed_remotes(&folder), [Remote::of("origin", &[fetch], &[])]);
		let undone = Ok(Done::Undone(String::from("Edit remote origin")));
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), undone);
		assert_eq!(sandbox.listed_remotes(&folder), [Remote::of("origin", &[&shown], &[push])]);
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), undone);
		assert_eq!(sandbox.sorted_settings(&folder), start);
		// a dialog that is closed as it was opened leaves nothing to undo
		assert_eq!(sandbox.apply(&folder, sandbox.edit_remote(&folder, "origin", &shown, None)), Ok(Done::Quietly));
		assert_eq!(sandbox.undoable(&folder), Ok(None));
		assert_eq!(sandbox.sorted_settings(&folder), start);
	}

	#[test]
	fn edit_remote_test_secret_that_is_in_the_settings_is_never_shown_and_never_lost() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("kept secret", &[("file", b"1\n")]);
		let secret = "https://somebody:HUNTER2@host.example/owner/repo.git";
		sandbox.remote_from_a_terminal(&folder, "origin", secret);
		sandbox.remote_from_a_terminal(&folder, "other", "https://host.example/other.git");
		// a setting whose name says that its value is a secret
		sandbox.git(&folder, &["config", "remote.other.apiToken", "HUNTER3"]);
		sandbox.empty_the_log();
		let start = sandbox.sorted_settings(&folder);
		let shown = "https://somebody:[removed]@host.example/owner/repo.git";
		assert_eq!(sandbox.listed_remotes(&folder)[0], Remote::of("origin", &[shown], &[]));
		// a rename takes the secret along, and an edit beside it leaves it where it is
		assert_eq!(sandbox.apply(&folder, Sandbox::rename_remote("origin", "work")), Ok(Done::Quietly));
		let push = "git@host.example:owner/repo.git";
		assert_eq!(sandbox.apply(&folder, sandbox.edit_remote(&folder, "work", shown, Some(push))), Ok(Done::Quietly));
		assert_eq!(sandbox.text(&folder, &["config", "--get", "remote.work.url"]), secret);
		assert_eq!(sandbox.listed_remotes(&folder)[1], Remote::of("work", &[shown], &[push]));
		// a setting that is a secret by its name moves along with its remote as well
		assert_eq!(sandbox.apply(&folder, Sandbox::rename_remote("other", "third")), Ok(Done::Quietly));
		// every word that the list of what can be undone has for a window
		let past = format!("{:?}", sandbox.open(&folder).past());
		assert!(past.contains("Edit remote work"), "{past}");
		for title in ["Rename remote other to third", "Edit remote work", "Rename remote origin to work"] {
			assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from(title))));
		}
		assert_eq!(sandbox.sorted_settings(&folder), start);
		assert_eq!(sandbox.text(&folder, &["config", "--get", "remote.origin.url"]), secret);
		for hidden in ["HUNTER2", "HUNTER3"] {
			assert!(!sandbox.log_shows(hidden.as_bytes()), "it is shown in the activity log");
			assert!(!past.contains(hidden), "{past}");
			// the undo notes keep what an undo writes back
			assert!(Sandbox::journal_holds(&folder, hidden.as_bytes()), "{hidden}");
		}
	}

	#[test]
	fn remove_remote_test_secret_that_goes_out_of_the_settings_comes_back_to_the_byte_with_undo() {
		let sandbox = Sandbox::new();
		let (folder, elsewhere) = sandbox.with_remote("secret gone");
		// a commit that only a remote branch holds here
		let theirs = sandbox.pushed_from(&elsewhere, "file", "theirs\n");
		sandbox.git(&folder, &["fetch", "--quiet", "origin"]);
		let secret = "https://somebody:HUNTER2@host.example/owner/repo.git";
		sandbox.git(&folder, &["config", "remote.origin.pushurl", secret]);
		sandbox.remote_from_a_terminal(&folder, "work", secret);
		sandbox.remote_from_a_terminal(&folder, "other", "https://host.example/other.git");
		// a setting whose name says that its value is a secret
		sandbox.git(&folder, &["config", "remote.other.apiToken", "HUNTER3"]);
		sandbox.empty_the_log();
		let start = sandbox.remote_state(&folder);
		// git does what it does in a terminal, and each of the three has its undo
		let clean = "https://host.example/clean.git";
		let edit = sandbox.edit_remote(&folder, "work", clean, None);
		assert_eq!(sandbox.apply(&folder, edit), Ok(Done::Quietly));
		assert_eq!(sandbox.text(&folder, &["config", "--get", "remote.work.url"]), clean);
		for name in ["other", "origin"] {
			let removed = sandbox.apply(&folder, Sandbox::remove_remote(name));
			assert!(matches!(removed, Ok(Done::Deleted(_))), "{name}: {removed:?}");
		}
		let names = sandbox.listed_remotes(&folder);
		let names = names.iter().map(|remote| &remote.name).collect::<Vec<_>>();
		assert_eq!(names, ["work"]);
		assert_eq!(sandbox.remote_branches(&folder), "");
		// what the remote branch held is kept for the undo
		sandbox.git(&folder, &["reflog", "expire", "--expire=now", "--all"]);
		sandbox.git(&folder, &["gc", "--quiet", "--prune=now"]);
		let kept = Invocation::git(Effect::Reads, &folder, &["cat-file", "-e"]).operand(theirs);
		assert!(sandbox.run(kept.expect("a name")).succeeded());
		// nothing that a window shows of the three has the password or the token, and the mark stands for each
		let past = format!("{:?}", sandbox.open(&folder).past());
		assert!(past.contains("remote.work.url is https://somebody:[removed]@host.example/owner/repo.git again"), "{past}");
		assert!(past.contains("remote.other.apitoken is [removed] again"), "{past}");
		for title in ["Delete remote origin", "Delete remote other", "Edit remote work"] {
			assert_eq!(sandbox.undoable(&folder), Ok(Some(String::from(title))));
			assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from(title))));
		}
		assert_eq!(sandbox.remote_state(&folder), start);
		assert_eq!(sandbox.undoable(&folder), Ok(None));
		// the log still says which host the address that came back is on
		let written = sandbox.entries().into_iter();
		let mut written = written.filter(|entry| entry.effect == Effect::Writes);
		assert!(written.any(|entry| {
			let address = "remote.work.url 'https://somebody:[removed]@host.example/owner/repo.git'";
			entry.shown().command.ends_with(address) && entry.removed
		}));
		for hidden in ["HUNTER2", "HUNTER3"] {
			assert!(!sandbox.log_shows(hidden.as_bytes()), "it is shown in the activity log");
			assert!(!past.contains(hidden), "{past}");
			assert!(Sandbox::journal_holds(&folder, hidden.as_bytes()), "{hidden}");
		}
	}

	#[test]
	fn remove_remote_test_hook_that_refuses_halfway_leaves_what_undo_can_put_back() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("refusing hook");
		let start = (sandbox.sorted_settings(&folder), sandbox.remote_branches(&folder));
		// a hook that lets no remote branch go, which git asks after it has forgotten what the branches follow
		let script = "while read old new name; do case \"$name\" in refs/remotes/*) exit 1;; esac; done";
		Sandbox::with_hook(&folder, "reference-transaction", script);
		let refused = sandbox.apply(&folder, Sandbox::remove_remote("origin"));
		assert!(matches!(refused, Err(GitError::Refused(_))), "{refused:?}");
		assert_eq!(sandbox.remote_branches(&folder), start.1);
		let halfway = sandbox.sorted_settings(&folder);
		assert_eq!(
			halfway.iter().find(|setting| setting.starts_with("branch.")),
			None,
			"git no longer stops halfway, and this test attacks nothing"
		);
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Delete remote origin"))));
		assert_eq!((sandbox.sorted_settings(&folder), sandbox.remote_branches(&folder)), start);
		assert!(folder.join(".git/hooks/reference-transaction").exists());
	}

	#[test]
	fn add_remote_test_settings_that_somebody_holds_stay_as_they_are_and_so_does_the_lock() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("held");
		let lock = folder.join(".git/config.lock");
		fs::write(&lock, b"held by somebody").expect("the lock is written");
		let start = (sandbox.sorted_settings(&folder), sandbox.remote_branches(&folder));
		for action in [
			Sandbox::add_remote("second", "../second.git"),
			sandbox.edit_remote(&folder, "origin", "../edited.git", Some("../pushed.git")),
			Sandbox::rename_remote("origin", "upstream"),
			Sandbox::remove_remote("origin"),
		] {
			let refused = sandbox.apply(&folder, action.clone());
			assert!(matches!(refused, Err(GitError::Refused(_))), "{action:?}: {refused:?}");
			assert_eq!((sandbox.sorted_settings(&folder), sandbox.remote_branches(&folder)), start, "{action:?}");
		}
		assert_eq!(fs::read(&lock).expect("still there"), b"held by somebody");
		assert_eq!(sandbox.undoable(&folder), Ok(None));
	}

	#[test]
	fn put_remotes_back_test_undo_is_refused_and_changes_nothing_when_something_changed_since() {
		type Asked<'action> = &'action dyn Fn(&Sandbox, &Path) -> Action;
		let add: Asked = &|_, _| Sandbox::add_remote("second", "../since.git");
		let edit: Asked = &|sandbox, folder| sandbox.edit_remote(folder, "origin", "../edited.git", None);
		let rename: Asked = &|_, _| Sandbox::rename_remote("origin", "upstream");
		let remove: Asked = &|_, _| Sandbox::remove_remote("origin");
		// two addresses that differ in nothing but the token
		let add_with_a_token: Asked =
			&|_, _| Sandbox::add_remote("second", "https://somebody:HUNTER2@host.example/owner/repo.git");
		let edit_with_a_token: Asked = &|sandbox, folder| {
			let address = "https://somebody:HUNTER2@host.example/owner/repo.git";
			sandbox.edit_remote(folder, "origin", address, None)
		};
		let cases: [(Asked, &str, &[&'static str]); 13] = [
			(
				add_with_a_token,
				"Add remote second",
				&["config", "remote.second.url", "https://somebody:HUNTER3@host.example/owner/repo.git"],
			),
			(
				edit_with_a_token,
				"Edit remote origin",
				&["config", "remote.origin.url", "https://somebody:HUNTER3@host.example/owner/repo.git"],
			),
			(add, "Add remote second", &["config", "remote.second.url", "../moved.git"]),
			(add, "Add remote second", &["fetch", "--quiet", "second"]),
			// a setting of the remote that the action never wrote would be all that is left of the remote
			(add, "Add remote second", &["config", "remote.second.prune", "true"]),
			(edit, "Edit remote origin", &["config", "remote.origin.url", "../again.git"]),
			(rename, "Rename remote origin to upstream", &["update-ref", "refs/remotes/upstream/new", "HEAD"]),
			(rename, "Rename remote origin to upstream", &["remote", "add", "origin", "../other.git"]),
			(rename, "Rename remote origin to upstream", &["config", "branch.main.remote", "elsewhere"]),
			(remove, "Delete remote origin", &["remote", "add", "origin", "../other.git"]),
			(remove, "Delete remote origin", &["remote", "add", "Origin", "../other.git"]),
			(remove, "Delete remote origin", &["config", "branch.main.remote", "elsewhere"]),
			// a remote branch that is back as it was is no change, and one that is something else is
			(remove, "Delete remote origin", &["update-ref", "refs/remotes/origin/main", "HEAD^{tree}"]),
		];
		for (action, title, since) in cases {
			let sandbox = Sandbox::new();
			let (folder, _) = sandbox.with_remote("since");
			let done = sandbox.apply(&folder, action(&sandbox, &folder));
			assert!(done.is_ok(), "{title}: {done:?}");
			sandbox.git(&folder, since);
			let left = (sandbox.sorted_settings(&folder), sandbox.remote_branches(&folder));
			assert_eq!(
				sandbox.apply(&folder, Action::Undo(None)),
				Err(GitError::UndoStale(String::from(title))),
				"{since:?}"
			);
			assert_eq!((sandbox.sorted_settings(&folder), sandbox.remote_branches(&folder)), left, "{title} {since:?}");
			// an entry that can never be undone again stands in the way of nothing
			assert_eq!(sandbox.undoable(&folder), Ok(None), "{title}");
		}
	}

	#[test]
	fn put_remotes_back_test_action_that_never_finished_is_reported_and_never_guessed() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("killed");
		let repository = sandbox.open(&folder);
		let journal = Journal::new(&folder.join(".git"));
		let title = String::from("Delete remote origin");
		let names = [b"origin".to_vec()];
		// the app is killed before git did anything, which leaves an entry and no change
		let before = smol::block_on(repository.remote_state(&names, true)).expect("a state");
		journal.begin(Kind::Deleted, title.clone(), before.clone()).expect("written");
		assert_eq!(smol::block_on(repository.undone()), Ok(None));
		assert_eq!(sandbox.undoable(&folder), Ok(None));
		// the app is killed after git was done, which leaves an entry that doesn't say what happened
		journal.begin(Kind::Deleted, title.clone(), before).expect("written");
		sandbox.git(&folder, &["remote", "remove", "origin"]);
		let left = (sandbox.sorted_settings(&folder), sandbox.remote_branches(&folder));
		assert_eq!(smol::block_on(repository.undone()), Err(GitError::UndoInterrupted(title)));
		assert_eq!((sandbox.sorted_settings(&folder), sandbox.remote_branches(&folder)), left);
	}

	#[test]
	fn put_remotes_back_test_undo_that_a_hook_stops_leaves_no_pointer_to_a_branch_that_is_not_there() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("stopped undo");
		sandbox.git(&folder, &["remote", "set-head", "origin", "main"]);
		sandbox.git(&folder, &["update-ref", "refs/remotes/origin/topic", "HEAD"]);
		let start = sandbox.remote_state(&folder);
		let removed = sandbox.apply(&folder, Sandbox::remove_remote("origin"));
		assert!(matches!(removed, Ok(Done::Deleted(_))), "{removed:?}");
		// a hook that lets one of the two remote branches not come back, and the other
		let script = "while read old new name; do case \"$name\" in refs/remotes/origin/topic) exit 1;; esac; done";
		Sandbox::with_hook(&folder, "reference-transaction", script);
		let refused = sandbox.apply(&folder, Action::Undo(None));
		assert!(matches!(refused, Err(GitError::Refused(_))), "{refused:?}");
		// a pointer that leads nowhere is in no list of git, so nothing would ever notice it or take it away
		let pointer = ["symbolic-ref", "--quiet", "refs/remotes/origin/HEAD"];
		let pointer = sandbox.run(Invocation::git(Effect::Reads, &folder, &pointer));
		assert_eq!(pointer.output, b"");
		let listed = smol::block_on(sandbox.open(&folder).references());
		assert!(listed.is_ok(), "{listed:?}");
		// half of the remote branches would look like a remote that lost the others
		assert_eq!(sandbox.remote_branches(&folder), "");
		// the settings that this try wrote back are no change by somebody else, so the next try brings back the
		// remote branches too, which nothing else would
		fs::remove_file(folder.join(".git/hooks/reference-transaction")).expect("the hook goes");
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Delete remote origin"))));
		assert_eq!(sandbox.remote_state(&folder), start);
		assert_eq!(sandbox.undoable(&folder), Ok(None));
	}

	#[test]
	fn put_remotes_back_test_mark_that_an_older_version_wrote_for_a_secret_is_never_written_back() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("marked");
		let repository = sandbox.open(&folder);
		let names = [b"origin".to_vec()];
		let now = smol::block_on(repository.remote_state(&names, false)).expect("a state");
		// an entry as a build before 2026-12-28 wrote it, which says the address was another one, of which only the
		// mark of its secret is known
		let mut before = now.clone();
		let State::Remotes { settings, .. } = &mut before else { panic!("the state of a remote") };
		let address = settings.iter_mut().find(|setting| setting.name == b"remote.origin.url").expect("the address");
		address.value = b"https://somebody:[removed]@host.example/repo.git".to_vec();
		address.secret = Some(0);
		let journal = Journal::new(&folder.join(".git"));
		let title = String::from("Edit remote origin");
		let entry = journal.begin(Kind::Configured, title.clone(), before);
		journal.finish(entry.expect("written"), now).expect("written");
		let start = sandbox.sorted_settings(&folder);
		assert_eq!(smol::block_on(repository.undone()), Err(GitError::SecretNotKept(title)));
		assert_eq!(sandbox.sorted_settings(&folder), start);
		// it stands in the way of no older action
		assert_eq!(sandbox.undoable(&folder), Ok(None));
	}

	#[test]
	fn remove_remote_test_sha256_and_a_linked_working_tree_without_a_branch_in_the_middle_of_a_merge() {
		let sandbox = Sandbox::new();
		let (remote, folder) = (sandbox.root().join("long.git"), sandbox.root().join("long"));
		for (folder, options) in [
			(&remote, &["init", "--quiet", "--bare", "--initial-branch=main", "--object-format=sha256"][..]),
			(&folder, &["init", "--quiet", "--initial-branch=main", "--object-format=sha256"]),
		] {
			fs::create_dir(folder).expect("a new folder");
			sandbox.git(folder, options);
		}
		sandbox.commit(&folder, "file", "base\n");
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "other"]);
		sandbox.commit(&folder, "file", "theirs\n");
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		sandbox.commit(&folder, "file", "ours\n");
		sandbox.remote_from_a_terminal(&folder, "origin", "../long.git");
		sandbox.git(&folder, &["push", "--quiet", "--set-upstream", "origin", "main", "other"]);
		let linked = sandbox.root().join("long linked");
		let add = ["worktree", "add", "--quiet", "--detach"];
		let add = Invocation::git(Effect::Writes, &folder, &add).operand(&linked);
		assert!(sandbox.run(add.expect("a name")).succeeded());
		let merge = Invocation::git(Effect::Writes, &linked, &["merge", "other"]);
		assert!(!sandbox.run(merge).succeeded(), "the two sides are in conflict");
		let state = || {
			(
				sandbox.sorted_settings(&folder),
				sandbox.remote_branches(&folder),
				sandbox.text(&linked, &["rev-parse", "MERGE_HEAD"]),
				sandbox.snapshot(&linked),
			)
		};
		let start = state();
		let commit = start.1.split('=').nth(1).expect("a commit");
		assert_eq!(commit.len(), 64, "{}", start.1);
		let opened = Repository::open(&linked, Arc::clone(sandbox.runner()), &[]);
		let repository = smol::block_on(opened).expect("opens");
		let removed = smol::block_on(repository.apply(Sandbox::remove_remote("origin")));
		assert!(matches!(removed, Ok(Done::Deleted(_))), "{removed:?}");
		assert_eq!(sandbox.remote_branches(&folder), "");
		assert_eq!(
			smol::block_on(repository.apply(Action::Undo(None))),
			Ok(Done::Undone(String::from("Delete remote origin")))
		);
		assert_eq!(state(), start);
	}

	#[test]
	fn edit_remote_test_address_that_changed_since_the_dialog_was_opened_comes_back_with_the_undo() {
		let changes: [&[&'static str]; 2] =
			[&["config", "remote.origin.url", "../moved.git"], &["config", "remote.origin.pushurl", "../terminal.git"]];
		for since in changes {
			let sandbox = Sandbox::new();
			let (folder, _) = sandbox.with_remote("stale dialog");
			let shown = sandbox.listed_remotes(&folder)[0].fetch[0].clone();
			// two dialogs are open, one to add an address for pushing and one to change the address
			let asked = [
				sandbox.edit_remote(&folder, "origin", &shown, Some("../pushed.git")),
				sandbox.edit_remote(&folder, "origin", "../edited.git", None),
			];
			// and then a terminal changes what both of them still show
			sandbox.git(&folder, since);
			let start = sandbox.sorted_settings(&folder);
			for edit in asked {
				assert_eq!(sandbox.apply(&folder, edit.clone()), Ok(Done::Quietly));
				assert_ne!(sandbox.sorted_settings(&folder), start, "{since:?} {edit:?}");
				// the undo knows what was there, and not what the dialog showed
				assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Edit remote origin"))));
				assert_eq!(sandbox.sorted_settings(&folder), start, "{since:?} {edit:?}");
			}
		}
	}

	#[test]
	fn edit_remote_test_remote_with_several_addresses_keeps_each_one_unless_all_for_pushing_go() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("several");
		for address in ["../one.git", "../two.git"] {
			sandbox.git(&folder, &["config", "--add", "remote.origin.pushurl", address]);
		}
		// git gives a remote one address in place of the one it has, and nobody picks which of several goes
		// the address for pushing is asked for first, so git says no before the other one is written
		let start = sandbox.sorted_settings(&folder);
		let both = sandbox.edit_remote(&folder, "origin", "../edited.git", Some("../edited.git"));
		let refused = sandbox.apply(&folder, both);
		assert!(matches!(refused, Err(GitError::Refused(_))), "{refused:?}");
		assert_eq!(sandbox.sorted_settings(&folder), start);
		sandbox.git(&folder, &["config", "--add", "remote.origin.url", "../second.git"]);
		let in_order = ["config", "--get-all", "remote.origin.pushurl"];
		let start = (sandbox.sorted_settings(&folder), sandbox.text(&folder, &in_order));
		let first = sandbox.listed_remotes(&folder)[0].fetch[0].clone();
		for edit in [
			sandbox.edit_remote(&folder, "origin", "../edited.git", Some("../one.git")),
			sandbox.edit_remote(&folder, "origin", &first, Some("../edited.git")),
		] {
			let refused = sandbox.apply(&folder, edit.clone());
			assert!(matches!(refused, Err(GitError::Refused(_))), "{edit:?}: {refused:?}");
			assert_eq!(sandbox.sorted_settings(&folder), start.0, "{edit:?}");
		}
		assert_eq!(sandbox.undoable(&folder), Ok(None));
		// without an address of its own for pushing all of them go
		assert_eq!(sandbox.apply(&folder, sandbox.edit_remote(&folder, "origin", &first, None)), Ok(Done::Quietly));
		let several = [Remote::of("origin", &[&first, "../second.git"], &[])];
		assert_eq!(sandbox.listed_remotes(&folder), several);
		// git takes the one address for pushing and then refuses to replace the several others, and the half
		// that it wrote can be taken back
		let both = sandbox.edit_remote(&folder, "origin", "../edited.git", Some("../pushed.git"));
		let refused = sandbox.apply(&folder, both);
		assert!(matches!(refused, Err(GitError::Refused(_))), "{refused:?}");
		assert_eq!(sandbox.listed_remotes(&folder), [Remote::of("origin", &[&first, "../second.git"], &["../pushed.git"])]);
		let undone = Ok(Done::Undone(String::from("Edit remote origin")));
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), undone);
		assert_eq!(sandbox.listed_remotes(&folder), several);
		// and the addresses for pushing come back in their order
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), undone);
		assert_eq!((sandbox.sorted_settings(&folder), sandbox.text(&folder, &in_order)), start);
	}

	#[test]
	fn rename_remote_test_remote_that_shares_the_folder_of_its_branches_with_another_has_no_undo() {
		let shared = || {
			let sandbox = Sandbox::new();
			let (folder, _) = sandbox.with_remote("shared folder");
			// written into the settings by hand or by an older git, which let a remote keep its branches inside
			// the folder of another one
			for (setting, value) in [
				("remote.origin/fork.url", "../shared folder.git"),
				("remote.origin/fork.fetch", "+refs/heads/*:refs/remotes/origin/fork/*"),
			] {
				sandbox.git(&folder, &["config", setting, value]);
			}
			sandbox.git(&folder, &["fetch", "--quiet", "origin/fork"]);
			// and two remotes whose names this disk takes for one
			for name in ["mirror", "MIRROR"] {
				sandbox.remote_from_a_terminal(&folder, name, "../shared folder.git");
			}
			(sandbox, folder)
		};
		// git takes the branches of the other remote along, and an undo could not tell them apart again
		for action in [
			Sandbox::rename_remote("origin", "upstream"),
			Sandbox::remove_remote("origin"),
			Sandbox::rename_remote("origin/fork", "fork"),
			Sandbox::remove_remote("origin/fork"),
			Sandbox::rename_remote("mirror", "copy"),
			Sandbox::remove_remote("MIRROR"),
		] {
			let (sandbox, folder) = shared();
			let mine = sandbox.snapshot(&folder);
			assert_eq!(sandbox.apply(&folder, action.clone()), Sandbox::no_undo(), "{action:?}");
			assert_eq!(sandbox.snapshot(&folder), mine, "{action:?}");
			assert_eq!(sandbox.undoable(&folder), Ok(None), "{action:?}");
		}
		// an address is no remote branch, and its undo is the usual one
		let (sandbox, folder) = shared();
		let start = sandbox.remote_state(&folder);
		assert!(start.1.contains("refs/remotes/origin/fork/main"), "{}", start.1);
		let edit = sandbox.edit_remote(&folder, "origin/fork", "../edited.git", None);
		assert_eq!(sandbox.apply(&folder, edit), Ok(Done::Quietly));
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Edit remote origin/fork"))));
		assert_eq!(sandbox.remote_state(&folder), start);
	}

	#[test]
	fn remove_remote_test_remote_branch_that_is_no_commit_comes_back_after_a_cleanup() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("tag among branches");
		sandbox.git(&folder, &["tag", "--annotate", "--message=words", "v1"]);
		let tag = sandbox.text(&folder, &["rev-parse", "v1"]);
		// a mapping can bring the tags of a remote in among its remote branches, where nothing else holds them
		let among = Invocation::git(Effect::Writes, &folder, &["update-ref"])
			.operand("refs/remotes/origin/tags/v1")
			.and_then(|among| among.operand(tag));
		assert!(sandbox.run(among.expect("names")).succeeded());
		sandbox.git(&folder, &["tag", "--delete", "v1"]);
		let start = sandbox.remote_state(&folder);
		for (action, title) in sandbox.every_kind(&folder) {
			let done = sandbox.apply(&folder, action);
			assert!(done.is_ok(), "{title}: {done:?}");
			// after a remove nothing but the app holds the tag
			sandbox.git(&folder, &["gc", "--quiet", "--prune=now"]);
			assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from(title))));
			assert_eq!(sandbox.remote_state(&folder), start, "{title}");
		}
	}

	#[test]
	fn remove_remote_test_setting_without_a_value_comes_back_as_the_yes_it_means() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("without a value");
		// git reads a name without a value as a switch that is on, and has no way to write it like that
		let config = folder.join(".git/config");
		let mut settings = fs::read_to_string(&config).expect("readable");
		settings.push_str("[remote \"origin\"]\n\tprune\n");
		fs::write(&config, settings).expect("written");
		let switch = ["config", "--local", "--type=bool", "--get", "remote.origin.prune"];
		assert_eq!(sandbox.text(&folder, &switch), "true");
		let removed = sandbox.apply(&folder, Sandbox::remove_remote("origin"));
		assert!(matches!(removed, Ok(Done::Deleted(_))), "{removed:?}");
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Delete remote origin"))));
		assert_eq!(sandbox.text(&folder, &switch), "true");
	}

	#[test]
	fn rename_remote_test_before_the_first_commit_every_change_of_a_remote_can_be_taken_back() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("no commit yet");
		sandbox.remote_from_a_terminal(&folder, "origin", "../nowhere.git");
		// what a clone of an empty repository says about the branch that has no commit yet
		sandbox.git(&folder, &["config", "branch.main.remote", "origin"]);
		sandbox.git(&folder, &["config", "branch.main.merge", "refs/heads/main"]);
		let start = (sandbox.remote_state(&folder), sandbox.snapshot(&folder));
		for (action, title) in sandbox.every_kind(&folder) {
			let done = sandbox.apply(&folder, action);
			assert!(done.is_ok(), "{title}: {done:?}");
			assert_ne!(sandbox.remote_state(&folder), start.0, "{title}");
			assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from(title))));
			assert_eq!((sandbox.remote_state(&folder), sandbox.snapshot(&folder)), start, "{title}");
		}
	}

	#[test]
	fn put_remotes_back_test_undo_while_somebody_holds_the_settings_changes_nothing_and_works_later() {
		for kind in 0..4 {
			let sandbox = Sandbox::new();
			let (folder, _) = sandbox.with_remote("held undo");
			sandbox.git(&folder, &["remote", "set-head", "origin", "main"]);
			let start = sandbox.remote_state(&folder);
			let (action, title) = sandbox.every_kind(&folder)[kind].clone();
			let done = sandbox.apply(&folder, action);
			assert!(done.is_ok(), "{title}: {done:?}");
			let left = sandbox.remote_state(&folder);
			let lock = folder.join(".git/config.lock");
			fs::write(&lock, b"held by somebody").expect("the lock is written");
			let refused = sandbox.apply(&folder, Action::Undo(None));
			assert!(matches!(refused, Err(GitError::Refused(_))), "{title}: {refused:?}");
			assert_eq!(sandbox.remote_state(&folder), left, "{title}");
			assert_eq!(fs::read(&lock).expect("still there"), b"held by somebody");
			// the entry is not spent on a try that changed nothing
			fs::remove_file(&lock).expect("somebody lets go");
			assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from(title))));
			assert_eq!(sandbox.remote_state(&folder), start, "{title}");
		}
	}

	#[test]
	fn put_remotes_back_test_undo_that_stops_at_any_command_leaves_the_settings_as_they_were_or_are() {
		let mut ran_to_its_end = false;
		for stops_at in 1..40 {
			let sandbox = Sandbox::with_program(Sandbox::STOPS_AT_A_COMMAND);
			let (folder, _) = sandbox.with_remote("stopped anywhere");
			let start = sandbox.sorted_settings(&folder);
			let edit = sandbox.edit_remote(&folder, "origin", "../edited.git", None);
			assert_eq!(sandbox.apply(&folder, edit), Ok(Done::Quietly));
			let edited = sandbox.sorted_settings(&folder);
			let (undone, was_stopped) = sandbox.undo_stopped_at(&folder, stops_at);
			let now = sandbox.sorted_settings(&folder);
			match undone {
				Ok(done) => {
					assert_eq!(done, Done::Undone(String::from("Edit remote origin")));
					assert_eq!(now, start, "stopped at {stops_at}");
				}
				// a remote that an undo leaves without its address fetches from nowhere
				Err(_) => assert!(now == edited || now == start, "stopped at {stops_at}: {now:?}"),
			}
			if !was_stopped {
				ran_to_its_end = true;
				break;
			}
		}
		assert!(ran_to_its_end, "the undo needs more commands than this tried");
	}

	#[test]
	fn put_remotes_back_test_undo_that_stops_at_any_command_is_finished_by_the_next_try() {
		for kind in 0..4 {
			let sandbox = Sandbox::with_program(Sandbox::STOPS_AT_A_COMMAND);
			let (folder, _) = sandbox.with_remote("stopped and tried again");
			sandbox.git(&folder, &["remote", "set-head", "origin", "main"]);
			sandbox.git(&folder, &["config", "remote.pushDefault", "origin"]);
			// a setting with several values goes back in as many commands
			let pulls = "+refs/pull/*/head:refs/remotes/origin/pr/*";
			sandbox.git(&folder, &["config", "--add", "remote.origin.fetch", pulls]);
			let start = sandbox.remote_state(&folder);
			let mut ran_to_its_end = false;
			for stops_at in 1..60 {
				let (action, title) = sandbox.every_kind(&folder)[kind].clone();
				let done = sandbox.apply(&folder, action);
				assert!(done.is_ok(), "{title}: {done:?}");
				let undone = Ok(Done::Undone(String::from(title)));
				let (stopped, was_stopped) = sandbox.undo_stopped_at(&folder, stops_at);
				// what the try that stopped has put back is the undo's own doing, and no change by somebody else
				if stopped.is_err() {
					assert_eq!(sandbox.apply(&folder, Action::Undo(None)), undone, "{title} stopped at {stops_at}: {stopped:?}");
				} else {
					assert_eq!(stopped, undone, "{title} stopped at {stops_at}");
				}
				assert_eq!(sandbox.remote_state(&folder), start, "{title} stopped at {stops_at}");
				if !was_stopped {
					ran_to_its_end = true;
					break;
				}
			}
			assert!(ran_to_its_end, "the undo needs more commands than this tried");
		}
	}

	#[test]
	fn put_remotes_back_test_address_for_pushing_that_somebody_took_out_since_stays_out() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("taken out");
		for address in ["../one.git", "../two.git"] {
			let add = ["config", "--add", "remote.origin.pushurl", address];
			sandbox.git(&folder, &add);
		}
		// the dialog shows the first address for pushing, so only the other address is edited
		let edit = sandbox.edit_remote(&folder, "origin", "../edited.git", Some("../one.git"));
		let edited = sandbox.apply(&folder, edit);
		assert_eq!(edited, Ok(Done::Quietly));
		sandbox.git(&folder, &["config", "--unset", "remote.origin.pushurl", "two"]);
		let start = sandbox.remote_state(&folder);
		assert_eq!(
			sandbox.apply(&folder, Action::Undo(None)),
			Err(GitError::UndoStale(String::from("Edit remote origin")))
		);
		assert_eq!(sandbox.remote_state(&folder), start);
	}

	#[test]
	fn put_remotes_back_test_accent_of_two_signs_in_what_a_branch_follows_comes_back_as_it_was() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("accent");
		let theirs = "refs/remotes/origin/cafe\u{301}";
		sandbox.git(&folder, &["config", "core.precomposeUnicode", "false"]);
		sandbox.set(&folder, "branch.main.merge", "refs/heads/cafe\u{301}");
		sandbox.git(&folder, &["update-ref", theirs, "HEAD"]);
		sandbox.git(&folder, &["symbolic-ref", "refs/remotes/origin/HEAD", theirs]);
		sandbox.git(&folder, &["pack-refs", "--all"]);
		// git writes this into every new repository on a mac
		sandbox.git(&folder, &["config", "core.precomposeUnicode", "true"]);
		let head = || fs::read_to_string(folder.join(".git/refs/remotes/origin/HEAD"));
		let (start, pointer) = (sandbox.sorted_settings(&folder), head().expect("a pointer"));
		assert!(pointer.contains(theirs), "{pointer}");
		let removed = sandbox.apply(&folder, Sandbox::remove_remote("origin"));
		assert!(matches!(removed, Ok(Done::Deleted(_))), "{removed:?}");
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Delete remote origin"))));
		assert_eq!(sandbox.sorted_settings(&folder), start);
		assert_eq!(head().expect("a pointer"), pointer);
	}

	#[test]
	fn rename_remote_test_name_with_remote_branches_left_behind_has_no_undo_for_a_rename_but_for_an_add() {
		let sandbox = Sandbox::new();
		let (folder, elsewhere) = sandbox.with_remote("left behind");
		sandbox.pushed_from(&elsewhere, "file", "theirs\n");
		// remote branches that a remote left behind which is gone
		sandbox.git(&folder, &["update-ref", "refs/remotes/gone/main", "HEAD"]);
		sandbox.git(&folder, &["pack-refs", "--all"]);
		sandbox.git(&folder, &["fetch", "--quiet", "origin"]);
		let start = sandbox.remote_state(&folder);
		// a new remote of the name takes them for its own, as it does for git, and its undo leaves them there
		assert_eq!(sandbox.apply(&folder, Sandbox::add_remote("gone", "../left behind.git")), Ok(Done::Quietly));
		assert_eq!(sandbox.remote_branches(&folder), start.1);
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Add remote gone"))));
		assert_eq!(sandbox.remote_state(&folder), start);
		// git puts the remote branches of a renamed remote among them, and an undo would move all of them
		sandbox.git(&folder, &["update-ref", "-d", "refs/remotes/gone/main"]);
		sandbox.git(&folder, &["update-ref", "refs/remotes/gone/old", "HEAD"]);
		assert_eq!(sandbox.apply(&folder, Sandbox::rename_remote("origin", "gone")), Sandbox::no_undo());
		let branches = sandbox.remote_branches(&folder);
		assert!(branches.contains("refs/remotes/gone/main="), "{branches}");
		assert!(branches.contains("refs/remotes/gone/old="), "{branches}");
		assert_eq!(sandbox.undoable(&folder), Ok(None));
	}

	#[test]
	fn remove_remote_test_mapping_to_another_name_in_a_file_that_the_settings_include_has_no_undo() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("included mapping");
		let included = format!("[remote \"origin\"]\n\tfetch = {}\n", Sandbox::MIRRORED);
		fs::write(folder.join(".git/more"), included).expect("written");
		sandbox.git(&folder, &["config", "include.path", "more"]);
		sandbox.says_what_is_mirrored_is_gone(&folder);
	}

	#[test]
	fn remove_remote_test_mapping_to_another_name_in_my_own_settings_has_no_undo() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("my own mapping");
		let mine = ["config", "--global", "--add", "remote.origin.fetch"];
		sandbox.git(&folder, &[&mine[..], &[Sandbox::MIRRORED]].concat());
		sandbox.says_what_is_mirrored_is_gone(&folder);
	}

	#[test]
	fn remove_remote_test_branch_that_uses_an_address_with_a_password_stands_in_the_way_of_nothing() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("address of a branch");
		// git takes an address where a branch names its remote, and it is the name of no remote
		let address = "https://somebody:HUNTER2@host.example/owner/repo.git";
		let of_another = ["branch.topic.remote", "branch.topic.pushremote", "remote.pushdefault"];
		for setting in of_another {
			sandbox.git(&folder, &["config", setting, address]);
		}
		sandbox.empty_the_log();
		let start = sandbox.remote_state(&folder);
		let removed = sandbox.apply(&folder, Sandbox::remove_remote("origin"));
		assert!(matches!(removed, Ok(Done::Deleted(_))), "{removed:?}");
		assert_eq!(sandbox.listed_remotes(&folder), []);
		for setting in of_another {
			assert_eq!(sandbox.text(&folder, &["config", "--local", "--get", setting]), address);
		}
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Delete remote origin"))));
		assert_eq!(sandbox.remote_state(&folder), start);
		assert!(!sandbox.log_shows(b"HUNTER2"), "it is shown in the activity log");
		// the undo notes keep what the branches say in full
		assert!(Sandbox::journal_holds(&folder, address.as_bytes()));
	}

	#[test]
	fn put_remotes_back_test_fetch_after_an_edit_leaves_the_edit_to_be_undone_and_what_was_fetched() {
		let sandbox = Sandbox::new();
		let (folder, elsewhere) = sandbox.with_remote("fetched since");
		let start = sandbox.sorted_settings(&folder);
		let shown = sandbox.listed_remotes(&folder)[0].fetch[0].clone();
		assert_eq!(
			sandbox.apply(&folder, sandbox.edit_remote(&folder, "origin", &shown, Some("../pushed.git"))),
			Ok(Done::Quietly)
		);
		// to change an address and then fetch is the usual order, and an edit is about no remote branch
		let theirs = sandbox.pushed_from(&elsewhere, "file", "theirs\n");
		sandbox.git(&folder, &["fetch", "--quiet", "origin"]);
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Edit remote origin"))));
		assert_eq!(sandbox.sorted_settings(&folder), start);
		assert_eq!(sandbox.text(&folder, &["rev-parse", "refs/remotes/origin/main"]), theirs);
	}

	#[test]
	fn put_remotes_back_test_branch_that_follows_the_remote_since_an_edit_leaves_the_edit_to_be_undone() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("followed since");
		let start = sandbox.sorted_settings(&folder);
		let edit = sandbox.edit_remote(&folder, "origin", "../edited.git", None);
		assert_eq!(sandbox.apply(&folder, edit), Ok(Done::Quietly));
		// what the first push of a new branch writes, which is the address of no remote
		sandbox.git(&folder, &["config", "branch.topic.remote", "origin"]);
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Edit remote origin"))));
		let mut expected = start;
		expected.push(String::from("branch.topic.remote\norigin"));
		expected.sort();
		assert_eq!(sandbox.sorted_settings(&folder), expected);
	}

	#[test]
	fn put_remotes_back_test_branch_that_follows_another_remote_since_stands_in_the_way_of_no_undo() {
		for kind in 0..4 {
			let sandbox = Sandbox::new();
			let (folder, _) = sandbox.with_remote("another followed since");
			sandbox.remote_from_a_terminal(&folder, "other", "../another followed since.git");
			sandbox.git(&folder, &["fetch", "--quiet", "other"]);
			let start = sandbox.remote_state(&folder);
			let (action, title) = sandbox.every_kind(&folder)[kind].clone();
			let done = sandbox.apply(&folder, action);
			assert!(done.is_ok(), "{title}: {done:?}");
			// what a new branch says about a remote that the action was not about is nothing that the action left
			// behind, and nothing that its undo writes
			sandbox.git(&folder, &["branch", "--quiet", "--track", "topic", "other/main"]);
			assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from(title))));
			let mut expected = start.0;
			expected.push(String::from("branch.topic.merge\nrefs/heads/main"));
			expected.push(String::from("branch.topic.remote\nother"));
			expected.sort();
			assert_eq!(sandbox.remote_state(&folder), (expected, start.1), "{title}");
		}
	}

	#[test]
	fn put_remotes_back_test_branch_that_follows_the_renamed_remote_since_follows_it_under_its_old_name() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("renamed and followed");
		let start = sandbox.remote_state(&folder);
		assert_eq!(sandbox.apply(&folder, Sandbox::rename_remote("origin", "upstream")), Ok(Done::Quietly));
		sandbox.git(&folder, &["branch", "--quiet", "--track", "topic", "upstream/main"]);
		assert_eq!(
			sandbox.apply(&folder, Action::Undo(None)),
			Ok(Done::Undone(String::from("Rename remote origin to upstream")))
		);
		// git takes the branch along with the remote, as it does for a rename in a terminal
		let mut expected = start.0;
		expected.push(String::from("branch.topic.merge\nrefs/heads/main"));
		expected.push(String::from("branch.topic.remote\norigin"));
		expected.sort();
		assert_eq!(sandbox.remote_state(&folder), (expected, start.1));
	}

	#[test]
	fn remotes_test_every_remote_is_listed_with_its_addresses_and_without_its_secrets() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("listed");
		sandbox.remote_from_a_terminal(&folder, "origin", "https://host.example/owner/repo.git");
		sandbox.remote_from_a_terminal(&folder, "team/fork.v2", "/a folder/with a space.git");
		for (setting, value) in [
			("remote.origin.url", "git@mirror.example:owner/repo.git"),
			("remote.origin.pushurl", "https://ghp_HUNTER2abcdefghijklmnopqrstuvwxyz@host.example/owner/repo.git"),
			("remote.origin.pushurl", "https://somebody:HUNTER2@host.example/owner/repo.git"),
			// a remote without an address is still one, and these two are none
			("remote.only-settings.prune", "true"),
			("remote.pushDefault", "origin"),
			("branch.main.remote", "nowhere"),
		] {
			sandbox.git(&folder, &["config", "--add", setting, value]);
		}
		let bytes = OsString::from_vec(b"\xFF".to_vec());
		let add = Invocation::git(Effect::Writes, &folder, &["remote", "add"])
			.operand(&bytes)
			.and_then(|add| add.operand(OsString::from_vec(b"../caf\xE9.git".to_vec())));
		assert!(sandbox.run(add.expect("names")).succeeded());
		sandbox.empty_the_log();
		let origin = Remote::of(
			"origin",
			&["https://host.example/owner/repo.git", "git@mirror.example:owner/repo.git"],
			&["https://[removed]@host.example/owner/repo.git", "https://somebody:[removed]@host.example/owner/repo.git"],
		);
		let no_text = Remote { name: bytes, fetch: vec![String::from("../caf\u{fffd}.git")], push: Vec::new() };
		assert_eq!(
			sandbox.listed_remotes(&folder),
			[
				Remote::of("only-settings", &[], &[]),
				origin,
				Remote::of("team/fork.v2", &["/a folder/with a space.git"], &[]),
				no_text,
			]
		);
		assert!(!sandbox.log_shows(b"HUNTER2"), "it is shown in the activity log");
		assert!(sandbox.log_holds(b"host.example"), "the list is logged");
	}

	#[test]
	fn parse_test_malformed_and_random_lists_never_panic_and_never_show_a_secret() {
		assert_eq!(Remote::parse(b""), []);
		assert_eq!(Remote::parse(b"\0\0\n\0remote.\0remote..url\nx\0remote.url\nx\0"), []);
		// a setting without a value, a name with dots, line feeds in a value and an address that is empty, which
		// git takes for none
		assert_eq!(
			Remote::parse(b"remote.a.b.prune\0remote.a.b.url\none\ntwo\0remote.a.pushurl\n\0"),
			[Remote::of("a", &[], &[]), Remote::of("a.b", &["one\ntwo"], &[])]
		);
		let secret = b"\0remote.x.url\nhttps://somebody:HUNTER2@host.example/repo.git\0";
		let mut random = Random(97);
		for _ in 0..5000 {
			let length = random.next() as usize % 40;
			let mut listing = random.bytes(b"remot.branch\n/:@-", length);
			listing.extend_from_slice(secret);
			let length = random.next() as usize % 40;
			listing.extend(random.bytes(b"remote.ul\0\n:/@", length));
			let remotes = Remote::parse(&listing);
			let found = remotes.iter().find(|remote| remote.name == "x");
			assert_eq!(
				found.map(|remote| &remote.fetch[..]),
				Some(&[String::from("https://somebody:[removed]@host.example/repo.git")][..]),
				"{:?}",
				String::from_utf8_lossy(&listing)
			);
		}
	}

	#[test]
	fn put_remotes_back_test_what_uses_a_new_remote_since_is_not_left_with_a_remote_that_is_gone() {
		for since in ["branch.main.pushRemote", "remote.pushDefault"] {
			let sandbox = Sandbox::new();
			let (folder, _) = sandbox.with_remote("used since");
			assert_eq!(sandbox.apply(&folder, Sandbox::add_remote("fork", "../used since.git")), Ok(Done::Quietly));
			sandbox.git(&folder, &["config", since, "fork"]);
			let left = sandbox.sorted_settings(&folder);
			// a push would go to a remote that is not there anymore, where git's own removal takes the setting along
			assert_eq!(
				sandbox.apply(&folder, Action::Undo(None)),
				Err(GitError::UndoStale(String::from("Add remote fork"))),
				"{since}: {:?}",
				sandbox.sorted_settings(&folder)
			);
			assert_eq!(sandbox.sorted_settings(&folder), left, "{since}");
		}
	}

	#[test]
	fn put_remotes_back_test_branch_that_was_renamed_since_leaves_no_upstream_to_the_next_of_its_name() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("branch renamed since");
		sandbox.git(&folder, &["branch", "--quiet", "--track", "topic", "origin/main"]);
		let removed = sandbox.apply(&folder, Sandbox::remove_remote("origin"));
		assert!(matches!(removed, Ok(Done::Deleted(_))), "{removed:?}");
		sandbox.git(&folder, &["branch", "-m", "topic", "feature"]);
		// refused or not, the undo has no branch of this name to give anything to
		let undone = sandbox.apply(&folder, Action::Undo(None));
		sandbox.git(&folder, &["branch", "--quiet", "--no-track", "topic", "main"]);
		let format = "--format=%(refname:short)=%(upstream)";
		assert_eq!(sandbox.text(&folder, &["for-each-ref", format, "refs/heads/topic"]), "topic=", "{undone:?}");
	}

	#[test]
	fn put_remotes_back_test_folders_of_remote_branches_that_differ_in_case_are_never_said_to_be_back() {
		for action in [Sandbox::remove_remote("origin"), Sandbox::rename_remote("origin", "upstream")] {
			let sandbox = Sandbox::new();
			let (folder, _) = sandbox.with_remote("two spellings");
			// a clone writes the remote branches into one file, where this disk keeps the two folders apart
			for branch in ["refs/remotes/origin/Fix/one", "refs/remotes/origin/fix/two"] {
				let make = Invocation::git(Effect::Writes, &folder, &["update-ref"]);
				let make = make.operand(branch).and_then(|make| make.operand("HEAD"));
				assert!(sandbox.run(make.expect("names")).succeeded());
				sandbox.git(&folder, &["pack-refs", "--all", "--prune"]);
			}
			let start = sandbox.remote_state(&folder);
			assert!(start.1.contains("origin/Fix/one="), "{}", start.1);
			assert!(start.1.contains("origin/fix/two="), "{}", start.1);
			let done = sandbox.apply(&folder, action.clone());
			let undone = sandbox.apply(&folder, Action::Undo(None));
			// a word that there is no undo is as good as an undo that is complete
			if done != Sandbox::no_undo() {
				assert_eq!(sandbox.remote_state(&folder), start, "{action:?}: {done:?}, {undone:?}");
			}
		}
	}

	#[test]
	fn remotes_test_address_that_an_empty_one_takes_out_is_not_shown_as_the_one_a_fetch_reads_from() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("taken out", &[("file", b"1\n")]);
		sandbox.remote_from_a_terminal(&folder, "origin", "https://trusted.example/repo.git");
		for address in ["", "https://elsewhere.example/repo.git"] {
			sandbox.git(&folder, &["config", "--add", "remote.origin.url", address]);
		}
		let used = "https://elsewhere.example/repo.git";
		assert_eq!(sandbox.text(&folder, &["remote", "get-url", "--all", "origin"]), used);
		assert_eq!(sandbox.listed_remotes(&folder), [Remote::of("origin", &[used], &[])]);
	}

	#[test]
	fn rename_remote_test_undo_with_the_program_of_the_new_name_allowed_brings_the_old_name_back() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("allowed program");
		sandbox.git(&folder, &["config", "remote.origin.uploadpack", "git-upload-pack"]);
		let start = sandbox.remote_state(&folder);
		let apply = |remote: &str, action: Action| {
			let allowed = Allowed {
				folder: folder.clone(),
				programs: vec![NamedProgram {
					setting: format!("remote.{remote}.uploadpack"),
					program: String::from("git-upload-pack"),
				}],
			};
			let runner = Arc::clone(sandbox.runner());
			let opened = Repository::open(&folder, runner, std::slice::from_ref(&allowed));
			smol::block_on(smol::block_on(opened).expect("allowed").apply(action))
		};
		assert_eq!(apply("origin", Sandbox::rename_remote("origin", "upstream")), Ok(Done::Quietly));
		// the program is the same one, and i allowed it again under the name that it has now
		assert_eq!(
			apply("upstream", Action::Undo(None)),
			Ok(Done::Undone(String::from("Rename remote origin to upstream")))
		);
		assert_eq!(sandbox.remote_state(&folder), start);
	}

	#[test]
	fn rename_remote_test_rename_and_edit_in_a_linked_working_tree_are_taken_back_for_every_tree() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("linked");
		let linked = sandbox.root().join("linked tree");
		let options = ["worktree", "add", "--quiet", "--detach"];
		let add = Invocation::git(Effect::Writes, &folder, &options).operand(&linked);
		assert!(sandbox.run(add.expect("a name")).succeeded());
		let start = sandbox.remote_state(&folder);
		let open = Repository::open(&linked, Arc::clone(sandbox.runner()), &[]);
		let open = smol::block_on(open).expect("a working tree");
		for (action, title) in [
			(Sandbox::rename_remote("origin", "upstream"), "Rename remote origin to upstream"),
			(sandbox.edit_remote(&folder, "origin", "../edited.git", Some("../pushed.git")), "Edit remote origin"),
		] {
			assert_eq!(smol::block_on(open.apply(action)), Ok(Done::Quietly));
			assert_ne!(sandbox.remote_state(&folder), start, "{title}");
			assert_eq!(smol::block_on(open.apply(Action::Undo(None))), Ok(Done::Undone(String::from(title))));
			assert_eq!(sandbox.remote_state(&folder), start, "{title}");
		}
	}

	#[test]
	fn remove_remote_test_remote_with_twenty_thousand_branches_can_be_removed() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("many branches");
		let commits = (0..20_000).map(|number| {
			let author = format!("committer Somebody <somebody@host.example> {number} +0000");
			format!("commit refs/heads/many\n{author}\ndata 0\n\n")
		});
		let import = Invocation::git(Effect::Writes, &folder, &["fast-import", "--quiet"]);
		let import = import.input(commits.collect::<String>().into_bytes());
		assert!(sandbox.run(import).succeeded());
		// one file with all of them, as a clone writes it
		sandbox.git(&folder, &["pack-refs", "--all", "--prune"]);
		let mut names = sandbox
			.text(&folder, &["rev-list", "many"])
			.lines()
			.enumerate()
			.map(|(number, commit)| format!("{commit} refs/remotes/origin/many-{number:05}\n"))
			.collect::<Vec<_>>();
		assert_eq!(names.len(), 20_000);
		let main = sandbox.text(&folder, &["rev-parse", "main"]);
		names.insert(0, format!("{main} refs/remotes/origin/main\n"));
		names.insert(0, format!("{main} refs/heads/main\n"));
		let packed = format!("# pack-refs with: sorted \n{}", names.concat());
		fs::write(folder.join(".git/packed-refs"), packed).expect("written");
		assert_eq!(sandbox.remote_branches(&folder).lines().count(), 20_001);
		let removed = sandbox.apply(&folder, Sandbox::remove_remote("origin"));
		assert!(matches!(removed, Ok(Done::Deleted(_))), "{removed:?}");
		assert_eq!(sandbox.remote_branches(&folder), "");
	}

	#[test]
	fn remove_remote_test_commits_of_more_branches_than_one_command_takes_come_back_after_a_cleanup() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("many to keep");
		// none of these commits holds another one, so each of them needs to be kept for itself
		let commits = (0..Repository::PATHS_AT_ONCE * 2 + 1).map(|number| {
			let author = format!("committer Somebody <somebody@host.example> {number} +0000");
			format!("commit refs/remotes/origin/many-{number}\n{author}\ndata 0\n\n")
		});
		let import = Invocation::git(Effect::Writes, &folder, &["fast-import", "--quiet"]);
		let import = import.input(commits.collect::<String>().into_bytes());
		assert!(sandbox.run(import).succeeded());
		let start = sandbox.remote_state(&folder);
		let removed = sandbox.apply(&folder, Sandbox::remove_remote("origin"));
		assert!(matches!(removed, Ok(Done::Deleted(_))), "{removed:?}");
		sandbox.git(&folder, &["reflog", "expire", "--expire=now", "--all"]);
		sandbox.git(&folder, &["gc", "--quiet", "--prune=now"]);
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Delete remote origin"))));
		assert_eq!(sandbox.remote_state(&folder), start);
	}

	#[test]
	fn remove_remote_test_remote_branches_that_this_disk_can_not_tell_apart_have_no_undo() {
		for [one, other] in
			[["Fix/one", "fix/two"], ["topic", "Topic"], ["Fix", "fix/two"], ["\u{c9}t\u{e9}/one", "\u{e9}t\u{e9}/two"]]
		{
			for action in [Sandbox::remove_remote("origin"), Sandbox::rename_remote("origin", "upstream")] {
				let sandbox = Sandbox::new();
				let (folder, _) = sandbox.with_remote("spelled in two ways");
				let commit = sandbox.text(&folder, &["rev-parse", "HEAD"]);
				let mut names = [one, other].map(|name| format!("refs/remotes/origin/{name}"));
				names.sort();
				let packed = names.clone().map(|name| format!("{commit} {name}\n"));
				let packed = format!("# pack-refs with: sorted \n{}", packed.concat());
				fs::write(folder.join(".git/packed-refs"), packed).expect("written");
				let start = sandbox.remote_state(&folder);
				assert!(start.1.contains(&names[0]), "{}", start.1);
				assert!(start.1.contains(&names[1]), "{}", start.1);
				// git goes through with it or gives up on the way, and either way nothing says it can be undone
				let done = sandbox.apply(&folder, action.clone());
				assert!(
					done == Sandbox::no_undo() || matches!(done, Err(GitError::Refused(_))),
					"{action:?}: {names:?}: {done:?}"
				);
				assert_eq!(sandbox.undoable(&folder), Ok(None));
			}
		}
	}

	#[test]
	fn put_remotes_back_test_branch_that_is_gone_since_and_lost_nothing_stands_in_the_way_of_no_undo() {
		for kind in 0..4 {
			let sandbox = Sandbox::new();
			let (folder, _) = sandbox.with_remote("gone since");
			sandbox.remote_from_a_terminal(&folder, "other", "../gone since.git");
			sandbox.git(&folder, &["fetch", "--quiet", "other"]);
			// what is left of a branch that was gone before the action is as much a part of what it found
			sandbox.git(&folder, &["config", "branch.long-gone.remote", "origin"]);
			let start = sandbox.remote_state(&folder);
			sandbox.git(&folder, &["branch", "--quiet", "--track", "topic", "other/main"]);
			let (action, title) = sandbox.every_kind(&folder)[kind].clone();
			let done = sandbox.apply(&folder, action);
			assert!(done.is_ok(), "{title}: {done:?}");
			sandbox.git(&folder, &["branch", "--quiet", "-D", "topic"]);
			assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from(title))));
			assert_eq!(sandbox.remote_state(&folder), start, "{title}");
		}
	}

	#[test]
	fn put_remotes_back_test_setting_that_named_a_new_remote_before_it_was_made_keeps_no_undo_away() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("named before");
		sandbox.git(&folder, &["config", "branch.main.pushRemote", "fork"]);
		let start = sandbox.remote_state(&folder);
		assert_eq!(sandbox.apply(&folder, Sandbox::add_remote("fork", "../named before.git")), Ok(Done::Quietly));
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Add remote fork"))));
		assert_eq!(sandbox.remote_state(&folder), start);
	}

	#[test]
	fn goes_with_remote_test_every_reason_against_an_undo_is_said_before_as_it_is_afterwards() {
		let secret = "https://me:HUNTER2@example.com/a.git";
		let own = &["origin/main"][..];
		for (setup, branches, no_undo) in [
			(None, own, None),
			// a password in the address is no reason against one
			(Some(["config", "remote.origin.url", secret]), own, None),
			// nothing was fetched with this mapping yet, and git leaves what is there under the other name
			(Some(["config", "remote.origin.fetch", Sandbox::MIRRORED]), &[], Some(GitError::RemoteBranchesNotKept)),
		] {
			let sandbox = Sandbox::new();
			let (folder, _) = sandbox.with_remote("said before");
			sandbox.git(&folder, &["branch", "alone"]);
			sandbox.git(&folder, &["remote", "set-head", "origin", "main"]);
			if let Some(setup) = setup {
				sandbox.git(&folder, &setup);
			}
			let goes = sandbox.open(&folder);
			let goes = smol::block_on(goes.goes_with_remote(OsStr::new("origin")));
			let goes = goes.expect("a remote");
			assert_eq!(goes.branches, branches);
			assert_eq!(goes.followers, [OsString::from("main")]);
			assert_eq!(goes.no_undo, no_undo);
			let removed = sandbox.apply(&folder, Sandbox::remove_remote("origin"));
			match no_undo {
				None => assert!(matches!(removed, Ok(Done::Deleted(_))), "{removed:?}"),
				Some(cause) => {
					assert_eq!(removed, Err(GitError::NotRecorded(Box::new(cause))))
				}
			}
			let left = sandbox.remote_branches(&folder);
			assert_eq!(left.contains("origin/main"), branches.is_empty(), "{left}");
		}
	}

	#[test]
	fn goes_with_remote_test_branches_of_a_remote_with_a_longer_name_are_not_among_them() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("longer");
		sandbox.git(&folder, &["remote", "add", "origin2", "../longer.git"]);
		sandbox.git(&folder, &["fetch", "--quiet", "origin2"]);
		let goes = smol::block_on(sandbox.open(&folder).goes_with_remote(OsStr::new("origin2")));
		let goes = goes.expect("a remote");
		assert_eq!(goes.branches, [OsString::from("origin2/main")]);
		assert!(goes.followers.is_empty(), "{:?}", goes.followers);
		assert_eq!((goes.no_undo, goes.no_undo_of_a_rename), (None, None));
	}

	#[test]
	fn put_remotes_back_test_rename_beside_a_remote_branch_with_an_accent_of_two_signs_can_be_undone() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("accent renamed");
		sandbox.git(&folder, &["update-ref", "refs/remotes/origin/a", "HEAD"]);
		// a clone of a server that is no mac has the name in the one list of git
		sandbox.git(&folder, &["pack-refs", "--all"]);
		let packed = folder.join(".git/packed-refs");
		let names = fs::read_to_string(&packed).expect("readable");
		fs::write(&packed, names.replace("origin/a\n", "origin/cafe\u{301}\n")).expect("written");
		// git writes this into every new repository on a mac
		sandbox.git(&folder, &["config", "core.precomposeUnicode", "true"]);
		let start = sandbox.sorted_settings(&folder);
		let renamed = sandbox.apply(&folder, Sandbox::rename_remote("origin", "upstream"));
		assert_eq!(renamed, Ok(Done::Quietly));
		assert_eq!(
			sandbox.apply(&folder, Action::Undo(None)),
			Ok(Done::Undone(String::from("Rename remote origin to upstream")))
		);
		assert_eq!(sandbox.sorted_settings(&folder), start);
	}

	#[test]
	fn put_remotes_back_test_undo_that_was_cut_off_beside_an_accent_of_two_signs_can_be_tried_again() {
		let sandbox = Sandbox::with_program(
			"case \"$*\" in 'remote rename'*'upstream origin') git \"$@\"; : > ../dead; exec sleep 20;; esac\nexec git \"$@\"",
		);
		let (folder, _) = sandbox.with_remote("accent cut off");
		sandbox.git(&folder, &["update-ref", "refs/remotes/origin/a", "HEAD"]);
		sandbox.git(&folder, &["pack-refs", "--all"]);
		let packed = folder.join(".git/packed-refs");
		let names = fs::read_to_string(&packed).expect("readable");
		fs::write(&packed, names.replace("origin/a\n", "origin/cafe\u{301}\n")).expect("written");
		// git writes this into every new repository on a mac
		sandbox.git(&folder, &["config", "core.precomposeUnicode", "true"]);
		let start = sandbox.remote_state(&folder);
		let renamed = sandbox.apply(&folder, Sandbox::rename_remote("origin", "upstream"));
		assert_eq!(renamed, Ok(Done::Quietly));
		sandbox.cut_off(&folder, Action::Undo(None));
		assert_eq!(
			sandbox.apply(&folder, Action::Undo(None)),
			Ok(Done::Undone(String::from("Rename remote origin to upstream")))
		);
		assert_eq!(sandbox.remote_state(&folder), start);
	}
}
