use {
	super::Bench,
	crate::{
		command::{Effect, Invocation},
		vcs::Failure,
	},
	std::{fs, sync::Arc},
};

impl Bench {
	pub(super) async fn jj(&self, options: &[&'static str]) -> Result<(), Failure> {
		self.must(Invocation::jj(Effect::Writes, &self.folder, options)).await
	}

	pub(super) async fn begin_jj(&self, colocated: bool) -> Result<(), Failure> {
		Self::written(fs::create_dir_all(&self.folder))?;
		self.jj(&["git", "init", if colocated { "--colocate" } else { "--no-colocate" }]).await
	}

	/// writes a file and begins a new change after the one that it goes into
	pub(super) async fn change(&self, file: &str, content: &str, message: &str) -> Result<(), Failure> {
		self.write(file, content)?;
		self.must(Invocation::jj(Effect::Writes, &self.folder, &["commit"]).option("--message", message)).await
	}

	/// another workspace in a folder beside this one, which goes by the name of that
	async fn workspace(&self, name: &str) -> Result<Self, Failure> {
		let beside = self.folder.with_file_name(name);
		let add = Invocation::jj(Effect::Writes, &self.folder, &["workspace", "add"]);
		self.must(add.operand(beside.as_os_str())?).await?;
		Ok(Self { runner: Arc::clone(&self.runner), folder: beside })
	}

	/// the clone of somebody else, whose pushes this repository hasn't heard of
	async fn theirs(&self) -> Result<Self, Failure> {
		let [remote, folder] = ["remote.git", "theirs"].map(|name| self.folder.with_file_name(name));
		Self::written(fs::create_dir_all(&folder))?;
		let clone = Invocation::jj(Effect::Writes, &folder, &["git", "clone"]);
		self.must(clone.operand(remote.as_os_str())?.operand(".")?).await?;
		let theirs = Self { runner: Arc::clone(&self.runner), folder };
		theirs.jj(&["config", "set", "--repo", "user.name", "Patch Adams"]).await?;
		theirs.jj(&["config", "set", "--repo", "user.email", "patch.adams@example.com"]).await?;
		theirs.jj(&["new", "main"]).await?;
		Ok(theirs)
	}

	/// a bookmark that is ahead of its remote, and an old one that leaves main where the list leaves commits out
	pub(super) async fn bookmarks(&self) -> Result<(), Failure> {
		self.remote_beside().await?;
		self.change("README.md", "a repository with bookmarks\n", "Start").await?;
		self.change("idea.txt", "an old idea\n", "An old idea").await?;
		self.jj(&["bookmark", "create", "old-idea", "--revision=@-"]).await?;
		self.jj(&["new", "old-idea-"]).await?;
		for (text, message) in [("one\n", "One"), ("two\n", "Two"), ("three\n", "Three"), ("four\n", "Four")] {
			self.change("numbers.txt", text, message).await?;
		}
		self.jj(&["bookmark", "create", "main", "--revision=@-"]).await?;
		self.change("login.txt", "log in\n", "Add a login").await?;
		self.jj(&["bookmark", "create", "feature/login", "--revision=@-"]).await?;
		self.jj(&["git", "push", "--bookmark=main", "--bookmark=feature/login"]).await?;
		self.change("login.txt", "log in with a password\n", "Ask for a password").await?;
		self.jj(&["bookmark", "move", "feature/login", "--to=@-"]).await?;
		self.write("login.txt", "log in with a password, and not done yet\n")
	}

	/// a bookmark that was moved here and on the remote
	pub(super) async fn conflicted_bookmark(&self) -> Result<(), Failure> {
		self.remote_beside().await?;
		self.change("README.md", "a bookmark in two places\n", "Start").await?;
		self.jj(&["bookmark", "create", "main", "--revision=@-"]).await?;
		self.change("topic.txt", "at first\n", "Begin the topic").await?;
		self.jj(&["bookmark", "create", "topic", "--revision=@-"]).await?;
		self.jj(&["git", "push", "--bookmark=main", "--bookmark=topic"]).await?;
		let theirs = self.theirs().await?;
		theirs.jj(&["bookmark", "track", "topic@origin"]).await?;
		theirs.jj(&["new", "topic"]).await?;
		theirs.change("theirs.txt", "theirs\n", "Go on with the topic elsewhere").await?;
		theirs.jj(&["bookmark", "move", "topic", "--to=@-"]).await?;
		theirs.jj(&["git", "push", "--bookmark=topic"]).await?;
		self.change("mine.txt", "mine\n", "Go on with the topic here").await?;
		self.jj(&["bookmark", "move", "topic", "--to=@-"]).await?;
		self.jj(&["git", "fetch"]).await
	}

	/// main and topic with the same line in two ways, with an empty change on top of topic
	pub(super) async fn two_sides(&self) -> Result<(), Failure> {
		self.change("shared.txt", "at first\n", "Start").await?;
		self.change("shared.txt", "as main has it\n", "Change it on main").await?;
		self.jj(&["bookmark", "create", "main", "--revision=@-"]).await?;
		self.jj(&["new", "main-"]).await?;
		self.change("shared.txt", "as topic has it\n", "Change it on topic").await?;
		self.jj(&["bookmark", "create", "topic", "--revision=@-"]).await
	}

	/// a conflict of two that the change on top of it solves, and one of three sides with a deleted file
	pub(super) async fn several_conflicts(&self) -> Result<(), Failure> {
		self.write("gone.txt", "at first\n")?;
		self.change("shared.txt", "at first\n", "Start").await?;
		self.jj(&["bookmark", "create", "main", "--revision=@-"]).await?;
		self.change("shared.txt", "as Ada has it\n", "Write it like Ada").await?;
		self.jj(&["bookmark", "create", "ada", "--revision=@-"]).await?;
		self.jj(&["new", "main"]).await?;
		Self::written(fs::remove_file(self.folder.join("gone.txt")))?;
		self.change("shared.txt", "as Bo has it\n", "Write it like Bo").await?;
		self.jj(&["bookmark", "create", "bo", "--revision=@-"]).await?;
		self.jj(&["new", "main"]).await?;
		self.write("gone.txt", "changed by Cleo\n")?;
		self.change("shared.txt", "as Cleo has it\n", "Write it like Cleo").await?;
		self.jj(&["bookmark", "create", "cleo", "--revision=@-"]).await?;
		self.jj(&["new", "ada", "bo", "--message=Merge Ada and Bo"]).await?;
		self.jj(&["new", "--message=Settle it between the two"]).await?;
		self.write("shared.txt", "as both agreed\n")?;
		self.jj(&["new", "ada", "bo", "cleo", "--message=Merge all three"]).await
	}

	/// three workspaces that are all in order, with something to do in each
	pub(super) async fn workspaces(&self) -> Result<(), Failure> {
		self.change("README.md", "three workspaces\n", "Start").await?;
		self.jj(&["bookmark", "create", "main", "--revision=@-"]).await?;
		for (name, describe) in [
			("review", ["describe", "--message=Look at it once more"]),
			("hotfix", ["describe", "--message=Fix it right now"]),
		] {
			let beside = self.workspace(name).await?;
			beside.write(&format!("{name}.txt"), "only in this workspace\n")?;
			beside.jj(&describe).await?;
		}
		self.write("README.md", "three workspaces, and this is the first\n")
	}

	/// a change that is another one in another workspace by now
	pub(super) async fn stale_workspace(&self) -> Result<(), Failure> {
		self.change("README.md", "two workspaces\n", "Start").await?;
		self.write("edited.txt", "saved\n")?;
		let beside = self.workspace("beside").await?;
		beside.jj(&["abandon", "default@"]).await?;
		self.write("edited.txt", "saved, and this isn't yet\n")
	}

	/// one change that was edited and described again and again
	pub(super) async fn long_evolution(&self) -> Result<(), Failure> {
		self.change("README.md", "a change with a past\n", "Start").await?;
		let mut story = String::new();
		for draft in 1..=25 {
			story.push_str(&format!("line {draft} of the story\n"));
			self.write("story.txt", &story)?;
			let describe = Invocation::jj(Effect::Writes, &self.folder, &["describe"]);
			self.must(describe.option("--message", format!("Write a story, draft {draft}"))).await?;
		}
		Ok(())
	}

	/// changes on top of each other, each with many files, as they are before somebody tidies up
	pub(super) async fn stack(&self) -> Result<(), Failure> {
		let lines = |words: &str| (1..=30).map(|line| format!("{words} {line}\n")).collect::<String>();
		self.change("notes.txt", &lines("note"), "Start").await?;
		self.jj(&["bookmark", "create", "main", "--revision=@-"]).await?;
		for (area, message) in [
			("login", "Add a login"),
			("search", "Add a search, and a bit of the login"),
			("export", "Add an export"),
			("settings", "Add settings"),
			("fixes", "Fix what the others got wrong"),
		] {
			for file in ["model", "view", "tests", "words"] {
				self.write(&format!("src/{area}/{file}.rs"), lines(&format!("// {area} {file}")))?;
			}
			self.change("src/login/shared.rs", &lines(&format!("// touched by {area}")), message).await?;
		}
		// far enough from each other for several hunks
		let changed = lines("note").replace("note 3\n", "a better note 3\n").replace("note 15\n", "");
		self.write("notes.txt", changed.replace("note 28\n", "note 28\nand one more\n"))?;
		self.write("src/settings/view.rs", lines("// settings view, once more"))?;
		self.write("src/help/view.rs", lines("// help view"))
	}

	/// everything that jj won't rewrite without being told to: what is pushed, a tag, and the bookmark of somebody else
	pub(super) async fn immutable(&self) -> Result<(), Failure> {
		self.remote_beside().await?;
		self.change("README.md", "mostly locked\n", "Start").await?;
		self.change("numbers.txt", "one\n", "One").await?;
		self.jj(&["bookmark", "create", "main", "--revision=@-"]).await?;
		self.jj(&["git", "push", "--bookmark=main"]).await?;
		let theirs = self.theirs().await?;
		theirs.change("idea.txt", "an idea\n", "An idea of somebody else").await?;
		theirs.jj(&["bookmark", "create", "patch/idea", "--revision=@-"]).await?;
		theirs.jj(&["git", "push", "--bookmark=patch/idea"]).await?;
		self.jj(&["git", "fetch"]).await?;
		self.change("old.txt", "released\n", "Something that was released").await?;
		self.jj(&["tag", "set", "v1.0.0", "--revision=@-"]).await?;
		// the log only shows a locked one where something stands on it
		self.change("old.txt", "released and fixed\n", "Fix what was released").await?;
		self.jj(&["new", "patch/idea@origin"]).await?;
		self.change("idea.txt", "a better idea\n", "Improve the idea").await?;
		self.jj(&["new", "main"]).await?;
		self.change("mine.txt", "mine\n", "Something you can still change").await
	}

	/// bookmarks that the remote has elsewhere by now, which a fetch brings
	pub(super) async fn remote_moved(&self) -> Result<(), Failure> {
		self.remote_beside().await?;
		self.change("README.md", "fetch to see what's new\n", "Start").await?;
		self.jj(&["bookmark", "create", "main", "--revision=@-"]).await?;
		for (file, message, create) in [
			("ahead.txt", "Goes on there", ["bookmark", "create", "feature/ahead", "--revision=@-"]),
			("amended.txt", "Is amended there", ["bookmark", "create", "feature/amended", "--revision=@-"]),
			("deleted.txt", "Is deleted there", ["bookmark", "create", "feature/deleted", "--revision=@-"]),
		] {
			self.jj(&["new", "main"]).await?;
			self.change(file, "at first\n", message).await?;
			self.jj(&create).await?;
		}
		self.jj(&["git", "push", "--all"]).await?;
		self.jj(&["new", "main"]).await?;
		let theirs = self.theirs().await?;
		let track = ["bookmark", "track", "feature/ahead@origin", "feature/amended@origin", "feature/deleted@origin"];
		theirs.jj(&track).await?;
		theirs.change("theirs.txt", "theirs\n", "Something new on main").await?;
		theirs.jj(&["bookmark", "move", "main", "--to=@-"]).await?;
		theirs.jj(&["new", "feature/ahead"]).await?;
		theirs.change("ahead.txt", "and then\n", "Goes further there").await?;
		theirs.jj(&["bookmark", "move", "feature/ahead", "--to=@-"]).await?;
		theirs.jj(&["describe", "feature/amended", "--message=Was amended there"]).await?;
		theirs.jj(&["bookmark", "delete", "feature/deleted"]).await?;
		theirs.jj(&["bookmark", "create", "feature/new", "--revision=main"]).await?;
		theirs.jj(&["git", "push", "--all"]).await?;
		theirs.jj(&["git", "push", "--deleted"]).await
	}

	/// new files that only get into a change when i say so
	pub(super) async fn untracked(&self) -> Result<(), Failure> {
		self.change("README.md", "new files wait\n", "Start").await?;
		self.jj(&["config", "set", "--repo", "snapshot.auto-track", "\"glob:'*.md'\""]).await?;
		self.write("tracked by itself.md", "jj takes this one\n")?;
		self.write("notes.txt", "jj leaves this one to you\n")?;
		self.write("logs/today.log", "and this one\n")
	}
}
