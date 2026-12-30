use {
	super::{Commit, Done, Field, GitError, Hooks, MergeCommit, Redacted, Repository, Warnings, rebasing::Merges},
	crate::{
		command::{Effect, Invocation, InvocationError, Outcome},
		undo::{Entry, Kind, State},
	},
	smol::fs,
	std::{
		collections::BTreeSet,
		ffi::{OsStr, OsString},
		fmt::{self, Display, Formatter},
		io::ErrorKind,
		os::unix::ffi::{OsStrExt, OsStringExt},
	},
};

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
	remote: OsString,
	/// a name on the remote, where a star stands for the part that both names share
	there: Vec<u8>,
	here: Vec<u8>,
}

impl Mapping {
	/// every setting of this kind, each with its name in front, in which the remote is named
	const LIST: [&'static str; 4] = ["config", "--null", "--get-regexp", r"^remote\..*\.fetch$"];

	fn parse(settings: &[u8]) -> Vec<Self> {
		let mappings = settings.split(|byte| *byte == 0).filter_map(|setting| {
			let (name, mapping) = Field::split_once(setting, b"\n")?;
			let remote = name.strip_prefix(b"remote.")?.strip_suffix(b".fetch")?;
			// a plus only says that the name here moves whatever it was at
			let mapping = mapping.strip_prefix(b"+").unwrap_or(mapping);
			let (there, here) = Field::split_once(mapping, b":")?;
			Some(Self { remote: OsString::from_vec(remote.to_vec()), there: there.to_vec(), here: here.to_vec() })
		});
		mappings.collect()
	}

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
	pub(super) fn written_from(&self, here: &[u8]) -> Option<&OsStr> {
		Self::mapped(&self.here, here, &self.there).map(|_| self.remote.as_os_str())
	}

	/// the name in full under which a fetch leaves a place here
	fn name_of(&self, place: &Place) -> Option<Vec<u8>> {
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

/// a fetch, as the dialog asks for it, which by default is from every remote and removes nothing
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FetchFrom {
	/// nothing stands for every remote
	pub remote: Option<OsString>,
	/// whether the remote branches that are gone on the remote go here too
	pub prunes: bool,
}

/// a pull, as the dialog asks for it, which by default is the one that git itself makes without a word about it
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PullFrom {
	/// nothing stands for what the checked-out branch follows
	pub place: Option<Place>,
	/// whether my commits are made anew on top of the fetched ones, where git and my settings decide otherwise
	pub rebases: bool,
}

/// where the commits of a branch go
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PushTo {
	/// the branch of mine in full, which is named so that a switch in between never sends another one
	pub branch: OsString,
	pub place: Place,
	/// the remote branch as a fetch leaves it here, in full, and nothing where no fetch does
	pub fetched_as: Option<OsString>,
	/// whether every tag of mine goes along
	pub tags: bool,
	/// whether the branch of mine follows the one on the remote from then on, whatever it followed before
	pub follows: bool,
	/// git's hooks, which only a tick in the sheet of this one push leaves out, also where it goes on as a force push
	pub hooks: Hooks,
}

/// what a force push of the checked-out branch does to the branch on the remote, as far as the last fetch knows
/// the confirmation shows it, and the push is only made while every part of it still holds
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Overwrite {
	pub push: PushTo,
	/// the commit of mine that the remote branch is at afterwards
	pub sends: String,
	/// the commit that the remote branch was at when it was last fetched, and the only one that is replaced
	pub expects: String,
	/// the commits that the remote branch no longer holds afterwards, newest first
	pub replaces: Vec<Commit>,
	/// whether others build on the remote branch, because it is main or the default of a remote, or may be
	pub on_main: bool,
}

/// how a pull joins what was fetched with what is checked out
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Joins {
	Merge(MergeCommit),
	Rebase(Merges),
	/// my settings don't say it in a way that git takes, so git refuses to pull
	Unsaid,
}

impl Repository {
	/// brings the remote branches up to date, which is not undone
	/// where it also clears away the ones that are gone on the remote, an undo entry knows where they were
	pub(super) async fn fetch(&self, from: &FetchFrom) -> Result<Done, GitError> {
		let mut options = Self::FETCH.to_vec();
		// git goes by the last word about it
		options.extend(from.prunes.then_some("--prune"));
		options.extend(from.remote.is_none().then_some("--all"));
		let fetch = Invocation::git(Effect::Writes, &self.folder, &options);
		let fetch = match &from.remote {
			Some(remote) => fetch.operand(remote)?,
			None => fetch,
		};
		if !from.prunes {
			return self.succeed(fetch).await.map(|_| Done::Quietly);
		}
		// a fetch only clears away names where it can write, and to keep any other one alive would only take time
		let mappings = self.mappings().await?;
		let written = mappings.iter();
		let written = written.filter_map(|mapping| mapping.here.split(|byte| *byte == b'*').next());
		let written = written.collect::<Vec<_>>();
		let mut found = self.fetched().await?;
		found.retain(|(name, _)| written.iter().any(|start| name.starts_with(start)));
		let before = State::Fetched(found);
		let title = String::from("Prune");
		let entry = self.change(Kind::Deleted, title, before, self.succeed(fetch));
		Ok(entry.await?.map_or(Done::Quietly, Done::Pruned))
	}

	/// what the settings of every remote say about the names here
	pub(super) async fn mappings(&self) -> Result<Vec<Mapping>, GitError> {
		let list = Invocation::git(Effect::Reads, &self.folder, &Mapping::LIST).matching_bytes();
		let list = self.optional(list).await?;
		Ok(Mapping::parse(&list.unwrap_or_default()))
	}

	/// every branch here and of the remotes, every tag and whatever else has a name, each in full with its object
	/// my own are among them, because the settings of a remote can have a fetch write there
	async fn fetched(&self) -> Result<Vec<(Vec<u8>, String)>, GitError> {
		let options = ["for-each-ref", "--format=%(objectname)%00%(symref)%00%(refname)"];
		let list = Invocation::git(Effect::Reads, &self.folder, &options);
		let list = Self::read(&self.runner, list, Warnings::SpoilTheAnswer).await?;
		let lines = list.split(|byte| *byte == b'\n');
		let names = lines.filter_map(|line| {
			let (commit, name) = Field::split_once(line, b"\0")?;
			// a name that only points at another one has nothing of its own to lose
			let name = name.strip_prefix(b"\0")?;
			let name = State::is_fetched(name).then(|| name.to_vec())?;
			Some((name, Field::hash(commit)?))
		});
		Ok(names.collect())
	}

	/// the names that a fetch found and that are still there, whatever became of their objects
	pub(super) async fn still_fetched(&self, found: &[(Vec<u8>, String)]) -> Result<State, GitError> {
		let now = self.fetched().await?;
		let now = now.iter().map(|(name, _)| name).collect::<BTreeSet<_>>();
		let still_there = found.iter().filter(|(name, _)| now.contains(name));
		Ok(State::Fetched(still_there.cloned().collect()))
	}

	/// whether every name that a fetch cleared away is there again with the object that it had
	pub(super) async fn has_again(
		&self,
		found: &[(Vec<u8>, String)],
		left: &[(Vec<u8>, String)],
	) -> Result<bool, GitError> {
		let now = self.fetched().await?;
		let mut gone = found.iter().filter(|name| !left.contains(name));
		Ok(gone.all(|name| now.contains(name)))
	}

	/// brings the names back that a fetch cleared away, each with the object that it had, and says which of them
	/// stay away
	pub(super) async fn put_pruned_back(
		&self,
		entry: &Entry,
		found: &[(Vec<u8>, String)],
		left: &[(Vec<u8>, String)],
	) -> Result<Done, GitError> {
		let left = left.iter().collect::<BTreeSet<_>>();
		let gone = found.iter().filter(|name| !left.contains(name));
		// where a name was there can be a folder of others by now, or a name where its folder was, which can have come
		// with the very same fetch
		let within = |inner: &[u8], outer: &[u8]| inner.strip_prefix(outer).is_some_and(|rest| rest.starts_with(b"/"));
		let now = self.fetched().await?;
		// the stashes are a list that went with its name, and the name alone would not bring it back
		let (left_out, back) = gone.partition::<Vec<_>, _>(|(name, _)| {
			let mut now = now.iter();
			name == b"refs/stash" || now.any(|(there, _)| within(there, name) || within(name, there))
		});
		if back.is_empty() || !self.holds(back.iter().map(|(_, commit)| commit)).await? {
			return Err(GitError::UndoStale(entry.title.clone()));
		}
		let back = back.iter().flat_map(|(name, commit)| [b"create ", &name[..], b"\0", commit.as_bytes(), b"\0"].concat());
		let again = Invocation::git(Effect::Writes, &self.folder, &["update-ref", "--stdin", "-z"]);
		let again = again.input(back.collect());
		// this disk has one file for two names that differ in their letters, so none has a file of its own before
		// the names come back and after
		self.pack_names().await?;
		self.succeed(again).await?;
		self.pack_returned().await?;
		self.undone_but_for(entry, left_out.into_iter().cloned().collect())
	}

	/// a fetch that removes nothing
	pub(super) const FETCH: [&'static str; 4] = ["fetch", "--quiet", "--no-prune", "--no-prune-tags"];

	const PUSH: [&'static str; 2] = ["push", "--quiet"];

	/// the names that git also takes for a branch of a remote that was named in full, where the remote has no
	/// branch of exactly that name: each is what stands before the name and what stands behind it
	const TAKEN_FOR_IT: [(&'static [u8], &'static [u8]); 5] = [
		(b"refs/", b""),
		(b"refs/tags/", b""),
		(b"refs/heads/", b""),
		(b"refs/remotes/", b""),
		(b"refs/remotes/", b"/HEAD"),
	];

	/// refuses where a file of the repository gives commits other parents than they have, which no setting
	/// switches off, so that nobody can say what a force push replaces
	async fn has_real_parents(&self) -> Result<(), GitError> {
		// the file is one for all working trees, and git knows where that is
		let file = ["rev-parse", "--path-format=absolute", "--git-path", "info/grafts"];
		let file = Invocation::git(Effect::Reads, &self.folder, &file);
		let file = Self::read(&self.runner, file, Warnings::SpoilTheAnswer).await?;
		let file = OsStr::from_bytes(file.strip_suffix(b"\n").unwrap_or(&file));
		match fs::symlink_metadata(file).await {
			Ok(_) => Err(GitError::Grafted),
			Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
			Err(error) => Err(GitError::FileUnreadable(error.kind())),
		}
	}

	/// refuses where a list of commits made here can lack some that a remote has
	pub(super) async fn has_whole_history(&self) -> Result<(), GitError> {
		self.has_real_parents().await?;
		// the commits that were never fetched are on the remote as well, and no list made here would name them
		let partial = ["rev-parse", "--is-shallow-repository"];
		let partial = Invocation::git(Effect::Reads, &self.folder, &partial);
		let partial = Self::read(&self.runner, partial, Warnings::SpoilTheAnswer).await?;
		match partial.trim_ascii_end() {
			b"false" => Ok(()),
			_ => Err(GitError::PartOfTheHistory),
		}
	}

	/// the commits that some revisions stand for, one on each line, as everybody else has them too
	pub(super) async fn listed_as_shared(&self, revisions: Vec<u8>) -> Result<Vec<Commit>, GitError> {
		// a commit can be made to stand for another one in this repository alone, and a damaged file in which git
		// keeps parents for speed gives commits other ones, and the remote knows nothing of either
		let log = Invocation::git(Effect::Reads, &self.folder, &Commit::LIST)
			.setting("core.useReplaceRefs", "false")
			.setting("core.commitGraph", "false")
			.input(revisions);
		self.listed_by(log).await
	}

	/// has a push refuse to touch a longer name on the remote in place of the one it names in full
	/// where the remote has no branch of the name, git writes to one that has the whole name inside its own, and
	/// lets a lease for the name hold for that one too, so each such name is said not to be there, which refuses
	/// the push that git has picked it for, and is said first, because git goes by the first word that fits
	pub(super) fn for_no_other_name(push: Invocation, theirs: &OsStr) -> Result<Invocation, InvocationError> {
		let mut names = Self::TAKEN_FOR_IT.into_iter();
		names.try_fold(push, |push, (start, end)| push.absent(OsStr::from_bytes(&[start, theirs.as_bytes(), end].concat())))
	}

	/// sends the commits of a branch to a branch on a remote, and has it follow that one where this is asked for
	/// what is sent is public from then on, so there is nothing to undo
	pub(super) async fn push(&self, push: &PushTo) -> Result<Done, GitError> {
		let mut options = Self::PUSH.to_vec();
		options.extend(push.tags.then_some("--tags"));
		options.extend(push.follows.then_some("--set-upstream"));
		options.extend(push.hooks.options());
		if push.follows {
			let listed = self.listed().await?;
			let own = listed.iter().find(|own| own.name == push.branch.as_bytes());
			// what a name follows that only points at a branch is written by git into the settings of that branch
			if !own.ok_or(GitError::NoSuchReference)?.points_at.is_empty() {
				return Err(GitError::PointerReference);
			}
		}
		let mut sends = Invocation::git(Effect::Writes, &self.folder, &options);
		// every command is told to leave submodules alone, and git takes that for a word about pushing them too, so
		// what my settings say about that is said again after it, where git knows its own many words for a no
		let along = ["config", "--type=bool-or-str", "--get", "push.recurseSubmodules"];
		let along = Invocation::git(Effect::Reads, &self.folder, &along);
		if let Some(along) = self.optional(along).await? {
			// git also works inside the submodules where it only checks them, and fetches a commit that is missing
			// there with the programs that they name
			if along != b"false" {
				self.check_programs_of_submodules(push.branch.as_bytes(), push).await?;
			}
			sends = sends.setting("push.recurseSubmodules", OsStr::from_bytes(&along));
		}
		let mine = push.branch.as_bytes();
		let pushed = self.send(sends, mine, &push.place).await?;
		// git calls it a success also where it could not write down what the branch follows from now on
		let wanted = [&push.place.remote, &push.place.branch];
		let wanted = wanted.map(|value| Some(value.as_bytes().to_vec()));
		if push.follows && self.followed_by(mine).await? != wanted {
			return Err(GitError::Warned(pushed));
		}
		Ok(Done::Pushed)
	}

	/// what a force push of the checked-out branch would replace on the remote, by what the last fetch knows, for
	/// the confirmation to say what is lost
	pub async fn replaced_by_force_push(&self, push: &PushTo) -> Result<Overwrite, GitError> {
		let State::Head { branch: Some(branch), commit: Some(sends), .. } = self.head().await? else {
			return Err(GitError::NowhereToPush);
		};
		if branch != push.branch.as_bytes() {
			return Err(GitError::NotAsShown);
		}
		let expects = match &push.fetched_as {
			Some(fetched_as) => self.told("--format=%(refname)%00%(objectname)", fetched_as.as_bytes()).await?,
			None => None,
		};
		let expects = expects.and_then(|told| Field::hash(told.first()?));
		let Some(expects) = expects else {
			return Err(GitError::RemoteBranchUnknown);
		};
		self.has_whole_history().await?;
		// the list leaves out a commit that is gone from this disk without a word, and would then show nothing to lose
		self.resolved(OsStr::new(&expects)).await?;
		// what the remote branch holds and the commit of mine doesn't
		// both are hashes, so no line of the input can be taken for an option or for another name
		let revisions = format!("{expects}\n^{sends}\n").into_bytes();
		let theirs = Self::short(push.place.branch.as_bytes());
		Ok(Overwrite {
			push: push.clone(),
			sends,
			expects,
			replaces: self.listed_as_shared(revisions).await?,
			on_main: self.has_a_main_branch(&[theirs]).await?,
		})
	}

	/// replaces what the remote has of the checked-out branch by the commit of mine, exactly as the confirmation
	/// showed it, and only while the remote branch is still at the commit that was shown
	/// what it replaces is gone from the remote for good, so there is nothing to undo
	pub(super) async fn force_push(&self, shown: &Overwrite) -> Result<Done, GitError> {
		// a commit, a fetch or another checkout since would have this replace what nobody was shown
		if self.replaced_by_force_push(&shown.push).await? != *shown {
			return Err(GitError::NotAsShown);
		}
		// the commit goes by its hash, so that a branch that moves in this very instant sends nothing else, and
		// with a sign behind it that no name can hold, because git would send a branch or a tag of that name instead
		let mine = format!("{}^{{commit}}", shown.sends);
		let place = &shown.push.place;
		// a tag of mine never replaces one on the remote, because the lease gives leave for the branch alone
		let mut options = [&Self::NAMING[..], &["--quiet"]].concat();
		options.extend(shown.push.tags.then_some("--tags"));
		options.extend(shown.push.hooks.options());
		let push = Invocation::git(Effect::Writes, &self.folder, &options);
		let push = Self::for_no_other_name(push, &place.branch)?;
		let push = push.lease(&place.branch, &shown.expects)?;
		self.send(push, mine.as_bytes(), place).await.map(|_| Done::Pushed)
	}

	/// the address of the remote that git goes to when none is named, as it may stand on screen, or the names of all
	/// remotes where git would have to be told which one, and nothing where there is no remote to go to
	pub async fn address(&self) -> Option<String> {
		// git only looks the address up for this and contacts nobody
		let asked = ["ls-remote", "--get-url"];
		let asked = Invocation::git(Effect::Reads, &self.folder, &asked);
		let address = match Self::read(&self.runner, asked, Warnings::AreBesideThePoint).await {
			Ok(address) => address,
			Err(_) => {
				let remotes = self.remote_names().await.ok()?;
				remotes.join(OsStr::new(", ")).into_vec()
			}
		};
		let address = address.strip_suffix(b"\n").unwrap_or(&address);
		// a branch that follows another one of mine names this repository itself
		(!address.is_empty() && address != b".").then(|| {
			let shown = Redacted::from_bytes(address);
			String::from_utf8_lossy(&shown.bytes).into_owned()
		})
	}

	/// the push that needs no question: the checked-out branch goes to the branch of the same name that it follows,
	/// on the remote that my settings name for pushing, which is the followed one unless they say otherwise
	pub async fn place_to_push(&self) -> Result<PushTo, GitError> {
		let State::Head { branch: Some(branch), commit: Some(_), .. } = self.head().await? else {
			return Err(GitError::NowhereToPush);
		};
		let [follows_on, followed] = self.followed_by(&branch).await?;
		// the branch here has one sign for an accent where the one that it was made from can have two
		let followed = followed.map(OsString::from_vec).unwrap_or_default();
		let alike = self.on_this_mac(&followed).await;
		let alike = followed.as_bytes() == branch || alike.is_ok_and(|followed| followed.as_bytes() == branch);
		let format = "--format=%(refname)%00%(push:remotename)%00%(upstream)";
		let told = self.told(format, &branch).await?.unwrap_or_default();
		// only a branch of the same name is a place to push to without asking, or a branch made from the remote's
		// main branch would land on that main branch, and a branch of this repository itself is no remote at all
		match &told[..] {
			[remote, fetched_as] if alike && follows_on.is_some() && !remote.is_empty() && remote != b"." => {
				let is_fetched = follows_on.as_ref() == Some(remote) && !fetched_as.is_empty();
				Ok(PushTo {
					fetched_as: is_fetched.then(|| OsString::from_vec(fetched_as.clone())),
					place: Place { remote: OsString::from_vec(remote.clone()), branch: followed },
					branch: OsString::from_vec(branch),
					tags: false,
					follows: false,
					// a push that asks nothing has no tick for it
					hooks: Hooks::Run,
				})
			}
			_ => Err(GitError::NowhereToPush),
		}
	}

	/// what git says about the one reference that has exactly this name in full, each part of the answer by itself,
	/// where the format asks for the name first
	async fn told(&self, format: &'static str, reference: &[u8]) -> Result<Option<Vec<Vec<u8>>>, GitError> {
		let asked = Invocation::git(Effect::Reads, &self.folder, &["for-each-ref", format]).as_spelled();
		let asked = asked.operand(OsStr::from_bytes(reference))?;
		let answer = Self::read(&self.runner, asked, Warnings::SpoilTheAnswer).await?;
		// git also lists the names that lie in a folder of this name
		let mut lines = answer.split(|byte| *byte == b'\n').map(|line| line.split(|byte| *byte == 0));
		Ok(lines.find_map(|mut parts| (parts.next() == Some(reference)).then(|| parts.map(<[u8]>::to_vec).collect())))
	}

	/// the remote and the branch there that my settings have a branch follow, of which git goes by the last remote
	/// and the first branch
	/// git itself says nothing of them where no fetch would leave that branch here, as in a clone of a single branch
	async fn followed_by(&self, branch: &[u8]) -> Result<[Option<Vec<u8>>; 2], GitError> {
		let said = async |name: &[u8]| {
			let setting = [b"branch.", Self::short(branch), name].concat();
			// the name goes in as the value of the option, and starts with a word that is no option
			let said = Invocation::git(Effect::Reads, &self.folder, &["config", "--null"])
				.option("--get-all", OsStr::from_bytes(&setting));
			self.optional(said).await
		};
		let last = |said: Vec<u8>| said.rsplit(|byte| *byte == 0).nth(1).map(<[u8]>::to_vec);
		let first = |said: Vec<u8>| said.split(|byte| *byte == 0).next().map(<[u8]>::to_vec);
		Ok([said(b".remote").await?.and_then(last), said(b".merge").await?.and_then(first)])
	}

	/// sends one commit or branch of mine to one branch of a remote, both named in full, so that no setting and no
	/// branch whose name starts with a plus can make the push force, mirror or send another branch
	async fn send(&self, push: Invocation, mine: &[u8], place: &Place) -> Result<Outcome, GitError> {
		let refspec = [mine, b":", place.branch.as_bytes()].concat();
		// as it is spelled there, or git would send it to the twin of a name whose accent is two signs
		let push = push.as_spelled_in(&place.branch).operand(&place.remote)?.operand(OsStr::from_bytes(&refspec))?;
		self.succeed(push).await
	}

	/// fetches one branch of a remote, or what the checked-out branch follows, and joins it with what is checked out
	/// what arrives has to be known before git writes it, so that the files it writes over can be kept, so the two
	/// halves of git's own pull run one after the other, in the way pull itself runs them, which also gives the
	/// merge the message of a pull
	pub(super) async fn pull(&self, from: &PullFrom) -> Result<Done, GitError> {
		// the fetch can take long and is over before anything is written down, so a commit that i make in a terminal
		// meanwhile is never taken for a part of the pull
		let before = self.head().await?;
		let State::Head { branch, commit: mine, .. } = &before else {
			return Err(GitError::NoOneBranchToPull);
		};
		// the fetch can move the remote branch away from what my commits were made on, so git looks before it
		let fork_point = match branch {
			Some(branch) => self.fork_point(branch, from.place.as_ref()).await?,
			None => None,
		};
		let fetch = Invocation::git(Effect::Writes, &self.folder, &Self::FETCH);
		let fetch = match &from.place {
			// as it is spelled there, or git would take the twin of a name whose accent is two signs
			Some(place) => fetch.as_spelled_in(&place.branch).operand(&place.remote)?.operand(&place.branch)?,
			None => fetch,
		};
		self.succeed(fetch).await?;
		// what was fetched was picked for the branch that was checked out when the fetch began
		if self.head().await? != before {
			return Err(GitError::MovedMeanwhile);
		}
		let (theirs, described) = self.fetched_to_merge().await?;
		let title = String::from("Pull");
		let commit = match mine {
			// before the first commit there is nothing to join, and their commit arrives as it is
			None => MergeCommit::WhenNeeded,
			Some(mine) => match self.joins(from, branch.as_deref(), mine, &theirs).await? {
				Joins::Merge(commit) => commit,
				Joins::Rebase(merges) => {
					let rebased = self.rebase_onto(OsStr::new(&theirs), fork_point.as_deref(), merges, title).await?;
					return Ok(rebased.map_or(Done::Quietly, Done::Pulled));
				}
				Joins::Unsaid => return self.refused_to_join(&theirs).await,
			},
		};
		// git makes the message of a pull from the line that describes what was fetched, and it gets the line that
		// was read here, not the file
		let message = match mine {
			Some(_) => {
				let message = Invocation::git(Effect::Reads, &self.folder, &["fmt-merge-msg"]);
				let message = message.input([&described[..], b"\n"].concat());
				let message = Self::read(&self.runner, message, Warnings::SpoilTheAnswer).await?;
				Some(OsString::from_vec(message))
			}
			None => None,
		};
		// the commit is merged by its hash, so what is merged is what the look ahead at the files saw, also
		// where a fetch in a terminal has marked another commit since
		let merged = self.merge_into_head(title, OsStr::new(&theirs), message, commit);
		Ok(match (merged.await?, mine) {
			(Some(entry), _) => Done::Pulled(entry),
			// their commits arrived where there was none, which is nothing to go back to
			(None, None) => Done::PulledFirst,
			(None, Some(_)) => Done::Quietly,
		})
	}

	/// the newest commit of a branch of mine that its remote branch was at some day, by git's own record of where
	/// that one was, and none where git finds none
	/// a pull that rebases makes only the commits after it anew, so that what somebody took off the remote since
	/// does not come back as mine
	async fn fork_point(&self, branch: &[u8], place: Option<&Place>) -> Result<Option<String>, GitError> {
		let theirs = match place {
			Some(place) => {
				let mappings = self.mappings().await?;
				mappings.iter().find_map(|known| known.name_of(place))
			}
			None => {
				let told = self.told("--format=%(refname)%00%(upstream)", branch).await?;
				told.and_then(|told| told.into_iter().next())
			}
		};
		let Some(theirs) = theirs.filter(|theirs| !theirs.is_empty()) else {
			return Ok(None);
		};
		let fork = Invocation::git(Effect::Reads, &self.folder, &["merge-base", "--fork-point"]);
		let fork = fork.operand(OsStr::from_bytes(&theirs))?;
		match self.optional(fork.operand(OsStr::from_bytes(branch))?).await {
			// the remote branch was never fetched, and git's own pull goes on without the answer too
			Err(GitError::Refused(_)) => Ok(None),
			fork => Ok(fork?.and_then(|fork| Field::hash(&fork))),
		}
	}

	/// the way in which git's pull would join two commits here: a tick for a rebase comes first, and without it
	/// what my settings say
	async fn joins(&self, from: &PullFrom, branch: Option<&[u8]>, mine: &str, theirs: &str) -> Result<Joins, GitError> {
		if from.rebases {
			return Ok(Joins::Rebase(Merges::LeftOut));
		}
		let said = async |setting: &[u8]| {
			// the name goes in as the value of the option, and starts with a word that is no option
			let said = Invocation::git(Effect::Reads, &self.folder, &["config", "--bool-or-str"]);
			self.optional(said.option("--get", OsStr::from_bytes(setting))).await
		};
		let forward = said(b"pull.ff").await?;
		let own = match branch {
			Some(branch) => said(&[b"branch.", Self::short(branch), b".rebase"].concat()).await?,
			None => None,
		};
		let rebase = match own {
			Some(own) => Some(own),
			None => said(b"pull.rebase").await?,
		};
		// the parents say whether each side has something that the other one lacks
		let base = Invocation::git(Effect::Reads, &self.folder, &["merge-base"]);
		let base = base.operand(mine)?.operand(theirs)?;
		let base = self.optional(base).await?.and_then(|base| Field::hash(&base));
		let base = base.as_deref();
		let both_moved = base != Some(mine) && base != Some(theirs);
		Ok(match (forward.as_deref(), rebase.as_deref()) {
			// git's pull refuses a value of pull.ff that it does not know, whichever side moved
			(Some(forward), _) if !matches!(forward, b"only" | b"true" | b"false") => Joins::Unsaid,
			(Some(b"only"), _) | (None, None) if both_moved => Joins::Unsaid,
			(Some(b"only"), _) => Joins::Merge(MergeCommit::WhenNeeded),
			(forward, None | Some(b"false")) => Joins::Merge(match forward {
				Some(b"false") => MergeCommit::Always,
				_ => MergeCommit::WhenNeeded,
			}),
			(_, Some(b"merges" | b"m")) => Joins::Rebase(Merges::MadeAnew),
			(_, Some(b"true" | b"interactive" | b"i")) => Joins::Rebase(Merges::LeftOut),
			_ => Joins::Unsaid,
		})
	}

	/// has git's own pull refuse to join two commits, for the words that it has for that
	/// it fetches from this very repository, where the commit has arrived already, so nothing is asked of a remote
	async fn refused_to_join(&self, theirs: &str) -> Result<Done, GitError> {
		let pull = Invocation::git(Effect::Writes, &self.folder, &["pull", "--quiet"]);
		// only the newer way in which git talks to a remote takes any commit by its hash
		let pull = pull.setting("protocol.version", "2");
		self.succeed(pull.operand(".")?.operand(theirs)?).await.map(|_| Done::Quietly)
	}

	/// the one commit that the fetch marked for the checked-out branch, and the line that describes it, in the
	/// file where the first half of a pull tells the second half what to merge
	async fn fetched_to_merge(&self) -> Result<(String, Vec<u8>), GitError> {
		let fetched = match fs::read(self.git_directory.join("FETCH_HEAD")).await {
			Ok(fetched) => fetched,
			Err(error) if error.kind() == ErrorKind::NotFound => Vec::new(),
			Err(error) => return Err(GitError::FileUnreadable(error.kind())),
		};
		// a line is a commit, a mark for what is not to be merged, and a description, with tabs between them
		let mut to_merge = fetched.split(|byte| *byte == b'\n').filter_map(|line| {
			let mut parts = line.split(|byte| *byte == b'\t');
			let commit = parts.next().and_then(Field::hash);
			let commit = commit.filter(|_| parts.next() == Some(b""));
			commit.map(|commit| (commit, line.to_vec()))
		});
		match (to_merge.next(), to_merge.next()) {
			(Some(marked), None) => Ok(marked),
			_ => Err(GitError::NoOneBranchToPull),
		}
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{FetchFrom, Overwrite, Place, PullFrom, PushTo},
		crate::{
			command::{Effect, Invocation, InvocationError},
			git::{Action, Done, FileState, GitError, Hooks, NewBranch, Repository, Upstream},
			sandbox::Sandbox,
		},
		smol::{Timer, future},
		std::{
			ffi::OsString,
			fs,
			os::unix::fs::symlink,
			path::{Path, PathBuf},
			process::Command,
			sync::Arc,
			time::{Duration, SystemTime},
		},
	};

	impl Repository {
		/// what the confirmation of the force push shows that needs no question about the place
		async fn to_confirm(&self) -> Result<Overwrite, GitError> {
			let push = self.place_to_push().await?;
			self.replaced_by_force_push(&push).await
		}
	}

	impl PushTo {
		pub fn main() -> Self {
			Self {
				branch: OsString::from("refs/heads/main"),
				place: Place { remote: OsString::from("origin"), branch: OsString::from("refs/heads/main") },
				fetched_as: Some(OsString::from("refs/remotes/origin/main")),
				tags: false,
				follows: false,
				hooks: Hooks::Run,
			}
		}
	}

	impl Sandbox {
		/// sends a branch to a remote under its own name, and has it follow the branch there
		fn publish(branch: &str, remote: &str) -> Action {
			let branch = OsString::from(format!("refs/heads/{branch}"));
			Action::Push(PushTo {
				branch: branch.clone(),
				place: Place { remote: OsString::from(remote), branch },
				fetched_as: None,
				tags: false,
				follows: true,
				hooks: Hooks::Run,
			})
		}

		/// a pull merges what both sides did, which git leaves to me to say
		fn merges(&self, folder: &Path) {
			self.git(folder, &["config", "pull.rebase", "false"]);
		}

		/// the push that asks nothing
		pub fn push(&self, folder: &Path) -> Result<Done, GitError> {
			let push = smol::block_on(self.open(folder).place_to_push())?;
			self.apply(folder, Action::Push(push))
		}

		/// what the confirmation of a force push would show
		fn to_confirm(&self, folder: &Path) -> Overwrite {
			smol::block_on(self.open(folder).to_confirm()).expect("a branch with a place")
		}

		/// a repository with a submodule whose own config names a program for one side of its remote, which leaves
		/// a file named `ran` behind and then does what git does without it
		fn with_program_in_submodule(&self, side: &str, git: &str) -> PathBuf {
			self.with_remote("inner");
			let (outer, _) = self.with_remote("outer");
			self.git(&outer, &["submodule", "--quiet", "add", "../inner.git", "inner"]);
			let program = format!("touch '{}'; {git}", self.root().join("ran").display());
			let plant = Invocation::git(Effect::Writes, &outer.join("inner"), &["config"]);
			let plant = plant.operand(format!("remote.origin.{side}")).expect("a name");
			assert!(self.run(plant.value(&program)).succeeded());
			outer
		}

		/// the same, where the submodule lacks objects, so that git gets a commit that is missing there from the
		/// remote once it looks for it, and such a commit is staged for it
		fn with_missing_commit_in_submodule(&self) -> PathBuf {
			let outer = self.with_program_in_submodule("uploadpack", "git-upload-pack");
			self.git(&outer, &["commit", "--quiet", "--message=a submodule"]);
			self.git(&outer, &["push", "--quiet"]);
			for (setting, value) in [
				("remote.origin.promisor", "true"),
				("core.repositoryFormatVersion", "1"),
				("extensions.partialClone", "origin"),
			] {
				self.git(&outer.join("inner"), &["config", setting, value]);
			}
			let missing = format!("160000,{},inner", "a".repeat(40));
			let record = Invocation::git(Effect::Writes, &outer, &["update-index"]);
			assert!(self.run(record.option("--cacheinfo", &missing)).succeeded());
			outer
		}

		/// a force push that goes through and has git start no program of a submodule on the way, which a push by git
		/// alone does that is told to check the submodules
		fn force_pushes_without_the_submodule(&self, outer: &Path) {
			let ran = self.root().join("ran");
			let shown = self.to_confirm(outer);
			let (mine, before) = (shown.sends.clone(), shown.expects.clone());
			let pushed = self.apply(outer, Action::ForcePush(shown));
			assert!(!ran.exists(), "a program ran unasked: {pushed:?}");
			assert_eq!(pushed, Ok(Done::Pushed));
			let there = self.names_at("outer.git");
			assert!(there.contains(&format!("refs/heads/main {mine}")), "{there}");
			// as a control, the same push by git alone, from where this one began
			for (folder, name) in
				[(self.root().join("outer.git"), "refs/heads/main"), (outer.to_path_buf(), "refs/remotes/origin/main")]
			{
				let back = Invocation::git(Effect::Writes, &folder, &["update-ref", name]);
				assert!(self.run(back.operand(&before).expect("a hash")).succeeded());
			}
			let push = ["push", "--quiet", "--recurse-submodules=check", "origin"];
			self.run(Invocation::git(Effect::Writes, outer, &push));
			assert!(ran.exists(), "git does not look into the submodule here");
		}

		/// every branch and tag that a bare repository of the sandbox holds, each with its commit
		pub fn names_at(&self, remote: &str) -> String {
			let format = "--format=%(refname) %(objectname)";
			self.text(&self.root().join(remote), &["for-each-ref", format])
		}

		/// the settings of a repository, which hold what its branches follow
		fn settings(&self, folder: &Path) -> String {
			self.text(folder, &["config", "--local", "--list"])
		}

		/// a repository whose main branch and the remote's went separate ways: the remote has two commits that
		/// were fetched here, and i have one that the remote doesn't have
		fn diverged(&self, name: &str) -> (PathBuf, PathBuf) {
			let (folder, elsewhere) = self.with_remote(name);
			self.pushed_from(&elsewhere, "file", "theirs\n");
			self.pushed_from(&elsewhere, "file", "theirs again\n");
			assert_eq!(self.apply(&folder, Action::Fetch(FetchFrom::default())), Ok(Done::Quietly));
			self.commit(&folder, "untouched", "mine\n");
			(folder, elsewhere)
		}

		/// a second bare repository that nothing was ever sent to
		fn bare(&self, name: &str) -> PathBuf {
			let bare = self.root().join(name);
			fs::create_dir(&bare).expect("a new folder");
			self.git(&bare, &["init", "--quiet", "--bare", "--initial-branch=main"]);
			bare
		}
	}

	#[test]
	fn fetch_test_remote_branches_move_and_nothing_of_mine_does() {
		let sandbox = Sandbox::new();
		let (folder, elsewhere) = sandbox.with_remote("fetched");
		let theirs = sandbox.pushed_from(&elsewhere, "file", "2\n");
		let start = sandbox.snapshot(&folder);
		assert_eq!(sandbox.apply(&folder, Action::Fetch(FetchFrom::default())), Ok(Done::Quietly));
		assert_eq!(sandbox.text(&folder, &["rev-parse", "origin/main"]), theirs);
		assert_eq!(sandbox.snapshot(&folder), start);
		assert_eq!(sandbox.undoable(&folder), Ok(None));
		let status = smol::block_on(sandbox.open(&folder).status()).expect("a status");
		assert_eq!(status.upstream.and_then(|upstream| upstream.ahead_behind), Some((0, 1)));
	}

	#[test]
	fn push_test_commits_arrive_and_what_others_pushed_is_never_overwritten() {
		let sandbox = Sandbox::new();
		let (folder, elsewhere) = sandbox.with_remote("pushed");
		sandbox.commit(&folder, "file", "mine\n");
		assert_eq!(sandbox.push(&folder), Ok(Done::Pushed));
		let mine = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		sandbox.git(&elsewhere, &["pull", "--quiet"]);
		assert_eq!(sandbox.text(&elsewhere, &["rev-parse", "HEAD"]), mine);
		// somebody else pushes first, and my next push would have to throw their commit away
		let theirs = sandbox.pushed_from(&elsewhere, "file", "theirs\n");
		sandbox.commit(&folder, "file", "mine again\n");
		let start = sandbox.snapshot(&folder);
		let Err(GitError::Refused(refusal)) = sandbox.push(&folder) else {
			panic!("the remote has a commit that i don't have")
		};
		assert!(String::from_utf8_lossy(&refusal.errors).contains("rejected"), "{refusal:?}");
		sandbox.git(&elsewhere, &["fetch", "--quiet"]);
		assert_eq!(sandbox.text(&elsewhere, &["rev-parse", "origin/main"]), theirs);
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn push_test_branch_without_a_branch_of_its_name_on_a_remote_goes_nowhere() {
		let sandbox = Sandbox::new();
		let (folder, elsewhere) = sandbox.with_remote("unpublished");
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "topic"]);
		sandbox.commit(&folder, "file", "on a new branch\n");
		assert_eq!(sandbox.push(&folder), Err(GitError::NowhereToPush));
		// a branch that was made from the remote's main branch follows it, and is no reason to push there
		sandbox.git(&folder, &["branch", "--quiet", "--set-upstream-to=origin/main"]);
		assert_eq!(sandbox.push(&folder), Err(GitError::NowhereToPush));
		// and a checkout without a branch has nothing to push at all
		sandbox.git(&folder, &["checkout", "--quiet", "--detach"]);
		assert_eq!(sandbox.push(&folder), Err(GitError::NowhereToPush));
		sandbox.git(&elsewhere, &["fetch", "--quiet"]);
		assert_eq!(sandbox.text(&elsewhere, &["for-each-ref", "refs/remotes/origin/topic"]), "");
		let main = sandbox.text(&folder, &["rev-parse", "main"]);
		assert_eq!(sandbox.text(&elsewhere, &["rev-parse", "origin/main"]), main, "the commit landed on main");
	}

	#[test]
	fn push_test_goes_to_the_remote_my_settings_name_for_pushing_and_sends_only_the_branch() {
		let sandbox = Sandbox::new();
		let (folder, elsewhere) = sandbox.with_remote("forked");
		let fork = sandbox.root().join("fork.git");
		fs::create_dir(&fork).expect("a new folder");
		sandbox.git(&fork, &["init", "--quiet", "--bare", "--initial-branch=main"]);
		let add = Invocation::git(Effect::Writes, &folder, &["remote", "add", "fork"]).operand(&fork);
		assert!(sandbox.run(add.expect("a name")).succeeded());
		sandbox.git(&folder, &["config", "branch.main.pushRemote", "fork"]);
		// a tag of my own that is not meant for anybody
		sandbox.commit(&folder, "file", "mine\n");
		sandbox.git(&folder, &["tag", "--annotate", "--message=private", "private-tag"]);
		let mine = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		assert_eq!(sandbox.push(&folder), Ok(Done::Pushed));
		assert_eq!(sandbox.text(&fork, &["rev-parse", "refs/heads/main"]), mine);
		assert_eq!(sandbox.text(&fork, &["for-each-ref", "refs/tags"]), "", "the tag went along");
		// the remote that the branch follows got nothing
		sandbox.git(&elsewhere, &["fetch", "--quiet", "--tags"]);
		assert_ne!(sandbox.text(&elsewhere, &["rev-parse", "origin/main"]), mine);
		assert_eq!(sandbox.text(&elsewhere, &["for-each-ref", "refs/tags"]), "");
	}

	#[test]
	fn push_test_branch_that_follows_itself_in_this_repository_is_not_called_pushed() {
		let sandbox = Sandbox::new();
		let (folder, elsewhere) = sandbox.with_remote("itself");
		sandbox.git(&folder, &["config", "branch.main.remote", "."]);
		sandbox.commit(&folder, "file", "mine\n");
		// nothing leaves this machine, so "pushed" would be a lie
		assert_eq!(sandbox.push(&folder), Err(GitError::NowhereToPush));
		sandbox.git(&elsewhere, &["fetch", "--quiet"]);
		assert_eq!(sandbox.text(&elsewhere, &["rev-list", "--count", "origin/main"]), "1");
	}

	#[test]
	fn push_test_branch_whose_name_starts_with_a_plus_overwrites_nothing() {
		let sandbox = Sandbox::new();
		let (folder, elsewhere) = sandbox.with_remote("plus");
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "+topic"]);
		assert!(
			sandbox
				.run(Invocation::git(
					Effect::Writes,
					&folder,
					&["push", "--quiet", "--set-upstream", "origin", "refs/heads/+topic"]
				))
				.succeeded()
		);
		// somebody else adds a commit to that branch, and i add another one
		sandbox.git(&elsewhere, &["fetch", "--quiet"]);
		sandbox.git(&elsewhere, &["checkout", "--quiet", "--detach", "refs/remotes/origin/+topic"]);
		sandbox.commit(&elsewhere, "file", "theirs\n");
		sandbox.git(&elsewhere, &["push", "--quiet", "origin", "HEAD:refs/heads/+topic"]);
		let theirs = sandbox.text(&elsewhere, &["rev-parse", "HEAD"]);
		sandbox.commit(&folder, "file", "mine\n");
		let refused = sandbox.push(&folder);
		assert!(matches!(refused, Err(GitError::Refused(_))), "{refused:?}");
		sandbox.git(&elsewhere, &["fetch", "--quiet"]);
		assert_eq!(sandbox.text(&elsewhere, &["rev-parse", "refs/remotes/origin/+topic"]), theirs);
	}

	#[test]
	fn push_test_settings_of_the_repository_never_make_a_push_overwrite_or_delete() {
		let settings: [&[&'static str]; 4] = [
			&["config", "remote.origin.push", "+HEAD:refs/heads/main"],
			&["config", "remote.origin.push", "+refs/heads/*:refs/heads/*"],
			&["config", "remote.origin.mirror", "true"],
			&["config", "push.default", "matching"],
		];
		for (number, setting) in settings.into_iter().enumerate() {
			let sandbox = Sandbox::new();
			let (folder, elsewhere) = sandbox.with_remote("forced");
			// somebody else has pushed a commit and a branch that i don't have
			let theirs = sandbox.pushed_from(&elsewhere, "file", "theirs\n");
			sandbox.git(&elsewhere, &["push", "--quiet", "origin", "HEAD:refs/heads/their-branch"]);
			// and i have a second branch that is behind what the remote has under that name
			sandbox.git(&folder, &["branch", "their-branch"]);
			sandbox.git(&folder, setting);
			sandbox.commit(&folder, "file", "mine\n");
			let refused = sandbox.push(&folder);
			assert!(refused.is_err(), "setting {number}: {refused:?}");
			sandbox.git(&elsewhere, &["fetch", "--quiet", "--prune"]);
			assert_eq!(sandbox.text(&elsewhere, &["rev-parse", "origin/main"]), theirs, "setting {number}");
			assert_eq!(sandbox.text(&elsewhere, &["rev-parse", "origin/their-branch"]), theirs, "setting {number}");
		}
	}

	#[test]
	fn pull_test_undo_keeps_what_was_staged_and_what_was_changed_after_staging() {
		let settings: [&[&'static str]; 3] = [
			&["config", "core.bare", "false"],
			// stashing on the way puts the changes back without what was staged
			&["config", "merge.autostash", "true"],
			&["config", "branch.main.mergeOptions", "--autostash"],
		];
		for (number, setting) in settings.into_iter().enumerate() {
			let sandbox = Sandbox::new();
			let (folder, elsewhere) = sandbox.with_remote("staged");
			sandbox.pushed_from(&elsewhere, "file", "theirs\n");
			sandbox.git(&folder, setting);
			// a file that is staged and then changed again, and a new file that is only staged
			fs::write(folder.join("untouched"), b"staged and nowhere else\n").expect("the file is written");
			fs::write(folder.join("new"), b"new\n").expect("the file is written");
			sandbox.git(&folder, &["add", "--all"]);
			fs::write(folder.join("untouched"), b"changed again\n").expect("the file is written");
			let start = sandbox.snapshot(&folder);
			let pulled = sandbox.apply(&folder, Action::Pull(PullFrom::default()));
			assert!(matches!(pulled, Ok(Done::Pulled(_))), "setting {number}: {pulled:?}");
			assert_eq!(sandbox.staged(&folder, "untouched"), b"staged and nowhere else\n", "setting {number}");
			assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Pull"))));
			assert_eq!(sandbox.snapshot(&folder), start, "setting {number}");
		}
	}

	#[test]
	fn pull_test_my_own_settings_for_merges_do_not_change_what_a_pull_is() {
		let settings: [&[&'static str]; 3] = [
			&["config", "branch.main.mergeOptions", "--squash"],
			&["config", "branch.main.mergeOptions", "--no-commit"],
			&["config", "merge.ff", "only"],
		];
		for (number, setting) in settings.into_iter().enumerate() {
			let sandbox = Sandbox::new();
			let (folder, elsewhere) = sandbox.with_remote("settings");
			sandbox.merges(&folder);
			sandbox.pushed_from(&elsewhere, "file", "theirs\n");
			sandbox.commit(&folder, "untouched", "mine\n");
			sandbox.git(&folder, setting);
			let start = sandbox.snapshot(&folder);
			let pulled = sandbox.apply(&folder, Action::Pull(PullFrom::default()));
			assert!(matches!(pulled, Ok(Done::Pulled(_))), "setting {number}: {pulled:?}");
			assert_eq!(sandbox.text(&folder, &["rev-list", "--count", "--merges", "HEAD"]), "1", "setting {number}");
			// the message is the one a pull in a terminal writes
			let subject = sandbox.text(&folder, &["log", "-1", "--format=%s"]);
			assert!(subject.starts_with("Merge branch 'main' of "), "setting {number}: {subject}");
			assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Pull"))));
			assert_eq!(sandbox.snapshot(&folder), start, "setting {number}");
		}
	}

	#[test]
	fn pull_test_first_pull_into_a_repository_without_a_commit_overwrites_no_file_of_mine() {
		for ignored in [false, true] {
			let sandbox = Sandbox::new();
			let (_, elsewhere) = sandbox.with_remote("first");
			sandbox.pushed_from(&elsewhere, "file", "theirs\n");
			let empty = sandbox.repository("empty");
			let add = Invocation::git(Effect::Writes, &empty, &["remote", "add", "origin"]);
			assert!(sandbox.run(add.operand(sandbox.root().join("first.git")).expect("a name")).succeeded());
			sandbox.git(&empty, &["config", "branch.main.remote", "origin"]);
			sandbox.git(&empty, &["config", "branch.main.merge", "refs/heads/main"]);
			fs::write(empty.join("file"), b"nowhere else\n").expect("the file is written");
			if ignored {
				Sandbox::ignoring(&empty, "file\n");
			}
			let pulled = sandbox.apply(&empty, Action::Pull(PullFrom::default()));
			assert_eq!(fs::read(empty.join("file")).expect("readable"), b"nowhere else\n", "{ignored}: {pulled:?}");
			// git itself refuses to overwrite a file that it doesn't ignore
			let said_why = match pulled {
				Err(GitError::IgnoredInTheWay(path)) => ignored && path == Path::new("file"),
				Err(GitError::Refused(_)) => !ignored,
				_ => false,
			};
			assert!(said_why, "{ignored}");
		}
	}

	#[test]
	fn pull_test_file_that_became_a_folder_on_the_other_side_arrives_although_my_folder_was_tracked() {
		let sandbox = Sandbox::new();
		let (folder, elsewhere) = sandbox.with_remote("shapes");
		sandbox.merges(&folder);
		// the others turn a file into a folder and a tracked folder into a file, which is no file of mine in the way
		fs::create_dir(elsewhere.join("folder")).expect("a folder");
		sandbox.commit(&elsewhere, "folder/inside", "1\n");
		sandbox.git(&elsewhere, &["push", "--quiet"]);
		assert!(matches!(sandbox.apply(&folder, Action::Pull(PullFrom::default())), Ok(Done::Pulled(_))));
		sandbox.git(&elsewhere, &["rm", "--quiet", "-r", "folder", "untouched"]);
		fs::create_dir(elsewhere.join("untouched")).expect("a folder");
		sandbox.commit(&elsewhere, "untouched/inside", "1\n");
		sandbox.commit(&elsewhere, "folder", "a file now\n");
		sandbox.git(&elsewhere, &["push", "--quiet"]);
		sandbox.commit(&folder, "file", "mine\n");
		// a pattern that fits a file in the folder ignores nothing, because the file is in the repository
		Sandbox::ignoring(&folder, "inside\n");
		let start = sandbox.snapshot(&folder);
		let pulled = sandbox.apply(&folder, Action::Pull(PullFrom::default()));
		assert!(matches!(pulled, Ok(Done::Pulled(_))), "{pulled:?}");
		assert_eq!(fs::read(folder.join("folder")).expect("a file"), b"a file now\n");
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Pull"))));
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn pull_test_ignored_file_comes_back_where_the_others_need_a_folder() {
		for diverged in [false, true] {
			let sandbox = Sandbox::new();
			let (folder, elsewhere) = sandbox.with_remote("in the way");
			sandbox.merges(&folder);
			fs::create_dir_all(elsewhere.join("notes/deep")).expect("folders");
			sandbox.pushed_from(&elsewhere, "notes/deep/file", "theirs\n");
			Sandbox::ignoring(&folder, "notes\n");
			fs::write(folder.join("notes"), b"nowhere else\n").expect("the file is written");
			if diverged {
				sandbox.commit(&folder, "untouched", "mine\n");
			}
			sandbox.goes_over_and_back(&folder, Action::Pull(PullFrom::default()), &["notes"], &[]);
		}
	}

	#[test]
	fn pull_test_file_that_i_stopped_tracking_myself_is_no_reason_to_refuse_a_pull() {
		let sandbox = Sandbox::new();
		let (folder, elsewhere) = sandbox.with_remote("untracked by me");
		sandbox.merges(&folder);
		// i take a settings file out of the repository, and the others change something else
		sandbox.git(&folder, &["rm", "--quiet", "--cached", "untouched"]);
		sandbox.git(&folder, &["commit", "--quiet", "--message=keep it out"]);
		Sandbox::ignoring(&folder, "untouched\n");
		fs::write(folder.join("untouched"), b"nowhere else\n").expect("the file is written");
		sandbox.pushed_from(&elsewhere, "file", "theirs\n");
		let pulled = sandbox.apply(&folder, Action::Pull(PullFrom::default()));
		assert!(matches!(pulled, Ok(Done::Pulled(_))), "{pulled:?}");
		assert_eq!(fs::read(folder.join("untouched")).expect("still there"), b"nowhere else\n");
		assert_eq!(fs::read(folder.join("file")).expect("arrived"), b"theirs\n");
	}

	#[test]
	fn pull_test_ignored_file_comes_back_from_a_file_whose_name_differs_in_case() {
		for diverged in [false, true] {
			let sandbox = Sandbox::new();
			let (folder, elsewhere) = sandbox.with_remote("case");
			sandbox.merges(&folder);
			sandbox.pushed_from(&elsewhere, "ENV", "theirs\n");
			Sandbox::ignoring(&folder, "env\n");
			fs::write(folder.join("env"), b"nowhere else\n").expect("the file is written");
			// on a disk that tells the two names apart both files can stand side by side
			let one_name_for_both = folder.join("ENV").exists();
			if diverged {
				sandbox.commit(&folder, "untouched", "mine\n");
			}
			if one_name_for_both {
				sandbox.goes_over_and_back(&folder, Action::Pull(PullFrom::default()), &["env"], &[]);
			}
		}
	}

	#[test]
	fn pull_test_ignored_file_in_a_folder_that_becomes_a_file_comes_back_with_an_undo() {
		for diverged in [false, true] {
			let sandbox = Sandbox::new();
			let (folder, elsewhere) = sandbox.with_remote("folder to file");
			sandbox.merges(&folder);
			sandbox.pushed_from(&elsewhere, "notes", "a file of theirs\n");
			// the folder itself is not ignored, only what i keep inside it
			Sandbox::ignoring(&folder, "*.local\n");
			fs::create_dir_all(folder.join("notes/deep")).expect("folders");
			fs::write(folder.join("notes/deep/mine.local"), b"nowhere else\n").expect("the file is written");
			if diverged {
				sandbox.commit(&folder, "untouched", "mine\n");
			}
			let mine = ["notes/deep/mine.local"];
			sandbox.goes_over_and_back(&folder, Action::Pull(PullFrom::default()), &mine, &[]);
		}
	}

	#[test]
	fn pull_test_ignored_file_with_a_name_that_git_could_read_as_something_else_comes_back() {
		// the first name is ignored by a pattern that doesn't fit the name git would make of it
		let names =
			[(":(top)notes", ":*\n"), ("*", "*\n"), ("line\nfeed", "*\n"), ("caf\u{e9} \u{1f600}", "*\n"), ("-dash", "*\n")];
		for (name, pattern) in names {
			let sandbox = Sandbox::new();
			let (folder, elsewhere) = sandbox.with_remote("names");
			sandbox.merges(&folder);
			sandbox.pushed_from(&elsewhere, name, "theirs\n");
			Sandbox::ignoring(&folder, pattern);
			fs::write(folder.join(name), b"nowhere else\n").expect("the file is written");
			sandbox.commit(&folder, "untouched", "mine\n");
			sandbox.goes_over_and_back(&folder, Action::Pull(PullFrom::default()), &[name], &[]);
		}
	}

	#[test]
	fn pull_test_file_that_git_does_not_know_stops_a_merge_also_under_a_name_that_differs_in_case() {
		let sandbox = Sandbox::new();
		let (folder, elsewhere) = sandbox.with_remote("unknown in other letters");
		sandbox.merges(&folder);
		sandbox.pushed_from(&elsewhere, "ENV", "theirs\n");
		sandbox.commit(&folder, "untouched", "mine\n");
		fs::write(folder.join("env"), b"nowhere else\n").expect("the file is written");
		let start = sandbox.snapshot(&folder);
		let pulled = sandbox.apply(&folder, Action::Pull(PullFrom::default()));
		if folder.join("ENV").exists() {
			assert!(pulled.is_err(), "{pulled:?}");
			assert_eq!(sandbox.snapshot(&folder), start, "{pulled:?}");
			assert_eq!(sandbox.undoable(&folder), Ok(None));
		}
	}

	#[test]
	fn pull_test_ignored_file_comes_back_from_a_submodule_whatever_my_settings_for_diffs_say() {
		for setting in ["none", "all"] {
			let sandbox = Sandbox::new();
			// git refuses to clone a submodule from this disk unless my settings allow it
			fs::write(sandbox.root().join("home/.gitconfig"), "[protocol \"file\"]\n\tallow = always\n").expect("written");
			sandbox.committed("inner", &[("file", b"1\n")]);
			let (folder, elsewhere) = sandbox.with_remote("outer");
			sandbox.merges(&folder);
			sandbox.git(&elsewhere, &["submodule", "--quiet", "add", "../inner", "notes"]);
			sandbox.git(&elsewhere, &["commit", "--quiet", "--message=a submodule"]);
			sandbox.git(&elsewhere, &["push", "--quiet"]);
			Sandbox::ignoring(&folder, "notes\n");
			fs::write(folder.join("notes"), b"nowhere else\n").expect("the file is written");
			sandbox.commit(&folder, "untouched", "mine\n");
			let ignore = Invocation::git(Effect::Writes, &folder, &["config"]).operand("diff.ignoreSubmodules");
			assert!(sandbox.run(ignore.and_then(|ignore| ignore.operand(setting)).expect("names")).succeeded());
			sandbox.goes_over_and_back(&folder, Action::Pull(PullFrom::default()), &["notes"], &[]);
		}
	}

	#[test]
	fn pull_test_ignored_file_under_the_name_git_gives_a_file_in_conflict_comes_back() {
		let sandbox = Sandbox::new();
		let (folder, elsewhere) = sandbox.with_remote("folder and file");
		sandbox.merges(&folder);
		let theirs = sandbox.pushed_from(&elsewhere, "data", "a file there\n");
		fs::create_dir(folder.join("data")).expect("a folder");
		sandbox.commit(&folder, "data/mine", "a folder here\n");
		Sandbox::ignoring(&folder, "data~*\n");
		// git moves their file out of the way of my folder, to a name made of what it knows their side by
		let ignored = format!("data~{theirs}");
		fs::write(folder.join(&ignored), b"nowhere else\n").expect("the file is written");
		sandbox.goes_over_and_back(&folder, Action::Pull(PullFrom::default()), &[&ignored], &["merge", "--abort"]);
	}

	#[test]
	fn pull_test_hidden_file_survives_a_pull_that_follows_a_tag_and_one_with_nothing_new() {
		let sandbox = Sandbox::new();
		let (folder, elsewhere) = sandbox.with_remote("follows a tag");
		// my branch follows a tag with words of its own, and the fetch brings no tags along, so git knows what it
		// fetched as a tag and would rather merge it than move to it
		sandbox.commit(&elsewhere, "file", "theirs\n");
		sandbox.git(&elsewhere, &["tag", "--annotate", "--message=words", "v1"]);
		sandbox.git(&elsewhere, &["push", "--quiet", "origin", "main", "v1"]);
		sandbox.git(&folder, &["config", "branch.main.merge", "refs/tags/v1"]);
		sandbox.git(&folder, &["config", "remote.origin.tagOpt", "--no-tags"]);
		sandbox.git(&folder, &["update-index", "--assume-unchanged", "untouched"]);
		fs::write(folder.join("untouched"), b"nowhere else\n").expect("written");
		// and something staged, for which git refuses a merge of two lines of commits
		fs::write(folder.join("mine too"), b"staged\n").expect("written");
		sandbox.git(&folder, &["add", "mine too"]);
		let pulled = sandbox.apply(&folder, Action::Pull(PullFrom::default()));
		assert_eq!(fs::read(folder.join("untouched")).expect("readable"), b"nowhere else\n", "{pulled:?}");
		assert!(matches!(pulled, Ok(Done::Pulled(_))), "{pulled:?}");
		assert_eq!(fs::read(folder.join("file")).expect("readable"), b"theirs\n");
		// with a commit of my own and nothing new on the other side there is nothing to merge and nothing to refuse
		sandbox.git(&folder, &["commit", "--quiet", "--message=mine"]);
		let start = sandbox.snapshot(&folder);
		assert_eq!(sandbox.apply(&folder, Action::Pull(PullFrom::default())), Ok(Done::Quietly));
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn pull_test_followed_branch_that_is_gone_on_the_remote_is_not_called_a_pull() {
		let sandbox = Sandbox::new();
		let (folder, elsewhere) = sandbox.with_remote("gone");
		sandbox.git(&elsewhere, &["push", "--quiet", "origin", "HEAD:refs/heads/topic"]);
		sandbox.git(&folder, &["fetch", "--quiet"]);
		sandbox.git(&folder, &["checkout", "--quiet", "--track", "origin/topic"]);
		sandbox.git(&elsewhere, &["push", "--quiet", "origin", "--delete", "topic"]);
		// nothing was merged, and to say nothing would look like a branch that is up to date
		let pulled = sandbox.apply(&folder, Action::Pull(PullFrom::default()));
		assert_eq!(pulled, Err(GitError::NoOneBranchToPull));
	}

	#[test]
	fn pull_test_branch_that_follows_an_address_without_a_remote_of_that_name_is_pulled() {
		let sandbox = Sandbox::new();
		let (folder, elsewhere) = sandbox.with_remote("address");
		let theirs = sandbox.pushed_from(&elsewhere, "file", "theirs\n");
		let address = Invocation::git(Effect::Writes, &folder, &["config"]).operand("branch.main.remote");
		let address = address.and_then(|address| address.operand(sandbox.root().join("address.git")));
		assert!(sandbox.run(address.expect("names")).succeeded());
		let pulled = sandbox.apply(&folder, Action::Pull(PullFrom::default()));
		assert!(matches!(pulled, Ok(Done::Pulled(_))), "{pulled:?}");
		assert_eq!(sandbox.text(&folder, &["rev-parse", "HEAD"]), theirs);
	}

	#[test]
	fn pull_test_first_pull_into_a_repository_without_a_commit_offers_no_undo() {
		let sandbox = Sandbox::new();
		let (_, elsewhere) = sandbox.with_remote("first");
		let theirs = sandbox.text(&elsewhere, &["rev-parse", "HEAD"]);
		let empty = sandbox.repository("empty");
		let add = Invocation::git(Effect::Writes, &empty, &["remote", "add", "origin"]);
		assert!(sandbox.run(add.operand(sandbox.root().join("first.git")).expect("a name")).succeeded());
		sandbox.git(&empty, &["config", "branch.main.remote", "origin"]);
		sandbox.git(&empty, &["config", "branch.main.merge", "refs/heads/main"]);
		// it says that their commits arrived, with no number under which to take them back
		assert_eq!(sandbox.apply(&empty, Action::Pull(PullFrom::default())), Ok(Done::PulledFirst));
		assert_eq!(sandbox.text(&empty, &["rev-parse", "HEAD"]), theirs);
		assert_eq!(sandbox.undoable(&empty), Ok(None));
	}

	#[test]
	fn fetch_test_remote_branch_that_is_gone_stays_here_whatever_my_settings_say() {
		let sandbox = Sandbox::new();
		let (folder, elsewhere) = sandbox.with_remote("pruned");
		sandbox.git(&elsewhere, &["push", "--quiet", "origin", "HEAD:refs/heads/short-lived"]);
		assert_eq!(sandbox.apply(&folder, Action::Fetch(FetchFrom::default())), Ok(Done::Quietly));
		let kept = sandbox.text(&folder, &["rev-parse", "origin/short-lived"]);
		sandbox.git(&elsewhere, &["push", "--quiet", "origin", "--delete", "short-lived"]);
		sandbox.pushed_from(&elsewhere, "file", "2\n");
		sandbox.git(&folder, &["config", "fetch.prune", "true"]);
		// without the tick nothing is removed, whatever my settings say
		assert_eq!(sandbox.apply(&folder, Action::Fetch(FetchFrom::default())), Ok(Done::Quietly));
		assert!(matches!(sandbox.apply(&folder, Action::Pull(PullFrom::default())), Ok(Done::Pulled(_))));
		assert_eq!(sandbox.text(&folder, &["rev-parse", "origin/short-lived"]), kept);
	}

	#[test]
	fn pull_test_what_others_pushed_arrives_and_undo_takes_it_back_around_my_own_changes() {
		let sandbox = Sandbox::new();
		let (folder, elsewhere) = sandbox.with_remote("pulled");
		let theirs = sandbox.pushed_from(&elsewhere, "file", "theirs\n");
		// a change of mine that is not committed, in a file the pull doesn't touch
		fs::write(folder.join("untouched"), b"my own work\n").expect("the file is written");
		let start = sandbox.snapshot(&folder);
		let Ok(Done::Pulled(entry)) = sandbox.apply(&folder, Action::Pull(PullFrom::default())) else { panic!("pulled") };
		assert_eq!(sandbox.text(&folder, &["rev-parse", "HEAD"]), theirs);
		assert_eq!(fs::read(folder.join("file")).expect("readable"), b"theirs\n");
		assert_eq!(fs::read(folder.join("untouched")).expect("readable"), b"my own work\n");
		let undone = sandbox.apply(&folder, Action::Undo(Some(entry)));
		assert_eq!(undone, Ok(Done::Undone(String::from("Pull"))));
		assert_eq!(sandbox.snapshot(&folder), start);
		// nothing new to pull changes nothing and leaves nothing to undo
		sandbox.git(&folder, &["pull", "--quiet"]);
		assert_eq!(sandbox.apply(&folder, Action::Pull(PullFrom::default())), Ok(Done::Quietly));
		assert_eq!(sandbox.undoable(&folder), Ok(None));
	}

	#[test]
	fn pull_test_my_commits_and_theirs_are_merged_and_undo_leaves_only_mine() {
		let sandbox = Sandbox::new();
		let (folder, elsewhere) = sandbox.with_remote("diverged");
		sandbox.merges(&folder);
		sandbox.pushed_from(&elsewhere, "file", "theirs\n");
		sandbox.commit(&folder, "untouched", "mine\n");
		let start = sandbox.snapshot(&folder);
		assert!(matches!(sandbox.apply(&folder, Action::Pull(PullFrom::default())), Ok(Done::Pulled(_))));
		assert_eq!(sandbox.text(&folder, &["rev-list", "--count", "--merges", "HEAD"]), "1");
		assert_eq!(fs::read(folder.join("file")).expect("readable"), b"theirs\n");
		let merge = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Pull"))));
		assert_eq!(sandbox.snapshot(&folder), start);
		// the merge commit that no branch holds anymore stays in the repository
		sandbox.git(&folder, &["reflog", "expire", "--expire=now", "--all"]);
		sandbox.git(&folder, &["gc", "--quiet", "--prune=now"]);
		let kept = Invocation::git(Effect::Reads, &folder, &["cat-file", "-e"]).operand(merge);
		assert!(sandbox.run(kept.expect("a name")).succeeded());
	}

	#[test]
	fn pull_test_undo_refuses_where_a_change_of_mine_is_in_the_way() {
		let sandbox = Sandbox::new();
		let (folder, elsewhere) = sandbox.with_remote("in the way");
		sandbox.pushed_from(&elsewhere, "file", "theirs\n");
		assert!(matches!(sandbox.apply(&folder, Action::Pull(PullFrom::default())), Ok(Done::Pulled(_))));
		// work on top of what the pull brought
		fs::write(folder.join("file"), b"theirs\nand my own line\n").expect("the file is written");
		let start = sandbox.snapshot(&folder);
		let refused = sandbox.apply(&folder, Action::Undo(None));
		assert!(matches!(refused, Err(GitError::Refused(_))), "{refused:?}");
		assert_eq!(sandbox.snapshot(&folder), start);
		// and once the change is out of the way, the same undo still works, although the file was written anew
		fs::write(folder.join("file"), b"theirs\n").expect("the file is written");
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Pull"))));
		assert_eq!(fs::read(folder.join("file")).expect("readable"), b"1\n");
	}

	#[test]
	fn pull_test_conflict_is_said_in_the_words_of_git_and_is_no_action_to_undo() {
		let sandbox = Sandbox::new();
		let (folder, elsewhere) = sandbox.with_remote("conflict");
		sandbox.merges(&folder);
		sandbox.pushed_from(&elsewhere, "file", "theirs\n");
		sandbox.commit(&folder, "file", "mine\n");
		let mine = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		let refused = sandbox.apply(&folder, Action::Pull(PullFrom::default())).expect_err("both changed the same line");
		assert!(refused.to_string().to_lowercase().contains("conflict"), "{refused}");
		assert_eq!(sandbox.text(&folder, &["rev-parse", "HEAD"]), mine);
		let repository = sandbox.open(&folder);
		assert!(matches!(Sandbox::state_in(&repository, "file"), FileState::Conflicted(_)));
		// the merge is still going on, and it is ended or aborted, not undone
		assert_eq!(sandbox.undoable(&folder), Ok(None));
	}

	#[test]
	fn fetch_test_password_in_the_address_of_a_remote_is_never_shown_in_the_activity_log() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("secret address", &[("file", b"1\n")]);
		// nothing listens there, so git gives up at once and nothing leaves this machine
		let address = "http://somebody:HUNTER2@127.0.0.1:1/repository.git";
		let add = Invocation::git(Effect::Writes, &folder, &["remote", "add", "origin"]).operand(address);
		assert!(sandbox.run(add.expect("a name")).succeeded());
		for file in fs::read_dir(sandbox.root().join("log")).expect("the log folder") {
			fs::write(file.expect("a log file").path(), b"").expect("emptied");
		}
		let refused = sandbox.apply(&folder, Action::Fetch(FetchFrom::default())).expect_err("nobody answers");
		assert!(!refused.to_string().contains("HUNTER2"), "{refused}");
		assert!(!sandbox.log_shows(b"HUNTER2"), "the password is shown in the activity log");
		assert!(sandbox.log_holds(b"127.0.0.1"), "the fetch itself is logged");
	}

	#[test]
	fn pull_test_ignored_file_of_mine_is_never_overwritten_for_good() {
		for (number, (mine, diverged)) in [
			("secrets.env", false),
			("secrets.env", true),
			// a whole ignored folder stands where the pull brings a file
			("secrets.env/inside", false),
		]
		.into_iter()
		.enumerate()
		{
			let sandbox = Sandbox::new();
			let (folder, elsewhere) = sandbox.with_remote("ignored");
			sandbox.merges(&folder);
			Sandbox::ignoring(&folder, "secrets.env\n");
			let file = folder.join(mine);
			fs::create_dir_all(file.parent().expect("a folder")).expect("a folder");
			fs::write(&file, b"nowhere else\n").expect("the file is written");
			if diverged {
				sandbox.commit(&folder, "untouched", "mine\n");
			}
			sandbox.pushed_from(&elsewhere, "secrets.env", "theirs\n");
			let start = sandbox.snapshot(&folder);
			// a refused pull is as good as one whose undo brings the file back
			let pulled = sandbox.apply(&folder, Action::Pull(PullFrom::default()));
			let undone = sandbox.apply(&folder, Action::Undo(None));
			assert_eq!(sandbox.snapshot(&folder), start, "case {number}: {pulled:?}, {undone:?}");
		}
	}

	#[test]
	fn pull_test_undo_never_overwrites_an_ignored_file_that_was_written_since() {
		let sandbox = Sandbox::new();
		let (folder, elsewhere) = sandbox.with_remote("ignored since");
		// somebody takes a file with settings out of the repository and has git ignore it
		fs::write(elsewhere.join(".gitignore"), b"file\n").expect("the file is written");
		sandbox.git(&elsewhere, &["rm", "--quiet", "--cached", "file"]);
		sandbox.git(&elsewhere, &["add", ".gitignore"]);
		sandbox.git(&elsewhere, &["commit", "--quiet", "--message=ignore it"]);
		sandbox.git(&elsewhere, &["push", "--quiet"]);
		assert!(matches!(sandbox.apply(&folder, Action::Pull(PullFrom::default())), Ok(Done::Pulled(_))));
		fs::write(folder.join("file"), b"nowhere else\n").expect("the file is written");
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(fs::read(folder.join("file")).expect("readable"), b"nowhere else\n", "{undone:?}");
	}

	#[test]
	fn pull_test_undo_never_takes_back_a_commit_made_in_a_terminal_while_it_was_fetching() {
		for ending in ["exit 0", "exit 1"] {
			let sandbox = Sandbox::new();
			let (folder, elsewhere) = sandbox.with_remote("slow");
			sandbox.pushed_from(&elsewhere, "file", "theirs\n");
			// the hook stands for a slow network, once with a fetch that works and once with one that fails
			let slow = format!("if [ \"$1\" = prepared ] && grep -q refs/remotes/; then /bin/sleep 2; {ending}; fi");
			Sandbox::with_hook(&folder, "reference-transaction", &slow);
			let repository = sandbox.open(&folder);
			let terminal = async {
				Timer::after(Duration::from_millis(700)).await;
				fs::write(folder.join("mine"), b"mine\n").expect("the file is written");
				let commands: [&[&'static str]; 2] = [&["add", "mine"], &["commit", "--quiet", "--message=in a terminal"]];
				for command in commands {
					let command = Invocation::git(Effect::Writes, &folder, command);
					let outcome = sandbox.runner().run(command).await.expect("it starts");
					assert!(outcome.succeeded(), "{outcome:?}");
				}
			};
			let (pulled, ()) = smol::block_on(future::zip(repository.apply(Action::Pull(PullFrom::default())), terminal));
			let undone = sandbox.apply(&folder, Action::Undo(None));
			assert_eq!(
				sandbox.text(&folder, &["log", "--format=%s", "--grep=in a terminal", "main"]),
				"in a terminal",
				"{ending}: the commit left the branch: {pulled:?}, {undone:?}"
			);
			assert!(folder.join("mine").exists(), "{ending}: the file is gone");
		}
	}

	#[test]
	fn pull_test_undo_brings_back_what_was_staged_when_the_pull_held_the_same() {
		let sandbox = Sandbox::new();
		let (folder, elsewhere) = sandbox.with_remote("same change");
		sandbox.pushed_from(&elsewhere, "file", "the same fix\n");
		fs::write(folder.join("file"), b"the same fix\n").expect("the file is written");
		sandbox.git(&folder, &["add", "--all"]);
		let start = sandbox.snapshot(&folder);
		let pulled = sandbox.apply(&folder, Action::Pull(PullFrom::default()));
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(sandbox.snapshot(&folder), start, "{pulled:?}, {undone:?}");
	}

	#[test]
	fn pull_test_failure_halfway_does_not_leave_the_files_of_others_staged_here() {
		let sandbox = Sandbox::new();
		let (folder, elsewhere) = sandbox.with_remote("locked branch");
		sandbox.pushed_from(&elsewhere, "file", "theirs\n");
		let start = sandbox.snapshot(&folder);
		let lock = folder.join(".git/refs/heads/main.lock");
		fs::write(&lock, b"").expect("a lock");
		let pulled = sandbox.apply(&folder, Action::Pull(PullFrom::default()));
		assert!(pulled.is_err(), "{pulled:?}");
		fs::remove_file(&lock).expect("the test's own lock");
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(sandbox.snapshot(&folder), start, "{pulled:?}, {undone:?}");
	}

	#[test]
	fn pull_test_undo_that_is_refused_halfway_moves_nothing() {
		let sandbox = Sandbox::new();
		let (folder, elsewhere) = sandbox.with_remote("locked undo");
		sandbox.pushed_from(&elsewhere, "file", "theirs\n");
		assert!(matches!(sandbox.apply(&folder, Action::Pull(PullFrom::default())), Ok(Done::Pulled(_))));
		let start = sandbox.snapshot(&folder);
		fs::write(folder.join(".git/refs/heads/main.lock"), b"").expect("a lock");
		let refused = sandbox.apply(&folder, Action::Undo(None));
		assert!(refused.is_err(), "{refused:?}");
		// committed now, the staged files would take back what the others pushed
		assert_eq!(sandbox.snapshot(&folder), start, "{refused:?}");
	}

	#[test]
	fn pull_test_commits_made_in_a_submodule_without_a_branch_stay_checked_out_or_come_back() {
		let sandbox = Sandbox::new();
		// git refuses to clone a submodule from this disk unless my settings allow it
		fs::write(sandbox.root().join("home/.gitconfig"), "[protocol \"file\"]\n\tallow = always\n").expect("written");
		sandbox.committed("inner", &[("file", b"1\n")]);
		let (folder, elsewhere) = sandbox.with_remote("outer");
		sandbox.git(&folder, &["submodule", "--quiet", "add", "../inner", "inner"]);
		sandbox.git(&folder, &["commit", "--quiet", "--message=a submodule"]);
		sandbox.git(&folder, &["push", "--quiet"]);
		sandbox.git(&elsewhere, &["pull", "--quiet"]);
		sandbox.pushed_from(&elsewhere, "file", "theirs\n");
		let inner = folder.join("inner");
		sandbox.git(&inner, &["checkout", "--quiet", "--detach"]);
		sandbox.commit(&inner, "file", "work in the submodule\n");
		let mine = sandbox.text(&inner, &["rev-parse", "HEAD"]);
		sandbox.git(&folder, &["config", "submodule.recurse", "true"]);
		let pulled = sandbox.apply(&folder, Action::Pull(PullFrom::default()));
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(
			sandbox.text(&inner, &["rev-parse", "HEAD"]),
			mine,
			"no branch holds the commit: {pulled:?}, {undone:?}"
		);
	}

	#[test]
	fn fetch_test_token_in_the_query_of_an_address_never_reaches_the_error_message() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("secret query", &[("file", b"1\n")]);
		let address = "http://127.0.0.1:1/repository.git?private_token=HUNTER2";
		let add = Invocation::git(Effect::Writes, &folder, &["remote", "add", "origin"]).operand(address);
		assert!(sandbox.run(add.expect("a name")).succeeded());
		let refused = sandbox.apply(&folder, Action::Fetch(FetchFrom::default())).expect_err("nobody answers");
		assert!(!refused.to_string().contains("HUNTER2"), "{refused}");
	}

	#[test]
	fn pull_test_undo_that_was_refused_once_still_brings_back_what_was_staged_after_a_cleanup() {
		let sandbox = Sandbox::new();
		let (folder, elsewhere) = sandbox.with_remote("refused once");
		sandbox.pushed_from(&elsewhere, "gone", "1\n");
		let pulled = sandbox.apply(&folder, Action::Pull(PullFrom::default()));
		assert!(matches!(pulled, Ok(Done::Pulled(_))), "{pulled:?}");
		fs::remove_file(elsewhere.join("gone")).expect("removed");
		sandbox.pushed_from(&elsewhere, "file", "the same fix\n");
		// what is staged here is what arrives, so it is in the index tree alone once the pull is undone
		fs::write(folder.join("file"), b"the same fix\n").expect("the file is written");
		sandbox.git(&folder, &["add", "--all"]);
		let start = sandbox.snapshot(&folder);
		let pulled = sandbox.apply(&folder, Action::Pull(PullFrom::default()));
		assert!(matches!(pulled, Ok(Done::Pulled(_))), "{pulled:?}");
		// a file that git doesn't know stands where the way back writes one
		fs::write(folder.join("gone"), b"in the way\n").expect("the file is written");
		let refused = sandbox.apply(&folder, Action::Undo(None));
		assert!(matches!(refused, Err(GitError::Refused(_))), "{refused:?}");
		sandbox.git(&folder, &["gc", "--quiet", "--prune=now"]);
		fs::remove_file(folder.join("gone")).expect("removed");
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(sandbox.snapshot(&folder), start, "{undone:?}");
	}

	#[test]
	fn pull_test_branch_that_was_checked_out_during_the_fetch_gets_nothing_merged_into_it() {
		// a terminal checks out another branch while the fetch runs
		let sandbox = Sandbox::with_program(
			"case \"$*\" in fetch*) git \"$@\"; status=$?; git checkout --quiet -b elsewhere; exit $status;; esac\nexec git \"$@\"",
		);
		let (folder, elsewhere) = sandbox.with_remote("during the fetch");
		sandbox.pushed_from(&elsewhere, "file", "theirs\n");
		let before = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		assert_eq!(sandbox.apply(&folder, Action::Pull(PullFrom::default())), Err(GitError::MovedMeanwhile));
		assert_eq!(sandbox.text(&folder, &["symbolic-ref", "HEAD"]), "refs/heads/elsewhere");
		assert_eq!(sandbox.text(&folder, &["rev-parse", "HEAD"]), before);
		assert_eq!(sandbox.text(&folder, &["rev-parse", "refs/heads/main"]), before);
		assert_eq!(sandbox.undoable(&folder), Ok(None));
	}

	#[test]
	fn fetch_test_submodule_is_left_out_whatever_a_file_of_the_repository_says() {
		for action in [Action::Fetch(FetchFrom::default()), Action::Pull(PullFrom::default())] {
			let sandbox = Sandbox::new();
			let (folder, elsewhere) = sandbox.with_remote("with a submodule");
			sandbox.merges(&folder);
			// a repository inside, whose remote is not there, so a fetch that goes into it fails
			let inner = folder.join("inner");
			fs::create_dir(&inner).expect("a new folder");
			sandbox.git(&inner, &["init", "--quiet", "--initial-branch=main"]);
			sandbox.commit(&inner, "file", "first\n");
			sandbox.git(&inner, &["remote", "add", "origin", "../../nowhere.git"]);
			// a file of the repository says to fetch in there every time
			fs::write(
				folder.join(".gitmodules"),
				"[submodule \"inner\"]\n\tpath = inner\n\turl = ../nowhere.git\n\tfetchRecurseSubmodules = true\n",
			)
			.expect("written");
			sandbox.git(&folder, &["config", "submodule.inner.url", "../nowhere.git"]);
			sandbox.commit(&folder, "mine", "with a submodule\n");
			let theirs = sandbox.pushed_from(&elsewhere, "theirs", "theirs\n");
			let done = sandbox.apply(&folder, action.clone());
			assert!(done.is_ok(), "{action:?}: {done:?}");
			assert_eq!(sandbox.text(&folder, &["rev-parse", "refs/remotes/origin/main"]), theirs, "{action:?}");
		}
	}

	#[test]
	fn pull_test_my_setting_to_fetch_every_remote_merges_nothing_of_another_remote() {
		let sandbox = Sandbox::new();
		fs::write(sandbox.root().join("home/.gitconfig"), "[fetch]\n\tall = true\n").expect("written");
		let (folder, elsewhere) = sandbox.with_remote("followed");
		let (_, stranger) = sandbox.with_remote("stranger");
		sandbox.pushed_from(&stranger, "stranger", "not what main follows\n");
		sandbox.configured(&folder, "remote.stranger.url", "../stranger.git");
		// as after adding a remote with one tracked branch
		sandbox.configured(&folder, "remote.stranger.fetch", "+refs/heads/main:refs/remotes/stranger/main");
		// the branch that main follows is gone on its remote
		sandbox.git(&elsewhere, &["push", "--quiet", "origin", "main:kept"]);
		let remote = sandbox.root().join("followed.git");
		sandbox.git(&remote, &["update-ref", "-d", "refs/heads/main"]);
		let before = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		let pulled = sandbox.apply(&folder, Action::Pull(PullFrom::default()));
		assert_eq!(sandbox.text(&folder, &["rev-parse", "HEAD"]), before, "{pulled:?}");
		assert_eq!(pulled, Err(GitError::NoOneBranchToPull));
	}

	#[test]
	fn push_test_hook_that_refuses_keeps_everything_here() {
		let sandbox = Sandbox::new();
		let (folder, elsewhere) = sandbox.with_remote("hooked");
		Sandbox::with_hook(&folder, "pre-push", "echo not today >&2; exit 1");
		sandbox.commit(&folder, "file", "mine\n");
		let start = sandbox.snapshot(&folder);
		let refused = sandbox.push(&folder);
		let Err(GitError::Refused(refusal)) = refused else { panic!("the hook refuses: {refused:?}") };
		assert!(String::from_utf8_lossy(&refusal.errors).contains("not today"), "{refusal:?}");
		assert_eq!(sandbox.snapshot(&folder), start);
		sandbox.git(&elsewhere, &["fetch", "--quiet"]);
		assert_eq!(sandbox.text(&elsewhere, &["rev-list", "--count", "origin/main"]), "1");
	}

	#[test]
	fn push_test_hook_is_left_out_only_by_the_push_that_asks_for_it_and_never_by_one_without_a_sheet() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("unhooked");
		let asked = sandbox.root().join("asked");
		let refuse = format!("echo x >> '{}'; exit 1", asked.display());
		Sandbox::with_hook(&folder, "pre-push", &refuse);
		sandbox.commit(&folder, "file", "mine\n");
		let mine = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		let quick = smol::block_on(sandbox.open(&folder).place_to_push()).expect("a place");
		assert_eq!(quick.hooks, Hooks::Run);
		let set_up = sandbox.entries().len();
		let unverified = || {
			let commands = sandbox.entries().into_iter().skip(set_up);
			let commands = commands.map(|entry| entry.command);
			let commands = commands.filter(|command| command.contains(" push "));
			let unverified = commands.map(|command| command.contains("--no-verify"));
			unverified.collect::<Vec<_>>()
		};
		let refused = sandbox.apply(&folder, Action::Push(quick.clone()));
		assert!(matches!(refused, Err(GitError::Refused(_))), "{refused:?}");
		let skipping = PushTo { hooks: Hooks::Skipped, ..quick.clone() };
		assert_eq!(sandbox.apply(&folder, Action::Push(skipping)), Ok(Done::Pushed));
		assert_eq!(sandbox.names_at("unhooked.git"), format!("refs/heads/main {mine}"));
		assert_eq!(unverified(), [false, true]);
		// the hook ran once, for the push that did not ask to leave it out
		assert_eq!(fs::read(&asked).expect("asked once"), b"x\n");
		// and the push after it meets the hook again
		sandbox.commit(&folder, "file", "more\n");
		let refused = sandbox.apply(&folder, Action::Push(quick));
		assert!(matches!(refused, Err(GitError::Refused(_))), "{refused:?}");
		assert_eq!(sandbox.names_at("unhooked.git"), format!("refs/heads/main {mine}"));
	}

	#[test]
	fn force_push_test_hook_is_left_out_where_the_sheet_asked_for_it_and_the_lease_still_holds() {
		let sandbox = Sandbox::new();
		let (folder, elsewhere) = sandbox.diverged("forced past");
		let asked = sandbox.root().join("asked");
		let refuse = format!("touch '{}'; exit 1", asked.display());
		Sandbox::with_hook(&folder, "pre-push", &refuse);
		let push = PushTo { hooks: Hooks::Skipped, ..PushTo::main() };
		let confirm = || {
			let repository = sandbox.open(&folder);
			smol::block_on(repository.replaced_by_force_push(&push)).expect("a place")
		};
		// the remote moves once more after the sheet was shown, and git still refuses to replace that
		let shown = confirm();
		sandbox.pushed_from(&elsewhere, "file", "theirs once more\n");
		let on_remote = sandbox.names_at("forced past.git");
		let refused = sandbox.apply(&folder, Action::ForcePush(shown));
		assert!(matches!(refused, Err(GitError::Refused(_))), "{refused:?}");
		assert_eq!(sandbox.names_at("forced past.git"), on_remote);
		assert_eq!(sandbox.apply(&folder, Action::Fetch(FetchFrom::default())), Ok(Done::Quietly));
		let shown = confirm();
		let sends = shown.sends.clone();
		assert_eq!(sandbox.apply(&folder, Action::ForcePush(shown)), Ok(Done::Pushed));
		assert_eq!(sandbox.names_at("forced past.git"), format!("refs/heads/main {sends}"));
		assert!(!asked.exists(), "the hook ran");
		let commands = sandbox.entries().into_iter().map(|entry| entry.command);
		let forced = commands.filter(|command| command.contains("--force-with-lease"));
		let unverified = forced.map(|command| command.contains("--no-verify"));
		assert_eq!(unverified.collect::<Vec<_>>(), [true, true]);
	}

	#[test]
	fn push_test_tick_that_leaves_the_hooks_out_leaves_out_no_question_and_a_force_push_needs_none() {
		let sandbox = Sandbox::new().allowing_local_clones();
		let outer = sandbox.with_missing_commit_in_submodule();
		sandbox.git(&outer, &["commit", "--quiet", "--message=missing there"]);
		let place = smol::block_on(sandbox.open(&outer).place_to_push()).expect("a place");
		let skipping = PushTo { hooks: Hooks::Skipped, ..place };
		let there = sandbox.names_at("outer.git");
		let shown = smol::block_on(sandbox.open(&outer).replaced_by_force_push(&skipping));
		// the tick is about the hooks of this repository, and what git starts inside a submodule is no hook
		sandbox.git(&outer, &["config", "push.recurseSubmodules", "check"]);
		let refused = sandbox.apply(&outer, Action::Push(skipping));
		assert!(matches!(refused, Err(GitError::NamesPrograms(_))), "{refused:?}");
		assert_eq!(sandbox.names_at("outer.git"), there);
		// a force push looks into no submodule, also where my settings have a push do that
		let forced = sandbox.apply(&outer, Action::ForcePush(shown.expect("a place")));
		assert_eq!(forced, Ok(Done::Pushed));
		assert!(!sandbox.root().join("ran").exists(), "the program ran before anybody was asked");
		let commands = sandbox.entries().into_iter().map(|entry| entry.command);
		let sent = commands.filter(|command| command.contains("--no-verify"));
		assert_eq!(sent.count(), 1, "only the force push went out");
	}

	impl Sandbox {
		/// adds a setting whose name or value is only known while the test runs
		fn configured(&self, folder: &Path, name: &str, value: &str) {
			let add = Invocation::git(Effect::Writes, folder, &["config", "--add"]).operand(name);
			let outcome = self.run(add.expect("a name").value(value));
			assert!(outcome.succeeded(), "{name}: {outcome:?}");
		}

		/// a program that leaves a trace when it runs, and the trace
		fn traced(&self) -> (String, PathBuf) {
			let (program, trace) = (self.root().join("planted"), self.root().join("ran"));
			let script = format!("#!/bin/sh\n/usr/bin/touch '{}'\nexit 1\n", trace.display());
			fs::write(&program, script).expect("the program is written");
			Self::make_executable(&program);
			(program.display().to_string(), trace)
		}

		/// opens a repository without any permission and does something there, unless the app asks first
		fn unasked(&self, folder: &Path, action: Action) -> Result<Done, GitError> {
			let opened = Repository::open(folder, Arc::clone(self.runner()), &[]);
			smol::block_on(opened)?;
			self.apply(folder, action)
		}
	}

	#[test]
	fn fetch_test_remote_named_like_an_option_runs_no_program() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("option");
		let (program, trace) = sandbox.traced();
		sandbox.configured(&folder, &format!("remote.--upload-pack={program}.url"), "../option.git");
		let fetched = sandbox.unasked(&folder, Action::Fetch(FetchFrom::default()));
		assert!(!trace.exists(), "a program ran unasked: {fetched:?}");
	}

	#[test]
	fn fetch_test_address_put_together_from_two_settings_runs_no_program() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("put together");
		let (program, trace) = sandbox.traced();
		// `x:y` becomes `planted::y`, and git looks for `git remote-planted`, which can be an alias
		sandbox.configured(&folder, "url.planted:.insteadOf", "x");
		sandbox.configured(&folder, "remote.crafted.url", "x:y");
		sandbox.configured(&folder, "alias.remote-planted", &format!("!{program}"));
		let fetched = sandbox.unasked(&folder, Action::Fetch(FetchFrom::default()));
		assert!(!trace.exists(), "a program ran unasked: {fetched:?}");
	}

	#[test]
	fn pull_test_address_in_a_file_beside_the_settings_runs_no_program() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("beside");
		let (program, trace) = sandbox.traced();
		fs::create_dir_all(folder.join(".git/remotes")).expect("a folder");
		fs::write(folder.join(".git/remotes/crafted"), "URL: planted::y\n").expect("written");
		sandbox.configured(&folder, "alias.remote-planted", &format!("!{program}"));
		sandbox.git(&folder, &["config", "branch.main.remote", "crafted"]);
		let pulled = sandbox.unasked(&folder, Action::Pull(PullFrom::default()));
		assert!(!trace.exists(), "a program ran unasked: {pulled:?}");
	}

	#[test]
	fn fetch_test_passwords_in_my_own_settings_never_reach_the_activity_log() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("my own");
		fs::write(
			sandbox.root().join("home/.gitconfig"),
			"[sendemail]\n\tsmtpPass = HUNTER2\n[imap]\n\tpass = HUNTER3\n[http]\n\tproxy = somebody:HUNTER4@proxy.invalid:3128\n\textraHeader = Cookie: session=HUNTER5\n",
		)
		.expect("written");
		assert_eq!(sandbox.apply(&folder, Action::Fetch(FetchFrom::default())), Ok(Done::Quietly));
		let logged =
			["HUNTER2", "HUNTER3", "HUNTER4", "HUNTER5"].into_iter().filter(|secret| sandbox.log_holds(secret.as_bytes()));
		assert_eq!(logged.collect::<Vec<_>>(), [""; 0]);
	}

	#[test]
	fn fetch_test_program_named_for_the_cleanup_after_a_fetch_does_not_run() {
		let sandbox = Sandbox::new();
		let (folder, elsewhere) = sandbox.with_remote("cleanup");
		let (program, trace) = sandbox.traced();
		// two packs where one is the limit, so git cleans up after the fetch
		sandbox.git(&folder, &["repack", "--quiet"]);
		sandbox.commit(&folder, "file", "mine\n");
		sandbox.git(&folder, &["repack", "--quiet"]);
		// an object that nothing holds, as every change that was staged and changed again leaves one
		fs::write(folder.join("untracked"), "nowhere\n").expect("written");
		let object = sandbox.text(&folder, &["hash-object", "-w", "untracked"]);
		let (start, rest) = object.split_at(2);
		let object = folder.join(".git/objects").join(start).join(rest);
		Sandbox::make_executable(&object);
		// older than the two weeks that git keeps such an object without asking anybody
		let old = SystemTime::now() - Duration::from_secs(30 * 24 * 60 * 60);
		let object = fs::File::options().write(true).open(object);
		let aged = object.and_then(|object| object.set_modified(old));
		aged.expect("an older time");
		for (name, value) in [
			("gc.recentObjectsHook", program.as_str()),
			// the sandbox has git clean up nowhere else
			("maintenance.auto", "true"),
			("gc.auto", "6700"),
			("gc.autoPackLimit", "1"),
			("gc.autoDetach", "false"),
			("maintenance.autoDetach", "false"),
			("maintenance.strategy", "gc"),
		] {
			sandbox.configured(&folder, name, value);
		}
		sandbox.pushed_from(&elsewhere, "theirs", "theirs\n");
		let fetched = sandbox.unasked(&folder, Action::Fetch(FetchFrom::default()));
		assert!(!trace.exists(), "a program ran unasked: {fetched:?}");
	}

	#[test]
	fn fetch_test_address_whose_kind_is_written_in_capitals_runs_no_program() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("capitals");
		let (program, trace) = sandbox.traced();
		// git speaks `ssh` itself, but looks for `git remote-SSH` here, which can be an alias
		sandbox.configured(&folder, "remote.crafted.url", "SSH://host.invalid/repo");
		sandbox.configured(&folder, "alias.remote-SSH", &format!("!{program}"));
		let fetched = sandbox.unasked(&folder, Action::Fetch(FetchFrom::default()));
		assert!(!trace.exists(), "a program ran unasked: {fetched:?}");
	}

	#[test]
	fn pull_test_ignored_file_is_safe_from_a_fetch_in_a_terminal_right_before_the_merge() {
		// somebody pushes again and a terminal fetches that, once the app has looked at what it is about to merge
		let sandbox = Sandbox::with_program(
			"case \"$*\" in merge-tree*) git \"$@\"; status=$?; git -C '../again elsewhere' push --quiet; git fetch --quiet; exit $status;; esac\nexec git \"$@\"",
		);
		let (folder, elsewhere) = sandbox.with_remote("again");
		sandbox.merges(&folder);
		sandbox.pushed_from(&elsewhere, "file", "theirs\n");
		sandbox.commit(&elsewhere, "secrets.env", "theirs\n");
		Sandbox::ignoring(&folder, "secrets.env\n");
		fs::write(folder.join("secrets.env"), b"nowhere else\n").expect("the file is written");
		sandbox.commit(&folder, "untouched", "mine\n");
		let pulled = sandbox.apply(&folder, Action::Pull(PullFrom::default()));
		assert_eq!(
			String::from_utf8_lossy(&fs::read(folder.join("secrets.env")).expect("still there")),
			"nowhere else\n",
			"{pulled:?}"
		);
	}

	#[test]
	fn pull_test_ignored_file_is_safe_where_git_can_not_say_what_the_merge_would_write() {
		// only the look ahead fails, and the merge itself would work
		let sandbox =
			Sandbox::with_program("case \"$*\" in merge-tree*) echo 'fatal: no' >&2; exit 128;; esac\nexec git \"$@\"");
		let (folder, elsewhere) = sandbox.with_remote("no answer");
		sandbox.merges(&folder);
		fs::create_dir(elsewhere.join("old")).expect("a folder");
		fs::write(elsewhere.join("old/second"), "a second file\n").expect("the file is written");
		sandbox.pushed_from(&elsewhere, "old/first", "the first file\n");
		sandbox.git(&folder, &["pull", "--quiet"]);
		sandbox.pushed_from(&elsewhere, "old/secret", "theirs\n");
		// their new file follows the folder that i renamed, so it is written where their commit has no file
		sandbox.git(&folder, &["mv", "old", "new"]);
		sandbox.git(&folder, &["commit", "--quiet", "--message=renamed"]);
		sandbox.git(&folder, &["config", "merge.directoryRenames", "true"]);
		Sandbox::ignoring(&folder, "secret\n");
		let ignored = folder.join("new/secret");
		fs::write(&ignored, b"nowhere else\n").expect("the file is written");
		let pulled = sandbox.apply(&folder, Action::Pull(PullFrom::default()));
		assert_eq!(String::from_utf8_lossy(&fs::read(&ignored).expect("still there")), "nowhere else\n", "{pulled:?}");
		// and nothing is merged, with git's own words for the reason
		let Err(GitError::Refused(refusal)) = &pulled else { panic!("nobody knows what the merge writes: {pulled:?}") };
		assert_eq!(String::from_utf8_lossy(&refusal.errors), "fatal: no\n");
	}

	#[test]
	fn pull_test_message_of_the_merge_lists_the_commits_once_where_my_settings_ask_for_a_list() {
		let sandbox = Sandbox::new();
		fs::write(sandbox.root().join("home/.gitconfig"), "[merge]\n\tlog = true\n").expect("written");
		let (folder, elsewhere) = sandbox.with_remote("listed");
		sandbox.merges(&folder);
		sandbox.pushed_from(&elsewhere, "file", "theirs\n");
		sandbox.commit(&folder, "untouched", "mine\n");
		let pulled = sandbox.apply(&folder, Action::Pull(PullFrom::default()));
		assert!(matches!(pulled, Ok(Done::Pulled(_))), "{pulled:?}");
		// word for word what a pull in a terminal writes, which names the remote without the ending of its folder
		let remote = sandbox.root().join("listed");
		let remote = remote.display();
		assert_eq!(
			sandbox.text(&folder, &["log", "-1", "--format=%B"]),
			format!("Merge branch 'main' of {remote}\n\n* 'main' of {remote}:\n  commit")
		);
	}

	#[test]
	fn fetch_test_group_of_remotes_that_names_an_option_runs_no_program() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("option in a group");
		let (program, trace) = sandbox.traced();
		// with more than one remote git asks for each by its name, which can also be the one of a group
		sandbox.configured(&folder, "remote.other.url", "../option in a group.git");
		sandbox.configured(&folder, "remotes.other", &format!("--upload-pack={program} origin"));
		let fetched = sandbox.unasked(&folder, Action::Fetch(FetchFrom::default()));
		assert!(!trace.exists(), "a program ran unasked: {fetched:?}");
	}

	#[test]
	fn pull_test_commit_with_a_huge_subject_arrives_where_my_settings_ask_for_a_list() {
		let sandbox = Sandbox::new();
		fs::write(sandbox.root().join("home/.gitconfig"), "[merge]\n\tlog = true\n").expect("written");
		let (folder, elsewhere) = sandbox.with_remote("huge");
		fs::write(elsewhere.join("message"), "word ".repeat(400_000)).expect("written");
		sandbox.git(&elsewhere, &["add", "--all"]);
		sandbox.git(&elsewhere, &["commit", "--quiet", "--file=message"]);
		sandbox.git(&elsewhere, &["push", "--quiet"]);
		let theirs = sandbox.text(&elsewhere, &["rev-parse", "HEAD"]);
		let pulled = sandbox.apply(&folder, Action::Pull(PullFrom::default()));
		assert!(matches!(pulled, Ok(Done::Pulled(_))), "{pulled:?}");
		assert_eq!(sandbox.text(&folder, &["rev-parse", "HEAD"]), theirs);
	}

	#[test]
	fn publish_test_branch_arrives_under_its_own_name_and_is_followed_from_then_on() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("published");
		let main = sandbox.text(&folder, &["rev-parse", "main"]);
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "topic"]);
		sandbox.commit(&folder, "file", "on the branch\n");
		let topic = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		// another branch is checked out, with a commit that nobody asked to send
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		sandbox.commit(&folder, "file", "not asked for\n");
		let start = sandbox.snapshot(&folder);
		assert_eq!(sandbox.apply(&folder, Sandbox::publish("topic", "origin")), Ok(Done::Pushed));
		assert_eq!(sandbox.names_at("published.git"), format!("refs/heads/main {main}\nrefs/heads/topic {topic}"));
		let published = smol::block_on(sandbox.open(&folder).references()).expect("a list");
		let follows = published.branches.into_iter().map(|branch| branch.upstream);
		let upstream =
			|name: &str, ahead_behind| Some(Upstream { name: OsString::from(name), ahead_behind: Some(ahead_behind) });
		assert_eq!(follows.collect::<Vec<_>>(), [upstream("origin/main", (1, 0)), upstream("origin/topic", (0, 0))]);
		assert_eq!(sandbox.snapshot(&folder), start);
		// what was sent is public, so there is nothing to offer an undo for
		assert_eq!(sandbox.undoable(&folder), Ok(None));
		// and a plain push knows from now on where the branch goes
		sandbox.git(&folder, &["checkout", "--quiet", "topic"]);
		sandbox.commit(&folder, "file", "more\n");
		let more = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		assert_eq!(sandbox.push(&folder), Ok(Done::Pushed));
		assert_eq!(sandbox.names_at("published.git"), format!("refs/heads/main {main}\nrefs/heads/topic {more}"));
	}

	#[test]
	fn publish_test_settings_of_the_repository_never_make_it_overwrite_delete_or_send_more() {
		let settings: [(&[&'static str], bool); 4] = [
			(&["config", "remote.origin.push", "+refs/heads/*:refs/heads/*"], true),
			(&["config", "remote.origin.push", "+refs/heads/topic:refs/heads/main"], true),
			(&["config", "push.default", "matching"], true),
			// git refuses to send one branch to a remote that is to be a copy of everything
			(&["config", "remote.origin.mirror", "true"], false),
		];
		for (number, (setting, arrives)) in settings.into_iter().enumerate() {
			let sandbox = Sandbox::new();
			let (folder, elsewhere) = sandbox.with_remote("forced");
			// somebody else has pushed a commit and a branch that i don't have
			let theirs = sandbox.pushed_from(&elsewhere, "file", "theirs\n");
			sandbox.git(&elsewhere, &["push", "--quiet", "origin", "HEAD:refs/heads/their-branch"]);
			// i have a branch of that name that is behind theirs, a commit that they don't have and a tag that is
			// meant for nobody
			sandbox.git(&folder, &["branch", "their-branch"]);
			sandbox.commit(&folder, "file", "mine\n");
			sandbox.git(&folder, &["tag", "--annotate", "--message=private", "private-tag"]);
			sandbox.git(&folder, &["branch", "--no-track", "topic"]);
			let topic = sandbox.text(&folder, &["rev-parse", "topic"]);
			sandbox.git(&folder, setting);
			let published = sandbox.apply(&folder, Sandbox::publish("topic", "origin"));
			assert_eq!(published.as_ref().ok(), arrives.then_some(&Done::Pushed), "setting {number}: {published:?}");
			let arrived = if arrives { format!("\nrefs/heads/topic {topic}") } else { String::new() };
			assert_eq!(
				sandbox.names_at("forced.git"),
				format!("refs/heads/main {theirs}\nrefs/heads/their-branch {theirs}{arrived}"),
				"setting {number}"
			);
		}
	}

	#[test]
	fn publish_test_name_that_is_no_place_for_git_either_changes_nothing() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("named");
		sandbox.git(&folder, &["branch", "--no-track", "topic"]);
		let settings = sandbox.settings(&folder);
		let on_remote = sandbox.names_at("named.git");
		for remote in ["Origin", "origin/main", "-origin", "+origin", ""] {
			let refused = sandbox.apply(&folder, Sandbox::publish("topic", remote));
			let said_why = match (remote, &refused) {
				("-origin", Err(GitError::Invocation(refusal))) => *refusal == InvocationError::OperandLooksLikeOption,
				("+origin", Err(GitError::Invocation(refusal))) => *refusal == InvocationError::OperandForces,
				("", Err(GitError::Invocation(refusal))) => *refusal == InvocationError::EmptyOperand,
				(_, Err(refusal @ GitError::Refused(_))) => refusal.to_string().contains(&format!("'{remote}'")),
				_ => false,
			};
			assert!(said_why, "{remote:?}: {refused:?}");
			assert_eq!(sandbox.names_at("named.git"), on_remote, "{remote:?}");
			assert_eq!(sandbox.settings(&folder), settings, "{remote:?}");
		}
	}

	#[test]
	fn publish_test_names_that_are_no_branch_of_mine_send_nothing() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("no branch");
		// a tag, a remote branch and the branch that was checked out before are not what gets published, whatever
		// git makes of the words
		sandbox.git(&folder, &["tag", "only-a-tag"]);
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "topic"]);
		sandbox.commit(&folder, "file", "on the branch\n");
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		let settings = sandbox.settings(&folder);
		let on_remote = sandbox.names_at("no branch.git");
		for name in [
			"missing",
			"only-a-tag",
			"@{-1}",
			"@",
			"HEAD",
			"origin/main",
			"refs/heads/topic",
			"TOPIC",
			"-topic",
			"+topic",
			"topic:refs/heads/main",
			"topic^",
			"",
		] {
			assert_eq!(sandbox.apply(&folder, Sandbox::publish(name, "origin")), Err(GitError::NoSuchReference), "{name:?}");
			assert_eq!(sandbox.names_at("no branch.git"), on_remote, "{name:?}");
			assert_eq!(sandbox.settings(&folder), settings, "{name:?}");
		}
		// before the first commit there is no branch at all
		let empty = sandbox.repository("empty");
		sandbox.bare("empty.git");
		sandbox.git(&empty, &["remote", "add", "origin", "../empty.git"]);
		assert_eq!(sandbox.apply(&empty, Sandbox::publish("main", "origin")), Err(GitError::NoSuchReference));
		assert_eq!(sandbox.names_at("empty.git"), "");
	}

	#[test]
	fn publish_test_branch_with_an_odd_name_arrives_as_itself_also_with_long_hashes() {
		let sandbox = Sandbox::new();
		fs::write(sandbox.root().join("home/.gitconfig"), "[init]\n\tdefaultObjectFormat = sha256\n").expect("written");
		let (folder, _) = sandbox.with_remote("odd names");
		let main = sandbox.text(&folder, &["rev-parse", "main"]);
		assert_eq!(main.len(), 64);
		// a tag that has the name of one of the branches, at another commit, and is not what gets sent
		sandbox.git(&folder, &["tag", "twice"]);
		sandbox.commit(&folder, "file", "mine\n");
		let mine = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		let mut expected = vec![format!("refs/heads/main {main}")];
		for name in ["+plus", "feature/deep/-dash", "twice", "\u{fc}n\u{ef}/c\u{f6}d\u{e9}"] {
			let branch = Invocation::git(Effect::Writes, &folder, &["branch", "--no-track"]);
			assert!(sandbox.run(branch.operand(name).expect("a name")).succeeded());
			assert_eq!(sandbox.apply(&folder, Sandbox::publish(name, "origin")), Ok(Done::Pushed), "{name}");
			expected.push(format!("refs/heads/{name} {mine}"));
			expected.sort();
			assert_eq!(sandbox.names_at("odd names.git"), expected.join("\n"), "{name}");
			let published = smol::block_on(sandbox.open(&folder).references()).expect("a list");
			let branch = published.branches.into_iter().find(|branch| branch.name == name);
			assert_eq!(
				branch.and_then(|branch| branch.upstream),
				Some(Upstream { name: OsString::from(format!("origin/{name}")), ahead_behind: Some((0, 0)) }),
				"{name}"
			);
		}
	}

	#[test]
	fn publish_test_branch_goes_out_from_a_linked_working_tree_and_with_no_branch_checked_out() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("trees");
		let main = sandbox.text(&folder, &["rev-parse", "main"]);
		let linked = sandbox.root().join("linked tree");
		let add = Invocation::git(Effect::Writes, &folder, &["worktree", "add", "--quiet", "-b", "topic"]);
		assert!(sandbox.run(add.operand(&linked).expect("a name")).succeeded());
		sandbox.commit(&linked, "file", "in the linked tree\n");
		let topic = sandbox.text(&linked, &["rev-parse", "HEAD"]);
		let opened = Repository::open(&linked, Arc::clone(sandbox.runner()), &[]);
		let repository = smol::block_on(opened).expect("a working tree");
		assert_eq!(smol::block_on(repository.apply(Sandbox::publish("topic", "origin"))), Ok(Done::Pushed));
		sandbox.git(&folder, &["checkout", "--quiet", "--detach"]);
		sandbox.git(&folder, &["branch", "--no-track", "second"]);
		assert_eq!(sandbox.apply(&folder, Sandbox::publish("second", "origin")), Ok(Done::Pushed));
		assert_eq!(
			sandbox.names_at("trees.git"),
			format!("refs/heads/main {main}\nrefs/heads/second {main}\nrefs/heads/topic {topic}")
		);
	}

	#[test]
	fn publish_test_hook_that_refuses_the_push_is_obeyed_and_the_branch_goes_on_following_nothing() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("hooked");
		sandbox.git(&folder, &["branch", "--no-track", "topic"]);
		let asked = sandbox.root().join("asked");
		let refuse = format!("touch '{}'; exit 1", asked.display());
		Sandbox::with_hook(&folder, "pre-push", &refuse);
		let settings = sandbox.settings(&folder);
		let on_remote = sandbox.names_at("hooked.git");
		let refused = sandbox.apply(&folder, Sandbox::publish("topic", "origin"));
		assert!(matches!(refused, Err(GitError::Refused(_))), "{refused:?}");
		assert!(asked.exists(), "the hook was skipped");
		assert_eq!(sandbox.names_at("hooked.git"), on_remote);
		assert_eq!(sandbox.settings(&folder), settings);
	}

	#[test]
	fn publish_test_branch_of_that_name_with_commits_of_others_is_never_overwritten() {
		let sandbox = Sandbox::new();
		let (folder, elsewhere) = sandbox.with_remote("taken");
		// somebody else published a branch of the same name, which no fetch has brought here yet
		sandbox.commit(&elsewhere, "file", "theirs\n");
		sandbox.git(&elsewhere, &["push", "--quiet", "origin", "HEAD:refs/heads/topic"]);
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "topic"]);
		sandbox.commit(&folder, "file", "mine\n");
		let settings = sandbox.settings(&folder);
		let on_remote = sandbox.names_at("taken.git");
		let refused = sandbox.apply(&folder, Sandbox::publish("topic", "origin"));
		let Err(GitError::Refused(refusal)) = refused else {
			panic!("the remote has a commit that i don't have: {refused:?}")
		};
		assert!(String::from_utf8_lossy(&refusal.errors).contains("rejected"), "{refusal:?}");
		assert_eq!(sandbox.names_at("taken.git"), on_remote);
		assert_eq!(sandbox.settings(&folder), settings);
	}

	#[test]
	fn publish_test_password_in_the_address_of_the_remote_is_never_shown_in_the_activity_log() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("secret address", &[("file", b"1\n")]);
		// nothing listens there, so git gives up at once and nothing leaves this machine
		let address = "http://somebody:HUNTER2@127.0.0.1:1/repository.git";
		let add = Invocation::git(Effect::Writes, &folder, &["remote", "add", "origin"]).operand(address);
		assert!(sandbox.run(add.expect("a name")).succeeded());
		sandbox.git(&folder, &["branch", "--no-track", "topic"]);
		for file in fs::read_dir(sandbox.root().join("log")).expect("the log folder") {
			fs::write(file.expect("a log file").path(), b"").expect("emptied");
		}
		let refused = sandbox.apply(&folder, Sandbox::publish("topic", "origin")).expect_err("nobody answers");
		assert!(!refused.to_string().contains("HUNTER2"), "{refused}");
		assert!(!sandbox.log_shows(b"HUNTER2"), "the password is shown in the activity log");
		assert!(sandbox.log_holds(b"127.0.0.1"), "the push itself is logged");
	}

	#[test]
	fn publish_test_branch_that_git_could_not_make_follow_is_not_called_published() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("locked settings");
		sandbox.git(&folder, &["branch", "--no-track", "topic"]);
		// git sends the branch first and writes down what it follows afterwards, which it can't while another
		// program holds the settings
		let lock = folder.join(".git/config.lock");
		fs::write(&lock, b"").expect("a lock");
		let half = sandbox.apply(&folder, Sandbox::publish("topic", "origin"));
		assert!(lock.exists(), "the lock of another program was removed");
		fs::remove_file(&lock).expect("the test's own lock");
		let Err(GitError::Warned(said)) = half else { panic!("the branch follows nothing: {half:?}") };
		assert!(String::from_utf8_lossy(&said.errors).contains("config"), "{said:?}");
		// asked again, the branch is there already and only what it follows is left to write down
		assert_eq!(sandbox.apply(&folder, Sandbox::publish("topic", "origin")), Ok(Done::Pushed));
		assert_eq!(
			sandbox.text(&folder, &["rev-parse", "--symbolic-full-name", "topic@{upstream}"]),
			"refs/remotes/origin/topic"
		);
	}

	#[test]
	fn replaced_by_force_push_test_lists_what_only_the_remote_branch_holds_as_the_last_fetch_left_it() {
		let sandbox = Sandbox::new();
		let (folder, elsewhere) = sandbox.diverged("listed");
		let newer = sandbox.text(&folder, &["rev-parse", "origin/main"]);
		let older = sandbox.text(&folder, &["rev-parse", "origin/main~1"]);
		let mine = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		// a commit that was pushed since and never fetched is not known here
		sandbox.pushed_from(&elsewhere, "file", "never fetched\n");
		let start = sandbox.snapshot(&folder);
		let shown = sandbox.to_confirm(&folder);
		let replaced = shown.replaces.iter().map(|commit| commit.hash.clone());
		// the commit that both sides hold stays on the remote and is not in the list
		assert_eq!(replaced.collect::<Vec<_>>(), [newer.clone(), older]);
		assert_eq!((shown.push, shown.sends, shown.expects), (PushTo::main(), mine, newer));
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn force_push_test_nothing_is_listed_and_nothing_is_lost_where_a_push_would_do() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("ahead");
		let theirs = sandbox.text(&folder, &["rev-parse", "origin/main"]);
		sandbox.commit(&folder, "file", "mine\n");
		let mine = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		let shown = sandbox.to_confirm(&folder);
		assert_eq!(
			shown,
			Overwrite { push: PushTo::main(), sends: mine.clone(), expects: theirs, replaces: Vec::new(), on_main: true }
		);
		assert_eq!(sandbox.apply(&folder, Action::ForcePush(shown)), Ok(Done::Pushed));
		assert_eq!(sandbox.names_at("ahead.git"), format!("refs/heads/main {mine}"));
	}

	#[test]
	fn replaced_by_force_push_test_remote_branch_that_no_fetch_left_here_is_never_guessed_at() {
		let unknown: [(&[&[&'static str]], GitError); 12] = [
			(&[&["update-ref", "-d", "refs/remotes/origin/main"]], GitError::RemoteBranchUnknown),
			// a branch of mine whose name is what a fetch would have left is no remote branch
			(
				&[&["update-ref", "-d", "refs/remotes/origin/main"], &["branch", "refs/remotes/origin/main", "HEAD~1"]],
				GitError::RemoteBranchUnknown,
			),
			// and neither is a remote branch that lies in a folder of that name
			(
				&[&["update-ref", "-d", "refs/remotes/origin/main"], &["update-ref", "refs/remotes/origin/main/sub", "HEAD~1"]],
				GitError::RemoteBranchUnknown,
			),
			// without a place where a fetch leaves the branch, nothing here says what the remote holds of it
			(&[&["config", "--unset", "remote.origin.fetch"]], GitError::RemoteBranchUnknown),
			// what is known of the followed remote says nothing about another remote that the push goes to
			(
				&[&["remote", "add", "fork", "../fork.git"], &["config", "branch.main.pushRemote", "fork"]],
				GitError::RemoteBranchUnknown,
			),
			(
				&[&["remote", "add", "fork", "../fork.git"], &["config", "remote.pushDefault", "fork"]],
				GitError::RemoteBranchUnknown,
			),
			// a second remote to follow, which is the one that git goes by, says nothing about the first one, which
			// the push goes to
			(
				&[
					&["remote", "add", "fork", "../fork.git"],
					&["update-ref", "refs/remotes/fork/main", "refs/remotes/origin/main"],
					&["config", "--add", "branch.main.remote", "fork"],
					&["config", "branch.main.pushRemote", "origin"],
				],
				GitError::RemoteBranchUnknown,
			),
			(&[&["checkout", "--quiet", "--detach"]], GitError::NowhereToPush),
			(&[&["checkout", "--quiet", "-b", "topic"]], GitError::NowhereToPush),
			// the same commits under a name that the remote doesn't have
			(&[&["branch", "--quiet", "--move", "renamed"]], GitError::NowhereToPush),
			(&[&["config", "branch.main.remote", "."]], GitError::NowhereToPush),
			// an address is no remote of this repository, also where it leads to the very same place, so no fetch
			// leaves anything here for it
			(&[&["config", "branch.main.remote", "../unknown.git"]], GitError::RemoteBranchUnknown),
		];
		// what becomes of a push that was shown before the changes: it is refused, or it goes to the very place that was
		// shown, which my settings no longer change
		let gone = [
			Some(GitError::RemoteBranchUnknown),
			Some(GitError::RemoteBranchUnknown),
			Some(GitError::RemoteBranchUnknown),
			None,
			None,
			None,
			None,
			Some(GitError::NowhereToPush),
			Some(GitError::NotAsShown),
			Some(GitError::NotAsShown),
			None,
			None,
		];
		for (number, ((changes, expected), then)) in unknown.into_iter().zip(gone).enumerate() {
			let sandbox = Sandbox::new();
			let (folder, _) = sandbox.diverged("unknown");
			sandbox.bare("fork.git");
			let shown = sandbox.to_confirm(&folder);
			let on_remote = sandbox.names_at("unknown.git");
			for change in changes {
				sandbox.git(&folder, change);
			}
			let asked = smol::block_on(sandbox.open(&folder).to_confirm());
			assert_eq!(asked, Err(expected), "case {number}");
			let pushed = sandbox.apply(&folder, Action::ForcePush(shown.clone()));
			let on_remote = match &then {
				Some(_) => on_remote,
				None => format!("refs/heads/main {}", shown.sends),
			};
			assert_eq!(pushed, then.map_or(Ok(Done::Pushed), Err), "case {number}");
			assert_eq!(sandbox.names_at("unknown.git"), on_remote, "case {number}");
			assert_eq!(sandbox.names_at("fork.git"), "", "case {number}");
		}
		let sandbox = Sandbox::new();
		let empty = sandbox.repository("empty");
		assert_eq!(smol::block_on(sandbox.open(&empty).to_confirm()), Err(GitError::NowhereToPush));
	}

	#[test]
	fn force_push_test_replaces_what_was_shown_under_a_lease_for_the_commit_that_was_shown() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.diverged("forced");
		let shown = sandbox.to_confirm(&folder);
		let start = sandbox.snapshot(&folder);
		assert_eq!(sandbox.apply(&folder, Action::ForcePush(shown.clone())), Ok(Done::Pushed));
		assert_eq!(sandbox.names_at("forced.git"), format!("refs/heads/main {}", shown.sends));
		assert_eq!(sandbox.text(&folder, &["rev-parse", "origin/main"]), shown.sends);
		assert_eq!(sandbox.snapshot(&folder), start);
		// what was replaced is gone from the remote, so there is nothing to offer an undo for
		assert_eq!(sandbox.undoable(&folder), Ok(None));
		// the one word of the whole log that can replace anything names the branch and the commit that may be
		// replaced, and stands behind the words for the names that must not be on the remote, which replace nothing,
		// because git goes by the first word that fits a branch
		let commands = sandbox.entries().into_iter().map(|entry| entry.command);
		// a push of the app has its own settings in front of it
		let pushes = commands.filter(|command| command.contains("git push ")).collect::<Vec<_>>();
		let words = pushes.iter().flat_map(|push| push.split(' '));
		let forcing =
			words.filter(|word| word.contains("force") || word.contains("mirror") || word.starts_with(['+', '-']));
		let lease = format!("--force-with-lease=refs/heads/main:{}", shown.expects);
		let harmless = ["--quiet", "--no-follow-tags", "--no-recurse-submodules", "--set-upstream", "--end-of-options"];
		assert_eq!(
			forcing.filter(|word| !harmless.contains(word)).collect::<Vec<_>>(),
			[
				"--force-with-lease=refs/refs/heads/main:",
				"--force-with-lease=refs/tags/refs/heads/main:",
				"--force-with-lease=refs/heads/refs/heads/main:",
				"--force-with-lease=refs/remotes/refs/heads/main:",
				"--force-with-lease=refs/remotes/refs/heads/main/HEAD:",
				&lease
			]
		);
	}

	#[test]
	fn force_push_test_commit_that_was_pushed_since_the_last_fetch_is_never_replaced() {
		let sandbox = Sandbox::new();
		let (folder, elsewhere) = sandbox.diverged("stale");
		let shown = sandbox.to_confirm(&folder);
		let theirs = sandbox.pushed_from(&elsewhere, "file", "pushed since\n");
		let refused = sandbox.apply(&folder, Action::ForcePush(shown));
		let Err(GitError::Refused(refusal)) = refused else {
			panic!("the remote has a commit that nobody was shown: {refused:?}")
		};
		assert!(String::from_utf8_lossy(&refusal.errors).contains("stale info"), "{refusal:?}");
		assert_eq!(sandbox.names_at("stale.git"), format!("refs/heads/main {theirs}"));
	}

	#[test]
	fn force_push_test_commit_that_was_fetched_since_the_list_was_shown_is_never_replaced() {
		let sandbox = Sandbox::new();
		let (folder, elsewhere) = sandbox.diverged("fetched since");
		let shown = sandbox.to_confirm(&folder);
		let theirs = sandbox.pushed_from(&elsewhere, "file", "pushed since\n");
		// the app fetches in the background, and what git believes the remote to hold is right again
		assert_eq!(sandbox.apply(&folder, Action::Fetch(FetchFrom::default())), Ok(Done::Quietly));
		assert_eq!(sandbox.apply(&folder, Action::ForcePush(shown)), Err(GitError::NotAsShown));
		assert_eq!(sandbox.names_at("fetched since.git"), format!("refs/heads/main {theirs}"));
	}

	#[test]
	fn force_push_test_fetch_in_the_instant_before_the_push_gives_no_leave_to_replace_what_it_brought() {
		// a terminal fetches after the app has looked and before git pushes
		let sandbox = Sandbox::with_program(
			"if [ \"$1\" = push ] && [ -e \"$0.armed\" ]; then rm \"$0.armed\"; git fetch --quiet; fi\nexec git \"$@\"",
		);
		let (folder, elsewhere) = sandbox.diverged("fetched meanwhile");
		let shown = sandbox.to_confirm(&folder);
		let theirs = sandbox.pushed_from(&elsewhere, "file", "pushed since\n");
		fs::write(sandbox.root().join("program.armed"), b"").expect("written");
		let refused = sandbox.apply(&folder, Action::ForcePush(shown));
		assert_eq!(sandbox.text(&folder, &["rev-parse", "origin/main"]), theirs, "the fetch never ran");
		assert!(matches!(refused, Err(GitError::Refused(_))), "{refused:?}");
		assert_eq!(sandbox.names_at("fetched meanwhile.git"), format!("refs/heads/main {theirs}"));
	}

	#[test]
	fn force_push_test_what_changed_here_since_the_list_was_shown_sends_nothing() {
		let changes: [&[&'static str]; 3] = [
			&["commit", "--quiet", "--allow-empty", "--message=in a terminal"],
			&["reset", "--quiet", "--soft", "HEAD~1"],
			// another branch, which the remote holds at the very commit that was shown as the one to replace
			&["checkout", "--quiet", "--track", "origin/other"],
		];
		for (number, change) in changes.into_iter().enumerate() {
			let sandbox = Sandbox::new();
			let (folder, elsewhere) = sandbox.diverged("changed here");
			sandbox.git(&elsewhere, &["push", "--quiet", "origin", "HEAD:refs/heads/other"]);
			assert_eq!(sandbox.apply(&folder, Action::Fetch(FetchFrom::default())), Ok(Done::Quietly));
			let shown = sandbox.to_confirm(&folder);
			let on_remote = sandbox.names_at("changed here.git");
			sandbox.git(&folder, change);
			assert_eq!(sandbox.apply(&folder, Action::ForcePush(shown)), Err(GitError::NotAsShown), "change {number}");
			assert_eq!(sandbox.names_at("changed here.git"), on_remote, "change {number}");
		}
	}

	#[test]
	fn force_push_test_branch_that_moves_in_the_instant_before_the_push_costs_the_remote_nothing_more() {
		// a terminal moves the branch back after the app has looked and before git pushes
		let sandbox = Sandbox::with_program(
			"if [ \"$1\" = push ] && [ -e \"$0.armed\" ]; then rm \"$0.armed\"; git update-ref refs/heads/main HEAD~2; fi\nexec git \"$@\"",
		);
		let (folder, elsewhere) = sandbox.with_remote("moved meanwhile");
		// one commit of theirs that i have as well, and one that i don't have
		sandbox.pushed_from(&elsewhere, "file", "theirs\n");
		sandbox.git(&folder, &["pull", "--quiet"]);
		sandbox.pushed_from(&elsewhere, "file", "theirs again\n");
		assert_eq!(sandbox.apply(&folder, Action::Fetch(FetchFrom::default())), Ok(Done::Quietly));
		sandbox.commit(&folder, "untouched", "mine\n");
		let shown = sandbox.to_confirm(&folder);
		assert_eq!(shown.replaces.len(), 1);
		let before = sandbox.text(&folder, &["rev-parse", "HEAD~2"]);
		fs::write(sandbox.root().join("program.armed"), b"").expect("written");
		let pushed = sandbox.apply(&folder, Action::ForcePush(shown.clone()));
		assert_eq!(sandbox.text(&folder, &["rev-parse", "refs/heads/main"]), before, "the branch never moved: {pushed:?}");
		// sent by the name of the branch, the remote would have lost the commit that both sides held as well
		assert_eq!(sandbox.names_at("moved meanwhile.git"), format!("refs/heads/main {}", shown.sends), "{pushed:?}");
	}

	#[test]
	fn force_push_test_settings_of_the_repository_never_make_it_replace_or_delete_anything_else() {
		let settings: [(&[&'static str], bool); 5] = [
			(&["config", "remote.origin.push", "+refs/heads/*:refs/heads/*"], true),
			(&["config", "remote.origin.push", "+refs/heads/main:refs/heads/their-branch"], true),
			(&["config", "push.default", "matching"], true),
			(&["config", "push.followTags", "true"], true),
			// git refuses to send one branch to a remote that is to be a copy of everything
			(&["config", "remote.origin.mirror", "true"], false),
		];
		for (number, (setting, arrives)) in settings.into_iter().enumerate() {
			let sandbox = Sandbox::new();
			let (folder, elsewhere) = sandbox.diverged("forced");
			// the remote has a branch that i have under the same name at an older commit, and a branch that i
			// don't have at all
			let theirs = sandbox.text(&elsewhere, &["rev-parse", "HEAD"]);
			for branch in ["HEAD:refs/heads/their-branch", "HEAD:refs/heads/only-theirs"] {
				sandbox.git(&elsewhere, &["push", "--quiet", "origin", branch]);
			}
			sandbox.git(&folder, &["branch", "their-branch", "HEAD~1"]);
			sandbox.git(&folder, &["tag", "--annotate", "--message=private", "private-tag"]);
			sandbox.git(&folder, setting);
			let shown = sandbox.to_confirm(&folder);
			let forced = sandbox.apply(&folder, Action::ForcePush(shown.clone()));
			assert_eq!(forced.as_ref().ok(), arrives.then_some(&Done::Pushed), "setting {number}: {forced:?}");
			let main = if arrives { &shown.sends } else { &theirs };
			assert_eq!(
				sandbox.names_at("forced.git"),
				format!("refs/heads/main {main}\nrefs/heads/only-theirs {theirs}\nrefs/heads/their-branch {theirs}"),
				"setting {number}"
			);
		}
	}

	#[test]
	fn force_push_test_hook_that_refuses_the_push_is_obeyed_and_the_remote_loses_nothing() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.diverged("hooked");
		let asked = sandbox.root().join("asked");
		let refuse = format!("touch '{}'; exit 1", asked.display());
		Sandbox::with_hook(&folder, "pre-push", &refuse);
		let shown = sandbox.to_confirm(&folder);
		let on_remote = sandbox.names_at("hooked.git");
		let refused = sandbox.apply(&folder, Action::ForcePush(shown));
		assert!(matches!(refused, Err(GitError::Refused(_))), "{refused:?}");
		assert!(asked.exists(), "the hook was skipped");
		assert_eq!(sandbox.names_at("hooked.git"), on_remote);
	}

	#[test]
	fn force_push_test_branch_with_an_odd_name_is_replaced_as_shown_also_with_long_hashes() {
		let sandbox = Sandbox::new();
		fs::write(sandbox.root().join("home/.gitconfig"), "[init]\n\tdefaultObjectFormat = sha256\n").expect("written");
		let (folder, elsewhere) = sandbox.with_remote("odd and long");
		let main = sandbox.text(&folder, &["rev-parse", "main"]);
		let name = "+\u{fc}n\u{ef}/c\u{f6}d\u{e9}";
		let create = Invocation::git(Effect::Writes, &folder, &["checkout", "--quiet"]);
		assert!(sandbox.run(create.option("-b", name)).succeeded());
		assert_eq!(sandbox.apply(&folder, Sandbox::publish(name, "origin")), Ok(Done::Pushed));
		// somebody else adds a commit to that branch, and i add another one
		sandbox.git(&elsewhere, &["fetch", "--quiet"]);
		let theirs = Invocation::git(Effect::Writes, &elsewhere, &["checkout", "--quiet", "--detach"]);
		let theirs = theirs.operand(format!("refs/remotes/origin/{name}"));
		assert!(sandbox.run(theirs.expect("a name")).succeeded());
		sandbox.commit(&elsewhere, "file", "theirs\n");
		let push = Invocation::git(Effect::Writes, &elsewhere, &["push", "--quiet"])
			.operand("origin")
			.and_then(|push| push.operand(format!("HEAD:refs/heads/{name}")));
		assert!(sandbox.run(push.expect("names")).succeeded());
		let theirs = sandbox.text(&elsewhere, &["rev-parse", "HEAD"]);
		assert_eq!(sandbox.apply(&folder, Action::Fetch(FetchFrom::default())), Ok(Done::Quietly));
		sandbox.commit(&folder, "file", "mine\n");
		let mine = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		let shown = sandbox.to_confirm(&folder);
		let replaced = shown.replaces.iter().map(|commit| &commit.hash);
		assert_eq!(replaced.collect::<Vec<_>>(), [&theirs]);
		assert_eq!(
			(&shown.push.place.branch, &shown.sends, &shown.expects),
			(&OsString::from(format!("refs/heads/{name}")), &mine, &theirs)
		);
		assert_eq!(mine.len(), 64);
		assert_eq!(sandbox.apply(&folder, Action::ForcePush(shown)), Ok(Done::Pushed));
		assert_eq!(
			sandbox.names_at("odd and long.git"),
			format!("refs/heads/+\u{fc}n\u{ef}/c\u{f6}d\u{e9} {mine}\nrefs/heads/main {main}")
		);
	}

	#[test]
	fn force_push_test_branch_of_a_linked_working_tree_is_the_one_that_is_replaced() {
		let sandbox = Sandbox::new();
		let (folder, elsewhere) = sandbox.diverged("trees");
		let main = sandbox.names_at("trees.git");
		let linked = sandbox.root().join("linked tree");
		let add = Invocation::git(Effect::Writes, &folder, &["worktree", "add", "--quiet", "-b", "topic"]);
		let add = add.operand(&linked).and_then(|add| add.operand("origin/main~2"));
		assert!(sandbox.run(add.expect("names")).succeeded());
		let opened = Repository::open(&linked, Arc::clone(sandbox.runner()), &[]);
		let repository = smol::block_on(opened).expect("a working tree");
		assert_eq!(smol::block_on(repository.apply(Sandbox::publish("topic", "origin"))), Ok(Done::Pushed));
		// somebody else adds a commit to the branch, and i add another one in the linked tree
		sandbox.git(&elsewhere, &["fetch", "--quiet"]);
		sandbox.git(&elsewhere, &["checkout", "--quiet", "--detach", "origin/topic"]);
		sandbox.commit(&elsewhere, "file", "theirs on the branch\n");
		sandbox.git(&elsewhere, &["push", "--quiet", "origin", "HEAD:refs/heads/topic"]);
		let theirs = sandbox.text(&elsewhere, &["rev-parse", "HEAD"]);
		assert_eq!(smol::block_on(repository.apply(Action::Fetch(FetchFrom::default()))), Ok(Done::Quietly));
		sandbox.commit(&linked, "untouched", "mine on the branch\n");
		let mine = sandbox.text(&linked, &["rev-parse", "HEAD"]);
		let shown = smol::block_on(repository.to_confirm()).expect("a place");
		let replaced = shown.replaces.iter().map(|commit| commit.hash.clone());
		assert_eq!(replaced.collect::<Vec<_>>(), [theirs]);
		assert_eq!(shown.push.place.branch, "refs/heads/topic");
		assert_eq!(smol::block_on(repository.apply(Action::ForcePush(shown))), Ok(Done::Pushed));
		// the branch of the first working tree, which would lose two commits, is as it was
		assert_eq!(sandbox.names_at("trees.git"), format!("{main}\nrefs/heads/topic {mine}"));
	}

	#[test]
	fn push_test_commit_of_a_submodule_is_pushed_along_only_where_my_settings_say_so() {
		let sandbox = Sandbox::new();
		// git refuses to clone a submodule from this disk unless my settings allow it
		fs::write(sandbox.root().join("home/.gitconfig"), "[protocol \"file\"]\n\tallow = always\n").expect("written");
		sandbox.with_remote("inner");
		let (outer, _) = sandbox.with_remote("outer");
		sandbox.git(&outer, &["submodule", "--quiet", "add", "../inner.git", "inner"]);
		let inner = outer.join("inner");
		let records = |content: &str| {
			sandbox.commit(&inner, "file", content);
			let all = ["commit", "--quiet", "--all", "--message=a submodule"];
			sandbox.git(&outer, &all);
			sandbox.text(&outer, &["rev-parse", "HEAD"])
		};
		// a commit of the submodule that is not on its remote, and one of mine that records it
		let (mine, before) = (records("one\n"), sandbox.names_at("inner.git"));
		assert_eq!(sandbox.push(&outer), Ok(Done::Pushed));
		assert!(sandbox.names_at("outer.git").contains(&mine));
		assert_eq!(sandbox.names_at("inner.git"), before, "nobody asked for the submodule");
		// a push that is told to check sends nothing while the commit of the submodule is on no remote
		let mine = records("two\n");
		sandbox.git(&outer, &["config", "push.recurseSubmodules", "check"]);
		let refused = sandbox.push(&outer);
		assert!(matches!(refused, Err(GitError::Refused(_))), "{refused:?}");
		assert!(!sandbox.names_at("outer.git").contains(&mine));
		assert_eq!(sandbox.names_at("inner.git"), before);
		sandbox.git(&outer, &["config", "push.recurseSubmodules", "on-demand"]);
		assert_eq!(sandbox.push(&outer), Ok(Done::Pushed));
		assert!(sandbox.names_at("outer.git").contains(&mine));
		let newest = sandbox.text(&inner, &["rev-parse", "HEAD"]);
		assert!(sandbox.names_at("inner.git").contains(&newest));
	}

	#[test]
	fn push_test_program_that_a_submodule_names_never_runs_unasked_where_it_is_pushed_along() {
		let sandbox = Sandbox::new().allowing_local_clones();
		// git starts this for every push of the submodule, which it does by itself on the way
		let outer = sandbox.with_program_in_submodule("receivepack", "git-receive-pack");
		sandbox.git(&outer, &["config", "push.recurseSubmodules", "on-demand"]);
		let inner = outer.join("inner");
		let ran = sandbox.root().join("ran");
		sandbox.commit(&inner, "file", "one\n");
		let all = ["commit", "--quiet", "--all", "--message=a submodule"];
		sandbox.git(&outer, &all);
		let before = (sandbox.names_at("inner.git"), sandbox.names_at("outer.git"));
		let refused = sandbox.push(&outer);
		assert!(!ran.exists(), "the program ran before anybody was asked");
		let Err(GitError::NamesPrograms(asked)) = refused else { panic!("the program needs permission: {refused:?}") };
		assert_eq!(asked.folder, inner);
		let after = (sandbox.names_at("inner.git"), sandbox.names_at("outer.git"));
		assert_eq!(after, before);
	}

	#[test]
	fn push_test_submodule_that_is_not_pushed_along_is_not_asked_about() {
		for value in ["no", "Off", "0"] {
			let sandbox = Sandbox::new().allowing_local_clones();
			let outer = sandbox.with_program_in_submodule("receivepack", "git-receive-pack");
			let inner = outer.join("inner");
			sandbox.git(&outer, &["config", "push.recurseSubmodules", value]);
			sandbox.commit(&inner, "file", "one\n");
			let all = ["commit", "--quiet", "--all", "--message=a submodule"];
			sandbox.git(&outer, &all);
			let before = sandbox.names_at("inner.git");
			assert_eq!(sandbox.push(&outer), Ok(Done::Pushed), "{value}");
			// nor is a folder looked into that by now leads somewhere else
			let moved = sandbox.root().join("moved");
			fs::rename(&inner, &moved).expect("moved");
			symlink(&moved, &inner).expect("a link");
			sandbox.commit(&outer, "file", "two\n");
			let mine = sandbox.text(&outer, &["rev-parse", "HEAD"]);
			assert_eq!(sandbox.push(&outer), Ok(Done::Pushed), "{value}");
			assert!(sandbox.names_at("outer.git").contains(&mine), "{value}");
			assert_eq!(sandbox.names_at("inner.git"), before, "{value}");
			assert!(!sandbox.root().join("ran").exists(), "{value}");
		}
	}

	#[test]
	fn push_test_program_that_fetches_a_missing_commit_of_a_submodule_never_runs_unasked_by_a_check() {
		let sandbox = Sandbox::new().allowing_local_clones();
		let outer = sandbox.with_program_in_submodule("uploadpack", "git-upload-pack");
		let inner = outer.join("inner");
		// a submodule without all of its objects, where git gets a commit from the remote once it looks for it
		for (setting, value) in
			[("remote.origin.promisor", "true"), ("core.repositoryFormatVersion", "1"), ("extensions.partialClone", "origin")]
		{
			sandbox.git(&inner, &["config", setting, value]);
		}
		let missing = format!("160000,{},inner", "a".repeat(40));
		let record = Invocation::git(Effect::Writes, &outer, &["update-index"]);
		let record = record.option("--cacheinfo", &missing);
		assert!(sandbox.run(record).succeeded());
		sandbox.git(&outer, &["commit", "--quiet", "--message=a submodule"]);
		sandbox.git(&outer, &["config", "push.recurseSubmodules", "check"]);
		let refused = sandbox.push(&outer);
		assert!(!sandbox.root().join("ran").exists(), "the program ran before anybody was asked");
		assert!(matches!(refused, Err(GitError::NamesPrograms(_))), "{refused:?}");
	}

	#[test]
	fn replaced_by_force_push_test_default_branch_that_is_kept_under_another_name_than_its_remote() {
		let sandbox = Sandbox::new();
		let folder = sandbox.with_branches_under_another_name("placed push");
		sandbox.git(&folder, &["branch", "--quiet", "--set-upstream-to=company/trunk"]);
		sandbox.git(&folder, &["commit", "--quiet", "--amend", "--message=mine"]);
		for (default, on_main) in [("refs/remotes/company/main", false), ("refs/remotes/company/trunk", true)] {
			sandbox.git(&folder, &["symbolic-ref", "refs/remotes/company/HEAD", default]);
			let shown = sandbox.to_confirm(&folder);
			assert_eq!(shown.replaces.len(), 1, "{default}");
			assert_eq!(shown.on_main, on_main, "{default}");
		}
	}

	#[test]
	fn force_push_test_program_that_fetches_a_missing_commit_of_a_submodule_never_runs_unasked() {
		// also in a submodule that was emptied, whose repository git still finds
		for emptied in [false, true] {
			let sandbox = Sandbox::new().allowing_local_clones();
			let outer = sandbox.with_missing_commit_in_submodule();
			sandbox.git(&outer, &["commit", "--quiet", "--message=missing"]);
			if emptied {
				let empty = ["submodule", "--quiet", "deinit", "--force", "inner"];
				sandbox.git(&outer, &empty);
			}
			sandbox.force_pushes_without_the_submodule(&outer);
		}
	}

	#[test]
	fn force_push_test_program_of_a_submodule_that_a_later_commit_took_out_never_runs_unasked() {
		let sandbox = Sandbox::new().allowing_local_clones();
		let outer = sandbox.with_missing_commit_in_submodule();
		sandbox.git(&outer, &["commit", "--quiet", "--message=missing"]);
		// the index knows it no more, while the push still sends the commit that has it, and its folder is there
		sandbox.git(&outer, &["rm", "--quiet", "--cached", "inner"]);
		sandbox.git(&outer, &["commit", "--quiet", "--message=none"]);
		sandbox.force_pushes_without_the_submodule(&outer);
	}

	#[test]
	fn force_push_test_submodule_that_lost_its_repository_is_no_reason_to_refuse_what_git_pushes() {
		let sandbox = Sandbox::new().allowing_local_clones();
		sandbox.with_remote("inner");
		let (outer, _) = sandbox.with_remote("outer");
		let add = ["submodule", "--quiet", "add", "../inner.git", "inner"];
		sandbox.git(&outer, &add);
		sandbox.git(&outer, &["commit", "--quiet", "--message=a submodule"]);
		sandbox.commit(&outer, "file", "2\n");
		sandbox.git(&outer, &["push", "--quiet"]);
		// what is pushed has nothing to do with the submodule, so git doesn't look into it
		sandbox.git(&outer, &["commit", "--quiet", "--amend", "--message=mine"]);
		fs::remove_dir_all(outer.join(".git/modules/inner")).expect("removed");
		let shown = sandbox.to_confirm(&outer);
		let pushed = sandbox.apply(&outer, Action::ForcePush(shown));
		assert_eq!(pushed, Ok(Done::Pushed));
	}

	#[test]
	fn force_push_test_program_of_a_submodule_that_only_a_merge_changes_never_runs_unasked() {
		let sandbox = Sandbox::new().allowing_local_clones();
		let outer = sandbox.with_missing_commit_in_submodule();
		sandbox.git(&outer, &["reset", "--quiet"]);
		sandbox.git(&outer, &["checkout", "--quiet", "-b", "side"]);
		sandbox.commit(&outer, "side", "side\n");
		sandbox.git(&outer, &["checkout", "--quiet", "main"]);
		sandbox.commit(&outer, "file", "mine\n");
		sandbox.git(&outer, &["merge", "--quiet", "--no-edit", "side"]);
		// the merge records a commit for the submodule that neither of its sides has
		let missing = format!("160000,{},inner", "a".repeat(40));
		let record = Invocation::git(Effect::Writes, &outer, &["update-index"]);
		assert!(sandbox.run(record.option("--cacheinfo", &missing)).succeeded());
		sandbox.git(&outer, &["commit", "--quiet", "--amend", "--no-edit"]);
		sandbox.force_pushes_without_the_submodule(&outer);
	}

	#[test]
	fn force_push_test_program_of_a_submodule_runs_unasked_for_no_commit_that_only_another_remote_has() {
		let sandbox = Sandbox::new().allowing_local_clones();
		let outer = sandbox.with_missing_commit_in_submodule();
		sandbox.git(&outer, &["commit", "--quiet", "--message=missing"]);
		// git looks at what the remote that it pushes to lacks, whoever else has it
		sandbox.git(&outer, &["update-ref", "refs/remotes/other/main", "HEAD"]);
		sandbox.force_pushes_without_the_submodule(&outer);
	}

	#[test]
	fn force_push_test_program_of_a_submodule_that_moved_since_its_commit_never_runs_unasked() {
		let sandbox = Sandbox::new().allowing_local_clones();
		let outer = sandbox.with_missing_commit_in_submodule();
		sandbox.git(&outer, &["commit", "--quiet", "--message=missing"]);
		// git looks for the submodule of the commit by its name, which the files have in another folder by now
		sandbox.git(&outer, &["mv", "inner", "elsewhere"]);
		sandbox.force_pushes_without_the_submodule(&outer);
	}

	#[test]
	fn push_test_program_of_a_submodule_that_only_a_tag_on_its_way_changes_never_runs_unasked() {
		let sandbox = Sandbox::new().allowing_local_clones();
		let outer = sandbox.with_missing_commit_in_submodule();
		let ran = sandbox.root().join("ran");
		sandbox.git(&outer, &["checkout", "--quiet", "-b", "side"]);
		sandbox.git(&outer, &["commit", "--quiet", "--message=missing"]);
		sandbox.git(&outer, &["tag", "light"]);
		sandbox.git(&outer, &["checkout", "--quiet", "main"]);
		sandbox.commit(&outer, "file", "mine\n");
		sandbox.git(&outer, &["config", "push.recurseSubmodules", "check"]);
		let push = PushTo { tags: true, ..PushTo::main() };
		let refused = sandbox.apply(&outer, Action::Push(push));
		assert!(!ran.exists(), "the program ran before anybody was asked");
		assert!(matches!(refused, Err(GitError::NamesPrograms(_))), "{refused:?}");
		assert!(!sandbox.names_at("outer.git").contains("light"));
		// as a control, the same push by git alone
		let check = "--recurse-submodules=check";
		let push = ["push", "--quiet", "--tags", check, "origin", "main"];
		sandbox.run(Invocation::git(Effect::Writes, &outer, &push));
		assert!(ran.exists(), "git does not look into the submodule here");
	}

	#[test]
	fn push_test_submodule_that_a_merge_has_from_the_remote_is_not_looked_into() {
		let sandbox = Sandbox::new().allowing_local_clones();
		sandbox.with_remote("inner");
		let (outer, _) = sandbox.with_remote("outer");
		let add = ["submodule", "--quiet", "add", "../inner.git", "inner"];
		sandbox.git(&outer, &add);
		sandbox.git(&outer, &["commit", "--quiet", "--message=a submodule"]);
		sandbox.git(&outer, &["push", "--quiet"]);
		// a branch of the remote moved the submodule on, and i merge it
		sandbox.git(&outer, &["checkout", "--quiet", "-b", "theirs"]);
		sandbox.commit(&outer.join("inner"), "file", "theirs\n");
		sandbox.git(&outer.join("inner"), &["push", "--quiet", "origin", "HEAD:main"]);
		sandbox.git(&outer, &["commit", "--quiet", "--all", "--message=theirs"]);
		sandbox.git(&outer, &["push", "--quiet", "origin", "theirs"]);
		sandbox.git(&outer, &["checkout", "--quiet", "main"]);
		// a file named like a line of git's answer is no submodule either
		let like_a_line = ":160000 160000 a b M";
		fs::write(outer.join(like_a_line), "mine\n").expect("written");
		sandbox.git(&outer, &["add", "./:160000 160000 a b M"]);
		sandbox.git(&outer, &["commit", "--quiet", "--message=mine"]);
		sandbox.git(&outer, &["merge", "--quiet", "--no-edit", "theirs"]);
		sandbox.git(&outer, &["config", "push.recurseSubmodules", "check"]);
		// git takes a submodule without its repository for one that needs no push, where it looks into it at all
		fs::remove_dir_all(outer.join(".git/modules/inner")).expect("removed");
		let mine = sandbox.text(&outer, &["rev-parse", "HEAD"]);
		assert_eq!(sandbox.push(&outer), Ok(Done::Pushed));
		assert!(sandbox.names_at("outer.git").contains(&mine));
	}

	#[test]
	fn force_push_test_submodule_is_never_pushed_along_whatever_my_settings_say() {
		let sandbox = Sandbox::new();
		// git refuses to clone a submodule from this disk unless my settings allow it
		fs::write(sandbox.root().join("home/.gitconfig"), "[protocol \"file\"]\n\tallow = always\n").expect("written");
		sandbox.with_remote("inner");
		let (folder, _) = sandbox.with_remote("outer");
		sandbox.git(&folder, &["submodule", "--quiet", "add", "../inner.git", "inner"]);
		sandbox.git(&folder, &["commit", "--quiet", "--message=a submodule"]);
		sandbox.git(&folder, &["push", "--quiet"]);
		// a commit in the submodule that its own remote doesn't have, and a commit of mine that points at it
		sandbox.commit(&folder.join("inner"), "file", "work in the submodule\n");
		sandbox.commit(&folder, "file", "mine\n");
		sandbox.git(&folder, &["config", "push.recurseSubmodules", "on-demand"]);
		let shown = sandbox.to_confirm(&folder);
		let mine = shown.sends.clone();
		let inner = sandbox.names_at("inner.git");
		let sent = sandbox.apply(&folder, Action::ForcePush(shown));
		assert_eq!(sandbox.names_at("inner.git"), inner, "{sent:?}");
		// the commit is sent as plain git sends it, although it points at something that the others can't get yet
		assert_eq!(sent, Ok(Done::Pushed));
		assert!(sandbox.names_at("outer.git").contains(&mine));
	}

	#[test]
	fn force_push_test_tag_or_branch_named_like_the_commit_that_is_sent_is_not_sent_in_its_place() {
		// git looks for a branch or a tag of a name before it takes the name for the hash of a commit
		// each is tried alone, because git refuses a name that two of them have
		for kind in ["tag", "branch"] {
			let sandbox = Sandbox::new();
			let (folder, _) = sandbox.diverged("named like a commit");
			let mine = sandbox.text(&folder, &["rev-parse", "HEAD"]);
			let named =
				Invocation::git(Effect::Writes, &folder, &[kind]).operand(&mine).and_then(|named| named.operand("HEAD~1"));
			assert!(sandbox.run(named.expect("names")).succeeded(), "{kind}");
			let shown = sandbox.to_confirm(&folder);
			let forced = sandbox.apply(&folder, Action::ForcePush(shown));
			assert_eq!(forced, Ok(Done::Pushed), "{kind}");
			assert_eq!(sandbox.names_at("named like a commit.git"), format!("refs/heads/main {mine}"), "{kind}");
		}
	}

	#[test]
	fn force_push_test_tag_named_like_the_commit_to_replace_gives_no_leave_to_replace_another_one() {
		let sandbox = Sandbox::new();
		let (folder, elsewhere) = sandbox.diverged("leased by a name");
		let shown = sandbox.to_confirm(&folder);
		// a commit that was pushed since comes here as a tag, under the hash of the commit that was shown, and the
		// remote branch stays here as the fetch before left it
		let theirs = sandbox.pushed_from(&elsewhere, "file", "pushed since\n");
		let fetch = Invocation::git(Effect::Writes, &folder, &["fetch", "--quiet", "--refmap="])
			.operand("origin")
			.and_then(|fetch| fetch.operand(format!("refs/heads/main:refs/tags/{}", shown.expects)));
		assert!(sandbox.run(fetch.expect("names")).succeeded());
		assert_eq!(sandbox.to_confirm(&folder), shown);
		let refused = sandbox.apply(&folder, Action::ForcePush(shown));
		assert!(matches!(refused, Err(GitError::Refused(_))), "{refused:?}");
		assert_eq!(sandbox.names_at("leased by a name.git"), format!("refs/heads/main {theirs}"));
	}

	#[test]
	fn publish_test_branch_or_tag_with_the_full_name_inside_its_name_is_not_sent_in_its_place() {
		for kind in ["tag", "branch"] {
			let sandbox = Sandbox::new();
			let (folder, _) = sandbox.with_remote("full names");
			let main = sandbox.text(&folder, &["rev-parse", "main"]);
			sandbox.git(&folder, &["branch", "--no-track", "topic"]);
			// a commit that nobody asked to send, under a name that git finds when it looks for the branch
			sandbox.commit(&folder, "file", "not asked for\n");
			sandbox.git(&folder, &[kind, "refs/heads/topic"]);
			// git refuses a name that two of its references answer to, which sends nothing wrong and nothing at all
			let refused =
				sandbox.apply(&folder, Sandbox::publish("topic", "origin")).expect_err("two references answer to the name");
			assert!(refused.to_string().contains("matches more than one"), "{kind}: {refused}");
			assert_eq!(sandbox.names_at("full names.git"), format!("refs/heads/main {main}"), "{kind}");
		}
	}

	#[test]
	fn publish_test_name_that_only_points_at_a_branch_leaves_what_that_branch_follows_alone() {
		// git writes down what such a name follows in the settings of the branch that it points at
		for pointed_at in ["refs/heads/main", "refs/heads/topic"] {
			let sandbox = Sandbox::new();
			let (folder, _) = sandbox.with_remote("pointer");
			sandbox.git(&folder, &["branch", "--no-track", "topic"]);
			sandbox.git(&folder, &["symbolic-ref", "refs/heads/alias", pointed_at]);
			let settings = sandbox.settings(&folder);
			let on_remote = sandbox.names_at("pointer.git");
			assert_eq!(
				sandbox.apply(&folder, Sandbox::publish("alias", "origin")),
				Err(GitError::PointerReference),
				"{pointed_at}"
			);
			assert_eq!(sandbox.names_at("pointer.git"), on_remote, "{pointed_at}");
			assert_eq!(sandbox.settings(&folder), settings, "{pointed_at}");
		}
	}

	#[test]
	fn has_real_parents_test_file_that_gives_commits_other_parents_makes_no_list_shorter() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.diverged("looks shorter");
		let linked = sandbox.root().join("linked tree");
		let add = Invocation::git(Effect::Writes, &folder, &["worktree", "add", "--quiet", "-b", "topic"]);
		assert!(sandbox.run(add.operand(&linked).expect("a name")).succeeded());
		let opened = Repository::open(&linked, Arc::clone(sandbox.runner()), &[]);
		let repository = smol::block_on(opened).expect("a working tree");
		assert_eq!(smol::block_on(repository.apply(Sandbox::publish("topic", "origin"))), Ok(Done::Pushed));
		// the newest commit of theirs as a child of mine, with git told not to say a word about the file
		let mine = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		let theirs = sandbox.text(&folder, &["rev-parse", "origin/main"]);
		sandbox.git(&folder, &["config", "advice.graftFileDeprecated", "false"]);
		fs::write(folder.join(".git/info/grafts"), format!("{theirs} {mine}\n")).expect("written");
		// the file holds for every working tree of the repository
		for repository in [sandbox.open(&folder), repository] {
			assert_eq!(smol::block_on(repository.to_confirm()), Err(GitError::Grafted));
		}
	}

	#[test]
	fn replaced_by_force_push_test_repository_that_holds_a_part_of_the_history_lists_nothing_in_part() {
		let sandbox = Sandbox::new();
		let (_, elsewhere) = sandbox.with_remote("partly");
		// a copy that holds no more than the newest commit of the remote
		let partial = sandbox.root().join("partial");
		let address = format!("file://{}", sandbox.root().join("partly.git").display());
		let clone = Invocation::git(Effect::Writes, sandbox.root(), &["clone", "--quiet", "--depth=1"]);
		let clone = clone.operand(address).and_then(|clone| clone.operand(&partial));
		assert!(sandbox.run(clone.expect("names")).succeeded());
		// the others push two commits, and only the newer one is fetched
		sandbox.pushed_from(&elsewhere, "file", "theirs\n");
		let theirs = sandbox.pushed_from(&elsewhere, "file", "theirs again\n");
		sandbox.git(&partial, &["fetch", "--quiet", "--depth=1"]);
		assert_eq!(sandbox.text(&partial, &["rev-parse", "origin/main"]), theirs);
		sandbox.commit(&partial, "untouched", "mine\n");
		// a list with the one commit that is here would leave out the other one that the remote loses
		let asked = smol::block_on(sandbox.open(&partial).to_confirm());
		assert_eq!(asked, Err(GitError::PartOfTheHistory));
		let shown = Overwrite {
			push: PushTo::main(),
			sends: sandbox.text(&partial, &["rev-parse", "HEAD"]),
			expects: theirs.clone(),
			replaces: Vec::new(),
			on_main: true,
		};
		assert_eq!(sandbox.apply(&partial, Action::ForcePush(shown)), Err(GitError::PartOfTheHistory));
		assert_eq!(sandbox.names_at("partly.git"), format!("refs/heads/main {theirs}"));
	}

	#[test]
	fn replaced_by_force_push_test_commit_that_stands_for_another_one_here_alone_hides_nothing() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.diverged("stands for another");
		let newer = sandbox.text(&folder, &["rev-parse", "origin/main"]);
		let older = sandbox.text(&folder, &["rev-parse", "origin/main~1"]);
		let first = sandbox.text(&folder, &["rev-parse", "origin/main~2"]);
		// here the newest commit of the remote is made to look like a child of mine, and the remote, which knows
		// nothing of that, loses the commit before it as well
		sandbox.git(&folder, &["replace", "--graft", "origin/main", "HEAD"]);
		let shown = sandbox.to_confirm(&folder);
		let replaced = shown.replaces.into_iter();
		assert_eq!(
			replaced.map(|commit| (commit.hash, commit.parents)).collect::<Vec<_>>(),
			[(newer, vec![older.clone()]), (older, vec![first])]
		);
	}

	#[test]
	fn publish_test_remote_with_a_folder_and_an_accent_in_its_name_is_the_one_that_gets_and_loses() {
		let sandbox = Sandbox::new();
		let (folder, elsewhere) = sandbox.with_remote("odd remote");
		let name = "up/str\u{e9}am";
		let rename = Invocation::git(Effect::Writes, &folder, &["remote", "rename", "origin"]);
		assert!(sandbox.run(rename.operand(name).expect("a name")).succeeded());
		let main = sandbox.text(&folder, &["rev-parse", "main"]);
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "topic"]);
		assert_eq!(sandbox.apply(&folder, Sandbox::publish("topic", name)), Ok(Done::Pushed));
		// somebody else adds a commit to the branch, and i add another one
		sandbox.git(&elsewhere, &["fetch", "--quiet"]);
		sandbox.git(&elsewhere, &["checkout", "--quiet", "--detach", "origin/topic"]);
		sandbox.commit(&elsewhere, "file", "theirs\n");
		sandbox.git(&elsewhere, &["push", "--quiet", "origin", "HEAD:refs/heads/topic"]);
		let theirs = sandbox.text(&elsewhere, &["rev-parse", "HEAD"]);
		assert_eq!(sandbox.apply(&folder, Action::Fetch(FetchFrom::default())), Ok(Done::Quietly));
		sandbox.commit(&folder, "untouched", "mine\n");
		let mine = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		let shown = sandbox.to_confirm(&folder);
		let replaced = shown.replaces.iter().map(|commit| commit.hash.clone());
		assert_eq!(replaced.collect::<Vec<_>>(), [theirs]);
		assert_eq!(shown.push.place.remote, name);
		assert_eq!(sandbox.apply(&folder, Action::ForcePush(shown)), Ok(Done::Pushed));
		assert_eq!(sandbox.names_at("odd remote.git"), format!("refs/heads/main {main}\nrefs/heads/topic {mine}"));
	}

	#[test]
	fn replaced_by_force_push_test_remote_commit_that_is_gone_from_this_disk_is_not_shown_as_nothing_to_lose() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.diverged("damaged");
		let theirs = sandbox.text(&folder, &["rev-parse", "origin/main"]);
		// the newest commit of the remote branch is gone from the disk, as after a crash, and the name for it is not
		let (start, rest) = theirs.split_at(2);
		fs::remove_file(folder.join(".git/objects").join(start).join(rest)).expect("a commit in a file of its own");
		let on_remote = sandbox.names_at("damaged.git");
		assert_eq!(smol::block_on(sandbox.open(&folder).to_confirm()), Err(GitError::NoSuchCommit));
		// a list without the two commits that the remote would lose is no leave to push either
		let shown = Overwrite {
			push: PushTo::main(),
			sends: sandbox.text(&folder, &["rev-parse", "HEAD"]),
			expects: theirs,
			replaces: Vec::new(),
			on_main: true,
		};
		assert_eq!(sandbox.apply(&folder, Action::ForcePush(shown)), Err(GitError::NoSuchCommit));
		assert_eq!(sandbox.names_at("damaged.git"), on_remote);
	}

	#[test]
	fn force_push_test_branch_with_the_full_name_inside_its_name_on_the_remote_loses_nothing() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.diverged("nested and forced");
		let shown = sandbox.to_confirm(&folder);
		// somebody moved the branch on the remote away since the last fetch, to the name that git takes for it
		let remote = sandbox.root().join("nested and forced.git");
		let nested = "refs/heads/refs/heads/main";
		sandbox.git(&remote, &["update-ref", nested, "refs/heads/main"]);
		sandbox.git(&remote, &["update-ref", "-d", "refs/heads/main"]);
		let sent = sandbox.apply(&folder, Action::ForcePush(shown.clone()));
		let on_remote = sandbox.names_at("nested and forced.git");
		assert!(on_remote.contains(&format!("{nested} {}", shown.expects)), "{sent:?}: {on_remote}");
	}

	#[test]
	fn publish_test_branch_can_be_pushed_again_from_a_clone_of_a_single_branch() {
		let sandbox = Sandbox::new();
		sandbox.with_remote("single");
		let folder = sandbox.root().join("clone of one branch");
		let options = ["clone", "--quiet", "--single-branch", "--branch=main"];
		let clone = Invocation::git(Effect::Writes, sandbox.root(), &options)
			.operand(sandbox.root().join("single.git"))
			.and_then(|clone| clone.operand(&folder));
		assert!(sandbox.run(clone.expect("names")).succeeded());
		let main = sandbox.text(&folder, &["rev-parse", "main"]);
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "topic"]);
		assert_eq!(sandbox.apply(&folder, Sandbox::publish("topic", "origin")), Ok(Done::Pushed));
		// the branch was called published, so the next commit on it has a place to go to
		sandbox.commit(&folder, "file", "more\n");
		let more = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		assert_eq!(sandbox.push(&folder), Ok(Done::Pushed));
		assert_eq!(sandbox.names_at("single.git"), format!("refs/heads/main {main}\nrefs/heads/topic {more}"));
	}

	impl Sandbox {
		/// makes the file in which git keeps the parents of commits for speed say that a commit has another parent,
		/// as a damaged or a planted file would
		fn misled(&self, folder: &Path, child: &str, parent: &str) {
			self.git(folder, &["config", "commitGraph.generationVersion", "1"]);
			self.git(folder, &["commit-graph", "write", "--reachable"]);
			let file = folder.join(".git/objects/info/commit-graph");
			let mut graph = fs::read(&file).expect("the file that git just wrote");
			let table = |name: &[u8]| {
				let mut entries = graph[8..].chunks(12);
				let entry = entries.find(|entry| entry.starts_with(name));
				let place = entry.expect("a table")[4..12].try_into();
				u64::from_be_bytes(place.expect("eight bytes")) as usize
			};
			let (hashes, commits) = (table(b"OIDL"), table(b"CDAT"));
			let row = |hash: &str| {
				let mut rows = graph[hashes..commits].chunks(20);
				let is_wanted = |row: &[u8]| {
					let digits = row.iter().map(|byte| format!("{byte:02x}"));
					digits.collect::<String>() == hash
				};
				rows.position(is_wanted).expect("a commit in the file")
			};
			let (child, parent) = (row(child), row(parent));
			// a row is the hash of a tree, the rows of two parents, and eight bytes of dates
			let first_parent = commits + child * 36 + 20;
			let parent = u32::try_from(parent).expect("a small file").to_be_bytes();
			graph[first_parent..first_parent + 4].copy_from_slice(&parent);
			fs::remove_file(&file).expect("git writes it without leave to change it");
			fs::write(&file, graph).expect("written");
		}
	}

	#[test]
	fn replaced_by_force_push_test_file_of_the_repository_that_misstates_parents_hides_nothing() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.diverged("hidden");
		let newer = sandbox.text(&folder, &["rev-parse", "origin/main"]);
		let older = sandbox.text(&folder, &["rev-parse", "origin/main~1"]);
		let first = sandbox.text(&folder, &["rev-parse", "origin/main~2"]);
		sandbox.misled(&folder, &newer, &first);
		let shown = sandbox.to_confirm(&folder);
		let replaced = shown.replaces.into_iter().map(|commit| commit.hash);
		assert_eq!(replaced.collect::<Vec<_>>(), [newer, older]);
	}

	#[test]
	fn force_push_test_every_name_that_git_takes_for_the_named_branch_is_left_as_it_is_on_the_remote() {
		// where the remote has no refs/heads/main, git takes each of these for it, one at a time
		let taken_for_it = [
			"refs/refs/heads/main",
			"refs/tags/refs/heads/main",
			"refs/heads/refs/heads/main",
			"refs/remotes/refs/heads/main",
			"refs/remotes/refs/heads/main/HEAD",
		];
		for nested in taken_for_it {
			let sandbox = Sandbox::new();
			let (folder, _) = sandbox.diverged("taken for it");
			sandbox.commit(&folder, "file", "mine\n");
			let theirs = sandbox.text(&folder, &["rev-parse", "origin/main"]);
			let action = Action::ForcePush(sandbox.to_confirm(&folder));
			let remote = sandbox.root().join("taken for it.git");
			sandbox.git(&remote, &["update-ref", nested, "refs/heads/main"]);
			sandbox.git(&remote, &["update-ref", "-d", "refs/heads/main"]);
			let sent = sandbox.apply(&folder, action);
			assert_eq!(sandbox.names_at("taken for it.git"), format!("{nested} {theirs}"), "{nested}: {sent:?}");
			assert!(matches!(sent, Err(GitError::Refused(_))), "{nested}: {sent:?}");
		}
	}

	#[test]
	fn place_to_push_test_settings_that_git_takes_for_no_branch_of_the_same_name_send_nothing() {
		let settings: [&[&[&'static str]]; 3] = [
			// a branch to follow without a remote to follow it on, which git takes for nothing to follow
			&[&["config", "branch.topic.merge", "refs/heads/topic"], &["config", "remote.pushDefault", "origin"]],
			// two branches to follow, of which git goes by the first
			&[
				&["config", "branch.topic.remote", "origin"],
				&["config", "branch.topic.merge", "refs/heads/main"],
				&["config", "--add", "branch.topic.merge", "refs/heads/topic"],
			],
			// the short name of the branch, which is not how git writes down what a branch follows
			&[&["config", "branch.topic.remote", "origin"], &["config", "branch.topic.merge", "topic"]],
		];
		for (number, settings) in settings.into_iter().enumerate() {
			let sandbox = Sandbox::new();
			let (folder, _) = sandbox.with_remote("no place");
			sandbox.git(&folder, &["checkout", "--quiet", "-b", "topic"]);
			sandbox.commit(&folder, "file", "mine\n");
			for setting in settings {
				sandbox.git(&folder, setting);
			}
			let on_remote = sandbox.names_at("no place.git");
			assert_eq!(sandbox.push(&folder), Err(GitError::NowhereToPush), "settings {number}");
			assert_eq!(sandbox.names_at("no place.git"), on_remote, "settings {number}");
		}
	}

	#[test]
	fn place_to_push_test_branch_with_an_accent_of_two_signs_goes_to_the_one_with_the_same_two() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("two signs");
		for repository in [&folder, &sandbox.root().join("two signs.git")] {
			sandbox.git(repository, &["config", "core.precomposeUnicode", "false"]);
		}
		let name = "cafe\u{301}";
		sandbox.git(&folder, &["checkout", "--quiet", "-b", name]);
		sandbox.git(&folder, &["push", "--quiet", "--set-upstream", "origin", name]);
		let place = smol::block_on(sandbox.open(&folder).place_to_push());
		assert_eq!(place.map(|push| push.place.branch), Ok(OsString::from(format!("refs/heads/{name}"))));
	}

	#[test]
	fn push_test_branch_that_follows_an_address_is_pushed_there_and_nowhere_else() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("followed address");
		let other = sandbox.bare("other.git");
		let on_remote = sandbox.names_at("followed address.git");
		for address in ["../other.git", other.to_str().expect("a path that is text")] {
			let follow = Invocation::git(Effect::Writes, &folder, &["config"]);
			let follow = follow.option("branch.main.remote", address);
			assert!(sandbox.run(follow).succeeded());
			sandbox.commit(&folder, "file", &format!("{address}\n"));
			assert_eq!(sandbox.push(&folder), Ok(Done::Pushed), "{address}");
			let mine = sandbox.text(&folder, &["rev-parse", "HEAD"]);
			assert_eq!(sandbox.names_at("other.git"), format!("refs/heads/main {mine}"), "{address}");
			assert_eq!(sandbox.names_at("followed address.git"), on_remote);
		}
	}

	#[test]
	fn replaced_by_force_push_test_branch_of_a_clone_of_a_single_branch_is_never_guessed_at() {
		let sandbox = Sandbox::new();
		sandbox.with_remote("single and forced");
		let folder = sandbox.root().join("clone of one branch");
		let options = ["clone", "--quiet", "--single-branch", "--branch=main"];
		let clone = Invocation::git(Effect::Writes, sandbox.root(), &options)
			.operand(sandbox.root().join("single and forced.git"))
			.and_then(|clone| clone.operand(&folder));
		assert!(sandbox.run(clone.expect("names")).succeeded());
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "topic"]);
		assert_eq!(sandbox.apply(&folder, Sandbox::publish("topic", "origin")), Ok(Done::Pushed));
		// no fetch leaves the branch here, so nothing says what the remote would lose
		assert_eq!(smol::block_on(sandbox.open(&folder).to_confirm()), Err(GitError::RemoteBranchUnknown));
	}

	#[test]
	fn followed_by_test_passwords_in_my_own_settings_never_reach_the_activity_log() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.diverged("my own and sent");
		sandbox.git(&folder, &["branch", "--no-track", "topic"]);
		fs::write(
			sandbox.root().join("home/.gitconfig"),
			"[sendemail]\n\tsmtpPass = HUNTER2\n[http]\n\tproxy = somebody:HUNTER4@proxy.invalid:3128\n\textraHeader = Cookie: session=HUNTER5\n",
		)
		.expect("written");
		// what a branch follows is read for the list, for each kind of push and after a branch was published
		let shown = sandbox.to_confirm(&folder);
		let sent = [Action::ForcePush(shown.clone()), Sandbox::publish("topic", "origin"), Action::Push(shown.push)];
		for action in sent {
			assert_eq!(sandbox.apply(&folder, action.clone()), Ok(Done::Pushed), "{action:?}");
		}
		let logged = ["HUNTER2", "HUNTER4", "HUNTER5"].into_iter().filter(|secret| sandbox.log_holds(secret.as_bytes()));
		assert_eq!(logged.collect::<Vec<_>>(), [""; 0]);
	}

	#[test]
	fn pull_test_branch_that_follows_nothing_is_pulled_where_the_remote_is_fetched_for_one_branch() {
		// what `git clone --single-branch` writes, and git then merges that one branch whatever is checked out
		let single = "+refs/heads/main:refs/remotes/origin/main";
		for checkout in [["checkout", "--quiet", "-b", "topic"], ["checkout", "--quiet", "--detach", "main"]] {
			let sandbox = Sandbox::new();
			let (folder, elsewhere) = sandbox.with_remote("single branch");
			sandbox.git(&folder, &["config", "remote.origin.fetch", single]);
			sandbox.git(&folder, &checkout);
			let theirs = sandbox.pushed_from(&elsewhere, "file", "theirs\n");
			let start = sandbox.snapshot(&folder);
			let pulled = sandbox.apply(&folder, Action::Pull(PullFrom::default()));
			assert!(matches!(pulled, Ok(Done::Pulled(_))), "{checkout:?}: {pulled:?}");
			assert_eq!(sandbox.text(&folder, &["rev-parse", "HEAD"]), theirs);
			let undone = sandbox.apply(&folder, Action::Undo(None));
			assert_eq!(sandbox.snapshot(&folder), start, "{checkout:?}: {undone:?}");
		}
	}

	#[test]
	fn pull_test_first_pull_that_stops_halfway_leaves_nothing_of_theirs_staged() {
		for staged in [false, true] {
			let sandbox = Sandbox::new();
			let (folder, elsewhere) = sandbox.with_remote("halfway");
			sandbox.pushed_from(&elsewhere, "file", "theirs\n");
			// a branch without a commit in a repository that has some, with or without something staged on it
			sandbox.git(&folder, &["switch", "--quiet", "--orphan", "fresh"]);
			sandbox.git(&folder, &["config", "branch.fresh.remote", "origin"]);
			sandbox.git(&folder, &["config", "branch.fresh.merge", "refs/heads/main"]);
			if staged {
				fs::write(folder.join("mine"), b"mine\n").expect("written");
				sandbox.git(&folder, &["add", "mine"]);
			}
			let start = sandbox.snapshot(&folder);
			let lock = folder.join(".git/refs/heads/fresh.lock");
			fs::write(&lock, b"").expect("a lock");
			let pulled = sandbox.apply(&folder, Action::Pull(PullFrom::default()));
			assert!(pulled.is_err(), "{pulled:?}");
			assert_eq!(sandbox.snapshot(&folder), start, "{staged}: {pulled:?}");
			fs::remove_file(&lock).expect("the test's own lock");
			assert_eq!(sandbox.apply(&folder, Action::Pull(PullFrom::default())), Ok(Done::PulledFirst), "{staged}");
			assert_eq!(sandbox.apply(&folder, Action::Pull(PullFrom::default())), Ok(Done::Quietly));
			if staged {
				assert_eq!(sandbox.staged(&folder, "mine"), b"mine\n");
			}
			sandbox.pushed_from(&elsewhere, "file", "more\n");
			let start = sandbox.snapshot(&folder);
			let pulled = sandbox.apply(&folder, Action::Pull(PullFrom::default()));
			assert!(matches!(pulled, Ok(Done::Pulled(_))), "{pulled:?}");
			let undone = sandbox.apply(&folder, Action::Undo(None));
			assert_eq!(undone, Ok(Done::Undone(String::from("Pull"))));
			assert_eq!(sandbox.snapshot(&folder), start);
		}
	}

	#[test]
	fn pull_test_first_pull_with_long_hashes_and_in_a_linked_worktree_is_told_from_nothing_new() {
		let sandbox = Sandbox::new();
		let theirs = sandbox.root().join("long");
		fs::create_dir(&theirs).expect("new");
		sandbox.git(&theirs, &["init", "--quiet", "--object-format=sha256", "--initial-branch=main"]);
		sandbox.commit(&theirs, "file", "theirs\n");
		let clone = sandbox.root().join("empty");
		fs::create_dir(&clone).expect("new");
		sandbox.git(&clone, &["init", "--quiet", "--object-format=sha256", "--initial-branch=main"]);
		sandbox.configured(&clone, "remote.origin.url", &theirs.display().to_string());
		sandbox.git(&clone, &["config", "remote.origin.fetch", "+refs/heads/*:refs/remotes/origin/*"]);
		sandbox.git(&clone, &["config", "branch.main.remote", "origin"]);
		sandbox.git(&clone, &["config", "branch.main.merge", "refs/heads/main"]);
		assert_eq!(sandbox.apply(&clone, Action::Pull(PullFrom::default())), Ok(Done::PulledFirst));
		assert_eq!(sandbox.apply(&clone, Action::Pull(PullFrom::default())), Ok(Done::Quietly));
		sandbox.git(&clone, &["worktree", "add", "--quiet", "--orphan", "-b", "side", "../side"]);
		let side = sandbox.root().join("side");
		sandbox.git(&side, &["config", "branch.side.remote", "origin"]);
		sandbox.git(&side, &["config", "branch.side.merge", "refs/heads/main"]);
		let opened = Repository::open(&side, Arc::clone(sandbox.runner()), &[]);
		let opened = smol::block_on(opened).expect("a repository");
		assert_eq!(smol::block_on(opened.apply(Action::Pull(PullFrom::default()))), Ok(Done::PulledFirst));
		assert_eq!(smol::block_on(opened.apply(Action::Pull(PullFrom::default()))), Ok(Done::Quietly));
		assert_eq!(sandbox.text(&side, &["rev-parse", "HEAD"]), sandbox.text(&theirs, &["rev-parse", "HEAD"]));
	}

	#[test]
	fn publish_test_branch_that_follows_something_follows_its_own_new_branch_afterwards() {
		let follows: [&[&[&'static str]]; 4] = [
			&[&["branch", "--quiet", "--set-upstream-to=origin/main", "topic"]],
			&[&["branch", "--quiet", "--set-upstream-to=main", "topic"]],
			// half of what a branch follows
			&[&["config", "branch.topic.remote", "fork"]],
			&[&["config", "branch.topic.merge", "refs/heads/elsewhere"]],
		];
		for (number, settings) in follows.into_iter().enumerate() {
			let sandbox = Sandbox::new();
			let (folder, _) = sandbox.with_remote("follows");
			sandbox.git(&folder, &["checkout", "--quiet", "--no-track", "-b", "topic"]);
			sandbox.commit(&folder, "file", "mine\n");
			for setting in settings {
				sandbox.git(&folder, setting);
			}
			let main = sandbox.text(&folder, &["rev-parse", "main"]);
			let start = sandbox.snapshot(&folder);
			assert_eq!(sandbox.apply(&folder, Sandbox::publish("topic", "origin")), Ok(Done::Pushed), "setting {number}");
			let followed = ["rev-parse", "--symbolic-full-name", "topic@{upstream}"];
			assert_eq!(sandbox.text(&folder, &followed), "refs/remotes/origin/topic", "setting {number}");
			assert_eq!(sandbox.snapshot(&folder), start, "setting {number}");
			// and a push knows from now on where the branch goes, which is not the branch that it was made from
			sandbox.commit(&folder, "file", "more\n");
			let more = sandbox.text(&folder, &["rev-parse", "HEAD"]);
			assert_eq!(sandbox.push(&folder), Ok(Done::Pushed));
			assert_eq!(
				sandbox.names_at("follows.git"),
				format!("refs/heads/main {main}\nrefs/heads/topic {more}"),
				"setting {number}"
			);
		}
	}

	#[test]
	fn publish_test_branch_that_goes_on_following_another_one_is_not_called_published() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("follows two");
		sandbox.git(&folder, &["branch", "--no-track", "topic"]);
		// git writes over no setting that is there twice, and goes by the first of the two
		for followed in ["refs/heads/main", "refs/heads/topic"] {
			sandbox.configured(&folder, "branch.topic.merge", followed);
		}
		sandbox.configured(&folder, "branch.topic.remote", "origin");
		let published = sandbox.apply(&folder, Sandbox::publish("topic", "origin"));
		let followed = ["rev-parse", "--symbolic-full-name", "topic@{upstream}"];
		assert_eq!(sandbox.text(&folder, &followed), "refs/remotes/origin/main");
		assert!(matches!(published, Err(GitError::Warned(_))), "{published:?}");
	}

	#[test]
	fn followed_by_test_password_in_the_address_that_a_branch_follows_is_never_shown_in_the_activity_log() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("follows an address");
		let file = folder.join(".git/config");
		let written = fs::read_to_string(&file).expect("readable");
		// nothing listens there, so git gives up at once and nothing leaves this machine
		let address = "https://dominik:correct HUNTER2@127.0.0.1:1/r.git";
		let written = written.replace("remote = origin", &format!("remote = {address}"));
		assert!(written.contains(address));
		fs::write(&file, written).expect("written");
		let refused = sandbox.push(&folder);
		let Err(refused @ GitError::Refused(_)) = refused else { panic!("nobody answers: {refused:?}") };
		assert!(!refused.to_string().contains("HUNTER2"), "{refused}");
		assert!(!sandbox.log_shows(b"HUNTER2"));
	}

	#[test]
	fn push_test_goes_to_the_chosen_branch_and_takes_the_tags_along_only_where_that_is_ticked() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("chosen");
		sandbox.git(&folder, &["push", "--quiet", "origin", "main:next"]);
		let old = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		sandbox.commit(&folder, "file", "mine\n");
		sandbox.git(&folder, &["tag", "v1"]);
		let mine = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		let to_next = PushTo {
			place: Place { remote: OsString::from("origin"), branch: OsString::from("refs/heads/next") },
			..PushTo::main()
		};
		// another branch is checked out by the time the push has its turn, and the one of the dialog goes
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "other", "HEAD~1"]);
		let settings = sandbox.settings(&folder);
		let pushed = sandbox.apply(&folder, Action::Push(to_next.clone()));
		assert_eq!(pushed, Ok(Done::Pushed));
		assert_eq!(sandbox.names_at("chosen.git"), format!("refs/heads/main {old}\nrefs/heads/next {mine}"));
		let with_tags = PushTo { tags: true, ..to_next };
		let pushed = sandbox.apply(&folder, Action::Push(with_tags));
		assert_eq!(pushed, Ok(Done::Pushed));
		assert_eq!(
			sandbox.names_at("chosen.git"),
			format!("refs/heads/main {old}\nrefs/heads/next {mine}\nrefs/tags/v1 {mine}")
		);
		// what a branch follows is its own business, and nobody asked to change it
		assert_eq!(sandbox.settings(&folder), settings);
		assert_eq!(sandbox.undoable(&folder), Ok(None));
	}

	#[test]
	fn push_test_branch_gets_another_name_on_the_remote_and_follows_it_only_where_that_is_ticked() {
		for follows in [true, false] {
			let sandbox = Sandbox::new();
			let (folder, _) = sandbox.with_remote("renamed there");
			sandbox.git(&folder, &["branch", "--no-track", "topic"]);
			let commit = sandbox.text(&folder, &["rev-parse", "topic"]);
			let publish = PushTo {
				branch: OsString::from("refs/heads/topic"),
				place: Place { remote: OsString::from("origin"), branch: OsString::from("refs/heads/shared/topic") },
				fetched_as: None,
				tags: false,
				follows,
				hooks: Hooks::Run,
			};
			assert_eq!(sandbox.apply(&folder, Action::Push(publish)), Ok(Done::Pushed));
			assert_eq!(
				sandbox.names_at("renamed there.git"),
				format!("refs/heads/main {commit}\nrefs/heads/shared/topic {commit}")
			);
			let followed = ["for-each-ref", "--format=%(upstream)", "refs/heads/topic"];
			assert_eq!(
				sandbox.text(&folder, &followed),
				match follows {
					true => "refs/remotes/origin/shared/topic",
					false => "",
				}
			);
		}
	}

	#[test]
	fn force_push_test_chosen_branch_loses_what_was_listed_and_a_tag_on_the_remote_stays() {
		let sandbox = Sandbox::new();
		let (folder, elsewhere) = sandbox.diverged("chosen to lose");
		sandbox.git(&elsewhere, &["push", "--quiet", "origin", "HEAD~1:refs/heads/next"]);
		sandbox.git(&elsewhere, &["tag", "v1"]);
		sandbox.git(&elsewhere, &["push", "--quiet", "origin", "v1"]);
		sandbox.git(&folder, &["fetch", "--quiet", "--no-tags"]);
		sandbox.git(&folder, &["tag", "v1"]);
		let theirs = sandbox.text(&elsewhere, &["rev-parse", "HEAD"]);
		let lost = sandbox.text(&elsewhere, &["rev-parse", "HEAD~1"]);
		let push = PushTo {
			place: Place { remote: OsString::from("origin"), branch: OsString::from("refs/heads/next") },
			fetched_as: Some(OsString::from("refs/remotes/origin/next")),
			tags: true,
			..PushTo::main()
		};
		let shown = smol::block_on(sandbox.open(&folder).replaced_by_force_push(&push));
		let shown = shown.expect("a list");
		let replaced = shown.replaces.iter().map(|commit| &commit.hash[..]);
		assert_eq!(replaced.collect::<Vec<_>>(), [lost]);
		let mine = shown.sends.clone();
		// git sends the branch, and says no to the tag that is another one on the remote
		let pushed = sandbox.apply(&folder, Action::ForcePush(shown));
		let refusal = pushed.expect_err("the tag is taken").to_string();
		assert!(refusal.contains("already exists"), "{refusal}");
		assert_eq!(
			sandbox.names_at("chosen to lose.git"),
			format!("refs/heads/main {theirs}\nrefs/heads/next {mine}\nrefs/tags/v1 {theirs}")
		);
	}

	#[test]
	fn replaced_by_force_push_test_branch_whose_accent_is_written_as_two_signs_is_found_beside_its_twin() {
		let sandbox = Sandbox::new();
		let (folder, elsewhere) = sandbox.diverged("accent");
		let remote = sandbox.root().join("accent.git");
		// a server that is no mac keeps every name the way it was sent
		for place in [&remote, &folder] {
			sandbox.git(place, &["config", "core.precomposeUnicode", "false"]);
		}
		let twins = [("refs/heads/cafe\u{301}", "main"), ("refs/heads/caf\u{e9}", "main~1")];
		// the disk of a mac takes the two names for one file, so each is packed before the next one is written
		for (name, commit) in twins {
			sandbox.git(&remote, &["update-ref", name, commit]);
			sandbox.git(&remote, &["pack-refs", "--all"]);
			sandbox.git(&folder, &["fetch", "--quiet"]);
			sandbox.git(&folder, &["pack-refs", "--all"]);
		}
		// git writes this into every new repository on a mac
		sandbox.git(&folder, &["config", "core.precomposeUnicode", "true"]);
		let push = PushTo {
			place: Place { remote: OsString::from("origin"), branch: OsString::from("refs/heads/cafe\u{301}") },
			fetched_as: Some(OsString::from("refs/remotes/origin/cafe\u{301}")),
			..PushTo::main()
		};
		let shown = smol::block_on(sandbox.open(&folder).replaced_by_force_push(&push));
		let shown = shown.expect("a list");
		// the twin with one sign holds only the older of the two
		let theirs = sandbox.text(&elsewhere, &["rev-list", "--max-count=2", "HEAD"]);
		let theirs = theirs.lines().collect::<Vec<_>>();
		let replaced = shown.replaces.iter().map(|commit| &commit.hash[..]);
		assert_eq!(replaced.collect::<Vec<_>>(), theirs);
		let mine = shown.sends.clone();
		let pushed = sandbox.apply(&folder, Action::ForcePush(shown));
		assert_eq!(pushed, Ok(Done::Pushed));
		let there = ["for-each-ref", "--format=%(objectname)", "refs/heads/caf*"];
		assert_eq!(sandbox.text(&remote, &there), format!("{mine}\n{}", theirs[1]));
	}

	#[test]
	fn push_test_branch_that_follows_an_accent_of_two_signs_goes_there_and_never_to_its_twin() {
		let sandbox = Sandbox::new();
		let (folder, elsewhere) = sandbox.diverged("accent");
		let remote = sandbox.root().join("accent.git");
		// a server that is no mac keeps every name the way it was sent
		for place in [&remote, &folder] {
			sandbox.git(place, &["config", "core.precomposeUnicode", "false"]);
		}
		for (name, commit) in [("refs/heads/cafe\u{301}", "main"), ("refs/heads/caf\u{e9}", "main~1")] {
			sandbox.git(&remote, &["update-ref", name, commit]);
			sandbox.git(&remote, &["pack-refs", "--all"]);
			sandbox.git(&folder, &["fetch", "--quiet"]);
			sandbox.git(&folder, &["pack-refs", "--all"]);
		}
		sandbox.git(&folder, &["config", "core.precomposeUnicode", "true"]);
		let twin = sandbox.text(&remote, &["rev-parse", "main~1"]);
		let theirs = OsString::from("cafe\u{301}");
		let checked_out = sandbox.apply(
			&folder,
			Action::CreateBranch(NewBranch {
				start: OsString::from("refs/remotes/origin/cafe\u{301}"),
				name: theirs,
				tracks: true,
				checks_out: true,
			}),
		);
		assert_eq!(checked_out, Ok(Done::Quietly));
		let at = |name: &str| {
			let there = sandbox.names_at("accent.git");
			let mut there = there.lines().filter_map(|line| line.split_once(' '));
			let there = there.find_map(|(known, commit)| (known == name).then_some(commit));
			there.map(String::from)
		};
		// somebody else goes on there, and a pull that names the branch brings that and nothing of the twin
		let new = sandbox.pushed_from(&elsewhere, "file", "theirs once more\n");
		sandbox.git(&remote, &["update-ref", "refs/heads/cafe\u{301}", "main"]);
		sandbox.git(&remote, &["pack-refs", "--all"]);
		let pulled = sandbox.apply(
			&folder,
			Action::Pull(PullFrom {
				place: Some(Place { remote: OsString::from("origin"), branch: OsString::from("refs/heads/cafe\u{301}") }),
				rebases: false,
			}),
		);
		assert!(matches!(pulled, Ok(Done::Pulled(_))), "{pulled:?}");
		assert_eq!(sandbox.text(&folder, &["rev-parse", "HEAD"]), new);
		sandbox.commit(&folder, "mine", "mine\n");
		let mine = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		// it follows the branch that looks the same, so there is no question about the place
		assert_eq!(sandbox.push(&folder), Ok(Done::Pushed));
		assert_eq!(at("refs/heads/cafe\u{301}"), Some(mine));
		assert_eq!(at("refs/heads/caf\u{e9}"), Some(twin));
	}

	#[test]
	fn replaced_by_force_push_test_main_and_the_default_of_the_remote_are_told_apart() {
		for (branch, default, on_main) in [
			("main", "main", true),
			("master", "master", true),
			("master", "main", false),
			("develop", "develop", true),
			("topic", "main", false),
		] {
			let sandbox = Sandbox::new();
			let (folder, _) = sandbox.with_remote("risk");
			let branch = OsString::from(format!("refs/heads/{branch}"));
			let create = Invocation::git(Effect::Writes, &folder, &["update-ref"]);
			let create = create.operand(&branch).and_then(|create| create.operand("HEAD"));
			assert!(sandbox.run(create.expect("names")).succeeded());
			let head = Invocation::git(Effect::Writes, &folder, &["symbolic-ref"]);
			let head = head.operand("HEAD").and_then(|head| head.operand(&branch));
			assert!(sandbox.run(head.expect("names")).succeeded());
			let place = |branch: &OsString| Place { remote: OsString::from("origin"), branch: branch.clone() };
			let short = branch.to_string_lossy().replace("refs/heads/", "");
			let publish = PushTo {
				branch: branch.clone(),
				place: place(&branch),
				fetched_as: None,
				tags: false,
				follows: true,
				hooks: Hooks::Run,
			};
			assert_eq!(sandbox.apply(&folder, Action::Push(publish)), Ok(Done::Pushed));
			let head = Invocation::git(Effect::Writes, &folder, &["symbolic-ref"]);
			let head = head
				.operand("refs/remotes/origin/HEAD")
				.and_then(|head| head.operand(format!("refs/remotes/origin/{default}")));
			assert!(sandbox.run(head.expect("names")).succeeded());
			let shown = sandbox.to_confirm(&folder);
			assert_eq!(shown.on_main, on_main, "{short} where {default} is the default");
		}
	}

	#[test]
	fn pull_test_both_sides_moved_and_my_settings_decide_as_they_do_for_git() {
		let settings: [(&[&[&'static str]], &str); 14] = [
			(&[], "Need to specify how to reconcile divergent branches"),
			(&[&["config", "pull.rebase", "false"]], "merge"),
			(&[&["config", "pull.ff", "false"]], "merge"),
			(&[&["config", "pull.ff", "true"]], "merge"),
			(&[&["config", "pull.rebase", "yes"]], "rebase"),
			(&[&["config", "pull.rebase", "i"]], "rebase"),
			// a typing mistake is no yes to making my commits anew
			(&[&["config", "pull.rebase", "flase"]], "invalid value for 'pull.rebase'"),
			(&[&["config", "branch.main.rebase", "flase"]], "invalid value for 'branch.main.rebase'"),
			(&[&["config", "pull.ff", "false"], &["config", "pull.rebase", "flase"]], "invalid value for 'pull.rebase'"),
			(&[&["config", "pull.rebase", "true"], &["config", "branch.main.rebase", "false"]], "merge"),
			(&[&["config", "branch.main.rebase", "true"]], "rebase"),
			(&[&["config", "pull.ff", "onyl"]], "invalid value for 'pull.ff'"),
			(&[&["config", "pull.ff", "only"]], "Not possible to fast-forward"),
			// forward only comes before a rebase
			(&[&["config", "pull.ff", "only"], &["config", "pull.rebase", "true"]], "Not possible to fast-forward"),
		];
		for (settings, expected) in settings {
			let sandbox = Sandbox::new();
			let (folder, elsewhere) = sandbox.with_remote("both moved");
			let theirs = sandbox.pushed_from(&elsewhere, "file", "theirs\n");
			sandbox.commit(&folder, "untouched", "mine\n");
			for setting in settings {
				sandbox.git(&folder, setting);
			}
			let start = sandbox.snapshot(&folder);
			let pulled = sandbox.apply(&folder, Action::Pull(PullFrom::default()));
			let parents = sandbox.text(&folder, &["log", "--max-count=1", "--format=%P"]);
			match expected {
				"merge" => assert_eq!(parents.split(' ').count(), 2, "{settings:?}"),
				"rebase" => assert_eq!(parents, theirs, "{settings:?}"),
				words => {
					let refusal = pulled.expect_err("git refuses");
					assert!(refusal.is_from_git(), "{settings:?}: {refusal:?}");
					assert!(refusal.to_string().contains(words), "{refusal}");
					assert_eq!(sandbox.snapshot(&folder), start);
					assert_eq!(sandbox.undoable(&folder), Ok(None));
					// what was fetched stays, as after git's own pull
					let fetched = sandbox.text(&folder, &["rev-parse", "origin/main"]);
					assert_eq!(fetched, theirs);
					continue;
				}
			}
			assert!(matches!(pulled, Ok(Done::Pulled(_))), "{pulled:?}");
			assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Pull"))));
			assert_eq!(sandbox.snapshot(&folder), start, "{settings:?}");
		}
	}

	#[test]
	fn pull_test_only_their_side_moved_and_no_setting_is_needed_for_that() {
		for setting in [
			["config", "core.bare", "false"],
			["config", "pull.ff", "only"],
			["config", "pull.ff", "false"],
			["config", "pull.rebase", "true"],
		] {
			let sandbox = Sandbox::new();
			let (folder, elsewhere) = sandbox.with_remote("forward");
			let theirs = sandbox.pushed_from(&elsewhere, "file", "theirs\n");
			sandbox.git(&folder, &setting);
			let start = sandbox.snapshot(&folder);
			let pulled = sandbox.apply(&folder, Action::Pull(PullFrom::default()));
			assert!(matches!(pulled, Ok(Done::Pulled(_))), "{setting:?}: {pulled:?}");
			// a setting against moving forward makes a merge commit also here
			let theirs_at = match setting[1..] {
				["pull.ff", "false"] => "HEAD^2",
				_ => "HEAD",
			};
			assert_eq!(sandbox.text(&folder, &["rev-parse", theirs_at]), theirs, "{setting:?}");
			// and with nothing new nothing happens, whatever the setting
			let again = sandbox.apply(&folder, Action::Pull(PullFrom::default()));
			assert_eq!(again, Ok(Done::Quietly), "{setting:?}");
			assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Pull"))));
			assert_eq!(sandbox.snapshot(&folder), start, "{setting:?}");
		}
	}

	#[test]
	fn pull_test_ticked_rebase_of_a_chosen_branch_puts_my_commits_on_top_and_undo_takes_them_back() {
		let sandbox = Sandbox::new();
		let (folder, elsewhere) = sandbox.with_remote("rebased");
		sandbox.git(&elsewhere, &["checkout", "--quiet", "-b", "next"]);
		sandbox.commit(&elsewhere, "file", "theirs\n");
		sandbox.git(&elsewhere, &["push", "--quiet", "origin", "next"]);
		let theirs = sandbox.text(&elsewhere, &["rev-parse", "HEAD"]);
		sandbox.commit(&folder, "untouched", "mine\n");
		// the tick comes before every setting
		sandbox.git(&folder, &["config", "pull.ff", "only"]);
		sandbox.git(&folder, &["config", "branch.main.rebase", "false"]);
		let start = sandbox.snapshot(&folder);
		let from_next = PullFrom {
			place: Some(Place { remote: OsString::from("origin"), branch: OsString::from("refs/heads/next") }),
			rebases: true,
		};
		let pulled = sandbox.apply(&folder, Action::Pull(from_next));
		assert!(matches!(pulled, Ok(Done::Pulled(_))), "{pulled:?}");
		assert_eq!(sandbox.text(&folder, &["rev-parse", "HEAD^"]), theirs);
		assert_eq!(sandbox.text(&folder, &["show", "HEAD:untouched"]), "mine");
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Pull"))));
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn pull_test_words_of_git_come_also_with_long_hashes_and_an_older_way_to_talk_to_remotes() {
		let sandbox = Sandbox::new();
		let bare = sandbox.root().join("long.git");
		fs::create_dir(&bare).expect("a new folder");
		let options = ["init", "--quiet", "--bare", "--object-format=sha256"];
		sandbox.git(&bare, &[&options[..], &["--initial-branch=main"]].concat());
		let clone = |name: &str| {
			let folder = sandbox.root().join(name);
			let clone = Invocation::git(Effect::Writes, sandbox.root(), &["clone", "--quiet"]);
			let clone = clone.operand(&bare).and_then(|clone| clone.operand(&folder));
			assert!(sandbox.run(clone.expect("names")).succeeded());
			folder
		};
		let elsewhere = clone("elsewhere");
		sandbox.commit(&elsewhere, "file", "1\n");
		sandbox.git(&elsewhere, &["push", "--quiet", "origin", "main"]);
		let folder = clone("here");
		sandbox.commit(&elsewhere, "file", "theirs\n");
		sandbox.git(&elsewhere, &["push", "--quiet", "origin", "main"]);
		sandbox.commit(&folder, "mine", "mine\n");
		sandbox.git(&folder, &["config", "protocol.version", "0"]);
		let refused = sandbox.apply(&folder, Action::Pull(PullFrom::default()));
		let refusal = refused.expect_err("git refuses").to_string();
		assert!(refusal.contains("Need to specify how to reconcile divergent branches"), "{refusal}");
	}

	#[test]
	fn fetch_test_pruned_branches_come_back_with_undo_also_after_a_cleanup_and_what_moved_stays() {
		let sandbox = Sandbox::new();
		let (folder, elsewhere) = sandbox.with_remote("pruned");
		sandbox.git(&elsewhere, &["checkout", "--quiet", "-b", "gone/one"]);
		sandbox.commit(&elsewhere, "file", "only there\n");
		for branch in ["gone/one", "gone/one:gone/two", "main:stays"] {
			let push = Invocation::git(Effect::Writes, &elsewhere, &["push", "--quiet", "origin"]);
			assert!(sandbox.run(push.operand(branch).expect("a name")).succeeded());
		}
		sandbox.git(&folder, &["fetch", "--quiet"]);
		let remote_branches = || {
			let format = "--format=%(refname) %(objectname)";
			sandbox.text(&folder, &["for-each-ref", format, "refs/remotes"])
		};
		let before = remote_branches();
		let options = ["push", "--quiet", "origin", "--delete", "gone/one", "gone/two"];
		sandbox.git(&elsewhere, &options);
		sandbox.git(&elsewhere, &["checkout", "--quiet", "main"]);
		let theirs = sandbox.pushed_from(&elsewhere, "file", "newer\n");
		let start = sandbox.snapshot(&folder);
		let prune = || Action::Fetch(FetchFrom { remote: None, prunes: true });
		let fetched = sandbox.apply(&folder, prune());
		assert!(matches!(fetched, Ok(Done::Pruned(_))), "{fetched:?}");
		assert!(!remote_branches().contains("gone"), "{}", remote_branches());
		// nothing but the undo entry holds the commit by now
		sandbox.git(&folder, &["reflog", "expire", "--expire=now", "--all"]);
		sandbox.git(&folder, &["gc", "--quiet", "--prune=now"]);
		assert_eq!(sandbox.apply(&folder, Action::Undo(None)), Ok(Done::Undone(String::from("Prune"))));
		let old = sandbox.text(&folder, &["rev-parse", "main"]);
		// the main branch of the remote moved, and with it the pointer that git keeps to it
		let moved = ["main", "HEAD"].iter().fold(before, |before, name| {
			let at = |commit: &str| format!("refs/remotes/origin/{name} {commit}");
			before.replace(&at(&old), &at(&theirs))
		});
		assert_eq!(remote_branches(), moved);
		assert_eq!(sandbox.text(&folder, &["show", "origin/gone/two:file"]), "only there");
		assert_eq!(sandbox.snapshot(&folder), start);
		// without anything to clear away there is nothing to undo, also where a branch moved
		sandbox.git(&elsewhere, &["push", "--quiet", "origin", "main:gone/one"]);
		sandbox.git(&elsewhere, &["push", "--quiet", "origin", "main:gone/two"]);
		sandbox.pushed_from(&elsewhere, "file", "newest\n");
		sandbox.git(&folder, &["fetch", "--quiet", "--force", "origin", "+refs/heads/*:refs/remotes/origin/*"]);
		sandbox.pushed_from(&elsewhere, "file", "newest of all\n");
		assert_eq!(sandbox.apply(&folder, prune()), Ok(Done::Quietly));
		assert_eq!(sandbox.undoable(&folder), Ok(None));
	}

	#[test]
	fn fetch_test_chosen_remote_alone_is_fetched_and_pruned() {
		let sandbox = Sandbox::new();
		let (folder, elsewhere) = sandbox.with_remote("first of two");
		let fork = sandbox.bare("fork.git");
		let add = Invocation::git(Effect::Writes, &folder, &["remote", "add", "fork"]);
		assert!(sandbox.run(add.operand(&fork).expect("a name")).succeeded());
		sandbox.git(&folder, &["push", "--quiet", "fork", "main:old"]);
		sandbox.git(&folder, &["push", "--quiet", "origin", "main:old"]);
		sandbox.git(&fork, &["update-ref", "-d", "refs/heads/old"]);
		sandbox.git(&elsewhere, &["push", "--quiet", "origin", "--delete", "old"]);
		let theirs = sandbox.pushed_from(&elsewhere, "file", "2\n");
		let fetch = FetchFrom { remote: Some(OsString::from("fork")), prunes: true };
		let fetched = sandbox.apply(&folder, Action::Fetch(fetch));
		assert!(matches!(fetched, Ok(Done::Pruned(_))), "{fetched:?}");
		let names = ["for-each-ref", "--format=%(refname)", "refs/remotes"];
		assert_eq!(sandbox.text(&folder, &names), "refs/remotes/origin/main\nrefs/remotes/origin/old");
		assert_ne!(sandbox.text(&folder, &["rev-parse", "origin/main"]), theirs);
	}

	#[test]
	fn fetch_test_pruned_branch_that_is_the_default_of_the_remote_leaves_lists_that_can_be_read() {
		let sandbox = Sandbox::new();
		let (_, elsewhere) = sandbox.with_remote("moved default");
		sandbox.git(&elsewhere, &["push", "--quiet", "origin", "main:other"]);
		let bare = sandbox.root().join("moved default.git");
		sandbox.git(&bare, &["symbolic-ref", "HEAD", "refs/heads/other"]);
		sandbox.git(&bare, &["update-ref", "-d", "refs/heads/main"]);
		// the clone still has the pointer to the branch that is gone
		let fetch = FetchFrom { remote: None, prunes: true };
		let fetched = sandbox.apply(&elsewhere, Action::Fetch(fetch));
		assert!(matches!(fetched, Ok(Done::Pruned(_))), "{fetched:?}");
		let names = || {
			let references = smol::block_on(sandbox.open(&elsewhere).references());
			let branches = references.expect("references").remote_branches;
			let names = branches.into_iter().map(|branch| branch.name);
			names.collect::<Vec<_>>()
		};
		assert_eq!(names(), ["origin/other"]);
		let undone = sandbox.apply(&elsewhere, Action::Undo(None));
		assert!(matches!(undone, Ok(Done::Undone(_))), "{undone:?}");
		assert_eq!(names(), ["origin/main", "origin/other"]);
	}

	#[test]
	fn put_pruned_back_test_name_that_is_taken_since_is_never_overwritten_and_blocks_no_older_undo() {
		let taken: [&[&'static str]; 3] = [
			&["update-ref", "refs/remotes/origin/gone", "HEAD"],
			&["update-ref", "refs/remotes/origin/gone/inside", "HEAD"],
			&["update-ref", "-d", "refs/remotes/origin/stays"],
		];
		for change in taken {
			let sandbox = Sandbox::new();
			let (folder, elsewhere) = sandbox.with_remote("taken since");
			for branch in ["main:gone", "main:stays"] {
				let push = Invocation::git(Effect::Writes, &elsewhere, &["push", "--quiet", "origin"]);
				assert!(sandbox.run(push.operand(branch).expect("a name")).succeeded());
			}
			sandbox.git(&folder, &["fetch", "--quiet"]);
			sandbox.commit(&folder, "file", "mine\n");
			sandbox.git(&elsewhere, &["push", "--quiet", "origin", "--delete", "gone"]);
			fs::write(folder.join("file"), b"staged\n").expect("written");
			assert_eq!(sandbox.apply(&folder, Action::StageAll), Ok(Done::Quietly));
			let fetch = FetchFrom { remote: Some(OsString::from("origin")), prunes: true };
			let fetched = sandbox.apply(&folder, Action::Fetch(fetch));
			assert!(matches!(fetched, Ok(Done::Pruned(_))), "{fetched:?}");
			sandbox.git(&folder, change);
			let format = "--format=%(refname) %(objectname)";
			let names = || sandbox.text(&folder, &["for-each-ref", format, "refs/remotes"]);
			let left = names();
			assert_eq!(
				sandbox.apply(&folder, Action::Undo(None)),
				Err(GitError::UndoStale(String::from("Prune"))),
				"{change:?}"
			);
			assert_eq!(names(), left, "{change:?}");
			let older = sandbox.apply(&folder, Action::Undo(None));
			assert!(matches!(older, Ok(Done::Undone(_))), "{change:?}: {older:?}");
		}
	}

	#[test]
	fn fetch_test_branch_of_mine_that_a_setting_has_pruned_comes_back_with_undo() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("mirrored");
		// with this setting git takes every branch of mine for one of the remote
		let mirror = ["config", "remote.origin.fetch", "+refs/heads/*:refs/heads/*"];
		sandbox.git(&folder, &mirror);
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "work"]);
		sandbox.commit(&folder, "file", "nowhere else\n");
		let work = sandbox.text(&folder, &["rev-parse", "work"]);
		sandbox.git(&folder, &["checkout", "--quiet", "--detach", "main"]);
		let fetch = FetchFrom { remote: None, prunes: true };
		let fetched = sandbox.apply(&folder, Action::Fetch(fetch));
		assert!(matches!(fetched, Ok(Done::Pruned(_))), "{fetched:?}");
		let branches = ["for-each-ref", "--format=%(refname) %(objectname)", "refs/heads/work"];
		assert_eq!(sandbox.text(&folder, &branches), "");
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert!(matches!(undone, Ok(Done::Undone(_))), "{undone:?}");
		assert_eq!(sandbox.text(&folder, &branches), format!("refs/heads/work {work}"));
	}

	#[test]
	fn fetch_test_tags_and_notes_that_a_setting_has_pruned_come_back_with_undo_after_a_cleanup() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("mirrored tags");
		for kind in ["tags", "notes"] {
			let config = Invocation::git(Effect::Writes, &folder, &["config", "--add"]);
			let config = config.operand("remote.origin.fetch");
			let config = config.and_then(|config| config.operand(format!("+refs/{kind}/*:refs/{kind}/*")));
			assert!(sandbox.run(config.expect("names")).succeeded());
		}
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "work"]);
		sandbox.commit(&folder, "file", "only a plain tag holds this\n");
		sandbox.git(&folder, &["tag", "plain"]);
		for tag in ["words", "more words"] {
			sandbox.commit(&folder, "file", tag);
			let name = tag.replace(' ', "-");
			let make = Invocation::git(Effect::Writes, &folder, &["tag", "--annotate"]);
			let make = make.option("--message", tag).operand(name);
			assert!(sandbox.run(make.expect("a name")).succeeded());
		}
		// a tag can stand at something that is no commit
		sandbox.git(&folder, &["tag", "a-file", "HEAD:file"]);
		sandbox.git(&folder, &["notes", "add", "--message=a note", "main"]);
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		sandbox.git(&folder, &["branch", "--quiet", "-D", "work"]);
		let names = || {
			let format = "--format=%(refname) %(objectname) %(objecttype)";
			sandbox.text(&folder, &["for-each-ref", format, "refs/tags", "refs/notes"])
		};
		let before = names();
		assert_eq!(before.lines().count(), 5, "{before}");
		sandbox.git(&folder, &["push", "--quiet", "origin", "refs/tags/*:refs/tags/*", "refs/notes/*:refs/notes/*"]);
		let prune = || Action::Fetch(FetchFrom { remote: None, prunes: true });
		// while the remote has them all nothing goes, and nothing is left behind of what was kept for an undo
		assert_eq!(sandbox.apply(&folder, prune()), Ok(Done::Quietly));
		assert_eq!(names(), before);
		assert_eq!(sandbox.text(&folder, &["for-each-ref", "refs/gooey"]), "");
		let bare = sandbox.root().join("mirrored tags.git");
		for name in ["refs/tags/plain", "refs/tags/words", "refs/tags/more-words", "refs/tags/a-file", "refs/notes/commits"]
		{
			sandbox.git(&bare, &["update-ref", "-d", name]);
		}
		let fetched = sandbox.apply(&folder, prune());
		assert!(matches!(fetched, Ok(Done::Pruned(_))), "{fetched:?}");
		assert_eq!(names(), "");
		sandbox.git(&folder, &["reflog", "expire", "--expire=now", "--all"]);
		sandbox.git(&folder, &["gc", "--quiet", "--prune=now"]);
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert!(matches!(undone, Ok(Done::Undone(_))), "{undone:?}");
		assert_eq!(names(), before);
		assert_eq!(sandbox.text(&folder, &["show", "plain:file"]), "only a plain tag holds this");
		sandbox.git(&folder, &["fsck", "--strict", "--no-dangling"]);
	}

	#[test]
	fn fetch_test_tags_that_no_setting_lets_a_fetch_clear_away_cost_it_no_reference_each() {
		let sandbox = Sandbox::new();
		let (folder, elsewhere) = sandbox.with_remote("many tags");
		for tag in ["one", "two", "three"] {
			let make = Invocation::git(Effect::Writes, &folder, &["tag", "--annotate"]);
			let make = make.option("--message", "words").operand(tag);
			assert!(sandbox.run(make.expect("a name")).succeeded());
		}
		sandbox.git(&elsewhere, &["push", "--quiet", "origin", "main:gone"]);
		sandbox.git(&folder, &["fetch", "--quiet"]);
		sandbox.git(&elsewhere, &["push", "--quiet", "origin", "--delete", "gone"]);
		let fetch = FetchFrom { remote: None, prunes: true };
		let fetched = sandbox.apply(&folder, Action::Fetch(fetch));
		assert!(matches!(fetched, Ok(Done::Pruned(_))), "{fetched:?}");
		let kinds = ["for-each-ref", "--format=%(objecttype)", "refs/gooey"];
		assert_eq!(sandbox.text(&folder, &kinds), "commit");
	}

	#[test]
	fn fetch_test_more_branches_than_one_command_can_name_stop_no_fetch_that_prunes() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("many branches");
		let fork = sandbox.bare("fork.git");
		let add = Invocation::git(Effect::Writes, &folder, &["remote", "add", "fork"]);
		assert!(sandbox.run(add.operand(&fork).expect("a name")).succeeded());
		let commits = (0..20_000).flat_map(|number| {
			let made = format!("committer a <a@localhost> {number} +0000\ndata 0\n\n");
			format!("commit refs/heads/many\n{made}").into_bytes()
		});
		let import = Invocation::git(Effect::Writes, &folder, &["fast-import", "--quiet"]);
		assert!(sandbox.run(import.input(commits.collect())).succeeded());
		// a file for each of them would take longer than the rest of the test
		sandbox.git(&folder, &["pack-refs", "--all"]);
		let packed = folder.join(".git/packed-refs");
		// git puts them in order by itself where the file does not say that they are
		let names = fs::read_to_string(&packed).expect("read");
		let mut names = names.replace(" sorted", "");
		let many = sandbox.text(&folder, &["rev-list", "many"]);
		names
			.extend(many.lines().enumerate().map(|(number, commit)| format!("{commit} refs/remotes/origin/many/{number}\n")));
		fs::write(&packed, names).expect("written");
		sandbox.git(&folder, &["checkout", "--quiet", "--detach"]);
		sandbox.commit(&folder, "file", "nowhere else\n");
		sandbox.git(&folder, &["update-ref", "refs/remotes/fork/gone", "HEAD"]);
		let gone = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		let fetch = FetchFrom { remote: Some(OsString::from("fork")), prunes: true };
		let fetched = sandbox.apply(&folder, Action::Fetch(fetch));
		assert!(matches!(fetched, Ok(Done::Pruned(_))), "{fetched:?}");
		sandbox.git(&folder, &["reflog", "expire", "--expire=now", "--all"]);
		sandbox.git(&folder, &["gc", "--quiet", "--prune=now"]);
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert!(matches!(undone, Ok(Done::Undone(_))), "{undone:?}");
		assert_eq!(sandbox.text(&folder, &["rev-parse", "refs/remotes/fork/gone"]), gone);
	}

	#[test]
	fn place_to_push_test_is_the_followed_branch_and_nothing_goes_along_that_was_not_asked_for() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("by itself");
		let place = smol::block_on(sandbox.open(&folder).place_to_push());
		assert_eq!(place, Ok(PushTo::main()));
	}

	#[test]
	fn pull_test_setting_that_keeps_merges_does_not_lose_what_i_wrote_into_a_merge() {
		for setting in ["pull.rebase", "branch.main.rebase"] {
			let sandbox = Sandbox::new();
			let (folder, elsewhere) = sandbox.with_remote("keeps merges");
			sandbox.git(&folder, &["config", setting, "merges"]);
			sandbox.git(&folder, &["checkout", "--quiet", "-b", "side"]);
			sandbox.commit(&folder, "side", "1\n");
			sandbox.git(&folder, &["checkout", "--quiet", "main"]);
			sandbox.commit(&folder, "mine", "1\n");
			sandbox.git(&folder, &["merge", "--quiet", "--no-edit", "side"]);
			sandbox.pushed_from(&elsewhere, "file", "theirs\n");
			let pulled = sandbox.apply(&folder, Action::Pull(PullFrom::default()));
			assert!(matches!(pulled, Ok(Done::Pulled(_))), "{pulled:?}");
			// git's own pull makes the merge anew on top of theirs
			let merges = ["rev-list", "--count", "--merges", "origin/main..HEAD"];
			assert_eq!(sandbox.text(&folder, &merges), "1", "{setting}");
		}
	}

	#[test]
	fn pull_test_ticked_rebase_does_not_bring_back_what_the_remote_took_back() {
		let sandbox = Sandbox::new();
		let (folder, elsewhere) = sandbox.with_remote("taken back");
		sandbox.pushed_from(&elsewhere, "secret", "password\n");
		sandbox.git(&folder, &["pull", "--quiet"]);
		sandbox.commit(&folder, "mine", "mine\n");
		// somebody takes that commit off the remote again
		sandbox.git(&elsewhere, &["reset", "--quiet", "--hard", "HEAD^"]);
		sandbox.commit(&elsewhere, "file", "instead\n");
		sandbox.git(&elsewhere, &["push", "--quiet", "--force"]);
		let rebase = PullFrom { place: None, rebases: true };
		let pulled = sandbox.apply(&folder, Action::Pull(rebase));
		assert!(matches!(pulled, Ok(Done::Pulled(_))), "{pulled:?}");
		// git's own pull knows from its reflog that the commit was never mine
		assert_eq!(sandbox.text(&folder, &["ls-tree", "--name-only", "HEAD"]), "file\nmine\nuntouched");
	}

	#[test]
	fn put_pruned_back_test_branch_whose_name_became_a_folder_keeps_no_other_one_away() {
		let sandbox = Sandbox::new();
		let (folder, elsewhere) = sandbox.with_remote("name to folder");
		sandbox.git(&elsewhere, &["push", "--quiet", "origin", "main:topic", "main:old"]);
		sandbox.git(&folder, &["fetch", "--quiet"]);
		sandbox.git(&elsewhere, &["push", "--quiet", "origin", "--delete", "topic", "old"]);
		sandbox.git(&elsewhere, &["push", "--quiet", "origin", "main:topic/one"]);
		let fetch = FetchFrom { remote: None, prunes: true };
		let fetched = sandbox.apply(&folder, Action::Fetch(fetch));
		let Ok(Done::Pruned(entry)) = fetched else {
			panic!("{fetched:?}");
		};
		// the button beside the report, with nothing done in between
		let undone = sandbox.apply(&folder, Action::Undo(Some(entry)));
		let names = ["for-each-ref", "--format=%(refname)", "refs/remotes"];
		let left = sandbox.text(&folder, &names);
		assert!(left.contains("origin/old"), "{undone:?}: {left}");
	}

	#[test]
	fn put_pruned_back_test_accent_of_two_signs_comes_back_as_it_was() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("accent pruned");
		sandbox.git(&folder, &["remote", "set-head", "origin", "main"]);
		sandbox.git(&folder, &["update-ref", "refs/remotes/origin/a", "HEAD"]);
		// a clone of a server that is no mac has the name in the one list of git
		sandbox.git(&folder, &["pack-refs", "--all"]);
		let packed = folder.join(".git/packed-refs");
		let names = fs::read_to_string(&packed).expect("readable");
		fs::write(&packed, names.replace("origin/a\n", "origin/cafe\u{301}\n")).expect("written");
		// git writes this into every new repository on a mac
		sandbox.git(&folder, &["config", "core.precomposeUnicode", "true"]);
		let names = || {
			let names = ["for-each-ref", "--format=%(refname)", "refs/remotes"];
			sandbox.text(&folder, &names)
		};
		let start = names();
		assert!(start.contains("origin/cafe\u{301}"), "{start}");
		let fetch = FetchFrom { remote: None, prunes: true };
		let fetched = sandbox.apply(&folder, Action::Fetch(fetch));
		assert!(matches!(fetched, Ok(Done::Pruned(_))), "{fetched:?}");
		assert_eq!(names(), "refs/remotes/origin/HEAD\nrefs/remotes/origin/main");
		let undone = sandbox.apply(&folder, Action::Undo(None));
		assert_eq!(undone, Ok(Done::Undone(String::from("Prune"))));
		assert_eq!(names(), start);
	}

	#[test]
	fn put_pruned_back_test_undo_is_not_called_done_while_the_stash_is_gone() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("everything");
		// what a clone with --mirror sets
		sandbox.git(&folder, &["config", "remote.origin.fetch", "+refs/*:refs/*"]);
		sandbox.git(&folder, &["checkout", "--quiet", "--detach"]);
		fs::write(folder.join("file"), "stashed\n").expect("written");
		sandbox.git(&folder, &["stash", "push", "--quiet"]);
		let stash = sandbox.text(&folder, &["rev-parse", "refs/stash"]);
		let fetch = FetchFrom { remote: None, prunes: true };
		let fetched = sandbox.apply(&folder, Action::Fetch(fetch));
		assert!(matches!(fetched, Ok(Done::Pruned(_))), "{fetched:?}");
		let undone = sandbox.apply(&folder, Action::Undo(None));
		let Err(GitError::UndoneInPart { left_out, .. }) = undone else {
			panic!("{undone:?}");
		};
		assert!(left_out.contains(&(b"refs/stash".to_vec(), stash)));
	}

	#[test]
	fn pull_test_rebase_leaves_the_commits_and_files_that_git_itself_leaves() {
		let place = Place { remote: OsString::from("origin"), branch: OsString::from("refs/heads/main") };
		// whether the remote got something instead, whether the place is chosen, and what it was pulled with
		for (instead, place, setting) in [
			(true, Some(place.clone()), "true"),
			(false, None, "true"),
			(true, Some(place.clone()), "merges"),
			(false, Some(place), "merges"),
			(true, None, "merges"),
		] {
			let sandbox = Sandbox::new();
			let (folder, elsewhere) = sandbox.with_remote("as git");
			sandbox.pushed_from(&elsewhere, "secret", "password\n");
			sandbox.git(&folder, &["pull", "--quiet"]);
			sandbox.git(&folder, &["checkout", "--quiet", "-b", "side"]);
			sandbox.commit(&folder, "side", "1\n");
			sandbox.git(&folder, &["checkout", "--quiet", "main"]);
			sandbox.commit(&folder, "mine", "1\n");
			sandbox.git(&folder, &["merge", "--quiet", "--no-edit", "side"]);
			sandbox.git(&elsewhere, &["reset", "--quiet", "--hard", "HEAD^"]);
			if instead {
				sandbox.commit(&elsewhere, "file", "instead\n");
			}
			sandbox.git(&elsewhere, &["push", "--quiet", "--force"]);
			sandbox.git(&folder, &["config", "pull.rebase", setting]);
			sandbox.git(sandbox.root(), &["init", "--quiet", "plain"]);
			let plain = sandbox.root().join("plain");
			let copied = Command::new("cp").arg("-R").arg(folder.join(".")).arg(&plain).status();
			assert!(copied.is_ok_and(|copied| copied.success()));
			let start = sandbox.snapshot(&folder);
			let pull = PullFrom { place, rebases: setting == "true" };
			let pulled = sandbox.apply(&folder, Action::Pull(pull));
			assert!(matches!(pulled, Ok(Done::Pulled(_))), "{pulled:?}");
			sandbox.git(&plain, &["pull", "--quiet"]);
			let made = |folder: &Path| {
				(sandbox.text(folder, &["log", "--topo-order", "--format=%T %s"]), sandbox.text(folder, &["status", "--short"]))
			};
			assert_eq!(made(&folder), made(&plain), "{setting}, {instead}");
			assert!(!folder.join("secret").exists(), "{setting}, {instead}");
			let undone = sandbox.apply(&folder, Action::Undo(None));
			assert_eq!(undone, Ok(Done::Undone(String::from("Pull"))));
			assert_eq!(sandbox.snapshot(&folder), start, "{setting}, {instead}");
		}
	}

	#[test]
	fn pull_test_merges_that_are_built_on_the_remote_branch_already_stay_as_they_are() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("only mine");
		sandbox.git(&folder, &["config", "pull.rebase", "merges"]);
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "side"]);
		sandbox.commit(&folder, "side", "1\n");
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		sandbox.commit(&folder, "mine", "1\n");
		sandbox.git(&folder, &["merge", "--quiet", "--no-edit", "side"]);
		let start = sandbox.snapshot(&folder);
		let pulled = sandbox.apply(&folder, Action::Pull(PullFrom::default()));
		assert_eq!(pulled, Ok(Done::Quietly));
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn put_pruned_back_test_what_stays_away_is_named_with_what_it_was_and_nothing_else_is() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("named");
		let config = ["config", "remote.origin.fetch", "+refs/*:refs/*"];
		sandbox.git(&folder, &config);
		sandbox.git(&folder, &["checkout", "--quiet", "--detach"]);
		fs::write(folder.join("file"), "stashed\n").expect("written");
		sandbox.git(&folder, &["stash", "push", "--quiet"]);
		sandbox.git(&folder, &["update-ref", "refs/own/kind", "HEAD"]);
		let stash = sandbox.text(&folder, &["rev-parse", "refs/stash"]);
		let names = ["for-each-ref", "--format=%(refname) %(objectname)", "refs/heads", "refs/remotes", "refs/own"];
		let before = sandbox.text(&folder, &names);
		let fetch = FetchFrom { remote: None, prunes: true };
		let fetched = sandbox.apply(&folder, Action::Fetch(fetch));
		assert!(matches!(fetched, Ok(Done::Pruned(_))), "{fetched:?}");
		assert_ne!(sandbox.text(&folder, &names), before);
		let undone = sandbox.apply(&folder, Action::Undo(None));
		let expected =
			GitError::UndoneInPart { title: String::from("Prune"), left_out: vec![(b"refs/stash".to_vec(), stash.clone())] };
		assert_eq!(
			expected.to_string(),
			format!("\u{201c}Prune\u{201d} was only partly undone. These didn't come back: refs/stash ({stash})")
		);
		assert_eq!(undone, Err(expected));
		assert_eq!(sandbox.text(&folder, &names), before);
	}

	#[test]
	fn address_test_shows_no_password_and_takes_no_branch_of_mine_for_a_remote() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("one", &[("file", b"1\n")]);
		let address = || smol::block_on(sandbox.open(&folder).address());
		assert_eq!(address(), None);
		sandbox.git(&folder, &["config", "remote.up.url", "https://me:s3cret@host.invalid/a.git"]);
		assert_eq!(address().as_deref(), Some("https://me:[removed]@host.invalid/a.git"));
		sandbox.git(&folder, &["config", "branch.main.remote", "."]);
		assert_eq!(address(), None);
	}

	#[test]
	fn address_test_repository_with_remotes_is_never_said_to_have_none() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("one", &[("file", b"1\n")]);
		sandbox.set(&folder, "remote.github.url", "https://host.invalid/a.git");
		sandbox.set(&folder, "remote.tangled.url", "https://other.invalid/a");
		let address = smol::block_on(sandbox.open(&folder).address());
		assert_eq!(address.as_deref(), Some("github, tangled"));
	}
}
