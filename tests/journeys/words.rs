/// the words of the app that more than one step looks for, each in one place for the day when they change
/// what only one journey looks for stands in that journey
pub struct Words;

impl Words {
	// the bar at the top and the rows at the left
	pub const FETCH_IN_BAR: &str = "Fetch";
	pub const PULL_IN_BAR: &str = "Pull";
	pub const PUSH_IN_BAR: &str = "Push";
	pub const APPLY_STASH_IN_BAR: &str = "Apply Stash";
	pub const SAVE_STASH_IN_BAR: &str = "Save Stash";
	pub const REPOSITORIES: &str = "Repositories";
	pub const WORKING_COPY: &str = "Working Copy";
	pub const HISTORY: &str = "History";
	pub const STASHES: &str = "Stashes";

	// the menu bar
	pub const UNDO: &str = "Undo";
	pub const UNDO_HISTORY: &str = "Undo History";
	/// the one of a card, because the bar at the top has another one
	pub const UNDO_ON_CARD: &str = "Undo#2";
	pub const QUIT: &str = "Quit Gooey";
	pub const SHOW_WORKING_COPY: &str = "Show Working Copy";
	pub const NEW_CLONE: &str = "Clone Git Repository…";

	// the titles of the dialogs
	pub const CLONES: &str = "Clone Git Repository";

	// the working copy
	pub const SUBJECT: &str = "Commit Subject";
	pub const COMMIT: &str = "Commit";
	pub const AMEND: &str = "Amend";
	pub const SKIP_HOOKS: &str = "Skip Hooks";
	/// the one in the heading, because the panel below has another one that does the same
	pub const ABORT: &str = "Abort#1";

	// the buttons of the dialogs
	/// what calls a dialog off, by the one it has
	pub const CANCELS: [&str; 3] = ["Cancel", "Abort", "Close"];
	pub const DISCARD: &str = "Discard Changes";
	pub const APPLY_STASH: &str = "Apply Stash";
	pub const STASH_CHANGES: &str = "Stash Changes";
	pub const CREATE_BRANCH: &str = "Create Branch";
	pub const CHERRY_PICK: &str = "Cherry-Pick";
	pub const REVERT: &str = "Revert";
	pub const PULL: &str = "Pull";
	pub const PUSH: &str = "Push HEAD";
	pub const CLONE: &str = "Clone";

	pub const MERGE: &str = "Merge";
	pub const REBASE: &str = "Rebase";
	pub const RESOLVE: &str = "Resolve File";
	pub const REWRITES: &str = "Rewrite History";
	pub const RESET: &str = "Reset";
	pub const CHANGE_SETTINGS: &str = "Change Settings";
	pub const CLEAR: &str = "Clear Entries";
	pub const CREATE_WORKTREE: &str = "Create Worktree";
	pub const REMOVE_WORKTREE: &str = "Remove Worktree";
	pub const CREATE_TAG: &str = "Create Tag";
	pub const DELETE_BRANCH: &str = "Delete Branch";
	/// what aborts for good, by the start of its words, which go on with what it aborts
	pub const ABORTS: &str = "Abort*";

	// the fields and the boxes of the dialogs
	pub const NAME: &str = "Name:";
	pub const MESSAGE: &str = "Message:";
	pub const URL: &str = "URL:";
	pub const FOLDER: &str = "Folder:";
	pub const NEW_FOLDER: &str = "Name";
	pub const CHOOSE: &str = "Choose…";
	pub const DELETES_STASH: &str = "Delete the Stash Afterwards";
	pub const RESTAGES: &str = "Restore Staged Changes";
	pub const REAPPLIES: &str = "Apply the Stash Afterwards";
	pub const MERGE_COMMIT: &str = "Always Create a Merge Commit";
	pub const SQUASHES: &str = "Squash Commits";
	pub const FORCES_DELETION: &str = "Force Deletion";
	pub const KEEPS_CHANGES: &str = "Keep Changes";
	pub const COMMITS_PICK: &str = "Commit the cherry-pick right away";
	pub const COMMITS_REVERT: &str = "Commit the revert right away";

	// the items of the menus of a row, which go on with the name of what they are about
	pub const CHERRY_PICK_ITEM: &str = "Cherry-Pick*";
	pub const REVERT_ITEM: &str = "Revert*";
	pub const RESET_ITEM: &str = "Reset “*";

	// what the app says
	/// what an abort asks before it takes a solution along
	pub const LOSES: [&str; 2] =
		["Abort and Lose These Changes?", "What's in these files, staged or not, is lost for good"];
	pub const REWRITES_MAIN: &str = "Rewrite the History of a Main Branch?";
	pub const TAKES_FROM_MAIN: &str = "takes those commits out from under everyone who has them";
	pub const SOLVED: &str = "Every conflict is resolved";
	pub const REFUSED: &str = "That didn't work";
	pub const NO_WAY_BACK: &str = "Undo can't bring it back";
	/// how the app says that an action can't be undone, or not as long as something else goes on
	pub const STAYS: [&str; 2] = ["can't be undone", "in progress. Finish or abort it first"];
}
