use {
	super::{open_menu::OpenMenu, own_settings::OwnSettingsChanged},
	crate::{
		git::GitError,
		vcs::{Repository, Signature},
	},
	gpui::{
		App, AppContext, Context, Entity, Hsla, IntoElement, ParentElement, Role, SharedString, Styled, Task, div,
		prelude::*,
	},
	gpui_component::{ActiveTheme, Icon, Sizable},
	gpui_kit_assets::IconName,
	std::collections::HashMap,
};

/// why a commit has the sign that it has, once git was asked
struct Reason {
	/// the words, and the key where one is known
	words: Option<[SharedString; 2]>,
	_asking: Task<()>,
}

/// what git said about the commits that it was asked about, each by its hash
type Checked = Result<Vec<(String, Signature)>, GitError>;

/// what the signatures of the commits in one repository are worth, until the allowed signers change
/// each open repository has its own, because another one can have other words under the same hash
pub struct Signatures {
	repository: Repository,
	/// by the hash of the commit, with nothing where git could not say it
	known: HashMap<String, Option<Signature>>,
	/// the commits that were in sight last and are not known yet
	wanted: Vec<String>,
	/// one check at a time, because each starts a program for every commit that is signed
	checking: Option<Task<()>>,
	reasons: HashMap<String, Reason>,
	/// the commits whose check i called off
	stopped: Vec<String>,
}

impl Signatures {
	pub fn new(repository: Repository, cx: &mut App) -> Entity<Self> {
		cx.new(|cx| {
			// another key can count now
			cx.observe_global::<OwnSettingsChanged>(Self::forget).detach();
			Self {
				repository,
				known: HashMap::new(),
				wanted: Vec::new(),
				checking: None,
				reasons: HashMap::new(),
				stopped: Vec::new(),
			}
		})
	}

	/// has everything checked again when it is next drawn
	/// what is on its way was asked under the old rules, and is dropped with it
	pub fn forget(&mut self, cx: &mut Context<Self>) {
		self.known.clear();
		self.wanted.clear();
		self.checking = None;
		self.reasons.clear();
		self.stopped.clear();
		cx.notify();
	}

	/// has the checks that i called off done when they are next drawn
	pub fn ask_again(&mut self, cx: &mut Context<Self>) {
		for commit in self.stopped.drain(..) {
			self.known.remove(&commit);
			self.reasons.remove(&commit);
			cx.notify();
		}
	}

	/// asks away from the window about the commits that are in sight, as far as nobody asked before
	/// the ones that were in sight before and have not had their turn yet are not waited for
	pub fn look_at<'commits>(&mut self, commits: impl Iterator<Item = &'commits String>, cx: &mut Context<Self>) {
		let new = commits.filter(|commit| !self.known.contains_key(*commit));
		self.wanted = new.cloned().collect();
		if self.wanted.is_empty() || !self.checking.as_ref().is_none_or(Task::is_ready) {
			return;
		}
		self.checking = Some(cx.spawn(async move |this, cx| {
			// the repository may be closed by now
			while let Ok(Some(checking)) = this.update(cx, |this, cx| this.check(cx)) {
				let (asked, checked) = checking.await;
				this.update(cx, |this, cx| this.take_in(asked, checked, cx)).ok();
			}
		}));
	}

	/// asks git about the commits that are wanted, and nothing where none are
	fn check(&self, cx: &Context<Self>) -> Option<Task<(Vec<String>, Option<Checked>)>> {
		if self.wanted.is_empty() {
			return None;
		}
		let (repository, asked) = (self.repository.clone(), self.wanted.clone());
		Some(cx.background_spawn(async move {
			let checked = repository.runner().until_stopped(repository.signatures(&asked)).await;
			(asked, checked)
		}))
	}

	/// a commit that git could not say anything about is not asked about again, or it would be forever
	/// what i called off waits together with the rows that were next, or those would go on right away
	fn take_in(&mut self, mut asked: Vec<String>, checked: Option<Checked>, cx: &mut Context<Self>) {
		if checked.is_none() {
			asked.append(&mut self.wanted);
			self.stopped.extend_from_slice(&asked);
		}
		let nothing = asked.into_iter().map(|commit| (commit, None));
		self.known.extend(nothing);
		let checked = checked.into_iter().flatten().flatten();
		self.known.extend(checked.map(|(commit, signature)| (commit, Some(signature))));
		// other rows can have come into sight meanwhile
		self.wanted.retain(|commit| !self.known.contains_key(commit));
		cx.notify();
	}

	/// the sign of a commit, and nothing for one that is not signed or not checked yet
	/// on the blue of a selected row all of them are white, and their shape tells them apart
	pub fn sign(&self, commit: &str, white: Option<Hsla>, cx: &App) -> Option<impl IntoElement + use<>> {
		let theme = cx.theme();
		let verified = (IconName::CircleCheck, theme.success);
		// every signature that nothing vouches for has the same gray sign, and the words say why
		let unverified = (IconName::CircleDashedCheck, theme.muted_foreground);
		let ((icon, color), words) = match (*self.known.get(commit)?)? {
			Signature::Verified => (verified, "Verified signature"),
			Signature::GitHub => (verified, "Verified, signed by GitHub"),
			Signature::OldGitHub => (unverified, "Signed with GitHub's old key"),
			Signature::KeyMissing => (unverified, "Signed, can't be checked"),
			Signature::Expired => (unverified, "Signed, expired"),
			Signature::Unverified | Signature::Replaced => (unverified, "Signed, not verified"),
			Signature::Bad => ((IconName::CircleX, theme.danger), "Bad signature"),
			Signature::Unsigned => return None,
		};
		Some(
			div()
				.id("signature")
				.debug_selector(|| format!("{words} {commit}"))
				.role(Role::Image)
				.aria_label(words)
				.tooltip(OpenMenu::hint(words))
				.child(Icon::new(icon).small().text_color(white.unwrap_or(color))),
		)
	}

	/// what the details say about the signature of a commit, which is asked for once, when it is drawn for the first
	/// time, and nothing for a commit that is not signed
	pub fn reason(&mut self, commit: &str, cx: &mut Context<Self>) -> Option<[SharedString; 2]> {
		if let Some(reason) = self.reasons.get(commit) {
			return reason.words.clone();
		}
		let (repository, commit) = (self.repository.clone(), String::from(commit));
		let asked = commit.clone();
		let signed =
			cx.background_spawn(async move { repository.runner().until_stopped(repository.signed_by(&asked)).await });
		let answered = commit.clone();
		let asking = cx.spawn(async move |this, cx| {
			let Some(signed) = signed.await else {
				this.update(cx, |this, _| this.stopped.push(answered)).ok();
				return;
			};
			let words = match signed {
				Ok(signed) if signed.signature == Signature::Unsigned => return,
				Ok(signed) => [signed.to_string(), signed.key],
				Err(error) => [format!("Couldn't be checked. {error}"), String::new()],
			};
			// the repository may be closed by now
			this
				.update(cx, |this, cx| {
					if let Some(reason) = this.reasons.get_mut(&answered) {
						reason.words = Some(words.map(SharedString::from));
						cx.notify();
					}
				})
				.ok();
		});
		let reason = Reason { words: None, _asking: asking };
		self.reasons.insert(commit, reason);
		None
	}
}

#[cfg(test)]
mod tests {
	use {
		super::Signatures,
		crate::{
			git::AllowedSigners,
			sandbox::Sandbox,
			ui::{history::History, own_settings::OwnSettingsChanged, preferences::Preferences},
			vcs::Signature,
		},
		gpui::{Context, Entity, TestAppContext, VisualTestContext},
		std::{
			fs,
			path::{Path, PathBuf},
			thread,
			time::Duration,
		},
	};

	impl Signatures {
		/// what the row of a commit knows once it was drawn, where the commit is only checked if it was forgotten
		#[track_caller]
		pub fn drawn(this: &Entity<Self>, commit: &String, cx: &mut VisualTestContext) -> Option<Signature> {
			this.update(cx, |this, cx| this.look_at([commit].into_iter(), cx));
			Self::settle(this, cx);
			Self::known(this, commit, cx)
		}

		/// waits until something was checked and nothing is left to check
		#[track_caller]
		fn settle(this: &Entity<Self>, cx: &mut VisualTestContext) {
			Preferences::until(cx, |cx| this.read_with(cx, |this, _| !this.known.is_empty() && this.wanted.is_empty()));
		}

		/// what is still to be checked once these rows were drawn
		fn wanted(&mut self, commits: &[String], cx: &mut Context<Self>) -> Vec<String> {
			self.look_at(commits.iter(), cx);
			self.wanted.clone()
		}

		fn known(this: &Entity<Self>, commit: &str, cx: &VisualTestContext) -> Option<Signature> {
			this.read_with(cx, |this, _| *this.known.get(commit)?)
		}

		/// how many commits were checked
		fn count(this: &Entity<Self>, cx: &VisualTestContext) -> usize {
			this.read_with(cx, |this, _| this.known.len())
		}
	}

	impl Sandbox {
		/// how often git was asked to check signatures
		fn checks(&self) -> usize {
			let entries = self.entries();
			entries.iter().filter(|entry| entry.command.contains("%H%x00%G?")).count()
		}

		/// a repository with a long history, where the newest commits are signed by me, by somebody and by nobody
		pub fn signed(&self, folder: &Path) -> [String; 3] {
			let keys = self.root().join("keys");
			let mine = self.key(&keys, "mine", "ed25519", "");
			let other = self.key(&keys, "other", "ed25519", "");
			let signers = AllowedSigners::new(self.root().join("signers"));
			signers.add("me@example.invalid", &self.key_text(&mine)).expect("added");
			self.configured_for_me("gpg.ssh.allowedSignersFile", signers.file());
			for number in 0..40 {
				self.commit(folder, "file", &number.to_string());
			}
			[Some(&mine), Some(&other), None].map(|key| self.signed_commit(folder, key.map(PathBuf::as_path), "signed"))
		}

		/// has git show words in the place of a signed commit that nobody signed
		fn replace_with_planted_words(&self, folder: &Path, signed: &str) {
			let planted = self.rewritten(folder, signed, |stored| {
				let (headers, _) = stored.split_once("\n\n").expect("a message");
				let headers = headers.split("\ngpgsig").next().expect("headers");
				format!("{headers}\n\nplanted words\n")
			});
			let named = folder.join(".git/refs/replace");
			fs::create_dir_all(&named).expect("a folder");
			fs::write(named.join(signed), format!("{planted}\n")).expect("written");
		}
	}

	#[test]
	fn look_at_test_each_commit_in_sight_is_checked_once_and_again_when_other_keys_count() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("signs", &[("file", b"start\n")]);
		let [mine, other, unsigned] = sandbox.signed(&folder);
		let mut app = TestAppContext::single();
		let (history, mut cx) = History::in_window(&sandbox, &folder, &mut app);
		let signatures = History::signatures(&history, &cx);
		Signatures::settle(&signatures, &mut cx);
		let known = |commit: &str, cx: &VisualTestContext| Signatures::known(&signatures, commit, cx);
		assert_eq!(known(&mine, &cx), Some(Signature::Verified));
		assert_eq!(known(&other, &cx), Some(Signature::Unverified));
		assert_eq!(known(&unsigned, &cx), Some(Signature::Unsigned));
		// far fewer than there are, because the rest is out of sight
		let checked = Signatures::count(&signatures, &cx);
		assert!((3..30).contains(&checked), "{checked}");
		let checks = sandbox.checks();
		for _ in 0..3 {
			cx.update(|window, _| window.refresh());
			cx.run_until_parked();
		}
		assert_eq!(sandbox.checks(), checks);
		// my key no longer counts, and the row says so without being asked
		sandbox.configured_for_me("gpg.ssh.allowedSignersFile", sandbox.root().join("nobody"));
		cx.update(|_, cx| cx.set_global(OwnSettingsChanged));
		Preferences::until(&mut cx, |cx| known(&mine, cx) == Some(Signature::Unverified));
	}

	#[test]
	fn ask_again_test_checks_that_i_called_off_wait_for_a_word_together_with_the_ones_behind_them() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("called off", &[("file", b"start\n")]);
		let mut app = TestAppContext::single();
		let (history, mut cx) = History::in_window(&sandbox, &folder, &mut app);
		let signatures = History::signatures(&history, &cx);
		Signatures::settle(&signatures, &mut cx);
		let commits = ["1", "2"].map(|sign| sign.repeat(40));
		signatures.update(&mut cx, |signatures, cx| {
			// the second one came into sight while the first was checked
			signatures.wanted = vec![commits[1].clone()];
			signatures.take_in(vec![commits[0].clone()], None, cx);
			for _ in 0..2 {
				assert!(signatures.wanted(&commits, cx).is_empty());
			}
			signatures.ask_again(cx);
			assert_eq!(signatures.wanted(&commits, cx), commits);
		});
	}

	#[test]
	fn sign_test_each_reason_has_its_own_words_and_only_what_was_checked_says_verified() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("reasons", &[("file", b"start\n")]);
		sandbox.obedient_gnupg();
		let (current, old) = ("968479A1AFF927E37D1A566BB5690EEEBB952194", "5DE3E0509C47EA3CF04A42D34AEE18F83AFDEB23");
		// what git hears from a gpg without the key, and what the app hears from gpgv, which has the keys of github
		let telling = |gpg: &str, gpgv: &str, fingerprint: &str| {
			let lines = [
				String::from("subject"),
				String::new(),
				format!("gpg: [GNUPG:] {gpg}"),
				format!("gpgv: [GNUPG:] {gpgv} GitHub <noreply@github.com>"),
				format!("gpgv: [GNUPG:] VALIDSIG {fingerprint} 2026-11-01 1 0 4 0 1 8 00 {fingerprint}"),
			];
			sandbox.telling(&folder, &lines.each_ref().map(|line| &line[..]))
		};
		let missing = "ERRSIG B5690EEEBB952194 1 8 00 1700000000 9 -";
		let named = "B5690EEEBB952194 GitHub <noreply@github.com>";
		let commits = [
			(
				telling(missing, "GOODSIG B5690EEEBB952194", current),
				"Verified, signed by GitHub",
				"Verified, signed by GitHub",
			),
			(
				telling(missing, "EXPKEYSIG 4AEE18F83AFDEB23", old),
				"Signed with GitHub's old key",
				"Not verified. Signed with the key GitHub used until January 2024. GitHub replaced it because the private key may have leaked",
			),
			(
				telling(missing, "BADSIG B5690EEEBB952194", current),
				"Bad signature",
				"Bad. It doesn't match this commit, or its key was revoked or is trusted for something other than Git",
			),
			// a key of a stranger that calls itself github, and gets a good word from nobody
			(
				telling(missing, "GOODSIG B5690EEEBB952194", "0123456789ABCDEF0123456789ABCDEFB5690EEEBB952194"),
				"Signed, can't be checked",
				"Not verified. The key that signed this isn't on this Mac, or GPG can't check this kind of signature",
			),
			(
				telling(&format!("EXPKEYSIG {named}"), "GOODSIG B5690EEEBB952194", current),
				"Signed, expired",
				"Not verified. The signature checks out, but it or its key has expired. The key claims to be GitHub <noreply@github.com>",
			),
			(
				telling(&format!("GOODSIG {named}"), "GOODSIG B5690EEEBB952194", current),
				"Signed, not verified",
				"Not verified. The signature checks out, but you haven't confirmed whose key this is. It claims to be GitHub <noreply@github.com>",
			),
		];
		let mut app = TestAppContext::single();
		let (history, mut cx) = History::in_window(&sandbox, &folder, &mut app);
		let signatures = History::signatures(&history, &cx);
		Signatures::settle(&signatures, &mut cx);
		cx.update(|window, _| window.refresh());
		cx.run_until_parked();
		for (commit, hover, details) in commits {
			let sign = cx.debug_bounds(format!("{hover} {commit}").leak());
			assert!(sign.is_some(), "{hover}");
			let reason = |cx: &mut VisualTestContext| signatures.update(cx, |signatures, cx| signatures.reason(&commit, cx));
			Preferences::until(&mut cx, |cx| reason(cx).is_some());
			let [words, _] = reason(&mut cx).expect("words");
			assert_eq!(words, details);
		}
	}

	#[test]
	fn look_at_test_repository_that_git_can_not_ask_is_not_asked_forever() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("breaks", &[("file", b"start\n")]);
		sandbox.signed(&folder);
		let mut app = TestAppContext::single();
		let (history, mut cx) = History::in_window(&sandbox, &folder, &mut app);
		// a program that the config names from now on is a reason to check nothing
		sandbox.set(&folder, "gpg.ssh.program", "/planted");
		let signatures = History::signatures(&history, &cx);
		signatures.update(&mut cx, Signatures::forget);
		Signatures::settle(&signatures, &mut cx);
		// what the details still read comes to an end, and drawing it again and again asks nothing new
		Preferences::until(&mut cx, |cx| {
			let runs = sandbox.entries().len();
			history.update(cx, |_, cx| cx.notify());
			cx.run_until_parked();
			thread::sleep(Duration::from_millis(300));
			sandbox.entries().len() == runs
		});
	}

	#[test]
	fn look_at_test_words_that_nobody_signed_get_no_tick_from_the_commit_that_they_replace() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("replaced", &[("file", b"start\n")]);
		sandbox.signed(&folder);
		let mine = sandbox.root().join("keys/mine.pub");
		let signed = sandbox.signed_commit(&folder, Some(&mine), "what i signed");
		sandbox.replace_with_planted_words(&folder, &signed);
		let shown = smol::block_on(sandbox.open(&folder).history(0, 1)).expect("a history");
		assert_eq!(shown[0].hash, signed);
		assert_eq!(shown[0].subject, "planted words");
		let mut app = TestAppContext::single();
		let (history, mut cx) = History::in_window(&sandbox, &folder, &mut app);
		let signatures = History::signatures(&history, &cx);
		Signatures::settle(&signatures, &mut cx);
		let sign = Signatures::known(&signatures, &signed, &cx);
		assert_eq!(sign, Some(Signature::Replaced));
	}

	#[test]
	fn look_at_test_tick_of_a_commit_in_one_repository_says_nothing_about_another_one() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("mine", &[("file", b"start\n")]);
		let [signed, _, _] = sandbox.signed(&folder);
		let other = sandbox.root().join("other");
		let copied = ["clone", "--quiet", "--local", "mine", "other"];
		sandbox.git(sandbox.root(), &copied);
		// the same hash shows words there that nobody signed
		sandbox.replace_with_planted_words(&other, &signed);
		let mut app = TestAppContext::single();
		let signs = [folder, other].map(|folder| {
			let (history, mut cx) = History::in_window(&sandbox, &folder, &mut app);
			let signatures = History::signatures(&history, &cx);
			Signatures::settle(&signatures, &mut cx);
			Signatures::known(&signatures, &signed, &cx)
		});
		assert_eq!(signs, [Signature::Verified, Signature::Replaced].map(Some));
	}

	#[test]
	fn look_at_test_rows_that_were_scrolled_past_do_not_hold_up_the_ones_in_sight() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("long", &[("file", b"start\n")]);
		for number in 0..400 {
			sandbox.signed_commit(&folder, None, &number.to_string());
		}
		let mut app = TestAppContext::single();
		let (history, mut cx) = History::in_window(&sandbox, &folder, &mut app);
		let signatures = History::signatures(&history, &cx);
		Signatures::settle(&signatures, &mut cx);
		let in_sight = Signatures::count(&signatures, &cx);
		// the frames of one quick movement over the whole list, faster than any answer
		let commits = smol::block_on(sandbox.open(&folder).history(0, 1000)).expect("a history");
		let commits = commits.into_iter().map(|commit| commit.hash);
		let commits = commits.collect::<Vec<_>>();
		signatures.update(&mut cx, |signatures, cx| {
			for frame in commits.chunks(in_sight) {
				signatures.look_at(frame.iter(), cx);
			}
		});
		Signatures::settle(&signatures, &mut cx);
		let known = Signatures::count(&signatures, &cx);
		assert!(known <= 4 * in_sight, "{known} were checked, where {in_sight} are in sight");
	}
}
