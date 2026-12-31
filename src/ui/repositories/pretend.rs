use {
	super::{Notice, Offer, RepositoriesView},
	crate::repository::{Folder, Listed, Move},
	gpui::Context,
	std::path::Path,
};

/// a word about the list or about a new repository
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pretended {
	Done,
	Cloned,
	Removed,
	Moved,
	Failed,
	Long,
}

impl RepositoriesView {
	/// shows a notice as the real thing would leave it, about a folder that is there
	pub fn pretend(&mut self, pretended: Pretended, folder: &Path, cx: &mut Context<Self>) {
		let Some(folder) = Folder::written(folder, folder) else {
			return;
		};
		let notice = match pretended {
			Pretended::Done => Notice::done(String::from("Made up: something is done"), None),
			Pretended::Cloned => Notice::done(String::from("Made up: cloned a repository"), Some(Offer::Open(folder))),
			Pretended::Removed => {
				let listed = Listed { folder, name: String::from("Made up"), group: None };
				Notice::done(String::from("Made up: removed a repository from the list"), Some(Offer::PutBack(listed, None)))
			}
			Pretended::Moved => {
				let from = folder.child("gone".as_ref()).unwrap_or_else(|| folder.clone());
				let back = Move { to: from.clone(), from };
				Notice::done(String::from("Made up: moved a repository"), Some(Offer::MoveBack(back)))
			}
			Pretended::Failed => Notice::failed("Made up: couldn't rename the folder"),
			Pretended::Long => Notice::failed(["Made up: a line of a very long failure."; 30].join("\n")),
		};
		self.notify(notice, cx);
	}
}
