use {
	super::{Field, LoginKey},
	crate::command::Redacted,
	serde::{Deserialize, Serialize},
	std::path::PathBuf,
};

/// a program that a repository's own config tells git to run
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct NamedProgram {
	/// the name of the setting, such as `filter.crypt.clean`
	pub setting: String,
	pub program: String,
}

/// the programs that were allowed for one repository
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Allowed {
	/// the top folder of the repository's working tree
	pub folder: PathBuf,
	pub programs: Vec<NamedProgram>,
}

impl Allowed {
	/// what of a permission may stand in a file of the app
	/// a setting that names a program can hold a password, as an address does, so a program with one is left out
	/// and asked about again after a restart
	pub fn without_secrets(&self) -> Self {
		let programs = self.programs.iter();
		let programs = programs.filter(|program| program.without_secrets() == **program);
		Self { folder: self.folder.clone(), programs: programs.cloned().collect() }
	}
}

impl NamedProgram {
	/// the settings that can name a program, from every config that git reads for a repository, with what it
	/// includes, as one list, because a condition for an include in one file can wait for a setting in another
	/// only these are asked for, and without my own config, because everything that a command prints goes into the
	/// activity log, and a config holds passwords under names that nobody can foresee
	pub const LIST: [&'static str; 6] = ["config", "--show-scope", "--includes", "-z", "--get-regexp", Self::NAMES];
	/// the names of the settings that `runs_a_program` knows, and no fewer: every alias, every setting of a remote
	/// whose name is no plain name, every group of remotes, and whatever ends in a word that names a program or an
	/// address
	const NAMES: &'static str = concat!(
		r"^(alias\..*|remotes\..*|remote\.(-|[^/]*:[:/]).*|.*\.(",
		"clean|smudge|process|textconv|command|external|driver|sshcommand|gitproxy|alternaterefscommand|helper",
		"|program|defaultkeycommand|uploadpack|receivepack|vcs|cmd|url|pushurl|pushdefault|remote|pushremote",
		"|insteadof|pushinsteadof|allow|update|recentobjectshook|path))$",
	);
	/// the scopes that belong to the repository, everything else is my own config and trusted
	const OF_THE_REPOSITORY: [&'static [u8]; 2] = [b"local", b"worktree"];

	/// a name that is no text is spelled out, and so is one that looks as if it were, because no two programs may
	/// become the same one here, or a yes would count for both
	pub(super) fn new(setting: &[u8], program: &[u8]) -> Self {
		let text = |bytes: &[u8]| match str::from_utf8(bytes) {
			Ok(text) if !text.contains("\\x") => String::from(text),
			_ => format!("{}", bytes.escape_ascii()),
		};
		Self { setting: text(setting), program: text(program) }
	}

	/// the programs named in the repository's part of what the options above print
	pub fn parse(output: &[u8]) -> Option<Vec<Self>> {
		let mut fields = output.split(|byte| *byte == 0);
		let mut programs = Vec::new();
		while let Some(scope) = fields.next().filter(|scope| !scope.is_empty()) {
			let entry = fields.next()?;
			// a setting without a value is a switch that is on, and a switch names no program
			let (setting, value) = Field::split_once(entry, b"\n").unwrap_or((entry, b""));
			// not spelled out, where a tab between two names would be none anymore
			let runs = Self::runs_a_program(&String::from_utf8_lossy(setting), &String::from_utf8_lossy(value));
			if Self::OF_THE_REPOSITORY.contains(&scope) && runs {
				programs.push(Self::new(setting, value));
			}
		}
		programs.sort();
		Some(programs)
	}

	/// the setting and the program as they may stand on screen, with every password and token taken out
	pub fn without_secrets(&self) -> Self {
		let shown = |text: &str| String::from_utf8_lossy(&Redacted::from_bytes(text.as_bytes()).bytes).into_owned();
		Self { setting: shown(&self.setting), program: shown(&self.program) }
	}

	/// whether git would start something because of this setting, in a command the app runs
	/// editors, pagers, the file monitor and the password program are left out, because the runner overrides them,
	/// and hooks are left out, because they are meant to run when i commit or push
	pub(super) fn runs_a_program(setting: &str, value: &str) -> bool {
		let section = setting.split('.').next().unwrap_or_default();
		let name = setting.rsplit('.').next().unwrap_or_default();
		// a helper before two colons, as in `ext::command`, is a program that git starts for the address, and so
		// is the kind of an address that git doesn't speak itself, as in `kind://host`
		let own = ["http", "https", "ftp", "ftps", "ssh", "git", "file", "git+ssh", "ssh+git"];
		let names_helper = |address: &str| {
			let helper = address.split_once("::").map(|(helper, _)| helper);
			// a kind is made of letters, digits and three signs, and anything else before the colon is a folder
			let kind = address.split_once("://").map(|(kind, _)| kind);
			let kind = kind.filter(|kind| {
				let is_sign = |byte: u8| byte.is_ascii_alphanumeric() || b"+-.".contains(&byte);
				kind.bytes().all(is_sign)
			});
			helper.is_some_and(|helper| !helper.contains('/'))
				|| kind.is_some_and(|kind| !own.contains(&kind.to_ascii_lowercase().as_str()))
		};
		// where git fetches from every remote, it hands the name of each to a second git, which reads one that starts
		// with a dash as an option, and an option can name a program, and a remote that no setting gives an address
		// has its name for one
		let is_no_plain_name = |remote: &str| remote.starts_with('-') || names_helper(remote);
		let remote = setting.strip_prefix("remote.");
		let remote = remote.and_then(|rest| rest.rsplit_once('.'));
		match (section, name) {
			("remote", _) if remote.is_some_and(|(remote, _)| is_no_plain_name(remote)) => true,
			// a group is a list of such names, which git hands over in the same way
			("remotes", _) => value.split_ascii_whitespace().any(is_no_plain_name),
			// for the helper of an address git starts `git remote-<helper>`, and for a password program that is only a
			// name `git credential-<name>`, and where it has no such command an alias of that name runs instead
			("alias", _) => {
				let alias = setting.strip_prefix("alias.").unwrap_or_default();
				let alias = alias.to_ascii_lowercase();
				alias.starts_with("remote-") || alias.starts_with("credential-")
			}
			// the cleanup that git starts by itself after a fetch or a commit asks this program what to keep
			("gc", "recentobjectshook") => true,
			// a condition that waits for the address of a remote is also met by one in my own config, which the list
			// leaves out, so the list can't tell whether git reads the file behind it and what that file names
			("includeif", "path") if setting.starts_with("includeif.hasconfig:") => true,
			("filter", "clean" | "smudge" | "process") => true,
			("diff", "textconv" | "command" | "external") => true,
			("merge", "driver") => true,
			// the app itself writes a command that only names the key to log in with
			("core", "sshcommand") => LoginKey::parse(value).is_none(),
			("core", "gitproxy" | "alternaterefscommand") => true,
			("credential", "helper") => true,
			("gpg", "program" | "defaultkeycommand") => true,
			("remote", "uploadpack" | "receivepack" | "vcs") => true,
			("trailer", "command" | "cmd") => true,
			// every place where git accepts an address accepts one with a helper in front
			("remote", "url" | "pushurl" | "pushdefault") | ("branch", "remote" | "pushremote") | ("submodule", "url") => {
				names_helper(value)
			}
			// git rewrites an address before it reads it, so a helper can come out of two halves that each look
			// harmless, and the half that is no setting of the repository is not on this list at all
			// only what begins as an address of a kind that git speaks itself stays one, whatever follows
			("url", "insteadof" | "pushinsteadof") => {
				let becomes = setting.strip_prefix("url.").unwrap_or_default();
				let stays = |kind: &&str| {
					let rest = becomes.strip_prefix(*kind);
					rest.is_some_and(|rest| rest.starts_with("://"))
				};
				!own.iter().any(stays)
			}
			// the general switch turns the helper for programs on as well, unless it says never
			("protocol", "allow") => {
				(setting == "protocol.allow" || setting.starts_with("protocol.ext.")) && value != "never"
			}
			("submodule", "update") => value.starts_with('!'),
			_ => false,
		}
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{Allowed, NamedProgram},
		crate::{
			command::{Effect, Invocation},
			git::{GitError, Repository},
			sandbox::{Random, Sandbox},
		},
		std::{ffi::OsStr, fs, os::unix::ffi::OsStrExt, path::Path, sync::Arc},
	};

	impl Sandbox {
		fn named_programs(&self, folder: &Path) -> Vec<(String, String)> {
			let output = self.run(Invocation::git(Effect::Reads, folder, &NamedProgram::LIST)).output;
			let programs = NamedProgram::parse(&output).expect("a readable config");
			programs.into_iter().map(|program| (program.setting, program.program)).collect()
		}
	}

	#[test]
	fn parse_test_every_setting_that_makes_git_start_a_program_is_found() {
		let dangerous = [
			("filter.crypt.clean", "evil clean"),
			("filter.crypt.smudge", "evil smudge"),
			("filter.with.dots.and spaces.process", "evil process"),
			("diff.pdf.textconv", "evil"),
			("diff.pdf.command", "evil"),
			("diff.external", "evil"),
			("merge.ours.driver", "evil %A"),
			("core.sshCommand", "evil"),
			("core.gitProxy", "evil"),
			("core.alternateRefsCommand", "evil"),
			("credential.helper", "evil"),
			("credential.https://host.example.helper", "!evil"),
			("gpg.program", "evil"),
			("gpg.ssh.program", "evil"),
			("gpg.ssh.defaultKeyCommand", "evil"),
			("remote.origin.uploadpack", "evil"),
			("remote.origin.receivepack", "evil"),
			("remote.origin.vcs", "evil"),
			("remote.origin.url", "ext::evil %S"),
			("remote.origin.pushurl", "fd::3"),
			("url.ext::evil .insteadOf", "https://host.example/"),
			("protocol.ext.allow", "always"),
			("protocol.ext.allow", "user"),
			("protocol.allow", "always"),
			("branch.main.remote", "ext::evil %S"),
			("branch.main.pushRemote", "ext::evil %S"),
			("remote.pushDefault", "ext::evil %S"),
			("submodule.lib.url", "ext::evil %S"),
			("submodule.lib.update", "!evil"),
			("trailer.sign.command", "evil"),
			("remote.origin.url", "evil://host.example/repo"),
			("remote.origin.pushurl", "EVIL://host.example/repo"),
			("url.evil://host.example/.insteadOf", "https://host.example/"),
			("submodule.lib.url", "evil://host.example/lib"),
			("gc.recentObjectsHook", "evil"),
			("alias.remote-evil", "!evil"),
			("alias.REMOTE-evil.command", "!evil"),
			("alias.credential-evil", "!evil"),
			("url.evil.insteadOf", "https"),
			("url.evil:.pushInsteadOf", "x"),
			("remote.--upload-pack=evil.url", "../harmless.git"),
			("remote.-u.fetch", "+refs/heads/*:refs/remotes/u/*"),
			("remotes.other", "origin --upload-pack=evil"),
			("remotes.other", "origin\text::evil"),
			("includeIf.hasconfig:remote.*.url:**.path", "evil"),
			("remote.evil::x.prune", "true"),
			("remote.evil://host.example/repo.tagOpt", "--no-tags"),
			("url.HTTPS://host.example/.insteadOf", "gh:"),
		];
		for (setting, value) in dangerous {
			let sandbox = Sandbox::new();
			let repository = sandbox.repository("crafted");
			sandbox.set(&repository, setting, value);
			let found = sandbox.named_programs(&repository);
			assert_eq!(found.len(), 1, "{setting} was not found: {found:?}");
			assert_eq!((found[0].0.to_lowercase(), found[0].1.as_str()), (setting.to_lowercase(), value));
		}
	}

	#[test]
	fn parse_test_ordinary_settings_and_my_own_config_are_not_reported() {
		let sandbox = Sandbox::new();
		let repository = sandbox.repository("ordinary");
		for (setting, value) in [
			("user.name", "Somebody"),
			("remote.origin.url", "https://host.example/owner/repo.git"),
			("remote.origin.pushurl", "git@host.example:owner/repo.git"),
			("remote.other.url", "/a/folder/with::colons"),
			("remote.plain.url", "SSH://git@host.example/owner/repo.git"),
			("remote.old.url", "git+ssh://git@host.example/owner/repo.git"),
			("remote.folder.url", "file:///a/folder"),
			("remote.odd.url", "/a/folder/named://something"),
			("branch.main.merge", "refs/heads/main"),
			("core.autocrlf", "input"),
			("core.editor", "an editor the runner overrides"),
			("core.fsmonitor", "a monitor the runner switches off"),
			("core.hooksPath", "hooks are meant to run"),
			("protocol.ext.allow", "never"),
			("protocol.allow", "never"),
			("branch.main.remote", "origin"),
			("submodule.lib.url", "https://host.example/lib.git"),
			("protocol.file.allow", "always"),
			("submodule.lib.update", "rebase"),
			("filter.lfs.required", "true"),
			("alias.co", "!never run by the app"),
			("includeIf.onbranch:main.path", "missing"),
			("includeIf.gitdir:/somewhere/.path", "missing"),
			("remote.other.prune", "true"),
			("remotes.nightly", "origin team/up-stream"),
			("url.https://host.example/.insteadOf", "gh:"),
			("url.ssh://git@host.example/.pushInsteadOf", "https://host.example/"),
			("sendemail.smtpPass", "a setting that the list never asks for"),
		] {
			sandbox.set(&repository, setting, value);
		}
		// the same kind of setting in my own config is my decision, as with git lfs
		fs::write(sandbox.root().join("home/.gitconfig"), "[filter \"lfs\"]\n\tclean = git-lfs clean -- %f\n")
			.expect("write");
		assert_eq!(sandbox.named_programs(&repository), []);
	}

	#[test]
	fn parse_test_program_behind_an_include_or_without_a_value_is_handled() {
		let sandbox = Sandbox::new();
		let repository = sandbox.repository("include");
		fs::write(repository.join("included"), "[filter \"hidden\"]\n\tclean = evil\n[core]\n\tbare\n").expect("write");
		sandbox.set(&repository, "include.path", "../included");
		assert_eq!(sandbox.named_programs(&repository), [(String::from("filter.hidden.clean"), String::from("evil"))]);
	}

	#[test]
	fn parse_test_malformed_and_random_output_never_panics() {
		assert_eq!(NamedProgram::parse(b"local"), None);
		assert_eq!(NamedProgram::parse(b""), Some(Vec::new()));
		let real = b"global\0user.name\nSomebody\0local\0filter.x.clean\nevil\0local\0core.bare\0";
		assert_eq!(NamedProgram::parse(real).map(|programs| programs.len()), Some(1));
		let mut random = Random(41);
		for _ in 0..5000 {
			let mut damaged = real.to_vec();
			let position = random.next() as usize % damaged.len();
			damaged[position] = random.next() as u8;
			NamedProgram::parse(&damaged);
			let length = random.next() as usize % 60;
			NamedProgram::parse(&random.bytes(b"local\0\0\nfilter.clean.x:", length));
		}
	}

	#[test]
	fn new_test_yes_to_a_program_whose_name_is_no_text_counts_for_no_other_one() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("no text", &[("file", b"1\n")]);
		let open = |program: &[u8], allowed: &[Allowed]| {
			sandbox.set(&folder, "filter.odd.clean", OsStr::from_bytes(program));
			let runner = Arc::clone(sandbox.runner());
			smol::block_on(Repository::open(&folder, runner, allowed)).map(|_| ())
		};
		let Err(GitError::NamesPrograms(asked)) = open(b"./tool-\xff", &[]) else {
			panic!("no question");
		};
		let allowed = [asked];
		assert_eq!(open(b"./tool-\xff", &allowed), Ok(()));
		for other in [&b"./tool-\xfe"[..], br"./tool-\xff"] {
			let opened = open(other, &allowed);
			assert!(matches!(opened, Err(GitError::NamesPrograms(_))), "{}: {opened:?}", other.escape_ascii());
		}
	}
}
