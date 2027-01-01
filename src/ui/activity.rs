use {
	super::{
		CloseCommand, CloseWindow, CopyPicked, FindCommand, Gooey, OpenCommand, PickAll, SelectNext, SelectPrevious,
		TurnPageDown, TurnPageUp,
		activity_text::{Chunk, Counted, Line, Lines, Part, Text, Took},
		clearing::{Old, Older, Weight},
		open_menu::{ContextMenu, DropdownMenu, OpenMenu},
		sticky::StickyHeading,
		tall_list::TallList,
	},
	crate::{
		command::{ActivityLog, Entry, Filter, LogError, Runner, Standing},
		query::Query,
		settings::{SettingsError, SettingsFile, Ticks},
		vcs::Tool,
	},
	gpui::{
		AnyElement, App, AppContext, BorrowAppContext, Bounds, ClipboardItem, Context, Div, Entity, FocusHandle,
		FontWeight, Hsla, IntoElement, MouseButton, MouseDownEvent, MouseMoveEvent, ParentElement, Pixels, Render, Role,
		ScrollEvent, SharedString, Styled, Subscription, Task, TitlebarOptions, WeakEntity, Window, WindowBounds,
		WindowOptions, canvas, div, font, point, prelude::*, px, rgb, size, transparent_black, white,
	},
	gpui_base::ScrollBounce,
	gpui_component::{
		ActiveTheme, Icon, Sizable,
		button::Button,
		checkbox::Checkbox,
		h_flex,
		input::{Input, InputEvent, InputState},
		menu::{PopupMenu, PopupMenuItem},
		scroll::{ScrollableElement, ScrollbarHandle},
		v_flex,
	},
	gpui_kit_assets::IconName,
	jiff::{Timestamp, ZonedDateTime, civil::Date, tz::TimeZone},
	smol::{
		channel::{self, Sender},
		future,
	},
	std::{
		collections::{BTreeMap, BTreeSet, HashMap},
		mem,
		ops::Range,
		path::Path,
		sync::Arc,
		time::Duration,
	},
};

/// the commands of one day that the filter shows
#[derive(Clone, Debug, PartialEq, Eq)]
struct Day {
	date: Date,
	commands: Vec<Arc<Entry>>,
	/// nothing can be added to it anymore, so it never has to be read again
	is_over: bool,
}

/// what is read of the log at once
#[derive(Debug, Default)]
struct Listing {
	days: Vec<Arc<Day>>,
	/// whether there are days that were not read
	goes_on: bool,
	/// every folder that a command ran in on the days that were read, whatever the filter shows
	folders: BTreeSet<String>,
	size: u64,
	/// why some day could not be read, which leaves out that day alone
	failure: Option<LogError>,
	/// whether nothing in the whole log has the words that are looked for, and these commands come near them
	is_similar: bool,
}

impl Listing {
	/// the newest days with as many commands as wanted, and never fewer days than are known, or the ones that i read
	/// would go while today gets longer
	/// what is known already is read again only while the day can still change, which goes by the date and not by
	/// the place of a day, because the date goes back on a flight to the west
	/// every day that is read is handed over at once, because the search for older ones can take long
	async fn read(
		log: &ActivityLog,
		filter: &Filter,
		known: &[Arc<Day>],
		wanted: usize,
		today: Date,
		found: &Sender<Arc<Day>>,
	) -> Result<Self, LogError> {
		let mut listing = Self { size: log.size()?, ..Self::default() };
		let oldest = known.last().map_or(Date::MAX, |day| day.date);
		for date in log.days()? {
			if date < oldest && listing.count() >= wanted {
				listing.goes_on = true;
				break;
			}
			// another search can take the place of this one between two days
			future::yield_now().await;
			let known = known.iter().find(|day| day.date == date);
			if date < today
				&& let Some(day) = known.filter(|day| day.is_over)
			{
				listing.days.push(day.clone());
				continue;
			}
			let entries = match log.entries(date) {
				Ok(entries) => entries,
				Err(error) => {
					listing.failure.get_or_insert(error);
					listing.days.extend(known.cloned());
					continue;
				}
			};
			listing.folders.extend(Self::folders(&entries));
			let shown = entries.into_iter().filter(|entry| filter.shows(entry));
			let commands = shown.map(Arc::new).collect::<Vec<_>>();
			let is_running = |entry: &Arc<Entry>| entry.standing() == Standing::Running;
			let day = Arc::new(Day { date, is_over: date < today && !commands.iter().any(is_running), commands });
			// nobody listens anymore once the window is closed
			found.try_send(day.clone()).ok();
			listing.days.push(day);
		}
		Ok(listing)
	}

	/// the newest days as `read` lists them, and where nothing in the whole log has the words, what comes near them
	/// the days that are known came from the same search, and were similar or not
	async fn nearest(
		log: &ActivityLog,
		filter: &Filter,
		(known, was_similar): (&[Arc<Day>], bool),
		wanted: usize,
		today: Date,
		found: &Sender<Arc<Day>>,
	) -> Result<Self, LogError> {
		let listing = if was_similar {
			// nothing in these days had the words, so the ones that are over need no other look for every new command
			let empty = known.iter().map(|day| Arc::new(Day { commands: Vec::new(), ..Day::clone(day) }));
			let empty = empty.collect::<Vec<_>>();
			// a day without a command must not take the place of the one on screen
			let (unheard, _) = channel::unbounded();
			Self::read(log, filter, &empty, wanted, today, &unheard).await?
		} else {
			Self::read(log, filter, known, wanted, today, found).await?
		};
		let Some(forgiving) = filter.forgiving().filter(|_| listing.count() == 0) else {
			return Ok(listing);
		};
		let known = match was_similar {
			true => known,
			false => &[],
		};
		let near = Self::read(log, &forgiving, known, wanted, today, found).await?;
		Ok(Self { is_similar: near.count() > 0, ..near })
	}

	/// the folders that commands ran in, as they are shown
	fn folders(entries: &[Entry]) -> BTreeSet<String> {
		// a day has thousands of commands in a few folders
		let folders = entries.iter().map(|entry| &entry.folder[..]);
		let folders = folders.collect::<BTreeSet<_>>().into_iter();
		folders.map(Entry::shown_folder).collect()
	}

	fn count(&self) -> usize {
		self.days.iter().map(|day| day.commands.len()).sum()
	}
}

/// what is read of the log at once, with every command by its number
type Arrival = (Listing, HashMap<u64, Arc<Entry>>);

/// one row of the window, which stays the same row whatever is listed around it
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Row {
	Day(Date),
	Command(u64),
	/// some lines of a part of an open command, or the words in the place of a part that has none
	Lines(u64, Part, usize),
}

/// the lines i picked with the mouse, all in one part of one command, by where their bytes are
#[derive(Clone, Debug, PartialEq, Eq)]
struct Picked {
	command: u64,
	part: Part,
	/// the line where it began and the one where it ends, in whatever order
	from: Range<u64>,
	to: Range<u64>,
}

impl Picked {
	fn range(&self) -> Range<u64> {
		self.from.start.min(self.to.start)..self.from.end.max(self.to.end)
	}
}

/// the window that lists every command that the app ran
pub struct ActivityWindow {
	runner: Result<Arc<Runner>, LogError>,
	settings_file: Result<SettingsFile, SettingsError>,
	words: Entity<InputState>,
	/// the folder whose commands are listed, and nothing for all of them
	repository: Option<String>,
	hides_reads: bool,
	listing: Listing,
	/// how many commands are wanted, which grows as the list is scrolled
	wanted: usize,
	reading: Option<Task<()>>,
	/// whether the search that is asked for now was looked for to the end of the log once
	is_searched: bool,
	/// whether something was logged while the log was read
	is_behind: bool,
	/// why nothing of the list could be read
	failure: Option<LogError>,
	/// what i asked for last and did not get, such as a copy or a setting that is kept
	notice: Option<SharedString>,
	commands: HashMap<u64, Arc<Entry>>,
	/// the parts of every command that is open, and none for one that did not come into sight yet
	open: HashMap<u64, BTreeMap<Part, Text>>,
	/// whether i had everything opened, which goes for what comes into the list later too
	opens_all: bool,
	/// the open commands in sight and a little beyond, whose lines are the only ones in memory
	near: BTreeSet<u64>,
	rows: TallList<Row>,
	/// whether lines were counted since the rows were put below each other, which waits for the next look at them,
	/// because every text of every command in sight has its own count
	is_counted: bool,
	/// how many letters fit into a line of an open command
	columns: usize,
	selected: Option<u64>,
	/// the command that a right click was made on, until its menu is there
	pointed: Option<u64>,
	picked: Option<Picked>,
	/// the part that the mouse was pressed in, which a drag picks lines of until the next press
	dragged: Option<(u64, Part)>,
	/// what was copied a moment ago, which has a tick for as long as this is there
	copied: Option<(u64, Part)>,
	copying: Option<Task<()>>,
	/// every folder that is in the log
	folders: BTreeSet<String>,
	finding: Option<Task<()>>,
	focus: FocusHandle,
	_following: Option<Task<()>>,
	_subscriptions: [Subscription; 2],
}

impl ActivityWindow {
	/// how many more commands are read when the end of the list comes into sight
	const PART: usize = 500;
	/// how many rows before the end the next ones are read, so that they are there in time
	const AHEAD: usize = 100;
	/// how long the log is left alone after a look at it, so that many short commands need few looks
	const PAUSE: Duration = Duration::from_millis(200);
	const TICK: Duration = Duration::from_millis(1500);
	const DAY: f64 = 30.;
	const COMMAND: f64 = 28.;
	const LINE: f64 = 18.;
	/// the room above and below a part of an open command
	const PADDING: f64 = 4.;
	/// a part of an open command that has one line
	const NOTE: f64 = Self::LINE + 2. * Self::PADDING;
	const LABEL: f32 = 124.;
	const MARGIN: f32 = 16.;
	const TEXT: f32 = 12.;
	/// a row cuts off what has no room, and shaping all of a command that names a thousand files takes too long
	const COMMAND_IN_ROW: usize = 1000;

	/// opens the window, or brings the one that is already open to the front
	pub fn open(gooey: &Gooey, cx: &mut App) {
		if Gooey::bring_to_front::<Self>(cx) {
			return;
		}
		let options = WindowOptions {
			window_bounds: Some(WindowBounds::Windowed(Bounds::centered(None, size(px(1000.), px(640.)), cx))),
			window_min_size: Some(size(px(640.), px(360.))),
			titlebar: Some(TitlebarOptions { title: Some("Activity Log".into()), ..TitlebarOptions::default() }),
			..WindowOptions::default()
		};
		let gooey = gooey.clone();
		// if it can't open there is nothing to say it in, and nothing is lost
		Gooey::open_window(
			options,
			|_, _| Tool::Git,
			cx,
			move |window, cx| cx.new(|cx| Self::new(gooey.runner, gooey.settings_file, window, cx)),
		)
		.detach();
	}

	pub fn new(
		runner: Result<Arc<Runner>, LogError>,
		settings_file: Result<SettingsFile, SettingsError>,
		window: &mut Window,
		cx: &mut Context<Self>,
	) -> Self {
		let words = cx.new(|cx| InputState::new(window, cx).placeholder("Search Commands and Folders"));
		// tab leads from the search field to the list and back
		let focus = cx.focus_handle().tab_stop(true);
		focus.focus(window, cx);
		let changes = runner.as_ref().ok().map(|runner| runner.log().changes());
		let following = changes.map(|changes| {
			// what was logged before is in the first look, and needs no second one
			changes.try_recv().ok();
			cx.spawn(async move |this, cx| {
				while changes.recv().await.is_ok() && this.update(cx, |this, cx| this.changed(cx)).is_ok() {
					cx.background_executor().timer(Self::PAUSE).await;
				}
			})
		});
		let mut activity = Self {
			_subscriptions: [
				cx.subscribe(&words, |this, _, event: &InputEvent, cx| {
					if matches!(event, InputEvent::Change) {
						this.look_for(cx);
					}
				}),
				// without any focus no key arrives here
				cx.on_focus_lost(window, |this, window, cx| this.focus.focus(window, cx)),
			],
			_following: following,
			runner,
			settings_file,
			words,
			repository: None,
			hides_reads: cx.default_global::<Ticks>().hides_reads,
			listing: Listing::default(),
			wanted: Self::PART,
			reading: None,
			is_searched: false,
			is_behind: false,
			failure: None,
			notice: None,
			commands: HashMap::new(),
			open: HashMap::new(),
			opens_all: false,
			near: BTreeSet::new(),
			rows: TallList::new(f64::from(Gooey::ROOM), Self::DAY),
			is_counted: false,
			columns: 80,
			selected: None,
			pointed: None,
			picked: None,
			dragged: None,
			copied: None,
			copying: None,
			folders: BTreeSet::new(),
			finding: None,
			focus,
		};
		activity.read(cx);
		activity.find_folders(cx);
		activity
	}

	fn filter(&self, cx: &App) -> Filter {
		Filter::new(&self.words.read(cx).value(), self.repository.as_deref().map(Path::new), self.hides_reads)
	}

	/// something was logged, which is looked at once the look that is taken now is over, because one that starts
	/// over for every command would never get to the end of a long log
	fn changed(&mut self, cx: &mut Context<Self>) {
		match self.reading {
			Some(_) => self.is_behind = true,
			None => self.read(cx),
		}
	}

	/// lists the commands anew after another search, from the newest one
	fn look_for(&mut self, cx: &mut Context<Self>) {
		self.listing.days.clear();
		self.listing.is_similar = false;
		// what the last search could not read says nothing about this one until it is over
		self.listing.failure = None;
		self.failure = None;
		self.is_searched = false;
		self.wanted = Self::PART;
		self.rows.scroll_by(f64::MIN);
		self.read(cx);
		cx.notify();
	}

	/// reads as many commands as are wanted, while the old ones stay on screen
	fn read(&mut self, cx: &mut Context<Self>) {
		let Ok(runner) = &self.runner else {
			return;
		};
		let (runner, filter) = (runner.clone(), self.filter(cx));
		let (known, wanted) = (self.listing.days.clone(), self.wanted);
		let was_similar = self.listing.is_similar;
		self.is_behind = false;
		let (sender, found) = channel::unbounded();
		let listing = cx.background_spawn(async move {
			let today = ZonedDateTime::now().date();
			let known = (&known[..], was_similar);
			let listing = Listing::nearest(runner.log(), &filter, known, wanted, today, &sender).await?;
			// a day can have so many commands that the window would hang while this is made
			let commands = listing.days.iter().flat_map(|day| &day.commands);
			let commands = commands.map(|entry| (entry.id, entry.clone())).collect();
			Ok((listing, commands))
		});
		self.reading = Some(cx.spawn(async move |this, cx| {
			while let Ok(day) = found.recv().await {
				this.update(cx, |this, cx| this.found(day, cx)).ok();
			}
			let listing = listing.await;
			// the window may be closed by now
			this.update(cx, |this, cx| this.arrived(listing, cx)).ok();
		}));
	}

	/// lists a day before the ones below it are read, while one that is listed already changes with all the others
	fn found(&mut self, day: Arc<Day>, cx: &mut Context<Self>) {
		let days = &mut self.listing.days;
		let place = days.partition_point(|known| known.date > day.date);
		let is_first = days.is_empty();
		if days.get(place).is_none_or(|known| known.date != day.date) {
			days.insert(place, day.clone());
			self.open_new(day.commands.iter().map(|entry| entry.id));
			let commands = day.commands.iter().map(|entry| (entry.id, entry.clone()));
			self.commands.extend(commands);
			self.arrange(cx);
		}
		if is_first {
			// a command that is open holds its place among new ones, and not in what another search finds
			self.rows.scroll_by(f64::MIN);
		}
	}

	fn arrived(&mut self, listing: Result<Arrival, LogError>, cx: &mut Context<Self>) {
		self.reading = None;
		self.is_searched = true;
		self.failure = listing.as_ref().err().copied();
		if let Ok((listing, commands)) = listing {
			self.open_new(commands.keys().copied());
			self.commands = commands;
			self.folders.extend(listing.folders.iter().cloned());
			self.listing = listing;
			// a command that is not listed anymore is closed, and one that ended while it was open says how
			self.open.retain(|id, _| self.commands.contains_key(id));
			let filled = self.open.iter().filter(|(_, parts)| !parts.is_empty());
			for id in filled.map(|(id, _)| *id).collect::<Vec<_>>() {
				self.fill(id);
			}
		}
		if self.is_behind {
			self.read(cx);
		}
		self.arrange(cx);
	}

	/// opens what comes into the list, once i had everything opened
	fn open_new(&mut self, ids: impl Iterator<Item = u64>) {
		if self.opens_all {
			let new = ids.filter(|id| !self.commands.contains_key(id));
			self.open.extend(new.map(|id| (id, BTreeMap::new())));
		}
	}

	/// looks through the whole log for the folders to choose from, which come one day after the other
	fn find_folders(&mut self, cx: &mut Context<Self>) {
		let Ok(runner) = self.runner.clone() else {
			return;
		};
		self.finding = Some(cx.spawn(async move |this, cx| {
			let log = runner.clone();
			let days = cx.background_spawn(async move { log.log().days() }).await;
			// what fails here only shortens the menu, and the list says what is wrong with the log
			for day in days.unwrap_or_default() {
				let log = runner.clone();
				let folders = cx.background_spawn(async move { Listing::folders(&log.log().entries(day).unwrap_or_default()) });
				let folders = folders.await;
				if this.update(cx, |this, _| this.folders.extend(folders)).is_err() {
					return;
				}
			}
		}));
	}

	/// puts the rows below each other again after something came, went or changed
	fn arrange(&mut self, cx: &mut Context<Self>) {
		let mut rows = Vec::new();
		for day in &self.listing.days {
			if !day.commands.is_empty() {
				rows.push((Row::Day(day.date), Self::DAY));
			}
			for entry in &day.commands {
				rows.push((Row::Command(entry.id), Self::COMMAND));
				let Some(parts) = self.open.get(&entry.id) else {
					continue;
				};
				if parts.is_empty() {
					// as tall as the parts will be if none has more than a line, and with the name of the first one,
					// which keeps the place that i scrolled to when they come
					let height = Part::ALL.len() as f64 * Self::NOTE;
					rows.push((Row::Lines(entry.id, Part::Command, 0), height));
				}
				for (part, text) in parts {
					if text.is_note() {
						rows.push((Row::Lines(entry.id, *part, 0), Self::NOTE));
						continue;
					}
					let last = text.chunks.len() - 1;
					rows.extend(text.chunks.iter().enumerate().map(|(place, chunk)| {
						let ends = usize::from(place == 0) + usize::from(place == last);
						let height = chunk.lines as f64 * Self::LINE + ends as f64 * Self::PADDING;
						(Row::Lines(entry.id, *part, place), height)
					}));
				}
			}
		}
		// what is open is read or picked in, so nothing moves it, and new commands wait above
		let is_held = !self.open.is_empty();
		self.rows.replace(rows, |row| matches!(row, Row::Day(_)), is_held);
		cx.notify();
	}

	/// brings the parts of an open command up to date, whose lines are counted once they are near
	fn fill(&mut self, id: u64) {
		let Some(entry) = self.commands.get(&id).cloned() else {
			return;
		};
		for part in Part::ALL {
			let source = part.source(&entry);
			let known = self.open.get(&id).and_then(|parts| parts.get(&part));
			if known.is_some_and(|text| text.source == source) {
				continue;
			}
			let parts = self.open.entry(id).or_default();
			parts.insert(part, Text::new(source));
		}
	}

	/// has what is in sight or near it read, and forgets the lines of what is not anymore, so that thousands of
	/// commands can be open
	fn prepare(&mut self, cx: &mut Context<Self>) {
		if mem::take(&mut self.is_counted) {
			self.arrange(cx);
		}
		let near = self.rows.rows()[self.rows.near()].iter();
		let near = near.filter_map(|row| match row {
			Row::Lines(id, ..) => Some(*id),
			Row::Day(_) | Row::Command(_) => None,
		});
		let near = near.collect::<BTreeSet<_>>();
		let new = near.iter().filter(|id| self.open[*id].is_empty());
		let new = new.copied().collect::<Vec<_>>();
		for id in &new {
			self.fill(*id);
		}
		if !new.is_empty() {
			self.arrange(cx);
		}
		for id in &near {
			let parts = self.open.get(id).into_iter().flatten();
			let parts = parts.filter(|(_, text)| text.asked != Some(self.columns));
			for part in parts.map(|(part, _)| *part).collect::<Vec<_>>() {
				self.count(*id, part, cx);
			}
		}
		for id in self.near.difference(&near) {
			let parts = self.open.get_mut(id).into_iter().flatten();
			parts.for_each(|(_, text)| text.lines.clear());
		}
		self.near = near;
	}

	fn text(&mut self, id: u64, part: Part) -> Option<&mut Text> {
		self.open.get_mut(&id)?.get_mut(&part)
	}

	/// the room above the first line of a chunk
	fn above(chunk: usize) -> f64 {
		match chunk {
			0 => Self::PADDING,
			_ => 0.,
		}
	}

	/// the first byte in sight, where it is one of this text
	fn seen(&self, id: u64, part: Part) -> Option<u64> {
		let first = self.rows.visible().start;
		let place = match *self.rows.rows().get(first)? {
			Row::Lines(command, shown, place) if (command, shown) == (id, part) => place,
			_ => return None,
		};
		let line = (-self.rows.offset(first) - Self::above(place)) / Self::LINE;
		self.open.get(&id)?.get(&part)?.byte(place, line as usize)
	}

	/// puts the lines for another width in the place of the old ones, and the first byte in sight stays there
	/// if i scrolled to where the new lines are not known yet they come back
	fn recount(&mut self, id: u64, part: Part, counted: Counted, cx: &mut Context<Self>) -> Result<(), Vec<Chunk>> {
		let (seen, place) = (self.seen(id, part), counted.place);
		if seen.is_some_and(|byte| !counted.chunks[place].holds(byte)) {
			return Err(counted.chunks);
		}
		let line = seen.map(|byte| counted.lines.partition_point(|line| line.range.end <= byte));
		let is_near = self.near.contains(&id);
		if let Some(text) = self.text(id, part) {
			text.recount(counted);
			if !is_near {
				text.lines.clear();
			}
		}
		let Some(line) = line else {
			self.counted(cx);
			return Ok(());
		};
		self.arrange(cx);
		let row = Row::Lines(id, part, place);
		if let Some(row) = self.rows.rows().iter().position(|other| *other == row) {
			let into = Self::above(place) + line as f64 * Self::LINE;
			self.rows.scroll_to(row, into);
		}
		Ok(())
	}

	fn counted(&mut self, cx: &mut Context<Self>) {
		self.is_counted = true;
		cx.notify();
	}

	fn failed(&mut self, id: u64, part: Part, failure: LogError, cx: &mut Context<Self>) {
		if let Some(text) = self.text(id, part) {
			text.failure = Some(failure);
			self.counted(cx);
		}
	}

	/// counts the lines of a text piece by piece, while the ones that are counted can already be read
	/// lines that are as wide as the window was stay in sight until the new ones reach the place that i read
	fn count(&mut self, id: u64, part: Part, cx: &mut Context<Self>) {
		let (Ok(runner), columns) = (self.runner.clone(), self.columns) else {
			return;
		};
		let Some(text) = self.text(id, part) else {
			return;
		};
		text.asked = Some(columns);
		let Some(source) = text.source.clone().filter(|source| source.length() > 0) else {
			return;
		};
		let known = text.masked.clone();
		text.counting = Some(cx.spawn(async move |this, cx| {
			let log = runner.clone();
			let masked = cx.background_spawn(async move { known.map_or_else(|| source.masked(log.log()), Ok) });
			let masked = masked.await;
			let source = this.update(cx, |this, cx| match (masked, this.text(id, part)) {
				(Ok(masked), Some(text)) => Some(text.masked.insert(masked).clone()),
				(Err(error), _) => {
					this.failed(id, part, error, cx);
					None
				}
				(Ok(_), None) => None,
			});
			let Ok(Some(source)) = source else {
				return;
			};
			let mut chunks = Vec::new();
			loop {
				let Ok(seen) = this.read_with(cx, |this, _| this.seen(id, part)) else {
					return;
				};
				let (source, runner) = (source.clone(), runner.clone());
				let counted = cx.background_spawn(async move {
					let byte = seen.unwrap_or(0);
					Chunk::count_to(byte, chunks, &source, runner.log(), columns).await
				});
				let counted = counted.await;
				let recounted = this.update(cx, |this, cx| match counted {
					Ok(counted) => this.recount(id, part, counted, cx),
					Err(error) => {
						this.failed(id, part, error, cx);
						Ok(())
					}
				});
				match recounted {
					Ok(Err(known)) => chunks = known,
					_ => break,
				}
			}
			loop {
				let end = this.update(cx, |this, _| {
					let text = this.text(id, part)?;
					let end = text.chunks.last()?.end();
					(text.failure.is_none() && end < source.length()).then_some(end)
				});
				let Ok(Some(from)) = end else {
					return;
				};
				let (source, runner) = (source.clone(), runner.clone());
				let chunks = cx.background_spawn(async move { Chunk::next(&source, runner.log(), from, columns) });
				let chunks = chunks.await;
				this
					.update(cx, |this, cx| match (chunks, this.text(id, part)) {
						(Ok(chunks), Some(text)) => {
							text.chunks.extend(chunks);
							this.counted(cx);
						}
						(Err(error), _) => this.failed(id, part, error, cx),
						(Ok(_), None) => {}
					})
					.ok();
			}
		}));
	}

	/// the lines of a chunk that comes into sight, once they are read
	fn lines(&mut self, id: u64, part: Part, place: usize, cx: &mut Context<Self>) -> Option<Arc<[Line]>> {
		let runner = self.runner.clone().ok()?;
		let text = self.text(id, part)?;
		let columns = text.columns;
		match text.lines.get(&place) {
			Some(Lines::Read(lines)) => return Some(lines.clone()),
			Some(Lines::Reading { .. }) => return None,
			None => {}
		}
		let (source, chunk) = (text.masked.clone()?, *text.chunks.get(place)?);
		let task = cx.spawn(async move |this, cx| {
			let lines = cx.background_spawn(async move { chunk.read(&source, runner.log(), columns) });
			let lines = lines.await;
			this
				.update(cx, |this, cx| match (lines, this.text(id, part)) {
					(Ok(lines), Some(text)) => {
						text.lines.insert(place, Lines::Read(lines));
						cx.notify();
					}
					(Err(error), _) => this.failed(id, part, error, cx),
					(Ok(_), None) => {}
				})
				.ok();
		});
		text.reading(place, task);
		None
	}

	fn is_open(&self, id: u64) -> bool {
		self.open.contains_key(&id)
	}

	fn open_command(&mut self, id: u64, cx: &mut Context<Self>) {
		if !self.is_open(id) {
			self.fill(id);
			self.arrange(cx);
		}
	}

	fn close_command(&mut self, id: u64, cx: &mut Context<Self>) {
		self.open.remove(&id);
		// once the last one is closed nothing is left of having opened all of them
		self.opens_all &= !self.open.is_empty();
		self.picked.take_if(|picked| picked.command == id);
		self.arrange(cx);
	}

	fn toggle(&mut self, id: u64, cx: &mut Context<Self>) {
		match self.is_open(id) {
			true => self.close_command(id, cx),
			false => self.open_command(id, cx),
		}
	}

	fn is_any_open(&self) -> bool {
		self.opens_all || !self.open.is_empty()
	}

	/// opens every command that the filter shows, also the ones that are read later, or closes all of them as soon
	/// as one is open
	fn toggle_all(&mut self, cx: &mut Context<Self>) {
		self.opens_all = !self.is_any_open();
		self.open.clear();
		self.picked = None;
		if self.opens_all {
			let ids = self.commands.keys().copied();
			self.open = ids.map(|id| (id, BTreeMap::new())).collect();
		}
		self.arrange(cx);
	}

	/// the next command above or below the selected one, whatever is open in between, and the first one where none
	/// is selected
	fn neighbor(&self, forward: bool) -> Option<(usize, u64)> {
		let rows = self.rows.rows();
		let command = |place: usize| match rows[place] {
			Row::Command(id) => Some((place, id)),
			_ => None,
		};
		let selected = self.selected.map(Row::Command);
		let selected = rows.iter().position(|row| Some(*row) == selected);
		match selected {
			None => (0..rows.len()).find_map(command),
			Some(place) if forward => (place + 1..rows.len()).find_map(command),
			Some(place) => (0..place).rev().find_map(command),
		}
	}

	fn select_neighbor(&mut self, forward: bool, cx: &mut Context<Self>) {
		if let Some((place, id)) = self.neighbor(forward) {
			(self.selected, self.picked) = (Some(id), None);
			self.rows.reveal(place);
			cx.notify();
		}
	}

	/// picks a line, or with shift every line from the one that was picked first
	fn pick(&mut self, id: u64, part: Part, line: Range<u64>, extends: bool) {
		match &mut self.picked {
			Some(picked) if extends && (picked.command, picked.part) == (id, part) => picked.to = line,
			_ => self.picked = Some(Picked { command: id, part, from: line.clone(), to: line }),
		}
		self.selected = Some(id);
	}

	/// picks the whole text that a line is picked in
	fn pick_all(&mut self, cx: &mut Context<Self>) {
		if let Some(picked) = self.picked.clone()
			&& let Some(source) = self.text(picked.command, picked.part).and_then(|text| text.masked.as_ref())
		{
			let length = source.length();
			self.pick(picked.command, picked.part, 0..0, false);
			self.pick(picked.command, picked.part, length..length, true);
			cx.notify();
		}
	}

	/// copies the lines that are picked, and otherwise the selected command
	fn copy_picked(&mut self, cx: &mut Context<Self>) {
		if let Some(picked) = self.picked.clone() {
			self.copy(picked.command, picked.part, Some(picked.range()), cx);
		} else if let Some(id) = self.selected {
			self.copy(id, Part::Command, None, cx);
		}
	}

	/// what can be done with the command that a right click was made on, and nothing beside one
	fn menu(this: &WeakEntity<Self>, menu: PopupMenu, cx: &mut App) -> PopupMenu {
		let Some(view) = this.upgrade() else {
			return menu;
		};
		let pointed = view.update(cx, |this, _| this.pointed.take());
		let activity = view.read(cx);
		let Some(entry) = pointed.and_then(|id| activity.commands.get(&id)).cloned() else {
			return menu;
		};
		let (day, id, with_folder) = (entry.day, entry.id, entry.with_folder());
		let copy = |part| {
			Self::item(this, format!("Copy {part}"), move |this, cx| {
				this.copy(id, part, None, cx);
			})
		};
		let lines =
			activity.picked.as_ref().map(|_| Self::item(this, "Copy Selected Lines", |this, cx| this.copy_picked(cx)));
		let texts = [Part::Input, Part::Errors, Part::Output].into_iter();
		let texts = texts.filter(|part| {
			let source = part.source(&entry);
			source.is_some_and(|source| source.length() > 0)
		});
		let toggle = match activity.is_open(id) {
			true => "Collapse",
			false => "Expand",
		};
		let menu = menu.item(copy(Part::Command)).item(Self::item(this, "Copy with Absolute Path", move |_, cx| {
			cx.write_to_clipboard(ClipboardItem::new_string(with_folder.clone()));
		}));
		let rest = lines.into_iter().chain(texts.map(copy));
		let this = this.clone();
		rest
			.fold(menu.separator(), PopupMenu::item)
			.separator()
			.item(Self::item(&this, toggle, move |this, cx| this.toggle(id, cx)))
			.separator()
			.item(PopupMenuItem::new("Clear Until Here\u{2026}").on_click(move |_, window, cx| {
				// the window may be closed by the time the menu is clicked
				this.update(cx, |this, cx| this.ask_to_clear_until(day, id, window, cx)).ok();
			}))
	}

	fn item(
		this: &WeakEntity<Self>,
		label: impl Into<SharedString>,
		act: impl Fn(&mut Self, &mut Context<Self>) + 'static,
	) -> PopupMenuItem {
		let this = this.clone();
		PopupMenuItem::new(label).on_click(move |_, _, cx| {
			// the window may be closed by the time the menu is clicked
			this.update(cx, |this, cx| act(this, cx)).ok();
		})
	}

	/// copies some lines of a part of a command, or all of it
	fn copy(&mut self, id: u64, part: Part, lines: Option<Range<u64>>, cx: &mut Context<Self>) {
		let source = self.commands.get(&id).and_then(|entry| part.source(entry));
		let (Ok(runner), Some(source)) = (self.runner.clone(), source) else {
			return;
		};
		let reading = cx.background_spawn(async move {
			let source = source.masked(runner.log())?;
			let lines_or_all = lines.clone().unwrap_or(0..source.length());
			let mut text = Line::copied(&source, runner.log(), lines_or_all)?;
			// a line that is pasted into a terminal must not run before i press return
			if lines.is_some() && text.ends_with('\n') {
				text.pop();
			}
			Ok::<_, LogError>(text)
		});
		self.copied = None;
		self.copying = Some(cx.spawn(async move |this, cx| {
			let text = reading.await;
			let copied = this.update(cx, |this, cx| {
				this.tell(text.as_ref().err());
				if let Ok(text) = text {
					cx.write_to_clipboard(ClipboardItem::new_string(text));
					this.copied = Some((id, part));
				}
				cx.notify();
			});
			if copied.is_ok() {
				cx.background_executor().timer(Self::TICK).await;
				this
					.update(cx, |this, cx| {
						this.copied = None;
						cx.notify();
					})
					.ok();
			}
		}));
	}

	/// says what went wrong with the last thing i asked for, or nothing anymore if it went well
	fn tell(&mut self, failure: Option<&impl ToString>) {
		self.notice = failure.map(|failure| failure.to_string().into());
	}

	/// remembers it at once, also while no other window is open that would save it
	fn hide_reads(&mut self, hides: bool, cx: &mut Context<Self>) {
		self.hides_reads = hides;
		cx.update_global(|ticks: &mut Ticks, _| ticks.hides_reads = hides);
		if let Ok(file) = &self.settings_file {
			let saving = file.edit_everywhere(|settings| settings.ticks.hides_reads = hides, cx);
			cx.spawn(async move |this, cx| {
				let saved = saving.await;
				this
					.update(cx, |this, cx| {
						this.tell(saved.as_ref().err());
						cx.notify();
					})
					.ok();
			})
			.detach();
		}
		self.look_for(cx);
	}

	/// asks how much of the log goes, once it is known what each choice would take
	fn ask_to_clear(&mut self, window: &mut Window, cx: &mut Context<Self>) {
		let Ok(runner) = self.runner.clone() else {
			return;
		};
		Old::ask_in(runner, window, cx, |this, before, cx| match before {
			Ok(before) => this.clear(before, cx),
			Err(error) => {
				this.tell(Some(&error));
				cx.notify();
			}
		});
	}

	/// asks whether everything older than a command goes, once it is known how much that is
	fn ask_to_clear_until(&mut self, day: Date, id: u64, window: &mut Window, cx: &mut Context<Self>) {
		let Ok(runner) = self.runner.clone() else {
			return;
		};
		// every command that goes is counted, and the words say so where the list leaves some of them out
		let is_filtered = self.filter(cx) != Filter::default();
		let older = cx.background_spawn(async move { Older::read(runner.log(), day, id, is_filtered) });
		let looking = cx.spawn_in(window, async move |this, cx| {
			let older = older.await;
			this
				.update_in(cx, |this, window, cx| match older {
					Ok(older) => {
						let this = cx.weak_entity();
						older.ask(window, cx, move |cx| {
							let until = move |log: &ActivityLog| log.clear_until(day, id);
							this.update(cx, |this, cx| this.clear_with(until, cx)).ok();
						})
					}
					Err(error) => {
						this.tell(Some(&error));
						cx.notify();
					}
				})
				.ok();
		});
		Gooey::ask_once(cx.entity_id(), looking, window, cx);
	}

	fn clear(&mut self, before: Date, cx: &mut Context<Self>) {
		self.clear_with(move |log| log.clear(before), cx);
	}

	/// clears in the background, and lists what is left once that is over
	fn clear_with(
		&mut self,
		clear: impl FnOnce(&ActivityLog) -> Result<(), LogError> + Send + 'static,
		cx: &mut Context<Self>,
	) {
		let Ok(runner) = self.runner.clone() else {
			return;
		};
		let clearing = cx.background_spawn(async move { clear(runner.log()) });
		cx.spawn(async move |this, cx| {
			let cleared = clearing.await;
			this
				.update(cx, |this, cx| {
					this.tell(cleared.as_ref().err());
					// also after a failure, which can come when some days are gone already
					this.folders.clear();
					this.find_folders(cx);
					// a day that is over is read once and for all, and one that was cut has other lines now
					for day in &mut this.listing.days {
						Arc::make_mut(day).is_over = false;
					}
					this.read(cx);
					cx.notify();
				})
				.ok();
		})
		.detach();
	}

	/// the folders to choose from, each by its own name, or by its whole path where two have the same name
	fn choices(folders: &BTreeSet<String>) -> Vec<(SharedString, String)> {
		let mut names = BTreeMap::<&str, usize>::new();
		for folder in folders {
			*names.entry(Self::name(folder)).or_default() += 1;
		}
		let choices = folders.iter().map(|folder| {
			let name = Self::name(folder);
			let is_alone = names.get(name) == Some(&1);
			let shown = if is_alone { name } else { folder };
			(SharedString::from(String::from(shown)), folder.clone())
		});
		let mut choices = choices.collect::<Vec<_>>();
		choices.sort_by_key(|(name, _)| name.to_lowercase());
		choices
	}

	/// a folder without the path to it
	fn name(folder: &str) -> &str {
		let name = Path::new(folder).file_name().and_then(|name| name.to_str());
		name.unwrap_or(folder)
	}

	/// the time of day in front of a line, which looks the same in the Undo History
	pub fn time(moment: Option<Timestamp>) -> String {
		let moment = moment.map(|moment| moment.to_zoned_datetime(TimeZone::system()));
		let written = moment.map(|moment| moment.strftime("%-I:%M:%S %p").to_string());
		written.unwrap_or_default()
	}

	fn command_row(&self, entry: &Entry, cx: &mut Context<Self>) -> AnyElement {
		let theme = cx.theme();
		let id = entry.id;
		let selected = self.selected == Some(id);
		let quiet = match selected {
			true => white(),
			false => theme.muted_foreground,
		};
		let arrow = match self.is_open(id) {
			true => IconName::ChevronDown,
			false => IconName::ChevronRight,
		};
		let command = entry.without_settings().chars().take(Self::COMMAND_IN_ROW);
		let command = Line::drawn(command.collect::<String>().as_bytes());
		let standing = entry.standing();
		let result = div().min_w_0().truncate().child(standing.to_string());
		let result = match standing {
			// red can't be read on the blue of a selected row, so there it keeps the ground of every other row
			_ if standing.is_red() => {
				result.when(selected, |result| result.px_1().rounded_sm().bg(theme.background)).text_color(theme.danger)
			}
			Standing::Exited(_) => result.text_color(quiet),
			_ if selected => result,
			_ => result.text_color(theme.foreground),
		};
		let removed = entry.removed.then(|| {
			let hint = match entry.is_whole {
				true => "A password or token is hidden here. The log still has it",
				false => "A password or token was removed before this was logged",
			};
			div()
				.id(("removed", id))
				.debug_selector(|| String::from("removed"))
				.tooltip(OpenMenu::hint(hint))
				.child(Icon::new(IconName::EyeOff).xsmall().text_color(quiet))
		});
		let took = entry.end.map(|end| Took(end.milliseconds).to_string());
		let fixed = |width: f32| div().flex_none().w(px(width)).truncate();
		h_flex()
			.id(("command", id))
			.debug_selector(|| format!("command {}", entry.shown().command))
			.role(Role::ListItem)
			.aria_label(command.clone())
			.size_full()
			.pl_2()
			.pr(px(Self::MARGIN))
			.gap_2()
			.when(selected, |row| row.bg(rgb(Gooey::SELECTED)).text_color(white()))
			.when(!selected, |row| row.hover(|row| row.bg(Gooey::hovered(cx))))
			.on_click(cx.listener(move |this, _, window, cx| {
				this.focus.focus(window, cx);
				(this.selected, this.picked) = (Some(id), None);
				this.toggle(id, cx);
			}))
			.on_mouse_down(
				MouseButton::Right,
				cx.listener(move |this, _, window, cx| {
					this.focus.focus(window, cx);
					(this.selected, this.picked) = (Some(id), None);
					this.pointed = Some(id);
					cx.notify();
				}),
			)
			.child(Icon::new(arrow).xsmall().text_color(quiet))
			.child(fixed(82.).text_color(quiet).child(Self::time(Timestamp::from_millisecond(entry.at).ok())))
			.child(fixed(120.).child(Line::drawn(Self::name(entry.shown().folder).as_bytes())))
			.child(
				div()
					.flex_1()
					.min_w_0()
					.truncate()
					.font_family(theme.mono_font_family.clone())
					.text_size(px(Self::TEXT))
					.child(command),
			)
			.child(div().flex_none().w(px(14.)).children(removed))
			.child(fixed(138.).flex().child(result))
			.child(fixed(64.).text_right().text_color(quiet).children(took))
			.into_any_element()
	}

	/// the name of a part of an open command
	fn name_of(part: Part, cx: &App) -> Div {
		h_flex()
			.w_full()
			.h(px(Self::NOTE as f32))
			.pl(px(28.))
			.pr_2()
			.gap_1()
			.justify_between()
			// where the one that has the keyboard is framed
			.border_1()
			.border_color(transparent_black())
			.text_color(cx.theme().muted_foreground)
			.child(part.to_string())
	}

	/// the name of a part that has a text, which a click copies all of
	fn copying(&self, id: u64, part: Part, cx: &mut Context<Self>) -> AnyElement {
		let icon = match self.copied == Some((id, part)) {
			true => IconName::Check,
			false => IconName::Copy,
		};
		Self::name_of(part, cx)
			.id(SharedString::from(format!("{part} {id}")))
			.debug_selector(|| format!("copy {part}"))
			.rounded_md()
			// tab goes from name to name, and return or space copies
			.tab_index(0)
			.focus_visible(|name| name.border_color(cx.theme().ring))
			.hover(|name| name.bg(Gooey::hovered(cx)))
			.tooltip(OpenMenu::hint(format!("Copy {part}")))
			.on_click(cx.listener(move |this, _, _, cx| {
				this.copy(id, part, None, cx);
				cx.notify();
			}))
			.child(Icon::new(icon).xsmall())
			.into_any_element()
	}

	fn line(&self, id: u64, part: Part, line: &Line, cx: &mut Context<Self>) -> AnyElement {
		let theme = cx.theme();
		let picked = self.picked.as_ref();
		let picked = picked.filter(|picked| (picked.command, picked.part) == (id, part));
		let is_picked = picked.is_some_and(|picked| {
			let range = picked.range();
			range.start <= line.range.start && line.range.end <= range.end
		});
		let entry = self.commands.get(&id).filter(|_| part == Part::Result);
		let is_red = entry.is_some_and(|entry| entry.standing().is_red());
		let [pressed, dragged, pointed] = [(); 3].map(|()| line.range.clone());
		div()
			.debug_selector(|| format!("line {}", line.shown))
			.size_full()
			.pl_1()
			.line_height(px(Self::LINE as f32))
			.font_family(theme.mono_font_family.clone())
			.text_size(px(Self::TEXT))
			.whitespace_nowrap()
			.when(is_red, |line| line.text_color(theme.danger))
			.when(is_picked, |line| line.bg(rgb(Gooey::SELECTED)).text_color(white()))
			.child(line.shown.clone())
			.on_mouse_down(
				MouseButton::Left,
				cx.listener(move |this, event: &MouseDownEvent, window, cx| {
					this.focus.focus(window, cx);
					this.dragged = Some((id, part));
					this.pick(id, part, pressed.clone(), event.modifiers.shift);
					cx.notify();
				}),
			)
			.on_mouse_down(
				MouseButton::Right,
				cx.listener(move |this, _, window, cx| {
					this.focus.focus(window, cx);
					// a click on one of the lines that are picked is about all of them
					if !is_picked {
						this.pick(id, part, pointed.clone(), false);
					}
					this.pointed = Some(id);
					cx.notify();
				}),
			)
			.on_mouse_move(cx.listener(move |this, event: &MouseMoveEvent, _, cx| {
				// only a drag that began in the lines of this part goes on in them
				if event.dragging() && this.dragged == Some((id, part)) {
					this.pick(id, part, dragged.clone(), true);
					cx.notify();
				}
			}))
			.into_any_element()
	}

	/// how many letters fit into a line of an open command
	fn fit(&mut self, width: Pixels, window: &Window, cx: &App) {
		let text_system = window.text_system();
		let mono = text_system.resolve_font(&font(cx.theme().mono_font_family.clone()));
		let Ok(letter) = text_system.ch_advance(mono, px(Self::TEXT)) else {
			return;
		};
		let room = width - px(Self::LABEL + Self::MARGIN);
		self.columns = ((room / letter) as usize).clamp(20, Chunk::MOST_COLUMNS);
	}

	/// the rows in sight, each laid out where it belongs
	fn draw(&mut self, bounds: Bounds<Pixels>, window: &mut Window, cx: &mut Context<Self>) -> Vec<AnyElement> {
		self.fit(bounds.size.width, window, cx);
		self.rows.draw_in(bounds);
		self.prepare(cx);
		let visible = self.rows.visible();
		let sticky = self.rows.sticky(|row| matches!(row, Row::Day(_)));
		if self.listing.goes_on
			&& self.reading.is_none()
			&& self.failure.is_none()
			&& visible.end + Self::AHEAD > self.rows.rows().len()
		{
			self.wanted = self.listing.count() + Self::PART;
			self.read(cx);
		}
		let mut drawn = Vec::new();
		let mut put = |mut element: AnyElement,
		               (x, y): (f32, f64),
		               (width, height): (Pixels, f64),
		               window: &mut Window,
		               cx: &mut App| {
			let origin = bounds.origin + point(px(x), px(y as f32));
			let room = size(width, px(height as f32));
			element.prepaint_as_root(origin, room.map(Into::into), window, cx);
			drawn.push(element);
		};
		let width = bounds.size.width;
		let beside = width - px(Self::LABEL);
		for place in visible {
			let top = self.rows.offset(place);
			match self.rows.rows()[place] {
				Row::Day(_) if sticky.is_some_and(|sticky| sticky.row == place) => {}
				Row::Day(date) => {
					let day = Self::day_row(date, cx).into_any_element();
					put(day, (0., top), (width, Self::DAY), window, cx);
				}
				Row::Command(id) => {
					if let Some(entry) = self.commands.get(&id).cloned() {
						let row = self.command_row(&entry, cx);
						put(row, (0., top), (width, Self::COMMAND), window, cx);
					}
				}
				Row::Lines(id, part, _) if self.is_note(id, part) => {
					let name = Self::name_of(part, cx).into_any_element();
					put(name, (0., top), (px(Self::LABEL), Self::NOTE), window, cx);
					let note = self.note(id, part, cx).into_any_element();
					put(note, (Self::LABEL, top), (beside, Self::NOTE), window, cx);
				}
				Row::Lines(id, part, chunk) => {
					if chunk == 0 {
						let name = self.copying(id, part, cx);
						put(name, (0., top), (px(Self::LABEL), Self::NOTE), window, cx);
					}
					let first = top + Self::above(chunk);
					let Some(lines) = self.lines(id, part, chunk, cx) else {
						continue;
					};
					let above = (-first / Self::LINE).max(0.) as usize;
					let bottom = f64::from(f32::from(bounds.size.height));
					for (number, line) in lines.iter().enumerate().skip(above) {
						let top = first + number as f64 * Self::LINE;
						if top >= bottom {
							break;
						}
						let line = self.line(id, part, line, cx);
						put(line, (Self::LABEL, top), (beside, Self::LINE), window, cx);
					}
				}
			}
		}
		// last, because what is drawn last lies on top
		if let Some(sticky) = sticky
			&& let Row::Day(date) = self.rows.rows()[sticky.row]
		{
			let day = StickyHeading::over(Self::day_row(date, cx), cx).into_any_element();
			let top = f64::from(f32::from(sticky.top));
			put(day, (0., top), (width, Self::DAY), window, cx);
		}
		drawn
	}

	fn is_note(&self, id: u64, part: Part) -> bool {
		let text = self.open.get(&id).and_then(|parts| parts.get(&part));
		text.is_none_or(Text::is_note)
	}

	/// the heading of a day, which looks the same in the Undo History
	pub fn day_row(date: Date, cx: &App) -> Div {
		let theme = cx.theme();
		h_flex()
			.debug_selector(|| format!("day {date}"))
			.size_full()
			.px_3()
			.bg(theme.muted)
			.border_b_1()
			.border_color(theme.border)
			.text_color(theme.muted_foreground)
			.font_weight(FontWeight::SEMIBOLD)
			.child(date.strftime("%A, %-d %B %Y").to_string())
	}

	fn note(&self, id: u64, part: Part, cx: &Context<Self>) -> Div {
		let theme = cx.theme();
		let entry = self.commands.get(&id);
		let standing = entry.map_or(Standing::Unfinished, |entry| entry.standing());
		let text = self.open.get(&id).and_then(|parts| parts.get(&part));
		let color = match text.is_some_and(|text| text.failure.is_some()) {
			true => theme.danger,
			false => theme.muted_foreground,
		};
		h_flex().size_full().pl_1().text_color(color).children(text.map(|text| text.note(standing)))
	}

	/// what narrows the list down
	fn tools(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
		let shown = self.repository.as_deref().map(Self::name);
		let shown = SharedString::from(String::from(shown.unwrap_or(Self::EVERY_REPOSITORY)));
		let view = cx.weak_entity();
		let repositories = Button::new("repositories")
			.small()
			.child(
				h_flex()
					.max_w(px(180.))
					.gap_1()
					.child(div().truncate().child(shown))
					.child(Icon::new(IconName::ChevronDown).xsmall()),
			)
			.dropdown_menu(move |menu, _, cx| {
				let Some(activity) = view.upgrade() else {
					return menu;
				};
				let activity = activity.read(cx);
				let every = (SharedString::from(Self::EVERY_REPOSITORY), None);
				let folders = Self::choices(&activity.folders).into_iter();
				let folders = folders.map(|(name, folder)| (name, Some(folder)));
				let menu = menu.scrollable(true).max_h(px(400.));
				[every].into_iter().chain(folders).fold(menu, |menu, (name, folder)| {
					let view = view.clone();
					let item = PopupMenuItem::new(name).checked(folder == activity.repository);
					menu.item(item.on_click(move |_, _, cx| {
						// the window may be closed by the time the menu is clicked
						view
							.update(cx, |this, cx| {
								this.repository = folder.clone();
								this.look_for(cx);
							})
							.ok();
					}))
				})
			});
		h_flex()
			.flex_none()
			.h(px(44.))
			.px_3()
			.gap_3()
			.border_b_1()
			.border_color(cx.theme().border)
			.child(
				div()
					.flex_1()
					.min_w(px(120.))
					.child(Input::new(&self.words).small().prefix(Icon::new(IconName::Search).xsmall()).cleanable(true)),
			)
			.child(div().flex_none().child(repositories))
			.child(
				div().flex_none().child(
					Self::toggle_all_button(self.is_any_open()).on_click(cx.listener(|this, _, _, cx| this.toggle_all(cx))),
				),
			)
			.child(
				div().flex_none().child(
					Checkbox::new("hide-reads")
						.label("Hide commands that only read")
						.checked(self.hides_reads)
						.on_click(cx.listener(|this, now: &bool, _, cx| this.hide_reads(*now, cx))),
				),
			)
	}

	/// the button above a list whose lines open, which opens every line or closes all of them
	pub fn toggle_all_button(is_any_open: bool) -> Button {
		Button::new("toggle-all").debug_selector(|| String::from("toggle-all")).small().label(match is_any_open {
			true => "Collapse All",
			false => "Expand All",
		})
	}

	const EVERY_REPOSITORY: &'static str = "All Repositories";

	/// how much the log takes, or what went wrong with it
	fn foot(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
		let theme = cx.theme();
		let failure = self.trouble().map(|error| error.to_string().into());
		let (words, color) = match failure.or(self.notice.clone()) {
			Some(trouble) => (trouble, theme.danger),
			None => (self.state(cx), theme.muted_foreground),
		};
		h_flex()
			.flex_none()
			.h(px(40.))
			.px_3()
			.gap_3()
			.border_t_1()
			.border_color(theme.border)
			.child(div().flex_1().truncate().text_color(color).child(words))
			.child(
				Button::new("clear-old")
					.small()
					.label("Clear Old Entries\u{2026}")
					.on_click(cx.listener(|this, _, window, cx| this.ask_to_clear(window, cx))),
			)
	}

	/// what stands below the list while nothing is wrong
	fn state(&self, cx: &App) -> SharedString {
		match self.listing.is_similar {
			true => Query::new(&self.words.read(cx).value()).similar().into(),
			false => format!("The log takes up {}", Weight(self.listing.size)).into(),
		}
	}

	/// what stands in the place of a list without a row
	fn emptiness(&self, cx: &App) -> &'static str {
		let is_whole = self.words.read(cx).value().is_empty() && self.repository.is_none() && !self.hides_reads;
		match self.is_searched {
			false => "Loading the log\u{2026}",
			true if is_whole => "No commands yet",
			true => "No commands found",
		}
	}

	/// why the list is not complete
	fn trouble(&self) -> Option<LogError> {
		self.failure.or(self.listing.failure)
	}

	fn message(text: impl Into<SharedString>, color: Hsla) -> Div {
		div().size_full().flex().items_center().justify_center().p_4().text_color(color).child(text.into())
	}

	/// the list as it gives way to a pull at its ends
	/// it scrolls itself, in numbers that still tell one point from the next millions of lines down, and the bounce
	/// gets only what the list has no use for, which it hears of because the list is inside of it and so comes first
	fn bouncing(&self, content: AnyElement, cx: &Context<Self>) -> impl IntoElement + use<> {
		let scroll = &self.rows.scroll;
		let content = div()
			.size_full()
			.on_scroll(cx.listener(|this, event: &ScrollEvent, _, cx| {
				let distance = event.delta.pixel_delta(px(Self::LINE as f32)).y;
				this.rows.scroll_by(-f64::from(f32::from(distance)));
				cx.notify();
			}))
			.child(content);
		ScrollBounce::new("bounce", scroll, content)
			.scroll_wheel(false)
			// left to itself it would also pull a list that fits into the window, which no other list does
			.enabled(scroll.content_size().height > scroll.viewport_bounds().size.height)
	}

	fn list(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
		let theme = cx.theme();
		let content = match (&self.runner, self.trouble()) {
			(Err(error), _) => Self::message(error.to_string(), theme.danger).into_any_element(),
			(Ok(_), Some(error)) if self.rows.rows().is_empty() => {
				Self::message(error.to_string(), theme.danger).into_any_element()
			}
			(Ok(_), _) if self.rows.rows().is_empty() => {
				Self::message(self.emptiness(cx), theme.muted_foreground).into_any_element()
			}
			(Ok(_), _) => {
				let draw = cx.processor(|this: &mut Self, bounds, window, cx| this.draw(bounds, window, cx));
				canvas(draw, |_, drawn, window, cx| {
					for mut element in drawn {
						element.paint(window, cx);
					}
				})
				.size_full()
				.into_any_element()
			}
		};
		div()
			.id("activity-list")
			.key_context("Activity")
			.track_focus(&self.focus)
			.on_action(cx.listener(|this, _: &SelectNext, _, cx| this.select_neighbor(true, cx)))
			.on_action(cx.listener(|this, _: &SelectPrevious, _, cx| this.select_neighbor(false, cx)))
			.on_action(cx.listener(|this, _: &OpenCommand, _, cx| {
				if let Some(id) = this.selected {
					this.open_command(id, cx);
				}
			}))
			.on_action(cx.listener(|this, _: &CloseCommand, _, cx| {
				if let Some(id) = this.selected {
					this.close_command(id, cx);
				}
			}))
			.on_action(cx.listener(|this, _: &TurnPageDown, _, cx| {
				this.rows.turn_page(true);
				cx.notify();
			}))
			.on_action(cx.listener(|this, _: &TurnPageUp, _, cx| {
				this.rows.turn_page(false);
				cx.notify();
			}))
			.on_action(cx.listener(|this, _: &CopyPicked, _, cx| {
				this.copy_picked(cx);
				cx.notify();
			}))
			.on_action(cx.listener(|this, _: &PickAll, _, cx| this.pick_all(cx)))
			.relative()
			.flex_1()
			.min_h_0()
			.overflow_hidden()
			.child(self.bouncing(content, cx))
			.vertical_scrollbar(&self.rows.scroll)
			.context_menu({
				let this = cx.weak_entity();
				move |menu, _, cx| Self::menu(&this, menu, cx)
			})
	}
}

impl Render for ActivityWindow {
	fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
		v_flex()
			.key_context("ActivityWindow")
			.size_full()
			.bg(cx.theme().background)
			.text_color(cx.theme().foreground)
			.on_action(cx.listener(|this, _: &FindCommand, window, cx| {
				this.words.update(cx, |words, cx| {
					words.focus(window, cx);
					words.select_all(window, cx);
				});
			}))
			.on_action(|_: &CloseWindow, window, _| window.remove_window())
			.capture_any_mouse_down(cx.listener(|this, _, _, _| this.dragged = None))
			.child(self.tools(cx))
			.child(self.list(cx))
			.child(self.foot(cx))
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{ActivityWindow, Listing, Part, Row, Weight},
		crate::{
			command::{Age, Effect, Filter, Invocation, Standing},
			sandbox::Sandbox,
			settings::{Settings, SettingsFile},
			ui::{Gooey, activity_text::Lines, main_window::MainWindow},
		},
		gpui::{
			AppContext, ClipboardItem, Context, Entity, KeyDownEvent, KeyUpEvent, Keystroke, Modifiers, MouseButton, Pixels,
			Point, ScrollDelta, ScrollEvent, TestAppContext, TouchPhase, VisualTestContext, Window, point, px, size,
		},
		gpui_component::{Root, WindowExt},
		jiff::{ToSpan, ZonedDateTime, civil::Date},
		smol::{channel, future},
		std::{
			collections::BTreeSet,
			ffi::OsStr,
			fs::{self, Permissions},
			os::unix::{ffi::OsStrExt, fs::PermissionsExt},
			pin::pin,
			process::Command,
			sync::Arc,
			thread,
			time::{Duration, Instant},
		},
	};

	impl Gooey {
		pub fn sandboxed(sandbox: &Sandbox) -> Self {
			Self {
				runner: Ok(Arc::clone(sandbox.runner())),
				settings_file: SettingsFile::open(sandbox.root().join("settings.json")),
			}
		}
	}

	impl Sandbox {
		/// a day of the log with this many commands, each named by the day and its number
		fn log_day(&self, day: Date, count: u64) {
			let nothing = r#"{"offset":0,"length":0}"#;
			let lines = (0..count).map(|number| {
				format!(
					r#"{{"started":{{"id":{},"at":{number},"folder":"/old","command":"git {day} {number}","effect":"writes","removed":false,"arguments":{nothing},"input":{nothing}}}}}"#,
					day.day() as u64 * 1_000_000 + number
				)
			});
			let lines = lines.collect::<Vec<_>>().join("\n");
			fs::write(self.root().join(format!("log/{day}.index")), lines).expect("written");
		}

		fn writes(&self, options: &[&'static str]) {
			self.run(Invocation::git(Effect::Writes, self.root(), options));
		}
	}

	impl ActivityWindow {
		fn app() -> TestAppContext {
			let cx = TestAppContext::single();
			cx.update(|cx| {
				gpui_component::init(cx);
				cx.bind_keys(Gooey::keys());
			});
			cx
		}

		/// the window over the log of a sandbox, once it has read the first part of it
		fn shown(sandbox: &Sandbox, app: &mut TestAppContext) -> (Entity<Self>, VisualTestContext) {
			let gooey = Gooey::sandboxed(sandbox);
			let (root, cx) = app.add_window_view(|window, cx| {
				let view = cx.new(|cx| Self::new(gooey.runner, gooey.settings_file, window, cx));
				Root::new(view, window, cx)
			});
			let view = root.read_with(cx, |root, _| root.view().clone());
			let view = view.downcast::<Self>().expect("the window of the log");
			let mut cx = cx.clone();
			Self::until(&view, &mut cx, |this| this.reading.is_none());
			(view, cx)
		}

		/// lets the window work until something is so, as the disk is read outside of the clock of the test
		fn until(view: &Entity<Self>, cx: &mut VisualTestContext, is_so: impl Fn(&Self) -> bool) {
			let began = Instant::now();
			loop {
				cx.run_until_parked();
				cx.update(|window, _| window.refresh());
				cx.run_until_parked();
				if view.read_with(cx, |this, _| is_so(this)) {
					return;
				}
				assert!(began.elapsed() < Duration::from_secs(30), "it never was so");
				thread::sleep(Duration::from_millis(5));
				cx.executor().advance_clock(Self::PAUSE);
			}
		}

		/// two fingers on the trackpad that touch it, move or leave it
		fn fingers(view: &Entity<Self>, cx: &mut VisualTestContext, touch_phase: TouchPhase, height: f32) {
			cx.simulate_event(ScrollEvent {
				position: point(px(300.), px(300.)),
				delta: ScrollDelta::Pixels(point(px(0.), px(height))),
				touch_phase,
				..ScrollEvent::default()
			});
			Self::until(view, cx, |_| true);
		}

		/// lets a list that was pulled past its end come back, which it does by the clock of the mac and well within
		/// a second
		fn rest(view: &Entity<Self>, cx: &mut VisualTestContext) {
			for _ in 0..60 {
				thread::sleep(Duration::from_millis(20));
				Self::until(view, cx, |_| true);
			}
		}

		/// one flick of the fingers from their touch until the list is at rest again
		/// the list holds on to an end that it reached, so what a real hand does only afterwards is done afterwards
		fn flick(view: &Entity<Self>, cx: &mut VisualTestContext, height: f32) {
			Self::fingers(view, cx, TouchPhase::Started, 0.);
			Self::fingers(view, cx, TouchPhase::Moved, height);
			Self::fingers(view, cx, TouchPhase::Ended, 0.);
			Self::rest(view, cx);
		}

		fn listed(&self) -> Vec<&str> {
			let commands = self.listing.days.iter().flat_map(|day| &day.commands);
			commands.map(|entry| entry.command.as_str()).collect()
		}

		fn results(&self) -> Vec<Standing> {
			let commands = self.listing.days.iter().flat_map(|day| &day.commands);
			commands.map(|entry| entry.standing()).collect()
		}

		/// waits until a line with these words is drawn
		fn until_drawn(view: &Entity<Self>, cx: &mut VisualTestContext, line: &'static str) {
			let began = Instant::now();
			while cx.debug_bounds(line).is_none() {
				assert!(began.elapsed() < Duration::from_secs(30), "no {line}");
				Self::until(view, cx, |_| true);
				thread::sleep(Duration::from_millis(5));
			}
		}

		/// presses the left button here and lets it go there
		fn drag(cx: &mut VisualTestContext, from: Point<Pixels>, to: Point<Pixels>) {
			cx.simulate_mouse_down(from, MouseButton::Left, Modifiers::none());
			cx.simulate_mouse_move(to, MouseButton::Left, Modifiers::none());
			cx.simulate_mouse_up(to, MouseButton::Left, Modifiers::none());
		}

		fn clipboard(cx: &VisualTestContext) -> Option<String> {
			cx.read_from_clipboard().and_then(|item| item.text())
		}

		/// what a way to copy leaves on the clipboard
		fn copied(cx: &mut VisualTestContext, copy: &dyn Fn(&mut VisualTestContext)) -> String {
			cx.write_to_clipboard(ClipboardItem::new_string(String::from("before")));
			copy(cx);
			let began = Instant::now();
			while Self::clipboard(cx).as_deref() == Some("before") {
				assert!(began.elapsed() < Duration::from_secs(30), "nothing copied");
				cx.run_until_parked();
				thread::sleep(Duration::from_millis(5));
			}
			Self::clipboard(cx).expect("a text")
		}

		/// opens the menu of the only command, and presses keys in it
		fn choose(cx: &mut VisualTestContext, keys: &str) {
			let row = cx.update(|window, _| window.bounds().size.width / 2.);
			let place = point(row, px(44. + Self::DAY as f32 + Self::COMMAND as f32 / 2.));
			cx.simulate_mouse_down(place, MouseButton::Right, Modifiers::none());
			cx.simulate_mouse_up(place, MouseButton::Right, Modifiers::none());
			cx.run_until_parked();
			cx.simulate_keystrokes(keys);
		}

		/// clicks what has this name for the tests
		fn click(cx: &mut VisualTestContext, name: &'static str) {
			let bounds = cx.debug_bounds(name).unwrap_or_else(|| panic!("no {name}"));
			cx.simulate_click(bounds.center(), Modifiers::none());
			cx.run_until_parked();
		}
	}

	/// the edge of a list whose newest day is short and has a long one below it, and the two days
	fn with_two_days(sandbox: &Sandbox) -> [Date; 2] {
		let today = ZonedDateTime::now().date();
		let days = [today - 1.day(), today - 2.days()];
		for (day, count) in days.into_iter().zip([20, 100]) {
			sandbox.log_day(day, count);
		}
		days
	}

	#[test]
	fn draw_test_day_stays_at_the_edge_until_the_next_one_pushes_it_away() {
		let sandbox = Sandbox::with_program("true");
		let days = with_two_days(&sandbox).map(|day| &*format!("day {day}").leak());
		let mut app = ActivityWindow::app();
		let (view, mut cx) = ActivityWindow::shown(&sandbox, &mut app);
		cx.simulate_resize(size(px(1000.), px(600.)));
		cx.run_until_parked();
		let edge = cx.debug_bounds(days[0]).expect("the newest day").top();
		let mut where_at = |scrolled: f64| {
			view.update(&mut cx, |this, _| this.rows.scroll_to(0, scrolled));
			cx.update(|window, _| window.refresh());
			cx.run_until_parked();
			days.map(|day| {
				let place = cx.debug_bounds(day)?;
				Some(f32::from(place.top() - edge).round() as i32)
			})
		};
		let day = ActivityWindow::DAY + 20. * ActivityWindow::COMMAND;
		assert_eq!(where_at(0.)[0], Some(0));
		assert_eq!(where_at(1.)[0], Some(0));
		assert_eq!(where_at(300.), [Some(0), Some(day as i32 - 300)]);
		assert_eq!(where_at(day - 30.), [Some(0), Some(30)]);
		assert_eq!(where_at(day - 1.), [Some(-29), Some(1)]);
		assert_eq!(where_at(day), [None, Some(0)]);
		assert_eq!(where_at(day + 700.), [None, Some(0)]);
	}

	#[test]
	fn draw_test_day_at_the_edge_takes_the_click_and_hides_no_command_that_the_keyboard_selects() {
		let sandbox = Sandbox::with_program("true");
		let days = with_two_days(&sandbox);
		let day = &*format!("day {}", days[1]).leak();
		let mut app = ActivityWindow::app();
		let (view, mut cx) = ActivityWindow::shown(&sandbox, &mut app);
		cx.simulate_resize(size(px(1000.), px(600.)));
		let refresh = |cx: &mut VisualTestContext| {
			cx.update(|window, _| window.refresh());
			cx.run_until_parked();
		};
		// the row of the day stands behind the 20 commands of the newer one, and 11 of its own are above the edge
		view.update(&mut cx, |this, _| this.rows.scroll_to(33, 10.));
		refresh(&mut cx);
		let heading = cx.debug_bounds(day).expect("the day");
		for button in [MouseButton::Left, MouseButton::Right] {
			cx.simulate_mouse_down(heading.center(), button, Modifiers::none());
			cx.simulate_mouse_up(heading.center(), button, Modifiers::none());
			cx.run_until_parked();
		}
		view.read_with(&cx, |this, _| {
			assert_eq!((this.selected, this.pointed), (None, None));
			assert!(this.open.is_empty());
		});
		// commands are listed from the newest one, which has the highest number
		let command = |number: u64| &*format!("command git {} {number}", days[1]).leak();
		ActivityWindow::click(&mut cx, command(80));
		cx.simulate_keystrokes("left");
		for number in (81..95).rev().map(|number| 175 - number) {
			cx.simulate_keystrokes("up");
			refresh(&mut cx);
			let row = cx.debug_bounds(command(number)).expect("in sight");
			let heading = cx.debug_bounds(day).expect("the day");
			assert!(row.top() >= heading.bottom(), "{number}: {row:?} {heading:?}");
		}
	}

	#[test]
	fn draw_test_day_stays_over_an_opened_command_that_is_taller_than_the_window() {
		let sandbox = Sandbox::with_program("seq 1 400");
		sandbox.writes(&["log"]);
		let day = sandbox.entries()[0].day;
		let day = &*format!("day {day}").leak();
		let mut app = ActivityWindow::app();
		let (view, mut cx) = ActivityWindow::shown(&sandbox, &mut app);
		cx.simulate_resize(size(px(1000.), px(600.)));
		cx.run_until_parked();
		let heading = cx.debug_bounds(day).expect("the day");
		ActivityWindow::click(&mut cx, "command git log");
		ActivityWindow::until_drawn(&view, &mut cx, "line 3");
		view.update(&mut cx, |this, _| this.rows.scroll_by(4000.));
		ActivityWindow::until_drawn(&view, &mut cx, "line 230");
		assert_eq!(cx.debug_bounds(day), Some(heading));
		// a line that is under the heading is not picked through it
		cx.simulate_click(heading.center(), Modifiers::none());
		view.read_with(&cx, |this, _| assert!(this.picked.is_none()));
		// pulled down at the top, the heading comes along with everything below it
		view.update(&mut cx, |this, _| this.rows.scroll_to(0, 0.));
		ActivityWindow::fingers(&view, &mut cx, TouchPhase::Started, 0.);
		ActivityWindow::fingers(&view, &mut cx, TouchPhase::Moved, 200.);
		let pulled = cx.debug_bounds(day).expect("the day");
		let row = cx.debug_bounds("command git log").expect("the command");
		assert!(pulled.top() > heading.top(), "{pulled:?}");
		assert_eq!(row.top() - pulled.bottom(), px(0.));
	}

	#[test]
	fn close_command_test_command_closed_from_inside_of_its_output_is_not_left_under_the_day() {
		let sandbox = Sandbox::with_program("seq 1 400");
		for name in ["log", "show"] {
			sandbox.writes(&[name]);
		}
		let day = &*format!("day {}", sandbox.entries()[0].day).leak();
		let mut app = ActivityWindow::app();
		let (view, mut cx) = ActivityWindow::shown(&sandbox, &mut app);
		cx.simulate_resize(size(px(1000.), px(600.)));
		cx.run_until_parked();
		// the lower one is open as well, so that the list still scrolls once the upper one is closed
		for command in ["command git log", "command git show"] {
			ActivityWindow::click(&mut cx, command);
			ActivityWindow::until_drawn(&view, &mut cx, "line 3");
		}
		view.update(&mut cx, |this, _| this.rows.scroll_by(4000.));
		ActivityWindow::until_drawn(&view, &mut cx, "line 230");
		assert_eq!(cx.debug_bounds("command git show"), None);
		cx.simulate_keystrokes("left");
		ActivityWindow::until(&view, &mut cx, |this| this.open.len() == 1);
		let row = cx.debug_bounds("command git show").expect("the selected command");
		let heading = cx.debug_bounds(day).expect("the day");
		assert!(row.top() >= heading.bottom(), "{row:?} {heading:?}");
	}

	#[test]
	fn clear_with_test_open_output_shows_no_password_of_another_command_while_the_list_is_read_again() {
		let sandbox = Sandbox::with_program("cat");
		let run = |input: String| {
			let show = Invocation::git(Effect::Writes, sandbox.root(), &["show"]);
			sandbox.run(show.input(input.into_bytes()));
		};
		run("gone\n".repeat(200));
		run("a line of the open command\n".repeat(400));
		run("https://me:HUNTER2@host.example/r.git\n".repeat(200));
		let entry = sandbox.entries()[1].clone();
		let mut app = ActivityWindow::app();
		let (view, mut cx) = ActivityWindow::shown(&sandbox, &mut app);
		cx.simulate_resize(size(px(1000.), px(600.)));
		view.update(&mut cx, |this, cx| this.open_command(entry.id, cx));
		ActivityWindow::until_drawn(&view, &mut cx, "line a line of the open command");
		let shown = |cx: &mut VisualTestContext| {
			cx.update(|window, _| window.refresh());
			view.read_with(cx, |this, _| {
				let texts = this.open.values().flat_map(|parts| parts.values());
				let read = texts.flat_map(|text| text.lines.values());
				let read = read.filter_map(|lines| match lines {
					Lines::Read(lines) => Some(lines.iter().map(|line| String::from(&*line.shown))),
					Lines::Reading { .. } => None,
				});
				read.flatten().collect::<Vec<_>>()
			})
		};
		view.update(&mut cx, |this, cx| {
			this.clear_with(move |log| log.clear_until(entry.day, entry.id), cx);
		});
		while sandbox.entries().len() == 3 {
			assert!(cx.executor().tick(), "nothing was cleared");
		}
		view.update(&mut cx, |this, _| this.rows.scroll_by(f64::MAX));
		for step in 0..1000 {
			let shown = shown(&mut cx);
			let secret = shown.iter().find(|line| line.contains("HUNTER2"));
			assert_eq!(secret, None, "after {step} steps");
			if !cx.executor().tick() {
				break;
			}
		}
	}

	#[test]
	fn clear_with_test_open_output_that_stays_at_its_place_can_still_be_read_to_its_end() {
		let sandbox = Sandbox::with_program("seq 1 2000");
		sandbox.writes(&["show"]);
		let entry = sandbox.entries()[0].clone();
		let mut app = ActivityWindow::app();
		let (view, mut cx) = ActivityWindow::shown(&sandbox, &mut app);
		cx.simulate_resize(size(px(1000.), px(600.)));
		view.update(&mut cx, |this, cx| this.open_command(entry.id, cx));
		ActivityWindow::until_drawn(&view, &mut cx, "line 3");
		// nothing is older, and the day gets a new file all the same
		view.update(&mut cx, |this, cx| {
			this.clear_with(move |log| log.clear_until(entry.day, entry.id), cx);
			this.rows.scroll_by(f64::MAX);
		});
		ActivityWindow::until(&view, &mut cx, |this| {
			this.rows.scroll_by(f64::MAX);
			let mut texts = this.open.values().flat_map(|parts| parts.values());
			this.reading.is_none() && texts.all(|text| text.failure.is_none())
		});
		ActivityWindow::until_drawn(&view, &mut cx, "line 2000");
	}

	#[test]
	fn read_test_older_days_are_read_only_once_they_are_wanted() {
		let sandbox = Sandbox::with_program("true");
		let today = ZonedDateTime::now().date();
		for before in 0..4 {
			sandbox.log_day(today - before.days(), 10);
		}
		let log = sandbox.runner().log();
		let every = Filter::new("", None, false);
		let read = |known: &[_], wanted| {
			let (sender, _found) = channel::unbounded();
			let listing = Listing::read(log, &every, known, wanted, today, &sender);
			smol::block_on(listing).expect("readable")
		};
		let first = read(&[], 11);
		assert_eq!((first.days.len(), first.goes_on), (2, true));
		let more = read(&first.days, 31);
		assert_eq!((more.days.len(), more.goes_on), (4, false));
		// today can still change, and a day that is over is not read again
		assert!(!Arc::ptr_eq(&more.days[0], &first.days[0]));
		assert!(Arc::ptr_eq(&more.days[1], &first.days[1]));
		assert_eq!(first.size, log.size().expect("a size"));
		// a day that was cleared since does not come back out of what is known
		log.clear(today).expect("cleared");
		assert_eq!(read(&more.days, 31).days.len(), 1);
	}

	#[test]
	fn read_test_day_is_handed_over_before_the_next_one_is_read() {
		let sandbox = Sandbox::with_program("true");
		let today = ZonedDateTime::now().date();
		for before in 0..3 {
			sandbox.log_day(today - before.days(), 2);
		}
		let every = Filter::new("", None, false);
		let (sender, found) = channel::unbounded();
		let mut reading = pin!(Listing::read(sandbox.runner().log(), &every, &[], 100, today, &sender));
		let mut dates = Vec::new();
		let listing = loop {
			let listing = smol::block_on(future::poll_once(reading.as_mut()));
			dates.push(found.try_recv().ok().map(|day| day.date));
			if let Some(listing) = listing {
				break listing.expect("readable");
			}
		};
		// the first look only finds the names of the days
		let days = [None, Some(0), Some(1), Some(2)];
		assert_eq!(dates, days.map(|before| before.map(|before: i32| today - before.days())));
		assert_eq!(listing.days.len(), 3);
	}

	#[test]
	fn read_test_command_is_not_missed_when_the_date_goes_on_or_back_between_two_looks() {
		let today = ZonedDateTime::now().date();
		// at midnight, and on a flight to the west
		for (first, then) in [(today, today + 1.day()), (today + 1.day(), today)] {
			let sandbox = Sandbox::with_program("true");
			let log = sandbox.runner().log();
			sandbox.writes(&["fetch"]);
			let every = Filter::new("", None, false);
			let read = |known: &[_], today| {
				let (sender, _found) = channel::unbounded();
				let listing = Listing::read(log, &every, known, 100, today, &sender);
				smol::block_on(listing).expect("readable")
			};
			let before = read(&[], first);
			sandbox.writes(&["push"]);
			let after = read(&before.days, then);
			assert_eq!(after.count(), 2, "{first} {then}");
		}
	}

	#[test]
	fn found_test_newest_matches_are_listed_while_older_days_are_still_read() {
		let sandbox = Sandbox::with_program("true");
		let today = ZonedDateTime::now().date();
		for before in 0..60 {
			sandbox.log_day(today - before.days(), 2);
		}
		let mut app = ActivityWindow::app();
		let (view, mut cx) = ActivityWindow::shown(&sandbox, &mut app);
		let whole = view.read_with(&cx, |this, _| this.listed().join("\n"));
		view.update(&mut cx, |this, cx| this.look_for(cx));
		while view.read_with(&cx, |this, _| this.listed().is_empty()) {
			assert!(cx.executor().tick(), "nothing was listed");
		}
		view.read_with(&cx, |this, _| {
			assert!(this.reading.is_some());
			assert!(whole.starts_with(&this.listed().join("\n")));
		});
		ActivityWindow::until(&view, &mut cx, |this| this.reading.is_none());
		// a day that is read again takes its own place among the others
		view.update(&mut cx, |this, cx| this.read(cx));
		while view.read_with(&cx, |this, _| this.reading.is_some()) {
			assert!(cx.executor().tick(), "never read");
			view.read_with(&cx, |this, _| assert_eq!(this.listed().join("\n"), whole));
		}
	}

	#[test]
	fn read_test_command_that_runs_past_midnight_gets_its_end() {
		let sandbox = Sandbox::with_program("true");
		let log = sandbox.runner().log();
		let push = Invocation::git(Effect::Writes, sandbox.root(), &["push"]);
		let started = log.started(&push).expect("written");
		// as if the day of the command were over
		let today = ZonedDateTime::now().date() + 1.day();
		sandbox.log_day(today, 1);
		let every = Filter::new("", None, false);
		let read = |known: &[_]| {
			let (sender, _found) = channel::unbounded();
			let listing = Listing::read(log, &every, known, 100, today, &sender);
			smol::block_on(listing).expect("readable")
		};
		let before = read(&[]);
		assert_eq!(before.days[1].commands[0].standing(), Standing::Running);
		log.finished(started, Some(3), b"", b"").expect("written");
		let after = read(&before.days);
		assert_eq!(after.days[1].commands[0].standing(), Standing::Exited(3));
	}

	#[test]
	fn changed_test_window_follows_the_commands_while_they_run() {
		let sandbox = Sandbox::with_program("exit 7");
		sandbox.writes(&["first"]);
		let mut app = ActivityWindow::app();
		let (view, mut cx) = ActivityWindow::shown(&sandbox, &mut app);
		let log = sandbox.runner().log();
		let push = Invocation::git(Effect::Writes, sandbox.root(), &["push"]);
		let started = log.started(&push).expect("written");
		ActivityWindow::until(&view, &mut cx, |this| this.commands.len() == 2);
		view.read_with(&cx, |this, _| {
			assert_eq!(this.listed(), ["git push", "git first"]);
			assert_eq!(this.results(), [Standing::Running, Standing::Exited(7)]);
		});
		// a command that is open when it ends says how it ended, without a click
		cx.simulate_keystrokes("down right");
		log.finished(started, Some(1), b"rejected\n", b"").expect("written");
		ActivityWindow::until(&view, &mut cx, |this| this.results()[0] == Standing::Exited(1));
		let id = view.read_with(&cx, |this, _| this.selected.expect("a command"));
		ActivityWindow::until(&view, &mut cx, |this| this.open[&id].values().all(|text| text.failure.is_none()));
		ActivityWindow::until_drawn(&view, &mut cx, "line rejected");
	}

	#[test]
	fn changed_test_days_that_are_cleared_behind_the_window_leave_its_list() {
		// as the preferences clear, and as the first command of a day does while the log is kept for only so long
		for with_a_command in [false, true] {
			let sandbox = Sandbox::with_program("true");
			let today = ZonedDateTime::now().date();
			sandbox.log_day(today, 3);
			sandbox.log_day(today - 40.days(), 5);
			let mut app = ActivityWindow::app();
			let (view, mut cx) = ActivityWindow::shown(&sandbox, &mut app);
			view.read_with(&cx, |this, _| assert_eq!(this.commands.len(), 8));
			let log = sandbox.runner().log();
			let left = match with_a_command {
				true => {
					log.keep_for(|| Some(Age::Month));
					sandbox.writes(&["fetch"]);
					4
				}
				false => {
					log.clear(today - 30.days()).expect("cleared");
					3
				}
			};
			ActivityWindow::until(&view, &mut cx, |this| this.commands.len() == left);
			view.read_with(&cx, |this, _| assert_eq!(this.listing.days.len(), 1));
		}
	}

	#[test]
	fn arrange_test_new_commands_wait_above_while_one_is_open_and_show_once_it_is_closed() {
		let sandbox = Sandbox::with_program("echo out");
		for number in 0..40 {
			let folder = sandbox.root().join(number.to_string());
			fs::create_dir(&folder).expect("a folder");
			sandbox.run(Invocation::git(Effect::Writes, &folder, &["show"]));
		}
		let mut app = ActivityWindow::app();
		let (view, mut cx) = ActivityWindow::shown(&sandbox, &mut app);
		cx.simulate_keystrokes("down right");
		ActivityWindow::until_drawn(&view, &mut cx, "line out");
		let line = |cx: &mut VisualTestContext| cx.debug_bounds("line out").expect("a line");
		let before = line(&mut cx);
		for count in 41..44 {
			sandbox.writes(&["push"]);
			ActivityWindow::until(&view, &mut cx, |this| {
				this.commands.len() == count && this.reading.is_none() && this.results()[0] == Standing::Exited(0)
			});
			assert_eq!(line(&mut cx), before);
		}
		// they wait above with the heading of the day
		view.read_with(&cx, |this, _| assert_eq!(this.rows.offset(0), -3. * ActivityWindow::COMMAND));
		// another search begins at its newest command, whatever is open
		sandbox.run(Invocation::git(Effect::Reads, sandbox.root(), &["status"]));
		view.update(&mut cx, |this, cx| this.hide_reads(false, cx));
		ActivityWindow::until(&view, &mut cx, |this| this.reading.is_none());
		view.read_with(&cx, |this, _| assert_eq!((this.listed()[0], this.rows.offset(0)), ("git status", 0.)));
		sandbox.writes(&["push"]);
		ActivityWindow::until(&view, &mut cx, |this| this.commands.len() == 45 && this.reading.is_none());
		view.read_with(&cx, |this, _| assert_eq!(this.rows.offset(0), -ActivityWindow::COMMAND));
		cx.simulate_keystrokes("left");
		view.read_with(&cx, |this, _| assert_eq!(this.rows.offset(0), 0.));
	}

	#[test]
	fn draw_test_older_days_come_in_as_the_list_is_scrolled() {
		let sandbox = Sandbox::with_program("true");
		let today = ZonedDateTime::now().date();
		for before in 0..5 {
			sandbox.log_day(today - before.days(), 600);
		}
		let mut app = ActivityWindow::app();
		let (view, mut cx) = ActivityWindow::shown(&sandbox, &mut app);
		view.read_with(&cx, |this, _| assert_eq!(this.commands.len(), 600));
		for days in 2..=5 {
			// near the end of what is there, and the next day is there before the end comes into sight
			ActivityWindow::flick(&view, &mut cx, -600. * 28.);
			ActivityWindow::until(&view, &mut cx, |this| this.commands.len() == days * 600);
		}
		view.read_with(&cx, |this, _| assert!(!this.listing.goes_on));
	}

	#[test]
	fn bouncing_test_end_of_a_long_list_gives_way_to_a_pull_and_a_list_that_fits_stays() {
		let today = ZonedDateTime::now().date();
		for (commands, gives_way) in [(100, true), (2, false)] {
			let sandbox = Sandbox::with_program("true");
			sandbox.log_day(today, commands);
			let mut app = ActivityWindow::app();
			let (view, mut cx) = ActivityWindow::shown(&sandbox, &mut app);
			// the oldest command is the last row of the list
			let last = String::leak(format!("command git {today} 0"));
			let place = |cx: &mut VisualTestContext| cx.debug_bounds(last).expect("a row").top();
			ActivityWindow::flick(&view, &mut cx, -100_000.);
			let end = place(&mut cx);
			ActivityWindow::fingers(&view, &mut cx, TouchPhase::Started, 0.);
			for _ in 0..5 {
				ActivityWindow::fingers(&view, &mut cx, TouchPhase::Moved, -80.);
			}
			let pulled = place(&mut cx);
			assert_eq!(pulled < end - px(5.), gives_way, "{pulled:?} from {end:?}");
			ActivityWindow::fingers(&view, &mut cx, TouchPhase::Ended, 0.);
			ActivityWindow::rest(&view, &mut cx);
			assert_eq!(place(&mut cx), end, "{commands} commands");
		}
	}

	#[test]
	fn hide_reads_test_on_at_first_and_remembered_with_and_without_a_main_window() {
		for has_main_window in [false, true] {
			let sandbox = Sandbox::with_program("true");
			sandbox.run(Invocation::git(Effect::Reads, sandbox.root(), &["status"]));
			sandbox.writes(&["commit"]);
			let mut app = ActivityWindow::app();
			let main = has_main_window.then(|| {
				let gooey = Gooey::sandboxed(&sandbox);
				let cx = app.add_empty_window();
				cx.update(|window, cx| cx.new(|cx| MainWindow::new(gooey.runner, gooey.settings_file, None, window, cx)))
			});
			let (view, mut cx) = ActivityWindow::shown(&sandbox, &mut app);
			view.read_with(&cx, |this, _| assert_eq!(this.listed(), ["git commit"]));
			view.update(&mut cx, |this, cx| this.hide_reads(false, cx));
			ActivityWindow::until(&view, &mut cx, |this| this.reading.is_none());
			// a main window asks its git for the version, which only reads as well
			view.read_with(&cx, |this, _| {
				let (asked, mine) = this.listed().into_iter().partition::<Vec<_>, _>(|command| command.ends_with(" --version"));
				assert_eq!(mine, ["git commit", "git status"]);
				assert!(has_main_window || asked.is_empty(), "{asked:?}");
			});
			drop(main);
			let kept = Settings::load(&sandbox.root().join("settings.json")).expect("settings");
			assert!(!kept.ticks.hides_reads, "main window: {has_main_window}");
		}
	}

	#[test]
	fn look_for_test_words_and_a_repository_narrow_the_list_and_an_empty_one_says_so() {
		let sandbox = Sandbox::with_program("true");
		let other = sandbox.root().join("other");
		fs::create_dir(&other).expect("a folder");
		sandbox.writes(&["commit"]);
		sandbox.run(Invocation::git(Effect::Writes, &other, &["push"]));
		let mut app = ActivityWindow::app();
		let (view, mut cx) = ActivityWindow::shown(&sandbox, &mut app);
		let search = |cx: &mut VisualTestContext, words: &'static str| {
			cx.simulate_keystrokes("cmd-f");
			cx.simulate_input(words);
			ActivityWindow::until(&view, cx, |this| this.reading.is_none());
			view.read_with(cx, |this, _| this.listed().join(", "))
		};
		assert_eq!(search(&mut cx, "PUSH"), "git push");
		assert_eq!(search(&mut cx, "commit"), "git commit");
		assert_eq!(search(&mut cx, "rebase"), "");
		view.read_with(&cx, |this, cx| assert_eq!(this.emptiness(cx), "No commands found"));
		view.update_in(&mut cx, |this, window, cx| {
			this.words.update(cx, |words, cx| words.set_value("", window, cx));
			this.repository = Some(String::from(other.to_string_lossy()));
			this.look_for(cx);
		});
		ActivityWindow::until(&view, &mut cx, |this| this.reading.is_none());
		view.read_with(&cx, |this, _| assert_eq!(this.listed(), ["git push"]));
	}

	#[test]
	fn nearest_test_similar_commands_stay_up_to_date_and_make_room_for_one_that_has_the_words() {
		let sandbox = Sandbox::with_program("true");
		let today = ZonedDateTime::now().date();
		for before in 1..4 {
			sandbox.log_day(today - before.days(), 2);
		}
		sandbox.writes(&["fetch"]);
		let mut app = ActivityWindow::app();
		let (view, mut cx) = ActivityWindow::shown(&sandbox, &mut app);
		let all = view.read_with(&cx, |this, _| this.listed().len());
		let listed = |cx: &mut VisualTestContext| {
			ActivityWindow::until(&view, cx, |this| this.reading.is_none());
			view.read_with(cx, |this, cx| (this.listed().join(", "), String::from(&*this.state(cx))))
		};
		cx.simulate_keystrokes("cmd-f");
		cx.simulate_input("fecth");
		let near = "Nothing for \u{201c}fecth\u{201d}, showing similar";
		assert_eq!(listed(&mut cx), (String::from("git fetch"), String::from(near)));
		// another one that is similar comes in like any other
		sandbox.writes(&["fetch", "--all"]);
		ActivityWindow::until(&view, &mut cx, |this| this.commands.len() == 2);
		assert_eq!(listed(&mut cx).0, "git fetch --all, git fetch");
		sandbox.writes(&["log", "--grep=fecth"]);
		ActivityWindow::until(&view, &mut cx, |this| this.commands.len() == 1);
		let (commands, state) = listed(&mut cx);
		assert_eq!(commands, "git log --grep=fecth");
		assert!(state.starts_with("The log takes up"), "{state}");
		// the days before are there again without the words
		view.update_in(&mut cx, |this, window, cx| {
			this.words.update(cx, |words, cx| words.set_value("", window, cx));
			this.look_for(cx);
		});
		listed(&mut cx);
		view.read_with(&cx, |this, _| assert_eq!(this.listed().len(), all + 2));
	}

	#[test]
	fn choices_test_folders_with_one_name_are_told_apart_by_their_paths() {
		let folders = ["/work/site", "/home/site", "/work/Gooey", "/"];
		let choices = ActivityWindow::choices(&folders.map(String::from).into());
		let choices = choices.iter().map(|(name, folder)| (name.as_ref(), folder.as_str()));
		assert_eq!(
			choices.collect::<Vec<_>>(),
			[("/", "/"), ("/home/site", "/home/site"), ("/work/site", "/work/site"), ("Gooey", "/work/Gooey"),]
		);
	}

	#[test]
	fn copy_test_label_copies_everything_and_the_mouse_picks_whole_lines() {
		let sandbox = Sandbox::with_program("printf 'one\\ntwo\\nthree\\nfour\\n'; echo oh >&2");
		sandbox.writes(&["show"]);
		let mut app = ActivityWindow::app();
		let (view, mut cx) = ActivityWindow::shown(&sandbox, &mut app);
		cx.simulate_keystrokes("down cmd-c");
		ActivityWindow::until(&view, &mut cx, |this| this.copied.is_some());
		assert_eq!(ActivityWindow::clipboard(&cx).as_deref(), Some("git show"));
		cx.simulate_keystrokes("right");
		ActivityWindow::until_drawn(&view, &mut cx, "line four");
		let label = ActivityWindow::copied(&mut cx, &|cx| ActivityWindow::click(cx, "copy Output"));
		assert_eq!(label, "one\ntwo\nthree\nfour\n");
		let errors = ActivityWindow::copied(&mut cx, &|cx| ActivityWindow::click(cx, "copy Errors"));
		assert_eq!(errors, "oh\n");
		let line = ActivityWindow::copied(&mut cx, &|cx| {
			ActivityWindow::click(cx, "line two");
			cx.simulate_keystrokes("cmd-c");
		});
		assert_eq!(line, "two");
		// upward from there with shift
		let lines = ActivityWindow::copied(&mut cx, &|cx| {
			let first = cx.debug_bounds("line one").expect("a line").center();
			cx.simulate_click(first, Modifiers::shift());
			cx.simulate_keystrokes("cmd-c");
		});
		assert_eq!(lines, "one\ntwo");
		let dragged = ActivityWindow::copied(&mut cx, &|cx| {
			let [from, to] = ["line two", "line four"].map(|line| cx.debug_bounds(line).expect("a line").center());
			ActivityWindow::drag(cx, from, to);
			cx.simulate_keystrokes("cmd-c");
		});
		assert_eq!(dragged, "two\nthree\nfour");
		let all = ActivityWindow::copied(&mut cx, &|cx| cx.simulate_keystrokes("cmd-a cmd-c"));
		assert_eq!(all, "one\ntwo\nthree\nfour");
	}

	#[test]
	fn copy_test_every_way_to_copy_a_command_gives_a_shell_the_words_that_ran() {
		// the runner gives every git some settings of its own, which are no part of the command
		let prints = r#"number=0
		while [ "$number" -lt "$GIT_CONFIG_COUNT" ]; do
			eval "name=\$GIT_CONFIG_KEY_$number value=\$GIT_CONFIG_VALUE_$number"
			[ "$name" = some.name ] && printf '%s\0' "$value"
			number=$((number + 1))
		done
		printf '%s\0' "$@" "$PWD""#;
		let sandbox = Sandbox::with_program(prints);
		let folder = sandbox.root().join("it's a -folder");
		fs::create_dir(&folder).expect("a new folder");
		let programs = sandbox.programs(None);
		let git = programs.join("git");
		fs::write(&git, format!("#!/bin/sh\n{prints}\n")).expect("written");
		Sandbox::make_executable(&git);
		let message = "it's \"quoted\" \u{fc}\n\n\t$HOME `id` !! \\ *; exit 1 # \u{1b}[31m";
		let commit = Invocation::git(Effect::Writes, &folder, &["commit"])
			.option("-m", message)
			.setting("some.name", "a b; it's $HOME\n")
			.paths([&b"-dash"[..], b" spaces ", b"caf\xE9 \xFF'", b"=ls", b"", b"~"].map(OsStr::from_bytes));
		let ran = sandbox.run(commit).output;
		assert!(ran.starts_with(b"a b; it's $HOME\n\0commit\0-m\0it's"));
		let mut app = ActivityWindow::app();
		let (view, mut cx) = ActivityWindow::shown(&sandbox, &mut app);
		for way in ["key", "menu", "folder"] {
			let copy = |cx: &mut VisualTestContext| match way {
				"key" => cx.simulate_keystrokes("down cmd-c"),
				"menu" => ActivityWindow::choose(cx, "down enter"),
				_ => ActivityWindow::choose(cx, "down down enter"),
			};
			let text = ActivityWindow::copied(&mut cx, &copy);
			// in one piece, and nothing in it that acts on the terminal by itself
			assert!(!text.contains(char::is_control), "{way}: {text}");
			let from = if way == "folder" { sandbox.root() } else { &folder };
			for shell in ["/bin/sh", "/bin/zsh"] {
				let printed = Command::new(shell)
					.args(["-c", &text])
					.env_clear()
					.env("PATH", &programs)
					.env("HOME", sandbox.root())
					.current_dir(from)
					.output()
					.expect("a shell");
				assert_eq!(String::from_utf8_lossy(&printed.stdout), String::from_utf8_lossy(&ran), "{way} in {shell}: {text}");
				assert_eq!(printed.stdout, ran, "{way} in {shell}: {text}");
			}
		}
		view.read_with(&cx, |this, _| assert_eq!(this.notice, None));
	}

	#[test]
	fn copy_test_place_of_a_removed_secret_is_one_harmless_word() {
		let prints = "printf '%s\\0' \"$@\"";
		let sandbox = Sandbox::with_program(prints);
		let programs = sandbox.programs(None);
		let git = programs.join("git");
		fs::write(&git, format!("#!/bin/sh\n{prints}\n")).expect("written");
		Sandbox::make_executable(&git);
		let address = "https://me:HUNTER2@example.com/x y.git";
		let fetch = Invocation::git(Effect::Writes, sandbox.root(), &["fetch"]);
		sandbox.run(fetch.operand(address).expect("an address"));
		let mut app = ActivityWindow::app();
		let (_, mut cx) = ActivityWindow::shown(&sandbox, &mut app);
		let text = ActivityWindow::copied(&mut cx, &|cx| cx.simulate_keystrokes("down cmd-c"));
		assert!(!text.contains("HUNTER2"), "{text}");
		// a file with the name of the mark as a pattern would match must change nothing
		fs::write(sandbox.root().join("r"), "").expect("written");
		for shell in ["/bin/sh", "/bin/zsh"] {
			let printed = Command::new(shell)
				.args(["-c", &text])
				.env_clear()
				.env("PATH", &programs)
				.current_dir(sandbox.root())
				.output()
				.expect("a shell");
			let words = String::from_utf8_lossy(&printed.stdout).into_owned();
			let words = words.split_terminator('\0').collect::<Vec<_>>();
			let mark = "https://me:[removed]@example.com/x y.git";
			assert_eq!(words, ["fetch", "--end-of-options", mark], "{shell}: {text}");
		}
	}

	#[test]
	fn menu_test_right_click_selects_and_lines_that_are_picked_stay_picked() {
		let sandbox = Sandbox::with_program("printf 'one\\ntwo\\nthree\\n'");
		sandbox.writes(&["first"]);
		sandbox.writes(&["second"]);
		let mut app = ActivityWindow::app();
		let (view, mut cx) = ActivityWindow::shown(&sandbox, &mut app);
		let right = |cx: &mut VisualTestContext, name: &'static str| {
			let bounds = cx.debug_bounds(name).unwrap_or_else(|| panic!("no {name}"));
			cx.simulate_mouse_down(bounds.center(), MouseButton::Right, Modifiers::none());
			cx.simulate_mouse_up(bounds.center(), MouseButton::Right, Modifiers::none());
			cx.run_until_parked();
		};
		right(&mut cx, "command git first");
		let selected = |cx: &VisualTestContext| {
			view.read_with(cx, |this, _| {
				let entry = &this.commands[&this.selected.expect("a command")];
				entry.command.clone()
			})
		};
		assert_eq!(selected(&cx), "git first");
		cx.simulate_keystrokes("escape");
		ActivityWindow::click(&mut cx, "command git second");
		ActivityWindow::until_drawn(&view, &mut cx, "line three");
		let [from, to] = ["line one", "line two"].map(|line| cx.debug_bounds(line).expect("a line").center());
		ActivityWindow::drag(&mut cx, from, to);
		right(&mut cx, "line two");
		let lines = ActivityWindow::copied(&mut cx, &|cx| {
			cx.simulate_keystrokes("down down down enter");
		});
		assert_eq!(lines, "one\ntwo");
		// one beside them is about itself, and the command is still the first thing to copy
		right(&mut cx, "line three");
		let command = ActivityWindow::copied(&mut cx, &|cx| cx.simulate_keystrokes("down enter"));
		assert_eq!(command, "git second");
		let line = ActivityWindow::copied(&mut cx, &|cx| cx.simulate_keystrokes("cmd-c"));
		assert_eq!(line, "three");
	}

	#[test]
	fn menu_test_sign_of_a_hidden_secret_has_no_hint_over_the_open_menu() {
		let sandbox = Sandbox::with_program("true");
		let fetch = Invocation::git(Effect::Writes, sandbox.root(), &["fetch"]);
		let address = "https://me:HUNTER2@example.com/x.git";
		sandbox.run(fetch.operand(address).expect("an address"));
		let mut app = ActivityWindow::app();
		let (_, mut cx) = ActivityWindow::shown(&sandbox, &mut app);
		let hint = "hint A password or token is hidden here. The log still has it";
		let sign = cx.debug_bounds("removed").expect("a sign").center();
		let rest = |cx: &mut VisualTestContext, place: Point<Pixels>| {
			cx.simulate_mouse_move(place, None, Modifiers::none());
			cx.executor().advance_clock(Duration::from_secs(2));
			cx.run_until_parked();
		};
		rest(&mut cx, sign);
		assert!(cx.debug_bounds(hint).is_some());
		cx.simulate_mouse_down(sign, MouseButton::Right, Modifiers::none());
		cx.simulate_mouse_up(sign, MouseButton::Right, Modifiers::none());
		rest(&mut cx, sign - point(px(2.), px(0.)));
		assert!(cx.debug_bounds("menu").is_some());
		assert_eq!(cx.debug_bounds(hint), None);
	}

	#[test]
	fn fill_test_secret_of_an_opened_command_is_nowhere_to_be_seen_copied_or_searched() {
		// the token starts in one line of the window and ends in the next, in the last bytes of a piece
		let sandbox = Sandbox::with_program(
			"printf 'first line\\nhttps://me:HUNTER2@host.example/r.git done\\n'; printf 'x%.0s' $(seq 1 100); echo ' ghp_16C7e42F292c6912E7710c838347Ae178B4a'; echo last line; echo password=HUNTER3 >&2",
		);
		let folder = sandbox.root().join("token=HUNTER4");
		fs::create_dir(&folder).expect("a folder");
		let fetch = Invocation::git(Effect::Writes, &folder, &["fetch"]);
		let fetch = fetch.input(b"password=HUNTER5\n".to_vec());
		sandbox.run(fetch.secret("HUNTER6"));
		for secret in ["HUNTER2", "HUNTER3", "HUNTER4", "HUNTER5", "HUNTER6", "ghp_"] {
			assert!(sandbox.log_holds(secret.as_bytes()), "{secret}");
		}
		let mut app = ActivityWindow::app();
		let (view, mut cx) = ActivityWindow::shown(&sandbox, &mut app);
		cx.simulate_resize(size(px(700.), px(900.)));
		let command = "command git fetch --end-of-options '[removed]'";
		ActivityWindow::click(&mut cx, command);
		let drawn = |this: &ActivityWindow| {
			let texts = this.open.values().flat_map(|parts| parts.values());
			let read = texts.flat_map(|text| text.lines.values());
			let read = read.filter_map(|lines| match lines {
				Lines::Read(lines) => Some(lines.iter().map(|line| &line.shown[..])),
				Lines::Reading { .. } => None,
			});
			read.flatten().collect::<Vec<_>>().join("\n")
		};
		let expected = [
			"first line\nhttps://me:[removed]@host.example/r.git done\nxxx",
			"\nlast line",
			"password=[removed]",
			// the name of the folder is wrapped somewhere
			"=[removed]\nexit code 0",
			"git fetch --end-of-options '[removed]'",
		];
		ActivityWindow::until(&view, &mut cx, |this| expected.iter().all(|text| drawn(this).contains(text)));
		let drawn = view.read_with(&cx, |this, _| drawn(this));
		let line = cx.debug_bounds("line last line").expect("a line").center();
		cx.simulate_click(line, Modifiers::none());
		let all = ActivityWindow::copied(&mut cx, &|cx| cx.simulate_keystrokes("cmd-a cmd-c"));
		assert!(all.ends_with(" [removed]\nlast line"), "{all}");
		for text in [&drawn, &all] {
			for hidden in ["HUNT", "ER2", "ghp_", "16C7", "8B4a"] {
				assert!(!text.contains(hidden), "{hidden}: {text}");
			}
		}
	}

	#[test]
	fn toggle_all_test_everything_opens_and_only_what_is_near_is_read() {
		let sandbox = Sandbox::with_program("seq 1 400");
		for _ in 0..60 {
			sandbox.writes(&["log"]);
		}
		let mut app = ActivityWindow::app();
		let (view, mut cx) = ActivityWindow::shown(&sandbox, &mut app);
		cx.simulate_resize(size(px(1000.), px(600.)));
		let is_still = |this: &ActivityWindow| {
			let near = this.near.iter().flat_map(|id| this.open[id].values());
			!near.into_iter().any(|text| text.source.as_ref().is_some_and(|source| source.length() > 0) && text.is_note())
		};
		let in_memory = |this: &ActivityWindow| {
			let open = this.open.values();
			let read = open.filter(|parts| parts.values().any(|text| !text.lines.is_empty()));
			read.count()
		};
		let toggle = |cx: &mut VisualTestContext| {
			view.update(cx, |this, cx| this.toggle_all(cx));
			cx.run_until_parked();
		};
		toggle(&mut cx);
		ActivityWindow::until(&view, &mut cx, is_still);
		view.read_with(&cx, |this, _| {
			assert_eq!(this.open.len(), 60);
			let seen = this.open.values().filter(|parts| !parts.is_empty()).count();
			assert!(seen < 30, "{seen} of 60 were read");
		});
		// from page to page to the very end, where what is left behind is forgotten
		for _ in 0..2000 {
			let is_end = view.update(&mut cx, |this, cx| {
				this.rows.turn_page(true);
				cx.notify();
				this.rows.visible().end == this.rows.rows().len()
			});
			ActivityWindow::until(&view, &mut cx, is_still);
			let count = view.read_with(&cx, |this, _| in_memory(this));
			assert!(count < 30, "{count} commands have lines in memory");
			if is_end {
				break;
			}
		}
		view.read_with(&cx, |this, _| {
			assert_eq!(this.rows.visible().end, this.rows.rows().len());
			assert!(this.open.values().all(|parts| !parts.is_empty()));
		});
		toggle(&mut cx);
		view.read_with(&cx, |this, _| {
			assert!(this.open.is_empty() && !this.is_any_open());
			assert!(!this.rows.rows().iter().any(|row| matches!(row, Row::Lines(..))));
		});
	}

	#[test]
	fn toggle_all_test_one_open_command_makes_it_close_and_later_ones_come_open() {
		let sandbox = Sandbox::with_program("echo out");
		sandbox.writes(&["first"]);
		sandbox.writes(&["second"]);
		let mut app = ActivityWindow::app();
		let (view, mut cx) = ActivityWindow::shown(&sandbox, &mut app);
		let toggle = |cx: &mut VisualTestContext| {
			view.update(cx, |this, cx| this.toggle_all(cx));
			view.read_with(cx, |this, _| this.open.len())
		};
		cx.simulate_keystrokes("down right");
		assert_eq!(toggle(&mut cx), 0);
		assert_eq!(toggle(&mut cx), 2);
		// one that i close stays closed, and one that comes in is open like the others
		cx.simulate_keystrokes("left");
		sandbox.writes(&["third"]);
		ActivityWindow::until(&view, &mut cx, |this| this.commands.len() == 3);
		let open = |cx: &VisualTestContext| {
			view.read_with(cx, |this, _| {
				let open = this.open.keys().map(|id| this.commands[id].command.clone());
				open.collect::<BTreeSet<_>>()
			})
		};
		let expected = ["git first", "git third"].map(String::from);
		assert_eq!(open(&cx), BTreeSet::from(expected));
		// and a search opens what it finds
		view.update(&mut cx, |this, cx| {
			this.repository = Some(String::from("/nowhere"));
			this.look_for(cx);
		});
		ActivityWindow::until(&view, &mut cx, |this| this.commands.is_empty());
		view.update(&mut cx, |this, cx| {
			this.repository = None;
			this.look_for(cx);
		});
		ActivityWindow::until(&view, &mut cx, |this| this.commands.len() == 3);
		assert_eq!(open(&cx).len(), 3);
		assert_eq!(toggle(&mut cx), 0);
		sandbox.writes(&["fourth"]);
		ActivityWindow::until(&view, &mut cx, |this| this.commands.len() == 4);
		assert_eq!(open(&cx).len(), 0);
	}

	#[test]
	fn copying_test_tab_reaches_every_part_that_has_a_text_and_return_copies_it() {
		let sandbox = Sandbox::with_program("echo out; echo oh >&2");
		sandbox.writes(&["show"]);
		let mut app = ActivityWindow::app();
		let (view, mut cx) = ActivityWindow::shown(&sandbox, &mut app);
		cx.simulate_keystrokes("down right");
		ActivityWindow::until_drawn(&view, &mut cx, "line out");
		// past the command, the folder and the result, and there is no input
		for (keys, text) in [("tab tab tab tab", "oh\n"), ("tab", "out\n")] {
			cx.simulate_keystrokes(keys);
			cx.simulate_event(KeyDownEvent {
				keystroke: Keystroke::parse("enter").expect("a key"),
				is_held: false,
				prefer_character_input: false,
			});
			cx.simulate_event(KeyUpEvent { keystroke: Keystroke::parse("enter").expect("a key") });
			ActivityWindow::until(&view, &mut cx, |this| this.copied.is_some());
			assert_eq!(ActivityWindow::clipboard(&cx).as_deref(), Some(text));
			view.update(&mut cx, |this, _| this.copied = None);
		}
	}

	#[test]
	fn line_test_only_a_drag_that_began_in_a_text_picks_lines_and_only_of_that_text() {
		let sandbox = Sandbox::with_program("printf 'one\\ntwo\\nthree\\n'; echo oh >&2");
		sandbox.writes(&["show"]);
		let mut app = ActivityWindow::app();
		let (view, mut cx) = ActivityWindow::shown(&sandbox, &mut app);
		cx.simulate_keystrokes("down right");
		ActivityWindow::until_drawn(&view, &mut cx, "line three");
		let [one, three, errors] =
			["line one", "line three", "line oh"].map(|line| cx.debug_bounds(line).expect("a line").center());
		let picked = |cx: &VisualTestContext| {
			view.read_with(cx, |this, _| {
				let picked = this.picked.as_ref().expect("lines");
				(picked.part, picked.range())
			})
		};
		ActivityWindow::click(&mut cx, "line one");
		assert_eq!(picked(&cx), (Part::Output, 0..4));
		// from the empty room below the list, and from the search field
		for elsewhere in [three + point(px(0.), px(60.)), point(px(60.), px(20.))] {
			ActivityWindow::drag(&mut cx, elsewhere, three);
			assert_eq!(picked(&cx), (Part::Output, 0..4));
		}
		// a drag that leaves its text picks nothing new, and goes on when it comes back
		ActivityWindow::drag(&mut cx, one, errors);
		assert_eq!(picked(&cx), (Part::Output, 0..4));
		ActivityWindow::drag(&mut cx, one, three);
		assert_eq!(picked(&cx), (Part::Output, 0..14));
	}

	#[test]
	fn recount_test_place_that_is_read_stays_in_sight_when_the_window_gets_another_width() {
		let words = "and some more words, so that a narrow window has no room for all of it in one line";
		let sandbox = Sandbox::with_program(&format!("seq -f '%07.0f {words} {words}' 1 35000"));
		sandbox.writes(&["log"]);
		let mut app = ActivityWindow::app();
		let (view, mut cx) = ActivityWindow::shown(&sandbox, &mut app);
		cx.simulate_resize(size(px(1000.), px(600.)));
		cx.simulate_keystrokes("down right");
		let id = view.read_with(&cx, |this, _| this.selected.expect("a command"));
		let is_counted = |this: &ActivityWindow| {
			let text = &this.open[&id][&Part::Output];
			let (Some(source), Some(last)) = (&text.source, text.chunks.last()) else {
				return false;
			};
			text.columns == this.columns && last.end() == source.length()
		};
		ActivityWindow::until(&view, &mut cx, is_counted);
		// the line in sight, once it is read
		let first = |this: &ActivityWindow| {
			let byte = this.seen(id, Part::Output)?;
			let mut lines = this.open[&id][&Part::Output].lines.values();
			lines.find_map(|lines| match lines {
				Lines::Read(lines) => lines.iter().find(|line| line.range.start == byte).cloned(),
				Lines::Reading { .. } => None,
			})
		};
		view.update(&mut cx, |this, cx| {
			// deep in the last third, far behind the first piece that is counted
			let bottom = this.rows.offset(this.rows.rows().len() - 1);
			this.rows.scroll_by(bottom * 0.8);
			cx.notify();
		});
		for width in [700., 660., 1200.] {
			ActivityWindow::until(&view, &mut cx, |this| first(this).is_some());
			let byte = view.read_with(&cx, |this, _| first(this).expect("a line").range.start);
			assert!(byte > 4 * 1024 * 1024);
			let columns = view.read_with(&cx, |this, _| this.columns);
			cx.simulate_resize(size(px(width), px(600.)));
			let has_place = |this: &ActivityWindow| {
				let line = first(this).expect("the line stays in sight all the time");
				assert!(line.range.contains(&byte), "{width}: {byte} {line:?}");
				let text = &this.open[&id][&Part::Output];
				for (place, lines) in &text.lines {
					if let Lines::Read(lines) = lines {
						assert_eq!(lines.len(), text.chunks[*place].lines);
					}
				}
				this.columns != columns && is_counted(this)
			};
			ActivityWindow::until(&view, &mut cx, has_place);
			// and nothing below it is missing
			view.read_with(&cx, |this, _| {
				let rows = this.rows.rows().iter();
				let rows = rows.filter(|row| matches!(row, Row::Lines(_, Part::Output, _)));
				let text = &this.open[&id][&Part::Output];
				assert_eq!(rows.count(), text.chunks.len());
			});
		}
	}

	#[test]
	fn neighbor_test_arrows_go_from_command_to_command_past_what_is_open() {
		let sandbox = Sandbox::with_program("true");
		for options in [&["one"], &["two"], &["three"]] {
			sandbox.writes(options);
		}
		let mut app = ActivityWindow::app();
		let (view, mut cx) = ActivityWindow::shown(&sandbox, &mut app);
		let selected = |cx: &VisualTestContext| {
			view.read_with(cx, |this, _| {
				let id = this.selected.expect("a selected command");
				(this.commands[&id].command.clone(), this.open.len())
			})
		};
		let mut press = |keys: &str| {
			cx.simulate_keystrokes(keys);
			selected(&cx)
		};
		assert_eq!(press("down"), (String::from("git three"), 0));
		assert_eq!(press("right"), (String::from("git three"), 1));
		assert_eq!(press("down"), (String::from("git two"), 1));
		assert_eq!(press("down down"), (String::from("git one"), 1));
		assert_eq!(press("up up"), (String::from("git three"), 1));
		assert_eq!(press("left"), (String::from("git three"), 0));
	}

	#[test]
	fn open_test_one_window_only_and_it_is_not_taken_for_one_to_work_in() {
		let sandbox = Sandbox::with_program("true");
		let gooey = Gooey::sandboxed(&sandbox);
		let app = ActivityWindow::app();
		let windows = |open: &dyn Fn(&mut gpui::App)| {
			app.update(|cx| open(cx));
			app.run_until_parked();
			app.update(|cx| cx.windows().len())
		};
		assert_eq!(windows(&|cx| ActivityWindow::open(&gooey, cx)), 1);
		assert_eq!(windows(&|cx| ActivityWindow::open(&gooey, cx)), 1);
		assert_eq!(windows(&|cx| gooey.show_window(None, cx)), 2);
		assert_eq!(windows(&|cx| gooey.show_window(None, cx)), 2);
		assert_eq!(windows(&|cx| ActivityWindow::open(&gooey, cx)), 2);
	}

	#[test]
	fn open_windows_when_asked_test_key_pressed_in_the_window_itself_opens_no_second_one() {
		let sandbox = Sandbox::with_program("true");
		let gooey = Gooey::sandboxed(&sandbox);
		let app = ActivityWindow::app();
		app.update(|cx| gooey.open_windows_when_asked(cx));
		let press = |place: usize, keys: &str| {
			let window = app.update(|cx| cx.windows()[place]);
			let mut cx = VisualTestContext::from_window(window, &app);
			cx.simulate_keystrokes(keys);
			cx.run_until_parked();
			app.update(|cx| cx.windows().len())
		};
		app.update(|cx| gooey.show_window(None, cx));
		app.run_until_parked();
		let main = app.update(|cx| cx.windows()[0]);
		let mut cx = VisualTestContext::from_window(main, &app);
		// a question lies above the view that answers the key otherwise
		cx.update(|window, cx| window.open_alert_dialog(cx, |alert, _, _| alert.title("Sure?")));
		cx.run_until_parked();
		assert_eq!(press(0, "cmd-o"), 1);
		assert!(cx.update(|window, cx| window.has_active_dialog(cx)));
		assert_eq!(press(0, "cmd-alt-a"), 2);
		assert_eq!(press(1, "cmd-alt-a"), 2);
		assert_eq!(press(1, "cmd-o"), 2);
	}

	#[test]
	fn copy_test_failure_shows_no_tick_and_does_not_keep_older_days_away() {
		let sandbox = Sandbox::with_program("true");
		let today = ZonedDateTime::now().date();
		for before in 0..2 {
			sandbox.log_day(today - before.days(), 600);
		}
		let mut app = ActivityWindow::app();
		let (view, mut cx) = ActivityWindow::shown(&sandbox, &mut app);
		view.update(&mut cx, |this, cx| {
			let id = this.listing.days[0].commands[0].id;
			// these days have no file with what was sent to a command
			this.copy(id, Part::Input, None, cx);
		});
		ActivityWindow::until(&view, &mut cx, |this| this.notice.is_some());
		view.read_with(&cx, |this, _| {
			assert_eq!((this.copied, this.failure), (None, None));
			assert_eq!(this.commands.len(), 600);
			this.rows.scroll_by(600. * ActivityWindow::COMMAND);
		});
		ActivityWindow::until(&view, &mut cx, |this| this.commands.len() == 1200);
		// it is said until something else works
		let id = view.read_with(&cx, |this, _| {
			assert!(this.notice.is_some());
			this.listing.days[0].commands[0].id
		});
		view.update(&mut cx, |this, cx| this.copy(id, Part::Command, None, cx));
		ActivityWindow::until(&view, &mut cx, |this| this.copied.is_some());
		let copied = format!("git {today} 599");
		assert_eq!(ActivityWindow::clipboard(&cx), Some(copied));
		view.read_with(&cx, |this, _| assert_eq!(this.notice, None));
	}

	#[test]
	fn clear_test_failure_halfway_is_said_and_the_days_that_are_gone_are_not_listed() {
		let sandbox = Sandbox::with_program("true");
		let today = ZonedDateTime::now().date();
		for before in [0, 40, 50] {
			sandbox.log_day(today - before.days(), 1);
		}
		// a folder is no file that can be removed, and the commands of its day go before it
		let stuck = format!("log/{}.data", today - 40.days());
		fs::create_dir(sandbox.root().join(stuck)).expect("a folder");
		let mut app = ActivityWindow::app();
		let (view, mut cx) = ActivityWindow::shown(&sandbox, &mut app);
		view.read_with(&cx, |this, _| assert_eq!(this.commands.len(), 3));
		view.update(&mut cx, |this, cx| this.clear(today - 30.days(), cx));
		ActivityWindow::until(&view, &mut cx, |this| this.commands.len() == 2);
		view.read_with(&cx, |this, _| {
			let dates = this.listing.days.iter().map(|day| day.date);
			assert_eq!(dates.collect::<Vec<_>>(), [today, today - 50.days()]);
			let notice = this.notice.as_deref().expect("a failure");
			assert_eq!(notice, "Couldn't write the activity log: permission denied");
		});
	}

	#[test]
	fn ask_to_clear_test_only_the_red_button_clears_and_the_list_shows_what_is_left() {
		let sandbox = Sandbox::with_program("true");
		let today = ZonedDateTime::now().date();
		sandbox.log_day(today, 3);
		sandbox.log_day(today - 40.days(), 5);
		let mut app = ActivityWindow::app();
		let (view, mut cx) = ActivityWindow::shown(&sandbox, &mut app);
		view.read_with(&cx, |this, _| assert_eq!(this.commands.len(), 8));
		let ask = |cx: &mut VisualTestContext| {
			view.update_in(cx, |this, window, cx| this.ask_to_clear(window, cx));
			let began = Instant::now();
			while !cx.update(|window, cx| window.has_active_dialog(cx)) {
				assert!(began.elapsed() < Duration::from_secs(30), "no question");
				cx.run_until_parked();
				thread::sleep(Duration::from_millis(5));
			}
			cx.run_until_parked();
		};
		let days = || sandbox.runner().log().days().expect("days").len();
		// return means nothing here, wherever the focus is, and escape means no
		for keys in ["enter", "tab enter", "tab tab enter", "escape"] {
			ask(&mut cx);
			cx.simulate_keystrokes(keys);
			cx.run_until_parked();
			cx.simulate_keystrokes("escape");
			cx.run_until_parked();
			assert_eq!(days(), 2, "{keys}");
		}
		ask(&mut cx);
		ActivityWindow::click(&mut cx, "clear-entries");
		ActivityWindow::until(&view, &mut cx, |this| this.commands.len() == 3);
		assert_eq!(days(), 1);
	}

	#[test]
	fn arrived_test_log_that_can_not_be_read_says_so_and_comes_back() {
		let sandbox = Sandbox::with_program("true");
		sandbox.writes(&["commit"]);
		let log = sandbox.root().join("log");
		let set = |mode| fs::set_permissions(&log, Permissions::from_mode(mode)).expect("a mode");
		set(0o000);
		let mut app = ActivityWindow::app();
		let (view, mut cx) = ActivityWindow::shown(&sandbox, &mut app);
		let failure = view.read_with(&cx, |this, _| this.failure.map(|error| error.to_string()));
		set(0o700);
		assert_eq!(failure.as_deref(), Some("Couldn't read the activity log: permission denied"));
		sandbox.writes(&["push"]);
		ActivityWindow::until(&view, &mut cx, |this| this.commands.len() == 2);
		view.read_with(&cx, |this, _| assert_eq!(this.failure, None));
	}

	#[test]
	fn read_test_day_that_can_not_be_read_hides_no_older_one_and_what_was_read_of_it_stays() {
		let sandbox = Sandbox::with_program("true");
		let today = ZonedDateTime::now().date();
		for before in 0..5 {
			sandbox.log_day(today - before.days(), 600);
		}
		let set = |before: i32, mode| {
			let day = today - before.days();
			let index = sandbox.root().join(format!("log/{day}.index"));
			fs::set_permissions(index, Permissions::from_mode(mode)).expect("a mode");
		};
		set(1, 0o000);
		let mut app = ActivityWindow::app();
		let (view, mut cx) = ActivityWindow::shown(&sandbox, &mut app);
		let trouble = |cx: &VisualTestContext| view.read_with(cx, |this, _| this.trouble().map(|error| error.to_string()));
		// scrolling goes on past it as well
		for days in 2..=4 {
			ActivityWindow::flick(&view, &mut cx, -600. * 28.);
			ActivityWindow::until(&view, &mut cx, |this| this.commands.len() == days * 600);
		}
		assert_eq!(trouble(&cx).as_deref(), Some("Couldn't read the activity log: permission denied"));
		// a day that was listed already
		set(0, 0o000);
		view.update(&mut cx, |this, cx| this.read(cx));
		ActivityWindow::until(&view, &mut cx, |this| this.reading.is_none());
		view.read_with(&cx, |this, _| assert_eq!(this.commands.len(), 4 * 600));
		set(0, 0o600);
		set(1, 0o600);
		view.update(&mut cx, |this, cx| this.read(cx));
		ActivityWindow::until(&view, &mut cx, |this| this.commands.len() == 5 * 600);
		assert_eq!(trouble(&cx), None);
	}

	#[test]
	fn emptiness_test_no_match_is_said_only_after_the_last_day_and_stays_while_commands_run() {
		let sandbox = Sandbox::with_program("true");
		let today = ZonedDateTime::now().date();
		for before in 0..20 {
			sandbox.log_day(today - before.days(), 2);
		}
		let mut app = ActivityWindow::app();
		let (view, mut cx) = ActivityWindow::shown(&sandbox, &mut app);
		let said = |cx: &mut VisualTestContext| {
			let mut said = Vec::new();
			while view.read_with(cx, |this, _| this.reading.is_some()) {
				said.push(view.read_with(cx, |this, cx| this.emptiness(cx)));
				assert!(cx.executor().tick(), "never read");
			}
			said.dedup();
			said
		};
		view.update(&mut cx, |this, cx| {
			this.repository = Some(String::from("/nowhere"));
			this.look_for(cx);
		});
		assert_eq!(said(&mut cx), ["Loading the log\u{2026}"]);
		// as after every command that is logged
		view.update(&mut cx, |this, cx| this.changed(cx));
		assert_eq!(said(&mut cx), ["No commands found"]);
	}

	#[test]
	fn look_for_test_what_could_not_be_read_before_is_not_said_while_another_search_still_reads() {
		let sandbox = Sandbox::with_program("true");
		let today = ZonedDateTime::now().date();
		for before in 0..20 {
			sandbox.log_day(today - before.days(), 2);
		}
		let log = sandbox.root().join("log");
		let oldest = log.join(format!("{}.index", today - 19.days()));
		let set = |path, mode| {
			fs::set_permissions(path, Permissions::from_mode(mode)).expect("a mode");
		};
		set(&oldest, 0o000);
		let mut app = ActivityWindow::app();
		let (view, mut cx) = ActivityWindow::shown(&sandbox, &mut app);
		let trouble = |cx: &VisualTestContext| view.read_with(cx, |this, _| this.trouble().is_some());
		let search = |cx: &mut VisualTestContext| {
			view.update(cx, |this, cx| {
				this.repository = Some(String::from("/nowhere"));
				this.look_for(cx);
			});
			while view.read_with(cx, |this, _| this.reading.is_some()) {
				assert!(!trouble(cx), "said before the end");
				assert!(cx.executor().tick(), "never read");
			}
		};
		assert!(trouble(&cx));
		search(&mut cx);
		assert!(trouble(&cx), "not said at the end");
		// the same after nothing of the log could be read
		set(&log, 0o000);
		view.update(&mut cx, |this, cx| this.read(cx));
		ActivityWindow::until(&view, &mut cx, |this| this.reading.is_none());
		let failed = view.read_with(&cx, |this, _| this.failure.is_some());
		set(&log, 0o700);
		set(&oldest, 0o600);
		assert!(failed);
		search(&mut cx);
		assert!(!trouble(&cx));
	}

	#[test]
	fn arrived_test_older_day_that_is_read_stays_while_commands_of_today_come_in() {
		let sandbox = Sandbox::with_program("true");
		let today = ZonedDateTime::now().date();
		sandbox.log_day(today, 499);
		sandbox.log_day(today - 1.day(), 600);
		let mut app = ActivityWindow::app();
		let (view, mut cx) = ActivityWindow::shown(&sandbox, &mut app);
		let first = |this: &ActivityWindow| this.rows.rows()[this.rows.visible().start];
		// a command of yesterday stands at the upper edge and is open
		let command = view.update(&mut cx, |this, cx| {
			assert_eq!(this.commands.len(), 1099);
			let id = this.listing.days[1].commands[300].id;
			let rows = this.rows.rows().iter();
			let place = rows.clone().position(|row| *row == Row::Command(id));
			this.rows.scroll_to(place.expect("listed"), 0.);
			this.open_command(id, cx);
			id
		});
		ActivityWindow::until(&view, &mut cx, |this| this.reading.is_none());
		view.read_with(&cx, |this, _| assert_eq!(first(this), Row::Command(command)));
		sandbox.writes(&["push"]);
		ActivityWindow::until(&view, &mut cx, |this| this.listed()[0] == "git push" && this.reading.is_none());
		view.read_with(&cx, |this, _| {
			assert_eq!(first(this), Row::Command(command), "what i read is gone");
			assert!(this.is_open(command), "and it was closed");
		});
	}

	#[test]
	fn read_test_new_command_is_listed_also_when_the_log_holds_a_later_day() {
		let sandbox = Sandbox::with_program("true");
		// as after a flight to the west, where the date goes back by a day
		sandbox.log_day(ZonedDateTime::now().date() + 1.day(), 1);
		sandbox.writes(&["fetch"]);
		let mut app = ActivityWindow::app();
		let (view, mut cx) = ActivityWindow::shown(&sandbox, &mut app);
		view.read_with(&cx, |this, _| assert_eq!(this.commands.len(), 2));
		sandbox.writes(&["push"]);
		// far longer than the window leaves the log alone
		for _ in 0..20 {
			ActivityWindow::until(&view, &mut cx, |this| this.reading.is_none());
		}
		view.read_with(&cx, |this, _| assert_eq!(this.listed()[1..], ["git push", "git fetch"]));
	}

	#[test]
	fn ask_to_clear_test_clearing_again_goes_on_after_a_failure_halfway() {
		let sandbox = Sandbox::with_program("true");
		let old = ZonedDateTime::now().date() - 40.days();
		sandbox.log_day(old, 1);
		// the outputs of the day can't be deleted the first time
		let outputs = sandbox.root().join(format!("log/{old}.data"));
		fs::create_dir(&outputs).expect("a folder");
		let log = sandbox.runner().log();
		assert!(log.clear(ZonedDateTime::now().date()).is_err());
		fs::remove_dir(&outputs).expect("removed");
		fs::write(&outputs, "x".repeat(5000)).expect("written");
		let mut app = ActivityWindow::app();
		let (view, mut cx) = ActivityWindow::shown(&sandbox, &mut app);
		view.read_with(&cx, |this, _| assert_eq!(this.listing.size, 5000));
		view.update_in(&mut cx, |this, window, cx| this.ask_to_clear(window, cx));
		let began = Instant::now();
		while !cx.update(|window, cx| window.has_active_dialog(cx)) {
			assert!(began.elapsed() < Duration::from_secs(30), "no question");
			cx.run_until_parked();
			thread::sleep(Duration::from_millis(5));
		}
		cx.run_until_parked();
		ActivityWindow::click(&mut cx, "clear-entries");
		for _ in 0..20 {
			ActivityWindow::until(&view, &mut cx, |this| this.reading.is_none());
		}
		assert_eq!(log.size(), Ok(0), "outputs older than 30 days stay for good");
	}

	#[test]
	fn ask_to_clear_test_second_click_before_the_question_shows_asks_no_second_time() {
		let sandbox = Sandbox::with_program("true");
		let today = ZonedDateTime::now().date();
		sandbox.log_day(today - 40.days(), 2);
		sandbox.writes(&["first"]);
		let mut app = ActivityWindow::app();
		let (view, mut cx) = ActivityWindow::shown(&sandbox, &mut app);
		let id = view.read_with(&cx, |this, _| this.listing.days[0].commands[0].id);
		type Asks = Box<dyn Fn(&mut ActivityWindow, &mut Window, &mut Context<ActivityWindow>)>;
		let cases: [(&str, Asks); 2] = [
			("by age", Box::new(ActivityWindow::ask_to_clear)),
			("until here", Box::new(move |this, window, cx| this.ask_to_clear_until(today, id, window, cx))),
		];
		let is_open = |cx: &mut VisualTestContext| cx.update(|window, cx| window.has_active_dialog(cx));
		let mut twice = Vec::new();
		for (name, ask) in cases {
			// before the answer, and while the question is there but not drawn yet
			for is_late in [false, true] {
				let wait = |cx: &mut VisualTestContext| {
					let began = Instant::now();
					while !is_open(cx) {
						assert!(began.elapsed() < Duration::from_secs(30), "no question");
						cx.run_until_parked();
						thread::sleep(Duration::from_millis(5));
					}
				};
				view.update_in(&mut cx, |this, window, cx| ask(this, window, cx));
				if is_late {
					wait(&mut cx);
				}
				view.update_in(&mut cx, |this, window, cx| ask(this, window, cx));
				wait(&mut cx);
				for _ in 0..60 {
					cx.run_until_parked();
					thread::sleep(Duration::from_millis(5));
				}
				cx.simulate_keystrokes("escape");
				cx.run_until_parked();
				if is_open(&mut cx) {
					twice.push((name, is_late));
					cx.simulate_keystrokes("escape");
				}
			}
		}
		assert_eq!(twice, []);
	}

	#[test]
	fn ask_to_clear_until_test_only_the_red_button_clears_and_the_command_stays_selected() {
		let sandbox = Sandbox::with_program("printf output");
		let today = ZonedDateTime::now().date();
		sandbox.log_day(today - 3.days(), 5);
		sandbox.writes(&["first"]);
		// the list hides it at first, and it goes with the others
		sandbox.run(Invocation::git(Effect::Reads, sandbox.root(), &["status"]));
		sandbox.writes(&["second"]);
		sandbox.writes(&["third"]);
		let log = sandbox.runner().log();
		let mut app = ActivityWindow::app();
		let (view, mut cx) = ActivityWindow::shown(&sandbox, &mut app);
		view.read_with(&cx, |this, _| assert_eq!(this.commands.len(), 8));
		let ask = |cx: &mut VisualTestContext| {
			let row = cx.debug_bounds("command git second").expect("a row");
			cx.simulate_mouse_down(row.center(), MouseButton::Right, Modifiers::none());
			cx.simulate_mouse_up(row.center(), MouseButton::Right, Modifiers::none());
			cx.run_until_parked();
			// the last thing in the menu
			cx.simulate_keystrokes("up enter");
			let began = Instant::now();
			while !cx.update(|window, cx| window.has_active_dialog(cx)) {
				assert!(began.elapsed() < Duration::from_secs(30), "no question");
				cx.run_until_parked();
				thread::sleep(Duration::from_millis(5));
			}
			cx.run_until_parked();
		};
		let second = view.read_with(&cx, |this, _| this.listing.days[0].commands[1].clone());
		assert_eq!(second.command, "git second");
		let (_, bytes) = log.older(second.day, second.id).expect("counted");
		let words = format!(
			"question Clears 7 commands older than this one, shown in the list or not, and frees {}. This can't be undone. Undo won't bring back a worktree you removed before this command.",
			Weight(bytes)
		);
		let words: &'static str = words.leak();
		let logged = || sandbox.entries().len();
		// return means nothing here, wherever the focus is, and escape means no
		for keys in ["enter", "tab enter", "tab tab enter", "escape"] {
			ask(&mut cx);
			assert!(cx.debug_bounds(words).is_some(), "{words}");
			cx.simulate_keystrokes(keys);
			cx.run_until_parked();
			cx.simulate_keystrokes("escape");
			cx.run_until_parked();
			assert_eq!(logged(), 9, "{keys}");
		}
		// the keys reach the red button as well, which space presses when it is let go
		ask(&mut cx);
		cx.simulate_keystrokes("tab");
		cx.simulate_event(KeyDownEvent {
			keystroke: Keystroke::parse("space").expect("a key"),
			is_held: false,
			prefer_character_input: false,
		});
		cx.simulate_event(KeyUpEvent { keystroke: Keystroke::parse("space").expect("a key") });
		ActivityWindow::until(&view, &mut cx, |this| this.commands.len() == 2 && this.reading.is_none());
		view.read_with(&cx, |this, _| {
			assert_eq!(this.listed(), ["git third", "git second"]);
			assert_eq!((this.selected, &this.notice), (Some(second.id), &None));
		});
		assert_eq!(log.days(), Ok(vec![today]));
		assert_eq!(logged(), 2);
		// what the two that are left printed is still theirs
		view.update(&mut cx, |this, cx| this.open_command(second.id, cx));
		ActivityWindow::until_drawn(&view, &mut cx, "line output");
		// and the oldest command has nothing to clear
		ask(&mut cx);
		let nothing = "question Nothing in the activity log is older than this command.";
		assert!(cx.debug_bounds(nothing).is_some());
		ActivityWindow::click(&mut cx, "clear-entries");
		assert!(cx.update(|window, cx| window.has_active_dialog(cx)));
	}

	#[test]
	fn clear_with_test_day_that_is_over_shows_what_is_left_of_it_and_a_failure_is_said() {
		let sandbox = Sandbox::with_program("true");
		let old = ZonedDateTime::now().date() - 3.days();
		sandbox.log_day(old, 5);
		sandbox.log_day(old - 1.day(), 2);
		// each of the five has its end, because a command without one stays wherever its day is cut
		let nothing = r#"{"offset":0,"length":0}"#;
		let ends = (0..5).map(|number| {
			format!(
				r#"
{{"finished":{{"id":{},"removed":false,"end":{{"exit":0,"milliseconds":1,"output":{nothing},"errors":{nothing}}}}}}}"#,
				old.day() as u64 * 1_000_000 + number
			)
		});
		let index = sandbox.root().join(format!("log/{old}.index"));
		let mut lines = fs::read_to_string(&index).expect("an index");
		lines.extend(ends);
		fs::write(index, lines).expect("written");
		let mut app = ActivityWindow::app();
		let (view, mut cx) = ActivityWindow::shown(&sandbox, &mut app);
		// the third of the five, which the window read once and for all
		let id = view.read_with(&cx, |this, _| {
			let day = &this.listing.days[0];
			assert_eq!((this.commands.len(), day.is_over), (7, true));
			day.commands[2].id
		});
		let clear_until = |cx: &mut VisualTestContext, id: u64| {
			view.update(cx, |this, cx| {
				this.clear_with(move |log| log.clear_until(old, id), cx);
			});
		};
		clear_until(&mut cx, id);
		ActivityWindow::until(&view, &mut cx, |this| this.commands.len() == 3 && this.reading.is_none());
		let left = [4, 3, 2].map(|number| format!("git {old} {number}"));
		view.read_with(&cx, |this, _| {
			assert_eq!((this.listed(), &this.notice), (left.each_ref().map(String::as_str).to_vec(), &None));
		});
		// a command that somebody else cleared in the meantime
		clear_until(&mut cx, id - 1);
		ActivityWindow::until(&view, &mut cx, |this| this.notice.is_some());
		view.read_with(&cx, |this, _| {
			let notice = this.notice.as_deref();
			assert_eq!(notice, Some("Couldn't read the activity log: entity not found"));
			assert_eq!(this.commands.len(), 3);
		});
	}
}
