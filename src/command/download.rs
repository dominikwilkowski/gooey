use {
	super::{Effect, Invocation, Program, Runner},
	std::{
		fs::{self, DirBuilder},
		io,
		os::unix::fs::DirBuilderExt,
		path::{Path, PathBuf},
		process,
		sync::atomic::{AtomicU64, Ordering},
		time::Duration,
	},
};

/// why nothing came of a download
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DownloadError {
	/// the server answered that nothing stands at the address
	NotThere,
	/// anything else, such as no network, which can be over the next time
	Failed,
}

/// a file on its way through the disk, because what a command prints goes into the activity log
/// it has a folder of its own, which goes with it, also when what fills it is called off halfway
pub(crate) struct Passage {
	folder: PathBuf,
}

impl Passage {
	/// the largest file that is fetched or shown as an image, in bytes
	pub(crate) const LIMIT: usize = 10 * 1024 * 1024;

	fn within(folder: &Path) -> io::Result<Self> {
		static NEXT: AtomicU64 = AtomicU64::new(0);
		let number = NEXT.fetch_add(1, Ordering::Relaxed);
		let folder = folder.join(format!("{}-{number}", process::id()));
		DirBuilder::new().recursive(true).mode(0o700).create(&folder)?;
		Ok(Self { folder })
	}

	pub(crate) fn folder(&self) -> &Path {
		&self.folder
	}

	/// the file that a download goes into
	pub(crate) fn file(&self) -> PathBuf {
		self.folder.join("file")
	}

	/// what a program wrote, unless that is nothing or too much, which is asked for first and never read
	fn read(file: &Path) -> Option<Vec<u8>> {
		let size = fs::metadata(file).ok()?.len();
		(1..=Self::LIMIT as u64).contains(&size).then(|| fs::read(file).ok())?
	}
}

impl Drop for Passage {
	fn drop(&mut self) {
		// what can't be removed now goes when the app starts again
		fs::remove_dir_all(&self.folder).ok();
	}
}

impl Runner {
	/// a new folder of the app that a file can pass through
	pub(crate) fn passage(&self) -> io::Result<Passage> {
		Passage::within(&self.downloads())
	}

	/// the folder of the app that files pass through
	fn downloads(&self) -> PathBuf {
		self.log.folder.with_file_name("downloads")
	}

	/// removes what a crash left behind, and what is too old in the caches
	pub fn clear_downloads(&self) {
		// usually there is nothing to remove
		fs::remove_dir_all(self.downloads()).ok();
		self.clear_caches();
	}

	/// what stands at an address of the web, where the activity log explains a failure
	pub async fn download(&self, folder: &Path, address: &str) -> Result<Vec<u8>, DownloadError> {
		let download = self.fetch(folder, address, Passage::LIMIT, Duration::from_secs(30)).await?;
		Passage::read(&download.file()).ok_or(DownloadError::Failed)
	}

	/// the same as a file, of up to so many bytes and for up to that long
	/// a download that is no longer waited for ends, and leaves nothing on the disk
	pub(crate) async fn fetch(
		&self,
		folder: &Path,
		address: &str,
		limit: usize,
		patience: Duration,
	) -> Result<Passage, DownloadError> {
		/// only from the web, also after a redirect, without my config, a name or a password, and never for long
		const OPTIONS: [&str; 15] = [
			// curl only listens to this one as the first
			"-q",
			"--silent",
			"--show-error",
			"--fail",
			"--globoff",
			"--disallow-username-in-url",
			"--proto",
			"=http,https",
			"--proto-redir",
			"=http,https",
			"--location",
			"--max-redirs",
			"5",
			"--connect-timeout",
			"10",
		];
		/// how curl says that nothing stands at an address, whatever the language of the system
		const NOT_THERE: &[u8] = b"error: 404";
		let failed = DownloadError::Failed;
		let download = Passage::within(&self.downloads()).map_err(|_| failed)?;
		let fetch = Invocation::tool(Program::Curl, Effect::Reads, folder, &OPTIONS)
			.option("--max-time", patience.as_secs().to_string())
			.option("--max-filesize", limit.to_string())
			.option("--output", download.file())
			.option("--url", address);
		let outcome = self.run(fetch).await.map_err(|_| failed)?;
		let says = |words: &[u8]| outcome.errors.trim_ascii_end().ends_with(words);
		match outcome.succeeded() {
			true => Ok(download),
			false if says(NOT_THERE) => Err(DownloadError::NotThere),
			false => Err(failed),
		}
	}

	/// an svg of a stranger as a png
	/// another program draws it, because one that nests deep enough ends the program that does, and that one
	/// opens neither a file nor an address that the svg names
	/// an svg can ask for more work and memory than any mac has, and drawing it then never ends by itself, so it
	/// is ended once it takes too long
	pub async fn draw(&self, folder: &Path, svg: &[u8]) -> Option<Vec<u8>> {
		let passage = Passage::within(&self.downloads()).ok()?;
		let (file, png) = (
			// sips knows an svg by this name only
			passage.folder.join("image.svg"),
			passage.folder.join("image.png"),
		);
		fs::write(&file, svg).ok()?;
		let drawing = self.answer_in_time(Invocation::sips(folder, &file, &png));
		let outcome = drawing.await.ok()?;
		outcome.succeeded().then(|| Passage::read(&png))?
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{DownloadError, Passage, Runner},
		crate::{command::ActivityLog, sandbox::Sandbox},
		smol::{Timer, future},
		std::{
			fs,
			io::{BufRead, BufReader, Write},
			net::TcpListener,
			path::{Path, PathBuf},
			thread,
			time::Duration,
		},
	};

	impl Sandbox {
		fn downloaded(&self, address: &str) -> Option<Vec<u8>> {
			smol::block_on(self.runner().download(self.root(), address)).ok()
		}
	}

	/// a server on this mac that gives each request the next of its answers, and the requests it got
	struct Server;

	impl Server {
		fn answering(answers: Vec<Vec<u8>>) -> (String, thread::JoinHandle<Vec<String>>) {
			let listener = TcpListener::bind("127.0.0.1:0").expect("a free port");
			let address = listener.local_addr().expect("an address");
			let serving = thread::spawn(move || {
				let answered = answers.into_iter().map(|answer| {
					let (mut stream, _) = listener.accept().expect("a request");
					let lines = BufReader::new(stream.try_clone().expect("a stream")).lines();
					let lines = lines.map(|line| line.expect("a line"));
					let request = lines.take_while(|line| !line.is_empty());
					let request = request.collect::<Vec<_>>().join("\n");
					// curl hangs up in the middle of what is too large for it
					stream.write_all(&answer).ok();
					request
				});
				answered.collect::<Vec<_>>()
			});
			(format!("http://{address}"), serving)
		}
	}

	impl Runner {
		/// the real curl, which only ever talks to a server of the test
		const REAL_CURL: &'static str = "exec /usr/bin/curl \"$@\" --noproxy '*'";
	}

	#[test]
	fn download_test_curl_gets_the_address_as_a_value_and_only_the_web_within_limits() {
		let sandbox = Sandbox::new();
		sandbox.set_curl("exit 7");
		assert_eq!(sandbox.downloaded("https://a.example/-o?x=[1-9]&y={a,b}"), None);
		let entries = sandbox.entries();
		assert_eq!(entries.len(), 1);
		let (before, after) = entries[0].command.split_once(" --output ").expect("a file for the output");
		assert_eq!(
			before,
			"curl -q --silent --show-error --fail --globoff --disallow-username-in-url --proto =http,https --proto-redir =http,https --location --max-redirs 5 --connect-timeout 10 --max-time 30 --max-filesize 10485760"
				.replace("=http,https", "'=http,https'")
		);
		let (file, address) = after.split_once(" --url ").expect("an address");
		assert!(Path::new(file).starts_with(sandbox.root().join("downloads")));
		assert_eq!(address, "'https://a.example/-o?x=[1-9]&y={a,b}'");
	}

	#[test]
	fn download_test_bytes_reach_the_app_but_neither_the_log_nor_the_disk() {
		let sandbox = Sandbox::new();
		sandbox.set_curl("while [ \"$1\" != --output ]; do shift; done; printf 'PIXELS\\377' > \"$2\"");
		assert_eq!(sandbox.downloaded("https://a.example/b.png").as_deref(), Some(&b"PIXELS\xff"[..]));
		assert!(!sandbox.log_holds(b"PIXELS"));
		assert_eq!(sandbox.left_behind(), 0);
	}

	#[test]
	fn download_test_half_a_file_and_one_that_is_too_large_are_nothing() {
		let write = "while [ \"$1\" != --output ]; do shift; done; head -c";
		for (script, expected) in [
			(format!("{write} 10 /dev/zero > \"$2\"; exit 28"), None),
			(format!("{write} 10485761 /dev/zero > \"$2\""), None),
			(format!("{write} 10485760 /dev/zero > \"$2\""), Some(10_485_760)),
			// a curl that ends well without having written a file
			(String::from("exit 0"), None),
			// an answer without a body, for which curl writes a file with nothing in it
			(String::from("while [ \"$1\" != --output ]; do shift; done; : > \"$2\""), None),
		] {
			let sandbox = Sandbox::new();
			sandbox.set_curl(&script);
			let bytes = sandbox.downloaded("https://a.example/b.png");
			assert_eq!(bytes.map(|bytes| bytes.len()), expected, "{script}");
			assert_eq!(sandbox.left_behind(), 0, "{script}");
		}
	}

	#[test]
	fn download_test_called_off_halfway_it_ends_and_leaves_nothing_behind() {
		let sandbox = Sandbox::new();
		sandbox.set_curl(&format!(
			"while [ \"$1\" != --output ]; do shift; done; {}",
			Sandbox::repeats(":", "echo beat | tee -a \"$(dirname \"$0\")/beat\" >> \"$2\"; sleep 0.02")
		));
		let heartbeat = sandbox.root().join("beat");
		let ended = smol::block_on(future::or(
			async {
				let address = "https://a.example/b.png";
				sandbox.runner().download(sandbox.root(), address).await.ok();
				true
			},
			async {
				while !heartbeat.exists() {
					Timer::after(Duration::from_millis(10)).await;
				}
				false
			},
		));
		assert!(!ended, "the fake curl never ends by itself");
		thread::sleep(Duration::from_millis(200));
		let beats = fs::read(&heartbeat).expect("it ran").len();
		thread::sleep(Duration::from_millis(300));
		assert_eq!(fs::read(&heartbeat).expect("it ran").len(), beats);
		assert_eq!(sandbox.left_behind(), 0);
	}

	#[test]
	fn draw_test_svg_becomes_a_png_and_nothing_of_it_reaches_the_log_or_stays_on_the_disk() {
		let sandbox = Sandbox::new();
		let draw = |svg: &str| {
			smol::block_on(sandbox.runner().draw(sandbox.root(), svg.as_bytes()))
				.is_some_and(|png| png.starts_with(b"\x89PNG"))
		};
		// sips complains about each name that nobody declared, and quotes it
		let content = "<STRANGER:a/>".repeat(100);
		assert!(draw(&format!("<svg xmlns='http://www.w3.org/2000/svg' width='9' height='9'>{content}</svg>")));
		assert!(!draw("<svg STRANGER"));
		assert!(!sandbox.log_holds(b"STRANGER"));
		assert_eq!(sandbox.left_behind(), 0);
		let entries = sandbox.entries();
		let exits = entries.iter().map(|entry| entry.end.as_ref()?.exit);
		assert_eq!(exits.collect::<Vec<_>>(), [Some(0), Some(13)]);
		for entry in entries {
			assert!(entry.command.starts_with("sips -s format png "));
		}
	}

	#[test]
	fn draw_test_drawing_that_never_ends_is_ended_and_the_log_says_how_long_it_took() {
		let sandbox = Sandbox::new();
		let log = ActivityLog::open(&sandbox.root().join("slow/log")).expect("a log");
		let path = Sandbox::search_path(sandbox.root());
		let mut runner = Runner::confined(PathBuf::from("git"), log, sandbox.root(), path);
		let (beat, endless) = (sandbox.root().join("beat"), sandbox.root().join("endless"));
		let beats = Sandbox::beats(&format!("'{}'", beat.display()));
		let script = format!("#!/bin/sh\n{beats}\n");
		fs::write(&endless, script).expect("written");
		Sandbox::make_executable(&endless);
		runner.sips = endless;
		assert_eq!(smol::block_on(runner.draw(sandbox.root(), b"<svg/>")), None);
		let beats = || fs::read(&beat).expect("it ran").len();
		let before = beats();
		thread::sleep(Duration::from_millis(500));
		assert_eq!(beats(), before, "the program is still running");
		// the app ended it, which is not what a crash leaves in the log
		let day = runner.log().days().expect("days")[0];
		let entries = runner.log().entries(day).expect("entries");
		let end = entries[0].end.expect("the end is in the log");
		assert_eq!((entries.len(), end.exit), (1, None));
		assert!(end.milliseconds >= 10_000, "{}", end.milliseconds);
		// and its folder went only after it
		let left = fs::read_dir(sandbox.root().join("slow/downloads")).expect("the folder");
		assert_eq!(left.count(), 0);
	}

	#[test]
	fn clear_downloads_test_what_a_crash_left_is_gone_and_nothing_else() {
		let sandbox = Sandbox::new();
		let left = sandbox.root().join("downloads/1-0");
		fs::create_dir_all(&left).expect("a folder");
		fs::write(left.join("file"), "half an image").expect("written");
		sandbox.runner().clear_downloads();
		assert!(!sandbox.root().join("downloads").exists());
		assert!(sandbox.root().join("log").exists());
		// and with nothing there it is no trouble
		sandbox.runner().clear_downloads();
	}

	#[test]
	fn download_test_real_curl_follows_the_web_and_sends_nothing_of_mine() {
		let (address, serving) = Server::answering(vec![
			b"HTTP/1.1 302 Found\r\nLocation: /b?[1-3]\r\nSet-Cookie: a=b\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
				.to_vec(),
			b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\nimage".to_vec(),
		]);
		let sandbox = Sandbox::new();
		sandbox.set_curl(Runner::REAL_CURL);
		// my own config and passwords are where curl looks for them
		let home = sandbox.root().join("home");
		fs::write(home.join(".curlrc"), "header = \"X-Mine: 1\"\n").expect("written");
		fs::write(home.join(".netrc"), "machine 127.0.0.1 login me password mine\n").expect("written");
		assert_eq!(sandbox.downloaded(&format!("{address}/a[1-3]")).as_deref(), Some(&b"image"[..]));
		let requests = serving.join().expect("no panic");
		let paths = requests.iter().map(|request| request.lines().next());
		assert_eq!(paths.collect::<Vec<_>>(), [Some("GET /a[1-3] HTTP/1.1"), Some("GET /b?[1-3] HTTP/1.1")]);
		for request in requests {
			for mine in ["X-Mine", "Authorization", "Cookie"] {
				assert!(!request.contains(mine), "{request}");
			}
		}
	}

	#[test]
	fn download_test_real_curl_tells_a_missing_file_from_a_server_in_trouble() {
		for (status, error) in [
			("404 Not Found", DownloadError::NotThere),
			("403 Forbidden", DownloadError::Failed),
			("500 error: 404", DownloadError::Failed),
		] {
			let sandbox = Sandbox::new();
			sandbox.set_curl(Runner::REAL_CURL);
			let answer = format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
			let (address, serving) = Server::answering(vec![answer.into_bytes()]);
			let answer = smol::block_on(sandbox.runner().download(sandbox.root(), &address));
			assert_eq!(answer, Err(error), "{status}");
			serving.join().expect("no panic");
		}
	}

	#[test]
	fn download_test_real_curl_refuses_what_is_not_the_web_too_large_or_missing() {
		let sandbox = Sandbox::new();
		sandbox.set_curl(Runner::REAL_CURL);
		let secret = sandbox.root().join("secret");
		fs::write(&secret, "secret").expect("written");
		let secret = format!("file://{}", secret.display());
		let redirect =
			format!("HTTP/1.1 302 Found\r\nLocation: {secret}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
		let missing = "HTTP/1.1 404 Not Found\r\nContent-Length: 4\r\nConnection: close\r\n\r\nnone";
		// a server that doesn't say how much is coming
		let mut endless = b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n".to_vec();
		endless.resize(Passage::LIMIT + 1_000_000, b'x');
		for answer in [redirect.into_bytes(), missing.as_bytes().to_vec(), endless] {
			let said = String::from_utf8_lossy(&answer[..30]).into_owned();
			let (address, serving) = Server::answering(vec![answer]);
			assert_eq!(sandbox.downloaded(&address), None, "{said}");
			serving.join().expect("no panic");
		}
		assert_eq!(sandbox.downloaded(&secret), None);
		// refused before anything is sent, so no server has to answer
		assert_eq!(sandbox.downloaded("http://me:mine@127.0.0.1:1/"), None);
		let refusals = sandbox.entries().into_iter().map(|entry| entry.end?.exit);
		assert_eq!(refusals.collect::<Vec<_>>(), [Some(1), Some(22), Some(63), Some(1), Some(67)]);
		assert_eq!(sandbox.left_behind(), 0);
	}
}
