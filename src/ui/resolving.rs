use {
	super::{
		changed_image::ImageChange,
		conflict_view::{ConflictView, UseWhole, WholeView},
		conflicts::{Side, Waits},
		copied::CopiedLine,
		image_heading::ImageHeading,
		message_images::MessageImages,
		session::{Refreshed, Session},
	},
	crate::{
		command::{Invocation, ShellWord},
		git::{self, Action, Conflicted, Half, IndexEntry, NoLines, Sides, Solution},
		jj::{self, Choices, Opened, Resolution, Solved, Target},
		vcs::{self, Commit, Failure, FileState, Version, VersionContent},
	},
	gpui::{
		App, AppContext, Context, Div, Entity, ImageFormat, IntoElement, ParentElement, Pixels, Render, RenderImage,
		Styled, Subscription, SvgRenderer, Task, Text, Window, div, prelude::*,
	},
	gpui_component::{ActiveTheme, v_flex},
	std::{
		collections::BTreeMap,
		path::{Path, PathBuf},
		sync::Arc,
	},
};

/// what git or jj says about a file in conflict when it is asked
enum Found {
	Lines(Conflicted),
	Whole(NoLines, Whole),
	/// a submodule, or something in the place of the file that no side can be written over
	Nothing,
	/// a file of a change, which brings the names of its sides along
	InChange(Opened),
}

/// what each side has of a file that is taken as a whole
#[derive(Clone, PartialEq)]
enum Whole {
	OnDisk(Box<Sides>),
	InChange(Vec<Option<IndexEntry>>),
}

/// a file in conflict that has been on screen, which holds what was picked in it
/// with a view goes what listens to it, and what is still read for it
enum Shown {
	Lines {
		view: Entity<ConflictView>,
		_kept: (Subscription, Task<()>),
	},
	Whole {
		view: Entity<WholeView>,
		file: Whole,
		_kept: (Subscription, Task<()>),
	},
	/// nothing can be picked, and the panel has the commands for it
	Panel,
	/// the same in a change, with the commit that each side can be taken from in a terminal, as far as jj names it
	Apart(Vec<(Side, Option<String>)>),
	Failed(Failure),
}

/// the file in conflict that is selected in the working copy, where i pick what stays of it
/// what was picked in the other files stays for the way back to them, as long as nothing about them changes
pub struct Resolving {
	session: Entity<Session>,
	/// the change of jj that the files are in, and nothing for the working copy of git
	change: Option<Target>,
	/// the one that is on screen, if one is
	path: Option<PathBuf>,
	files: BTreeMap<PathBuf, Shown>,
	_reading: Task<()>,
	/// the files out of sight, whose picks are only for the file as it was then
	_rereading: Vec<Task<()>>,
	_subscriptions: [Subscription; 2],
}

impl Whole {
	/// the file of one side, if that has it
	fn version(&self, half: Half) -> Option<Version> {
		match self {
			Self::OnDisk(sides) => sides.version(half),
			Self::InChange(sides) => {
				let entry = sides.get(half.place())?.as_ref()?;
				Some(Version::Stored(entry.blob.clone()))
			}
		}
	}

	/// how many sides there are
	fn count(&self) -> usize {
		match self {
			Self::OnDisk(_) => 2,
			Self::InChange(sides) => sides.len(),
		}
	}
}

impl Found {
	async fn read_change(repository: jj::Repository, target: Target, path: PathBuf) -> Result<Self, Failure> {
		let commit = repository.commit_of(&target).await?;
		repository.conflict_in(&commit, &path).await.map(Self::InChange)
	}

	async fn read(repository: git::Repository, path: PathBuf) -> Result<Self, Failure> {
		let reason = match repository.conflicted(&path).await? {
			Ok(file) => return Ok(Self::Lines(file)),
			Err(reason) => reason,
		};
		let sides = repository.sides(&path).await?;
		Ok(sides.map_or(Self::Nothing, |sides| Self::Whole(reason, Whole::OnDisk(Box::new(sides)))))
	}
}

impl Resolving {
	pub fn new(session: Entity<Session>, cx: &mut Context<Self>) -> Self {
		let refreshed = cx.subscribe(&session, |this, session, _: &Refreshed, cx| {
			// a status that could not be read says nothing about the files, and none says anything about a change
			if this.change.is_none()
				&& let Some(status) = session.read(cx).status.ready()
			{
				let files = status.files.iter();
				let files = files.filter(|file| matches!(file.state, FileState::Conflicted(_)));
				let files = files.map(|file| file.path.clone()).collect::<Vec<_>>();
				this.keep(&files, cx);
			}
		});
		let changed = cx.observe(&session, |this, _, cx| this.set_busy(cx));
		Self {
			session,
			change: None,
			path: None,
			files: BTreeMap::new(),
			_reading: Task::ready(()),
			_rereading: Vec::new(),
			_subscriptions: [refreshed, changed],
		}
	}

	/// the same for the files that a change of jj has in conflict, whoever shows it says which ones those are
	pub fn in_change(session: Entity<Session>, change: Target, cx: &mut Context<Self>) -> Self {
		Self { change: Some(change), ..Self::new(session, cx) }
	}

	pub fn has_picks(&self, cx: &App) -> bool {
		self.files.values().any(|shown| matches!(shown, Shown::Lines { view, .. } if view.read(cx).has_picks()))
	}

	/// lets go of every file but these, and looks again at the ones with picks that are out of sight
	pub fn keep(&mut self, files: &[PathBuf], cx: &mut Context<Self>) {
		self.files.retain(|path, _| files.contains(path));
		let picked = self.files.keys().filter(|path| self.path.as_ref() != Some(*path) && self.is_picked(path, cx));
		let picked = picked.cloned().collect::<Vec<_>>();
		self._rereading = picked.into_iter().map(|path| self.read(path, cx)).collect();
	}

	/// brings a file on screen, or looks again at the one that is there, or takes it off where no file in conflict is
	/// selected
	pub fn show(&mut self, path: Option<PathBuf>, cx: &mut Context<Self>) {
		self.path = path.clone();
		self._reading = path.map_or_else(|| Task::ready(()), |path| self.read(path, cx));
		cx.notify();
	}

	fn read(&self, path: PathBuf, cx: &mut Context<Self>) -> Task<()> {
		let repository = &self.session.read(cx).repository;
		let read = match (repository.git().cloned(), repository.jj().cloned().zip(self.change.clone())) {
			(Some(repository), _) => cx.background_spawn(Found::read(repository, path.clone())),
			(None, Some((repository, change))) => cx.background_spawn(Found::read_change(repository, change, path.clone())),
			(None, None) => return Task::ready(()),
		};
		cx.spawn(async move |this, cx| {
			let found = read.await;
			// the window may have closed while git was asked
			this.update(cx, |this, cx| this.take(path, found, cx)).ok();
		})
	}

	/// takes in what git said about a file, where everything that is on screen stays unless it is another one now
	fn take(&mut self, path: PathBuf, found: Result<Found, Failure>, cx: &mut Context<Self>) {
		let (found, sides, originals) = match found {
			Ok(Found::InChange(opened)) => {
				let count = opened.sides.len();
				let named = |labels: &[jj::Label]| {
					let sides = labels.iter().enumerate().map(|(place, label)| Side::labeled(label, place, count));
					sides.collect::<Vec<_>>()
				};
				let (sides, originals) = (named(&opened.sides), named(&opened.originals));
				let found = match opened.choices {
					Choices::Nothing => {
						let commits = opened.sides.into_iter().map(|label| label.change.map(|(_, hash)| hash));
						self.files.insert(path, Shown::Apart(sides.into_iter().zip(commits).collect()));
						cx.notify();
						return;
					}
					Choices::Lines(file) => Found::Lines(file),
					Choices::Whole(reason, file) => Found::Whole(reason, Whole::InChange(file)),
				};
				(Ok(found), sides, originals)
			}
			// what failed has no sides
			found if self.change.is_some() => (found, Vec::new(), Vec::new()),
			found => match Waits::of(&self.session, cx) {
				Some(waits) => (found, Vec::from(waits.sides), Vec::new()),
				None => return,
			},
		};
		let shown = match (found, self.files.remove(&path)) {
			// it is solved by now, and the refresh that says so is on its way
			(Err(Failure::ChangedSince), Some(shown)) => shown,
			(Err(error), _) => Shown::Failed(error),
			(Ok(Found::Lines(file)), Some(Shown::Lines { view, _kept })) => {
				match view.update(cx, |view, cx| view.after(file.clone(), sides, cx)) {
					Some(after) => self.lines(file, after.made_from(originals), cx),
					None => Shown::Lines { view, _kept },
				}
			}
			(Ok(Found::Lines(file)), _) => {
				let view = ConflictView::new(file.clone(), sides).made_from(originals);
				self.lines(file, view, cx)
			}
			(Ok(Found::Whole(reason, now)), Some(Shown::Whole { view, file, _kept }))
				if file == now && view.read(cx).is_about(reason, &sides) =>
			{
				Shown::Whole { view, file, _kept }
			}
			(Ok(Found::Whole(reason, file)), _) => self.whole(path.clone(), reason, file, sides, cx),
			(Ok(Found::Nothing | Found::InChange(_)), _) => Shown::Panel,
		};
		self.files.insert(path, shown);
		self.set_busy(cx);
		cx.notify();
	}

	/// shows the lines first, because who wrote them takes git longer
	fn lines(&self, file: Conflicted, view: ConflictView, cx: &mut Context<Self>) -> Shown {
		let repository = self.session.read(cx).repository.git().cloned();
		let view = cx.new(|_| view);
		let resolves = cx.subscribe(&view, |this, _, solution: &Solution, cx| {
			let action = match (&this.change, solution) {
				(Some(target), Solution::Lines(file, picks)) => {
					this.solved(target, &file.path, Solved::Lines(file.clone(), picks.clone()))
				}
				_ => Action::Resolve(Box::new(solution.clone())).into(),
			};
			this.begin(action, cx);
		});
		let reads = view.update(cx, |_, cx| {
			cx.spawn(async move |view, cx| {
				let credits = async move { repository?.credits(&file).await.ok() };
				// without an answer the names of the sides stand alone
				if let Some(credits) = cx.background_spawn(credits).await {
					view.update(cx, |view, cx| view.set_credits(credits, cx)).ok();
				}
			})
		});
		Shown::Lines { view, _kept: (resolves, reads) }
	}

	/// what takes a file of a change out of its conflict
	fn solved(&self, target: &Target, path: &Path, solved: Solved) -> vcs::Action {
		let resolution = Resolution { target: target.clone(), path: path.to_path_buf(), solved };
		jj::Action::Resolve(Box::new(resolution)).into()
	}

	fn whole(&self, path: PathBuf, reason: NoLines, file: Whole, sides: Vec<Side>, cx: &mut Context<Self>) -> Shown {
		let repository = self.session.read(cx).repository.clone();
		let is_named = ImageChange::names_an_image(&path);
		let (kept, used) = (path.clone(), file.clone());
		let view = match (&file, <[Side; 2]>::try_from(sides)) {
			(Whole::OnDisk(file), Ok(sides)) => WholeView::new(path, file.conflict(), reason, sides, file.has_marks),
			(_, sides) => {
				let has = (0..file.count()).map(|place| file.version(Half::at(place)).is_some()).collect::<Vec<_>>();
				WholeView::in_change(path, &has, reason, sides.map_or_else(|sides| sides, Vec::from))
			}
		};
		let view = cx.new(|_| view);
		let resolves = cx.subscribe(&view, move |this, _, whole: &UseWhole, cx| {
			let action = match (whole, &used, &this.change) {
				(UseWhole::Side(half), Whole::OnDisk(file), _) => {
					Action::Resolve(Box::new(Solution::Whole(Sides::clone(file), *half))).into()
				}
				(UseWhole::Side(half), Whole::InChange(file), Some(target)) => {
					this.solved(target, &kept, Solved::Whole(file.clone(), *half))
				}
				(UseWhole::OnDisk, Whole::OnDisk(_), _) => Action::Stage(vec![kept.clone()]).into(),
				// a change has no file of its own on the disk
				_ => return,
			};
			this.begin(action, cx);
		});
		let (read, renderer) = (file.clone(), cx.svg_renderer());
		let reads = view.update(cx, |_, cx| {
			cx.spawn(async move |view, cx| {
				let pictures = cx.background_spawn(async move {
					let mut pictures = Vec::new();
					for place in 0..read.count() {
						let version = read.version(Half::at(place));
						pictures.push(Self::picture(&repository, version, is_named, renderer.clone()).await);
					}
					pictures
				});
				let pictures = pictures.await;
				view.update(cx, |view, cx| view.set_pictures(pictures, cx)).ok();
			})
		});
		Shown::Whole { view, file, _kept: (resolves, reads) }
	}

	/// the file of a side, where it is an image, which only the name says of an svg
	async fn picture(
		repository: &vcs::Repository,
		version: Option<Version>,
		is_named: bool,
		renderer: SvgRenderer,
	) -> Option<Arc<RenderImage>> {
		let content = repository.content(&version?).await;
		let Ok(VersionContent::Bytes(bytes)) = content else {
			return None;
		};
		if !is_named && ImageHeading::format(&bytes)? == ImageFormat::Svg {
			return None;
		}
		MessageImages::alone(repository, bytes, renderer).await
	}

	fn on_screen(&self) -> Option<&Shown> {
		self.files.get(self.path.as_ref()?)
	}

	/// how much of the bottom edge has to stay in sight
	pub fn foot(&self) -> Pixels {
		match self.on_screen() {
			Some(Shown::Lines { .. }) => ConflictView::FOOT,
			_ => Pixels::ZERO,
		}
	}

	fn begin(&self, action: vcs::Action, cx: &mut Context<Self>) {
		self.session.update(cx, |session, cx| {
			session.act(action, cx);
		});
	}

	fn set_busy(&self, cx: &mut Context<Self>) {
		let is_busy = self.session.read(cx).is_busy();
		for shown in self.files.values() {
			match shown {
				Shown::Lines { view, .. } => {
					view.update(cx, |view, cx| view.set_busy(is_busy, cx));
				}
				Shown::Whole { view, .. } => {
					view.update(cx, |view, cx| view.set_busy(is_busy, cx));
				}
				Shown::Panel | Shown::Apart(_) | Shown::Failed(_) => {}
			}
		}
	}

	/// begins what the file list asks for, where staging a file with a pick for every conflict writes what was
	/// picked, and not the markers that are still in it
	/// gives back the numbers of the changes that this takes
	pub fn act(this: &Entity<Self>, action: Action, cx: &mut App) -> Vec<u64> {
		let this = this.read(cx);
		let (actions, session) = (this.as_picked(action, cx), this.session.clone());
		session.update(cx, |session, cx| {
			let actions = actions.into_iter();
			actions.map(|action| session.act(action, cx)).collect()
		})
	}

	fn is_picked(&self, path: &Path, cx: &App) -> bool {
		self.solution(path, cx).is_some()
	}

	/// what is picked in a file, once every conflict of it has a pick
	fn solution(&self, path: &Path, cx: &App) -> Option<Solution> {
		match self.files.get(path)? {
			Shown::Lines { view, .. } => view.read(cx).solution(),
			_ => None,
		}
	}

	/// what the sides of a file are that jj only takes as a whole, and how to go on with it
	fn apart(&self, sides: &[(Side, Option<String>)], cx: &App) -> Div {
		const LINES: [&str; 4] = ["take side 1", "take side 2", "take side 3", "take side 4"];
		let path = self.path.as_deref().unwrap_or(Path::new("")).to_string_lossy();
		let file = format!("root-file:{}", Invocation::quoted(&path));
		let change = match &self.change {
			Some(Target::Change(name) | Target::Commit(name)) => Commit::short(name),
			_ => "@",
		};
		let mut lines = LINES.into_iter();
		let sides = sides.iter().enumerate().map(|(place, (side, commit))| {
			let command = commit.as_ref().zip(lines.next()).map(|(commit, line)| {
				let command = format!("jj restore --from {commit} --into {change} {}", ShellWord(file.as_bytes()));
				CopiedLine::new(line, command.into())
			});
			v_flex()
				.gap_1()
				.child(side.beside(Half::at(place), side.detail.clone().unwrap_or_default(), cx))
				.children(command)
		});
		let why = "One side of this file is a link, a folder or a submodule, or the sides can't be told apart. jj has no way \
		           to resolve that here. Each of these commands takes the file from one side, so run one of them in Terminal.";
		v_flex()
			.debug_selector(|| String::from("apart"))
			.p_4()
			.gap_4()
			.text_sm()
			.child(div().text_color(cx.theme().muted_foreground).child(Text::new("why".into(), why.into())))
			.children(sides)
	}

	fn as_picked(&self, action: Action, cx: &App) -> Vec<Action> {
		let Action::Stage(mut paths) = action else {
			return vec![action];
		};
		let mut actions = Vec::new();
		paths.retain(|path| {
			let solution = self.solution(path, cx);
			let is_picked = solution.is_some();
			actions.extend(solution.map(|solution| Action::Resolve(Box::new(solution))));
			!is_picked
		});
		if !paths.is_empty() {
			actions.push(Action::Stage(paths));
		}
		actions
	}
}

impl Render for Resolving {
	fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
		let pane = div().size_full();
		let theme = cx.theme();
		let message = |words: String, color| {
			let words = Text::new("message".into(), words.into());
			div().p_3().text_color(color).child(words)
		};
		match self.on_screen() {
			Some(Shown::Lines { view, .. }) => pane.child(view.clone()),
			Some(Shown::Whole { view, .. }) => pane.child(view.clone()),
			Some(Shown::Panel) => pane.children(Waits::of(&self.session, cx).map(|waits| waits.panel(cx))),
			Some(Shown::Apart(sides)) => pane.child(self.apart(sides, cx)),
			Some(Shown::Failed(error)) => pane.child(message(error.to_string(), theme.danger)),
			None => pane.child(message(String::from("Loading conflicts\u{2026}"), theme.muted_foreground)),
		}
	}
}

#[cfg(test)]
mod tests {
	use {
		super::Resolving,
		crate::{
			git::Half,
			sandbox::Sandbox,
			settings::{Hooked, SettingsFile},
			ui::{Commit, image_heading::ImageHeading, main_window::Shown},
		},
		gpui::{KeyUpEvent, Keystroke, Modifiers, SvgRenderer, TestAppContext, point, px},
		std::{
			fs,
			path::{Path, PathBuf},
			sync::Arc,
			thread,
			time::Duration,
		},
	};

	impl Sandbox {
		/// a merge that stops at every one of these files, each with what it was before and what both sides made of it
		fn stopped_at(&self, files: &[(&str, [&str; 3])]) -> PathBuf {
			let named = |version: usize| files.iter().map(move |(name, all)| (*name, all[version]));
			let start = named(0).map(|(name, content)| (name, content.as_bytes()));
			let folder = self.committed("stopped", &start.collect::<Vec<_>>());
			let commit = |version: usize| {
				for (name, content) in named(version) {
					fs::write(folder.join(name), content).expect("written");
				}
				self.git(&folder, &["commit", "--quiet", "--all", "--message=change"]);
			};
			self.git(&folder, &["checkout", "--quiet", "-b", "topic"]);
			commit(2);
			self.git(&folder, &["checkout", "--quiet", "main"]);
			commit(1);
			self.stops(&folder, &["merge", "topic"]);
			folder
		}
	}

	const TWO: [&str; 3] = ["a\nk\nl\nm\nn\nb\n", "a1\nk\nl\nm\nn\nb1\n", "a2\nk\nl\nm\nn\nb2\n"];

	impl Shown<'_> {
		fn press(&mut self, button: &'static str) {
			self.click(button, Modifiers::none());
		}

		fn sees(&mut self, selector: &'static str) -> bool {
			self.cx.debug_bounds(selector).is_some()
		}

		/// whether a screen reader is given exactly these words
		fn is_said(&mut self, words: &str) -> bool {
			self.cx.simulate_accessibility_activation();
			let tree = self.cx.update(|window, cx| {
				window.draw(cx).clear(cx);
				window.debug_a11y_tree_json()
			});
			let tree = tree.expect("a tree");
			["value", "label"].iter().any(|kind| tree.contains(&format!("\"{kind}\": \"{words}\"")))
		}

		/// the box at the left end of a row, which leaves what is on screen as it is
		fn tick(&mut self, row: &'static str) {
			let row = self.until(row, |shown| shown.cx.debug_bounds(row));
			let place = point(row.left() + px(14.), row.center().y);
			self.cx.simulate_click(place, Modifiers::none());
			self.settle();
		}

		/// whether every conflict of a file has a pick, on screen or not
		fn is_picked(&mut self, name: &str) -> bool {
			let working_copy = self.working_copy();
			let resolving = working_copy.read_with(self.cx, |view, _| view.resolving().clone());
			resolving.read_with(self.cx, |resolving, cx| resolving.solution(Path::new(name), cx).is_some())
		}

		fn report(&self) -> Option<Result<String, String>> {
			self.session(|session| match session.report.as_ref()? {
				Ok(report) => Some(Ok(report.words.clone())),
				Err(error) => Some(Err(error.to_string())),
			})
		}
	}

	#[test]
	fn picture_test_every_kind_that_a_change_shows_is_also_shown_in_a_conflict() {
		let sandbox = Sandbox::new();
		for (kind, height, width) in
			[("png", "20", "40"), ("bmp", "20", "40"), ("tiff", "20", "40"), ("com.microsoft.ico", "32", "32")]
		{
			// the name says nothing about what is in it
			let folder = sandbox.committed(kind, &[("logo", b"\0")]);
			let (theirs, ours) =
				(ImageHeading::made(&sandbox, kind, height, width), ImageHeading::made(&sandbox, kind, width, height));
			let commit = |content: &[u8]| {
				fs::write(folder.join("logo"), content).expect("written");
				sandbox.git(&folder, &["commit", "--quiet", "--all", "--message=change"]);
			};
			sandbox.git(&folder, &["checkout", "--quiet", "-b", "topic"]);
			commit(&theirs);
			sandbox.git(&folder, &["checkout", "--quiet", "main"]);
			commit(&[&ours[..], b"\0"].concat());
			sandbox.stops(&folder, &["merge", "topic"]);
			let repository = sandbox.open(&folder);
			let sides = smol::block_on(repository.sides(Path::new("logo")));
			let sides = sides.expect("an answer").expect("both sides");
			let pictured = repository.into();
			for (half, expected) in [(Half::Here, (height, width)), (Half::There, (width, height))] {
				let renderer = SvgRenderer::new(Arc::new(()));
				let picture = Resolving::picture(&pictured, sides.version(half), false, renderer);
				let size = smol::block_on(picture).expect(kind).size(0);
				let size = (size.width.0.to_string(), size.height.0.to_string());
				let expected = (String::from(expected.0), String::from(expected.1));
				assert_eq!(size, expected, "{kind} {half:?}");
			}
		}
	}

	#[test]
	fn show_test_picks_stay_while_another_file_shows_and_go_once_their_own_file_changes() {
		let sandbox = Sandbox::new();
		let folder = sandbox.stopped_at(&[("one", TWO), ("two", TWO)]);
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(&sandbox, &folder, &mut app);
		shown.press("file one");
		shown.press("left 0");
		// the other file has picks of its own
		shown.press("file two");
		shown.until("two", |shown| shown.cx.debug_bounds("left 0").map(drop));
		shown.press("right 1");
		shown.press("file one");
		shown.settle();
		shown.press("change 0");
		shown.press("left 0");
		shown.press("both 1");
		// what stands around the conflicts is changed in an editor, and the picks were made for something else
		let edited = fs::read_to_string(folder.join("one")).expect("a file") + "typed\n";
		fs::write(folder.join("one"), &edited).expect("written");
		shown.settle();
		shown.until("open again", |shown| shown.cx.debug_bounds("left 1").map(drop));
		shown.press("resolve");
		shown.settle();
		assert_eq!(fs::read_to_string(folder.join("one")).ok(), Some(edited));
		shown.press("left 0");
		shown.press("both 1");
		shown.press("resolve");
		shown.settle();
		let solved = "a1\nk\nl\nm\nn\nb1\nb2\ntyped\n";
		assert_eq!(fs::read_to_string(folder.join("one")).expect("a file"), solved);
		// the change of the first file took nothing from the second one
		shown.press("file two");
		shown.press("change 1");
		assert!(shown.sees("left 0") && shown.sees("left 1"));
	}

	#[test]
	fn lines_test_card_about_the_last_file_leaves_the_foot_of_the_next_one_in_sight() {
		let sandbox = Sandbox::new();
		let folder = sandbox.stopped_at(&[("one", TWO), ("two", TWO)]);
		fs::write(folder.join("plain"), "new\n").expect("written");
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(&sandbox, &folder, &mut app);
		shown.press("file one");
		shown.press("all 1");
		shown.press("resolve");
		shown.settle();
		shown.press("file two");
		let foot = shown.until("the foot", |shown| shown.cx.debug_bounds("picker foot"));
		let card = shown.cx.debug_bounds("report").expect("a card");
		assert!(card.bottom() < foot.top(), "{card:?} {foot:?}");
		// without the picker it is where it always is
		shown.press("file plain");
		shown.settle();
		let card = shown.cx.debug_bounds("report").expect("a card");
		assert!(card.bottom() > foot.top(), "{card:?} {foot:?}");
	}

	#[test]
	fn as_picked_test_space_and_the_menu_resolve_what_is_picked_and_otherwise_stages_the_file_as_it_is() {
		let both = &["right 0", "right 1"][..];
		for (picks, stages) in [(both, "space"), (both, "down down enter"), (&both[..1], "space")] {
			let sandbox = Sandbox::new();
			let folder = sandbox.stopped_at(&[("one", TWO), ("two", TWO)]);
			let mut app = TestAppContext::single();
			let mut shown = Shown::new(&sandbox, &folder, &mut app);
			let start = sandbox.snapshot(&folder);
			let markers = fs::read(folder.join("one")).expect("a file");
			shown.press("file one");
			for pick in picks {
				shown.press(pick);
			}
			if stages != "space" {
				shown.open_menu("file one");
			}
			// the buttons leave the keyboard with the list
			shown.cx.simulate_keystrokes(stages);
			shown.settle();
			let (staged, card) = match picks.len() {
				2 => (TWO[2].as_bytes().to_vec(), Some(Ok(String::from("Resolved one")))),
				_ => (markers, None),
			};
			assert_eq!(sandbox.staged(&folder, "one"), staged, "{picks:?} {stages}");
			assert_eq!(fs::read(folder.join("one")).ok(), Some(staged));
			assert_eq!(shown.report(), card);
			shown.cx.simulate_keystrokes("cmd-z");
			shown.settle();
			assert_eq!(sandbox.snapshot(&folder), start);
			// what comes back is the conflict and not the picks
			shown.until("the conflict", |shown| shown.cx.debug_bounds("left 0").map(drop));
		}
	}

	#[test]
	fn as_picked_test_files_picked_together_each_get_what_was_picked_in_them() {
		let sandbox = Sandbox::new();
		let folder = sandbox.stopped_at(&[("one", TWO), ("two", TWO)]);
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(&sandbox, &folder, &mut app);
		shown.press("file one");
		shown.press("all 1");
		shown.click("file two", Modifiers::shift());
		shown.cx.simulate_keystrokes("space");
		shown.settle();
		assert_eq!(sandbox.staged(&folder, "one"), TWO[2].as_bytes());
		let markers = fs::read(folder.join("two")).expect("a file");
		assert!(markers.starts_with(b"<<<<<<< "));
		assert_eq!(sandbox.staged(&folder, "two"), markers);
	}

	#[test]
	fn new_test_file_solved_by_hand_while_another_one_shows_is_staged_as_it_was_solved() {
		for (leaves, stages) in [("file two", "tick"), ("file plain", "tick"), ("file two", "space")] {
			let sandbox = Sandbox::new();
			let folder = sandbox.stopped_at(&[("one", TWO), ("two", TWO)]);
			fs::write(folder.join("plain"), "new\n").expect("written");
			let mut app = TestAppContext::single();
			let mut shown = Shown::new(&sandbox, &folder, &mut app);
			shown.press("file one");
			shown.press("all 1");
			let modifiers = match stages {
				"space" => Modifiers::shift(),
				_ => Modifiers::none(),
			};
			shown.click(leaves, modifiers);
			shown.settle();
			// nothing changed in the file, so its picks are still for it
			assert!(shown.is_picked("one"), "{leaves} {stages}");
			fs::write(folder.join("one"), "solved\n").expect("written");
			shown.settle();
			shown.until("read again", |shown| (!shown.is_picked("one")).then_some(()));
			match stages {
				"space" => {
					shown.cx.simulate_keystrokes("space");
					shown.settle();
					let markers = fs::read(folder.join("two")).expect("a file");
					assert_eq!(sandbox.staged(&folder, "two"), markers);
				}
				_ => shown.tick("file one"),
			}
			assert_eq!(shown.report(), None, "{leaves} {stages}");
			assert_eq!(sandbox.staged(&folder, "one"), b"solved\n");
			assert_eq!(fs::read(folder.join("one")).ok(), Some(b"solved\n".into()));
		}
	}

	#[test]
	fn whole_test_file_is_kept_as_it_is_with_its_marks_and_undo_brings_all_three_versions_back() {
		const GUIDE: [&str; 3] = [
			"<<<<<<< HEAD\nmine\n=======\nyours\n>>>>>>> topic\n\nold\n",
			"<<<<<<< HEAD\nmine\n=======\nyours\n>>>>>>> topic\n\nhere\n",
			"<<<<<<< HEAD\nmine\n=======\nyours\n>>>>>>> topic\n\nthere\n",
		];
		let pictures = ["a\0old", "a\0here", "a\0there"];
		for (name, versions, edited, has_marks) in
			[("-guide", GUIDE, None, true), ("solved", TWO, Some("a3\r\nno end"), false), ("picture", pictures, None, false)]
		{
			let sandbox = Sandbox::new();
			let folder = sandbox.stopped_at(&[(name, versions)]);
			if let Some(edited) = edited {
				fs::write(folder.join(name), edited).expect("written");
			}
			let mut app = TestAppContext::single();
			let mut shown = Shown::new(&sandbox, &folder, &mut app);
			let start = sandbox.snapshot(&folder);
			let disk = fs::read(folder.join(name)).expect("a file");
			let row = Box::leak(format!("file {name}").into_boxed_str());
			shown.press(row);
			shown.until("the button", |shown| shown.cx.debug_bounds("keep").map(drop));
			assert_eq!(shown.sees("marks"), has_marks, "{name}");
			shown.press("keep");
			shown.settle();
			assert!(!shown.asks());
			assert_eq!(sandbox.snapshot(&folder).files, start.files, "{name}");
			assert_eq!(sandbox.staged(&folder, name), disk, "{name}");
			let unmerged = sandbox.text(&folder, &["ls-files", "--unmerged"]);
			assert_eq!(unmerged, "", "{name}");
			shown.cx.simulate_keystrokes("cmd-z");
			shown.settle();
			assert_eq!(sandbox.snapshot(&folder), start, "{name}");
		}
	}

	#[test]
	fn whole_test_file_that_is_gone_from_disk_can_not_be_kept() {
		let sandbox = Sandbox::new();
		let folder = sandbox.stopped_at(&[("one", TWO)]);
		fs::remove_file(folder.join("one")).expect("removed");
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(&sandbox, &folder, &mut app);
		shown.press("file one");
		shown.until("the sides", |shown| shown.cx.debug_bounds("whole 0").map(drop));
		assert!(!shown.sees("keep"));
		// it is back, and the button with it
		fs::write(folder.join("one"), "mine\n").expect("written");
		shown.settle();
		shown.until("the button", |shown| shown.cx.debug_bounds("keep").map(drop));
	}

	#[test]
	fn resolve_test_file_that_was_saved_behind_the_screen_stays_as_it_was_saved() {
		let sandbox = Sandbox::new();
		let folder = sandbox.stopped_at(&[("one", TWO)]);
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(&sandbox, &folder, &mut app);
		shown.press("file one");
		shown.press("all 0");
		shown.until("on", |shown| shown.cx.debug_bounds("change 1").map(drop));
		let place = shown.place("resolve");
		// nobody has told the app by the time of the click
		fs::write(folder.join("one"), "mine\n").expect("written");
		shown.cx.simulate_click(place, Modifiers::none());
		shown.settle();
		assert_eq!(fs::read_to_string(folder.join("one")).ok().as_deref(), Some("mine\n"));
		let words = String::from("A file has changed since Gooey read it, so nothing was done. Try again");
		assert_eq!(shown.report(), Some(Err(words)));
		// no line of it is git's anymore, so only a whole file can be taken
		shown.until("the whole file", |shown| shown.cx.debug_bounds("whole 0").map(drop));
	}

	#[test]
	fn resolve_test_neither_a_file_nor_a_rebase_takes_what_i_typed_or_my_tick_and_a_merge_only_the_words() {
		for rebases in [false, true] {
			let sandbox = Sandbox::new();
			let folder = sandbox.stopped_at(&[("one", TWO)]);
			if rebases {
				sandbox.git(&folder, &["merge", "--abort"]);
				sandbox.stops(&folder, &["rebase", "topic"]);
			}
			Sandbox::with_hook(&folder, "commit-msg", "exit 1");
			let mut app = TestAppContext::single();
			let mut shown = Shown::new(&sandbox, &folder, &mut app);
			shown.press("file one");
			let settings = SettingsFile::open(sandbox.root().join("ticks.json"));
			let working_copy = shown.working_copy();
			let area = working_copy.read_with(shown.cx, |view, _| view.commit_area().expect("an area").clone());
			let mine = (String::from("my words"), String::from("and more"));
			shown.cx.update(|window, cx| {
				cx.set_global(settings.expect("settings"));
				SettingsFile::skip_hooks(&folder, Hooked::Commit, true, cx);
				area.update(cx, |area, cx| area.fill(&mine, window, cx));
			});
			let left = |shown: &mut Shown| {
				shown.cx.executor().advance_clock(Duration::from_secs(1));
				shown.settle();
				let typed = area.read_with(shown.cx, |area, cx| area.typed(cx));
				let skips = shown.cx.update(|_, cx| SettingsFile::skips_hooks(&folder, Hooked::Commit, cx));
				(typed, sandbox.open(&folder).draft().read(), skips)
			};
			shown.press("all 1");
			shown.press("resolve");
			shown.settle();
			assert_eq!(sandbox.text(&folder, &["ls-files", "--unmerged"]), "");
			assert_eq!(left(&mut shown), (mine.clone(), mine.clone(), true));
			let nothing = Default::default();
			let (typed, subject) = match rebases {
				true => {
					fs::remove_file(folder.join(".git/hooks/commit-msg")).expect("removed");
					shown.press("continue");
					(&mine, "change")
				}
				false => {
					shown.cx.dispatch_action(Commit);
					(&nothing, "my words")
				}
			};
			shown.until("over", |shown| (!shown.session(|session| session.waits().is_some())).then_some(()));
			assert_eq!(left(&mut shown), (typed.clone(), typed.clone(), true));
			let made = sandbox.text(&folder, &["log", "-1", "--format=%s"]);
			assert_eq!(made, subject);
		}
	}

	#[test]
	fn lines_test_keys_alone_lead_from_the_list_to_the_buttons_and_resolve_the_file() {
		let sandbox = Sandbox::new();
		let folder = sandbox.stopped_at(&[("one", TWO)]);
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(&sandbox, &folder, &mut app);
		shown.press("file one");
		shown.until("the buttons", |shown| shown.cx.debug_bounds("all 1").map(drop));
		// a button is pressed once the key comes up again
		let press = |shown: &mut Shown, keys: &str| {
			shown.cx.simulate_keystrokes(keys);
			let keystroke = Keystroke::parse("space").expect("a key");
			shown.cx.simulate_event(KeyUpEvent { keystroke });
		};
		// past the list and the button for all of the first side
		press(&mut shown, "tab tab tab space");
		shown.until("picked", |shown| shown.cx.debug_bounds("change 1").map(drop));
		// past the two buttons that change a pick
		press(&mut shown, "tab tab tab space");
		shown.settle();
		assert_eq!(sandbox.staged(&folder, "one"), TWO[2].as_bytes());
	}

	#[test]
	fn whole_test_file_that_one_side_deleted_goes_or_stays_and_comes_back() {
		for (button, is_there) in [("whole 0", false), ("whole 1", true)] {
			let sandbox = Sandbox::new();
			let folder = sandbox.committed("gone", &[("file", b"1\n"), ("other", b"1\n")]);
			sandbox.git(&folder, &["checkout", "--quiet", "-b", "topic"]);
			sandbox.commit(&folder, "file", "2\n");
			sandbox.git(&folder, &["checkout", "--quiet", "main"]);
			sandbox.git(&folder, &["rm", "--quiet", "file"]);
			sandbox.git(&folder, &["commit", "--quiet", "--message=gone"]);
			sandbox.stops(&folder, &["merge", "topic"]);
			let mut app = TestAppContext::single();
			let mut shown = Shown::new(&sandbox, &folder, &mut app);
			let start = sandbox.snapshot(&folder);
			shown.press("file file");
			shown.press(button);
			shown.settle();
			let content = fs::read_to_string(folder.join("file")).ok();
			assert_eq!(content.as_deref(), is_there.then_some("2\n"));
			assert_eq!(sandbox.text(&folder, &["ls-files", "--unmerged"]), "", "{button}");
			assert_eq!(shown.report(), Some(Ok(String::from("Resolved file"))));
			shown.cx.simulate_keystrokes("cmd-z");
			shown.settle();
			assert_eq!(sandbox.snapshot(&folder), start, "{button}");
		}
	}

	#[test]
	fn show_test_submodule_in_conflict_offers_no_side_and_keeps_the_commands() {
		let sandbox = Sandbox::new();
		let folder = sandbox.holding_a_submodule("outer");
		let inner = folder.join("inner");
		let commit = |branch: &'static str| {
			sandbox.git(&inner, &["checkout", "--quiet", "-b", branch, "HEAD~0"]);
			sandbox.commit(&inner, "file", branch);
			sandbox.git(&folder, &["commit", "--quiet", "--all", "--message=inner"]);
		};
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "topic"]);
		commit("one");
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		sandbox.git(&inner, &["checkout", "--quiet", "HEAD~1"]);
		commit("two");
		sandbox.stops(&folder, &["merge", "topic"]);
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(&sandbox, &folder, &mut app);
		shown.press("file inner");
		shown.until("the panel", |shown| shown.cx.debug_bounds("conflict panel").map(drop));
		shown.settle();
		assert!(shown.sees("conflict panel"));
		assert!(!shown.sees("whole 0") && !shown.sees("whole 1"));
	}

	#[test]
	fn show_test_names_that_are_no_text_or_look_like_an_option_get_their_own_solution() {
		let names = ["-f", "with\nline", "\u{fc}\u{308} x"];
		let sandbox = Sandbox::new();
		let folder = sandbox.stopped_at(&names.map(|name| (name, TWO)));
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(&sandbox, &folder, &mut app);
		for (row, name) in ["file -f", "file with\nline", "file \u{fc}\u{308} x"].into_iter().zip(names) {
			shown.press(row);
			shown.settle();
			shown.press("all 1");
			shown.press("resolve");
			shown.settle();
			let solved = fs::read_to_string(folder.join(Path::new(name)));
			assert_eq!(solved.ok().as_deref(), Some(TWO[2]), "{name:?}");
		}
		assert_eq!(sandbox.text(&folder, &["ls-files", "--unmerged"]), "");
	}

	#[test]
	fn whole_test_file_that_a_sparse_checkout_leaves_out_can_be_kept_and_staged_too() {
		let mut left_in_conflict = Vec::new();
		for stages in ["keep", "space"] {
			let sandbox = Sandbox::new();
			let versions = ["a\0old", "a\0here", "a\0there"];
			let folder = sandbox.stopped_at(&[("file", versions), ("beside", TWO)]);
			sandbox.git(&folder, &["merge", "--abort"]);
			sandbox.git(&folder, &["sparse-checkout", "set", "--no-cone", "/beside"]);
			assert!(!folder.join("file").exists(), "the test needs it left out");
			sandbox.stops(&folder, &["merge", "topic"]);
			let mut app = TestAppContext::single();
			let mut shown = Shown::new(&sandbox, &folder, &mut app);
			shown.press("file file");
			shown.until("the button", |shown| shown.cx.debug_bounds("keep").map(drop));
			match stages {
				"keep" => shown.press("keep"),
				_ => shown.cx.simulate_keystrokes("space"),
			}
			shown.settle();
			let unmerged = sandbox.text(&folder, &["ls-files", "--unmerged", "file"]);
			if !unmerged.is_empty() {
				left_in_conflict.push((stages, shown.report()));
			}
		}
		assert_eq!(left_in_conflict, []);
	}

	#[test]
	fn show_test_picks_stay_when_a_fetch_moves_the_branch_of_a_side_and_the_file_is_the_same() {
		let mut lost = Vec::new();
		for (moves, stops) in [
			("refs/remotes/origin/topic", &["merge", "origin/topic"][..]),
			("refs/remotes/origin/main", &["rebase", "origin/main"]),
		] {
			let sandbox = Sandbox::new();
			let folder = sandbox.committed("fetched", &[("one", TWO[0].as_bytes())]);
			sandbox.git(&folder, &["checkout", "--quiet", "-b", "topic"]);
			sandbox.commit(&folder, "one", TWO[2]);
			sandbox.git(&folder, &["checkout", "--quiet", "main"]);
			sandbox.commit(&folder, "one", TWO[1]);
			let (mine, other) = match stops[0] {
				"merge" => ("main", "topic"),
				_ => ("topic", "main"),
			};
			sandbox.git(&folder, &["update-ref", moves, other]);
			// what somebody pushes while i pick
			sandbox.git(&folder, &["checkout", "--quiet", other]);
			sandbox.commit(&folder, "later", "later\n");
			sandbox.git(&folder, &["checkout", "--quiet", mine]);
			sandbox.stops(&folder, stops);
			let mut app = TestAppContext::single();
			let mut shown = Shown::new(&sandbox, &folder, &mut app);
			shown.press("file one");
			shown.press("all 1");
			shown.settle();
			assert!(shown.is_picked("one"), "{stops:?}");
			sandbox.git(&folder, &["update-ref", moves, other]);
			shown.settle();
			// the answer about the file comes after the one about the repository, and nothing tells of it
			for _ in 0..100 {
				thread::sleep(Duration::from_millis(20));
				shown.cx.run_until_parked();
			}
			if !shown.is_picked("one") {
				lost.push(stops);
			}
		}
		assert_eq!(lost, [&[""; 0][..]; 0]);
	}

	#[test]
	fn solved_bar_test_deleted_file_stays_in_the_list_and_change_brings_the_conflict_back() {
		for keeps in [false, true] {
			let sandbox = Sandbox::new();
			let folder = sandbox.committed("gone", &[("file", b"1\n"), ("other", b"1\n")]);
			sandbox.git(&folder, &["checkout", "--quiet", "-b", "topic"]);
			sandbox.commit(&folder, "file", "2\n");
			sandbox.git(&folder, &["checkout", "--quiet", "main"]);
			sandbox.git(&folder, &["rm", "--quiet", "file"]);
			sandbox.git(&folder, &["commit", "--quiet", "--message=gone"]);
			sandbox.stops(&folder, &["merge", "topic"]);
			let mut app = TestAppContext::single();
			let mut shown = Shown::new(&sandbox, &folder, &mut app);
			let start = sandbox.snapshot(&folder);
			shown.press("file file");
			assert!(!shown.sees("solved bar"));
			shown.press(if keeps { "whole 1" } else { "whole 0" });
			shown.settle();
			let solved = sandbox.snapshot(&folder);
			let listed = sandbox.text(&folder, &["status", "--porcelain"]);
			assert_eq!(listed, if keeps { "A  file" } else { "" });
			// it is still picked, and says what became of it
			assert!(shown.sees("file file") && shown.sees("solved bar"), "{keeps}");
			if !keeps {
				let words = "This file is deleted, and Git lists no change of it.";
				shown.until(words, |shown| shown.is_said(words).then_some(()));
				// nothing of it can be staged, taken out or thrown away
				let undoable = sandbox.undoable(&folder);
				let keys = ["space", "cmd-backspace", "cmd-shift-backspace", "cmd-shift-a", "cmd-alt-shift-a"];
				for keys in keys {
					shown.cx.simulate_keystrokes(keys);
					shown.settle();
					assert!(!shown.asks(), "{keys}");
					assert_eq!(sandbox.snapshot(&folder), solved, "{keys}");
					assert_eq!(sandbox.undoable(&folder), undoable, "{keys}");
					assert!(shown.sees("solved bar"), "{keys}");
				}
				shown.tick("file file");
				assert_eq!(sandbox.snapshot(&folder), solved);
			}
			shown.press("reopen");
			shown.settle();
			assert_eq!(sandbox.snapshot(&folder), start, "{keeps}");
			let words = String::from("Reopened conflict in file");
			assert_eq!(shown.report(), Some(Ok(words)));
			// and so is the choice
			shown.until("the sides", |shown| shown.cx.debug_bounds("whole 0").map(drop));
			assert!(!shown.sees("solved bar"));
			shown.cx.simulate_keystrokes("cmd-z");
			shown.settle();
			assert_eq!(sandbox.snapshot(&folder), solved, "{keeps}");
			assert!(shown.sees("file file") && shown.sees("solved bar"), "{keeps}");
		}
	}

	#[test]
	fn solved_bar_test_file_solved_in_a_terminal_shows_until_the_commit_or_the_abort() {
		for ends in [&["commit", "--quiet", "--no-edit"][..], &["merge", "--abort"]] {
			let sandbox = Sandbox::new();
			let folder = sandbox.stopped_at(&[("one", TWO), ("two", TWO)]);
			let mut app = TestAppContext::single();
			let mut shown = Shown::new(&sandbox, &folder, &mut app);
			shown.press("file one");
			// one is as in the last commit, so git lists no change of it, and two is a solution of my own
			fs::write(folder.join("one"), TWO[1]).expect("written");
			fs::write(folder.join("two"), "mine\n").expect("written");
			sandbox.git(&folder, &["add", "one", "two"]);
			shown.settle();
			let listed = sandbox.text(&folder, &["status", "--porcelain"]);
			assert_eq!(listed, "M  two", "the test needs no change of one");
			for file in ["file one", "file two"] {
				shown.press(file);
				shown.until(file, |shown| shown.cx.debug_bounds("reopen").map(drop));
			}
			let files = shown.session(|session| session.files().len());
			assert_eq!(files, 1, "only what the commit takes counts");
			sandbox.git(&folder, ends);
			shown.settle();
			assert!(!shown.sees("file one") && !shown.sees("file two"), "{ends:?}");
			assert!(!shown.sees("solved bar"), "{ends:?}");
		}
	}

	#[test]
	fn solved_bar_test_conflict_that_is_opened_again_has_no_picks_of_the_time_before() {
		let sandbox = Sandbox::new();
		let folder = sandbox.stopped_at(&[("one", TWO), ("two", TWO)]);
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(&sandbox, &folder, &mut app);
		let start = sandbox.snapshot(&folder);
		shown.press("file one");
		shown.press("all 0");
		shown.press("resolve");
		shown.settle();
		shown.press("file one");
		shown.press("reopen");
		shown.settle();
		assert_eq!(sandbox.snapshot(&folder), start);
		shown.until("open", |shown| shown.cx.debug_bounds("left 0").map(drop));
		assert!(!shown.is_picked("one"));
		// the way back of the way back, one step after the other
		for _ in 0..2 {
			shown.cx.simulate_keystrokes("cmd-z");
			shown.settle();
		}
		assert_eq!(sandbox.snapshot(&folder), start);
	}

	#[test]
	fn solved_bar_test_no_side_is_named_once_the_file_on_disk_is_not_as_staged() {
		let whole = "used for the whole file";
		let deletes = "used for the whole file, which deletes it";
		// what both sides made of the file, and what the bar says of topic
		for [here, there, words] in [["here\n", "there\n", whole], ["here\n", "", deletes], ["", "there\n", whole]] {
			let sandbox = Sandbox::new();
			let folder = sandbox.committed("unstaged", &[("file", b"old\n"), ("other", b"1\n")]);
			let commit = |content: &str| {
				match content {
					"" => fs::remove_file(folder.join("file")),
					content => fs::write(folder.join("file"), content),
				}
				.expect("changed");
				sandbox.git(&folder, &["commit", "--quiet", "--all", "--message=change"]);
			};
			sandbox.git(&folder, &["checkout", "--quiet", "-b", "topic"]);
			commit(there);
			sandbox.git(&folder, &["checkout", "--quiet", "main"]);
			commit(here);
			sandbox.stops(&folder, &["merge", "topic"]);
			let mut app = TestAppContext::single();
			let mut shown = Shown::new(&sandbox, &folder, &mut app);
			shown.press("file file");
			match here.is_empty() || there.is_empty() {
				true => shown.press("whole 1"),
				false => {
					shown.press("all 1");
					shown.press("resolve");
				}
			}
			shown.settle();
			let left = sandbox.snapshot(&folder).files;
			assert!(shown.is_said(words), "{here:?} {there:?}");
			// takes it out of the commit and leaves the lines of topic on the disk
			shown.tick("file file");
			assert_eq!(sandbox.snapshot(&folder).files, left);
			assert!(shown.sees("solved bar"), "{here:?} {there:?}");
			assert!(shown.is_said("Resolved"), "{here:?} {there:?}");
			for words in [whole, deletes] {
				assert!(!shown.is_said(words), "{here:?} {there:?}");
			}
		}
	}

	#[test]
	fn solved_bar_test_submodule_has_no_bar_and_no_row_of_its_own() {
		let sandbox = Sandbox::new();
		let folder = sandbox.holding_a_submodule("outer");
		let inner = folder.join("inner");
		let commit = |branch: &'static str| {
			sandbox.git(&inner, &["checkout", "--quiet", "-b", branch]);
			sandbox.commit(&inner, "file", branch);
			sandbox.git(&folder, &["commit", "--quiet", "--all", "--message=inner"]);
		};
		sandbox.git(&folder, &["checkout", "--quiet", "-b", "topic"]);
		commit("one");
		sandbox.git(&folder, &["checkout", "--quiet", "main"]);
		sandbox.git(&inner, &["checkout", "--quiet", "HEAD~1"]);
		commit("two");
		sandbox.stops(&folder, &["merge", "topic"]);
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(&sandbox, &folder, &mut app);
		shown.press("file inner");
		// two is what the last commit has already
		for (branch, is_listed) in [("one", true), ("two", false)] {
			sandbox.git(&inner, &["checkout", "--quiet", branch]);
			sandbox.git(&folder, &["add", "inner"]);
			shown.settle();
			assert_eq!(shown.sees("file inner"), is_listed, "{branch}");
			assert!(!shown.sees("solved bar"), "{branch}");
		}
	}

	#[test]
	fn file_menu_test_offers_the_way_back_only_while_there_is_one() {
		let sandbox = Sandbox::new();
		let folder = sandbox.stopped_at(&[("one", TWO)]);
		let mut app = TestAppContext::single();
		let mut shown = Shown::new(&sandbox, &folder, &mut app);
		shown.press("file one");
		fs::write(folder.join("one"), TWO[1]).expect("written");
		sandbox.git(&folder, &["add", "one"]);
		shown.settle();
		shown.open_menu("file one");
		assert!(shown.is_said("Reopen Conflict"));
		shown.cx.simulate_keystrokes("escape");
		shown.cx.run_until_parked();
		assert!(!shown.is_said("Reopen Conflict"));
		// the row is still there from the look before
		shown.main.update(shown.cx, |main, cx| {
			let session = main.session().expect("open").clone();
			session.update(cx, |session, _| session.solved.clear());
		});
		shown.open_menu("file one");
		assert!(!shown.is_said("Reopen Conflict"));
	}
}
