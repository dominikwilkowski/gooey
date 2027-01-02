use {
	super::{
		Gooey, SelectNext, SelectPrevious, ToggleStaged,
		changeset::ChangedFile,
		copied::Copied,
		diff_colors::ColoredRows,
		diff_row::{DiffRow, Place},
		file_row::FileRow,
		history::History,
		picks::{Picks, Tick},
		rewrite_view::RewriteView,
		sideways::Sideways,
		working_copy::WorkingCopy,
	},
	crate::vcs::FileDiff,
	gpui::{
		AnyElement, App, ClickEvent, Context, FocusHandle, FontWeight, IntoElement, ParentElement, Role, ScrollStrategy,
		SharedString, Styled, Task, UniformListScrollHandle, Window, div, prelude::*, px, rgb, uniform_list, white,
	},
	gpui_component::{
		ActiveTheme, Icon, Sizable, button::Button, checkbox::Checkbox, h_flex, scroll::ScrollableElement, v_flex,
	},
	gpui_kit_assets::IconName,
	std::{ops::Range, slice},
};

/// the files of a change with what is picked of them, where one of them shows its lines
pub(super) struct PartsPicker {
	pub picks: Picks,
	/// the same files as they are drawn
	drawn: Vec<ChangedFile>,
	shown: usize,
	/// whether lines were let go of because their file has another change by now
	pub has_lost: bool,
	coloring: Option<Task<()>>,
	list: UniformListScrollHandle,
	scroll: UniformListScrollHandle,
	sideways: Sideways,
	pub focus: FocusHandle,
}

impl PartsPicker {
	pub fn new(cx: &App) -> Self {
		Self {
			picks: Picks::default(),
			drawn: Vec::new(),
			shown: 0,
			has_lost: false,
			coloring: None,
			list: UniformListScrollHandle::new(),
			scroll: UniformListScrollHandle::new(),
			sideways: Sideways::default(),
			focus: cx.focus_handle(),
		}
	}

	/// the rows of every file, which for a large change must not be made where the window is drawn
	pub fn drawn(files: &[FileDiff]) -> Vec<ChangedFile> {
		files.iter().map(ChangedFile::of).collect()
	}
}

impl RewriteView {
	/// how tall a file of the list is
	const FILE_ROW: f32 = 28.;

	/// takes in what the change is now, with what was picked of it before
	pub(super) fn take_files(
		&mut self,
		files: Vec<FileDiff>,
		drawn: Vec<ChangedFile>,
		is_all: bool,
		cx: &mut Context<Self>,
	) {
		let picker = &mut self.picker;
		if picker.picks.files() == files {
			return;
		}
		let shown = picker.drawn.get(picker.shown).map(|file| file.name.clone());
		(picker.picks, picker.has_lost) = match picker.drawn.is_empty() {
			true => (Picks::of(files, is_all), false),
			false => picker.picks.taken_over(files, is_all),
		};
		picker.drawn = drawn;
		let place = picker.drawn.iter().position(|file| Some(&file.name) == shown.as_ref());
		self.show_file(place.unwrap_or(0), cx);
	}

	fn show_file(&mut self, file: usize, cx: &mut Context<Self>) {
		let repository = self.session.read(cx).repository.clone();
		let picker = &mut self.picker;
		picker.shown = file;
		picker.sideways.forget();
		picker.scroll.scroll_to_item(0, ScrollStrategy::Top);
		picker.list.scroll_to_item(file, ScrollStrategy::Nearest);
		picker.coloring = picker.drawn.get_mut(file).and_then(|drawn| {
			// a file that was in sight before has its colors
			let colors_from = drawn.colors_from.take()?;
			Some(colors_from.color(&drawn.rows, repository, cx, move |this, batch| {
				if let Some(drawn) = this.picker.drawn.get_mut(file) {
					drawn.rows.color(batch);
				}
			}))
		});
		cx.notify();
	}

	fn show_neighbor(&mut self, forward: bool, cx: &mut Context<Self>) {
		if let Some(next) = History::neighbor(Some(self.picker.shown), self.picker.drawn.len(), forward) {
			self.show_file(next, cx);
		}
	}

	fn change_picks(&mut self, change: impl FnOnce(&mut Picks), window: &mut Window, cx: &mut Context<Self>) {
		if !self.is_sending() {
			change(&mut self.picker.picks);
			self.picker.has_lost = false;
			self.offer(window, cx);
			cx.notify();
		}
	}

	fn part_row(&self, place: usize, file: &ChangedFile, cx: &Context<Self>) -> AnyElement {
		let theme = cx.theme();
		let is_shown = self.picker.shown == place;
		let tick = self.picker.picks.tick(place);
		let (name, label) = (file.name.clone(), FileRow::one_line(&file.name));
		// the box takes the click on the whole height of the row and some room beside it
		let tick_box = Checkbox::new(("part", place))
			.debug_selector(move || format!("pick {name}"))
			.h_full()
			.px_1p5()
			.items_center()
			.checked(tick == Tick::All)
			.indeterminate(tick == Tick::Some)
			.on_click(
				cx.listener(move |this, _: &bool, window, cx| this.change_picks(|picks| picks.toggle(place), window, cx)),
			);
		let name = file.name.clone();
		h_flex()
			.id(("part-row", place))
			.debug_selector(move || format!("part {name}"))
			.role(Role::ListItem)
			.aria_label(label.clone())
			.h(px(Self::FILE_ROW))
			.w_full()
			.pr_2()
			.gap_1()
			.when(is_shown, |row| row.bg(rgb(Gooey::SELECTED)).text_color(white()))
			.when(!is_shown, |row| row.hover(|row| row.bg(Gooey::hovered(cx))))
			.on_click(cx.listener(move |this, _, window, cx| {
				this.picker.focus.focus(window, cx);
				this.show_file(place, cx);
			}))
			.child(tick_box)
			.child(WorkingCopy::change_badge(file.change, cx))
			.child(Icon::new(IconName::File).small().text_color(if is_shown { white() } else { theme.muted_foreground }))
			.child(div().truncate().child(label))
			.into_any_element()
	}

	/// the files with their boxes, below the fields
	pub(super) fn part_list(&self, cx: &Context<Self>) -> impl IntoElement + use<> {
		let theme = cx.theme();
		let count = Gooey::with_room(self.picker.drawn.len(), Self::FILE_ROW);
		let rows = cx.processor(|this: &mut Self, range: Range<usize>, _: &mut Window, cx: &mut Context<Self>| {
			let files = this.picker.drawn.iter().enumerate().skip(range.start).take(range.len());
			files.map(|(place, file)| this.part_row(place, file, cx)).collect::<Vec<_>>()
		});
		let list = div()
			.id("parts")
			// the keys of the other list of files with boxes
			.key_context("Files")
			.track_focus(&self.picker.focus)
			.on_action(cx.listener(|this, _: &SelectNext, _, cx| this.show_neighbor(true, cx)))
			.on_action(cx.listener(|this, _: &SelectPrevious, _, cx| this.show_neighbor(false, cx)))
			.on_action(cx.listener(|this, _: &ToggleStaged, window, cx| {
				let shown = this.picker.shown;
				this.change_picks(|picks| picks.toggle(shown), window, cx);
			}))
			.relative()
			.flex_1()
			.min_h_0()
			.child(uniform_list("part-rows", count, rows).track_scroll(&self.picker.list).size_full())
			.vertical_scrollbar(&self.picker.list);
		let title = h_flex().flex_none().h(px(24.)).px_3().gap_4().border_t_1().border_b_1().border_color(theme.border);
		let title = title.text_xs().text_color(theme.muted_foreground).child("Status").child("Filename");
		v_flex().flex_1().min_h_0().child(title).child(list)
	}

	fn line_row(&self, file: usize, index: usize, row: &DiffRow, rows: &ColoredRows, cx: &Context<Self>) -> AnyElement {
		let picks = &self.picker.picks;
		// every file is drawn as if it was the only one
		let place = row.place().map(|place| Place { file, ..place }).filter(|_| picks.has_lines(file));
		let is_picked = place.is_some_and(|place| picks.has(&place));
		let words = ColoredRows::words(row.words(), rows.shades(index), None, cx.theme());
		let drawn = row.render(index, is_picked, words, &self.picker.sideways, cx.theme());
		let drawn = drawn.debug_selector(|| format!("line {index}"));
		match (row, place) {
			(_, Some(place)) => drawn
				.cursor_pointer()
				.on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
					if !Copied::is_drag(event) {
						this.change_picks(|picks| picks.click(place, event.modifiers().shift), window, cx);
					}
				}))
				.into_any_element(),
			(DiffRow::Hunk { hunk, .. }, None) if picks.has_lines(file) => {
				let hunk = *hunk;
				let label = if picks.has_hunk(file, hunk) { "Deselect Hunk" } else { "Select Hunk" };
				let button = Button::new(("hunk", index)).debug_selector(move || format!("hunk {hunk}")).label(label);
				let button = button.xsmall().outline().h(px(DiffRow::HEIGHT)).px_2();
				let toggle =
					cx.listener(move |this, _, window, cx| this.change_picks(|picks| picks.toggle_hunk(file, hunk), window, cx));
				drawn.child(button.on_click(toggle)).into_any_element()
			}
			_ => drawn.into_any_element(),
		}
	}

	/// the lines of the file that was clicked, where a click picks each
	pub(super) fn part_lines(&self, cx: &Context<Self>) -> impl IntoElement + use<> {
		let theme = cx.theme();
		let pane = v_flex().size_full().bg(theme.background);
		let quiet = |words: String| div().p_3().text_color(theme.muted_foreground).child(words);
		let picker = &self.picker;
		let (Some(file), Some(diff)) = (picker.drawn.get(picker.shown), picker.picks.files().get(picker.shown)) else {
			let words = if self.is_known() { "No file changed" } else { "Loading the change\u{2026}" };
			return pane.child(quiet(String::from(words)));
		};
		let (shown, has_lines) = (picker.shown, picker.picks.has_lines(picker.shown));
		let summary = match has_lines {
			true => WorkingCopy::summary(slice::from_ref(diff)),
			false => String::from("This goes only as a whole"),
		};
		let heading = h_flex()
			.flex_none()
			.h(px(32.))
			.px_3()
			.gap_2()
			.border_b_1()
			.border_color(theme.border)
			.child(Icon::new(IconName::File).small())
			.child(div().flex_1().truncate().font_weight(FontWeight::MEDIUM).child(FileRow::one_line(&file.name)))
			.child(div().flex_none().text_xs().text_color(theme.muted_foreground).child(SharedString::from(summary)));
		let rows = cx.processor(move |this: &mut Self, range: Range<usize>, _: &mut Window, cx: &mut Context<Self>| {
			let Some(file) = this.picker.drawn.get(shown) else {
				return Vec::new();
			};
			let rows = file.rows.iter().enumerate().skip(range.start).take(range.len());
			rows.map(|(index, row)| this.line_row(shown, index, row, &file.rows, cx)).collect()
		});
		let rows = uniform_list("part-lines", Gooey::with_room(file.rows.len(), DiffRow::HEIGHT), rows)
			.track_scroll(&picker.scroll)
			.size_full()
			.font_family(theme.mono_font_family.clone())
			.text_size(px(12.));
		let rows = picker.sideways.pane(div().relative().flex_1().min_h_0().w_full(), rows);
		pane.child(heading).child(rows.vertical_scrollbar(&picker.scroll))
	}
}
