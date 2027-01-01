use {
	super::{message_images::MessageImages, session::Session},
	crate::vcs::Repository,
	gpui::{
		App, Entity, Global, IntoElement, ParentElement, Pixels, RenderImage, Styled, div, img, prelude::*, relative,
	},
	gpui_component::ActiveTheme,
	std::{
		collections::HashMap,
		ffi::OsStr,
		os::unix::ffi::OsStrExt,
		sync::{Arc, atomic::AtomicU64},
	},
};

/// the pictures that github has of the authors, shared by every view for as long as the app runs
#[derive(Default)]
pub(super) struct Avatars {
	/// by the address that a picture comes from, with nothing where it is on its way or can't be had
	known: HashMap<String, Option<Arc<RenderImage>>>,
	/// the addresses of those that i called off
	stopped: Vec<String>,
}

impl Global for Avatars {}

impl Avatars {
	/// how many pixels a picture has at most, which are the ones that the addresses ask for
	/// for somebody it doesn't know github sends a pattern, which is always larger, and a pattern is no picture
	const PIXELS: u64 = 80 * 80;

	/// where github has the picture of the person with this email
	fn address(email: &OsStr) -> Option<String> {
		let email = email.as_bytes();
		if email.is_empty() {
			return None;
		}
		// github gives out such an email to everybody who doesn't want to show the real one
		let login = email.strip_suffix(b"@users.noreply.github.com");
		let mut parts = login.unwrap_or_default().split(|byte| *byte == b'+');
		Some(match (parts.next().unwrap_or_default(), parts.next()) {
			(id, Some(_)) if !id.is_empty() && id.iter().all(u8::is_ascii_digit) => {
				format!("https://avatars.githubusercontent.com/u/{}?s=80", Self::encoded(id))
			}
			(login, None) if !login.is_empty() => {
				format!("https://github.com/{}.png?size=80", Self::encoded(login))
			}
			_ => format!("https://avatars.githubusercontent.com/u/e?email={}&s=80", Self::encoded(email)),
		})
	}

	/// text from a commit as a part of an address, where it can't be read as anything else
	fn encoded(text: &[u8]) -> String {
		let signs = text.iter().map(|byte| match byte {
			b'-' | b'.' | b'_' | b'~' => String::from(char::from(*byte)),
			byte if byte.is_ascii_alphanumeric() => String::from(char::from(*byte)),
			byte => format!("%{byte:02X}"),
		});
		signs.collect()
	}

	/// the picture of a person, which is asked for once, when it is drawn for the first time
	/// a repository that waits for my word about its programs has no references yet, and asks for nobody
	fn known(email: &OsStr, session: &Entity<Session>, cx: &mut App) -> Option<Arc<RenderImage>> {
		let session = session.read(cx);
		session.references.ready()?;
		let repository = session.details.clone();
		Self::at(Self::address(email)?, &repository, cx)
	}

	/// the picture that stands at an address, which is asked for once, when it is drawn for the first time, and
	/// fetched and drawn in the folder of a repository
	pub fn at(address: String, repository: &Repository, cx: &mut App) -> Option<Arc<RenderImage>> {
		let known = cx.try_global::<Self>();
		if let Some(image) = known.and_then(|avatars| avatars.known.get(&address)) {
			return image.clone();
		}
		let (asking, renderer) = (repository.clone(), cx.svg_renderer());
		let asked = address.clone();
		let image = cx.background_spawn(repository.runner().until_stopped(async move {
			let bytes = asking.runner().avatar(asking.folder(), &asked).await?;
			let left = AtomicU64::new(Self::PIXELS);
			let format = MessageImages::format(&bytes)?;
			MessageImages::decode(&asking, format, bytes, renderer, &left).await
		}));
		let avatars = cx.default_global::<Self>();
		avatars.known.insert(address.clone(), None);
		cx.spawn(async move |cx| match image.await {
			Some(Some(image)) => cx.update(|cx| {
				let avatars = cx.default_global::<Self>();
				avatars.known.insert(address, Some(image));
			}),
			Some(None) => {}
			None => cx.update(|cx| cx.default_global::<Self>().stopped.push(address)),
		})
		.detach();
		None
	}

	/// has the pictures that i called off fetched when they are next drawn
	pub fn ask_again(cx: &mut App) {
		// whoever shows pictures is drawn again after every change
		if cx.try_global::<Self>().is_some_and(|avatars| !avatars.stopped.is_empty()) {
			let Self { known, stopped } = cx.default_global::<Self>();
			for address in stopped.drain(..) {
				known.remove(&address);
			}
		}
	}

	/// the picture of a person as a square of this size, and a plain figure as long as there is none
	pub fn square(email: &OsStr, size: Pixels, session: &Entity<Session>, cx: &mut App) -> impl IntoElement + use<> {
		let image = Self::known(email, session, cx);
		let theme = cx.theme();
		let square = div()
			.debug_selector(|| format!("avatar {}", f32::from(size)))
			.flex_none()
			.relative()
			.size(size)
			.overflow_hidden()
			.bg(theme.background);
		match image {
			Some(image) => square.child(img(image).size_full()),
			None => {
				let part = || div().absolute().rounded_full().bg(theme.background);
				let figure = div()
					.size_full()
					.bg(theme.muted_foreground.opacity(0.35))
					.child(part().left(relative(0.3)).top(relative(0.17)).size(size * 0.4))
					.child(part().left(relative(0.12)).top(relative(0.65)).size(size * 0.76));
				square.child(figure)
			}
		}
	}
}

#[cfg(test)]
mod tests {
	use {
		super::Avatars,
		crate::{
			command::{Effect, Invocation},
			sandbox::Sandbox,
			ui::{
				history::History,
				preferences::Preferences,
				session::{Loaded, Session},
			},
		},
		gpui::{AppContext, TestAppContext, VisualTestContext, px, size},
		std::{
			collections::HashMap,
			ffi::{OsStr, OsString},
			fs,
			os::unix::ffi::OsStringExt,
			path::Path,
			process::Command,
			thread,
			time::{Duration, Instant},
		},
	};

	impl Avatars {
		/// the addresses that were asked for by the time a history is drawn, and whether a picture came of each
		fn asked(sandbox: &Sandbox, cx: &mut VisualTestContext) -> Vec<(String, bool)> {
			let known = cx.update(|_, cx| {
				let avatars = cx.try_global::<Self>();
				let known = avatars.into_iter().flat_map(|avatars| &avatars.known);
				let known = known.map(|(address, image)| (address.clone(), image.is_some()));
				known.collect::<HashMap<_, _>>()
			});
			let commands = sandbox.entries().into_iter();
			let commands = commands.filter(|entry| entry.command.starts_with("curl "));
			let asked = commands.map(|entry| {
				assert_eq!(entry.effect, Effect::Reads);
				let (_, address) = entry.command.rsplit_once(' ').expect("an address");
				let address = String::from(address.trim_matches('\''));
				let has_picture = known.get(&address).copied().unwrap_or_default();
				(address, has_picture)
			});
			let mut asked = asked.collect::<Vec<_>>();
			asked.sort();
			asked
		}

		/// draws a history until this was asked for and every answer is on the disk, where the next start looks for
		/// it, and a while longer, in which one too many would show up
		fn check(sandbox: &Sandbox, folder: &Path, expected: &[(String, bool)]) {
			let mut app = TestAppContext::single();
			let (_, mut cx) = History::in_window(sandbox, folder, &mut app);
			let began = Instant::now();
			loop {
				cx.run_until_parked();
				let asked = Self::asked(sandbox, &mut cx);
				let kept = sandbox.kept_avatars();
				let is_kept = kept.len() == expected.len() && kept.iter().all(|file| file.extension().is_none());
				let waited = began.elapsed();
				if waited > Duration::from_millis(500) && asked == expected && is_kept {
					break;
				}
				assert!(waited < Duration::from_secs(20), "{asked:?} {kept:?}");
				thread::sleep(Duration::from_millis(5));
			}
		}
	}

	#[test]
	fn address_test_email_from_github_leads_to_its_person_and_nothing_in_a_commit_changes_the_address() {
		let by_email = "https://avatars.githubusercontent.com/u/e?email=";
		for (email, expected) in [
			(
				"49699333+dependabot[bot]@users.noreply.github.com",
				String::from("https://avatars.githubusercontent.com/u/49699333?s=80"),
			),
			("ada-l@users.noreply.github.com", String::from("https://github.com/ada-l.png?size=80")),
			("a/../b?c#d&e@users.noreply.github.com", String::from("https://github.com/a%2F..%2Fb%3Fc%23d%26e.png?size=80")),
			("Ada.L+git@example.org", format!("{by_email}Ada.L%2Bgit%40example.org&s=80")),
			("x&s=9000", format!("{by_email}x%26s%3D9000&s=80")),
			// no number and no name
			("x1+ada@users.noreply.github.com", format!("{by_email}x1%2Bada%40users.noreply.github.com&s=80")),
			("@users.noreply.github.com", format!("{by_email}%40users.noreply.github.com&s=80")),
			(
				"1+a@users.noreply.github.com.example.org",
				format!("{by_email}1%2Ba%40users.noreply.github.com.example.org&s=80"),
			),
			("z\u{f6}", format!("{by_email}z%C3%B6&s=80")),
		] {
			let address = Avatars::address(OsStr::new(email));
			assert_eq!(address, Some(expected), "{email}");
		}
		let no_text = OsString::from_vec(b"\xff\n".to_vec());
		assert_eq!(Avatars::address(&no_text), Some(format!("{by_email}%FF%0A&s=80")));
		assert_eq!(Avatars::address(OsStr::new("")), None);
	}

	#[test]
	fn known_test_each_person_is_asked_for_once_in_a_repository_without_any_remote() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("people");
		for (number, email) in ["1+a", "2+b", "1+a", "gone", "1+a"].into_iter().enumerate() {
			let commit = Invocation::git(Effect::Writes, &folder, &["commit", "--quiet", "--allow-empty"]);
			let commit = commit
				.option("--author", format!("a <{email}@users.noreply.github.com>"))
				.option("--message", number.to_string());
			assert!(sandbox.run(commit).succeeded());
		}
		let icon = Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/icon.png");
		// a picture in the size that was asked for, and the larger pattern that github sends for a stranger
		for (name, side) in [("1", "80"), ("2", "420")] {
			let made = Command::new("sips")
				.args(["--resampleHeightWidth", side, side])
				.args([&icon, Path::new("--out"), &sandbox.root().join(name)])
				.output();
			assert!(made.expect("sips runs").status.success());
		}
		sandbox.set_curl(
			r#"while [ "$1" != --output ]; do shift; done
cd "$(dirname "$0")"
case "$4" in
	*/u/1?s=80) cp 1 "$2";;
	*/u/2?s=80) cp 2 "$2";;
	*) echo 'curl: (22) The requested URL returned error: 404' >&2; exit 22;;
esac"#,
		);
		let person = |number: u8| format!("https://avatars.githubusercontent.com/u/{number}?s=80");
		let expected =
			[(person(1), true), (person(2), false), (String::from("https://github.com/gone.png?size=80"), false)];
		Avatars::check(&sandbox, &folder, &expected);
		// the next start asks for none of them again
		fs::remove_file(sandbox.root().join("curl")).expect("removed");
		Avatars::check(&sandbox, &folder, &expected);
	}

	#[test]
	fn ask_again_test_pictures_that_i_called_off_come_back_with_a_scroll_and_not_with_every_drawing() {
		let sandbox = Sandbox::new();
		let folder = sandbox.repository("many people");
		for number in 0..20 {
			let commit = Invocation::git(Effect::Writes, &folder, &["commit", "--quiet", "--allow-empty"]);
			let commit = commit
				.option("--author", format!("a <{number}+a@users.noreply.github.com>"))
				.option("--message", number.to_string());
			assert!(sandbox.run(commit).succeeded());
		}
		sandbox.set_curl(&Sandbox::waits_while(":"));
		let mut app = TestAppContext::single();
		let (history, mut cx) = History::in_window(&sandbox, &folder, &mut app);
		let requests = |cx: &mut VisualTestContext| Avatars::asked(&sandbox, cx).len();
		let stopped = |cx: &mut VisualTestContext| {
			cx.run_until_parked();
			cx.update(|_, cx| cx.try_global::<Avatars>().map_or(0, |avatars| avatars.stopped.len()))
		};
		// a commit that was stopped too would be read again with the next refresh, which counts as asking again
		Preferences::until(&mut cx, |cx| history.read_with(cx, |history, cx| history.changeset().read(cx).is_read()));
		// the others wait until one of the first is through
		Preferences::until(&mut cx, |cx| requests(cx) == 4);
		sandbox.runner().stop_details(&folder);
		Preferences::until(&mut cx, |cx| stopped(cx) > 4);
		for _ in 0..5 {
			history.update(&mut cx, |_, cx| cx.notify());
			cx.run_until_parked();
			thread::sleep(Duration::from_millis(20));
		}
		assert_eq!(requests(&mut cx), 4);
		// fewer rows are in sight, as after a scroll other ones are
		cx.simulate_resize(size(px(1000.), px(400.)));
		Preferences::until(&mut cx, |cx| requests(cx) == 8);
		assert_eq!(stopped(&mut cx), 0);
	}

	#[test]
	fn known_test_repository_that_waits_for_a_word_about_its_programs_asks_for_nobody() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("planted", &[("file", b"1\n")]);
		let repository = sandbox.open(&folder);
		sandbox.set(&folder, "filter.planted.clean", "evil");
		let mut app = TestAppContext::single();
		let cx = app.add_empty_window();
		let session = cx.update(|_, cx| cx.new(|cx| Session::new(repository, cx)));
		let began = Instant::now();
		while !{
			cx.run_until_parked();
			session.read_with(cx, |session, _| matches!(session.references, Loaded::Failed(_)))
		} {
			assert!(began.elapsed() < Duration::from_secs(20), "never refused");
			thread::sleep(Duration::from_millis(5));
		}
		cx.update(|_, cx| {
			assert!(Avatars::known(OsStr::new("a@example.org"), &session, cx).is_none());
			assert!(cx.try_global::<Avatars>().is_none());
		});
	}
}
