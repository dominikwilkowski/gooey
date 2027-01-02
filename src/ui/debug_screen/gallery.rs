use {
	super::{DebugWindow, Picker, samples::Samples},
	crate::{
		git::NoLines,
		ui::{
			Gooey,
			assets::Assets,
			bar::Bar,
			conflict_view::{UseWhole, WholeView},
			conflicts::{Side, Source},
			copied::{CopiedHash, CopiedLine, CopyButton},
			diff_row::DiffRow,
			file_row::FileRow,
			folder_field::FolderField,
			graph_cell::{GraphCell, Node},
			history::{Badge, BadgeKind},
			main_window::MainWindow,
			off::Off,
			open_menu::{ContextMenu, DropdownMenu, Hinted, OpenMenu},
			repositories::RepositoriesView,
			row_menu::{Outline, RowMenu},
			sidebar::Mark,
			sideways::Sideways,
			sticky::StickyHeading,
			working_copy::WorkingCopy,
		},
		vcs::{
			Branch, Change, Commit, Conflict, Edge, FileState, Immutable, LineCounts, NamedGraph, References, Tool, Waiting,
		},
	},
	gpui::{
		App, AppContext, AssetSource, Context, Div, Entity, Hsla, IntoElement, ParentElement, PathPromptOptions, Render,
		SharedString, Styled, StyledText, Window, div, prelude::*, px,
	},
	gpui_component::{
		ActiveTheme, Icon, Selectable, Sizable,
		button::{Button, ButtonVariants},
		checkbox::Checkbox,
		h_flex,
		input::{Input, InputState, Textarea, TextareaState},
		menu::{PopupMenu, PopupMenuItem},
		radio::{Radio, RadioGroup},
		select::Select,
		v_flex,
	},
	gpui_kit_assets::IconName,
	std::{path::PathBuf, slice},
};

/// how a button looks before anything is said about its size or state
type Look = fn(Button, &App) -> Button;

/// buttons, check boxes and what else is clicked
pub struct Controls;

impl Controls {
	const LOOKS: [(&'static str, Look); 4] = [
		("Primary", |button, _| button.primary()),
		("Plain", |button, _| button),
		("Quiet", |button, cx| button.custom(Gooey::quiet(cx))),
		("Danger", |button, _| button.danger()),
	];

	/// one look of a button in every size and state
	fn buttons(label: &'static str, look: Look, cx: &App) -> impl IntoElement {
		let button = |state: &'static str| {
			let button = Button::new(state).label(state).on_click(move |_, _, cx| {
				DebugWindow::say(format!("Clicked {label}, {state}"), cx);
			});
			look(button, cx)
		};
		DebugWindow::wrapped()
			.id(label)
			.items_center()
			.child(div().w(px(60.)).text_xs().child(label))
			.child(button("Normal"))
			.child(button("Small").small())
			.child(button("Tiny").xsmall())
			.child(button("Icon").small().icon(IconName::RefreshCw))
			.child(button("Selected").small().selected(true))
			.child(button("Disabled").small().off(true))
			.child(button("Loading").small().loading(true).icon(Gooey::wheel()))
	}

	pub fn page(_: &Gooey, window: &mut Window, cx: &mut App) -> Div {
		let works = window.use_keyed_state("works", cx, |_, _| false);
		let ticks = window.use_keyed_state("ticks", cx, |_, _| [true, false, false]);
		let picked = window.use_keyed_state("picked", cx, |_, _| 0);
		let is_working = *works.read(cx);
		let work = DebugWindow::button("Works for 3 Seconds", |_, _| {})
			.primary()
			.loading(is_working)
			.when(is_working, |work| work.icon(Gooey::wheel()))
			.on_click(move |_, _, cx| {
				works.write(cx, true);
				let works = works.clone();
				cx.spawn(async move |cx| {
					cx.background_executor().timer(DebugWindow::MOMENT).await;
					cx.update(|cx| works.write(cx, false));
				})
				.detach();
			});
		let now = *ticks.read(cx);
		let tick = |place: usize, label: &'static str| {
			let ticks = ticks.clone();
			Checkbox::new(label).label(label).checked(now[place]).on_click(move |is_on: &bool, _, cx| {
				let is_on = *is_on;
				ticks.update(cx, |ticks, cx| {
					ticks[place] = is_on;
					cx.notify();
				});
			})
		};
		let all = now.iter().all(|is_on| *is_on);
		let every = ticks.clone();
		let every = Checkbox::new("all")
			.label("All of them")
			.checked(all)
			.indeterminate(!all && now.contains(&true))
			.on_click(move |_, _, cx| every.write(cx, [!all; 3]));
		let radios = ["Merge", "Rebase", "Ask each time"].map(|label| Radio::new(label).label(label));
		let radios = RadioGroup::vertical("radios")
			.selected_index(Some(*picked.read(cx)))
			.on_click(move |place: &usize, _, cx| picked.write(cx, *place))
			.children(radios);
		div()
			.child(
				DebugWindow::section("Buttons", "Each says at the bottom that it was clicked. Tab goes through them.", cx)
					.children(Self::LOOKS.map(|(label, look)| Self::buttons(label, look, cx)))
					.child(work.w(px(200.))),
			)
			.child(
				DebugWindow::section("Check Boxes", "", cx)
					.child(every)
					.child(v_flex().pl_5().gap_2().child(tick(0, "One")).child(tick(1, "Another")).child(tick(2, "The last")))
					.child(Checkbox::new("on").label("Ticked and disabled").checked(true).off(true))
					.child(Checkbox::new("off").label("Disabled").off(true)),
			)
			.child(DebugWindow::section("Radios", "", cx).child(radios))
			.child(DebugWindow::section("Tooltips", "Point at them.", cx).child(
				DebugWindow::wrapped().child(DebugWindow::button("Short", |_, _| {}).hinted("A few words")).child(
					div().id("long-hint").px_2().border_1().rounded_md().border_color(cx.theme().border).child("Long").tooltip(
						OpenMenu::hint("a very long hint that needs more than one line because it has so much to say. ".repeat(9)),
					),
				),
			))
			.child(
				DebugWindow::section("Wheels", "They stand still with reduced motion.", cx)
					.child(h_flex().gap_4().child(Gooey::wheel().xsmall()).child(Gooey::wheel().small()).child(Gooey::wheel())),
			)
	}
}

/// everything that is typed or chosen in
pub struct Fields {
	line: Entity<InputState>,
	/// one state for each, because fields that share one also share the focus and what is switched off
	filled: Entity<InputState>,
	long: Entity<InputState>,
	search: Entity<InputState>,
	read_only: Entity<InputState>,
	disabled: Entity<InputState>,
	lines: Entity<TextareaState>,
	few: Picker,
	many: Picker,
	switched_off: Picker,
	folder: Option<PathBuf>,
}

impl Fields {
	pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
		let mut filled = |words: String| cx.new(|cx| InputState::new(window, cx).default_value(words));
		let long = "This one is so long that it doesn't fit, so you can see where it goes. ".repeat(4);
		let (long, read_only) = (filled(long), filled(String::from("Read only, but you can select and copy it")));
		let (filled, disabled) = (filled(String::from("Change me")), filled(String::from("Disabled")));
		Self {
			line: cx.new(|cx| InputState::new(window, cx).placeholder("Message (optional)")),
			filled,
			long,
			search: cx.new(|cx| InputState::new(window, cx).placeholder("Search")),
			read_only,
			disabled,
			lines: cx.new(|cx| TextareaState::new(window, cx).rows(4).placeholder("Several lines")),
			few: DebugWindow::picker(["main", "topic", "feature/login"].map(String::from), window, cx),
			many: DebugWindow::picker((1..=500).map(|branch| format!("feature/number-{branch}")), window, cx),
			switched_off: DebugWindow::picker(["main"].map(String::from), window, cx),
			folder: None,
		}
	}

	fn choose(&mut self, window: &mut Window, cx: &mut Context<Self>) {
		let options = PathPromptOptions { files: false, directories: true, multiple: false, prompt: None };
		let chosen = cx.prompt_for_paths(options);
		cx.spawn_in(window, async move |this, cx| {
			if let Ok(Ok(Some(folders))) = chosen.await {
				this
					.update(cx, |this, cx| {
						this.folder = folders.into_iter().next();
						cx.notify();
					})
					.ok();
			}
		})
		.detach();
	}
}

impl Render for Fields {
	fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
		let folder = self.folder.as_ref().map(|folder| SharedString::from(folder.to_string_lossy().into_owned()));
		let folder = FolderField::shown("folder", folder, "No folder chosen", window, cx);
		let choose = FolderField::choose("choose").on_click(cx.listener(|this, _, window, cx| this.choose(window, cx)));
		let search = Input::new(&self.search).small().prefix(Icon::new(IconName::Search).xsmall()).cleanable(true);
		div()
			.child(
				DebugWindow::section("One Line", "", cx)
					.child(Input::new(&self.line).aria_label("Empty"))
					.child(Input::new(&self.filled).aria_label("Filled"))
					.child(Input::new(&self.long).aria_label("Long"))
					.child(search)
					.child(Input::new(&self.read_only).aria_label("Read only").readonly(true))
					.child(Input::new(&self.disabled).aria_label("Disabled").off(true)),
			)
			.child(DebugWindow::section("Several Lines", "", cx).child(Textarea::new(&self.lines)))
			.child(
				DebugWindow::section("Lists to Choose From", "Type to search in them.", cx)
					.child(Select::new(&self.few).accessibility_label("Few"))
					.child(Select::new(&self.many).accessibility_label("Many"))
					.child(Select::new(&self.switched_off).accessibility_label("Disabled").off(true)),
			)
			.child(DebugWindow::section("A Folder", "A long path shows its end.", cx).child(FolderField::row(folder, choose)))
	}
}

/// rows, what stands in them, and menus
#[derive(Default)]
pub struct Lists {
	picked: usize,
	files: Vec<usize>,
}

impl Lists {
	fn menu(menu: PopupMenu) -> PopupMenu {
		let item = |label: &'static str| {
			PopupMenuItem::new(label).on_click(move |_, _, cx| DebugWindow::say(format!("Chose {label}"), cx))
		};
		menu
			.item(item("Check Out"))
			.item(item("Ticked").checked(true))
			.separator()
			.item(item("Can't Now").icon(Icon::empty()).off(true))
			.item(item("Delete\u{2026}"))
	}

	/// what stands beside a file in the lists of the app
	fn state(state: FileState) -> String {
		let change =
			|change: Option<Change>| change.map_or_else(|| String::from("\u{2013}"), |change| format!("{change:?}"));
		match state {
			FileState::Changed { staged, unstaged } => {
				format!("staged {}, unstaged {}", change(staged), change(unstaged))
			}
			FileState::Conflicted(conflict) => format!("conflict {conflict:?}"),
			FileState::Untracked => String::from("untracked"),
			FileState::InChange { change: made, is_conflicted } => {
				let conflict = if is_conflicted { ", in conflict" } else { "" };
				format!("in the change {}{conflict}", change(made))
			}
		}
	}
}

impl Render for Lists {
	fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
		let theme = cx.theme().clone();
		let this = cx.entity();
		let tool = DebugWindow::tool(cx);
		let sidebar = MainWindow::pretended_sidebar(tool, self.picked, move |place, _, cx| {
			this.update(cx, |this, cx| {
				this.picked = place;
				cx.notify();
			});
		});
		let sidebar = v_flex()
			.w(px(260.))
			.py_2()
			.rounded_md()
			.border_1()
			.border_color(theme.border)
			.bg(theme.sidebar)
			.child(MainWindow::heading(if tool == Tool::Jj { "BOOKMARKS" } else { "BRANCHES" }, cx))
			.children(sidebar);
		let marks = [
			vec![Mark::Head],
			vec![Mark::Commits(Waiting::ToPush, 3)],
			vec![Mark::Head, Mark::Commits(Waiting::ToPush, 12), Mark::Commits(Waiting::ToPull, 345)],
			vec![Mark::Files(27)],
			vec![Mark::Stashes(2)],
			vec![Mark::Waits],
			vec![Mark::Files(3), Mark::Waits],
		];
		// neither a head nor a stash is anything in jj
		let has = |mark: &Mark| tool == Tool::Git || !matches!(mark, Mark::Head | Mark::Stashes(_));
		let marks = marks.map(|marks| Mark::pill(&marks.into_iter().filter(has).collect::<Vec<_>>(), theme.background));
		// what only the bookmarks of jj have, which stands beside the pill
		let of_jj = [Mark::Behind(2), Mark::Immutable(Immutable::InTrunk), Mark::InConflict].map(|mark| {
			let sign = Mark::sign(slice::from_ref(&mark), Some("main")).map(|(sign, words)| {
				div().id(SharedString::from(words.clone())).child(Icon::new(sign).size_3p5()).tooltip(OpenMenu::hint(words))
			});
			h_flex().children(Mark::behind(slice::from_ref(&mark), theme.muted_foreground)).children(sign)
		});
		let of_jj = of_jj.into_iter().filter(|_| tool == Tool::Jj);
		let badges = [
			(BadgeKind::Head, "HEAD"),
			(BadgeKind::Branch, "main"),
			(BadgeKind::Remote, if tool == Tool::Jj { "main@origin" } else { "origin/main" }),
			(BadgeKind::Tag, "v1.0.0"),
			(BadgeKind::Branch, "feature/a-name-that-just-goes-on-and-on"),
		];
		let badges = badges.into_iter().filter(|(kind, _)| tool == Tool::Git || !matches!(kind, BadgeKind::Head));
		let badges = badges.map(|(kind, name)| Badge { kind, name: name.into() }.render(cx)).collect::<Vec<_>>();
		let outlines = [("Square", Outline::Square), ("Round", Outline::Round)].map(|(label, outline)| {
			let row = h_flex().id(label).h(px(28.)).px_2().rounded_md().hover(|row| row.bg(theme.secondary)).child(label);
			RowMenu::new(row, format!("about {label}"), outline, |menu, _, _| Self::menu(menu))
		});
		let states = if tool == Tool::Jj { Samples::files_in_change() } else { Samples::files() };
		let files = states.into_iter().enumerate().map(|(place, file)| {
			let is_picked = self.files.contains(&place);
			h_flex()
				.id(("file", place))
				.h(px(26.))
				.px_2()
				.gap_3()
				.rounded_md()
				.map(|row| match is_picked {
					true => row.bg(gpui::rgb(Gooey::SELECTED)).text_color(gpui::white()),
					false => row.hover(|row| row.bg(theme.secondary)),
				})
				.child(div().flex_1().truncate().child(FileRow::one_line(&file.path.to_string_lossy())))
				.child(div().flex_none().text_xs().child(Self::state(file.state)))
				.on_click(cx.listener(move |this, _, _, cx| {
					match this.files.iter().position(|picked| *picked == place) {
						Some(picked) => drop(this.files.remove(picked)),
						None => this.files.push(place),
					}
					cx.notify();
				}))
				.context_menu(|menu, _, _| Self::menu(menu))
		});
		div()
			.child(DebugWindow::section("Toolbar", "", cx).child(h_flex().gap_2().children(MainWindow::pretended_toolbar(
				tool,
				|label, _, cx| {
					DebugWindow::say(format!("Clicked {label}"), cx);
				},
			))))
			.child(DebugWindow::section("Sidebar", "Click to select.", cx).child(sidebar))
			.child(
				DebugWindow::section("Marks and Badges", "", cx)
					.child(DebugWindow::wrapped().children(marks.into_iter().flatten()).children(of_jj))
					.child(DebugWindow::wrapped().children(badges)),
			)
			.child(
				DebugWindow::section("Menus", "Right-click the rows, which get a line around them while the menu is open.", cx)
					.children(outlines)
					.child(
						h_flex()
							.child(Button::new("drops").label("Drops Down").small().dropdown_menu(|menu, _, _| Self::menu(menu))),
					),
			)
			.child(
				DebugWindow::section(
					"States of a File",
					"Every state that there is for one. The real lists are in the practice repositories.",
					cx,
				)
				.gap_0p5()
				.children(files),
			)
	}
}

/// what is drawn line by line
pub struct Drawings {
	rows: Vec<DiffRow>,
	sideways: Sideways,
	picked: Option<usize>,
	whole: Vec<Entity<WholeView>>,
}

impl Drawings {
	pub fn new(cx: &mut Context<Self>) -> Self {
		let side = |role: &'static str, name: &'static str| Side {
			role: role.into(),
			name: name.into(),
			detail: Some("3f1c9a7b \u{b7} Debra Bugg \u{b7} today".into()),
			in_words: name.into(),
			source: Source::Change,
		};
		let cases = [
			(Conflict::DeletedByThem, NoLines::OneSided, Some(false)),
			(Conflict::BothModified, NoLines::NotText, Some(false)),
			(Conflict::BothModified, NoLines::TooLarge, Some(true)),
			(Conflict::BothModified, NoLines::NotAsWritten, Some(true)),
			(Conflict::BothModified, NoLines::NotAsWritten, None),
		];
		let whole = cases.map(|(conflict, reason, has_marks)| {
			let sides = [side("Merging into", "main"), side("Merging", "topic")];
			let view = cx.new(|_| WholeView::new(PathBuf::from("src/main.rs"), conflict, reason, sides, has_marks));
			cx.subscribe(&view, |_, _, used: &UseWhole, cx| DebugWindow::say(format!("Chose {used:?}"), cx)).detach();
			view
		});
		Self {
			rows: DiffRow::from_files(&Samples::diffs()),
			sideways: Sideways::default(),
			picked: None,
			whole: Vec::from(whole),
		}
	}
}

impl Render for Drawings {
	fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
		let theme = cx.theme().clone();
		let rows = self.rows.iter().enumerate().map(|(place, row)| {
			let words = StyledText::new(DiffRow::in_sight(row.words()));
			row.render(place, Some(self.picked == Some(place)), words, &self.sideways, &theme).on_click(cx.listener(
				move |this, _, _, cx| {
					this.picked = (this.picked != Some(place)).then_some(place);
					cx.notify();
				},
			))
		});
		let rows = v_flex().w_full().children(rows);
		let pane = div().relative().w_full().overflow_hidden().font_family(theme.mono_font_family.clone()).text_sm();
		let diff = self.sideways.pane(pane.border_1().border_color(theme.border), rows);
		// two branches that leave and come back, from the newest commit down
		let commits = [
			("a", &["b", "e"][..], "Merge branch 'topic'"),
			("b", &["c"], ""),
			("e", &["f"], ""),
			("f", &["d", "g"], "A merge without a name"),
			("c", &["d"], ""),
			("g", &["d"], ""),
			("d", &["h"], ""),
			("h", &["i"], ""),
			("i", &[], ""),
		];
		let main = Branch {
			name: "main".into(),
			commit: "a".into(),
			upstream: None,
			follows: None,
			is_head: true,
			immutable: None,
			also_at: None,
			behind: 0,
			is_below: false,
		};
		let references = References { branches: vec![main], ..References::default() };
		let tool = DebugWindow::tool(cx);
		let mut graph = NamedGraph::of(Some(&references), None);
		if tool == Tool::Git {
			graph.set_unpushed(["a", "b"].map(String::from).into());
		}
		let graph = commits.map(|(hash, parents, subject)| {
			let commit = Commit {
				hash: String::from(hash),
				edges: match hash {
					_ if tool == Tool::Git => parents.iter().map(|parent| Edge::Direct(String::from(*parent))).collect(),
					"h" => vec![Edge::Indirect(String::from("i"))],
					"i" => vec![Edge::Missing],
					_ => parents.iter().map(|parent| Edge::Direct(String::from(*parent))).collect(),
				},
				subject: subject.into(),
				..Default::default()
			};
			let node = match hash {
				_ if tool == Tool::Git => Node::Plain,
				"e" => Node::Current,
				"d" | "h" | "i" => Node::Immutable,
				_ => Node::Plain,
			};
			let cell = GraphCell::render(graph.row(&commit), node, false, tool, cx);
			h_flex().h(px(28.)).gap_2().child(cell).child(format!("Commit {hash}"))
		});
		let about = match tool {
			Tool::Git => {
				"Hold the pointer over a line for the name of its branch. It's dashed where a commit isn't pushed yet."
			}
			Tool::Jj => {
				"Hold the pointer over a line for the name of its bookmark. The list leaves commits out where a line is \
				 dashed or ends."
			}
		};
		let counts = [(0, 0), (2, 0), (1, 3), (111, 27), (8, 52), (12_345, 1)];
		let counts = counts.map(|(added, removed)| h_flex().child(LineCounts { added, removed }.render(cx)));
		let whole = self.whole.iter().map(|view| {
			div().w_full().h(px(230.)).border_1().border_color(theme.border).overflow_hidden().child(view.clone())
		});
		div()
			.child(
				DebugWindow::section("A Diff", "Click a line to pick it, and scroll sideways past both ends.", cx).child(diff),
			)
			.child(DebugWindow::section("The Graph", about, cx).child(v_flex().children(graph)))
			.child(
				DebugWindow::section(
					"Added and Removed Lines",
					"Up to five lines have a square each, and more of them share all five.",
					cx,
				)
				.child(v_flex().gap_1().children(counts)),
			)
			.child(
				DebugWindow::section(
					"A Conflict Without Lines",
					"Every reason there is. The one with lines is in the practice repository Merge Conflict.",
					cx,
				)
				.children(whole),
			)
	}
}

/// smaller parts that say something
pub struct Parts;

impl Parts {
	pub fn page(_: &Gooey, window: &mut Window, cx: &mut App) -> Div {
		let is_loading = window.use_keyed_state("card", cx, |_, _| true);
		let is_there = *is_loading.read(cx);
		let toggled = is_loading.clone();
		let card = is_there.then(|| {
			RepositoriesView::card(cx).child(div().flex_1().child("Something is done")).child(
				Button::new("dismiss").label("Dismiss").small().custom(Gooey::quiet(cx)).on_click(move |_, _, cx| {
					is_loading.write(cx, false);
				}),
			)
		});
		let card = card
			.map(IntoElement::into_any_element)
			.unwrap_or_else(|| DebugWindow::button("Bring It Back", move |_, cx| toggled.write(cx, true)).into_any_element());
		let hash = "3f1c9a7b2d4e5f60718293a4b5c6d7e8f9012345";
		let bar = Bar::new(
			"Something is so right now, and you may want to do something about it. It never blocks anything.",
			[DebugWindow::button("Show Why", |_, cx| DebugWindow::say("Clicked Show Why", cx))],
		);
		let asks = Bar::question(
			"Something is fine as it is, and you're asked about it.",
			[DebugWindow::button("Dismiss", |_, cx| DebugWindow::say("Clicked Dismiss", cx))],
		);
		let left_out = WorkingCopy::left_out_row("large.bin", "What jj says about it", 0, cx);
		div()
			.child(DebugWindow::section("A Card", "", cx).child(h_flex().child(card)))
			.child(DebugWindow::section("A Bar", "On top of a view.", cx).child(bar).child(asks))
			.child(DebugWindow::section("A File That jj Left Out", "Point at it for why.", cx).child(left_out))
			.child(
				DebugWindow::section("Things to Copy", "They really copy.", cx)
					.child(CopiedLine::new("command", "brew install gh".into()))
					.child(CopiedLine::new("long-command", format!("git log {}", "--one-more-option ".repeat(20)).into()))
					.child(h_flex().gap_2().child("Copies a word").child(CopyButton::new("copy", "Copy the word", "word")))
					.child(h_flex().gap_2().child("Click the hash:").child(CopiedHash::new(&hash[..8], hash))),
			)
			.child(
				DebugWindow::section("A Heading That Sticks", "It hides the rows below it.", cx)
					.child(div().h(px(30.)).child(StickyHeading::over(h_flex().size_full().px_2().child("src/main.rs"), cx))),
			)
			.child(DebugWindow::section(
				"The Rest",
				"Activity lines are on the page Activities, dialogs on Questions, and commit messages, images, blame and the commit area in the practice repositories.",
				cx,
			))
	}
}

/// lists colors of the theme with the names that the code has for them
macro_rules! colors {
	($theme:expr, $($name:ident)*) => { [$((stringify!($name), $theme.$name)),*] };
}

/// every icon and color
pub struct Looks;

impl Looks {
	fn swatch(name: impl Into<SharedString>, color: Hsla, cx: &App) -> impl IntoElement {
		let square = div().flex_none().size(px(28.)).rounded_md().border_1().border_color(cx.theme().border).bg(color);
		h_flex().w(px(190.)).gap_2().text_xs().child(square).child(name.into())
	}

	pub fn page(_: &Gooey, _: &mut Window, cx: &mut App) -> Div {
		let theme = cx.theme();
		let colors = colors!(theme,
			background foreground muted muted_foreground border secondary secondary_hover secondary_active
			primary primary_hover primary_foreground danger danger_foreground accent accent_foreground popover
			popover_foreground sidebar sidebar_foreground sidebar_border input ring selection
			red green blue yellow magenta cyan
		);
		let own =
			[("selected row", Gooey::SELECTED), ("pill", Gooey::PILL)].map(|(name, color)| (name, gpui::rgb(color).into()));
		let swatches = colors.into_iter().chain(own).map(|(name, color)| Self::swatch(name, color, cx));
		let mut paths = Assets.list("icons").unwrap_or_default();
		paths.sort();
		paths.dedup();
		let icons = paths.into_iter().filter(|path| path.ends_with(".svg")).map(|path| {
			let name = path.trim_start_matches("icons/").trim_end_matches(".svg");
			let name = SharedString::from(String::from(name));
			let said = name.clone();
			div()
				.id(name.clone())
				.p_2()
				.rounded_md()
				.hover(|icon| icon.bg(cx.theme().secondary))
				.child(Icon::empty().path(path))
				.tooltip(OpenMenu::hint(name))
				.on_click(move |_, _, cx| DebugWindow::say(said.clone(), cx))
		});
		div()
			.child(
				DebugWindow::section("Colors", "Switch between light and dark, and Git and Jujutsu, at the top.", cx)
					.child(DebugWindow::wrapped().children(swatches)),
			)
			.child(
				DebugWindow::section("Icons", "Everything the app brings along. Point at one for its name.", cx)
					.child(h_flex().flex_wrap().children(icons)),
			)
	}
}
