use {
	super::{DebugWindow, samples::Samples},
	crate::{
		git::{Action, Rewrite, Risk},
		ui::{
			Gooey,
			clearing::Old,
			file_row::Meant,
			question::{Answer, Question},
			remote_questions::RemoteTask,
			switching::Switching,
		},
		vcs::{Head, References, Tool},
	},
	gpui::{AnyElement, App, Div, IntoElement, ParentElement, Window, div},
};

/// makes a question about the branches that are there, and nothing where it would not be asked
type Make = fn(&References) -> Option<Question>;

/// the page that asks everything the app can ask, where no answer does anything
pub struct Questions;

impl Questions {
	const FILES: [(&'static str, Make); 6] = [
		("Discard Files", |_| Self::discard()),
		("Discard Everything", |_| Question::discard_all(&Samples::status()).ok().flatten()),
		("Discard Lines", |_| {
			let (diff, lines) = Samples::lines();
			Some(Question::discard_lines(&diff, lines))
		}),
		("Commit on a Detached HEAD", |_| {
			Question::commit(&Head::Detached { commit: String::from("3f1c9a7b") }, Samples::commit())
		}),
		("Amend a Pushed Commit", |_| {
			Question::amend(&Rewrite::Shared(vec![String::from("origin/topic")]), Samples::commit())
		}),
		("Amend on Main", |_| Question::amend(&Rewrite::Main(vec![String::from("origin/main")]), Samples::commit())),
	];
	const COMMITS: [(&'static str, Make); 6] = [
		("Revert", |_| Some(Question::revert("HEAD"))),
		("Cherry-pick", |_| Some(Question::cherry_pick("HEAD"))),
		("Check Out a Revision", |_| Some(Question::check_out_revision("HEAD"))),
		("Reset", |_| Some(Question::reset("HEAD"))),
		("Reset Pushed Commits", |_| Question::reset_anyway(Risk::Pushed, Self::reset())),
		("Reset Main", |_| Question::reset_anyway(Risk::Main, Self::reset())),
	];
	const BRANCHES: [(&'static str, Make); 12] = [
		("New Branch", |references| Some(Question::create_branch("HEAD").among(references.clone()))),
		("Track a Remote Branch", |_| Some(Question::track("origin/topic"))),
		("Merge", |_| Some(Question::merge("topic"))),
		("Rebase", |_| Some(Question::rebase("main"))),
		("Rebase Pushed Commits", |_| Question::rebase_anyway(Risk::Pushed, Self::rebase())),
		("Rebase Main", |_| Question::rebase_anyway(Risk::Main, Self::rebase())),
		("Rename Branch", |_| Some(Question::rename_branch("topic".as_ref()))),
		("Delete Branch", |_| Question::delete_branches(&["topic".into()])),
		("Delete 3 Branches", |_| Question::delete_branches(&["topic".into(), "old".into(), "older".into()])),
		("New Tag", |_| Some(Question::create_tag("HEAD"))),
		("Delete Tag", |_| Some(Question::delete_tag("v1.0.0".as_ref()))),
		("Remove Worktree", |_| Some(Question::remove_worktree(&Samples::worktree(), Samples::at_stake()))),
	];
	const REMOTES: [(&'static str, Make); 13] = [
		("Fetch", |references| Some(Question::fetch().among(references.clone()))),
		("Pull", |references| Some(Question::pull(references))),
		("Push", Question::push),
		("Push a New Branch", |references| Some(Question::publish("topic").among(references.clone()))),
		("Push a Tag", |references| Some(Question::publish_tag("v1.0.0").among(references.clone()))),
		("Force Push", |_| Question::force_push(Samples::overwrite(false))),
		("Force Push to Main", |_| Question::force_push(Samples::overwrite(true))),
		("Add Remote", |_| Some(Question::add_remote())),
		("Edit Remote", |_| Some(Self::remote(RemoteTask::Edit))),
		("Rename Remote", |_| Some(Self::remote(RemoteTask::Rename))),
		("Remove Remote", |_| Some(Self::remote(RemoteTask::Delete))),
		("Rename Remote Branch", |_| Some(Self::remote(RemoteTask::RenameBranch))),
		("Delete Remote Branch", |_| Some(Self::remote(RemoteTask::DeleteBranch))),
	];
	const STASHES: [(&'static str, Make); 6] = [
		("Stash Before a Switch", |_| Some(Question::stash(Action::Switch("topic".into())))),
		("Stash", |_| Some(Question::save_stash())),
		("Stash Some Files", |_| {
			let files = Samples::status().files;
			Some(Question::stash_files(&Meant { files: files.iter().take(3).collect() }, &files))
		}),
		("Apply Stash", |_| Some(Question::apply_stash(Samples::stashes(), None))),
		("Apply a Stashed File", |_| Some(Question::apply_stashed_file(String::from("3f1c9a7b"), Samples::stashed_file()))),
		("Drop Stash", |_| Some(Question::delete_stash("3f1c9a7b", "half an idea"))),
	];

	fn discard() -> Option<Question> {
		let status = Samples::status();
		Question::discard(&status, &Meant { files: status.files.iter().take(2).collect() }).ok().flatten()
	}

	fn reset() -> Action {
		Action::Reset { to: Samples::hash(), keeps_changes: false, asked: Risk::NeverPushed }
	}

	fn rebase() -> Action {
		Action::Rebase("refs/heads/main".into(), Risk::NeverPushed)
	}

	fn remote(task: RemoteTask) -> Question {
		let shown = Samples::shared(false);
		Question::pretend_about_remote(task, Samples::remote(), &Samples::goes_with_remote(), shown)
	}

	/// asks in the window to work in, where a yes only says here what it would have started
	fn ask(make: Make, cx: &mut App) {
		DebugWindow::in_repository(cx, |session, window, cx| {
			let references = session.read(cx).references.ready().cloned().unwrap_or_default();
			let Some(question) = make(&references) else {
				return DebugWindow::say("This isn't asked for the branch that is checked out", cx);
			};
			window.activate_window();
			let said = |answer: Answer, _: &mut Window, cx: &mut App| {
				let forced = if answer.forces { ", forced" } else { "" };
				let never = if answer.never_again { ", never ask again" } else { "" };
				DebugWindow::say(format!("Answered with {:?}{forced}{never}", answer.action), cx);
			};
			question.ask(&session.downgrade(), window, cx, said);
		});
	}

	fn part(title: &'static str, questions: impl IntoIterator<Item = (&'static str, Make)>, cx: &App) -> AnyElement {
		let buttons =
			questions.into_iter().map(|(label, make)| DebugWindow::button(label, move |_, cx| Self::ask(make, cx)));
		DebugWindow::section(title, "", cx).child(DebugWindow::wrapped().children(buttons)).into_any_element()
	}

	pub fn page(gooey: &Gooey, _: &mut Window, cx: &mut App) -> Div {
		let refusal = DebugWindow::button("Git Refuses", |_, cx| {
			DebugWindow::in_repository(cx, |_, window, cx| {
				window.activate_window();
				Question::show_refusal(&Samples::rejected(), window, cx, |cx| DebugWindow::say("Closed the refusal", cx));
			});
		});
		let switches = [("Use Jujutsu", Tool::Jj), ("Use Git", Tool::Git)].map(|(label, to)| {
			DebugWindow::button(label, move |_, cx| {
				DebugWindow::in_main_window(cx, move |_, window, cx| {
					window.activate_window();
					Switching::confirm(Samples::switch(to), window, cx, |switch, _, cx| {
						DebugWindow::say(format!("Would have started {switch:?}"), cx);
					});
				});
			})
		});
		let runner = gooey.runner.clone();
		let clear = DebugWindow::button("Clear Old Log Entries", move |_, cx| {
			let Ok(runner) = runner.clone() else {
				return;
			};
			DebugWindow::in_main_window(cx, |_, window, cx| {
				window.activate_window();
				Old::ask_in(runner, window, cx, |_, date, cx| {
					DebugWindow::say(format!("Answered with {date:?}"), cx);
				});
			});
		});
		div()
			.child(DebugWindow::section(
				"Every Question",
				"They open over the repository in the main window. A yes does nothing but say at the bottom here what it would have started.",
				cx,
			))
			.child(Self::part("Files and Commits", Self::FILES, cx))
			.child(Self::part("One Commit", Self::COMMITS, cx))
			.child(Self::part("Branches, Tags, Worktrees", Self::BRANCHES, cx))
			.child(Self::part("Remotes", Self::REMOTES, cx))
			.child(Self::part("Stashes", Self::STASHES, cx))
			.child(DebugWindow::section("Others", "", cx).child(DebugWindow::wrapped().child(refusal).child(clear).children(switches)))
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{DebugWindow, Questions},
		crate::sandbox::Sandbox,
		gpui::TestAppContext,
		gpui_component::WindowExt,
	};

	#[test]
	fn ask_test_every_question_opens_over_the_repository() {
		let sandbox = Sandbox::new();
		let folder = sandbox.committed("here", &[("file", b"1\n")]);
		let mut app = TestAppContext::single();
		let (_, _, cx) = DebugWindow::beside_main(&sandbox, &folder, &mut app);
		let questions = [&Questions::FILES[..], &Questions::COMMITS, &Questions::BRANCHES, &Questions::REMOTES];
		let questions = questions.into_iter().chain([&Questions::STASHES[..]]).flatten();
		for (label, make) in questions {
			// nothing is there to push to
			if *label == "Push" {
				continue;
			}
			cx.update(|_, cx| cx.defer(|cx| Questions::ask(*make, cx)));
			cx.run_until_parked();
			assert!(cx.update(|window, cx| window.has_active_dialog(cx)), "{label}");
			cx.update(|window, cx| window.close_all_dialogs(cx));
			cx.run_until_parked();
		}
		let branches = sandbox.git(&folder, &["for-each-ref", "--format=%(refname)"]);
		assert_eq!(branches.output, b"refs/heads/main\n");
	}
}
