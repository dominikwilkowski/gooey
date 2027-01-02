use {
	super::{Branch, Field, Place, References, RemoteBranch, Tag, Upstream},
	std::ffi::OsString,
};

impl References {
	pub(super) const OPTIONS: [&'static str; 5] = [
		"for-each-ref",
		"--format=%(refname)%00%(objectname)%00%(upstream)%00%(upstream:track,nobracket)%00%(HEAD)%00%(symref)%00%(*objectname)%00%(upstream:remotename)%00%(upstream:remoteref)",
		"refs/heads",
		"refs/remotes",
		"refs/tags",
	];

	/// what stands behind the host in the address of a remote on github.com, where the address stands behind
	/// a tab, and nothing for a remote elsewhere
	fn github_path(remote: &[u8]) -> Option<&[u8]> {
		let (_, address) = Field::split_once(remote, b"\t")?;
		// without a scheme the host ends at a colon, and what has none is a folder
		let (host, path) = match Field::split_once(address, b"://") {
			Some((_, address)) => Field::split_once(address, b"/").unwrap_or((address, b"")),
			None => Field::split_once(address, b":")?,
		};
		let host = host.rsplit(|byte| *byte == b'@').next()?;
		let host = host.split(|byte| *byte == b':').next()?;
		// the second one is where github takes ssh behind a firewall
		let is = |known: &[u8]| host.eq_ignore_ascii_case(known);
		(is(b"github.com") || is(b"ssh.github.com")).then_some(path)
	}

	/// the owner and the name of the first of the remotes that is a repository on github.com
	/// only letters that github has in such names, because they become a part of an address
	pub(super) fn github_name(remotes: &[u8]) -> Option<String> {
		let mut remotes = remotes.split(|byte| *byte == b'\n');
		remotes.find_map(|remote| {
			let path = str::from_utf8(Self::github_path(remote)?).ok()?;
			// git says behind the address what it is for, and behind that the filter of a partial clone
			let (path, _) = path.rsplit_once(" (")?;
			let path = path.trim_matches('/');
			let (owner, name) = path.strip_suffix(".git").unwrap_or(path).split_once('/')?;
			let is_name = |name: &str| {
				let mut signs = name.bytes();
				// two dots would lead to another address
				!matches!(name, "" | "." | "..") && signs.all(|sign| sign.is_ascii_alphanumeric() || b"-_.".contains(&sign))
			};
			(is_name(owner) && is_name(name)).then(|| format!("{owner}/{name}"))
		})
	}

	pub(super) fn parse(output: &[u8]) -> Option<Self> {
		let mut references = Self::default();
		// a name can't hold a line feed, so every line is one reference
		for line in output.split(|byte| *byte == b'\n').filter(|line| !line.is_empty()) {
			let fields = line.split(|byte| *byte == 0).collect::<Vec<_>>();
			let [name, object, upstream, track, head, symbolic, leads_to, remote, there] = fields[..] else {
				return None;
			};
			// a symbolic reference such as the head of a remote only points at another entry of this list
			if !symbolic.is_empty() {
				let default = symbolic.strip_prefix(b"refs/remotes/");
				let default = default.filter(|_| name.starts_with(b"refs/remotes/") && name.ends_with(b"/HEAD"));
				references.defaults.extend(default.and_then(Field::name));
				continue;
			}
			let object = Field::hash(object)?;
			if let Some(name) = name.strip_prefix(b"refs/heads/") {
				let upstream = match upstream {
					b"" => None,
					upstream => Some(Upstream { name: Self::upstream_name(upstream)?, ahead_behind: Self::track(track)? }),
				};
				references.branches.push(Branch {
					name: Field::name(name)?,
					commit: object,
					upstream,
					follows: match (remote, there) {
						// a dot is this very repository
						(b"" | b".", _) | (_, b"") => None,
						(remote, there) => Some(Place { remote: Field::name(remote)?, branch: Field::name(there)? }),
					},
					is_head: head == b"*",
					immutable: None,
					also_at: None,
					behind: 0,
					is_below: false,
				});
			} else if let Some(name) = name.strip_prefix(b"refs/remotes/") {
				let name = Field::name(name)?;
				references.remote_branches.push(RemoteBranch { name, commit: object, immutable: None, is_tracked: false });
			} else {
				let name = Field::name(name.strip_prefix(b"refs/tags/")?)?;
				// only a tag with words of its own leads on to something else
				let commit = match leads_to {
					b"" => object.clone(),
					leads_to => Field::hash(leads_to)?,
				};
				references.tags.push(Tag { name, object, commit, immutable: None, remotes: Vec::new() });
			}
		}
		Some(references)
	}

	/// `ahead 2, behind 1` with either part optional, or `gone` when the upstream no longer exists
	fn track(track: &[u8]) -> Option<Option<(usize, usize)>> {
		if track == b"gone" {
			return Some(None);
		}
		let (mut ahead, mut behind) = (0, 0);
		for part in track.split(|byte| *byte == b',').map(<[u8]>::trim_ascii).filter(|part| !part.is_empty()) {
			if let Some(count) = part.strip_prefix(b"ahead ") {
				ahead = Field::number(count)?;
			} else {
				behind = Field::number(part.strip_prefix(b"behind ")?)?;
			}
		}
		Some(Some((ahead, behind)))
	}

	/// the name of an upstream as the lists show it: a remote branch with its remote in front, a local branch plainly
	/// git's own short form is not used, because it changes when a local branch has the same name as a remote one
	fn upstream_name(reference: &[u8]) -> Option<OsString> {
		let name = reference.strip_prefix(b"refs/remotes/").or_else(|| reference.strip_prefix(b"refs/heads/"));
		Field::name(name.unwrap_or(reference))
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{Branch, References, RemoteBranch},
		crate::{
			command::{Effect, Invocation},
			git::Upstream,
			sandbox::{Random, Sandbox},
		},
		std::{
			ffi::{OsStr, OsString},
			fs,
			os::unix::ffi::OsStrExt,
			path::Path,
		},
	};

	impl Sandbox {
		fn references(&self, folder: &Path) -> References {
			smol::block_on(self.open(folder).references()).expect("the references are readable")
		}
	}

	#[test]
	fn parse_test_repository_without_any_reference() {
		let sandbox = Sandbox::new();
		let repository = sandbox.repository("empty");
		assert_eq!(sandbox.references(&repository), References::default());
	}

	#[test]
	fn parse_test_branches_tags_and_the_checked_out_branch() {
		let sandbox = Sandbox::new();
		let repository = sandbox.repository("local");
		sandbox.commit(&repository, "file", "one");
		for branch in ["feature/deep/name", "ünï-cödé", "main2"] {
			sandbox.git(&repository, &["branch", "--", branch]);
		}
		sandbox.git(&repository, &["tag", "lightweight"]);
		sandbox.git(&repository, &["tag", "--annotate", "--message=annotated", "v1.0"]);
		sandbox.git(&repository, &["switch", "--quiet", "ünï-cödé"]);
		let commit = sandbox.text(&repository, &["rev-parse", "HEAD"]);
		let references = sandbox.references(&repository);
		let branches = references.branches.iter().map(|branch| (branch.name.to_str(), branch.is_head)).collect::<Vec<_>>();
		assert_eq!(
			branches,
			[(Some("feature/deep/name"), false), (Some("main"), false), (Some("main2"), false), (Some("ünï-cödé"), true)]
		);
		assert!(references.branches.iter().all(|branch| branch.commit == commit && branch.upstream.is_none()));
		let tags = references
			.tags
			.iter()
			.map(|tag| (tag.name.to_str(), tag.object == commit, tag.commit == commit))
			.collect::<Vec<_>>();
		// the tag with words of its own is an object of its own, and both lead to the commit
		assert_eq!(tags, [(Some("lightweight"), true, true), (Some("v1.0"), false, true)]);
		assert_eq!(references.remote_branches, []);
	}

	#[test]
	fn parse_test_detached_head_marks_no_branch() {
		let sandbox = Sandbox::new();
		let repository = sandbox.repository("detached");
		sandbox.commit(&repository, "file", "one");
		sandbox.git(&repository, &["checkout", "--quiet", "--detach"]);
		assert!(sandbox.references(&repository).branches.iter().all(|branch| !branch.is_head));
	}

	#[test]
	fn parse_test_tracking_ahead_behind_gone_and_the_remote_head() {
		let sandbox = Sandbox::new();
		let remote = sandbox.repository("remote");
		sandbox.commit(&remote, "file", "one");
		sandbox.commit(&remote, "file", "two");
		sandbox.git(&remote, &["branch", "gone-soon"]);
		sandbox.git(sandbox.root(), &["clone", "--quiet", "remote", "clone"]);
		let clone = sandbox.root().join("clone");
		sandbox.git(&clone, &["switch", "--quiet", "--create", "behind", "--track", "origin/main"]);
		sandbox.git(&clone, &["reset", "--quiet", "--hard", "HEAD~1"]);
		sandbox.git(&clone, &["switch", "--quiet", "--create", "diverged", "--track", "origin/main"]);
		sandbox.git(&clone, &["reset", "--quiet", "--hard", "HEAD~1"]);
		sandbox.commit(&clone, "other", "three");
		sandbox.commit(&clone, "other", "four");
		sandbox.git(&clone, &["switch", "--quiet", "--create", "gone", "--track", "origin/gone-soon"]);
		sandbox.git(&clone, &["update-ref", "-d", "refs/remotes/origin/gone-soon"]);
		sandbox.git(&clone, &["switch", "--quiet", "--create", "local-upstream", "--track", "main"]);
		let references = sandbox.references(&clone);
		let tracking = references
			.branches
			.iter()
			.map(|branch| (branch.name.to_str().expect("text"), branch.upstream.clone()))
			.collect::<Vec<_>>();
		let upstream = |name: &str, ahead_behind| Some(Upstream { name: OsString::from(name), ahead_behind });
		assert_eq!(
			tracking,
			[
				("behind", upstream("origin/main", Some((0, 1)))),
				("diverged", upstream("origin/main", Some((2, 1)))),
				("gone", upstream("origin/gone-soon", None)),
				("local-upstream", upstream("main", Some((0, 0)))),
				("main", upstream("origin/main", Some((0, 0)))),
			]
		);
		let remote_names = references.remote_branches.iter().map(|branch| branch.name.to_str()).collect::<Vec<_>>();
		assert_eq!(remote_names, [Some("origin/main")], "the symbolic origin/HEAD is not a branch");
	}

	#[test]
	fn parse_test_counts_of_every_branch_whatever_is_checked_out_and_in_whichever_working_tree() {
		let sandbox = Sandbox::new();
		fs::write(sandbox.root().join("home/.gitconfig"), "[init]\n\tdefaultObjectFormat = sha256\n").expect("written");
		let (folder, elsewhere) = sandbox.with_remote("counted");
		// a branch with an odd name that follows the remote's main branch, checked out in a second working tree
		let odd = "+\u{fc}n\u{ef}/c\u{f6}d\u{e9}";
		let linked = sandbox.root().join("linked tree");
		let add = Invocation::git(Effect::Writes, &folder, &["worktree", "add", "--quiet", "--track"]);
		let add = add.option("-b", odd).operand(&linked).and_then(|add| add.operand("origin/main"));
		assert!(sandbox.run(add.expect("names")).succeeded());
		sandbox.commit(&linked, "mine", "one ahead\n");
		sandbox.pushed_from(&elsewhere, "file", "theirs\n");
		sandbox.pushed_from(&elsewhere, "file", "theirs again\n");
		sandbox.git(&folder, &["fetch", "--quiet"]);
		// a branch that follows nothing, and no branch checked out in the first working tree
		sandbox.git(&folder, &["branch", "--no-track", "plain"]);
		sandbox.git(&folder, &["checkout", "--quiet", "--detach"]);
		let upstream =
			|ahead_behind| Some(Upstream { name: OsString::from("origin/main"), ahead_behind: Some(ahead_behind) });
		let expected = [
			(OsString::from(odd), upstream((1, 2))),
			(OsString::from("main"), upstream((0, 2))),
			(OsString::from("plain"), None),
		];
		for tree in [&folder, &linked] {
			let counted = sandbox.references(tree).branches.into_iter();
			assert_eq!(counted.map(|branch| (branch.name, branch.upstream)).collect::<Vec<_>>(), expected, "{tree:?}");
		}
	}

	#[test]
	fn parse_test_sha256_repository() {
		let sandbox = Sandbox::new();
		let repository = sandbox.root().join("sha256");
		fs::create_dir(&repository).expect("folder");
		sandbox.git(&repository, &["init", "--quiet", "--initial-branch=main", "--object-format=sha256"]);
		sandbox.commit(&repository, "file", "content");
		let expected = Branch {
			name: OsString::from("main"),
			commit: sandbox.text(&repository, &["rev-parse", "HEAD"]),
			upstream: None,
			follows: None,
			is_head: true,
			immutable: None,
			also_at: None,
			behind: 0,
			is_below: false,
		};
		assert_eq!(expected.commit.len(), 64);
		assert_eq!(sandbox.references(&repository).branches, [expected]);
	}

	#[test]
	fn parse_test_malformed_output_is_refused() {
		for output in [
			// two parts short, which is the shape of the list before a branch said where it is on its remote
			"refs/heads/main\0abc123\0\0\0*\0\0\n",
			// one part short
			"refs/heads/main\0abc123\0\0\0*\0\0\0\n",
			"refs/heads/main\0abc123\0\0\0*\0\0\0extra\0\0\n",
			"refs/heads/main\0nothex\0\0\0*\0\0\0\0\n",
			"refs/heads/main\0\0\0\0*\0\0\0\0\n",
			"refs/heads/\0abc123\0\0\0*\0\0\0\0\n",
			"refs/notes/commits\0abc123\0\0\0 \0\0\0\0\n",
			"refs/heads/main\0abc123\0refs/remotes/origin/main\0ahead x\0*\0\0\0\0\n",
			"refs/heads/main\0abc123\0refs/remotes/origin/main\0sideways 3\0*\0\0\0\0\n",
			"refs/heads/main\0abc123\0refs/remotes/origin/main\0ahead 99999999999999999999999999\0*\0\0\0\0\n",
			// a tag that leads to something which is no hash
			"refs/tags/v1\0abc123\0\0\0 \0\0nothex\0\0\n",
		] {
			assert_eq!(References::parse(output.as_bytes()), None, "{output:?}");
		}
		let remote = References::parse(b"refs/remotes/origin/x\0abc123\0\0\0 \0\0\0\0\n").expect("a valid line");
		assert_eq!(
			remote.remote_branches,
			[RemoteBranch {
				name: OsString::from("origin/x"),
				commit: String::from("abc123"),
				immutable: None,
				is_tracked: false
			}]
		);
	}

	#[test]
	fn parse_test_random_and_cut_off_output_never_panics() {
		let real = b"refs/heads/main\0abc123\0refs/remotes/origin/main\0ahead 1, behind 2\0*\0\0\0origin\0refs/heads/main\nrefs/remotes/origin/HEAD\0abc123\0\0\0 \0refs/remotes/origin/main\0\0\0\nrefs/tags/v1\0def456\0\0\0 \0\0abc123\0\0\n";
		assert!(References::parse(real).is_some());
		for length in 0..real.len() {
			References::parse(&real[..length]);
		}
		let mut random = Random(23);
		for _ in 0..5000 {
			let mut damaged = real.to_vec();
			for _ in 0..=random.next() % 4 {
				let position = random.next() as usize % damaged.len();
				damaged[position] = random.next() as u8;
			}
			References::parse(&damaged);
			let length = random.next() as usize % 120;
			References::parse(&random.bytes(b"refs/heads/tags/remotes/\0\0\n*abc123 ahead behind gone,", length));
		}
	}

	#[test]
	fn parse_test_upstream_keeps_its_name_when_a_local_branch_is_called_the_same() {
		let sandbox = Sandbox::new();
		let remote = sandbox.repository("remote");
		sandbox.commit(&remote, "file", "one");
		sandbox.git(sandbox.root(), &["clone", "--quiet", "remote", "clone"]);
		let clone = sandbox.root().join("clone");
		sandbox.git(&clone, &["branch", "--no-track", "origin/main"]);
		let references = sandbox.references(&clone);
		let main = references
			.branches
			.iter()
			.find(|branch| branch.name == "main")
			.and_then(|branch| branch.upstream.as_ref())
			.map(|upstream| &upstream.name);
		let remote = references.remote_branches.iter().map(|branch| &branch.name);
		assert_eq!(
			main.into_iter().collect::<Vec<_>>(),
			remote.collect::<Vec<_>>(),
			"main follows the one remote branch, so both must have the same name"
		);
	}

	#[test]
	fn branch_test_my_own_comes_before_one_of_a_remote_and_a_tag_or_a_commit_is_none() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("named");
		sandbox.git(&folder, &["tag", "v1"]);
		let named = |name: &str| sandbox.references(&folder).branch(name);
		assert_eq!(named("main"), Some(OsString::from("refs/heads/main")));
		assert_eq!(named("origin/main"), Some(OsString::from("refs/remotes/origin/main")));
		let commit = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		for other in ["v1", "origin", "", "refs/heads/main", "HEAD", &commit] {
			assert_eq!(named(other), None, "{other}");
		}
		sandbox.git(&folder, &["branch", "--no-track", "origin/main"]);
		assert_eq!(named("origin/main"), Some(OsString::from("refs/heads/origin/main")));
	}

	#[test]
	fn shown_test_every_branch_is_found_again_by_what_the_lists_show_whatever_its_name_is() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("shown");
		sandbox.git(&folder, &["branch", "--no-track", "origin/main"]);
		let commit = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		let mut packed = Vec::new();
		// this disk takes no file with such a name
		for name in [&b"heads/caf\xe9"[..], b"remotes/origin/caf\xe9"] {
			packed.extend([commit.as_bytes(), b" refs/", name, b"\n"].concat());
		}
		fs::write(folder.join(".git/packed-refs"), packed).expect("written");
		let references = sandbox.references(&folder);
		for (full, shown) in [
			(&b"refs/heads/main"[..], "main"),
			(b"refs/heads/origin/main", "origin/main"),
			(b"refs/remotes/origin/main", "remotes/origin/main"),
			(b"refs/heads/caf\xe9", "caf\u{fffd}"),
			(b"refs/remotes/origin/caf\xe9", "origin/caf\u{fffd}"),
		] {
			let full = OsStr::from_bytes(full);
			assert_eq!(references.shown(full).as_deref(), Some(shown));
			assert_eq!(references.branch(shown).as_deref(), Some(full), "{shown}");
		}
		assert_eq!(references.shown(OsStr::new("refs/tags/v1")), None);
	}

	#[test]
	fn branch_test_two_that_look_alike_are_never_taken_for_one_another() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("alike");
		let kinds = ["heads/", "remotes/origin/", "tags/"];
		sandbox.look_alikes(&folder, &kinds.map(|kind| (kind, "")));
		let references = sandbox.references(&folder);
		let (twin, only) = ("caf\u{fffd}", "th\u{fffd}");
		let on_origin = |name: &str| format!("origin/{name}");
		assert_eq!(references.mine(twin), None);
		assert_eq!(references.tag(twin), None);
		for twin in [String::from(twin), on_origin(twin)] {
			assert_eq!(references.branch(&twin), None);
			assert_eq!(references.revision(&twin), None);
		}
		assert_eq!(references.place(&on_origin(twin)), None);
		let is = |bytes: &'static [u8]| Some(OsStr::from_bytes(bytes));
		assert_eq!(references.mine(only), is(b"th\xe9"));
		assert_eq!(references.tag(only), is(b"th\xe9"));
		assert_eq!(references.branch(&on_origin(only)).as_deref(), is(b"refs/remotes/origin/th\xe9"));
		let place = references.place(&on_origin(only)).expect("a place");
		assert_eq!(place.branch, OsStr::from_bytes(b"refs/heads/th\xe9"));
		// a word that no branch has is a tag or a commit, and only git can say which
		assert_eq!(references.revision("v1"), Some(OsString::from("v1")));
	}

	#[test]
	fn follows_test_branch_of_mine_counts_and_one_that_is_gone_is_not_replaced_by_its_namesake() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("follows");
		let follows = || sandbox.references(&folder).follows();
		assert_eq!(follows(), Some(OsString::from("refs/remotes/origin/main")));
		sandbox.git(&folder, &["branch", "--no-track", "origin/main"]);
		assert_eq!(follows(), Some(OsString::from("refs/remotes/origin/main")));
		sandbox.git(&folder, &["update-ref", "-d", "refs/remotes/origin/main"]);
		assert_eq!(follows(), None);
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "topic", "--track", "main"]);
		assert_eq!(follows(), Some(OsString::from("refs/heads/main")));
		sandbox.git(&folder, &["branch", "--unset-upstream"]);
		assert_eq!(follows(), None);
	}

	#[test]
	fn github_path_test_only_the_host_of_an_address_decides_and_no_name_or_folder() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("addresses");
		assert_eq!(sandbox.references(&folder).github_name, None);
		// the name of the remote is no address
		let add = Invocation::git(Effect::Writes, &folder, &["remote", "add"]);
		let add = add.operand("github.com/a").expect("a name").value("x");
		assert!(sandbox.run(add).succeeded());
		for (address, expected) in [
			("https://github.com/owner/repo.git", true),
			("https://me:to:ken@GitHub.com:443/owner/repo", true),
			("git@github.com:owner/repo.git", true),
			("github.com:owner/repo.git", true),
			("ssh://git@github.com:22/owner/repo", true),
			("ssh://git@ssh.github.com:443/owner/repo", true),
			("mine:owner/repo", true),
			("https://github.com.example.org/owner/repo", false),
			("https://notgithub.com/owner/repo", false),
			("https://example.org/github.com/owner", false),
			("https://github.com@example.org/owner/repo", false),
			("git@example.org:github.com/repo", false),
			("/folder/github.com/repo", false),
			("../github.com/repo", false),
			("github.com/repo", false),
		] {
			let set = Invocation::git(Effect::Writes, &folder, &["config"])
				.operand("remote.second.url")
				.expect("a name")
				.value(address);
			assert!(sandbox.run(set).succeeded(), "{address}");
			// a short word of mine for the address stands for the address
			sandbox.git(&folder, &["config", "url.https://github.com/.insteadOf", "mine:"]);
			let is_there = sandbox.references(&folder).github_name.is_some();
			assert_eq!(is_there, expected, "{address}");
		}
	}

	#[test]
	fn github_name_test_only_an_owner_and_a_name_that_github_could_have_are_taken_from_an_address() {
		let named = |addresses: &[&str]| {
			let remotes = addresses.iter().enumerate();
			let remotes = remotes.map(|(number, address)| format!("r{number}\t{address} (fetch)\n"));
			References::github_name(remotes.collect::<String>().as_bytes())
		};
		for (address, expected) in [
			("https://github.com/owner/repo.git", Some("owner/repo")),
			("https://me:to:ken@GitHub.com:443/Owner/Re.po/", Some("Owner/Re.po")),
			("git@github.com:owner/.dotfiles.git", Some("owner/.dotfiles")),
			("github.com:a-b/c_d", Some("a-b/c_d")),
			("ssh://git@ssh.github.com:443/owner/repo", Some("owner/repo")),
			("https://example.org/owner/repo", None),
			("https://example.org/github.com/owner/repo", None),
			("https://github.com", None),
			("https://github.com/", None),
			("https://github.com/owner", None),
			("https://github.com/owner/.git", None),
			("https://github.com/owner/repo/more", None),
			("https://github.com/owner/..", None),
			("https://github.com/../repo", None),
			("https://github.com/ow ner/repo", None),
			("https://github.com/owner/re?po", None),
			("https://github.com/{owner}/repo", None),
			("https://github.com/owner/re\u{e9}po", None),
			("git@github.com:--jq/repo", Some("--jq/repo")),
		] {
			assert_eq!(named(&[address]).as_deref(), expected, "{address}");
		}
		// the first one that is there, in the order of git
		let several =
			["/a/folder", "https://example.org/x/y", "git@github.com:me/mine.git", "https://github.com/other/theirs"];
		assert_eq!(named(&several).as_deref(), Some("me/mine"));
		assert_eq!(named(&[]), None);
		assert_eq!(References::github_name(b"\xff\thttps://github.com/\xff/x (fetch)"), None);
		// as git lists a partial clone whose push address is elsewhere
		let partial = b"upstream\thttps://github.com/owner/name.git (fetch) [blob:none]\nupstream\tno_push (push)\n";
		assert_eq!(References::github_name(partial).as_deref(), Some("owner/name"));
	}

	#[test]
	fn place_test_name_of_a_remote_ends_where_a_remote_ends_and_not_at_the_first_slash() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("places", &[("file", b"1\n")]);
		for remote in ["origin", "team/a", "team/a/b", "team"] {
			// git makes no remote inside the name of another one, and takes them from the settings all the same
			let add = Invocation::git(Effect::Writes, &folder, &["config"]);
			let add = add.operand(format!("remote.{remote}.url"));
			let add = add.and_then(|add| add.operand("nowhere"));
			assert!(sandbox.run(add.expect("names")).succeeded(), "{remote}");
		}
		for name in ["origin/feature/x", "team/a/b/c", "team/a/main", "removed/main"] {
			let create = Invocation::git(Effect::Writes, &folder, &["update-ref"]);
			let create = create.operand(format!("refs/remotes/{name}"));
			let create = create.and_then(|create| create.operand("HEAD"));
			assert!(sandbox.run(create.expect("names")).succeeded(), "{name}");
		}
		let references = sandbox.references(&folder);
		assert_eq!(references.remotes, ["origin", "team", "team/a", "team/a/b"]);
		let place = |shown: &str| references.place(shown).map(|place| place.to_string());
		for (shown, expected) in [
			("origin/feature/x", Some("origin refs/heads/feature/x")),
			("team/a/b/c", Some("team/a/b refs/heads/c")),
			("team/a/main", Some("team/a refs/heads/main")),
			// what is left of a remote that is gone has no place, and neither has what is not in the list
			("removed/main", None),
			("origin/main", None),
			("main", None),
			("", None),
		] {
			assert_eq!(place(shown).as_deref(), expected, "{shown}");
		}
	}

	#[test]
	fn followed_test_nothing_for_a_branch_that_is_gone_that_is_mine_or_that_nobody_follows() {
		let sandbox = Sandbox::new();
		let (folder, _) = sandbox.with_remote("followed");
		sandbox.git(&folder, &["branch", "--no-track", "alone"]);
		sandbox.git(&folder, &["branch", "--quiet", "--track", "mine", "main"]);
		sandbox.git(&folder, &["update-ref", "refs/remotes/origin/old", "HEAD"]);
		sandbox.git(&folder, &["branch", "--quiet", "--track", "left", "origin/old"]);
		sandbox.git(&folder, &["update-ref", "-d", "refs/remotes/origin/old"]);
		for (branch, expected) in [("alone", None), ("left", None), ("main", Some("origin/main")), ("mine", None)] {
			sandbox.git(&folder, &["checkout", "--quiet", branch]);
			let references = sandbox.references(&folder);
			let head = references.head().map(|head| &head.name);
			assert_eq!(head, Some(&OsString::from(branch)));
			assert_eq!(references.followed(), expected.map(OsStr::new), "{branch}");
		}
		// a branch of mine that is called like the one of the remote is still one of mine
		sandbox.git(&folder, &["branch", "--no-track", "origin/main"]);
		sandbox.git(&folder, &["config", "branch.mine.merge", "refs/heads/origin/main"]);
		sandbox.git(&folder, &["checkout", "--quiet", "mine"]);
		assert_eq!(sandbox.references(&folder).followed(), None);
		sandbox.git(&folder, &["checkout", "--quiet", "--detach"]);
		assert_eq!(sandbox.references(&folder).head(), None);
		assert_eq!(sandbox.references(&folder).followed(), None);
	}

	#[test]
	fn place_of_test_settings_of_the_remote_say_where_a_name_comes_from_and_two_of_them_say_nothing() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("mapped", &[("file", b"1\n")]);
		sandbox.git(&folder, &["config", "remote.origin.url", "nowhere"]);
		for mapping in [
			"+refs/heads/*:refs/remotes/origin/*",
			"^refs/heads/left-out",
			"+refs/pull/*/head:refs/remotes/origin/pr/*",
			"refs/pull/*/merge:refs/remotes/merged/*",
			"refs/heads/one:refs/remotes/single",
			"+short:refs/remotes/origin-short/name",
		] {
			let add = ["config", "--add", "remote.origin.fetch", mapping];
			sandbox.git(&folder, &add);
		}
		for name in ["origin/topic", "origin/pr/5", "merged/5", "single", "origin-short/name"] {
			let create = Invocation::git(Effect::Writes, &folder, &["update-ref"]);
			let create = create.operand(format!("refs/remotes/{name}"));
			let create = create.and_then(|create| create.operand("HEAD"));
			assert!(sandbox.run(create.expect("names")).succeeded(), "{name}");
		}
		let references = sandbox.references(&folder);
		let places = references.remote_branches.iter().map(|branch| {
			let place = references.place_of(branch);
			(branch.name.to_str().expect("letters"), place.map(|place| place.to_string()))
		});
		assert_eq!(
			places.collect::<Vec<_>>(),
			[
				("merged/5", Some(String::from("origin refs/pull/5/merge"))),
				// it can be a branch of that name as well as a request
				("origin-short/name", None),
				("origin/pr/5", None),
				("origin/topic", Some(String::from("origin refs/heads/topic"))),
				("single", Some(String::from("origin refs/heads/one"))),
			]
		);
	}
}
