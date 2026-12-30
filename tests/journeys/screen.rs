use {
	crate::words::Words,
	gpui::accesskit::{Node, NodeId, Role, Toggled, TreeUpdate},
	serde::{Deserialize, Serialize},
	std::{
		collections::HashMap,
		fmt::{self, Display, Formatter},
		path::PathBuf,
	},
};

/// what the parent asks the app to do, as a person would with a mouse and a keyboard
#[derive(Serialize, Deserialize)]
pub enum Command {
	/// nothing but waiting until the app is done with what it does
	Look,
	/// i was in another program and come back
	Back,
	Click {
		at: (f32, f32),
		button: Button,
		times: usize,
		held: Held,
	},
	Drag {
		from: (f32, f32),
		to: (f32, f32),
		held: Held,
	},
	/// a folder from the finder
	Drop {
		folder: PathBuf,
		at: (f32, f32),
	},
	Key(String),
	Type(String),
	/// an item of the menu bar by its words
	Choose(String),
	/// the folder that i pick in the next folder dialog
	Pick(PathBuf),
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Button {
	Left,
	Right,
}

/// the keys that are held down during a click
#[derive(Clone, Copy, Default, Serialize, Deserialize)]
pub struct Held {
	pub command: bool,
	pub shift: bool,
	pub option: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Kind {
	Dialog,
	Menu,
	Button,
	Box,
	Field,
	Row,
	Words,
	Other,
}

impl From<Role> for Kind {
	fn from(role: Role) -> Self {
		match role {
			Role::Dialog | Role::AlertDialog => Self::Dialog,
			Role::Menu | Role::ListBox => Self::Menu,
			Role::Button | Role::MenuItem | Role::MenuItemCheckBox | Role::ListBoxOption | Role::Tab | Role::Link => {
				Self::Button
			}
			Role::CheckBox | Role::Switch => Self::Box,
			Role::TextInput | Role::MultilineTextInput | Role::ComboBox => Self::Field,
			Role::ListItem | Role::TreeItem | Role::Row => Self::Row,
			Role::Label | Role::Paragraph | Role::Heading => Self::Words,
			_ => Self::Other,
		}
	}
}

/// one thing on the screen, with the words that a person reads on it
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Thing {
	pub kind: Kind,
	pub words: String,
	/// what a field holds, and what a dialog says below its title
	pub value: String,
	pub ticked: Option<bool>,
	pub is_off: bool,
	/// left, top, right and bottom
	pub place: (f32, f32, f32, f32),
	/// the closest dialog or menu that it stands in
	pub inside: Option<usize>,
}

impl Thing {
	pub fn middle(&self) -> (f32, f32) {
		let (left, top, right, bottom) = self.place;
		((left + right) / 2., (top + bottom) / 2.)
	}

	fn says(&self, words: &str) -> bool {
		self.words.contains(words) || self.value.contains(words)
	}
}

impl Display for Thing {
	fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
		let (left, top, ..) = self.place;
		write!(formatter, "{:>5} {:>4}  {:?} {:?}", left as i32, top as i32, self.kind, self.words)?;
		if !self.value.is_empty() {
			write!(formatter, " = {:?}", self.value)?;
		}
		if let Some(ticked) = self.ticked {
			write!(formatter, " {}", if ticked { "ticked" } else { "not ticked" })?;
		}
		if self.is_off {
			formatter.write_str(" off")?;
		}
		Ok(())
	}
}

/// everything that is on the screen once the app has settled
#[derive(Clone, Default, Serialize, Deserialize)]
pub struct Screen {
	pub things: Vec<Thing>,
	/// the items of the menu bar that can be chosen now
	pub menu_bar: Vec<String>,
	/// whether the app got to rest before the limit
	pub is_settled: bool,
}

impl Screen {
	/// the things of a window from its accessibility tree, in the order they are drawn, with those that the window
	/// has no room for left out
	pub fn things(tree: TreeUpdate, (width, height): (f32, f32)) -> Vec<Thing> {
		let Some(root) = tree.tree.map(|tree| tree.root) else {
			return Vec::new();
		};
		let nodes = HashMap::<NodeId, Node>::from_iter(tree.nodes);
		let mut things = Vec::<Thing>::new();
		let mut waiting = vec![(root, None)];
		while let Some((id, inside)) = waiting.pop() {
			let Some(node) = nodes.get(&id) else {
				continue;
			};
			let kind = Kind::from(node.role());
			let place = node.bounds().map(|bounds| (bounds.x0 as f32, bounds.y0 as f32, bounds.x1 as f32, bounds.y1 as f32));
			let mut below = inside;
			if let Some(place) = place {
				let value = node.value().unwrap_or_default();
				let (words, value) = match (node.label(), kind) {
					(None, Kind::Words | Kind::Button | Kind::Row) => (value, ""),
					(words, Kind::Dialog) => (words.unwrap_or_default(), node.description().unwrap_or_default()),
					(words, _) => (words.unwrap_or_default(), value),
				};
				let thing = Thing {
					kind,
					words: String::from(words),
					value: String::from(value),
					ticked: node.toggled().map(|toggled| toggled == Toggled::True),
					is_off: node.is_disabled(),
					place,
					inside,
				};
				let (across, down) = thing.middle();
				if (0. ..width).contains(&across) && (0. ..height).contains(&down) {
					if matches!(kind, Kind::Dialog | Kind::Menu) {
						below = Some(things.len());
					}
					things.push(thing);
				}
			}
			waiting.extend(node.children().iter().rev().map(|child| (*child, below)));
		}
		things
	}

	/// what a person can reach: the menu that is open, or else the dialog in front, or else everything
	pub fn in_front(&self) -> impl Iterator<Item = &Thing> {
		let last = |kind: Kind| self.things.iter().rposition(|thing| thing.kind == kind);
		let front = last(Kind::Menu).or_else(|| last(Kind::Dialog));
		self
			.things
			.iter()
			.enumerate()
			.filter(move |(at, _)| front.is_none_or(|front| self.is_in(*at, front)))
			.map(|(_, thing)| thing)
	}

	fn is_in(&self, at: usize, front: usize) -> bool {
		at == front || self.things[at].inside.is_some_and(|inside| self.is_in(inside, front))
	}

	/// whether some words stand anywhere on the screen, also as a part of longer ones
	pub fn says(&self, words: &str) -> bool {
		self.things.iter().any(|thing| thing.says(words))
	}

	/// the same without what stands in the field for the address of a clone, the only place where a journey types a
	/// password
	/// every other field counts, because the address of a remote and git's own words of a refusal stand in one too
	pub fn says_itself(&self, words: &str) -> bool {
		// the text in a field is a thing of its own
		let is_typed = |thing: &Thing| {
			let (across, down) = thing.middle();
			self.things.iter().any(|field| {
				let (left, top, right, bottom) = field.place;
				let is_there = (left..right).contains(&across) && (top..bottom).contains(&down);
				let dialog = field.inside.map(|dialog| &self.things[dialog].words[..]);
				let is_address = field.kind == Kind::Field && field.words == Words::URL;
				is_address && dialog == Some(Words::CLONES) && is_there
			})
		};
		let mut saying = self.things.iter().filter(|thing| thing.says(words));
		saying.any(|thing| !is_typed(thing))
	}

	/// the same for what is in front, which for a dialog leaves out what stands behind it
	pub fn says_in_front(&self, words: &str) -> bool {
		self.in_front().any(|thing| thing.says(words))
	}
}

impl Display for Screen {
	fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
		for thing in &self.things {
			if !thing.words.is_empty() || !thing.value.is_empty() {
				writeln!(formatter, "      {thing}")?;
			}
		}
		write!(formatter, "      menu bar: {}", self.menu_bar.join(", "))
	}
}
