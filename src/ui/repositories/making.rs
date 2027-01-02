use {
	super::{
		RepositoriesView,
		notice::{Notice, Offer},
		rows::Picked,
		sheet::{Asked, Sheet, Source},
	},
	crate::{
		activities::{Activities, Job, Stops, Work},
		git::Repository,
		repository::{CreateError, Folder, NewRepository},
		settings::Settings,
		ui::{question::Question, switching::Switching},
		vcs::{Failure, Tool},
	},
	gpui::{App, Context, Window},
	gpui_kit_assets::IconName,
	std::mem,
};

impl RepositoriesView {
	/// asks for what to clone and where to, starting with an address, which can be empty
	pub fn ask_to_clone(&mut self, address: &str, window: &mut Window, cx: &mut Context<Self>) {
		let view = cx.entity().downgrade();
		let default_folder = self.settings_file.newest().repositories.default_folder;
		Sheet::clone_from(
			address,
			default_folder,
			Switching::has_jj(&self.runner),
			window,
			cx,
			move |asked, window, cx| {
				view.update(cx, |view, cx| view.make(asked, window, cx)).ok();
			},
		);
	}

	pub fn ask_to_create(&mut self, window: &mut Window, cx: &mut Context<Self>) {
		let view = cx.entity().downgrade();
		let default_folder = self.settings_file.newest().repositories.default_folder;
		Sheet::create(default_folder, Switching::has_jj(&self.runner), window, cx, move |asked, window, cx| {
			view.update(cx, |view, cx| view.make(asked, window, cx)).ok();
		});
	}

	/// makes what a sheet asked for, away from the window
	pub(super) fn make(&mut self, asked: Asked, window: &mut Window, cx: &mut Context<Self>) {
		let Asked { source, name, parent, becomes_default, tool } = asked;
		if becomes_default {
			let folder = parent.clone();
			self.change(|settings| settings.repositories.default_folder = Some(folder), cx);
		}
		match source {
			Source::Address(address) => self.clone_into(address, name, parent, tool, window, cx),
			Source::Nothing { branch } => {
				let new = NewRepository { parent, name: name.clone().into(), branch, tool };
				let icon = IconName::FolderPlus;
				// git needs no time for it, and half a repository is of no use to anyone
				let job = self.job(icon, ["Creating", "Create failed:"], &name, Stops::Never, cx);
				let created = format!("Created {name}");
				let creating = Activities::start(
					job,
					&self.runner,
					cx,
					move |work| async move { new.create(work.runner()).await },
					|_| created,
				);
				cx.spawn_in(window, async move |this, cx| {
					let Some(created) = creating.await else {
						return;
					};
					this
						.update_in(cx, |this, window, cx| match created {
							Ok(folder) => this.arrived(folder, &name, "Created", cx),
							Err(error) => this.refused(error, window, cx),
						})
						.ok();
				})
				.detach();
			}
		}
	}

	/// something about one repository, which is told from the ones of every other window
	/// why it failed is said in a sheet or a notice at once
	pub(super) fn job(
		&mut self,
		icon: IconName,
		[doing, failed]: [&str; 2],
		what: &str,
		stops: Stops,
		cx: &Context<Self>,
	) -> Job {
		self.tickets += 1;
		Job {
			key: format!("repository {}-{}", cx.entity_id(), self.tickets).into(),
			icon,
			doing: format!("{doing} {what}"),
			failed: format!("{failed} {what}"),
			stops,
			explain: None,
		}
	}

	fn clone_into(
		&mut self,
		address: String,
		name: String,
		parent: Folder,
		tool: Tool,
		window: &mut Window,
		cx: &mut Context<Self>,
	) {
		let Some(folder) = parent.child(name.as_ref()) else {
			return;
		};
		let job = self.job(IconName::CloudDownload, ["Cloning", "Clone failed:"], &name, Stops::ByItself, cx);
		let key = job.key.clone();
		self.clones.push(key.clone());
		let target = folder.clone();
		let clone = async move |work: Work| {
			// a clone makes the folders around it, and a default folder that is gone must never be made anew
			let usable = smol::unblock(move || parent.usable()).await;
			usable.map_err(CreateError::In)?;
			let cloned = Repository::clone_to(address, target.as_ref(), tool, work.runner(), work.stopped()).await;
			cloned.map_err(CreateError::Git)
		};
		let done = format!("Cloned {name}");
		let cloning = Activities::start(job, &self.runner, cx, clone, |()| done);
		cx.spawn_in(window, async move |this, cx| {
			let Some(cloned) = cloning.await else {
				return;
			};
			this.update_in(cx, |this, window, cx| {
				this.clones.retain(|clone| *clone != key);
				match cloned {
					Ok(()) => this.arrived(folder, &name, "Cloned", cx),
					Err(CreateError::Git(Failure::Stopped)) => {
						let text = format!(
							"Stopped cloning \u{201c}{name}\u{201d}. Nothing was left behind"
						);
						this.notify(Notice::done(text, None), cx);
					}
					Err(CreateError::Git(Failure::FileUnwritable(kind))) if Activities::is_stopped(&key, cx) => {
						let text = format!(
							"Stopped cloning \u{201c}{name}\u{201d}, but couldn't remove what it had already fetched: {kind}. Look for it in \u{201c}{folder}\u{201d}"
						);
						this.notify(Notice::failed(text), cx);
					}
					Err(error) => this.refused(error, window, cx),
				}
			})
			.ok();
		})
		.detach();
	}

	/// ends the clones of a window that closes, because nobody is left to list what they make
	pub(super) fn leave_clones(&mut self, cx: &mut App) {
		for clone in mem::take(&mut self.clones) {
			Activities::stop(&clone, cx);
		}
	}

	/// lists a repository that was just made and selects it
	fn arrived(&mut self, folder: Folder, name: &str, done: &str, cx: &mut Context<Self>) {
		let new = folder.clone();
		let add = |settings: &mut Settings| {
			// another repository can have been here before, and its hooks were not these
			settings.forget_hooks(new.as_ref());
			settings.repositories.add(new)
		};
		self.change(add, cx);
		self.look(cx);
		self.pick(Picked::Repository(folder.clone()), cx);
		let text = format!("{done} \u{201c}{name}\u{201d}");
		self.notify(Notice::done(text, Some(Offer::Open(folder))), cx);
	}

	/// the words of git go into the sheet for them, and everything else into a line
	fn refused(&mut self, error: CreateError, window: &mut Window, cx: &mut Context<Self>) {
		match error {
			CreateError::Git(error) if error.is_from_tool() => Question::show_refusal(&error, window, cx, |_| {}),
			error => self.notify(Notice::failed(error), cx),
		}
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{Asked, Source},
		crate::{
			activities::{Activities, Standing},
			repository::Folder,
			sandbox::Sandbox,
			settings::Hooked,
			ui::repositories::{Wanted, notice::Notice, rows::Picked, tests::Shown},
			vcs::Tool,
		},
		gpui::{Modifiers, TestAppContext},
		gpui_component::WindowExt,
		std::{collections::BTreeMap, fs, path::Path, thread, time::Duration},
	};

	impl Shown<'_> {
		/// asks for a new repository in a folder, as a yes in the sheet does
		fn make(&mut self, source: Source, name: &str, parent: &Path) {
			self.make_with(Tool::Git, source, name, parent);
		}

		fn make_with(&mut self, tool: Tool, source: Source, name: &str, parent: &Path) {
			let (name, parent) = (String::from(name), Folder::of(parent));
			let asked = Asked { source, name, parent, becomes_default: true, tool };
			let view = self.view.clone();
			self.cx.update(|window, cx| view.update(cx, |view, cx| view.make(asked, window, cx)));
		}

		/// time enough for the disk to answer a sheet
		fn linger(&mut self) {
			for _ in 0..30 {
				self.cx.run_until_parked();
				thread::sleep(Duration::from_millis(5));
			}
		}

		/// a clone that is running and takes longer than any test
		fn clone_slowly(&mut self, parent: &Path) {
			let address = Source::Address(String::from("/nowhere"));
			self.make(address, "project", parent);
			let started = || {
				let mut folders = fs::read_dir(parent).expect("readable");
				folders.any(|folder| folder.expect("a folder").path().join("started").exists())
			};
			self.until(|view| view.clones.len() == 1 && started());
		}
	}

	#[gpui::test]
	fn clone_into_test_stop_leaves_nothing_and_says_so(cx: &mut TestAppContext) {
		let sandbox = Sandbox::with_program("touch started; exec sleep 60");
		let parent = sandbox.root().join("default");
		fs::create_dir(&parent).expect("a new folder");
		let mut shown = Shown::new(&sandbox, sandbox.runner(), &[], cx);
		shown.clone_slowly(&parent);
		let clone = shown.view.read_with(shown.cx, |view, _| view.clones[0].clone());
		shown.cx.update(|_, cx| Activities::stop(&clone, cx));
		shown.until(|view| view.clones.is_empty());
		let said = "Stopped cloning \u{201c}project\u{201d}. Nothing was left behind";
		assert_eq!(shown.notices(), [Notice::done(String::from(said), None)]);
		assert_eq!(fs::read_dir(&parent).expect("readable").count(), 0);
		assert_eq!(shown.list().listed(), []);
	}

	#[gpui::test]
	fn clone_into_test_app_that_quits_leaves_nothing_of_a_clone_behind(cx: &mut TestAppContext) {
		let sandbox = Sandbox::with_program("touch started; exec sleep 60");
		let parent = sandbox.root().join("default");
		fs::create_dir(&parent).expect("a new folder");
		let mut shown = Shown::new(&sandbox, sandbox.runner(), &[], cx);
		shown.clone_slowly(&parent);
		drop(shown);
		cx.quit();
		assert_eq!(fs::read_dir(&parent).expect("readable").count(), 0);
	}

	#[gpui::test]
	fn clone_into_test_clone_is_listed_and_selected_and_offers_to_open(cx: &mut TestAppContext) {
		let sandbox = Sandbox::new();
		let source = sandbox.committed("source", &[("file", b"1\n")]);
		let parent = sandbox.root().join("default");
		fs::create_dir(&parent).expect("a new folder");
		let mut shown = Shown::new(&sandbox, sandbox.runner(), &[], cx);
		let address = String::from(source.to_str().expect("letters"));
		shown.make(Source::Address(address), "project", &parent);
		shown.until(|view| view.clones.is_empty() && view.details.is_some());
		let cloned = Folder::of(parent.join("project"));
		assert_eq!(fs::read(parent.join("project/file")).expect("cloned"), b"1\n");
		let list = shown.list();
		assert_eq!(list.listed().len(), 1);
		assert_eq!(list.listed()[0].folder, cloned);
		assert_eq!(list.default_folder, Some(Folder::of(&parent)));
		shown.view.read_with(shown.cx, |view, _| assert_eq!(view.picked, Some(Picked::Repository(cloned.clone()))));
		shown.take_offer();
		assert_eq!(shown.notices(), []);
		let last = shown.wanted.borrow().last().cloned();
		assert_eq!(last, Some(Wanted::Open(parent.join("project"))));
	}

	#[gpui::test]
	fn clone_into_test_clone_with_jj_is_listed_as_one(cx: &mut TestAppContext) {
		let sandbox = Sandbox::new();
		let source = sandbox.committed("source", &[("file", b"1\n")]);
		let parent = sandbox.root().join("default");
		fs::create_dir(&parent).expect("a new folder");
		let mut shown = Shown::new(&sandbox, sandbox.runner(), &[], cx);
		let address = Source::Address(String::from(source.to_str().expect("letters")));
		for (source, name) in [(address, "cloned"), (Source::Nothing { branch: None }, "new")] {
			shown.make_with(Tool::Jj, source, name, &parent);
			let folder = parent.join(name);
			shown.until(|view| view.of_jj.contains(&folder));
			assert!(folder.join(".jj").is_dir() && folder.join(".git").is_dir(), "{name}");
		}
		assert!(shown.cx.debug_bounds("jj cloned").is_some());
	}

	#[gpui::test]
	fn make_test_folder_that_went_missing_behind_the_sheet_is_never_made(cx: &mut TestAppContext) {
		let sandbox = Sandbox::new();
		let source = sandbox.committed("source", &[("file", b"1\n")]);
		let parent = sandbox.root().join("gone");
		let failed = [String::from("Clone failed: project"), String::from("Create failed: project")];
		let mut told = failed.iter();
		let mut shown = Shown::new(&sandbox, sandbox.runner(), &[], cx);
		let address = String::from(source.to_str().expect("letters"));
		for source in [Source::Address(address), Source::Nothing { branch: None }] {
			shown.make(source, "project", &parent);
			shown.until(|view| !view.notices.is_empty());
			let notices = shown.notices();
			assert_eq!(notices.len(), 1);
			assert!(notices[0].failed && notices[0].text.contains("doesn't exist"));
			let line = shown.cx.update(|_, cx| Activities::all(cx).last().map(|line| (line.words.clone(), line.standing)));
			assert_eq!(line, told.next().map(|words| (words.clone(), Standing::Failed)));
			shown.take_offer();
			shown.view.update(shown.cx, |view, cx| view.dismiss(0, cx));
			assert!(!parent.exists());
			assert_eq!(shown.list().listed(), []);
		}
	}

	#[gpui::test]
	fn leave_clones_test_app_that_quits_right_after_its_window_closed_leaves_nothing_behind(cx: &mut TestAppContext) {
		// git takes a moment to end, as it does with much to clear away
		let sandbox = Sandbox::with_program("trap '' TERM; touch started; for second in 1 2 3 4 5 6; do sleep 1; done");
		let parent = sandbox.root().join("default");
		fs::create_dir(&parent).expect("a new folder");
		let mut shown = Shown::new(&sandbox, sandbox.runner(), &[], cx);
		shown.clone_slowly(&parent);
		shown.cx.update(|window, _| window.remove_window());
		drop(shown);
		// what a window held is let go at the end of an update
		cx.update(|_| {});
		cx.run_until_parked();
		cx.quit();
		let left = fs::read_dir(&parent).expect("readable").count();
		assert_eq!(left, 0, "folders of the clone that nobody clears away anymore");
	}

	#[gpui::test]
	fn ask_to_clone_test_return_in_the_field_of_the_name_clones_under_that_name(cx: &mut TestAppContext) {
		let sandbox = Sandbox::new();
		let source = sandbox.committed("source", &[("file", b"1\n")]);
		let parent = sandbox.root().join("default");
		fs::create_dir(&parent).expect("a new folder");
		let mut shown = Shown::new(&sandbox, sandbox.runner(), &[], cx);
		let folder = Some(Folder::of(&parent));
		shown.file.edit(|settings| settings.repositories.default_folder = folder);
		let (view, address) = (shown.view.clone(), source.to_string_lossy());
		shown.cx.update(|window, cx| {
			view.update(cx, |view, cx| view.ask_to_clone(&address, window, cx));
		});
		shown.linger();
		let name = shown.cx.debug_bounds("new name").expect("drawn").center();
		shown.cx.simulate_click(name, Modifiers::none());
		shown.cx.simulate_keystrokes("cmd-a");
		shown.cx.simulate_input("mine");
		// far more than the disk needs to say that the name is free
		shown.linger();
		assert_eq!(fs::read_dir(&parent).expect("readable").count(), 0);
		shown.cx.simulate_keystrokes("enter");
		shown.linger();
		let is_open = shown.cx.update(|window, cx| window.has_active_dialog(cx));
		assert!(!is_open, "the sheet is still there");
		shown.until(|view| view.clones.is_empty() && view.details.is_some());
		assert!(parent.join("mine/file").exists());
	}

	#[gpui::test]
	fn ask_to_create_test_return_in_the_field_of_the_name_makes_the_repository(cx: &mut TestAppContext) {
		let sandbox = Sandbox::new();
		let parent = sandbox.root().join("default");
		fs::create_dir(&parent).expect("a new folder");
		let mut shown = Shown::new(&sandbox, sandbox.runner(), &[], cx);
		let folder = Some(Folder::of(&parent));
		shown.file.edit(|settings| settings.repositories.default_folder = folder);
		let view = shown.view.clone();
		shown.cx.update(|window, cx| {
			view.update(cx, |view, cx| view.ask_to_create(window, cx));
		});
		shown.linger();
		// the field has the keyboard as soon as the sheet opens
		shown.cx.simulate_input("mine");
		shown.linger();
		shown.cx.simulate_keystrokes("enter");
		shown.linger();
		let is_open = shown.cx.update(|window, cx| window.has_active_dialog(cx));
		assert!(!is_open, "the sheet is still there");
		shown.until(|view| view.details.is_some());
		assert!(parent.join("mine/.git").exists());
	}

	#[gpui::test]
	fn arrived_test_ticks_of_what_stood_inside_the_folder_before_skip_no_hook_of_the_new_clone(cx: &mut TestAppContext) {
		let sandbox = Sandbox::new();
		let source = sandbox.committed("source", &[("file", b"1\n")]);
		let parent = sandbox.root().join("default");
		fs::create_dir(&parent).expect("a new folder");
		let mut shown = Shown::new(&sandbox, sandbox.runner(), &[], cx);
		let project = parent.join("project");
		// the repository that stood here before had a submodule, where i skipped the hooks too
		shown.file.edit(|settings| {
			for folder in [&project, &project.join("inner")] {
				settings.skip_hooks(folder, Hooked::Commit, true);
			}
		});
		let address = String::from(source.to_str().expect("letters"));
		shown.make(Source::Address(address), "project", &parent);
		shown.until(|view| view.clones.is_empty() && view.details.is_some());
		assert_eq!(shown.file.newest().skipped_hooks, BTreeMap::new());
	}
}
