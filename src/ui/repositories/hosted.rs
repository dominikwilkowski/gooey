use {
	super::OpenPicked,
	crate::{
		command::Runner,
		git,
		github::{Account, Found, GitHub, HostedOrder, HostedRepository, Kept, Owner, Read, Unanswered},
		query::Query,
		settings::SettingsFile,
		ui::{avatars::Avatars, gh_warning::GhWarning, history::History},
		vcs::Repository,
	},
	gpui::{
		AnyWindowHandle, App, AppContext, Context, Entity, EventEmitter, FocusHandle, ScrollStrategy, Subscription, Task,
		UniformListScrollHandle, Window, point, px,
	},
	gpui_component::input::{InputEvent, InputState},
	smol::future,
	std::{
		collections::HashMap,
		fs, iter,
		ops::RangeInclusive,
		path::{Path, PathBuf},
		rc::Rc,
		slice,
		sync::Arc,
		time::Duration,
	},
};

/// the address of a repository on github that i want to clone
pub struct CloneWanted(pub String);

/// the order that i chose for the lists, which the settings are to keep
pub struct OrderWanted(pub HostedOrder);

impl EventEmitter<CloneWanted> for Hosted {}

impl EventEmitter<OrderWanted> for Hosted {}

/// a question to github, whose last answer stays on screen while it is asked anew
#[derive(Default)]
pub(super) struct Asked {
	/// what waits for the answer
	asking: Option<Task<()>>,
	pub(super) failure: Option<Unanswered>,
	/// the first and the last page that the question that waits or failed asks for, where it asks for pages
	from: usize,
	to: usize,
}

impl Asked {
	/// whether a page behind these is on its way
	fn reads_on(&self, pages: usize) -> bool {
		self.asking.is_some() && self.to > pages
	}

	/// whether github is asked anew for pages that are there, and for nothing else
	fn refreshes(&self, pages: usize) -> bool {
		self.asking.is_some() && self.to <= pages
	}

	/// why a page behind these did not come
	fn failed_on(&self, pages: usize) -> Option<&Unanswered> {
		self.failure.as_ref().filter(|_| self.to > pages)
	}

	/// the pages that a click on the button asks for: the next one, and with it the ones that are there where
	/// those are asked for anew just now, because one question takes the place of the other, or where they
	/// could not be asked for anew, because a new page joins no rows that github may have no more
	fn next(&self, pages: usize) -> RangeInclusive<usize> {
		let anew = self.refreshes(pages) || self.failure.is_some();
		let first = if anew { 1 } else { pages + 1 };
		first..=pages + 1
	}
}

/// what is known of the repositories of one owner
#[derive(Default)]
struct Shelf {
	read: Read,
	/// whether github is still to be asked about it, which it is once the owner is in sight
	is_stale: bool,
	asked: Asked,
}

/// a search on github for what is not read yet
#[derive(Default)]
struct Search {
	found: Found,
	/// how many pages of it are there
	pages: usize,
	/// whether the last page was the last one that github hands over, whatever it says about how many there are
	is_over: bool,
	asked: Asked,
}

impl Search {
	/// takes pages that follow each other, in the place of all that was found or behind it
	fn take(&mut self, pages: Vec<Found>, anew: bool) {
		if anew {
			(self.found, self.pages) = (Found::default(), 0);
		}
		for page in pages {
			// a page that is not full is the last one, and so is one that brings nothing new
			self.is_over =
				page.items.len() < HostedRepository::PAGE || page.items.iter().all(|item| item.is_among(&self.found.items));
			for item in page.items {
				if !item.is_among(&self.found.items) {
					self.found.items.push(item);
				}
			}
			self.found.total = page.total;
			self.pages += 1;
		}
	}

	/// whether github hands over another page of it
	fn goes_on(&self) -> bool {
		let asked_for = self.pages * HostedRepository::PAGE;
		!self.is_over && self.found.total > self.found.items.len() && asked_for < Found::MOST
	}
}

/// what there is to say about the list in sight
#[derive(Debug, PartialEq)]
pub(super) enum News<'hosted> {
	/// what github is asked for
	Waits(String),
	Failed(&'hosted Unanswered),
	/// how much is listed, and whether a click brings more
	Listed(String, bool),
}

/// the repositories on github that my account can get at, those of one owner at a time and page by page, because
/// an organization can have thousands
pub struct Hosted {
	github: GitHub,
	/// stands in for the folder that a picture is fetched and drawn in, which belongs to no repository
	pub(super) pictures: Repository,
	/// where the lists are kept between two runs of the app
	file: PathBuf,
	settings: SettingsFile,
	/// the order that every owner is listed in
	pub(super) order: HostedOrder,
	/// whose lists these are, by the disk until github says it itself
	pub(super) account: Option<Account>,
	identifying: Asked,
	/// whether github has named the account since it was asked last, before which nothing is written to the disk
	is_identified: bool,
	/// the organizations as github names them
	pub(super) named: Vec<Account>,
	/// the same ones as owners, and none as long as neither github nor the disk has told them
	pub(super) organizations: Vec<Owner>,
	pub(super) naming: Asked,
	/// the owner whose repositories are in sight
	pub(super) owner: Owner,
	/// what was read of each owner, where an answer that comes late finds its place
	shelves: HashMap<Owner, Shelf>,
	search: Option<Search>,
	/// waits for the end of my typing, or of a walk through the owners with the arrow keys
	settling: Option<Task<()>>,
	/// reads what the disk has kept, which the first look at the list starts with
	opening: Option<Task<Kept>>,
	/// writes to the disk, one list after the other
	keeping: Option<Task<()>>,
	/// what is listed: what was read, as far as the words of the search leave it, and what github found beyond it
	pub(super) listed: Vec<HostedRepository>,
	/// whether nothing has the words, and these only come near them
	is_similar: bool,
	/// the address of the one that is selected
	pub(super) picked: Option<String>,
	/// whether the arrow keys have gone on from the last row to the button that brings more
	pub(super) on_more: bool,
	pub(super) words: Entity<InputState>,
	/// where the field stands, which takes another hint only in there
	window: AnyWindowHandle,
	pub(super) owners_focus: FocusHandle,
	pub(super) focus: FocusHandle,
	pub(super) owners_scroll: UniformListScrollHandle,
	pub(super) scroll: UniformListScrollHandle,
	_heard: [Subscription; 3],
}

impl Hosted {
	/// how long nothing is typed or picked before github is asked, which takes only so many searches in a minute
	const PAUSE: Duration = Duration::from_millis(400);

	pub fn new(runner: Arc<Runner>, settings: SettingsFile, window: &mut Window, cx: &mut Context<Self>) -> Self {
		let words = cx.new(|cx| InputState::new(window, cx).placeholder(Self::hint(&Owner::Me)));
		let typed = cx.subscribe_in(&words, window, |this, _, event: &InputEvent, window, cx| match event {
			InputEvent::Change => this.settle(cx),
			InputEvent::PressEnter { .. } => this.focus(window, cx),
			_ => {}
		});
		// a picture that came, and an order that was chosen in another window
		let drawn = cx.observe_global::<Avatars>(|_, cx| cx.notify());
		let chosen = cx.observe_global::<SettingsFile>(|this, cx| {
			this.order_by(this.settings.newest().hosted_order, cx);
		});
		// beside the settings, in the folder of the app
		let folder = settings.path().parent().unwrap_or(Path::new("/"));
		let file = folder.join("github.json");
		let kept = file.clone();
		Self {
			// what is asked shows in the list itself, or as a line of its own where the list is there already
			github: GitHub::new(Arc::new(runner.told_elsewhere())),
			pictures: git::Repository::new(folder.to_path_buf(), runner).into(),
			file,
			order: settings.newest().hosted_order,
			settings,
			account: None,
			identifying: Asked::default(),
			is_identified: false,
			named: Vec::new(),
			organizations: Vec::new(),
			naming: Asked::default(),
			owner: Owner::Me,
			shelves: HashMap::new(),
			search: None,
			settling: None,
			// read before the list is looked at, so that it is there with the first look
			opening: Some(cx.background_spawn(async move { Kept::read(&kept) })),
			keeping: None,
			listed: Vec::new(),
			is_similar: false,
			picked: None,
			on_more: false,
			words,
			window: window.window_handle(),
			owners_focus: cx.focus_handle(),
			focus: cx.focus_handle(),
			owners_scroll: UniformListScrollHandle::new(),
			scroll: UniformListScrollHandle::new(),
			_heard: [typed, drawn, chosen],
		}
	}

	fn hint(owner: &Owner) -> String {
		format!("Search {owner}")
	}

	/// gives the keyboard to the list, with one of the rows in it selected
	pub fn focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
		self.focus.focus(window, cx);
		if self.found_picked().is_none() {
			self.select_neighbor(true, cx);
		}
	}

	/// lists what the disk has the first time that the list comes on screen, and asks github about all of it
	/// every time
	pub fn show(&mut self, cx: &mut Context<Self>) {
		match self.opening.take() {
			Some(opening) => cx
				.spawn(async move |this, cx| {
					let kept = opening.await;
					this.update(cx, |this, cx| this.open(kept, cx)).ok();
				})
				.detach(),
			// what is asked just now is not asked again by another look
			None if !self.asks_in_sight() => self.refresh(cx),
			None => {}
		}
	}

	/// whether an answer to what a refresh asks at once is still on its way
	/// who i am is often answered long before the list is
	fn asks_in_sight(&self) -> bool {
		let shelf = self.shelves.get(&self.owner).map(|shelf| &shelf.asked);
		let search = self.search.as_ref().map(|search| &search.asked);
		let asked = [Some(&self.identifying), Some(&self.naming), shelf, search];
		let mut asked = asked.into_iter().flatten();
		asked.any(|asked| asked.asking.is_some())
	}

	/// starts with what was kept, as far as it stands in the order that is chosen now
	fn open(&mut self, kept: Kept, cx: &mut Context<Self>) {
		self.account = kept.account;
		self.name(kept.organizations);
		let shelves = kept.shelves.into_iter();
		let shelves = shelves.filter(|(_, read)| read.order == self.order && read.pages > 0);
		let shelves = shelves.map(|(owner, read)| {
			let shelf = Shelf { read, ..Shelf::default() };
			(owner, shelf)
		});
		self.shelves = shelves.collect();
		self.refresh(cx);
	}

	/// asks github anew about everything that is known, which stays on screen until the answer is there: at once
	/// who i am, for the organizations and for what is in sight, and for every other owner when it is picked,
	/// because each answer can take many seconds
	pub(super) fn refresh(&mut self, cx: &mut Context<Self>) {
		for shelf in self.shelves.values_mut() {
			shelf.is_stale = true;
		}
		self.identify(cx);
		self.read_organizations(cx);
		self.look(cx);
	}

	/// asks once more what failed, where a search stands before the list that it looks beyond
	pub(super) fn try_again(&mut self, cx: &mut Context<Self>) {
		let failed = |asked: &Asked, pages| asked.failed_on(pages).map(|_| asked.from..=asked.to);
		let search = self.search.as_ref();
		let shelf = self.shelves.get(&self.owner);
		if let Some(pages) = search.and_then(|search| failed(&search.asked, search.pages)) {
			self.find(pages, cx);
		} else if let Some(pages) = shelf.and_then(|shelf| failed(&shelf.asked, shelf.read.pages)) {
			self.read(pages, cx);
		}
	}

	/// asks github something, and hands the answer to the one place that asked for it
	/// a question that takes the place of another one there has the answer to that one thrown away
	fn ask<Answer: Send + 'static>(
		&mut self,
		question: impl Future<Output = Result<Answer, Unanswered>> + Send + 'static,
		place: impl Fn(&mut Self) -> Option<&mut Asked> + 'static,
		arrived: impl FnOnce(&mut Self, Answer, &mut Context<Self>) + 'static,
		cx: &mut Context<Self>,
	) {
		let Some(asked) = place(self) else {
			return;
		};
		asked.failure = None;
		let answer = cx.background_spawn(question);
		let place = Rc::new(place);
		let waits = Rc::clone(&place);
		let waiting = cx.spawn(async move |this, cx| {
			let answer = answer.await;
			this
				.update(cx, |this, cx| {
					GhWarning::hear(&answer, cx);
					if let Some(asked) = waits(this) {
						asked.asking = None;
						asked.failure = answer.as_ref().err().cloned();
					}
					match answer {
						Ok(answer) => arrived(this, answer, cx),
						Err(failure @ Unanswered::LoggedOut(_)) => this.lock_out(failure, cx),
						Err(_) => {}
					}
					this.arrange(cx);
				})
				.ok();
		});
		if let Some(asked) = place(self) {
			asked.asking = Some(waiting);
		}
		self.arrange(cx);
	}

	/// asks which account gh is logged in with, because the lists of another one are not for this one to see
	/// gh takes its login from more places than its own file, so only an answer of github says whose it is
	fn identify(&mut self, cx: &mut Context<Self>) {
		self.is_identified = false;
		// what was read before github named anybody can be another account's as well
		let is_read = !self.shelves.is_empty();
		let github = self.github.clone();
		self.ask(
			async move { github.account().await },
			|this| Some(&mut this.identifying),
			move |this, account, cx| {
				this.meet(account, is_read, cx);
				this.keep(cx);
			},
			cx,
		);
	}

	/// takes the account that github names, and says whether it is another one than the lists were read for,
	/// which are dropped and asked for anew then
	fn meet(&mut self, account: Account, is_read: bool, cx: &mut Context<Self>) -> bool {
		let is_other = match &self.account {
			Some(known) => known.name != account.name,
			None => is_read,
		};
		(self.account, self.is_identified) = (Some(account), true);
		if is_other {
			self.forget(cx);
		}
		is_other
	}

	/// who gh is logged in as, asked with every question about repositories, because gh can get another login
	/// at any time, and not where it is asked on its own just now or was never told
	fn witness(&self) -> impl Future<Output = Result<Option<Account>, Unanswered>> + use<> {
		let is_known = self.account.is_some() && self.identifying.asking.is_none();
		let github = self.github.clone();
		async move {
			match is_known {
				true => github.account().await.map(Some),
				false => Ok(None),
			}
		}
	}

	/// drops everything that was read for another account, with the owner in sight, and asks for it anew
	fn forget(&mut self, cx: &mut Context<Self>) {
		self.empty(cx);
		self.read_organizations(cx);
		self.look(cx);
	}

	/// leaves nothing of what was read with a login that gh has no more, in sight or on the disk, and the
	/// command that brings the login back stands in its place
	fn lock_out(&mut self, failure: Unanswered, cx: &mut Context<Self>) {
		self.empty(cx);
		self.naming.failure = Some(failure);
		self.store(
			|file| {
				fs::remove_file(file).ok();
			},
			cx,
		);
	}

	/// drops everything that was read, with the owner in sight
	fn empty(&mut self, cx: &mut Context<Self>) {
		self.owner = Owner::Me;
		let (window, words) = (self.window, self.words.clone());
		// the field takes its hint only inside the window, and an answer of github comes outside of it
		cx.defer(move |cx| {
			let hint = Self::hint(&Owner::Me);
			window
				.update(cx, |_, window, cx| {
					words.update(cx, |words, cx| words.set_placeholder(hint, window, cx));
				})
				.ok();
		});
		self.name(Vec::new());
		self.shelves.clear();
		(self.search, self.picked) = (None, None);
	}

	pub(super) fn read_organizations(&mut self, cx: &mut Context<Self>) {
		let github = self.github.clone();
		self.ask(
			async move { github.organizations().await },
			|this| Some(&mut this.naming),
			|this, named, cx| {
				this.name(named);
				this.keep(cx);
			},
			cx,
		);
	}

	/// takes these for my organizations, and forgets what was read of one that is none of them anymore
	fn name(&mut self, named: Vec<Account>) {
		let owners = named.iter().map(|named| named.name.clone());
		self.organizations = owners.map(Owner::Organization).collect();
		self.named = named;
		self.shelves.retain(|owner, _| {
			let is_mine = matches!(owner, Owner::Me | Owner::Others);
			is_mine || *owner == self.owner || self.organizations.contains(owner)
		});
	}

	/// asks for pages of the owner in sight that follow each other, where the first one of all takes the place of
	/// everything that was read, once the last one of them is there, so that no row is on screen in two orders
	fn read(&mut self, pages: RangeInclusive<usize>, cx: &mut Context<Self>) {
		let (github, owner, order) = (self.github.clone(), self.owner.clone(), self.order);
		let witness = self.witness();
		let shelf = self.shelves.entry(owner.clone()).or_default();
		// a page joins no rows that github is still to be asked about
		let first = if shelf.is_stale { 1 } else { *pages.start() };
		let pages = first..=*pages.end();
		(shelf.is_stale, shelf.asked.from, shelf.asked.to) = (false, first, *pages.end());
		let anew = first == 1;
		let (asks, waits) = (owner.clone(), owner.clone());
		let read = async move {
			let mut read = Vec::new();
			for page in pages {
				let page = github.repositories(&asks, order, page).await?;
				let is_last = page.len() < HostedRepository::PAGE;
				read.push(page);
				if is_last {
					break;
				}
			}
			Ok(read)
		};
		self.ask(
			future::try_zip(read, witness),
			move |this| Some(&mut this.shelves.get_mut(&waits)?.asked),
			move |this, (read, account), cx| {
				if let Some(account) = account
					&& this.meet(account, false, cx)
				{
					return;
				}
				let Some(shelf) = this.shelves.get_mut(&owner) else {
					return;
				};
				shelf.read.take(read, order, anew);
				this.keep(cx);
				// words that stood there while all of it was read were never asked of github, which has to
				// look for them once there may be more
				if owner == this.owner && this.search.is_none() && this.settling.is_none() {
					this.find(1..=1, cx);
				}
			},
			cx,
		);
	}

	/// writes what is known to the disk, behind whatever is on its way there
	fn keep(&mut self, cx: &mut Context<Self>) {
		let Some(account) = self.account.clone().filter(|_| self.is_identified) else {
			return;
		};
		let shelves = self.shelves.iter();
		let shelves = shelves.map(|(owner, shelf)| (owner.clone(), shelf.read.clone()));
		let kept = Kept::new(account, self.named.clone(), shelves.collect());
		self.store(
			move |file| {
				kept.write(file).ok();
			},
			cx,
		);
	}

	/// changes the file of the lists, behind whatever is on its way there
	/// it is only a copy, which the next answer writes again, so nobody asks whether that worked
	fn store(&mut self, change: impl FnOnce(&Path) + Send + 'static, cx: &mut Context<Self>) {
		let (file, before) = (self.file.clone(), self.keeping.take());
		self.keeping = Some(cx.background_spawn(async move {
			if let Some(before) = before {
				before.await;
			}
			change(&file);
		}));
	}

	/// lists every owner in another order: the one in sight keeps its rows until github has answered, and the
	/// other ones are read anew when they are picked
	pub(super) fn order_by(&mut self, order: HostedOrder, cx: &mut Context<Self>) {
		if self.order == order {
			return;
		}
		self.order = order;
		// the row in sight stands anywhere in another order, which is read from its top
		self.scroll.scroll_to_item(0, ScrollStrategy::Top);
		// before the first look there is nothing to read anew, and it takes from the disk what is in this order
		if self.opening.is_none() {
			self.shelves.retain(|owner, _| *owner == self.owner);
			self.read(1..=1, cx);
		}
	}

	/// what github is asked to search for, and nothing where all that the owner has is read already
	fn question(&self, cx: &App) -> Option<String> {
		let shelf = self.shelves.get(&self.owner);
		match shelf.and_then(|shelf| shelf.read.goes_on) {
			Some(false) => None,
			_ => self.owner.question(&self.words.read(cx).value()),
		}
	}

	/// lists what is known at once after another word or owner, and asks github a moment later
	fn settle(&mut self, cx: &mut Context<Self>) {
		(self.search, self.on_more) = (None, false);
		self.scroll.scroll_to_item(0, ScrollStrategy::Top);
		self.settling = Some(cx.spawn(async move |this, cx| {
			cx.background_executor().timer(Self::PAUSE).await;
			this.update(cx, |this, cx| this.look(cx)).ok();
		}));
		self.arrange(cx);
	}

	/// asks github for what the list in sight lacks, and anew for what of it is still to be asked about
	fn look(&mut self, cx: &mut Context<Self>) {
		self.settling = None;
		match self.shelves.get(&self.owner) {
			None => self.read(1..=1, cx),
			Some(shelf) if shelf.is_stale => self.read(1..=shelf.read.pages.max(1), cx),
			Some(_) => {}
		}
		let found = self.search.as_ref().map_or(1, |search| search.pages.max(1));
		self.find(1..=found, cx);
		cx.notify();
	}

	/// asks github for pages of what it finds for the words, which follow each other like the ones of an owner
	fn find(&mut self, pages: RangeInclusive<usize>, cx: &mut Context<Self>) {
		let Some(question) = self.question(cx) else {
			// where all is read, what was found beyond it is among it
			self.search = None;
			return;
		};
		let asked = &mut self.search.get_or_insert_default().asked;
		(asked.from, asked.to) = (*pages.start(), *pages.end());
		let anew = *pages.start() == 1;
		let (github, witness) = (self.github.clone(), self.witness());
		let found = async move {
			let mut found = Vec::new();
			for page in pages {
				let page = github.search(&question, page).await?;
				let is_last = page.items.len() < HostedRepository::PAGE;
				found.push(page);
				if is_last {
					break;
				}
			}
			Ok(found)
		};
		self.ask(
			future::try_zip(found, witness),
			|this| Some(&mut this.search.as_mut()?.asked),
			move |this, (found, account), cx| {
				if let Some(account) = account
					&& this.meet(account, false, cx)
				{
					return;
				}
				if let Some(search) = &mut this.search {
					search.take(found, anew);
				}
			},
			cx,
		);
	}

	/// what a click on the button asks for now, of the search where github is asked to search, and nothing where
	/// there is no more, where the rows stand in another order than the chosen one, or where the next page is on
	/// its way or has failed
	fn next_pages(&self, cx: &App) -> Option<RangeInclusive<usize>> {
		let shelf = self.shelves.get(&self.owner)?;
		let (asked, pages, goes_on) = match (self.question(cx), &self.search) {
			(Some(_), search) => {
				let search = search.as_ref()?;
				(&search.asked, search.pages, search.goes_on())
			}
			(None, _) => {
				let read = &shelf.read;
				let goes_on = read.goes_on == Some(true) && read.order == self.order;
				(&shelf.asked, read.pages, goes_on)
			}
		};
		let is_free = !asked.reads_on(pages) && asked.failed_on(pages).is_none();
		(goes_on && is_free).then(|| asked.next(pages))
	}

	/// asks for the next page, which only a click on the button or the return key on it does
	pub(super) fn read_on(&mut self, cx: &mut Context<Self>) {
		let Some(pages) = self.next_pages(cx) else {
			return;
		};
		match self.question(cx) {
			Some(_) => self.find(pages, cx),
			None => self.read(pages, cx),
		}
	}

	/// keeps the rows in sight where they are when rows come or go above them, as the activity log does
	/// of the first two in sight that are still listed, the one that moved less says how far the others did,
	/// because a row that was pushed to goes to the top alone, and a list at its top stays there and shows
	/// what came
	fn stay(&self, next: &[&HostedRepository]) {
		let rows = &self.scroll.0.borrow().base_handle;
		let offset = rows.offset();
		let first = (-offset.y / px(Self::ROW)).max(0.) as usize;
		let was = self.listed.iter().enumerate().skip(first);
		let was = was.filter(|_| offset.y < px(0.));
		let moved = was.filter_map(|(was, row)| {
			let now = next.iter().position(|next| next.address == row.address)?;
			Some(now as f32 - was as f32)
		});
		let moved = moved.take(2).min_by(|one, other| one.abs().total_cmp(&other.abs()));
		let down = px(Self::ROW) * moved.unwrap_or_default();
		rows.set_offset(point(offset.x, offset.y - down));
	}

	/// puts together what is listed after something came or the search changed
	fn arrange(&mut self, cx: &mut Context<Self>) {
		let words = self.words.read(cx).value();
		let shelf = self.shelves.get(&self.owner);
		let read = shelf.map_or(&[][..], |shelf| &shelf.read.repositories);
		let order = shelf.map_or(self.order, |shelf| shelf.read.order);
		let query = Query::new(&words);
		let mut listed = read.iter().collect::<Vec<_>>();
		// what github found stands where it belongs among what was read, which stays as github put it
		let found = self.search.iter().flat_map(|search| &search.found.items);
		let found = found.filter(|found| !found.is_among(read));
		for found in found.clone() {
			let mut after = listed.iter();
			let place = after.position(|listed| order.puts_before(found, listed));
			listed.insert(place.unwrap_or(listed.len()), found);
		}
		// what people share through an organization of mine stands under that one
		let is_elsewhere =
			|repository: &HostedRepository| self.owner == Owner::Others && repository.is_of(&self.organizations);
		listed.retain(|listed| !is_elsewhere(listed));
		let (mut listed, mut is_similar) = HostedRepository::search(listed.into_iter(), &query);
		// github can find the words where nothing is seen of them here, and then nothing else has to come near them
		let mut found = found.filter(|found| !is_elsewhere(found)).peekable();
		if is_similar && found.peek().is_some() {
			listed.clear();
			is_similar = false;
		}
		for found in found {
			if !listed.iter().any(|listed| listed.address == found.address) {
				listed.push(found);
			}
		}
		self.is_similar = is_similar;
		self.stay(&listed);
		self.listed = listed.into_iter().cloned().collect();
		// a page that holds only what stands under my organizations is passed, and one that my words leave
		// nothing of waits for the button like any other
		let is_passed = self.owner == Owner::Others && words.trim().is_empty();
		if self.listed.is_empty() && is_passed {
			self.read_on(cx);
		}
		// the keyboard can't stay on a button that is gone
		let has_more = matches!(self.news(cx), News::Waits(_) | News::Listed(_, true));
		self.on_more &= has_more;
		cx.notify();
	}

	/// what there is to say about the list in sight
	pub(super) fn news(&self, cx: &App) -> News<'_> {
		let owner = match &self.owner {
			Owner::Me => String::from("your repositories"),
			Owner::Organization(name) => format!("{name}'s repositories"),
			Owner::Others => String::from("what's shared with you"),
		};
		let first = || News::Waits(format!("Loading {owner}\u{2026}"));
		let Some(shelf) = self.shelves.get(&self.owner) else {
			return first();
		};
		let count = self.listed.len();
		let similar = match self.is_similar {
			true => "similar ",
			false => "",
		};
		let counted = match count {
			0 => String::from("No repositories found"),
			1 => format!("1 {similar}repository"),
			_ => format!("{count} {similar}repositories"),
		};
		let (asked, pages) = (&shelf.asked, shelf.read.pages);
		let goes_on = self.next_pages(cx).is_some();
		// the list of before stays where github could not be asked about it again
		let stale = |asked: &Asked| match asked.failure {
			Some(_) => ". Couldn't refresh this list",
			None => "",
		};
		// what a search says goes before what is said about the pages, which it looks beyond
		if self.question(cx).is_some() {
			let searching = || News::Waits(String::from("Searching on GitHub\u{2026}"));
			let more = ", and GitHub has more";
			match &self.search {
				None if self.settling.is_some() => return searching(),
				Some(search) if search.asked.reads_on(search.pages) => {
					return match search.pages {
						0 => searching(),
						_ => News::Waits(format!("{counted}{more}")),
					};
				}
				Some(search) if let Some(failure) = search.asked.failed_on(search.pages) => {
					return News::Failed(failure);
				}
				Some(search) if pages > 0 || asked.asking.is_none() => {
					let more = match search.found.total > search.found.items.len() {
						true if goes_on => more,
						true => ", and GitHub has more. Add a word to narrow them down",
						false => "",
					};
					let stale = stale(&search.asked);
					return News::Listed(format!("{counted}{more}{stale}"), goes_on);
				}
				_ => {}
			}
		}
		let more = ", and there are more";
		if asked.reads_on(pages) {
			// nothing of the owner is known, or nothing of it is among what is listed
			return match count {
				0 => first(),
				_ => News::Waits(format!("{counted}{more}")),
			};
		}
		if let Some(failure) = asked.failed_on(pages) {
			return News::Failed(failure);
		}
		let more = match shelf.read.goes_on {
			Some(true) if goes_on => more,
			None if pages > 0 => ". Some may be missing. Reload reads them again",
			_ => "",
		};
		let stale = stale(asked);
		News::Listed(format!("{counted}{more}{stale}"), goes_on)
	}

	/// whether github is asked about what is on screen already, which is said in a corner and nowhere else
	pub fn refreshes(&self) -> bool {
		let asks = |asked: &Asked| asked.asking.is_some();
		let mut shelves = self.shelves.values();
		let mut search = self.search.iter();
		(asks(&self.identifying) && self.account.is_some())
			|| (asks(&self.naming) && !self.organizations.is_empty())
			|| shelves.any(|shelf| shelf.asked.refreshes(shelf.read.pages))
			|| search.any(|search| search.asked.refreshes(search.pages))
	}

	/// whether github is asked for the organizations and none is known
	pub(super) fn names_first(&self) -> bool {
		self.naming.asking.is_some() && self.organizations.is_empty()
	}

	/// why gh can answer nothing at all, as long as nothing was read
	pub(super) fn shut(&self) -> Option<&Unanswered> {
		let failure = self.naming.failure.as_ref()?;
		(failure.is_shut() && self.listed.is_empty()).then_some(failure)
	}

	/// whether what is drawn names the command against a gh that is missing or logged out: in the place of both
	/// lists, under the owners or under the rows
	pub(super) fn names_remedy(&self, cx: &App) -> bool {
		let below = match self.news(cx) {
			News::Failed(failure) => Some(failure),
			_ => None,
		};
		let mut told = self.naming.failure.iter().chain(below);
		told.any(Unanswered::is_shut)
	}

	pub(super) fn owners(&self) -> impl Iterator<Item = &Owner> {
		let me = slice::from_ref(&Owner::Me).iter();
		me.chain(&self.organizations).chain(iter::once(&Owner::Others))
	}

	pub(super) fn pick_owner(&mut self, owner: Owner, window: &mut Window, cx: &mut Context<Self>) {
		if self.owner != owner {
			let hint = Self::hint(&owner);
			self.words.update(cx, |words, cx| words.set_placeholder(hint, window, cx));
			self.owner = owner;
			self.settle(cx);
		}
	}

	pub(super) fn pick_neighbor(&mut self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
		let place = self.owners().position(|owner| *owner == self.owner);
		let next = History::neighbor(place, self.owners().count(), forward);
		let next = next.and_then(|next| Some((next, self.owners().nth(next)?.clone())));
		if let Some((next, owner)) = next {
			self.owners_scroll.scroll_to_item(next, ScrollStrategy::Nearest);
			self.pick_owner(owner, window, cx);
		}
	}

	/// the place of the selected one in the list
	fn found_picked(&self) -> Option<usize> {
		let mut listed = self.listed.iter();
		listed.position(|hosted| Some(&hosted.address) == self.picked.as_ref())
	}

	/// goes to the row above or below, and from the last one on to the button that brings more, which the way
	/// back leaves for the row that it came from
	pub(super) fn select_neighbor(&mut self, forward: bool, cx: &mut Context<Self>) {
		let place = self.found_picked();
		// below a list without a row the button is all that there is to go to
		let is_last = place.map_or(self.listed.is_empty(), |place| place + 1 == self.listed.len());
		let to_more = forward && (self.on_more || is_last && self.next_pages(cx).is_some());
		let next = match (self.on_more, to_more) {
			(_, true) => None,
			(true, false) => place,
			(false, false) => History::neighbor(place, self.listed.len(), forward),
		};
		self.on_more = to_more;
		if let Some(next) = next {
			self.scroll.scroll_to_item(next, ScrollStrategy::Nearest);
			self.picked = Some(self.listed[next].address.clone());
		}
		cx.notify();
	}

	/// clones the selected one, or reads on where the keyboard stands on the button for it
	pub(super) fn clone_picked(&mut self, _: &OpenPicked, _: &mut Window, cx: &mut Context<Self>) {
		if self.on_more {
			self.read_on(cx);
		} else if self.found_picked().is_some()
			&& let Some(address) = self.picked.clone()
		{
			cx.emit(CloneWanted(address));
		}
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{CloneWanted, Hosted, News},
		crate::{
			command::Runner,
			github::{Account, HostedOrder, HostedRepository, Kept, Owner, Read, Unanswered},
			sandbox::Sandbox,
			settings::{Settings, SettingsFile},
			ui::{
				Gooey,
				activity_panel::ActivityPanel,
				gh_warning::GhWarning,
				repositories::{Wanted, rows::Picked, tests::Shown},
			},
		},
		gpui::{
			AppContext, Entity, Modifiers, Pixels, ScrollDelta, ScrollEvent, ScrollStrategy, TestAppContext, TouchPhase,
			VisualTestContext, point, px, size,
		},
		gpui_component::Root,
		std::{
			cell::RefCell,
			fs, iter,
			ops::RangeInclusive,
			path::Path,
			process::Command,
			rc::Rc,
			sync::Arc,
			thread,
			time::{Duration, Instant},
		},
	};

	impl Sandbox {
		/// what the scripts that stand in for gh are written with: a list of repositories, of accounts, and what a
		/// search found
		const TOOLS: &'static str = r#"list() { owner=$1; shift; comma=; printf '['; for name in "$@"; do printf '%s{"full_name":"%s/%s","private":true,"description":null,"clone_url":"https://github.com/%s/%s.git"}' "$comma" "$owner" "$name" "$owner" "$name"; comma=,; done; echo ']'; }
named() { comma=; printf '['; for name in "$@"; do printf '%s{"login":"%s","avatar_url":null}' "$comma" "$name"; comma=,; done; echo ']'; }
found() { printf '{"total_count":%s,"items":' "$1"; shift; list "$@"; echo '}'; }"#;

		/// a script that stands in for gh, where the address that it is asked for is `$8`, and i am `me` unless the
		/// answers say something else
		fn gh(answers: &str) -> String {
			let me = r#"user) echo '{"login":"me","avatar_url":null}';;"#;
			// a wait for a file ends with the sandbox, because a script that nobody waits for anymore may look for the
			// file only when it is gone again
			let hold = Self::waits_while("[ ! -e \"$1\" ] && [ -e \"$0\" ]");
			format!("{}\nhold() {{ {hold}; }}\ncase \"$8\" in {answers} {me} esac", Self::TOOLS)
		}

		fn hosted_settings(&self) -> SettingsFile {
			SettingsFile::open(self.root().join("settings.json")).expect("settings")
		}

		/// the list in a window, as it is when it comes on screen
		fn showing<'cx>(
			&self,
			runner: Arc<Runner>,
			cx: &'cx mut TestAppContext,
		) -> (Entity<Hosted>, &'cx mut VisualTestContext) {
			cx.executor().allow_parking();
			cx.update(|cx| {
				gpui_component::init(cx);
				cx.bind_keys(Gooey::keys());
			});
			let settings = self.hosted_settings();
			let mut shown = None;
			let (_, cx) = cx.add_window_view(|window, cx| {
				let hosted = cx.new(|cx| Hosted::new(runner, settings, window, cx));
				shown = Some(hosted.clone());
				Root::new(hosted, window, cx)
			});
			let hosted = shown.expect("made with the window");
			hosted.update(cx, |hosted, cx| hosted.show(cx));
			cx.run_until_parked();
			(hosted, cx)
		}

		/// github behind a script that stands in for gh
		fn hosting<'cx>(&self, answers: &str, cx: &'cx mut TestAppContext) -> (Entity<Hosted>, &'cx mut VisualTestContext) {
			let runner = self.searching(&self.programs(Some(&Self::gh(answers))));
			self.showing(runner, cx)
		}

		/// how often github was asked for an address with these words in it
		fn asked_for(&self, words: &str) -> usize {
			let entries = self.entries().into_iter();
			entries.filter(|entry| entry.command.contains(words)).count()
		}

		/// writes down what an earlier run of the app kept: for each owner so many numbered repositories
		fn keeps(&self, account: Account, organizations: &[&str], order: HostedOrder, shelves: &[(Owner, usize)]) -> Kept {
			let shelves = shelves.iter().map(|(owner, count)| {
				let of = match owner {
					Owner::Me => account.name.as_str(),
					Owner::Organization(name) => name,
					Owner::Others => "friend",
				};
				let names = Hosted::numbered(of, 1..=*count);
				let pages = names.chunks(HostedRepository::PAGE).map(|page| {
					let page = page.iter();
					page.map(|name| HostedRepository::sample(name, None)).collect()
				});
				let mut read = Read::default();
				read.take(pages.collect(), order, true);
				(owner.clone(), read)
			});
			let organizations = organizations.iter();
			let kept =
				Kept::new(account.clone(), organizations.map(|name| Account::sample(name, None)).collect(), shelves.collect());
			kept.clone().write(&self.root().join("github.json")).expect("written");
			kept
		}

		fn kept(&self) -> Kept {
			Kept::read(&self.root().join("github.json"))
		}

		fn signal(&self, name: &str) {
			fs::write(self.root().join(name), "").expect("written");
		}
	}

	impl Kept {
		/// the names of everything that is kept, in the order of the owners that were asked for
		fn names(&self, owner: &Owner) -> Vec<&str> {
			let mut shelves = self.shelves.iter();
			let read = shelves.find(|(of, _)| of == owner).map(|(_, read)| read);
			let repositories = read.into_iter().flat_map(|read| &read.repositories);
			repositories.map(|repository| repository.name.as_str()).collect()
		}
	}

	impl Hosted {
		fn is_waiting(&self) -> bool {
			let shelves = self.shelves.values().map(|shelf| &shelf.asked);
			let search = self.search.iter().map(|search| &search.asked);
			let mut asked = shelves.chain(search).chain([&self.naming, &self.identifying]);
			asked.any(|asked| asked.asking.is_some())
		}

		fn names(&self) -> Vec<&str> {
			let listed = self.listed.iter();
			listed.map(|hosted| hosted.name.as_str()).collect()
		}

		/// the row at the upper edge of the list, and how far above that edge it begins
		fn top(&self) -> (String, Pixels) {
			let above = -self.scroll.0.borrow().base_handle.offset().y;
			let row = (above / px(Self::ROW)) as usize;
			let name = self.listed[row].name.clone();
			(name, above - px(Self::ROW) * row as f32)
		}

		fn numbered(owner: &str, numbers: RangeInclusive<usize>) -> Vec<String> {
			numbers.map(|number| format!("{owner}/{number}")).collect()
		}

		fn shown_owners(&self) -> Vec<String> {
			self.owners().map(Owner::to_string).collect()
		}

		fn until(this: &Entity<Self>, cx: &mut VisualTestContext, is_done: fn(&Self) -> bool) {
			let began = Instant::now();
			loop {
				cx.run_until_parked();
				if this.read_with(cx, |hosted, _| is_done(hosted)) {
					return;
				}
				assert!(began.elapsed() < Duration::from_secs(60), "never answered");
				thread::sleep(Duration::from_millis(5));
			}
		}

		fn settled(this: &Entity<Self>, cx: &mut VisualTestContext) {
			cx.run_until_parked();
			cx.executor().advance_clock(Self::PAUSE);
			Self::until(this, cx, |hosted| !hosted.is_waiting());
		}

		/// time enough for an answer that nobody waits for anymore
		fn linger(cx: &mut VisualTestContext) {
			for _ in 0..40 {
				cx.run_until_parked();
				thread::sleep(Duration::from_millis(10));
			}
		}

		fn choose(this: &Entity<Self>, owner: &Owner, cx: &mut VisualTestContext) {
			cx.update(|window, cx| {
				this.update(cx, |hosted, cx| hosted.pick_owner(owner.clone(), window, cx));
			});
			cx.run_until_parked();
			cx.executor().advance_clock(Self::PAUSE);
			cx.run_until_parked();
		}

		/// picks an owner, and says what is listed in that very moment
		fn pick(this: &Entity<Self>, owner: &Owner, cx: &mut VisualTestContext) -> Vec<String> {
			cx.update(|window, cx| {
				this.update(cx, |hosted, cx| {
					hosted.pick_owner(owner.clone(), window, cx);
					hosted.names().into_iter().map(String::from).collect()
				})
			})
		}

		fn write(this: &Entity<Self>, words: &'static str, cx: &mut VisualTestContext) {
			cx.update(|window, cx| {
				let field = this.read(cx).words.clone();
				field.update(cx, |field, cx| field.set_value(words, window, cx));
				// a field that is filled by the app says nothing about it
				this.update(cx, Self::settle);
			});
		}

		/// every address that i asked to clone from here on
		fn wanted(this: &Entity<Self>, cx: &mut VisualTestContext) -> Rc<RefCell<Vec<String>>> {
			let wanted = Rc::new(RefCell::new(Vec::new()));
			let heard = Rc::clone(&wanted);
			cx.update(|_, cx| {
				cx.subscribe(this, move |_, wanted: &CloneWanted, _| {
					heard.borrow_mut().push(wanted.0.clone());
				})
				.detach();
			});
			wanted
		}
	}

	fn organization(name: &str) -> Owner {
		Owner::Organization(String::from(name))
	}

	fn me() -> Account {
		Account::sample("me", None)
	}

	#[gpui::test]
	fn show_test_owners_come_in_order_and_only_what_is_mine_is_read(cx: &mut TestAppContext) {
		let sandbox = Sandbox::new();
		let answers = r#"user/orgs*) named zed Apple;; user/repos*affiliation=owner*) list me one;;"#;
		let (hosted, cx) = sandbox.hosting(answers, cx);
		Hosted::settled(&hosted, cx);
		hosted.read_with(cx, |hosted, _| {
			let owners = ["My Account", "Apple", "zed", "Shared With Me"];
			assert_eq!(hosted.shown_owners(), owners);
			assert_eq!(hosted.names(), ["me/one"]);
		});
		// who i am, my organizations and what is mine, by name unless i choose otherwise
		assert_eq!(sandbox.entries().len(), 3);
		let mine = "'user/repos?affiliation=owner&sort=full_name&direction=asc&per_page=50&page=1'";
		assert_eq!(sandbox.asked_for(mine), 1);
		assert_eq!(sandbox.asked_for(" user"), 1);
	}

	#[gpui::test]
	fn news_test_first_page_and_the_organizations_wait_in_their_places_and_no_clock_counts(cx: &mut TestAppContext) {
		let sandbox = Sandbox::new();
		let answers = r#"user/orgs*) hold named; named team;; user/repos*) hold listed; list me one;;"#;
		let (hosted, cx) = sandbox.hosting(answers, cx);
		// long enough for any clock to show
		cx.executor().advance_clock(Duration::from_secs(30));
		cx.run_until_parked();
		hosted.read_with(cx, |hosted, cx| {
			let reading = String::from("Loading your repositories\u{2026}");
			assert_eq!(hosted.news(cx), News::Waits(reading));
			assert!(hosted.names_first());
			// nothing is on screen that a look in the background could be about
			assert!(!hosted.refreshes());
		});
		let room = cx.debug_bounds("hosted list").expect("a list");
		let told = cx.debug_bounds("first page").expect("a line and a bar");
		let off = told.center() - room.center();
		assert!(off.x.abs() < px(1.) && off.y.abs() < px(1.), "{off:?}");
		// where the organizations will stand: below my account and above what is shared
		let above = cx.debug_bounds("owner My Account").expect("a row");
		let naming = cx.debug_bounds("naming").expect("a line and a bar");
		let below = cx.debug_bounds("owner Shared With Me").expect("a row");
		assert_eq!((naming.top(), naming.bottom()), (above.bottom(), below.top()));
		// the arrow keys pass over it
		cx.update(|window, cx| {
			hosted.update(cx, |hosted, cx| hosted.pick_neighbor(true, window, cx));
		});
		hosted.read_with(cx, |hosted, _| assert_eq!(hosted.owner, Owner::Others));
		sandbox.signal("named");
		Hosted::until(&hosted, cx, |hosted| !hosted.names_first());
		assert_eq!(cx.debug_bounds("naming"), None);
		let team = cx.debug_bounds("owner team").expect("a row");
		assert_eq!(team.top(), above.bottom());
		sandbox.signal("listed");
		Hosted::settled(&hosted, cx);
		assert_eq!(cx.debug_bounds("first page"), None);
	}

	#[gpui::test]
	fn read_on_test_only_the_button_brings_the_next_page_and_never_a_look_at_the_end_of_the_list(
		cx: &mut TestAppContext,
	) {
		let sandbox = Sandbox::new();
		// a push moved number 50 to the second page while the first one was read
		let answers = r#"user/orgs*) named;;
			*page=1) list me $(seq 1 50);; *page=2) hold looked; list me $(seq 50 99);;
			*page=3) list me 100;;"#;
		let (hosted, cx) = sandbox.hosting(answers, cx);
		Hosted::settled(&hosted, cx);
		let wanted = Hosted::wanted(&hosted, cx);
		// neither the last rows in sight nor a walk to them with the arrow keys reads on
		hosted.update(cx, |hosted, cx| {
			assert_eq!(hosted.listed.len(), 50);
			hosted.scroll.scroll_to_item(49, ScrollStrategy::Top);
			cx.notify();
		});
		cx.run_until_parked();
		cx.update(|window, cx| hosted.update(cx, |hosted, cx| hosted.focus(window, cx)));
		for _ in 0..49 {
			cx.simulate_keystrokes("down");
		}
		hosted.read_with(cx, |hosted, _| {
			let last = Some("https://github.com/me/50.git");
			assert_eq!(hosted.picked.as_deref(), last);
			assert!(!hosted.on_more && !hosted.is_waiting());
		});
		// one more step leads to the button, and return on it reads on
		cx.simulate_keystrokes("down");
		hosted.read_with(cx, |hosted, _| assert!(hosted.on_more && !hosted.is_waiting()));
		cx.simulate_keystrokes("enter");
		hosted.read_with(cx, |hosted, cx| {
			let more = String::from("50 repositories, and there are more");
			assert_eq!(hosted.news(cx), News::Waits(more));
		});
		// a page that is asked for is not asked for again
		cx.simulate_keystrokes("enter down enter");
		sandbox.signal("looked");
		Hosted::settled(&hosted, cx);
		assert_eq!(sandbox.asked_for("page=2"), 1);
		hosted.read_with(cx, |hosted, cx| {
			let more = String::from("99 repositories, and there are more");
			assert_eq!(hosted.news(cx), News::Listed(more, true));
			assert!(hosted.on_more);
		});
		// the way back leads to the row that was left, and the new ones stand below it
		cx.simulate_keystrokes("up");
		hosted.read_with(cx, |hosted, _| {
			let left = Some("https://github.com/me/50.git");
			assert_eq!((hosted.picked.as_deref(), hosted.on_more), (left, false));
		});
		cx.simulate_keystrokes("down");
		hosted.read_with(cx, |hosted, _| {
			let next = Some("https://github.com/me/51.git");
			assert_eq!(hosted.picked.as_deref(), next);
		});
		let button = cx.debug_bounds("load more").expect("a button");
		cx.simulate_click(button.center(), Modifiers::none());
		Hosted::settled(&hosted, cx);
		hosted.update(cx, |hosted, cx| {
			assert_eq!(hosted.names(), Hosted::numbered("me", 1..=100));
			// the last page has nothing twice, but the one before it had
			let whole = "100 repositories. Some may be missing. Reload reads them again";
			assert_eq!(hosted.news(cx), News::Listed(String::from(whole), false));
			hosted.read_on(cx);
			assert!(!hosted.is_waiting(), "there is nothing after the last page");
		});
		assert_eq!(cx.debug_bounds("load more"), None);
		assert_eq!(*wanted.borrow(), [""; 0], "return on the button clones nothing");
		assert_eq!(sandbox.asked_for("page=3"), 1);
	}

	#[gpui::test]
	fn read_on_test_button_brings_what_a_search_has_more_in_the_order_of_the_list(cx: &mut TestAppContext) {
		let sandbox = Sandbox::new();
		// github hands over what it finds in an order of its own, and every tenth one is read already
		let answers = r#"user/orgs*) named;; user/repos*) list me $(seq -f 'r%03g' 10 10 500);;
			search/*page=1) found 120 me $(seq -f 'r%03g' 495 -10 5);;
			search/*page=2) hold looked; found 120 me $(seq -f 'r%03g' 7 10 497);;
			search/*page=3) found 120 me $(seq -f 'r%03g' 801 820);;"#;
		let (hosted, cx) = sandbox.hosting(answers, cx);
		Hosted::settled(&hosted, cx);
		Hosted::write(&hosted, "R", cx);
		Hosted::settled(&hosted, cx);
		let sorted = |hosted: &Hosted| {
			let mut names = hosted.names();
			names.sort();
			names == hosted.names()
		};
		hosted.read_with(cx, |hosted, cx| {
			assert_eq!(hosted.listed.len(), 100);
			assert!(sorted(hosted), "{:?}", hosted.names());
			let more = String::from("100 repositories, and GitHub has more");
			assert_eq!(hosted.news(cx), News::Listed(more, true));
		});
		let button = cx.debug_bounds("load more").expect("a button");
		cx.simulate_click(button.center(), Modifiers::none());
		hosted.read_with(cx, |hosted, cx| {
			let more = String::from("100 repositories, and GitHub has more");
			assert_eq!(hosted.news(cx), News::Waits(more));
		});
		sandbox.signal("looked");
		Hosted::settled(&hosted, cx);
		hosted.read_with(cx, |hosted, _| {
			assert_eq!(hosted.listed.len(), 150);
			assert!(sorted(hosted), "{:?}", hosted.names());
		});
		hosted.update(cx, Hosted::read_on);
		Hosted::settled(&hosted, cx);
		hosted.update(cx, |hosted, cx| {
			assert_eq!(hosted.listed.len(), 170);
			assert!(sorted(hosted), "{:?}", hosted.names());
			// a page that is not full is the last one
			let all = String::from("170 repositories");
			assert_eq!(hosted.news(cx), News::Listed(all, false));
			hosted.read_on(cx);
			assert!(!hosted.is_waiting());
		});
		for page in ["page=1' --raw", "page=2' --raw", "page=3' --raw"] {
			assert_eq!(sandbox.asked_for(page), 1, "{page}");
		}
		assert_eq!(sandbox.asked_for("search/"), 3);
	}

	#[gpui::test]
	fn pick_owner_test_late_answer_goes_to_its_owner_and_is_kept(cx: &mut TestAppContext) {
		let sandbox = Sandbox::new();
		let answers = r#"user/orgs*) named quick slow;;
			orgs/slow/*) hold go; list slow late;;
			orgs/quick/*) list quick early;; user/repos*) list me one;;"#;
		let (hosted, cx) = sandbox.hosting(answers, cx);
		Hosted::settled(&hosted, cx);
		let (quick, slow) = (organization("quick"), organization("slow"));
		Hosted::choose(&hosted, &slow, cx);
		hosted.read_with(cx, |hosted, _| assert_eq!(hosted.names(), [""; 0]));
		Hosted::choose(&hosted, &quick, cx);
		Hosted::until(&hosted, cx, |hosted| hosted.names() == ["quick/early"]);
		sandbox.signal("go");
		Hosted::settled(&hosted, cx);
		hosted.read_with(cx, |hosted, _| assert_eq!(hosted.names(), ["quick/early"]));
		cx.update(|window, cx| {
			hosted.update(cx, |hosted, cx| {
				hosted.pick_owner(slow, window, cx);
				assert_eq!(hosted.names(), ["slow/late"], "not at once");
			});
		});
		Hosted::settled(&hosted, cx);
		assert_eq!(sandbox.asked_for("orgs/slow/"), 1);
	}

	#[gpui::test]
	fn arrange_test_similar_ones_show_only_until_github_finds_the_words_and_the_foot_says_so(cx: &mut TestAppContext) {
		let sandbox = Sandbox::new();
		let answers = r#"user/orgs*) named;; user/repos*) list me $(seq 1 49) website;;
			search/*) case "$*" in *wbesite*) found 0 me;; *) found 1 me elsewhere;; esac;;"#;
		let (hosted, cx) = sandbox.hosting(answers, cx);
		Hosted::settled(&hosted, cx);
		Hosted::write(&hosted, "wbesite", cx);
		Hosted::settled(&hosted, cx);
		hosted.read_with(cx, |hosted, cx| {
			assert_eq!(hosted.names(), ["me/website"]);
			let News::Listed(words, _) = hosted.news(cx) else { panic!("the search is over") };
			assert_eq!(words, "1 similar repository");
		});
		// github has an answer to these words, whatever it is
		Hosted::write(&hosted, "webiste", cx);
		cx.run_until_parked();
		hosted.read_with(cx, |hosted, _| assert_eq!(hosted.names(), ["me/website"]));
		Hosted::settled(&hosted, cx);
		hosted.read_with(cx, |hosted, cx| {
			assert_eq!(hosted.names(), ["me/elsewhere"]);
			let News::Listed(words, _) = hosted.news(cx) else { panic!("the search is over") };
			assert_eq!(words, "1 repository");
		});
	}

	#[gpui::test]
	fn settle_test_only_the_last_words_reach_github_and_what_is_read_narrows_at_once(cx: &mut TestAppContext) {
		let sandbox = Sandbox::new();
		let answers = r#"user/orgs*) named small;; user/repos*) list me $(seq 1 50);;
			orgs/small/*) list small 7;;
			search/*) found 60 me 7 far-7;;"#;
		let (hosted, cx) = sandbox.hosting(answers, cx);
		Hosted::settled(&hosted, cx);
		for words in ["user:x", "77", "7"] {
			Hosted::write(&hosted, words, cx);
			cx.run_until_parked();
			cx.executor().advance_clock(Hosted::PAUSE / 2);
		}
		hosted.read_with(cx, |hosted, cx| {
			let read = ["me/7", "me/17", "me/27", "me/37", "me/47"];
			assert_eq!(hosted.names(), read);
			assert!(matches!(hosted.news(cx), News::Waits(..)));
		});
		Hosted::settled(&hosted, cx);
		hosted.read_with(cx, |hosted, cx| {
			let found = ["me/7", "me/far-7", "me/17", "me/27", "me/37", "me/47"];
			assert_eq!(hosted.names(), found);
			let News::Listed(words, false) = hosted.news(cx) else {
				panic!("the search is over, and there is no next page of it")
			};
			assert!(words.contains("GitHub has more"), "{words}");
		});
		assert_eq!(sandbox.asked_for("search/"), 1);
		assert_eq!(sandbox.asked_for("'q=7 in:name,description fork:true user:@me'"), 1);
		// where everything is read there is nothing to ask for
		Hosted::write(&hosted, "", cx);
		Hosted::choose(&hosted, &organization("small"), cx);
		Hosted::settled(&hosted, cx);
		Hosted::write(&hosted, "7", cx);
		Hosted::settled(&hosted, cx);
		hosted.read_with(cx, |hosted, _| assert_eq!(hosted.names(), ["small/7"]));
		assert_eq!(sandbox.asked_for("org:small"), 0);
	}

	#[gpui::test]
	fn try_again_test_failure_keeps_what_is_there_and_breaks_no_other_owner(cx: &mut TestAppContext) {
		let sandbox = Sandbox::new();
		let answers = r#"user/orgs*) named closed open;;
			orgs/closed/*) echo 'gh: Resource protected by organization SAML enforcement. (HTTP 403)' >&2; exit 1;;
			orgs/open/*) list open door;;
			search/*) found 1 me far;;
			*page=1) list me $(seq 1 50);;
			*page=2) if [ -e go ]; then list me last; else echo 'error connecting' >&2; exit 1; fi;;"#;
		let (hosted, cx) = sandbox.hosting(answers, cx);
		Hosted::settled(&hosted, cx);
		hosted.update(cx, Hosted::read_on);
		Hosted::settled(&hosted, cx);
		hosted.update(cx, |hosted, cx| {
			assert_eq!(hosted.listed.len(), 50);
			assert!(matches!(hosted.news(cx), News::Failed(Unanswered::Failed(_))));
			// what failed is asked for again by its own button only
			hosted.read_on(cx);
			assert!(!hosted.is_waiting());
		});
		assert_eq!(cx.debug_bounds("load more"), None);
		// a search that works says nothing of the page that failed, which is still there after it
		Hosted::write(&hosted, "far", cx);
		Hosted::settled(&hosted, cx);
		hosted.read_with(cx, |hosted, cx| {
			assert_eq!(hosted.names(), ["me/far"]);
			assert!(matches!(hosted.news(cx), News::Listed(_, false)));
		});
		Hosted::write(&hosted, "", cx);
		Hosted::settled(&hosted, cx);
		hosted.read_with(cx, |hosted, cx| {
			assert!(matches!(hosted.news(cx), News::Failed(_)));
		});
		sandbox.signal("go");
		hosted.update(cx, Hosted::try_again);
		Hosted::settled(&hosted, cx);
		hosted.read_with(cx, |hosted, _| {
			assert_eq!(hosted.listed.len(), 51);
			assert_eq!(hosted.names()[50], "me/last");
		});
		// only the page that failed was asked for again
		assert_eq!(sandbox.asked_for("direction=asc&per_page=50&page=1'"), 1);
		Hosted::choose(&hosted, &organization("closed"), cx);
		Hosted::settled(&hosted, cx);
		hosted.read_with(cx, |hosted, cx| {
			assert!(matches!(hosted.news(cx), News::Failed(Unanswered::SignOn(None))));
			assert!(hosted.shut().is_none());
		});
		Hosted::choose(&hosted, &organization("open"), cx);
		Hosted::settled(&hosted, cx);
		hosted.read_with(cx, |hosted, _| assert_eq!(hosted.names(), ["open/door"]));
	}

	#[gpui::test]
	fn refresh_test_everything_is_asked_anew_while_the_old_list_stays(cx: &mut TestAppContext) {
		let sandbox = Sandbox::new();
		let answers = r#"user/orgs*) if [ -e go ]; then named team other; else named team; fi;;
			orgs/team/*) list team one;;
			user/repos*) if [ -e go ]; then list me new; else list me old; fi;;"#;
		let (hosted, cx) = sandbox.hosting(answers, cx);
		Hosted::settled(&hosted, cx);
		sandbox.signal("go");
		hosted.update(cx, |hosted, cx| {
			hosted.refresh(cx);
			assert_eq!(hosted.names(), ["me/old"]);
			let owners = ["My Account", "team", "Shared With Me"];
			assert_eq!(hosted.shown_owners(), owners);
			assert!(hosted.refreshes());
			// what is said about the list is what was said before
			let one = String::from("1 repository");
			assert_eq!(hosted.news(cx), News::Listed(one, false));
		});
		Hosted::settled(&hosted, cx);
		hosted.read_with(cx, |hosted, _| {
			assert_eq!(hosted.names(), ["me/new"]);
			let owners = ["My Account", "other", "team", "Shared With Me"];
			assert_eq!(hosted.shown_owners(), owners);
			assert!(!hosted.refreshes());
		});
		assert_eq!(sandbox.asked_for("user/orgs"), 2);
		assert_eq!(sandbox.asked_for("user/repos"), 2);
	}

	#[gpui::test]
	fn show_test_list_that_comes_on_screen_again_is_asked_about_again_but_not_twice_at_once(cx: &mut TestAppContext) {
		let sandbox = Sandbox::new();
		let answers = r#"user/orgs*) named team;; orgs/team/*) list team one;;
			user/repos*) if [ -e second ]; then hold go; list me new; else list me old; fi;;"#;
		let (hosted, cx) = sandbox.hosting(answers, cx);
		Hosted::settled(&hosted, cx);
		Hosted::choose(&hosted, &organization("team"), cx);
		Hosted::settled(&hosted, cx);
		Hosted::choose(&hosted, &Owner::Me, cx);
		Hosted::settled(&hosted, cx);
		assert_eq!(sandbox.asked_for("user/repos"), 1);
		sandbox.signal("second");
		for _ in 0..3 {
			hosted.update(cx, Hosted::show);
			cx.run_until_parked();
		}
		hosted.read_with(cx, |hosted, _| {
			assert_eq!(hosted.names(), ["me/old"]);
			assert!(hosted.refreshes());
		});
		sandbox.signal("go");
		Hosted::settled(&hosted, cx);
		hosted.read_with(cx, |hosted, _| assert_eq!(hosted.names(), ["me/new"]));
		assert_eq!(sandbox.asked_for("user/repos"), 2);
		assert_eq!(sandbox.asked_for("user/orgs"), 2);
		// the other owners are asked about when they are in sight again
		assert_eq!(sandbox.asked_for("orgs/team/"), 1);
		Hosted::choose(&hosted, &organization("team"), cx);
		Hosted::settled(&hosted, cx);
		assert_eq!(sandbox.asked_for("orgs/team/"), 2);
	}

	#[gpui::test]
	fn show_test_look_after_github_named_me_asks_for_no_list_that_is_still_on_its_way(cx: &mut TestAppContext) {
		let sandbox = Sandbox::new();
		// who i am and the organizations are answered at once, and the list only when it may come
		let answers = r#"user/orgs*) named team;;
			user/repos*) if [ -e second ]; then hold again; list me new; else hold first; list me old; fi;;"#;
		let (hosted, cx) = sandbox.hosting(answers, cx);
		for (times, go, name) in [(1, "first", "me/old"), (2, "again", "me/new")] {
			for _ in 0..3 {
				Hosted::until(&hosted, cx, |hosted| {
					let named = [&hosted.identifying, &hosted.naming];
					hosted.is_identified && named.iter().all(|asked| asked.asking.is_none())
				});
				hosted.update(cx, Hosted::show);
			}
			sandbox.signal(go);
			Hosted::settled(&hosted, cx);
			hosted.read_with(cx, |hosted, _| assert_eq!(hosted.names(), [name]));
			for words in ["user/repos", "user/orgs"] {
				assert_eq!(sandbox.asked_for(words), times, "{words}");
			}
			// the next round begins with a look at a list that is there
			sandbox.signal("second");
			if times == 1 {
				hosted.update(cx, Hosted::show);
			}
		}
	}

	#[gpui::test]
	fn show_test_answer_for_another_owner_that_does_not_come_keeps_no_list_from_being_asked_about(
		cx: &mut TestAppContext,
	) {
		let sandbox = Sandbox::new();
		let answers = r#"user/orgs*) named team;; orgs/team/*) hold go; list team one;;
			user/repos*) if [ -e second ]; then list me new; else list me old; fi;;"#;
		let (hosted, cx) = sandbox.hosting(answers, cx);
		Hosted::settled(&hosted, cx);
		Hosted::choose(&hosted, &organization("team"), cx);
		Hosted::choose(&hosted, &Owner::Me, cx);
		sandbox.signal("second");
		hosted.update(cx, Hosted::show);
		Hosted::until(&hosted, cx, |hosted| hosted.names() == ["me/new"]);
		assert!(hosted.read_with(cx, |hosted, _| hosted.is_waiting()));
	}

	#[gpui::test]
	fn open_test_what_was_kept_is_listed_at_once_and_changes_in_place_when_github_has_answered(cx: &mut TestAppContext) {
		let sandbox = Sandbox::new();
		// my picture is another one by now, which makes me nobody else
		let before = Account::sample("me", Some("https://avatars.githubusercontent.com/u/1?v=1"));
		sandbox.keeps(before, &["team"], HostedOrder::Name, &[(Owner::Me, 60)]);
		// number 1 is gone on github, and number 61 is new
		let answers = r#"user/orgs*) hold go; named team more;;
			*page=1) hold go; list me $(seq 2 51);; *page=2) list me $(seq 52 61);;"#;
		let (hosted, cx) = sandbox.hosting(answers, cx);
		Hosted::until(&hosted, cx, |hosted| hosted.is_identified);
		hosted.update(cx, |hosted, cx| {
			assert_eq!(hosted.names(), Hosted::numbered("me", 1..=60));
			let owners = ["My Account", "team", "Shared With Me"];
			assert_eq!(hosted.shown_owners(), owners);
			let all = String::from("60 repositories");
			assert_eq!(hosted.news(cx), News::Listed(all, false));
			assert!(hosted.refreshes() && !hosted.names_first());
			hosted.picked = Some(String::from("https://github.com/me/33.git"));
			hosted.scroll.scroll_to_item(30, ScrollStrategy::Top);
			cx.notify();
		});
		Hosted::write(&hosted, "me/", cx);
		cx.run_until_parked();
		cx.executor().advance_clock(Hosted::PAUSE);
		cx.run_until_parked();
		hosted.update(cx, |hosted, cx| {
			hosted.scroll.scroll_to_item(30, ScrollStrategy::Top);
			cx.notify();
		});
		cx.run_until_parked();
		// the first row in sight, which stays there though the one that is gone stood above it
		let scrolled = (String::from("me/31"), px(0.));
		assert_eq!(hosted.read_with(cx, |hosted, _| hosted.top()), scrolled);
		assert_eq!(sandbox.asked_for("page=2"), 0, "one page after the other");
		sandbox.signal("go");
		Hosted::settled(&hosted, cx);
		hosted.read_with(cx, |hosted, cx| {
			assert_eq!(hosted.names(), Hosted::numbered("me", 2..=61));
			let owners = ["My Account", "more", "team", "Shared With Me"];
			assert_eq!(hosted.shown_owners(), owners);
			let picked = Some("https://github.com/me/33.git");
			assert_eq!(hosted.picked.as_deref(), picked);
			assert_eq!(hosted.words.read(cx).value(), "me/");
			assert_eq!(hosted.top(), scrolled);
			assert!(!hosted.refreshes());
		});
		// as far as it was loaded, and each page once
		for (page, times) in [("&page=1'", 1), ("&page=2'", 1), ("&page=3'", 0)] {
			assert_eq!(sandbox.asked_for(page), times, "{page}");
		}
		let kept = sandbox.kept();
		assert_eq!(kept.names(&Owner::Me), Hosted::numbered("me", 2..=61));
		assert_eq!(kept.account, Some(me()));
	}

	#[gpui::test]
	fn arrange_test_row_in_sight_stays_where_it_is_when_a_refresh_brings_one_in_above_it(cx: &mut TestAppContext) {
		let sandbox = Sandbox::new();
		sandbox.keeps(me(), &[], HostedOrder::Name, &[(Owner::Me, 60)]);
		// a new one stands first on github by now
		let answers = r#"user/orgs*) named;;
			*page=1) hold go; list me 0 $(seq 1 49);; *page=2) list me $(seq 50 60);;"#;
		let (hosted, cx) = sandbox.hosting(answers, cx);
		Hosted::until(&hosted, cx, |hosted| hosted.is_identified);
		// in the middle of the list, with a part of the first row above the edge
		let above = px(30. * Hosted::ROW + 10.);
		hosted.update(cx, |hosted, cx| {
			let rows = &hosted.scroll.0.borrow().base_handle;
			rows.set_offset(point(px(0.), -above));
			cx.notify();
		});
		cx.run_until_parked();
		let scrolled = (String::from("me/31"), px(10.));
		assert_eq!(hosted.read_with(cx, |hosted, _| hosted.top()), scrolled);
		sandbox.signal("go");
		Hosted::settled(&hosted, cx);
		hosted.read_with(cx, |hosted, _| {
			assert_eq!(hosted.names()[..2], ["me/0", "me/1"]);
			assert_eq!(hosted.names().len(), 61);
			assert_eq!(hosted.top(), scrolled);
		});
	}

	#[gpui::test]
	fn arrange_test_list_at_its_top_shows_what_a_refresh_brings_in_first(cx: &mut TestAppContext) {
		let sandbox = Sandbox::new();
		sandbox.keeps(me(), &[], HostedOrder::Name, &[(Owner::Me, 60)]);
		let answers = r#"user/orgs*) named;;
			*page=1) hold go; list me 0 $(seq 1 49);; *page=2) list me $(seq 50 60);;"#;
		let (hosted, cx) = sandbox.hosting(answers, cx);
		Hosted::until(&hosted, cx, |hosted| hosted.is_identified);
		let top = |name: &str| (String::from(name), px(0.));
		assert_eq!(hosted.read_with(cx, |hosted, _| hosted.top()), top("me/1"));
		sandbox.signal("go");
		Hosted::settled(&hosted, cx);
		assert_eq!(hosted.read_with(cx, |hosted, _| hosted.top()), top("me/0"));
	}

	#[gpui::test]
	fn open_test_list_that_another_run_kept_is_there_before_gh_has_said_a_word(cx: &mut TestAppContext) {
		let sandbox = Sandbox::new();
		let answers = r#"user) hold go; echo '{"login":"me","avatar_url":null}';;
			user/orgs*) hold go; named team;; orgs/team/*) hold go; list team one;;
			user/repos*) hold go; list me $(seq 1 50);;"#;
		let runner = sandbox.searching(&sandbox.programs(Some(&Sandbox::gh(answers))));
		sandbox.signal("go");
		{
			let (hosted, cx) = sandbox.showing(Arc::clone(&runner), cx);
			Hosted::settled(&hosted, cx);
			Hosted::choose(&hosted, &organization("team"), cx);
			Hosted::settled(&hosted, cx);
		}
		fs::remove_file(sandbox.root().join("go")).expect("removed");
		let asked = sandbox.entries().len();
		let (hosted, cx) = sandbox.showing(runner, cx);
		hosted.read_with(cx, |hosted, cx| {
			assert_eq!(hosted.names(), Hosted::numbered("me", 1..=50));
			let owners = ["My Account", "team", "Shared With Me"];
			assert_eq!(hosted.shown_owners(), owners);
			let more = String::from("50 repositories, and there are more");
			assert_eq!(hosted.news(cx), News::Listed(more, true));
			assert!(hosted.refreshes());
		});
		// the other owner is there at once as well, and github is asked about it only now
		Hosted::choose(&hosted, &organization("team"), cx);
		hosted.read_with(cx, |hosted, _| assert_eq!(hosted.names(), ["team/one"]));
		sandbox.signal("go");
		Hosted::settled(&hosted, cx);
		let asked = sandbox.entries().len() - asked;
		assert_eq!(asked, 4, "who i am, the organizations and each owner in sight");
	}

	#[gpui::test]
	fn refresh_test_failure_leaves_the_old_list_with_a_quiet_line_and_the_disk_as_it_was(cx: &mut TestAppContext) {
		let sandbox = Sandbox::new();
		let shelves = [(Owner::Me, 50), (organization("team"), 3)];
		let kept = sandbox.keeps(me(), &["team"], HostedOrder::Name, &shelves);
		let answers = "*) echo 'error connecting to api.github.com' >&2; exit 1;;";
		let (hosted, cx) = sandbox.hosting(answers, cx);
		Hosted::settled(&hosted, cx);
		hosted.read_with(cx, |hosted, cx| {
			assert_eq!(hosted.names(), Hosted::numbered("me", 1..=50));
			let stale = "50 repositories, and there are more. Couldn't refresh this list";
			assert_eq!(hosted.news(cx), News::Listed(String::from(stale), true));
			let owners = ["My Account", "team", "Shared With Me"];
			assert_eq!(hosted.shown_owners(), owners);
			assert!(!hosted.refreshes() && hosted.shut().is_none());
		});
		Hosted::choose(&hosted, &organization("team"), cx);
		Hosted::settled(&hosted, cx);
		hosted.read_with(cx, |hosted, cx| {
			assert_eq!(hosted.names(), Hosted::numbered("team", 1..=3));
			let stale = "3 repositories. Couldn't refresh this list";
			assert_eq!(hosted.news(cx), News::Listed(String::from(stale), false));
		});
		// the next page is no part of what is there, and its failure has the button that asks again
		Hosted::choose(&hosted, &Owner::Me, cx);
		hosted.update(cx, Hosted::read_on);
		Hosted::settled(&hosted, cx);
		hosted.read_with(cx, |hosted, cx| {
			assert_eq!(hosted.listed.len(), 50);
			assert!(matches!(hosted.news(cx), News::Failed(_)));
		});
		assert_eq!(sandbox.kept(), kept);
	}

	#[gpui::test]
	fn identify_test_lists_of_another_account_are_dropped_the_moment_github_names_it(cx: &mut TestAppContext) {
		let sandbox = Sandbox::new();
		let shelves = [(Owner::Me, 50), (organization("theirs"), 3), (Owner::Others, 2)];
		let other = Account::sample("other", None);
		sandbox.keeps(other, &["theirs"], HostedOrder::Name, &shelves);
		let answers = r#"user/orgs*) hold go; named mine;; user/repos*) hold go; list me one;;"#;
		let (hosted, cx) = sandbox.hosting(answers, cx);
		Hosted::until(&hosted, cx, |hosted| hosted.is_identified);
		hosted.read_with(cx, |hosted, cx| {
			assert_eq!(hosted.names(), [""; 0]);
			assert_eq!(hosted.shown_owners(), ["My Account", "Shared With Me"]);
			let reading = String::from("Loading your repositories\u{2026}");
			assert_eq!(hosted.news(cx), News::Waits(reading));
			assert_eq!(hosted.shelves.len(), 1);
			assert!(!hosted.refreshes());
		});
		// and the disk has nothing of the other one from here on
		let kept = sandbox.kept();
		assert_eq!(kept.account, Some(me()));
		assert!(kept.organizations.is_empty(), "{kept:?}");
		let rows = kept.shelves.iter().map(|(_, read)| read.repositories.len());
		assert_eq!(rows.sum::<usize>(), 0);
		sandbox.signal("go");
		Hosted::settled(&hosted, cx);
		hosted.read_with(cx, |hosted, _| {
			assert_eq!(hosted.names(), ["me/one"]);
			assert_eq!(hosted.shown_owners(), ["My Account", "mine", "Shared With Me"]);
		});
		// what others shared with the other one is gone as well
		assert_eq!(Hosted::pick(&hosted, &Owner::Others, cx), [""; 0]);
	}

	#[gpui::test]
	fn identify_test_answer_that_comes_after_the_lists_of_the_new_account_mixes_nothing(cx: &mut TestAppContext) {
		let sandbox = Sandbox::new();
		let shelves = [(Owner::Me, 50), (organization("shared"), 3)];
		let other = Account::sample("other", None);
		let kept = sandbox.keeps(other, &["shared"], HostedOrder::Name, &shelves);
		// both accounts are in one organization, and who i am is the last thing that github says
		let answers = r#"user) hold who; echo '{"login":"me","avatar_url":null}';;
			user/orgs*) named shared;; orgs/shared/*) list shared mine;; user/repos*) list me one;;"#;
		let (hosted, cx) = sandbox.hosting(answers, cx);
		Hosted::until(&hosted, cx, |hosted| hosted.names() == ["me/one"]);
		// as long as nobody knows whose they are, nothing is written down
		assert_eq!(sandbox.kept(), kept);
		sandbox.signal("who");
		Hosted::settled(&hosted, cx);
		hosted.read_with(cx, |hosted, _| assert_eq!(hosted.names(), ["me/one"]));
		assert_eq!(sandbox.asked_for("user/repos"), 2);
		// what was kept of the organization for the other one is not shown to me
		assert_eq!(Hosted::pick(&hosted, &organization("shared"), cx), [""; 0]);
		Hosted::settled(&hosted, cx);
		hosted.read_with(cx, |hosted, _| assert_eq!(hosted.names(), ["shared/mine"]));
		let kept = sandbox.kept();
		assert_eq!(kept.account, Some(me()));
		assert_eq!(kept.names(&Owner::Me), ["me/one"]);
		assert_eq!(kept.names(&organization("shared")), ["shared/mine"]);
	}

	#[gpui::test]
	fn forget_test_organization_of_another_account_does_not_stay_in_sight(cx: &mut TestAppContext) {
		let sandbox = Sandbox::new();
		let shelves = [(Owner::Me, 2), (organization("secret"), 3)];
		let other = Account::sample("other", None);
		sandbox.keeps(other, &["secret"], HostedOrder::Name, &shelves);
		// github tells everybody what is public in an organization, also one who is no member of it
		let answers = r#"user) hold who; echo '{"login":"me","avatar_url":null}';;
			user/orgs*) named mine;; orgs/secret/*) list secret public;; user/repos*) list me one;;"#;
		let (hosted, cx) = sandbox.hosting(answers, cx);
		Hosted::choose(&hosted, &organization("secret"), cx);
		Hosted::until(&hosted, cx, |hosted| hosted.names() == ["secret/public"]);
		sandbox.signal("who");
		Hosted::settled(&hosted, cx);
		hosted.read_with(cx, |hosted, cx| {
			assert_eq!(hosted.owner, Owner::Me);
			assert_eq!(hosted.names(), ["me/one"]);
			assert_eq!(hosted.shown_owners(), ["My Account", "mine", "Shared With Me"]);
			let field = hosted.words.read(cx).presentation();
			assert_eq!(field.placeholder(), "Search My Account");
		});
		// asked for once, before anybody knew who asks
		assert_eq!(sandbox.asked_for("orgs/secret/"), 1);
		let kept = sandbox.kept();
		assert_eq!(kept.account, Some(me()));
		let owners = kept.shelves.iter().map(|(owner, _)| owner.clone());
		assert_eq!(owners.collect::<Vec<_>>(), [Owner::Me]);
		assert_eq!(kept.names(&Owner::Me), ["me/one"]);
	}

	#[gpui::test]
	fn identify_test_list_that_was_read_before_github_named_anybody_is_dropped_when_it_names_one(
		cx: &mut TestAppContext,
	) {
		let sandbox = Sandbox::new();
		// who i am is the one question that fails at first, and after another login it is the only one that
		// is answered
		let answers = r#"user) [ -e switched ] || exit 1; echo '{"login":"me","avatar_url":null}';;
			user/orgs*) [ -e switched ] && exit 1; named theirs;;
			user/repos*) [ -e switched ] && exit 1; list a hidden;;"#;
		let (hosted, cx) = sandbox.hosting(answers, cx);
		Hosted::settled(&hosted, cx);
		hosted.read_with(cx, |hosted, _| {
			assert_eq!(hosted.names(), ["a/hidden"]);
			assert_eq!(hosted.shown_owners(), ["My Account", "theirs", "Shared With Me"]);
		});
		assert_eq!(sandbox.kept(), Kept::default());
		// asked once each, because nothing was there that could be another one's
		assert_eq!(sandbox.entries().len(), 3);
		sandbox.signal("switched");
		hosted.update(cx, Hosted::refresh);
		Hosted::settled(&hosted, cx);
		hosted.read_with(cx, |hosted, _| {
			assert_eq!(hosted.names(), [""; 0]);
			assert_eq!(hosted.shown_owners(), ["My Account", "Shared With Me"]);
		});
		let kept = sandbox.kept();
		assert_eq!(kept.account, Some(me()));
		assert!(kept.organizations.is_empty(), "{kept:?}");
		let rows = kept.shelves.iter().map(|(_, read)| read.repositories.len());
		assert_eq!(rows.sum::<usize>(), 0);
	}

	#[gpui::test]
	fn open_test_list_that_was_kept_in_another_order_is_never_shown(cx: &mut TestAppContext) {
		let sandbox = Sandbox::new();
		let shelves = [(Owner::Me, 50), (organization("team"), 3)];
		sandbox.keeps(me(), &["team"], HostedOrder::Name, &shelves);
		fs::write(sandbox.root().join("settings.json"), r#"{"hosted_order":"LastPushed"}"#).expect("written");
		let answers = r#"user/orgs*) named team;; orgs/team/*) hold go; list team new;;
			user/repos*) hold go; list me pushed;;"#;
		let (hosted, cx) = sandbox.hosting(answers, cx);
		Hosted::until(&hosted, cx, |hosted| hosted.is_identified);
		hosted.read_with(cx, |hosted, cx| {
			assert_eq!(hosted.order, HostedOrder::LastPushed);
			assert_eq!(hosted.names(), [""; 0]);
			let reading = String::from("Loading your repositories\u{2026}");
			assert_eq!(hosted.news(cx), News::Waits(reading));
			// the owners stand in no order of the repositories
			let owners = ["My Account", "team", "Shared With Me"];
			assert_eq!(hosted.shown_owners(), owners);
		});
		Hosted::choose(&hosted, &organization("team"), cx);
		hosted.read_with(cx, |hosted, _| assert_eq!(hosted.names(), [""; 0]));
		sandbox.signal("go");
		Hosted::settled(&hosted, cx);
		hosted.read_with(cx, |hosted, _| assert_eq!(hosted.names(), ["team/new"]));
		let pushed = "sort=pushed&direction=desc&per_page=50&page=1";
		assert_eq!(sandbox.asked_for(pushed), 2);
		assert_eq!(sandbox.asked_for("sort=full_name"), 0);
		let kept = sandbox.kept();
		let orders = kept.shelves.iter().map(|(_, read)| read.order);
		assert_eq!(orders.collect::<Vec<_>>(), [HostedOrder::LastPushed; 2], "{kept:?}");
	}

	#[gpui::test]
	fn order_by_test_list_that_was_scrolled_starts_at_the_top_of_the_other_order(cx: &mut TestAppContext) {
		let sandbox = Sandbox::new();
		let answers = r#"user/orgs*) named;;
			user/repos*sort=pushed*) hold go; list me $(seq 50 -1 1);;
			user/repos*) list me $(seq 1 50);;"#;
		let (hosted, cx) = sandbox.hosting(answers, cx);
		Hosted::settled(&hosted, cx);
		let above = px(20. * Hosted::ROW + 10.);
		hosted.update(cx, |hosted, cx| {
			let rows = &hosted.scroll.0.borrow().base_handle;
			rows.set_offset(point(px(0.), -above));
			cx.notify();
		});
		cx.run_until_parked();
		let top = |name: &str, above: f32| (String::from(name), px(above));
		let shown = |cx: &mut VisualTestContext| hosted.read_with(cx, |hosted, _| hosted.top());
		assert_eq!(shown(cx), top("me/21", 10.));
		// the first row in sight is the thirtieth of the other order, which is no place to start reading it
		hosted.update(cx, |hosted, cx| hosted.order_by(HostedOrder::LastPushed, cx));
		sandbox.signal("go");
		Hosted::settled(&hosted, cx);
		assert_eq!(shown(cx), top("me/50", 0.));
	}

	#[gpui::test]
	fn order_by_test_old_rows_stay_until_the_answer_and_a_late_one_for_the_old_order_is_dropped(cx: &mut TestAppContext) {
		let sandbox = Sandbox::new();
		let answers = r#"user/orgs*) named team;; orgs/team/*) list team one;;
			user/repos*sort=pushed*page=1) hold go; list me $(seq 50 -1 1);;
			user/repos*sort=pushed*page=2) list me 0;;
			user/repos*sort=full_name*page=1) list me $(seq 1 50);;"#;
		let (hosted, cx) = sandbox.hosting(answers, cx);
		Hosted::settled(&hosted, cx);
		Hosted::choose(&hosted, &organization("team"), cx);
		Hosted::settled(&hosted, cx);
		Hosted::choose(&hosted, &Owner::Me, cx);
		Hosted::settled(&hosted, cx);
		let order = |hosted: &Hosted| hosted.shelves[&Owner::Me].read.order;
		hosted.update(cx, |hosted, cx| {
			hosted.order_by(HostedOrder::LastPushed, cx);
			assert_eq!(hosted.names(), Hosted::numbered("me", 1..=50));
			assert!(hosted.refreshes());
			// no page of the new order can stand below rows of the old one, so there is no button for one
			let all = String::from("50 repositories");
			assert_eq!(hosted.news(cx), News::Listed(all, false));
			hosted.read_on(cx);
		});
		cx.run_until_parked();
		hosted.update(cx, |hosted, cx| hosted.order_by(HostedOrder::Name, cx));
		Hosted::settled(&hosted, cx);
		hosted.read_with(cx, |hosted, cx| {
			assert_eq!(hosted.names(), Hosted::numbered("me", 1..=50));
			let more = String::from("50 repositories, and there are more");
			assert_eq!(hosted.news(cx), News::Listed(more, true));
		});
		// the answer for the order that i left comes now, and nobody waits for it
		sandbox.signal("go");
		Hosted::linger(cx);
		hosted.read_with(cx, |hosted, _| {
			assert_eq!(hosted.names(), Hosted::numbered("me", 1..=50));
			assert_eq!(order(hosted), HostedOrder::Name);
		});
		assert_eq!(sandbox.asked_for("sort=pushed&direction=desc&per_page=50&page=2"), 0);
		// the other owners are read anew when they are picked
		assert_eq!(sandbox.asked_for("orgs/team/"), 1);
		assert_eq!(Hosted::pick(&hosted, &organization("team"), cx), [""; 0]);
		Hosted::settled(&hosted, cx);
		assert_eq!(sandbox.asked_for("orgs/team/"), 2);
		// and in the other order the rows are the ones that github puts first there
		Hosted::choose(&hosted, &Owner::Me, cx);
		hosted.update(cx, |hosted, cx| hosted.order_by(HostedOrder::LastPushed, cx));
		Hosted::settled(&hosted, cx);
		hosted.read_with(cx, |hosted, _| {
			let pushed = (1..=50).rev().map(|number| format!("me/{number}"));
			assert_eq!(hosted.names(), pushed.collect::<Vec<_>>());
			assert_eq!(order(hosted), HostedOrder::LastPushed);
		});
		// the next page stands below every row that was there
		hosted.update(cx, Hosted::read_on);
		Hosted::settled(&hosted, cx);
		hosted.read_with(cx, |hosted, _| assert_eq!(hosted.names()[49..], ["me/1", "me/0"]));
		let kept = sandbox.kept();
		let orders = kept.shelves.iter().map(|(_, read)| read.order);
		assert_eq!(orders.collect::<Vec<_>>(), [HostedOrder::LastPushed]);
	}

	#[gpui::test]
	fn order_menu_test_choice_is_made_with_the_keyboard_and_kept_in_the_settings(cx: &mut TestAppContext) {
		let sandbox = Sandbox::new();
		let answers = r#"user/orgs*) named;; user/repos*sort=pushed*) list me pushed;;
			user/repos*) list me named;;"#;
		let runner = sandbox.searching(&sandbox.programs(Some(&Sandbox::gh(answers))));
		let shown = Shown::new(&sandbox, &runner, &[], cx);
		let hosted = shown.view.read_with(shown.cx, |view, _| view.hosted.clone());
		let view = shown.view.clone();
		shown.cx.update(|window, cx| view.update(cx, |view, cx| view.show(window, cx)));
		shown.cx.simulate_keystrokes("down");
		Hosted::settled(&hosted, shown.cx);
		hosted.read_with(shown.cx, |hosted, _| assert_eq!(hosted.names(), ["me/named"]));
		let menu = shown.cx.debug_bounds("order").expect("a menu");
		shown.cx.simulate_click(menu.center(), Modifiers::none());
		shown.cx.simulate_keystrokes("down down enter");
		Hosted::settled(&hosted, shown.cx);
		hosted.read_with(shown.cx, |hosted, _| {
			assert_eq!(hosted.order, HostedOrder::LastPushed);
			assert_eq!(hosted.names(), ["me/pushed"]);
		});
		assert_eq!(shown.file.newest().hosted_order, HostedOrder::LastPushed);
		assert!(shown.wanted.borrow().contains(&Wanted::Save));
		smol::block_on(shown.file.save()).expect("saved");
		let saved = Settings::load(&sandbox.root().join("settings.json")).expect("settings");
		assert_eq!(saved.hosted_order, HostedOrder::LastPushed);
		// the same choice again asks nothing
		let asked = sandbox.entries().len();
		shown.cx.simulate_click(menu.center(), Modifiers::none());
		shown.cx.simulate_keystrokes("down down enter");
		Hosted::linger(shown.cx);
		assert_eq!(sandbox.entries().len(), asked);
	}

	#[gpui::test]
	fn refreshing_test_line_beside_the_running_clones_stands_only_while_github_is_asked_anew(cx: &mut TestAppContext) {
		let sandbox = Sandbox::new();
		let shelves = [(Owner::Me, 3)];
		sandbox.keeps(me(), &[], HostedOrder::Name, &shelves);
		let answers = r#"user/orgs*) named;; user/repos*) hold go; list me 1 2 3;;"#;
		let runner = sandbox.searching(&sandbox.programs(Some(&Sandbox::gh(answers))));
		let shown = Shown::new(&sandbox, &runner, &[], cx);
		let hosted = shown.view.read_with(shown.cx, |view, _| view.hosted.clone());
		assert_eq!(shown.cx.debug_bounds("refreshing github"), None);
		let view = shown.view.clone();
		shown.cx.update(|window, cx| view.update(cx, |view, cx| view.show(window, cx)));
		shown.cx.simulate_keystrokes("down");
		shown.view.read_with(shown.cx, |view, _| {
			assert_eq!(view.picked, Some(Picked::GitHub));
		});
		Hosted::until(&hosted, shown.cx, |hosted| hosted.is_identified);
		let line = shown.cx.debug_bounds("refreshing github").expect("a line");
		let list = shown.cx.debug_bounds("hosted list").expect("a list");
		assert!(line.right() <= list.left(), "{line:?} {list:?}");
		sandbox.signal("go");
		Hosted::settled(&hosted, shown.cx);
		ActivityPanel::settle(shown.cx);
		assert_eq!(shown.cx.debug_bounds("refreshing github"), None);
	}

	#[gpui::test]
	fn owner_row_test_only_pictures_of_github_are_fetched_and_every_row_is_as_high_as_one(cx: &mut TestAppContext) {
		let sandbox = Sandbox::new();
		let pictures = "https://avatars.githubusercontent.com/u";
		let answers = format!(
			r#"user) echo '{{"login":"me","avatar_url":"{pictures}/1?v=4"}}';;
			user/orgs*) echo '[{{"login":"good","avatar_url":"{pictures}/2?v=4"}},{{"login":"elsewhere","avatar_url":"https://example.org/3.png"}},{{"login":"plain","avatar_url":"http://avatars.githubusercontent.com/u/4"}},{{"login":"none","avatar_url":null}}]';;
			user/repos*) list me one;;"#
		);
		let icon = Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/icon.png");
		let made = Command::new("sips")
			.args(["--resampleHeightWidth", "60", "60"])
			.args([&icon, Path::new("--out"), &sandbox.root().join("picture")])
			.output();
		assert!(made.expect("sips runs").status.success());
		// the search path of this runner has nothing but gh
		sandbox.set_curl(
			r#"PATH=/bin:/usr/bin
while [ "$1" != --output ]; do shift; done
cd "$(dirname "$0")"
cp picture "$2""#,
		);
		let (hosted, cx) = sandbox.hosting(&answers, cx);
		Hosted::settled(&hosted, cx);
		let began = Instant::now();
		while sandbox.kept_avatars().len() < 2 {
			assert!(began.elapsed() < Duration::from_secs(30), "no picture");
			cx.run_until_parked();
			thread::sleep(Duration::from_millis(5));
		}
		Hosted::linger(cx);
		let entries = sandbox.entries().into_iter();
		let fetched = entries.filter(|entry| entry.command.starts_with("curl "));
		let fetched = fetched.map(|entry| {
			let (_, address) = entry.command.rsplit_once(' ').expect("an address");
			String::from(address.trim_matches('\''))
		});
		let mut fetched = fetched.collect::<Vec<_>>();
		fetched.sort();
		// in the size of a sharp screen, each once, and from nowhere else
		assert_eq!(fetched, [format!("{pictures}/1?v=4&s=60"), format!("{pictures}/2?v=4&s=60")]);
		// the rows are as high as a picture needs, with or without one, so nothing moves when one comes
		let rows = ["My Account", "elsewhere", "good", "none", "plain", "Shared With Me"]
			.map(|name| cx.debug_bounds(format!("owner {name}").leak()).expect("a row"));
		for (above, below) in iter::zip(&rows, &rows[1..]) {
			assert_eq!(above.size.height, px(38.));
			assert_eq!((above.bottom(), above.size), (below.top(), below.size));
		}
		// they are kept with the list, where the next start finds them at once
		let kept = sandbox.kept();
		let account = kept.account.as_ref().and_then(Account::picture);
		assert_eq!(account, Some(format!("{pictures}/1?v=4&s=60")));
		let kept = kept.organizations.iter().map(Account::picture);
		assert_eq!(kept.collect::<Vec<_>>(), [None, Some(format!("{pictures}/2?v=4&s=60")), None, None]);
	}

	#[gpui::test]
	fn row_test_private_has_the_label_of_the_history_in_the_middle_of_a_row_without_description(cx: &mut TestAppContext) {
		let sandbox = Sandbox::new();
		let answers = r#"user/orgs*) named;; user/repos*) echo '[{"full_name":"me/open","private":false,"description":"An open one","clone_url":"https://github.com/me/open.git"},{"full_name":"me/secret","private":true,"description":"  ","clone_url":"https://github.com/me/secret.git"}]';;"#;
		let (hosted, cx) = sandbox.hosting(answers, cx);
		Hosted::settled(&hosted, cx);
		let label = cx.debug_bounds("badge Private").expect("a label");
		let (open, secret) =
			(cx.debug_bounds("hosted me/open").expect("a row"), cx.debug_bounds("hosted me/secret").expect("a row"));
		assert!(secret.contains(&label.center()) && !open.contains(&label.center()));
		let off = label.center().y - secret.center().y;
		assert!(off.abs() <= px(1.), "{label:?} in {secret:?}");
		// and it is as wide as its word, however narrow the window is
		let whole = label.size.width;
		cx.simulate_resize(size(px(520.), px(400.)));
		cx.run_until_parked();
		let label = cx.debug_bounds("badge Private").expect("a label");
		assert_eq!(label.size.width, whole);
	}

	#[gpui::test]
	fn repositories_list_test_last_row_can_be_scrolled_away_from_the_foot_as_the_end_of_every_other_list(
		cx: &mut TestAppContext,
	) {
		let sandbox = Sandbox::new();
		// more rows than the window shows at once
		let answers = "user/orgs*) named;; user/repos*) list me $(seq 1 49);;";
		let (hosted, cx) = sandbox.hosting(answers, cx);
		Hosted::settled(&hosted, cx);
		let first = cx.debug_bounds("hosted me/1").expect("the first row");
		assert_eq!(cx.debug_bounds("hosted me/49"), None);
		for (touch_phase, height) in [(TouchPhase::Started, 0.), (TouchPhase::Moved, -100_000.), (TouchPhase::Ended, 0.)] {
			cx.simulate_event(ScrollEvent {
				position: first.center(),
				delta: ScrollDelta::Pixels(point(px(0.), px(height))),
				touch_phase,
				..ScrollEvent::default()
			});
			cx.run_until_parked();
		}
		// what went too far has come back by then
		for _ in 0..200 {
			cx.executor().advance_clock(Duration::from_millis(16));
			cx.update(|window, _| window.refresh());
			cx.run_until_parked();
		}
		let last = cx.debug_bounds("hosted me/49").expect("the last row");
		let list = cx.debug_bounds("hosted list").expect("the list");
		let below = list.bottom() - last.bottom();
		assert!(below >= px(Gooey::ROOM) - px(1.) && below <= px(Gooey::ROOM) + px(12.), "{below:?}");
	}

	#[gpui::test]
	fn arrange_test_shared_ones_of_my_organizations_are_left_out_and_full_pages_of_them_passed(cx: &mut TestAppContext) {
		let sandbox = Sandbox::new();
		let answers = r#"user/orgs*) named team;;
			*collaborator*page=1) list team $(seq 1 50);; *collaborator*page=2) list friend one;;
			user/repos*) list me one;;"#;
		let (hosted, cx) = sandbox.hosting(answers, cx);
		Hosted::settled(&hosted, cx);
		Hosted::choose(&hosted, &Owner::Others, cx);
		Hosted::settled(&hosted, cx);
		hosted.read_with(cx, |hosted, _| assert_eq!(hosted.names(), ["friend/one"]));
	}

	#[gpui::test]
	fn focus_test_keys_alone_lead_from_my_list_to_a_clone(cx: &mut TestAppContext) {
		let answers = r#"user/orgs*) named team;; orgs/*) list team three;; user/repos*) list me one two;;"#;
		let sandbox = Sandbox::new();
		let runner = sandbox.searching(&sandbox.programs(Some(&Sandbox::gh(answers))));
		let shown = Shown::new(&sandbox, &runner, &[], cx);
		let hosted = shown.view.read_with(shown.cx, |view, _| view.hosted.clone());
		let asked = Rc::new(RefCell::new(None));
		let heard = Rc::clone(&asked);
		let view = shown.view.clone();
		shown.cx.update(|window, cx| {
			cx.subscribe(&hosted, move |_, wanted: &CloneWanted, _| {
				heard.replace(Some(wanted.0.clone()));
			})
			.detach();
			view.update(cx, |view, cx| view.show(window, cx));
		});
		shown.cx.simulate_keystrokes("down");
		shown.view.read_with(shown.cx, |view, _| {
			assert_eq!(view.picked, Some(Picked::GitHub));
		});
		Hosted::settled(&hosted, shown.cx);
		shown.cx.simulate_keystrokes("enter down enter");
		let two = String::from("https://github.com/me/two.git");
		assert_eq!(asked.take(), Some(two));
		// out of the search field return goes on to what was found
		let words = hosted.read_with(shown.cx, |hosted, _| hosted.words.clone());
		shown.cx.simulate_keystrokes("escape");
		shown.cx.update(|window, cx| {
			words.update(cx, |words, cx| words.focus(window, cx));
		});
		shown.cx.simulate_input("one");
		shown.cx.simulate_keystrokes("enter");
		assert_eq!(asked.take(), None);
		shown.cx.simulate_keystrokes("enter");
		let one = String::from("https://github.com/me/one.git");
		assert_eq!(asked.take(), Some(one));
		// to the left stand the owners, and to the right what the picked one has
		shown.cx.simulate_keystrokes("escape");
		shown.cx.update(|window, cx| {
			words.update(cx, |words, cx| words.set_value("", window, cx));
		});
		shown.cx.simulate_keystrokes("left down");
		Hosted::settled(&hosted, shown.cx);
		shown.cx.simulate_keystrokes("right enter");
		let three = String::from("https://github.com/team/three.git");
		assert_eq!(asked.take(), Some(three));
	}

	#[gpui::test]
	fn show_test_missing_gh_and_a_lost_login_each_name_their_command(cx: &mut TestAppContext) {
		let logged_out = "echo 'To get started with GitHub CLI, please run:  gh auth login' >&2; exit 4";
		let listed = Sandbox::gh("user/orgs*) named;; user/repos*) list me one;;");
		for (gh, expected) in [
			(None, Some("brew install gh")),
			(Some(logged_out), Some("gh auth login --hostname github.com")),
			(Some(listed.as_str()), None),
		] {
			let sandbox = Sandbox::new();
			let runner = sandbox.searching(&sandbox.programs(gh));
			let (hosted, cx) = sandbox.showing(runner, cx);
			Hosted::settled(&hosted, cx);
			hosted.read_with(cx, |hosted, _| {
				assert_eq!(hosted.shut().and_then(Unanswered::remedy), expected);
				let count = if expected.is_none() { 1 } else { 0 };
				assert_eq!(hosted.listed.len(), count);
			});
		}
	}

	#[gpui::test]
	fn refresh_test_search_still_finds_what_was_read_before_from_a_later_page(cx: &mut TestAppContext) {
		let sandbox = Sandbox::new();
		let answers = r#"user/orgs*) named;; search/*) found 1 me far;;
			*page=1) list me $(seq 1 50);; *page=2) list me far;;"#;
		let (hosted, cx) = sandbox.hosting(answers, cx);
		Hosted::settled(&hosted, cx);
		hosted.update(cx, Hosted::read_on);
		Hosted::settled(&hosted, cx);
		Hosted::write(&hosted, "far", cx);
		Hosted::settled(&hosted, cx);
		hosted.read_with(cx, |hosted, _| assert_eq!(hosted.names(), ["me/far"]));
		// both pages are read anew, and the row of the second one never leaves the list meanwhile
		hosted.update(cx, |hosted, cx| {
			hosted.refresh(cx);
			assert_eq!(hosted.names(), ["me/far"]);
		});
		Hosted::settled(&hosted, cx);
		hosted.read_with(cx, |hosted, _| assert_eq!(hosted.names(), ["me/far"]));
		assert_eq!(sandbox.asked_for("page=2"), 2);
	}

	#[gpui::test]
	fn refresh_test_what_a_search_found_beyond_the_pages_stays_until_it_is_found_anew(cx: &mut TestAppContext) {
		let sandbox = Sandbox::new();
		let answers = r#"user/orgs*) named;; user/repos*) list me $(seq 1 50);;
			search/*) if [ -e second ]; then hold go; found 1 me far-new; else found 1 me far; fi;;"#;
		let (hosted, cx) = sandbox.hosting(answers, cx);
		Hosted::settled(&hosted, cx);
		Hosted::write(&hosted, "far", cx);
		Hosted::settled(&hosted, cx);
		sandbox.signal("second");
		hosted.update(cx, Hosted::refresh);
		Hosted::until(&hosted, cx, |hosted| hosted.shelves.values().all(|shelf| shelf.asked.asking.is_none()));
		hosted.read_with(cx, |hosted, cx| {
			assert_eq!(hosted.names(), ["me/far"]);
			let one = String::from("1 repository");
			assert_eq!(hosted.news(cx), News::Listed(one, false));
			assert!(hosted.refreshes());
		});
		sandbox.signal("go");
		Hosted::settled(&hosted, cx);
		hosted.read_with(cx, |hosted, _| assert_eq!(hosted.names(), ["me/far-new"]));
	}

	#[gpui::test]
	fn settle_test_repository_that_moved_to_the_first_page_between_two_answers_is_found(cx: &mut TestAppContext) {
		let sandbox = Sandbox::new();
		// a push to number 75 puts it before all others, after the first page was read and before the second one
		let answers = r#"user/orgs*) named;; search/*) found 1 me 75;;
			*page=1) if [ -e pushed ]; then list me 75 $(seq 1 49); else list me $(seq 1 50); fi;;
			*page=2) list me $(seq 50 74) $(seq 76 80);;"#;
		let (hosted, cx) = sandbox.hosting(answers, cx);
		Hosted::settled(&hosted, cx);
		sandbox.signal("pushed");
		hosted.update(cx, Hosted::read_on);
		Hosted::settled(&hosted, cx);
		Hosted::write(&hosted, "75", cx);
		Hosted::settled(&hosted, cx);
		hosted.read_with(cx, |hosted, _| assert_eq!(hosted.names(), ["me/75"]));
	}

	#[gpui::test]
	fn refresh_test_gh_that_hangs_can_be_asked_again(cx: &mut TestAppContext) {
		let sandbox = Sandbox::new();
		// the second question never gets an answer, and its script ends with the sandbox
		let answers = format!(
			"user/orgs*) named;; user/repos*) if [ -e answered ] && [ ! -e hangs ]; then touch hangs; {}; fi; touch answered; list me one;;",
			Sandbox::waits_while("[ -e hangs ]")
		);
		let (hosted, cx) = sandbox.hosting(&answers, cx);
		Hosted::settled(&hosted, cx);
		let reload = |cx: &mut VisualTestContext| {
			cx.run_until_parked();
			let width = cx.update(|window, _| window.bounds().size.width);
			cx.simulate_click(point(width - px(40.), px(20.)), Modifiers::none());
			cx.run_until_parked();
		};
		let asks = |cx: &mut VisualTestContext, count: usize| {
			let began = Instant::now();
			while sandbox.asked_for("user/repos") < count {
				assert!(began.elapsed() < Duration::from_secs(30), "github is not asked again, question {count}");
				cx.run_until_parked();
				thread::sleep(Duration::from_millis(5));
			}
		};
		reload(cx);
		asks(cx, 2);
		cx.executor().advance_clock(Duration::from_secs(300));
		reload(cx);
		asks(cx, 3);
	}

	#[gpui::test]
	fn refresh_test_words_typed_before_the_first_page_is_back_reach_github(cx: &mut TestAppContext) {
		let sandbox = Sandbox::new();
		let answers = r#"user/orgs*) named;; search/*) found 1 me far;; *page=2) list me far;;
			*page=1) if [ -e slow ]; then hold go; fi; list me $(seq 1 50);;"#;
		let (hosted, cx) = sandbox.hosting(answers, cx);
		Hosted::settled(&hosted, cx);
		hosted.update(cx, Hosted::read_on);
		Hosted::settled(&hosted, cx);
		sandbox.signal("slow");
		hosted.update(cx, Hosted::refresh);
		Hosted::write(&hosted, "far", cx);
		cx.run_until_parked();
		cx.executor().advance_clock(Hosted::PAUSE);
		cx.run_until_parked();
		sandbox.signal("go");
		Hosted::settled(&hosted, cx);
		hosted.read_with(cx, |hosted, _| assert_eq!(hosted.names(), ["me/far"]));
	}

	#[gpui::test]
	fn refresh_test_organizations_that_hang_are_asked_for_again(cx: &mut TestAppContext) {
		let sandbox = Sandbox::new();
		// the first question never gets an answer, and its script ends with the sandbox
		let answers = format!(
			"user/orgs*) if [ -e hangs ]; then named team; else touch hangs; {}; fi;;
			user/repos*) hold hangs; list me one;;",
			Sandbox::waits_while("[ -e hangs ]")
		);
		let (hosted, cx) = sandbox.hosting(&answers, cx);
		Hosted::until(&hosted, cx, |hosted| hosted.names() == ["me/one"]);
		hosted.update(cx, Hosted::refresh);
		Hosted::settled(&hosted, cx);
		hosted.read_with(cx, |hosted, _| {
			assert_eq!(hosted.organizations, [organization("team")]);
		});
	}

	#[gpui::test]
	fn news_test_list_that_moved_while_it_was_read_is_not_called_complete(cx: &mut TestAppContext) {
		let sandbox = Sandbox::new();
		// the last page has nothing twice, but the one before it had, and github can't search what others share
		let answers = r#"user/orgs*) named;; *affiliation=owner*) list me one;;
			*page=1) list friend $(seq 1 50);; *page=2) list friend $(seq 50 99);; *page=3) list friend 100;;"#;
		let (hosted, cx) = sandbox.hosting(answers, cx);
		Hosted::settled(&hosted, cx);
		Hosted::choose(&hosted, &Owner::Others, cx);
		Hosted::settled(&hosted, cx);
		for _ in 0..2 {
			hosted.update(cx, Hosted::read_on);
			Hosted::settled(&hosted, cx);
		}
		hosted.read_with(cx, |hosted, cx| {
			let News::Listed(words, false) = hosted.news(cx) else { panic!("there is nothing after the last page") };
			assert_eq!(words, "100 repositories. Some may be missing. Reload reads them again");
		});
	}

	#[gpui::test]
	fn order_by_test_words_in_the_search_still_find_what_stood_on_a_page_that_is_read_no_more(cx: &mut TestAppContext) {
		let sandbox = Sandbox::new();
		let answers = r#"user/orgs*) named;; search/*) found 1 me far;;
			*page=1) list me $(seq 1 50);; *page=2) list me far;;"#;
		let (hosted, cx) = sandbox.hosting(answers, cx);
		Hosted::settled(&hosted, cx);
		hosted.update(cx, Hosted::read_on);
		Hosted::settled(&hosted, cx);
		// everything is read, so there was nothing to ask github for
		Hosted::write(&hosted, "far", cx);
		Hosted::settled(&hosted, cx);
		hosted.read_with(cx, |hosted, _| assert_eq!(hosted.names(), ["me/far"]));
		// the other order starts again with the first page alone
		hosted.update(cx, |hosted, cx| hosted.order_by(HostedOrder::LastPushed, cx));
		Hosted::settled(&hosted, cx);
		hosted.read_with(cx, |hosted, _| assert_eq!(hosted.names(), ["me/far"]));
	}

	#[gpui::test]
	fn refresh_test_words_in_the_search_reach_github_when_the_list_got_longer_than_a_page(cx: &mut TestAppContext) {
		let sandbox = Sandbox::new();
		sandbox.keeps(me(), &[], HostedOrder::Name, &[(Owner::Me, 49)]);
		let answers = r#"user/orgs*) named;; search/*) found 1 me far;;
			user/repos*) hold go; list me $(seq 1 50);;"#;
		let (hosted, cx) = sandbox.hosting(answers, cx);
		Hosted::write(&hosted, "far", cx);
		cx.run_until_parked();
		cx.executor().advance_clock(Hosted::PAUSE);
		cx.run_until_parked();
		sandbox.signal("go");
		Hosted::settled(&hosted, cx);
		hosted.read_with(cx, |hosted, _| assert_eq!(hosted.names(), ["me/far"]));
	}

	#[gpui::test]
	fn read_on_test_click_right_after_an_owner_is_picked_leaves_no_kept_row_that_is_gone(cx: &mut TestAppContext) {
		let sandbox = Sandbox::new();
		let shelves = [(Owner::Me, 1), (organization("team"), 50)];
		sandbox.keeps(me(), &["team"], HostedOrder::Name, &shelves);
		// number 1 is gone on github
		let answers = r#"user/orgs*) named team;; user/repos*) list me 1;;
			orgs/team/*page=1) list team $(seq 2 51);; orgs/team/*page=2) list team 52;;"#;
		let (hosted, cx) = sandbox.hosting(answers, cx);
		Hosted::settled(&hosted, cx);
		// the button is there at once with the kept rows, before the pause after the pick is over
		Hosted::pick(&hosted, &organization("team"), cx);
		cx.run_until_parked();
		let button = cx.debug_bounds("load more").expect("a button");
		cx.simulate_click(button.center(), Modifiers::none());
		Hosted::settled(&hosted, cx);
		hosted.read_with(cx, |hosted, _| {
			assert_eq!(hosted.names(), Hosted::numbered("team", 2..=52));
		});
	}

	#[gpui::test]
	fn try_again_test_refresh_that_a_click_made_longer_is_asked_for_as_a_whole(cx: &mut TestAppContext) {
		let sandbox = Sandbox::new();
		sandbox.keeps(me(), &[], HostedOrder::Name, &[(Owner::Me, 50)]);
		// number 1 is gone on github, and the second page fails once
		let answers = r#"user/orgs*) named;; *page=1) hold go; list me $(seq 2 51);;
			*page=2) if [ -e works ]; then list me 52; else echo 'error connecting' >&2; exit 1; fi;;"#;
		let (hosted, cx) = sandbox.hosting(answers, cx);
		hosted.update(cx, |hosted, cx| {
			assert!(hosted.refreshes());
			hosted.read_on(cx);
		});
		sandbox.signal("go");
		Hosted::settled(&hosted, cx);
		hosted.read_with(cx, |hosted, cx| {
			assert!(matches!(hosted.news(cx), News::Failed(_)));
		});
		sandbox.signal("works");
		hosted.update(cx, Hosted::try_again);
		Hosted::settled(&hosted, cx);
		hosted.read_with(cx, |hosted, _| {
			assert_eq!(hosted.names(), Hosted::numbered("me", 2..=52));
		});
	}

	#[gpui::test]
	fn read_on_test_page_of_another_account_joins_no_list_of_the_first_one(cx: &mut TestAppContext) {
		let sandbox = Sandbox::new();
		// gh is logged in to another account while the app runs, and nothing is reloaded
		let answers = r#"user) if [ -e switched ]; then echo '{"login":"other","avatar_url":null}'; else echo '{"login":"me","avatar_url":null}'; fi;;
			user/orgs*) named;;
			*page=1) if [ -e switched ]; then list other $(seq 1 50); else list me $(seq 1 50); fi;;
			*page=2) if [ -e switched ]; then list other 51; else list me 51; fi;;"#;
		let (hosted, cx) = sandbox.hosting(answers, cx);
		Hosted::settled(&hosted, cx);
		sandbox.signal("switched");
		hosted.update(cx, Hosted::read_on);
		Hosted::settled(&hosted, cx);
		hosted.read_with(cx, |hosted, _| {
			let mine = hosted.names().iter().any(|name| name.starts_with("me/"));
			let theirs = hosted.names().iter().any(|name| name.starts_with("other/"));
			assert!(!(mine && theirs), "{:?}", hosted.names());
		});
		let kept = sandbox.kept();
		let names = kept.names(&Owner::Me);
		let account = kept.account.as_ref().map(|account| format!("{}/", account.name));
		let account = account.unwrap_or_default();
		assert!(names.iter().all(|name| name.starts_with(&account)), "{account} {names:?}");
	}

	#[gpui::test]
	fn refresh_test_logged_out_shows_no_private_name_of_the_account_that_was_logged_in(cx: &mut TestAppContext) {
		let sandbox = Sandbox::new();
		let shelves = [(Owner::Me, 3), (organization("team"), 3)];
		sandbox.keeps(me(), &["team"], HostedOrder::Name, &shelves);
		let answers = "*) echo 'To get started with GitHub CLI, please run:  gh auth login' >&2; exit 4;;";
		let (hosted, cx) = sandbox.hosting(answers, cx);
		Hosted::settled(&hosted, cx);
		hosted.read_with(cx, |hosted, _| assert_eq!(hosted.names(), [""; 0]));
	}

	#[gpui::test]
	fn lock_out_test_login_lost_while_the_app_runs_leaves_nothing_in_sight_or_on_the_disk(cx: &mut TestAppContext) {
		let sandbox = Sandbox::new();
		let out = "[ -e out ] && { echo 'To get started with GitHub CLI, please run:  gh auth login' >&2; exit 4; }";
		let answers = format!(
			r#"user) {out}; echo '{{"login":"me","avatar_url":null}}';; user/orgs*) {out}; named team;;
			*page=1) {out}; list me $(seq 1 50);; *page=2) {out}; list me 51;;"#
		);
		let (hosted, cx) = sandbox.hosting(&answers, cx);
		Hosted::settled(&hosted, cx);
		assert_eq!(sandbox.kept().names(&Owner::Me).len(), 50);
		// the organizations were answered with a login, and only the next page finds out that it is gone
		sandbox.signal("out");
		hosted.update(cx, Hosted::read_on);
		Hosted::settled(&hosted, cx);
		hosted.read_with(cx, |hosted, _| {
			assert_eq!(hosted.names(), [""; 0]);
			assert_eq!(hosted.shown_owners(), ["My Account", "Shared With Me"]);
			let remedy = hosted.shut().and_then(Unanswered::remedy);
			assert_eq!(remedy, Some("gh auth login --hostname github.com"));
		});
		// the next start has nothing to show before gh has said who is logged in
		assert!(!sandbox.root().join("github.json").exists());
		fs::remove_file(sandbox.root().join("out")).expect("removed");
		hosted.update(cx, Hosted::refresh);
		Hosted::settled(&hosted, cx);
		hosted.read_with(cx, |hosted, _| {
			assert_eq!(hosted.names(), Hosted::numbered("me", 1..=50));
			assert_eq!(hosted.shown_owners(), ["My Account", "team", "Shared With Me"]);
			assert!(hosted.shut().is_none());
		});
		assert_eq!(sandbox.kept().names(&Owner::Me).len(), 50);
	}

	#[gpui::test]
	fn ask_test_reload_after_a_login_in_terminal_ends_the_warning_that_the_app_started_with(cx: &mut TestAppContext) {
		let sandbox = Sandbox::new();
		let out = "[ -e out ] && { echo 'To get started with GitHub CLI, please run:  gh auth login' >&2; exit 4; }";
		let answers = format!(
			r#"user) {out}; echo '{{"login":"me","avatar_url":null}}';; user/orgs*) {out}; named;;
			*) {out}; list me one;;"#
		);
		sandbox.signal("out");
		// gh was missing when the app started, and is installed by the time the list is looked at
		cx.update(|cx| GhWarning::hear(&Err::<(), _>(Unanswered::Missing), cx));
		let (hosted, cx) = sandbox.hosting(&answers, cx);
		Hosted::settled(&hosted, cx);
		let warned = cx.update(|_, cx| cx.global::<GhWarning>().clone());
		let GhWarning::Shown(Unanswered::LoggedOut(_)) = warned else { panic!("the warning still says {warned:?}") };
		fs::remove_file(sandbox.root().join("out")).expect("removed");
		hosted.update(cx, Hosted::refresh);
		Hosted::settled(&hosted, cx);
		hosted.read_with(cx, |hosted, _| assert_eq!(hosted.names(), ["me/one"]));
		assert_eq!(cx.update(|_, cx| cx.global::<GhWarning>().clone()), GhWarning::Quiet);
	}

	#[gpui::test]
	fn read_test_organization_that_is_looked_at_first_after_another_login_is_kept_for_nobody_else(
		cx: &mut TestAppContext,
	) {
		let sandbox = Sandbox::new();
		// gh is logged in to another account while the app runs, and both are in one organization
		let answers = r#"user) if [ -e switched ]; then echo '{"login":"other","avatar_url":null}'; else echo '{"login":"me","avatar_url":null}'; fi;;
			user/orgs*) if [ -e switched ]; then named team theirs; else named team; fi;;
			orgs/team/*) list team for-other;;
			user/repos*) if [ -e switched ]; then list other one; else list me one; fi;;"#;
		let (hosted, cx) = sandbox.hosting(answers, cx);
		Hosted::settled(&hosted, cx);
		sandbox.signal("switched");
		Hosted::choose(&hosted, &organization("team"), cx);
		Hosted::settled(&hosted, cx);
		hosted.read_with(cx, |hosted, _| {
			assert_eq!(hosted.account, Some(Account::sample("other", None)));
			assert_eq!(hosted.owner, Owner::Me);
			assert_eq!(hosted.names(), ["other/one"]);
			let owners = ["My Account", "team", "theirs", "Shared With Me"];
			assert_eq!(hosted.shown_owners(), owners);
		});
		// what the organization shows the other one was never written under my name
		let kept = sandbox.kept();
		assert_eq!(kept.account, Some(Account::sample("other", None)));
		assert_eq!(kept.names(&Owner::Me), ["other/one"]);
		assert_eq!(kept.names(&organization("team")), [""; 0]);
	}

	#[gpui::test]
	fn find_test_what_github_finds_for_another_login_joins_no_list_of_the_first_one(cx: &mut TestAppContext) {
		let sandbox = Sandbox::new();
		let answers = r#"user) if [ -e switched ]; then echo '{"login":"other","avatar_url":null}'; else echo '{"login":"me","avatar_url":null}'; fi;;
			user/orgs*) named;; search/*) found 1 other far-9;;
			user/repos*) if [ -e switched ]; then list other $(seq 1 50); else list me $(seq 1 50); fi;;"#;
		let (hosted, cx) = sandbox.hosting(answers, cx);
		Hosted::settled(&hosted, cx);
		sandbox.signal("switched");
		Hosted::write(&hosted, "9", cx);
		Hosted::settled(&hosted, cx);
		hosted.read_with(cx, |hosted, _| {
			let found = ["other/9", "other/far-9", "other/19", "other/29", "other/39", "other/49"];
			assert_eq!(hosted.names(), found);
		});
		assert_eq!(sandbox.kept().account, Some(Account::sample("other", None)));
	}

	#[gpui::test]
	fn read_on_test_page_after_a_refresh_that_failed_joins_no_rows_that_were_not_asked_about_again(
		cx: &mut TestAppContext,
	) {
		let sandbox = Sandbox::new();
		sandbox.keeps(me(), &[], HostedOrder::Name, &[(Owner::Me, 50)]);
		// number 1 is gone on github, which the first page can't say before the network is back
		let answers = r#"user/orgs*) named;; *page=2) list me 52;;
			*page=1) if [ -e works ]; then list me $(seq 2 51); else echo 'error connecting' >&2; exit 1; fi;;"#;
		let (hosted, cx) = sandbox.hosting(answers, cx);
		Hosted::settled(&hosted, cx);
		hosted.read_with(cx, |hosted, cx| {
			let stale = "50 repositories, and there are more. Couldn't refresh this list";
			assert_eq!(hosted.news(cx), News::Listed(String::from(stale), true));
		});
		sandbox.signal("works");
		hosted.update(cx, Hosted::read_on);
		Hosted::settled(&hosted, cx);
		hosted.read_with(cx, |hosted, cx| {
			assert_eq!(hosted.names(), Hosted::numbered("me", 2..=52));
			let all = String::from("51 repositories");
			assert_eq!(hosted.news(cx), News::Listed(all, false));
		});
		assert_eq!(sandbox.kept().names(&Owner::Me), Hosted::numbered("me", 2..=52));
	}

	#[gpui::test]
	fn select_neighbor_test_button_below_a_list_without_a_row_is_reached_with_the_keyboard(cx: &mut TestAppContext) {
		let sandbox = Sandbox::new();
		let answers = r#"user/orgs*) named;; *affiliation=owner*) list me one;;
			*page=1) list friend $(seq 1 50);; *page=2) list friend far;;"#;
		let (hosted, cx) = sandbox.hosting(answers, cx);
		Hosted::settled(&hosted, cx);
		Hosted::choose(&hosted, &Owner::Others, cx);
		Hosted::settled(&hosted, cx);
		Hosted::write(&hosted, "far", cx);
		Hosted::settled(&hosted, cx);
		hosted.read_with(cx, |hosted, cx| {
			let none = String::from("No repositories found, and there are more");
			assert_eq!(hosted.news(cx), News::Listed(none, true));
		});
		// return in the search field goes on to the list, where the button is all that there is
		cx.update(|window, cx| hosted.update(cx, |hosted, cx| hosted.focus(window, cx)));
		hosted.read_with(cx, |hosted, _| assert!(hosted.on_more));
		assert_eq!(sandbox.asked_for("&page=2'"), 0);
		cx.simulate_keystrokes("enter");
		Hosted::settled(&hosted, cx);
		hosted.read_with(cx, |hosted, _| {
			assert_eq!(hosted.names(), ["friend/far"]);
			assert!(!hosted.on_more);
		});
		assert_eq!(sandbox.asked_for("&page=2'"), 1);
	}

	#[gpui::test]
	fn settle_test_words_that_match_nothing_shared_with_me_read_no_page_without_a_click(cx: &mut TestAppContext) {
		let sandbox = Sandbox::new();
		let answers = r#"user/orgs*) named;; *affiliation=owner*) list me one;;
			*page=1) list friend $(seq 1 50);; *page=2) list friend $(seq 51 100);; *page=3) list friend 101;;"#;
		let (hosted, cx) = sandbox.hosting(answers, cx);
		Hosted::settled(&hosted, cx);
		Hosted::choose(&hosted, &Owner::Others, cx);
		Hosted::settled(&hosted, cx);
		Hosted::write(&hosted, "nowhere", cx);
		Hosted::settled(&hosted, cx);
		assert_eq!(sandbox.asked_for("&page=2'"), 0);
		assert_eq!(sandbox.asked_for("&page=3'"), 0);
	}

	#[gpui::test]
	fn arrange_test_rows_in_sight_stay_when_the_first_of_them_was_pushed_to_and_moves_to_the_top(
		cx: &mut TestAppContext,
	) {
		let sandbox = Sandbox::new();
		sandbox.keeps(me(), &[], HostedOrder::Name, &[(Owner::Me, 49)]);
		// what stands in sight is as it was, but for the first row, which went to the top as a push has it do
		let answers = r#"user/orgs*) named;;
			user/repos*) hold go; list me 21 $(seq 1 20) $(seq 22 49);;"#;
		let (hosted, cx) = sandbox.hosting(answers, cx);
		Hosted::until(&hosted, cx, |hosted| hosted.is_identified);
		hosted.update(cx, |hosted, cx| {
			let rows = &hosted.scroll.0.borrow().base_handle;
			rows.set_offset(point(px(0.), px(-20. * Hosted::ROW)));
			cx.notify();
		});
		cx.run_until_parked();
		let top = |cx: &mut VisualTestContext| hosted.read_with(cx, |hosted, _| hosted.top().0);
		assert_eq!(top(cx), "me/21");
		sandbox.signal("go");
		Hosted::settled(&hosted, cx);
		// the one that left makes room for the row above it, and all the others stay where they are
		assert_eq!(top(cx), "me/20");
	}
}
