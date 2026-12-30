use {
	super::Start,
	crate::{
		journey::{Journey, Undo},
		words::Words,
		world::{Outcome, Place},
	},
	std::fs,
};

impl Start {
	/// a submodule with two commits, which is at the second one as the repository says
	fn submodule(place: &Place) -> Outcome {
		Self::history(place)?;
		place.git("config --global protocol.file.allow always")?;
		place.git_in(".", "init --quiet library")?;
		for file in ["one.txt", "two.txt"] {
			fs::write(place.root.join("library").join(file), "from the library\n")?;
			place.git_in("library", "add --all")?;
			place.git_in("library", &format!("commit --quiet --message={file}"))?;
		}
		place.git("submodule --quiet add ../library sub")?;
		place.git("commit --quiet --message=sub")
	}

	/// as after a clone, where the folder of the submodule is empty and nothing is known of it but its address
	fn submodule_after_a_clone(place: &Place) -> Outcome {
		Self::submodule(place)?;
		place.git("submodule --quiet deinit --force sub")?;
		Ok(fs::remove_dir_all(place.repo().join(".git/modules"))?)
	}
}

impl Journey {
	/// the row in the sidebar, because one that has changed is among the changed files too
	const SUBMODULE: &str = "sub#1";

	pub const SUBMODULES: &[Self] = &[
		Self {
			name: "initialize a submodule",
			start: Start::submodule_after_a_clone,
			go: |app| app.choose_on(Self::SUBMODULE, "Initialize"),
			by_hand: |place| place.git("submodule --quiet init sub"),
			..Self::PLAIN
		},
		Self {
			name: "clone a submodule",
			start: |place| {
				Start::submodule_after_a_clone(place)?;
				place.git("submodule --quiet init sub")
			},
			go: |app| app.choose_on(Self::SUBMODULE, "Update"),
			by_hand: |place| place.git("submodule --quiet update --checkout sub"),
			undo: Undo::Never,
			..Self::PLAIN
		},
		Self {
			name: "update a submodule",
			start: |place| {
				Start::submodule(place)?;
				place.git_in("repo/sub", "switch --quiet --create work HEAD~1")?;
				fs::write(place.repo().join("sub/one.txt"), "changed here\n")?;
				fs::write(place.repo().join("sub/new.txt"), "staged here\n")?;
				place.git_in("repo/sub", "add new.txt")
			},
			go: |app| app.choose_on(Self::SUBMODULE, "Update"),
			by_hand: |place| place.git("submodule --quiet update --checkout sub"),
			..Self::PLAIN
		},
		Self {
			name: "commit in a submodule",
			start: |place| {
				Start::submodule(place)?;
				place.git_in("repo/sub", "switch --quiet --create work")?;
				fs::write(place.repo().join("sub/one.txt"), "changed here\n")?;
				place.git_in("repo/sub", "add --all")
			},
			first: |app| app.double_click(Self::SUBMODULE).map(drop),
			ask: &[Self::SHOWS_CHANGES, |app| app.fill(Words::SUBJECT, "Hello").map(drop)],
			go: |app| app.click(Words::COMMIT),
			by_hand: |place| place.git_in("repo/sub", "commit --quiet --message=Hello"),
			way: |app| match app.thing("sub (work)") {
				Ok(_) => Ok(()),
				Err(_) => app.double_click(Self::SUBMODULE).map(drop),
			},
			..Self::PLAIN
		},
	];
}
