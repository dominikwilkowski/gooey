use {
	super::{
		CloseGroup, NewGroup, OpenGroup, RenamePicked, RepositoriesView,
		menu::RepositoryMenu,
		rows::{Picked, Row},
	},
	crate::ui::{
		Gooey, SelectNext, SelectPrevious,
		activity_panel::{ActivityLine, ActivityPanel},
		open_menu::{ContextMenu, Hinted},
		row_menu::{Outline, RowMenu},
	},
	gpui::{
		AnyElement, App, AppContext, ClickEvent, Context, DragMoveEvent, IntoElement, MouseButton, ParentElement, Render,
		Role, SharedString, Styled, Text, Window, div, prelude::*, px, rgb, transparent_black, uniform_list, white,
	},
	gpui_base::ScrollBounce,
	gpui_component::{
		ActiveTheme, Icon, Sizable,
		button::{Button, ButtonVariants},
		h_flex,
		input::{Enter, Escape, Input},
		menu::PopupMenuItem,
		scroll::ScrollableElement,
		v_flex,
	},
	gpui_kit_assets::IconName,
	std::{ops::Range, path::Path},
};

/// what is dragged in the list, with the name that hangs at the pointer
struct Dragged {
	picked: Picked,
	name: SharedString,
}

impl Render for Dragged {
	fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
		div().px_2().py_1().rounded_md().bg(rgb(Gooey::SELECTED)).text_color(white()).child(self.name.clone())
	}
}

impl RepositoriesView {
	const ROW: f32 = 28.;

	fn row(&self, row: Row, index: usize, cx: &Context<Self>) -> AnyElement {
		let theme = cx.theme();
		let picked = row.picked();
		// a folder looks as if it was picked while it would take what is held over it
		let takes = cx.has_active_drag() && self.takes.as_ref() == Some(&picked);
		let is_picked = takes || self.picked.as_ref() == Some(&picked);
		let (name, icon, is_open, is_inside, is_missing) = match &row {
			Row::Group { name, is_open } => {
				let icon = match is_open {
					true => IconName::FolderOpen,
					false => IconName::FolderClosed,
				};
				(name, icon, Some(*is_open), false, false)
			}
			Row::Repository(listed) => {
				(&listed.name, IconName::FolderGit2, None, listed.group.is_some(), self.is_missing(&listed.folder))
			}
		};
		let name = SharedString::from(name.clone());
		let quiet = match is_picked {
			true => white(),
			false => theme.muted_foreground,
		};
		let arrow = is_open.map(|is_open| match is_open {
			true => IconName::ChevronDown,
			false => IconName::ChevronRight,
		});
		let arrow = arrow.map(|arrow| Icon::new(arrow).xsmall().text_color(quiet));
		let renaming = self.renaming.as_ref();
		let renaming = renaming.filter(|renaming| renaming.picked == picked);
		let is_renaming = renaming.is_some();
		let label = match renaming {
			Some(renaming) => div()
				.flex_1()
				// the field has dealt with return, which would open the repository if it went any further
				.on_action(|_: &Enter, _, _| {})
				// nor do the arrows go through the list behind the field
				.on_action(|_: &SelectNext, _, _| {})
				.on_action(|_: &SelectPrevious, _, _| {})
				.on_action(cx.listener(|this, _: &Escape, window, cx| {
					this.renaming = None;
					this.focus.focus(window, cx);
					cx.notify();
				}))
				.text_color(theme.foreground)
				.child(Input::new(&renaming.name).xsmall()),
			None => div().flex_1().truncate().child(name.clone()),
		};
		let missing = is_missing.then(|| {
			let sign = Icon::new(IconName::TriangleAlert).xsmall().text_color(quiet);
			div().debug_selector(|| format!("missing {name}")).child(sign)
		});
		let is_of_jj = matches!(&picked, Picked::Repository(folder) if self.of_jj.contains(AsRef::<Path>::as_ref(folder)));
		let of_jj = is_of_jj.then(|| {
			let tag = div().debug_selector(|| format!("jj {name}")).flex_none().px_1p5().rounded_full().border_1();
			tag.border_color(quiet).text_xs().text_color(quiet).child("jj")
		});
		let dragged = Dragged { picked: picked.clone(), name };
		let is_group = is_open.is_some();
		let line = rgb(Gooey::SELECTED);
		let (onto, clicked, below) = (row.clone(), picked.clone(), picked.clone());
		let content = h_flex()
			.id(index)
			.debug_selector(|| format!("row {}", dragged.name))
			.role(Role::ListItem)
			.aria_label(dragged.name.clone())
			.h(px(Self::ROW))
			.w_full()
			.px_2()
			.gap_1p5()
			.rounded_md()
			// a line that shows where something would be dropped takes no room from the row
			.border_t_2()
			.border_color(transparent_black())
			.when(is_inside, |row| row.pl(px(44.)))
			.when(is_picked, |row| row.bg(rgb(Gooey::SELECTED)).text_color(white()))
			.when(!is_picked, |row| row.hover(|row| row.bg(Gooey::hovered(cx))))
			.children(is_group.then(|| div().flex_none().w(px(12.)).children(arrow)))
			.child(Icon::new(icon).small().text_color(quiet))
			.child(label)
			.children(missing)
			.children(of_jj)
			.on_click(cx.listener(move |this, click: &ClickEvent, window, cx| {
				// a click below the rows takes the selection back
				cx.stop_propagation();
				if this.renaming.is_some() {
					return;
				}
				this.focus.focus(window, cx);
				this.pick(clicked.clone(), cx);
				match &clicked {
					Picked::Group(name) => this.toggle(name, cx),
					Picked::Repository(folder) if click.click_count() == 2 => this.open_or_locate(folder, window, cx),
					_ => {}
				}
			}))
			.on_mouse_down(MouseButton::Right, cx.listener(|this, _, window, cx| this.leave_field(window, cx)))
			.on_drag(dragged, |dragged, _, _, cx| {
				cx.new(|_| Dragged { picked: dragged.picked.clone(), name: dragged.name.clone() })
			})
			// gpui gives the style of a place that something is held over to its ground alone, and not to its words
			.on_drag_move(cx.listener(move |this, moved: &DragMoveEvent<Dragged>, _, cx| {
				let takes = is_group
					&& matches!(moved.drag(cx).picked, Picked::Repository(_))
					&& moved.bounds.contains(&moved.event.position);
				if takes != (this.takes.as_ref() == Some(&below)) {
					this.takes = takes.then(|| below.clone());
					cx.notify();
				}
			}))
			.drag_over::<Dragged>(move |style, dragged, _, _| {
				match (is_group, &dragged.picked) {
					// a group is blue by then, and a folder has no place between repositories, where a drop does nothing
					(true, Picked::Repository(_)) | (false, Picked::Group(_)) => style,
					_ => style.border_color(line),
				}
			})
			.on_drop(cx.listener(move |this, dragged: &Dragged, _, cx| this.drop_onto(&dragged.picked, Some(&onto), cx)));
		let view = cx.entity().downgrade();
		// a list gives its rows no width of their own, so the room at the sides belongs to what is around the row
		let content = RowMenu::new(content, format!("{picked:?}"), Outline::Round, move |menu, window, cx| match &row {
			Row::Repository(listed) => RepositoryMenu::filled(menu, &listed.folder, &view, window, cx),
			// the entries would look for the name that it has before the typed one is kept
			Row::Group { .. } if is_renaming => menu,
			Row::Group { name, .. } => {
				let (renamed, renaming) = (Picked::Group(name.clone()), view.clone());
				let (deleted, deleting) = (name.clone(), view.clone());
				let rename = PopupMenuItem::new("Rename").on_click(move |_, window, cx| {
					renaming.update(cx, |view, cx| view.rename(renamed.clone(), window, cx)).ok();
				});
				let delete = PopupMenuItem::new("Delete Folder").on_click(move |_, _, cx| {
					deleting.update(cx, |view, cx| view.delete_group(&deleted, cx)).ok();
				});
				menu.item(rename).separator().item(delete)
			}
		});
		div().w_full().px_2().child(content).into_any_element()
	}

	fn list(&self, cx: &Context<Self>) -> impl IntoElement + use<> {
		let theme = cx.theme();
		let rows = self.rows(cx);
		let message = |text: &'static str| {
			div()
				.px_4()
				.py_1()
				.text_color(theme.muted_foreground)
				.child(Text::new("message".into(), text.into()))
				.into_any_element()
		};
		let content = if self.is_recovering {
			message("Checking for an interrupted move\u{2026}")
		} else if rows.is_empty() {
			message(match self.settings.repositories.listed() {
				[] => "No repositories yet",
				_ => "No repositories found",
			})
		} else {
			let drawn = cx.processor(|this: &mut Self, range: Range<usize>, _, cx| {
				// the list can be shorter than when the rows were asked for
				let rows = this.rows(cx).into_iter().enumerate();
				let rows = rows.skip(range.start).take(range.len());
				rows.map(|(index, row)| this.row(row, index, cx)).collect::<Vec<_>>()
			});
			let count = Gooey::with_room(rows.len(), Self::ROW);
			let drawn = uniform_list("repositories", count, drawn).track_scroll(&self.scroll).size_full();
			ScrollBounce::new("bounce", &self.scroll, drawn).into_any_element()
		};
		let view = cx.entity().downgrade();
		div()
			.id("repository-list")
			.relative()
			.flex_1()
			.min_h_0()
			.child(content)
			.on_click(cx.listener(|this, _, _, cx| {
				this.picked = None;
				this.read_details(cx);
				cx.notify();
			}))
			.on_mouse_down(MouseButton::Right, cx.listener(|this, _, window, cx| this.leave_field(window, cx)))
			// below the last row a repository goes out of its group and to the end
			.on_drop(cx.listener(|this, dragged: &Dragged, _, cx| this.drop_onto(&dragged.picked, None, cx)))
			.vertical_scrollbar(&self.scroll)
			.context_menu(move |menu, _, _| {
				let view = view.clone();
				let new = PopupMenuItem::new("New Folder");
				menu.item(new.on_click(move |_, window, cx| {
					view.update(cx, |view, cx| view.new_group(None, window, cx)).ok();
				}))
			})
	}

	/// the left side: a field to find one, the list, and github below it
	pub(super) fn sidebar(&self, cx: &Context<Self>) -> impl IntoElement + use<> {
		let theme = cx.theme();
		let is_github = self.picked == Some(Picked::GitHub);
		let quiet = match is_github {
			true => white(),
			false => theme.muted_foreground,
		};
		let github = h_flex()
			.id("github")
			.debug_selector(|| String::from("github"))
			.role(Role::ListItem)
			.aria_label("GitHub")
			.h(px(Self::ROW))
			.mx_2()
			.px_2()
			.gap_1p5()
			.rounded_md()
			.when(is_github, |row| row.bg(rgb(Gooey::SELECTED)).text_color(white()))
			.when(!is_github, |row| row.hover(|row| row.bg(Gooey::hovered(cx))))
			.child(Icon::new(IconName::Github).small().text_color(quiet))
			.child("GitHub")
			.on_click(cx.listener(|this, _, window, cx| {
				this.focus.focus(window, cx);
				this.pick(Picked::GitHub, cx);
			}));
		let find = Input::new(&self.words).small().prefix(Icon::new(IconName::Search).xsmall()).cleanable(true);
		let new_group = Button::new("new-folder")
			.debug_selector(|| String::from("new folder"))
			.icon(IconName::FolderPlus)
			.custom(Gooey::quiet(cx))
			.small()
			.named("New Folder")
			.on_click(cx.listener(|this, _, window, cx| this.new_group(None, window, cx)));
		v_flex()
			.size_full()
			.bg(theme.sidebar)
			.text_color(theme.sidebar_foreground)
			.border_r_1()
			.border_color(theme.sidebar_border)
			.child(h_flex().flex_none().p_2().gap_1().child(div().flex_1().min_w_0().child(find)).child(new_group))
			.child(
				v_flex()
					.key_context("Repositories")
					.track_focus(&self.focus)
					.on_action(cx.listener(|this, _: &SelectNext, _, cx| this.select_neighbor(true, cx)))
					.on_action(cx.listener(|this, _: &SelectPrevious, _, cx| this.select_neighbor(false, cx)))
					.on_action(cx.listener(Self::open_picked))
					.on_action(cx.listener(Self::remove_picked))
					.on_action(cx.listener(|this, _: &RenamePicked, window, cx| {
						if let Some(picked) = this.picked.clone() {
							this.rename(picked, window, cx)
						}
					}))
					.on_action(cx.listener(|this, _: &NewGroup, window, cx| this.new_group(None, window, cx)))
					.on_action(cx.listener(|this, _: &OpenGroup, _, cx| this.set_open(true, cx)))
					.on_action(cx.listener(|this, _: &CloseGroup, _, cx| this.set_open(false, cx)))
					.flex_1()
					.min_h_0()
					.child(self.list(cx))
					.child(div().flex_none().py_2().border_t_1().border_color(theme.sidebar_border).child(github)),
			)
			.child(ActivityPanel::new(None, self.refreshing(cx)))
	}

	/// a look at github in the background, for the part of a sidebar that says what goes on
	pub fn refreshing(&self, cx: &App) -> Option<ActivityLine> {
		self.hosted.read(cx).refreshing()
	}
}

#[cfg(test)]
mod tests {
	use {
		crate::{
			repository::Folder,
			sandbox::Sandbox,
			settings::SettingsFile,
			ui::{Gooey, main_window::MainWindow, repositories::CloneRepository},
		},
		gpui::{AppContext, Modifiers, MouseButton, TestAppContext, VisualTestContext, point, px},
		gpui_component::Root,
		std::{
			sync::Arc,
			thread,
			time::{Duration, Instant},
		},
	};

	#[gpui::test]
	fn row_test_mouse_and_keys_select_open_rename_and_sort(cx: &mut TestAppContext) {
		let sandbox = Sandbox::new();
		let [one, two] = ["one", "two"].map(|name| sandbox.repository(name));
		let settings = SettingsFile::open(sandbox.root().join("settings.json")).expect("settings");
		settings.edit(|settings| {
			let list = &mut settings.repositories;
			for folder in [&one, &two] {
				list.add(Folder::of(folder));
			}
			list.set_group(&Folder::of(&two), Some("Work")).expect("listed");
		});
		cx.executor().allow_parking();
		cx.update(|cx| {
			gpui_component::init(cx);
			cx.bind_keys(Gooey::keys());
		});
		let runner = Arc::clone(sandbox.runner());
		let (_, cx) = cx.add_window_view(|window, cx| {
			let gooey = cx.new(|cx| MainWindow::new(Ok(runner), Ok(settings.clone()), None, window, cx));
			Root::new(gooey, window, cx)
		});
		let until = |cx: &mut VisualTestContext, done: &dyn Fn(&mut VisualTestContext) -> bool| {
			let began = Instant::now();
			loop {
				cx.run_until_parked();
				if done(cx) {
					return;
				}
				assert!(began.elapsed() < Duration::from_secs(60), "never done");
				thread::sleep(Duration::from_millis(5));
			}
		};
		until(cx, &|cx| cx.debug_bounds("row two").is_some());
		let at = |cx: &mut VisualTestContext, row: &'static str| {
			cx.debug_bounds(row).unwrap_or_else(|| panic!("no {row}")).center()
		};
		let order = || {
			let listed = settings.newest().repositories;
			let listed = listed.listed().iter();
			listed.map(|listed| (listed.name.clone(), listed.group.clone())).collect::<Vec<_>>()
		};
		let entry = |name: &str, group: Option<&str>| (String::from(name), group.map(String::from));
		// return opens a repository, and shift with it writes its name anew until escape or return
		let row = at(cx, "row one");
		cx.simulate_click(row, Modifiers::none());
		cx.simulate_keystrokes("shift-enter");
		cx.simulate_input("other");
		cx.simulate_keystrokes("escape");
		assert_eq!(order(), [entry("one", None), entry("two", Some("Work"))]);
		cx.simulate_keystrokes("shift-enter");
		cx.simulate_input("first");
		cx.simulate_keystrokes("enter");
		assert_eq!(order(), [entry("first", None), entry("two", Some("Work"))]);
		// the first one is dropped onto the group
		let (from, to) = (at(cx, "row first"), at(cx, "row Work"));
		cx.simulate_mouse_down(from, MouseButton::Left, Modifiers::none());
		for place in [from + point(px(0.), px(8.)), to] {
			cx.simulate_mouse_move(place, MouseButton::Left, Modifiers::none());
		}
		cx.simulate_mouse_up(to, MouseButton::Left, Modifiers::none());
		assert_eq!(order(), [entry("two", Some("Work")), entry("first", Some("Work"))]);
		// left closes the group around the selection, and right opens it again
		let row = at(cx, "row two");
		cx.simulate_click(row, Modifiers::none());
		cx.simulate_keystrokes("left");
		cx.run_until_parked();
		assert!(cx.debug_bounds("row two").is_none());
		cx.simulate_keystrokes("right down enter");
		until(cx, &|cx| cx.debug_bounds("row two").is_none());
		cx.simulate_keystrokes("cmd-ctrl-r");
		cx.run_until_parked();
		assert!(cx.debug_bounds("row two").is_some());
		let recent = settings.newest().repositories;
		assert_eq!(recent.recent_first()[0].folder, Folder::of(&two));
		// a sheet gives the keyboard back to the list
		cx.dispatch_action(CloneRepository);
		cx.simulate_keystrokes("escape enter");
		until(cx, &|cx| cx.debug_bounds("row two").is_none());
	}
}
