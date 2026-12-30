use {
	super::{
		RepositoriesView,
		notice::{Notice, Offer},
		rows::Picked,
		sheet::{Asked, Sheet, Source},
	},
	crate::{
		git::{GitError, Repository},
		repository::{CreateError, Folder, NewRepository},
		settings::Settings,
		ui::{main_window::MainWindow, question::Question, session::Activity},
	},
	gpui::{AnyElement, App, AppContext, Context, Entity, IntoElement, Window},
	smol::{
		Timer,
		channel::{self, Receiver, Sender},
		future,
	},
	std::{mem, sync::Arc, time::Duration},
};

/// a clone that is running
pub struct Cloning {
	activity: Activity,
	/// ends the clone, also by going away
	stop: Sender<()>,
	/// closed as soon as the clone has cleaned up behind itself
	ended: Receiver<()>,
	is_stopped: bool,
}

impl RepositoriesView {
	/// asks for what to clone and where to, starting with an address, which can be empty
	pub fn ask_to_clone(&mut self, address: &str, window: &mut Window, cx: &mut Context<Self>) {
		let view = cx.entity().downgrade();
		let default_folder = self.settings_file.newest().repositories.default_folder;
		Sheet::clone_from(address, default_folder, window, cx, move |asked, window, cx| {
			view.update(cx, |view, cx| view.make(asked, window, cx)).ok();
		});
	}

	pub fn ask_to_create(&mut self, window: &mut Window, cx: &mut Context<Self>) {
		let view = cx.entity().downgrade();
		let default_folder = self.settings_file.newest().repositories.default_folder;
		Sheet::create(default_folder, window, cx, move |asked, window, cx| {
			view.update(cx, |view, cx| view.make(asked, window, cx)).ok();
		});
	}

	/// makes what a sheet asked for, away from the window
	pub(super) fn make(&mut self, asked: Asked, window: &mut Window, cx: &mut Context<Self>) {
		let Asked { source, name, parent, becomes_default } = asked;
		if becomes_default {
			let folder = parent.clone();
			self.change(|settings| settings.repositories.default_folder = Some(folder), cx);
		}
		let runner = Arc::clone(&self.runner);
		match source {
			Source::Address(address) => self.clone_into(address, name, parent, window, cx),
			Source::Nothing { branch } => {
				let new = NewRepository { parent, name: name.clone().into(), branch };
				let creating = cx.background_spawn(async move { new.create(&runner).await });
				cx.spawn_in(window, async move |this, cx| {
					let created = creating.await;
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

	fn clone_into(&mut self, address: String, name: String, parent: Folder, window: &mut Window, cx: &mut Context<Self>) {
		let Some(folder) = parent.child(name.as_ref()) else {
			return;
		};
		let (stop, stopped) = channel::bounded(1);
		let (ending, ended) = channel::bounded(1);
		self.tickets += 1;
		let ticket = self.tickets;
		self.clones.push(Cloning { activity: Activity::cloning(ticket, name.clone()), stop, ended, is_stopped: false });
		cx.notify();
		let (runner, target) = (Arc::clone(&self.runner), folder.clone());
		// away from the threads of the interface, because it still has to end while the app quits
		let cloning = smol::spawn(async move {
			let _ending = ending;
			// a clone makes the folders around it, and a default folder that is gone must never be made anew
			let usable = smol::unblock(move || parent.usable()).await;
			usable.map_err(CreateError::In)?;
			let stop = async {
				stopped.recv().await.ok();
			};
			let cloned = Repository::clone_to(address, target.as_ref(), &runner, stop).await;
			cloned.map_err(CreateError::Git)
		});
		cx.spawn_in(window, async move |this, cx| {
			let cloned = cloning.await;
			this.update_in(cx, |this, window, cx| {
				let mut clones = this.clones.iter();
				let place = clones.position(|cloning| cloning.activity.ticket == ticket);
				let is_stopped = place.is_some_and(|place| this.clones.remove(place).is_stopped);
				cx.notify();
				match cloned {
					Ok(()) => this.arrived(folder, &name, "Cloned", cx),
					Err(CreateError::Git(GitError::Stopped)) => {
						let text = format!(
							"Stopped cloning \u{201c}{name}\u{201d}. Nothing was left behind"
						);
						this.notify(Notice::done(text, None), cx);
					}
					Err(CreateError::Git(GitError::FileUnwritable(kind))) if is_stopped => {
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

	fn stop_cloning(&mut self, ticket: u64, cx: &mut Context<Self>) {
		let mut clones = self.clones.iter_mut();
		if let Some(cloning) = clones.find(|cloning| cloning.activity.ticket == ticket) {
			// a second click has nothing to add to the first one
			cloning.stop.try_send(()).ok();
			cloning.is_stopped = true;
		}
		cx.notify();
	}

	/// ends clones and waits until nothing of them is left, because the app quits right afterwards
	pub(super) fn end_clones(clones: &[Cloning]) {
		let ended = async {
			for cloning in clones {
				cloning.stop.try_send(()).ok();
			}
			for cloning in clones {
				cloning.ended.recv().await.ok();
			}
		};
		// a disk that is away must not keep the app from quitting
		let given_up = async {
			Timer::after(Duration::from_secs(5)).await;
		};
		smol::block_on(future::or(ended, given_up));
	}

	/// ends the clones of a window that closes, and an app that quits before they have cleaned up still waits for
	/// them
	pub(super) fn leave_clones(&mut self, cx: &mut App) {
		let clones = mem::take(&mut self.clones);
		for cloning in &clones {
			cloning.stop.try_send(()).ok();
		}
		cx.on_app_quit(move |_| {
			Self::end_clones(&clones);
			async {}
		})
		.detach();
	}

	/// the clones that are running and a look at github in the background, for the part of a sidebar that says
	/// what goes on
	pub fn clone_lines(view: &Entity<Self>, this: &Self, cx: &App) -> Vec<AnyElement> {
		let lines = this.clones.iter().map(|cloning| {
			let (view, ticket) = (view.clone(), cloning.activity.ticket);
			let stop = move |cx: &mut App| view.update(cx, |view, cx| view.stop_cloning(ticket, cx));
			MainWindow::activity(&cloning.activity, stop, |_, _| {}, cx).into_any_element()
		});
		lines.chain(this.hosted.read(cx).refreshing(cx)).collect()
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
			CreateError::Git(error) if error.is_from_git() => Question::show_refusal(&error, window, cx, |_| {}),
			error => self.notify(Notice::failed(error), cx),
		}
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{Asked, Source},
		crate::{
			repository::Folder,
			sandbox::Sandbox,
			settings::Hooked,
			ui::repositories::{Wanted, notice::Notice, rows::Picked, tests::Shown},
		},
		gpui::{Modifiers, TestAppContext},
		gpui_component::WindowExt,
		std::{collections::BTreeMap, fs, path::Path, thread, time::Duration},
	};

	impl Shown<'_> {
		/// asks for a new repository in a folder, as a yes in the sheet does
		fn make(&mut self, source: Source, name: &str, parent: &Path) {
			let asked = Asked { source, name: String::from(name), parent: Folder::of(parent), becomes_default: true };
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
		shown.view.update(shown.cx, |view, cx| view.stop_cloning(1, cx));
		shown.until(|view| view.clones.is_empty());
		let said = "Stopped cloning \u{201c}project\u{201d}. Nothing was left behind";
		assert_eq!(shown.notices(), [Notice::done(String::from(said), None)]);
		assert_eq!(fs::read_dir(&parent).expect("readable").count(), 0);
		assert_eq!(shown.list().listed(), []);
	}

	#[gpui::test]
	fn end_clones_test_app_that_quits_leaves_nothing_of_a_clone_behind(cx: &mut TestAppContext) {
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
	fn make_test_folder_that_went_missing_behind_the_sheet_is_never_made(cx: &mut TestAppContext) {
		let sandbox = Sandbox::new();
		let source = sandbox.committed("source", &[("file", b"1\n")]);
		let parent = sandbox.root().join("gone");
		let mut shown = Shown::new(&sandbox, sandbox.runner(), &[], cx);
		let address = String::from(source.to_str().expect("letters"));
		for source in [Source::Address(address), Source::Nothing { branch: None }] {
			shown.make(source, "project", &parent);
			shown.until(|view| !view.notices.is_empty());
			let notices = shown.notices();
			assert_eq!(notices.len(), 1);
			assert!(notices[0].failed && notices[0].text.contains("doesn't exist"));
			shown.take_offer();
			shown.view.update(shown.cx, |view, cx| view.dismiss(0, cx));
			assert!(!parent.exists());
			assert_eq!(shown.list().listed(), []);
		}
	}

	#[gpui::test]
	fn end_clones_test_app_that_quits_right_after_its_window_closed_leaves_nothing_behind(cx: &mut TestAppContext) {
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
