use {
	super::{GitError, OwnPrograms, Repository, Signature, SignedBy},
	crate::command::Invocation,
	smol::fs,
	std::path::{Path, PathBuf},
};

/// the keys that github signs the commits with that it makes itself, as for a merge on its site or for a bot
/// git can't check such a signature while the key is in no keyring of mine, and once a gpg of mine has fetched
/// the key by itself, git only says that nobody confirmed whose key it is
/// so the app holds these keys and has gpgv check against them, which knows nothing but the keys of the one file
/// that it is given: no keyring and no settings of mine, no trust and no key server
pub(super) struct GitHubKeys;

impl GitHubKeys {
	/// all public keys of github's user web-flow without their armor, as https://github.com/web-flow.gpg holds them
	/// .github/workflows/github-key.yml compares the two every week, and when github changes its keys it opens a
	/// pull request with the new file and the fingerprints that belong to it, which a test looks for in the file
	const FILE: &'static [u8] = include_bytes!("../../assets/github-web-flow.gpg");
	/// the keys whose signatures count as made by github, with the newest one first
	/// the workflow writes this line, so it stays a single one however many keys there are
	#[rustfmt::skip]
	const CURRENT: &'static [&'static str] = &["968479A1AFF927E37D1A566BB5690EEEBB952194"];
	/// expired on 2024-01-16, when github replaced it because others may have seen its private half
	const OLD: &'static str = "5DE3E0509C47EA3CF04A42D34AEE18F83AFDEB23";
	/// the words of which gpgv says one about each signature
	const VERDICTS: [&'static [u8]; 6] = [b"GOODSIG", b"EXPSIG", b"EXPKEYSIG", b"REVKEYSIG", b"BADSIG", b"ERRSIG"];

	/// whether what git calls the key of a signature is the end of one of the fingerprints
	/// this only picks the commits that are checked again, and what the check says goes by the whole fingerprint
	fn names(key: &str) -> bool {
		let mut fingerprints = Self::CURRENT.iter().chain([&Self::OLD]);
		key.len() >= 16 && fingerprints.any(|fingerprint| fingerprint.ends_with(key))
	}

	/// whether the keys of the app are asked about a signature, which they are where git calls it neither good
	/// nor bad and its key is one of these
	/// a key of my keyring is known by its whole fingerprint, because anybody can make a key that ends like
	/// another one, and the end only counts where git found no key and has no more than what the signature names
	/// what git calls good is a key that I trust myself, and bad is also a key that my keyring knows as revoked
	/// the copy of a key that the app holds can't know that github revoked it, so it never speaks against a
	/// keyring that does
	fn is_asked(signed: &SignedBy, fingerprint: &str) -> bool {
		match signed.signature {
			Signature::KeyMissing => Self::names(&signed.key),
			Signature::Unverified | Signature::Expired => Self::CURRENT.contains(&fingerprint) || fingerprint == Self::OLD,
			_ => false,
		}
	}

	/// the signature of a stored commit and what was signed, cut apart line by line as git does it
	/// what is signed is the commit without every header that holds a signature, and the signature that counts
	/// stands under the header for the kind of hash that the repository has
	fn split(hash: &str, commit: &[u8]) -> [Vec<u8>; 2] {
		let header: &[u8] = match hash.len() {
			64 => b"gpgsig-sha256",
			_ => b"gpgsig",
		};
		let (mut signature, mut signed) = (Vec::new(), Vec::new());
		let (mut is_in_signature, mut is_in_other) = (false, false);
		let mut rest = commit;
		// the headers end at the first empty line, and nothing behind it is one
		while !rest.is_empty() && !rest.starts_with(b"\n") {
			let end = rest.iter().position(|byte| *byte == b'\n');
			let (line, behind) = rest.split_at(end.map_or(rest.len(), |end| end + 1));
			rest = behind;
			let begun = line.strip_prefix(header);
			let begun = begun.and_then(|value| value.strip_prefix(b" "));
			// a header goes on in each line that starts with a space
			let part = match is_in_signature {
				true => line.strip_prefix(b" ").or(begun),
				false => begun,
			};
			is_in_signature = part.is_some();
			match part {
				Some(part) => signature.extend_from_slice(part),
				None => {
					is_in_other = line.starts_with(b"gpgsig") || is_in_other && line.starts_with(b" ");
					if !is_in_other {
						signed.extend_from_slice(line);
					}
				}
			}
		}
		signed.extend_from_slice(rest);
		[signature, signed]
	}

	/// what the lines that gpgv writes for programs say about one signature, and nothing where they say something
	/// else than that it fits one of the keys or does not fit
	/// whose key it was is said by the whole fingerprint alone, never by the short key or by the name behind it,
	/// and two verdicts are none, as for git
	fn parse(said: &[u8]) -> Option<Signature> {
		let lines = said.split(|byte| *byte == b'\n');
		let lines = lines.filter_map(|line| line.strip_prefix(b"[GNUPG:] "));
		let (mut verdicts, mut fingerprints) = (Vec::new(), Vec::new());
		for line in lines {
			let mut words = line.split(|byte| *byte == b' ');
			match words.next() {
				Some(b"VALIDSIG") => fingerprints.push(words.next().unwrap_or_default()),
				Some(verdict) if Self::VERDICTS.contains(&verdict) => verdicts.push(verdict),
				_ => {}
			}
		}
		let [verdict] = verdicts[..] else {
			return None;
		};
		let is_by = |fingerprint: &str| fingerprints == [fingerprint.as_bytes()];
		match verdict {
			b"BADSIG" => Some(Signature::Bad),
			b"GOODSIG" if Self::CURRENT.iter().any(|current| is_by(current)) => Some(Signature::GitHub),
			// the day decides which of these gpgv says about a key that has an end
			b"GOODSIG" | b"EXPKEYSIG" if is_by(Self::OLD) => Some(Signature::OldGitHub),
			_ => None,
		}
	}
}

impl Repository {
	/// the gpgv beside the gpg that git uses, which is where every gnupg has it, and none where there is no gpg
	async fn gpgv(&self) -> Result<Option<PathBuf>, GitError> {
		let programs = OwnPrograms::of_signing(&self.runner, &self.folder).await?;
		let gpg = programs.gpg.as_deref().unwrap_or(Path::new("gpg"));
		// the gpg on the search path is often a link into the folder of the other programs
		let gpg = self.runner.gpg(gpg).and_then(|gpg| gpg.canonicalize().ok());
		let gpgv = gpg.map(|gpg| gpg.with_file_name("gpgv"));
		Ok(gpgv.filter(|gpgv| gpgv.is_file()))
	}

	/// checks the commits again whose signature git calls neither good nor bad and whose key is one of github
	/// each one is a program of its own, because gpgv takes one signature, so this is for the few commits in sight
	/// where gpgv is missing, hangs or says nothing clear, or where its files can't be written, a commit keeps
	/// what git said about it
	pub(super) async fn check_against_github(
		&self,
		signatures: &mut [(String, SignedBy)],
		fingerprints: &[String],
		stored: &[(String, &[u8])],
	) -> Result<(), GitError> {
		let named = signatures.iter_mut().zip(fingerprints).zip(stored);
		let named = named.filter_map(|(((_, signed), fingerprint), (hash, commit))| {
			GitHubKeys::is_asked(signed, fingerprint).then_some((signed, hash, commit))
		});
		let named = named.collect::<Vec<_>>();
		if named.is_empty() {
			return Ok(());
		}
		let Some(gpgv) = self.gpgv().await? else {
			return Ok(());
		};
		// git has answered for every commit by now, and a full disk must not take those answers away
		let Ok(passage) = self.runner.passage() else {
			return Ok(());
		};
		let [keys, signature] = ["keys", "signature"].map(|file| passage.folder().join(file));
		if fs::write(&keys, GitHubKeys::FILE).await.is_err() {
			return Ok(());
		}
		for (signed, hash, commit) in named {
			let [made, over] = GitHubKeys::split(hash, commit);
			if fs::write(&signature, made).await.is_err() {
				break;
			}
			let check = Invocation::gpgv(&gpgv, &self.folder, &keys, &signature).input(over);
			// one that does not start or never ends would do no better for the next commit
			let Ok(outcome) = self.runner.answer_in_time(check).await else {
				break;
			};
			outcome.logged.map_err(GitError::Unlogged)?;
			if let Some(checked) = GitHubKeys::parse(&outcome.output) {
				signed.signature = checked;
			}
		}
		Ok(())
	}
}

#[cfg(test)]
mod tests {
	use {
		super::GitHubKeys,
		crate::{
			command::{Effect, Invocation, Program},
			git::{AllowedSigners, Signature},
			sandbox::{Random, Sandbox},
		},
		std::{
			env,
			fs::{self, Permissions},
			os::unix::fs::PermissionsExt,
			path::{Path, PathBuf},
			time::{Duration, Instant},
		},
	};

	impl GitHubKeys {
		/// a commit of a bot in a public repository as git stores it, which github signed with the key that it got in 2024
		const SIGNED: &str = "tree d6318736c2c51f2d51f3c3b6ec454a2794305703\n\
			parent c5161524980522320c7d3425e714cc0965a869a5\n\
			author dependabot[bot] <49699333+dependabot[bot]@users.noreply.github.com> 1793502156 +0000\n\
			committer GitHub <noreply@github.com> 1793502156 +0000\n\
			gpgsig -----BEGIN PGP SIGNATURE-----\n \
			\n \
			wsFcBAABCAAQBQJq5qvMCRC1aQ7uu5UhlAAATq0QADsI+2wF89fhm4D0XnY8NA6r\n \
			nLgk0HGqXjkrqHQnFuWgz/VU737v4YDMsVUGyQJfkNlM1qPkVkVb85AyATtC2rq2\n \
			yY5RhuhMwdOBmwWz5xi85FiKxtZ/ABKIsQ7euHIlYjrXqwxsSskl3i+jHM3jeluB\n \
			46CkGEei4tr/t8xQ7z0WHecjjNedqFDm9G2v79u8OfAe9cERmW6XFrMeq91QQFHq\n \
			kb0Tvd9dExqU7iY06xmAFUY1cpwar2g37BT0WPC/zMppa3feQfExqJyb5foWU3lY\n \
			lDrYs0if60+QmFj1O5O1n7ph0KRLcpwuPiojxjug52G8/xHiVyeQHA7jROnq99+l\n \
			JRTBI37ui60a65XQyvH2KLqAmxIX+a2Ju3cbbLfnnHWoEcknV47u7VFCChsTqqeD\n \
			A/SDBAbzFWWZKCQQvENOVH7zcmS/vHgdOz1kf3kZTf5sheGEWQH4lkN25NZwXYBo\n \
			639IcsyV8sdp1AmccV6HvK+qPa2b1sRvm52lLlotSTKTVCp62GTiL11BT7669Lyr\n \
			0E+mzyHkCI59phMOo1flOs2bHvwpBV79VBtoQTbrNjKKhVZqHNDxOMqp6Jdbsm5t\n \
			a9LAPVN8/eTSCkv586sCFQL2C1Hy8K8jp5hopstG0Kl8SQZP0QPL6E6/mX66krWH\n \
			w03Yn28zJ6vPGmZBeb96\n \
			=c0Uz\n \
			-----END PGP SIGNATURE-----\n \
			\n\
			\n\
			Bump platform-info from 2.2.0 to 2.2.1\n\
			\n\
			Bumps [platform-info](https://github.com/uutils/platform-info) from 2.2.0 to 2.2.1.\n\
			- [Release notes](https://github.com/uutils/platform-info/releases)\n\
			- [Commits](https://github.com/uutils/platform-info/compare/2.2.0...2.2.1)\n\
			\n\
			---\n\
			updated-dependencies:\n\
			- dependency-name: platform-info\n  \
			dependency-version: 2.2.1\n  \
			dependency-type: direct:production\n  \
			update-type: version-update:semver-patch\n\
			...\n\
			\n\
			Signed-off-by: dependabot[bot] <support@github.com>";
		/// the key that signed it, which stays the same when github gets a new one
		const SIGNER: &str = "968479A1AFF927E37D1A566BB5690EEEBB952194";
		/// one of 2021 from the same repository, signed with the key that github had then
		const SIGNED_BEFORE: &str = "tree 35914a951abbdb3a3b97487f1a9e95b3abcb3bf5\n\
			parent db45181c8874e47d973ff50b2d577e6ae351af0d\n\
			author dependabot-preview[bot] <27856297+dependabot-preview[bot]@users.noreply.github.com> 1619708685 +0000\n\
			committer GitHub <noreply@github.com> 1619708685 +0000\n\
			gpgsig -----BEGIN PGP SIGNATURE-----\n \
			\n \
			wsBcBAABCAAQBQJgissNCRBK7hj4Ov3rIwAAKJwIAE8eN5K+qbTDxEX/LuFyroMC\n \
			NFxfewNjusZrP/wdPravWAvUDH9q+fxu/izaZUrGEqoOtv/9CGDlqEQ1NIoYL0wY\n \
			cal6tJ2SHWBQoWMQKyAYUibIJaDEh+M3ANPxhrQiWSmKMmIthaKRVP6b3Wgo51RS\n \
			xa1pAOJtJsJ3TB+wYkEIF8PLo80qVR0W4MMm4Ygt5xtJNTdy8V0ygwH9mbSE/l/i\n \
			RvzrKMPgFS0dsyAerzNKVVEMWdFR6zlnQcazOdkDqWjSTYR19SwNn6O8XIyow5Sy\n \
			8OBbOvoBJYD/FbwCL05up7yhTsrXsKJX4QHKyuSkD9BwhEJgyvS6RUgFuyskvPs=\n \
			=5sSU\n \
			-----END PGP SIGNATURE-----\n \
			\n\
			\n\
			Upgrade to GitHub-native Dependabot";
		/// what git calls the two keys where it can't check their signatures
		const SHORT: [&str; 2] = ["B5690EEEBB952194", "4AEE18F83AFDEB23"];
		/// what a gpg says to name the key in a keyring that a signature fits, by its whole fingerprint
		fn valid(fingerprint: &str) -> String {
			format!("VALIDSIG {fingerprint} 2026-11-01 1 0 4 0 1 8 00 {fingerprint}")
		}

		/// what gpgv says about a signature that fits, with a key and its fingerprint
		fn good(verdict: &str, fingerprint: &str) -> String {
			format!(
				"[GNUPG:] NEWSIG\n[GNUPG:] KEY_CONSIDERED {fingerprint} 0\n[GNUPG:] {verdict} B5690EEEBB952194 GitHub <noreply@github.com>\n[GNUPG:] VALIDSIG {fingerprint} 2026-11-01 1793502156 0 4 0 1 8 00 {fingerprint}\n[GNUPG:] VERIFICATION_COMPLIANCE_MODE 23\n"
			)
		}
	}

	impl Sandbox {
		/// a gpg in the place of mine that has no key, and says so about every signature, with the key that it names
		pub(crate) fn gpg_that_misses(&self, key: &str) -> PathBuf {
			self.gpg(&format!(
				"cat > /dev/null\necho '[GNUPG:] ERRSIG {key} 1 8 00 1700000000 9 -'\necho '[GNUPG:] NO_PUBKEY {key}'\nexit 2"
			))
		}

		/// a script in the place of gpgv, which is beside that gpg
		pub(crate) fn gpgv(&self, script: &str) -> PathBuf {
			let gpgv = self.root().join("gpgv");
			fs::write(&gpgv, format!("#!/bin/sh\n{script}\n")).expect("written");
			Self::make_executable(&gpgv);
			gpgv
		}

		/// the gpg of the gnupg that is installed, as the app finds it: what the gpg on the search path leads to,
		/// with a gpgv beside it
		fn installed_gpg() -> PathBuf {
			let folders = env::var_os("PATH").expect("tests need a PATH");
			let installed = env::split_paths(&folders).find_map(|folder| {
				let gpg = folder.join("gpg").canonicalize().ok()?;
				gpg.with_file_name("gpgv").is_file().then_some(gpg)
			});
			installed.expect("these tests need an installed GnuPG")
		}

		/// the gpgv that is installed in that place, which a test may start: it opens no keyring but the one that
		/// it is given, reads no settings, starts no agent and writes nothing
		fn installed_gpgv(&self) -> PathBuf {
			let installed = Self::installed_gpg().with_file_name("gpgv");
			self.gpgv(&format!("exec '{}' \"$@\"", installed.display()))
		}

		/// the gpg that is installed in the place of mine, with a keyring of the test that holds both keys of
		/// github and nothing that confirms them, as a gpg leaves the keys that it fetched by itself
		/// it may start no helper, because its agent would outlive the test
		fn gpg_that_holds_the_keys_of_github(&self) -> PathBuf {
			let installed = Self::installed_gpg();
			let gpg = self.gpg(&format!("exec '{}' --no-autostart \"$@\"", installed.display()));
			let keyring = self.root().join("home/.gnupg");
			fs::create_dir_all(&keyring).expect("a folder");
			fs::set_permissions(&keyring, Permissions::from_mode(0o700)).expect("my own");
			let program = Program::Gpg(gpg.as_path().into());
			let import = Invocation::tool(program, Effect::Writes, self.root(), &["--import"]);
			let imported = self.run(import.input(GitHubKeys::FILE.to_vec()));
			assert!(imported.succeeded(), "{}", String::from_utf8_lossy(&imported.errors));
			gpg
		}

		/// a commit about which the gpg in the place of mine says these lines, while the gpgv beside it says
		/// that the current key of github signed it, so whatever reaches that gpgv shows as signed by github
		fn vouched_for(&self, folder: &Path, said: &[&str]) -> String {
			let said = said.iter().map(|line| format!("gpg: [GNUPG:] {line}"));
			let good = GitHubKeys::good("GOODSIG", GitHubKeys::SIGNER);
			let good = good.lines().map(|line| format!("gpgv: {line}"));
			let lines = [String::from("subject"), String::new()].into_iter();
			let lines = lines.chain(said).chain(good).collect::<Vec<_>>();
			let lines = lines.iter().map(String::as_str).collect::<Vec<_>>();
			self.telling(folder, &lines)
		}

		/// a gpg and a gpgv that each say what a commit tells them to: the lines of its message behind their name
		pub(crate) fn obedient_gnupg(&self) -> PathBuf {
			self.gpg("sed -n 's/^gpg: //p'");
			self.gpgv("sed -n 's/^gpgv: //p'")
		}

		/// a commit at the end of the branch that carries a signature for gpg, with these lines as its message
		pub(crate) fn telling(&self, folder: &Path, lines: &[&str]) -> String {
			let plain = self.signed_commit(folder, None, &lines.join("\n"));
			let signed = self.rewritten(folder, &plain, |stored| {
				let signature =
					"\ngpgsig -----BEGIN PGP SIGNATURE-----\n \n iQEzBAABCAAdFiEE\n -----END PGP SIGNATURE-----\n\n";
				stored.replacen("\n\n", signature, 1)
			});
			let moved = Invocation::git(Effect::Writes, folder, &["reset", "--quiet", "--soft"]);
			assert!(self.run(moved.operand(&signed).expect("a hash")).succeeded());
			signed
		}

		/// a commit of exactly these bytes, and its hash
		fn stored(&self, folder: &Path, commit: &str) -> String {
			let options = ["hash-object", "-t", "commit", "-w", "--stdin"];
			let store = Invocation::git(Effect::Writes, folder, &options);
			let stored = self.run(store.input(commit.as_bytes().to_vec()));
			assert!(stored.succeeded(), "git does not take the commit");
			String::from(String::from_utf8_lossy(&stored.output).trim_end())
		}

		/// the commands with which the app started gpgv, as the activity log has them
		fn gpgv_runs(&self) -> Vec<String> {
			let gpgv = self.root().join("gpgv").display().to_string();
			let commands = self.entries().into_iter().map(|entry| entry.command);
			commands.filter(|command| command.starts_with(&gpgv)).collect()
		}

		fn sha1(&self, bytes: Vec<u8>) -> String {
			let shasum = Program::Candidate(Path::new("/usr/bin/shasum").into());
			let sum = Invocation::tool(shasum, Effect::Reads, self.root(), &["-a", "1"]);
			let sum = self.run(sum.input(bytes)).output;
			String::from_utf8_lossy(&sum[..40.min(sum.len())]).to_uppercase()
		}

		/// the fingerprint of each public key in a file of keys without armor, which is the sha-1 of its packet
		fn fingerprints(&self, mut keys: &[u8]) -> Vec<String> {
			let mut fingerprints = Vec::new();
			while let [first, rest @ ..] = keys {
				// a packet says its kind and its length in the old way or in the new one
				let (kind, length, header) = match (first & 0x40, rest) {
					(0, _) => {
						let header = 1 << (first & 3);
						let length = rest[..header].iter();
						let length = length.fold(0, |sum, byte| sum << 8 | usize::from(*byte));
						((first >> 2) & 15, length, header)
					}
					(_, [length @ ..192, ..]) => (first & 63, usize::from(*length), 1),
					(_, [high @ 192..224, low, ..]) => {
						let length = (usize::from(*high) - 192) * 256 + usize::from(*low) + 192;
						(first & 63, length, 2)
					}
					_ => panic!("a packet that is longer than any key"),
				};
				let (body, behind) = rest[header..].split_at(length);
				keys = behind;
				if kind == 6 {
					let length = u16::try_from(length).expect("a short packet");
					let hashed = [&[0x99][..], &length.to_be_bytes(), body].concat();
					fingerprints.push(self.sha1(hashed));
				}
			}
			fingerprints
		}
	}

	#[test]
	fn check_against_github_test_file_of_keys_holds_the_ones_that_the_fingerprints_name_and_no_other() {
		let sandbox = Sandbox::new();
		// the well-known sum of three letters, so that an empty answer is no fingerprint
		assert_eq!(sandbox.sha1(b"abc".to_vec()), "A9993E364706816ABA3E25717850C26C9CD0D89D");
		let mut held = sandbox.fingerprints(GitHubKeys::FILE);
		held.sort();
		let mut named = [GitHubKeys::CURRENT, &[GitHubKeys::OLD]].concat();
		named.sort();
		assert_eq!(held, named);
		// what git says in place of each
		for (fingerprint, short) in [GitHubKeys::SIGNER, GitHubKeys::OLD].iter().zip(GitHubKeys::SHORT) {
			assert!(fingerprint.ends_with(short));
		}
	}

	#[test]
	fn names_test_only_the_end_of_one_of_the_fingerprints_picks_a_commit() {
		for key in [GitHubKeys::SHORT[0], GitHubKeys::SHORT[1], GitHubKeys::SIGNER, GitHubKeys::OLD] {
			assert!(GitHubKeys::names(key), "{key}");
		}
		for key in [
			"",
			"4",
			"BB952194",
			"3AFDEB23",
			"b5690eeebb952194",
			"B5690EEEBB952195",
			"0B5690EEEBB952194",
			"1111222233334444",
			"968479A1AFF927E37D1A566BB5690EEEBB952194 ",
			"SHA256:B5690EEEBB952194",
		] {
			assert!(!GitHubKeys::names(key), "{key:?}");
		}
	}

	#[test]
	fn parse_test_only_a_fitting_signature_with_the_whole_fingerprint_of_a_key_of_github_counts() {
		let (current, old) = (GitHubKeys::SIGNER, GitHubKeys::OLD);
		let good = GitHubKeys::good;
		let stranger = "0123456789ABCDEF0123456789ABCDEFB5690EEEBB952194";
		let cases = [
			(good("GOODSIG", current), Some(Signature::GitHub)),
			// before and after the day on which the old key ended
			(good("GOODSIG", old), Some(Signature::OldGitHub)),
			(good("EXPKEYSIG", old), Some(Signature::OldGitHub)),
			(
				String::from("[GNUPG:] NEWSIG\n[GNUPG:] BADSIG B5690EEEBB952194 GitHub <noreply@github.com>\n"),
				Some(Signature::Bad),
			),
			(
				String::from(
					"[GNUPG:] NEWSIG\n[GNUPG:] ERRSIG B5690EEEBB952194 1 8 00 1793502156 9 -\n[GNUPG:] NO_PUBKEY B5690EEEBB952194\n",
				),
				None,
			),
			(String::new(), None),
			// a key that has ended, was revoked or made a signature that has ended vouches for nothing
			(good("EXPKEYSIG", current), None),
			(good("EXPSIG", current), None),
			(good("REVKEYSIG", current), None),
			(good("ERRSIG", current), None),
			// the short key and the name are what anybody can give to a key of their own
			(good("GOODSIG", stranger), None),
			(good("GOODSIG", "B5690EEEBB952194"), None),
			(good("GOODSIG", &current.to_lowercase()), None),
			(good("GOODSIG", &format!("{current}0")), None),
			(good("GOODSIG", ""), None),
			(String::from("[GNUPG:] GOODSIG B5690EEEBB952194 GitHub <noreply@github.com>\n"), None),
			(format!("[GNUPG:] GOODSIG B5690EEEBB952194 GitHub [GNUPG:] VALIDSIG {current}\n"), None),
			// the key of a stranger with the key of github as the one above it
			(
				format!(
					"[GNUPG:] GOODSIG B5690EEEBB952194 GitHub\n[GNUPG:] VALIDSIG {stranger} 2026-11-01 1 0 4 0 1 8 00 {current}\n"
				),
				None,
			),
			// two signatures in one, of which one is good
			(good("GOODSIG", current) + &good("GOODSIG", current), None),
			(good("GOODSIG", current) + &good("BADSIG", current), None),
			(good("GOODSIG", current) + "[GNUPG:] ERRSIG 1111222233334444 1 8 00 1 9 -\n", None),
			(good("GOODSIG", current) + &format!("[GNUPG:] VALIDSIG {stranger}\n"), None),
			(good("GOODSIG", stranger) + &format!("[GNUPG:] VALIDSIG {current}\n"), None),
			// what gpgv writes for people, and lines that only look like the ones for programs
			(good("GOODSIG", current).replace("[GNUPG:] ", "gpgv: "), None),
			(good("GOODSIG", current).replace("[GNUPG:] ", " [GNUPG:] "), None),
			(good("GOODSIG", current).replace("[GNUPG:] ", "[GNUPG:]"), None),
			(good("goodsig", current), None),
			(format!("gpgv: Good signature from \"GitHub\"\n{}", good("GOODSIG", current)), Some(Signature::GitHub)),
		];
		for (said, expected) in cases {
			assert_eq!(GitHubKeys::parse(said.as_bytes()), expected, "{said}");
		}
		// an answer that was cut off anywhere is none that github signed
		let whole = good("GOODSIG", current);
		let fingerprint = whole.rfind("VALIDSIG ").expect("a line") + 9 + current.len();
		for end in 0..fingerprint {
			let cut = GitHubKeys::parse(&whole.as_bytes()[..end]);
			assert_eq!(cut, None, "{}", &whole[..end]);
		}
		let mut random = Random(53);
		for _ in 0..5000 {
			let mut damaged = whole.clone().into_bytes();
			let place = whole.find("VALIDSIG ").expect("a line") + 9;
			let place = place + random.next() as usize % current.len();
			let digit = b"0123456789ABCDEF \n"[random.next() as usize % 18];
			let is_damaged = damaged[place] != digit;
			damaged[place] = digit;
			let checked = GitHubKeys::parse(&damaged);
			assert_eq!(checked == Some(Signature::GitHub), !is_damaged);
			let length = random.next() as usize % 200;
			GitHubKeys::parse(&random.bytes(b"[GNUPG:] GOODSIG VALIDSIG BADSIG \n\0\xFF", length));
		}
	}

	#[test]
	fn split_test_parts_are_the_ones_that_were_signed_in_both_kinds_of_repository() {
		let sandbox = Sandbox::new();
		let key = sandbox.key(&sandbox.root().join("keys"), "id", "ed25519", "");
		for kind in ["sha1", "sha256"] {
			let folder = sandbox.root().join(kind);
			fs::create_dir(&folder).expect("a folder");
			let made = match kind {
				"sha1" => sandbox.git(&folder, &["init", "--quiet", "--object-format=sha1"]),
				_ => sandbox.git(&folder, &["init", "--quiet", "--object-format=sha256"]),
			};
			assert!(made.succeeded());
			let message = "subject\n\ngpgsig words that are no header\n and more of them\n";
			let hash = sandbox.signed_commit(&folder, Some(&key), message);
			let show = Invocation::git(Effect::Reads, &folder, &["cat-file", "commit"]);
			let stored = sandbox.run(show.operand(&hash).expect("a hash")).output;
			let [signature, signed] = GitHubKeys::split(&hash, &stored);
			assert!(signature.starts_with(b"-----BEGIN SSH SIGNATURE-----\n"));
			assert!(signature.ends_with(b"-----END SSH SIGNATURE-----\n"));
			assert!(signed.ends_with(message.as_bytes()));
			// openssh says whether these are the bytes that the key signed
			let file = folder.join("signature");
			fs::write(&file, &signature).expect("written");
			let options = ["-Y", "check-novalidate", "-n", "git"];
			let check = Invocation::tool(Program::SshKeygen, Effect::Reads, &folder, &options);
			let check = check.option("-s", &file);
			let fits = |signed: &[u8]| sandbox.run(check.clone().input(signed.to_vec()));
			let checked = fits(&signed);
			assert!(checked.succeeded(), "{kind}: {}", String::from_utf8_lossy(&checked.errors));
			assert!(!fits(&stored).succeeded(), "{kind}");
		}
	}

	#[test]
	fn split_test_only_the_header_for_the_kind_of_hash_is_the_signature_and_no_bytes_panic() {
		let (short, long) = ("ab12", "ab12".repeat(16));
		let text = |parts: [Vec<u8>; 2]| parts.map(|part| String::from_utf8_lossy(&part).into_owned());
		let split = |hash: &str, commit: &str| text(GitHubKeys::split(hash, commit.as_bytes()));
		let both = "tree 1\ngpgsig one\n two\n \ngpgsig-sha256 three\n four\ncommitter me\n\nwords\n";
		assert_eq!(split(short, both), ["one\ntwo\n\n", "tree 1\ncommitter me\n\nwords\n"].map(String::from));
		assert_eq!(split(&long, both), ["three\nfour\n", "tree 1\ncommitter me\n\nwords\n"].map(String::from));
		for (commit, signature, signed) in [
			("", "", ""),
			("\n", "", "\n"),
			("gpgsig one", "one", ""),
			("gpgsig one\n", "one\n", ""),
			// a header of the same name that comes later belongs to the signature too, as for git
			("gpgsig one\ntree 1\ngpgsig two\n\n", "one\ntwo\n", "tree 1\n\n"),
			// what only begins like the header is another header, and is signed unless it holds a signature
			("gpgsigs one\n two\ntree 1\n", "", "tree 1\n"),
			("gpgsi one\n two\n", "", "gpgsi one\n two\n"),
			("gpgsig\n one\ntree 1\n", "", "tree 1\n"),
			("tree 1\n next\ngpgsig one\n\n", "one\n", "tree 1\n next\n\n"),
			// nothing behind the first empty line is a header
			("tree 1\n\ngpgsig one\n two\n", "", "tree 1\n\ngpgsig one\n two\n"),
			("\ngpgsig one\n", "", "\ngpgsig one\n"),
			(" gpgsig one\n", "", " gpgsig one\n"),
		] {
			assert_eq!(split(short, commit), [signature, signed].map(String::from), "{commit:?}");
		}
		let mut random = Random(71);
		for _ in 0..5000 {
			let length = random.next() as usize % 80;
			let commit = random.bytes(b"gpgsig-sha256 \n\n  tree\xFF\0", length);
			for hash in [short, &long] {
				let [signature, signed] = GitHubKeys::split(hash, &commit);
				// nothing is made up, and only the name of a header and the space of a line that goes on are left out
				assert!(signature.len() + signed.len() <= commit.len());
			}
		}
	}

	#[test]
	fn check_against_github_test_commits_that_github_signed_are_verified_by_the_keys_of_the_app_alone() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("github", &[("file", b"1\n")]);
		let unsigned = sandbox.text(&folder, &["rev-parse", "HEAD"]);
		let key = sandbox.key(&sandbox.root().join("keys"), "mine", "ed25519", "");
		let signers = AllowedSigners::new(sandbox.root().join("signers"));
		signers.add("me@example.invalid", &sandbox.key_text(&key)).expect("added");
		sandbox.configured_for_me("gpg.ssh.allowedSignersFile", signers.file());
		let mine = sandbox.signed_commit(&folder, Some(&key), "mine");
		let current = sandbox.stored(&folder, GitHubKeys::SIGNED);
		let old = sandbox.stored(&folder, GitHubKeys::SIGNED_BEFORE);
		assert_eq!(current, "8bd8fd65e48fa54fa43e0de130df975453fc5cba");
		assert_eq!(old, "8bd60a4e3ef89c8f801278c65f1bf699ca8ad649");
		// one letter of what github signed is another one
		let changed = GitHubKeys::SIGNED.replace("Bump platform-info", "Bumb platform-info");
		let changed = sandbox.stored(&folder, &changed);
		// a signature that github never made, in a commit that names its key
		let stranger = sandbox.telling(&folder, &["by a stranger"]);
		sandbox.gpg_that_misses(GitHubKeys::SHORT[0]);
		let all = [&unsigned, &current, &mine, &changed, &old, &stranger, &current];
		// without gpgv they are what git says, which has none of the keys
		let missing = Signature::KeyMissing;
		assert_eq!(
			sandbox.signatures_of(&folder, &all),
			[Signature::Unsigned, missing, Signature::Verified, missing, missing, missing, missing]
		);
		sandbox.installed_gpgv();
		// the old key is known by its fingerprint, whatever short key git was told
		assert_eq!(
			sandbox.signatures_of(&folder, &all),
			[
				Signature::Unsigned,
				Signature::GitHub,
				Signature::Verified,
				Signature::Bad,
				Signature::OldGitHub,
				missing,
				Signature::GitHub
			]
		);
		assert_eq!(sandbox.gpgv_runs().len(), 5);
		// the check asks which gpg my config names, and never what logs in
		let asked = sandbox.entries().into_iter().map(|entry| entry.command);
		let about_login = asked.filter(|command| command.contains(r"^(core\.sshcommand)$"));
		assert_eq!(about_login.collect::<Vec<_>>(), [""; 0]);
		sandbox.gpg_that_misses(GitHubKeys::SHORT[1]);
		let says = |commit: &str| {
			let signed = smol::block_on(sandbox.open(&folder).signed_by(commit));
			let signed = signed.expect("an answer");
			(signed.to_string(), signed.key)
		};
		// never the name of the author, who is a bot here and may be anybody
		assert_eq!(says(&current), (String::from("Verified, signed by GitHub"), String::from(GitHubKeys::SHORT[1])));
		assert_eq!(
			says(&old).0,
			"Not verified. Signed with the key GitHub used until January 2024. GitHub replaced it because the private key may have leaked"
		);
		assert_eq!(
			says(&changed).0,
			"Bad. It doesn't match this commit, or its key was revoked or is trusted for something other than Git"
		);
		// gpgv made no keyring in my home, and what it was given is gone
		assert!(!sandbox.root().join("home/.gnupg").exists());
		assert_eq!(sandbox.left_behind(), 0);
	}

	#[test]
	fn check_against_github_test_gpgv_gets_the_keys_of_the_app_and_no_word_that_reaches_a_network() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("command", &[("file", b"1\n")]);
		let signed = sandbox.stored(&folder, GitHubKeys::SIGNED);
		sandbox.gpg_that_misses(GitHubKeys::SHORT[0]);
		let gpgv = sandbox
			.gpgv("printf '%s\\n' \"$@\" > \"$HOME/../words\"; cp \"$4\" \"$HOME/../keys\"; cat > \"$HOME/../signed\"");
		assert_eq!(sandbox.signatures_of(&folder, &[&signed]), [Signature::KeyMissing]);
		let read = |file: &str| fs::read(sandbox.root().join(file)).expect("gpgv ran");
		let words = String::from_utf8(read("words")).expect("text");
		let words = words.lines().collect::<Vec<_>>();
		let ["--status-fd", "1", "--keyring", keys, signature, "-"] = words[..] else {
			panic!("gpgv was started with {words:?}");
		};
		// both files were in one folder of the app that nobody else can write to
		let passage = Path::new(keys).parent().expect("a folder");
		assert_eq!(Path::new(signature).parent(), Some(passage));
		assert_eq!(passage.parent(), Some(&*sandbox.root().join("downloads")));
		assert_eq!(read("keys"), GitHubKeys::FILE);
		// the commit without its signature is what the activity log shows as sent
		let sent = read("signed");
		assert!(sent.starts_with(b"tree d6318736") && !sent.windows(6).any(|part| part == b"gpgsig"));
		let command = format!("{} --status-fd 1 --keyring {keys} {signature} -", gpgv.display());
		assert_eq!(sandbox.gpgv_runs(), [command]);
		let entries = sandbox.entries();
		let check = entries.iter().find(|entry| entry.command.starts_with(&*gpgv.to_string_lossy()));
		assert_eq!(check.map(|entry| entry.effect), Some(Effect::Reads));
		// no command of the app asks a gpg for a key, which mine would fetch from a key server
		for entry in entries {
			for word in [
				"keyserver",
				"auto-key",
				"recv-key",
				"receive-key",
				"fetch-key",
				"locate-key",
				"locate-external-key",
				"refresh-key",
				"search-key",
				"import",
				"dirmngr",
			] {
				assert!(!entry.command.contains(word), "{}", entry.command);
			}
		}
	}

	#[test]
	fn check_against_github_test_only_a_key_of_github_that_git_calls_neither_good_nor_bad_reaches_gpgv() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("asked", &[("file", b"1\n")]);
		sandbox.obedient_gnupg();
		let vouched_for = |said: &[&str]| sandbox.vouched_for(&folder, said);
		let [current, old] = [GitHubKeys::SIGNER, GitHubKeys::OLD].map(GitHubKeys::valid);
		let fits = "GOODSIG B5690EEEBB952194 GitHub <noreply@github.com>";
		let ended = "EXPKEYSIG 4AEE18F83AFDEB23 GitHub <noreply@github.com>";
		let unknown = vouched_for(&["ERRSIG 1111222233334444 1 8 00 1700000000 9 -"]);
		// a key of github that I trust myself is good for git, and my own word stands
		let trusted = vouched_for(&[fits, &current, "TRUST_FULLY 0 pgp"]);
		let bad = vouched_for(&["BADSIG B5690EEEBB952194 GitHub <noreply@github.com>"]);
		// one that my keyring knows as revoked is bad for git too, and so is such a key of a stranger
		let revoked_by = "REVKEYSIG B5690EEEBB952194 GitHub <noreply@github.com>";
		let revoked = vouched_for(&[revoked_by, &current]);
		let estranged = vouched_for(&[revoked_by, &GitHubKeys::valid("0123456789ABCDEF01234567B5690EEEBB952194")]);
		// where git names a key of my keyring without its fingerprint, the short key alone picks nothing
		let nameless = vouched_for(&[ended]);
		let silent = vouched_for(&[]);
		assert_eq!(
			sandbox.signatures_of(&folder, &[&unknown, &trusted, &bad, &revoked, &estranged, &nameless, &silent]),
			[
				Signature::KeyMissing,
				Signature::Verified,
				Signature::Bad,
				Signature::Bad,
				Signature::Bad,
				Signature::Expired,
				Signature::Unverified
			]
		);
		assert_eq!(sandbox.gpgv_runs(), [""; 0]);
		// what git could not check for a key of github, and what fits a key of github in my keyring that nobody
		// confirmed, that has ended, or whose signature has ended
		let named = vouched_for(&["ERRSIG B5690EEEBB952194 1 8 00 1700000000 9 -"]);
		let unconfirmed = vouched_for(&[fits, &current, "TRUST_UNDEFINED 0 pgp"]);
		let untrusted = vouched_for(&[fits, &current]);
		let expired = vouched_for(&[ended, &old]);
		let outdated = vouched_for(&["EXPSIG B5690EEEBB952194 GitHub <noreply@github.com>", &current]);
		// and two of them where the repository shows other words in their place, beside one of a key that my
		// keyring knows as revoked, which stays bad there as everything that git calls bad
		let replaced = [
			vouched_for(&["ERRSIG B5690EEEBB952194 1 8 00 1700000000 9 -"]),
			vouched_for(&[fits, &current, "TRUST_UNDEFINED 0 pgp"]),
			vouched_for(&[revoked_by, &current]),
		];
		for replaced in &replaced {
			let replace = Invocation::git(Effect::Writes, &folder, &["update-ref"])
				.operand(format!("refs/replace/{replaced}"))
				.and_then(|replace| replace.operand(&unknown));
			assert!(sandbox.run(replace.expect("names")).succeeded());
		}
		let [missing, shown, disowned] = replaced.each_ref();
		assert_eq!(
			sandbox.signatures_of(
				&folder,
				&[&unknown, missing, shown, disowned, &named, &unconfirmed, &untrusted, &expired, &outdated]
			),
			[
				Signature::KeyMissing,
				Signature::Replaced,
				Signature::Replaced,
				Signature::Bad,
				Signature::GitHub,
				Signature::GitHub,
				Signature::GitHub,
				Signature::GitHub,
				Signature::GitHub
			]
		);
		assert_eq!(sandbox.gpgv_runs().len(), 5);
		// with nothing beside it that would have the shown commits read, a replaced one still gets no tick
		assert_eq!(sandbox.signatures_of(&folder, &[disowned, &bad]), [Signature::Bad, Signature::Bad]);
		assert_eq!(sandbox.gpgv_runs().len(), 5);
	}

	#[test]
	fn check_against_github_test_key_of_github_that_my_keyring_holds_unconfirmed_is_checked_by_the_keys_of_the_app() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("fetched", &[("file", b"1\n")]);
		let current = sandbox.stored(&folder, GitHubKeys::SIGNED);
		let old = sandbox.stored(&folder, GitHubKeys::SIGNED_BEFORE);
		// one letter of what github signed is another one
		let changed = GitHubKeys::SIGNED.replace("Bump platform-info", "Bumb platform-info");
		let changed = sandbox.stored(&folder, &changed);
		let commits = [&current, &old, &changed];
		let gpg = sandbox.gpg_that_holds_the_keys_of_github();
		let keyring = sandbox.root().join("home/.gnupg/pubring.kbx");
		let held = fs::read(&keyring).expect("a keyring");
		// what the installed git and gpg say by themselves: the signature fits a key that nobody confirmed, it
		// fits a key that has ended, and it does not fit
		let options = ["log", "--no-walk=unsorted", "--format=%G? %GF"];
		let asked = Invocation::git(Effect::Reads, &folder, &options);
		let asked = commits.iter().try_fold(asked, |asked, commit| asked.operand(*commit));
		let said = sandbox.run(asked.expect("hashes")).output;
		assert_eq!(String::from_utf8_lossy(&said), format!("U {}\nY {}\nB \n", GitHubKeys::SIGNER, GitHubKeys::OLD));
		// without gpgv that is all there is to say
		assert_eq!(sandbox.signatures_of(&folder, &commits), [Signature::Unverified, Signature::Expired, Signature::Bad]);
		sandbox.installed_gpgv();
		assert_eq!(sandbox.signatures_of(&folder, &commits), [Signature::GitHub, Signature::OldGitHub, Signature::Bad]);
		// what git calls bad is never asked about again
		assert_eq!(sandbox.gpgv_runs().len(), 2);
		let says = |commit: &str| {
			let signed = smol::block_on(sandbox.open(&folder).signed_by(commit));
			let signed = signed.expect("an answer");
			(signed.to_string(), signed.key)
		};
		assert_eq!(says(&current), (String::from("Verified, signed by GitHub"), String::from(GitHubKeys::SHORT[0])));
		assert_eq!(
			says(&old),
			(
				String::from(
					"Not verified. Signed with the key GitHub used until January 2024. GitHub replaced it because the private key may have leaked"
				),
				String::from(GitHubKeys::SHORT[1])
			)
		);
		assert_eq!(
			says(&changed).0,
			"Bad. It doesn't match this commit, or its key was revoked or is trusted for something other than Git"
		);
		// the app itself started no gpg, which only the test did for its keyring, and that keyring is as it was
		let started = format!("'{}'", gpg.display());
		let entries = sandbox.entries();
		let started = entries.iter().filter(|entry| entry.command.starts_with(&started));
		let started = started.map(|entry| entry.command.rsplit(' ').next());
		assert_eq!(started.collect::<Vec<_>>(), [Some("--import")]);
		assert_eq!(fs::read(&keyring).expect("a keyring"), held);
		assert_eq!(sandbox.left_behind(), 0);
	}

	#[test]
	fn check_against_github_test_key_of_my_keyring_that_only_ends_or_is_called_like_one_of_github_never_gets_its_words() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("strangers", &[("file", b"1\n")]);
		sandbox.obedient_gnupg();
		let vouched_for = |said: &[&str]| sandbox.vouched_for(&folder, said);
		let fits = "GOODSIG B5690EEEBB952194 GitHub <noreply@github.com>";
		let unconfirmed = "TRUST_UNDEFINED 0 pgp";
		// the key of a stranger with a short key of its own, which calls itself what the key of github calls itself
		let stranger = vouched_for(&[
			"GOODSIG 89ABCDEF01234567 GitHub <noreply@github.com>",
			&GitHubKeys::valid("0123456789ABCDEF0123456789ABCDEF01234567"),
			unconfirmed,
		]);
		// keys of strangers that end like the keys of github, which is all that the short key says
		let ends_alike = |fingerprint: &str| vouched_for(&[fits, &GitHubKeys::valid(fingerprint), unconfirmed]);
		let alike = ends_alike("0123456789ABCDEF01234567B5690EEEBB952194");
		let longer = ends_alike(&format!("00{}", GitHubKeys::SIGNER));
		let shorter = ends_alike(&GitHubKeys::SIGNER[2..]);
		let lower = ends_alike(&GitHubKeys::SIGNER.to_lowercase());
		let old_alike = vouched_for(&[
			"EXPKEYSIG 4AEE18F83AFDEB23 GitHub <noreply@github.com>",
			&GitHubKeys::valid("0123456789ABCDEF012345674AEE18F83AFDEB23"),
		]);
		// a key of a stranger that names the key of github as the one above it
		let below =
			format!("VALIDSIG 0123456789ABCDEF01234567B5690EEEBB952194 2026-11-01 1 0 4 0 1 8 00 {}", GitHubKeys::SIGNER);
		let below = vouched_for(&[fits, &below, unconfirmed]);
		assert_eq!(
			sandbox.signatures_of(&folder, &[&stranger, &alike, &longer, &shorter, &lower, &old_alike, &below]),
			[
				Signature::Unverified,
				Signature::Unverified,
				Signature::Unverified,
				Signature::Unverified,
				Signature::Unverified,
				Signature::Expired,
				Signature::Unverified
			]
		);
		let signed = smol::block_on(sandbox.open(&folder).signed_by(&alike));
		assert_eq!(
			signed.map(|signed| signed.to_string()),
			Ok(String::from(
				"Not verified. The signature checks out, but you haven't confirmed whose key this is. It claims to be GitHub <noreply@github.com>"
			))
		);
		assert_eq!(sandbox.gpgv_runs(), [""; 0]);
		// the gpgv of this test does call a commit signed by github once it is asked, as for the key itself
		let github = ends_alike(GitHubKeys::SIGNER);
		assert_eq!(sandbox.signatures_of(&folder, &[&alike, &github]), [Signature::Unverified, Signature::GitHub]);
		assert_eq!(sandbox.gpgv_runs().len(), 1);
	}

	#[test]
	fn check_against_github_test_gpgv_that_says_something_else_or_never_ends_leaves_what_git_said() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("unclear", &[("file", b"1\n")]);
		let commits = ["one", "two"].map(|subject| sandbox.telling(&folder, &[subject]));
		let commits = commits.each_ref();
		sandbox.gpg_that_misses(GitHubKeys::SHORT[0]);
		let missing = [Signature::KeyMissing; 2];
		let stranger = GitHubKeys::good("GOODSIG", "0123456789ABCDEF0123456789ABCDEFB5690EEEBB952194");
		for script in [
			String::from("exit 0"),
			String::from("echo '[GNUPG:] GOODSIG B5690EEEBB952194 GitHub <noreply@github.com>'"),
			format!("cat > /dev/null; printf '%s' '{stranger}'; exit 0"),
			String::from("head -c 100000 /dev/zero"),
			String::from("kill -9 $$"),
		] {
			sandbox.gpgv(&script);
			assert_eq!(sandbox.signatures_of(&folder, &commits), missing, "{script}");
		}
		assert_eq!(sandbox.gpgv_runs().len(), 10);
		// one that hangs is ended, and the next commit does not wait for it again
		sandbox.gpgv("sleep 600");
		let start = Instant::now();
		assert_eq!(sandbox.signatures_of(&folder, &commits), missing);
		assert!(start.elapsed() < Duration::from_secs(60));
		assert_eq!(sandbox.gpgv_runs().len(), 11);
		// what is no program at all is not started
		fs::remove_file(sandbox.root().join("gpgv")).expect("removed");
		fs::create_dir(sandbox.root().join("gpgv")).expect("a folder");
		assert_eq!(sandbox.signatures_of(&folder, &commits), missing);
		assert_eq!(sandbox.gpgv_runs().len(), 11);
		assert_eq!(sandbox.left_behind(), 0);
	}

	#[test]
	fn check_against_github_test_no_place_for_the_keys_takes_no_answer_of_git_away() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("unwritable", &[("file", b"1\n")]);
		let key = sandbox.key(&sandbox.root().join("keys"), "mine", "ed25519", "");
		let signers = AllowedSigners::new(sandbox.root().join("signers"));
		signers.add("me@example.invalid", &sandbox.key_text(&key)).expect("added");
		sandbox.configured_for_me("gpg.ssh.allowedSignersFile", signers.file());
		let mine = sandbox.signed_commit(&folder, Some(&key), "mine");
		let named = sandbox.telling(&folder, &["by github"]);
		sandbox.gpg_that_misses(GitHubKeys::SHORT[0]);
		sandbox.installed_gpgv();
		// a file stands where the folder for what passes through the app would be made
		fs::write(sandbox.root().join("downloads"), "").expect("written");
		let commits = [mine, named];
		let checked = smol::block_on(sandbox.open(&folder).signatures(&commits));
		let checked = checked.map(|checked| {
			let signatures = checked.into_iter().map(|(_, signature)| signature);
			signatures.collect::<Vec<_>>()
		});
		assert_eq!(
			checked,
			Ok(vec![Signature::Verified, Signature::KeyMissing]),
			"a commit that my own key signed has lost its tick"
		);
	}

	#[test]
	fn check_against_github_test_key_of_github_that_my_keyring_calls_revoked_stays_bad_and_never_reaches_gpgv() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("revoked", &[("file", b"1\n")]);
		sandbox.obedient_gnupg();
		let revoked = |verdict: &str, fingerprint: &str| {
			let short = &fingerprint[24..];
			let said = [
				format!("gpg: [GNUPG:] REVKEYSIG {short} GitHub <noreply@github.com>"),
				format!("gpg: [GNUPG:] {}", GitHubKeys::valid(fingerprint)),
			];
			let checked = GitHubKeys::good(verdict, fingerprint);
			let checked = checked.lines().map(|line| format!("gpgv: {line}"));
			let lines = [String::from("subject"), String::new()].into_iter();
			let lines = lines.chain(said).chain(checked).collect::<Vec<_>>();
			let lines = lines.iter().map(String::as_str).collect::<Vec<_>>();
			sandbox.telling(&folder, &lines)
		};
		// the gpgv of this test calls both signed by github once it is asked, as the real one does with a copy
		// of the keys from before the day on which github revoked one
		let current = revoked("GOODSIG", GitHubKeys::SIGNER);
		let old = revoked("EXPKEYSIG", GitHubKeys::OLD);
		// git has a letter of its own for both and names the whole key, so nothing but the rule keeps them
		// from gpgv
		for (commit, fingerprint) in [(&current, GitHubKeys::SIGNER), (&old, GitHubKeys::OLD)] {
			let options = ["log", "-1", "--format=%G? %GF"];
			let asked = Invocation::git(Effect::Reads, &folder, &options);
			let said = sandbox.run(asked.operand(commit).expect("a hash")).output;
			assert_eq!(String::from_utf8_lossy(&said), format!("R {fingerprint}\n"));
		}
		// a key of a stranger that only ends like the one of github is no other case
		let stranger = revoked("GOODSIG", "0123456789ABCDEF01234567B5690EEEBB952194");
		let commits = [&current, &old, &stranger];
		assert_eq!(sandbox.signatures_of(&folder, &commits), [Signature::Bad; 3]);
		// what my keyring knows about a key stands, in the list and in the words about one commit
		for commit in commits {
			let signed = smol::block_on(sandbox.open(&folder).signed_by(commit));
			let signed = signed.expect("an answer");
			assert_eq!(signed.signature, Signature::Bad);
			assert_eq!(
				signed.to_string(),
				"Bad. It doesn't match this commit, or its key was revoked or is trusted for something other than Git"
			);
		}
		assert_eq!(sandbox.gpgv_runs(), [""; 0]);
	}
}
