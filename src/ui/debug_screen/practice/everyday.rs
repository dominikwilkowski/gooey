use {
	super::Bench,
	crate::{
		command::{Effect, Invocation},
		vcs::Failure,
	},
	std::time::{SystemTime, UNIX_EPOCH},
};

/// one commit of the everyday history
struct Past {
	branch: &'static str,
	/// the branch that it starts from or brings in, in the words of a stream for git
	joins: &'static str,
	/// its place among the people
	author: usize,
	hours_ago: u64,
	file: &'static str,
	content: &'static str,
	message: &'static str,
}

impl Past {
	const fn new(
		[branch, joins]: [&'static str; 2],
		author: usize,
		hours_ago: u64,
		[file, content]: [&'static str; 2],
		message: &'static str,
	) -> Self {
		Self { branch, joins, author, hours_ago, file, content, message }
	}
}

impl Bench {
	/// the first one is who works in the debug screen
	const PEOPLE: [[&'static str; 2]; 4] = [
		["Debra Bugg", "debra@example.com"],
		["Patch Adams", "patch.adams@example.com"],
		["Mo Dem", "mo.dem@example.com"],
		["Ada Branch", "ada.branch@example.com"],
	];
	const BELL: &'static str = "pub fn ring() {\n\tprint!(\"\\x07\\x07\");\n}\n";
	const TEAS: &'static str = "pub const TEAS: [(&str, u64); 4] = [\n\t(\"black\", 180),\n\t(\"green\", 120),\n\t(\"white\", 150),\n\t(\"rooibos\", 360),\n];\n";
	const PRESETS: &'static str = "/// the teas that were made last\npub struct Presets {\n\tlast: Vec<String>,\n}\n";

	/// a timer for tea that four people worked on for some weeks, the oldest commit first
	const EVERYDAY: [Past; 22] = [
		Past::new(["main", ""], 0, 900, ["README.md", "# Teapot\n\nA timer for tea.\n"], "Start with a readme"),
		Past::new(
			["main", ""],
			0,
			880,
			["src/main.rs", "fn main() {\n\tcount_down(180);\n}\n"],
			"Count down from three minutes",
		),
		Past::new(["main", ""], 1, 850, [".gitignore", "target\n"], "Ignore what the build leaves behind"),
		Past::new(
			["feature/sounds", "from refs/heads/main"],
			2,
			800,
			["src/sound.rs", "pub fn ring() {\n\tprint!(\"\\x07\");\n}\n"],
			"Ring a bell",
		),
		Past::new(["feature/sounds", ""], 2, 790, ["src/sound.rs", Self::BELL], "Ring it twice"),
		Past::new(["main", ""], 0, 780, ["docs/tea.md", "- black\n- green\n"], "List the teas we know"),
		Past::new(
			["main", "merge refs/heads/feature/sounds"],
			1,
			760,
			["src/sound.rs", Self::BELL],
			"Merge branch 'feature/sounds'",
		),
		Past::new(["main", ""], 0, 740, ["CHANGELOG.md", "## 1.0.0\n\n- It rings\n"], "Release 1.0.0"),
		Past::new(
			["feature/teas", "from refs/heads/main"],
			3,
			600,
			["src/teas.rs", "pub const TEAS: [(&str, u64); 2] = [\n\t(\"green\", 120),\n\t(\"white\", 150),\n];\n"],
			"Add green and white tea",
		),
		Past::new(
			["main", ""],
			1,
			590,
			["src/main.rs", "fn main() {\n\tcount_down(180 - 1);\n}\n"],
			"Fix the time being off by a second\n\nThe last second was counted twice, once at the start and once at the end.",
		),
		Past::new(["feature/teas", ""], 3, 580, ["src/teas.rs", Self::TEAS], "Add rooibos"),
		Past::new(
			["main", "merge refs/heads/feature/teas"],
			0,
			520,
			["src/teas.rs", Self::TEAS],
			"Merge branch 'feature/teas'",
		),
		Past::new(
			["main", ""],
			2,
			500,
			["docs/tea.md", "- black, 100 \u{b0}C\n- green, 80 \u{b0}C\n- white, 75 \u{b0}C\n- rooibos, 100 \u{b0}C\n"],
			"Say how hot the water has to be",
		),
		Past::new(
			["main", ""],
			0,
			480,
			["CHANGELOG.md", "## 1.1.0\n\n- More teas\n\n## 1.0.0\n\n- It rings\n"],
			"Release 1.1.0",
		),
		Past::new(
			["main", ""],
			3,
			300,
			["src/main.rs", "fn main() {\n\tlet tea = env::args().nth(1);\n\tcount_down(time_for(tea) - 1);\n}\n"],
			"Take the kind of tea as an argument",
		),
		Past::new(
			["fix/long-brews", "from refs/heads/main"],
			2,
			200,
			["src/teas.rs", "pub const TEAS: [(&str, u64); 1] = [(\"black\", 300)];\n"],
			"Let black tea take five minutes",
		),
		Past::new(["fix/long-brews", ""], 2, 190, ["docs/brews.md", "Longer is stronger.\n"], "Explain the long brews"),
		Past::new(
			["main", ""],
			1,
			150,
			["README.md", "# Teapot\n\nA timer for tea.\n\n    teapot green\n"],
			"Show how to start it",
		),
		Past::new(
			["feature/presets", "from refs/heads/main"],
			0,
			100,
			["src/presets.rs", "/// the tea that was made last\npub struct Presets {\n\tlast: String,\n}\n"],
			"Remember the last tea",
		),
		Past::new(["feature/presets", ""], 0, 90, ["src/presets.rs", Self::PRESETS], "Remember more than one"),
		Past::new(["main", ""], 3, 30, ["docs/milk.md", "Milk goes in last.\n"], "Settle when the milk goes in"),
		Past::new(
			["main", ""],
			2,
			20,
			["CHANGELOG.md", "## Next\n\n- Milk\n\n## 1.1.0\n\n- More teas\n\n## 1.0.0\n\n- It rings\n"],
			"Begin the notes for the next release",
		),
	];

	/// what both tools begin with: a remote with everything on it, and a branch of mine that is checked out
	async fn teapot(&self) -> Result<(), Failure> {
		let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
		let mut stream = String::new();
		for Past { branch, joins, author, hours_ago, file, content, message } in Self::EVERYDAY {
			let [name, email] = Self::PEOPLE[author];
			let who = format!("{name} <{email}> {} +0100", now - hours_ago * 3_600);
			let data = |text: &str| format!("data {}\n{text}\n", text.len());
			stream.push_str(&format!("commit refs/heads/{branch}\ncommitter {who}\n{}", data(message)));
			if !joins.is_empty() {
				stream.push_str(&format!("{joins}\n"));
			}
			stream.push_str(&format!("M 644 inline {file}\n{}\n", data(content)));
			if let Some(version) = message.strip_prefix("Release ") {
				let tag = format!("tag v{version}\nfrom refs/heads/main\ntagger {who}\n{}", data(message));
				stream.push_str(&tag);
			}
		}
		self.must(self.invocation(&["fast-import", "--quiet"]).input(stream.into_bytes())).await?;
		self.git(&["reset", "--quiet", "--hard"]).await?;
		self.remote_beside().await?;
		let push = ["push", "--quiet", "--set-upstream", "--tags", "origin", "main", "feature/presets", "fix/long-brews"];
		self.git(&push).await?;
		self.git(&["remote", "set-head", "origin", "main"]).await?;
		self.git(&["checkout", "--quiet", "feature/presets"]).await?;
		// the one of somebody else is only on the remote, and what was merged is gone
		self.git(&["branch", "--quiet", "--delete", "--force", "feature/sounds", "feature/teas", "fix/long-brews"]).await
	}

	pub(super) async fn everyday(&self) -> Result<(), Failure> {
		self.teapot().await?;
		// two commits of others wait for a pull
		self.git(&["branch", "--quiet", "--force", "main", "origin/main~2"]).await?;
		self.write("src/presets.rs", format!("{}\n// what if this was a file\n", Self::PRESETS))?;
		self.git(&["stash", "push", "--quiet", "--message=Keep them in a file"]).await?;
		self.commit("src/presets.rs", Self::PRESETS.replace("Vec", "BTreeSet"), "Sort them by name").await?;
		let add = self.invocation(&["worktree", "add", "--quiet", "-b", "fix/typo"]);
		let beside = self.folder.with_file_name("typo");
		self.must(add.operand(beside.as_os_str())?.operand("main")?).await?;
		self.write("README.md", "# Teapot\n\nA timer for tea that knows what you like.\n\n    teapot green\n")?;
		self.git(&["add", "--all"]).await?;
		self.half_done()
	}

	pub(super) async fn everyday_in_jj(&self) -> Result<(), Failure> {
		self.teapot().await?;
		// jj takes over what is there, but not which bookmark goes along with which one on the remote
		self.begin_jj(true).await?;
		self.jj(&["bookmark", "track", "main@origin", "feature/presets@origin"]).await?;
		self.change("src/presets.rs", &Self::PRESETS.replace("Vec", "BTreeSet"), "Sort them by name").await?;
		self.jj(&["bookmark", "move", "feature/presets", "--to=@-"]).await?;
		// a change without a bookmark, which git would call a commit that nothing leads to
		self.jj(&["new", "main"]).await?;
		self.change("docs/milk.md", "Milk goes in first.\n", "Reconsider the milk").await?;
		let beside = self.folder.with_file_name("review");
		let add = Invocation::jj(Effect::Writes, &self.folder, &["workspace", "add", "--revision=fix/long-brews@origin"]);
		self.must(add.operand(beside.as_os_str())?).await?;
		self.jj(&["new", "feature/presets", "--message=Choose one with the arrow keys"]).await?;
		self.half_done()
	}

	/// what i am in the middle of
	fn half_done(&self) -> Result<(), Failure> {
		let choose = "\nimpl Presets {\n\tpub fn choose(&self, place: usize) -> Option<&String> {\n\t\tself.last.iter().nth(place)\n\t}\n}\n";
		self.write("src/presets.rs", Self::PRESETS.replace("Vec", "BTreeSet") + choose)?;
		self.write("src/keys.rs", "pub enum Key {\n\tUp,\n\tDown,\n}\n")
	}
}
