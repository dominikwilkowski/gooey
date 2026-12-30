mod kept;
mod verified;

use {
	crate::{
		command::{BinaryError, Invocation, Outcome, RunError, Runner},
		git::{GitError, Repository, Unreadable, Warnings},
		query::Query,
	},
	serde::{Deserialize, Serialize, de::DeserializeOwned},
	std::{
		fmt::{self, Display, Formatter},
		io::ErrorKind,
		sync::Arc,
	},
};
pub use {kept::Kept, verified::Verification};

/// github as the gh tool shows it, which keeps the login to itself
#[derive(Clone, Debug)]
pub struct GitHub {
	runner: Arc<Runner>,
}

/// why github gave no answer
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Unanswered {
	/// gh is not installed
	Missing,
	/// gh has no login, or github rejects the one it has, with the words of gh
	LoggedOut(Outcome),
	/// an organization shows its repositories only after a login of its own, at the address that gh names for it
	SignOn(Option<String>),
	/// an organization has not let the gh tool in
	Restricted,
	/// more was asked in a minute than github allows
	TooMany,
	Failed(GitError),
}

impl Unanswered {
	/// what gh says without a login, because its exit codes are the same few for everything
	const LOGGED_OUT: [&'static str; 5] =
		["gh auth login", "not logged into", "HTTP 401", "401 Unauthorized", "was rejected"];

	/// the command that logs gh in, which one that was just installed needs as well
	pub const LOG_IN: &'static str = "gh auth login --hostname github.com";

	/// whether gh can answer nothing at all until i install it or log it in
	pub fn is_shut(&self) -> bool {
		matches!(self, Self::Missing | Self::LoggedOut(_))
	}

	/// the command or the address that fixes it
	pub fn remedy(&self) -> Option<&str> {
		match self {
			Self::Missing => Some("brew install gh"),
			Self::LoggedOut(_) => Some(Self::LOG_IN),
			Self::SignOn(Some(address)) => Some(address),
			Self::SignOn(None) => Some("gh auth refresh --hostname github.com"),
			Self::Restricted | Self::TooMany | Self::Failed(_) => None,
		}
	}
}

impl From<GitError> for Unanswered {
	fn from(error: GitError) -> Self {
		let outcome = match error {
			GitError::Run(RunError::Start(ErrorKind::NotFound)) => return Self::Missing,
			GitError::Refused(outcome) => outcome,
			error => return Self::Failed(error),
		};
		let words = String::from_utf8_lossy(&outcome.errors).into_owned();
		if Self::LOGGED_OUT.iter().any(|sign| words.contains(sign)) {
			Self::LoggedOut(outcome)
		} else if words.contains("SAML enforcement") {
			let mut words = words.split_whitespace();
			let address = words.find(|word| word.starts_with("https://github.com/"));
			Self::SignOn(address.map(String::from))
		} else if words.contains("OAuth App access restrictions") {
			Self::Restricted
		} else if words.contains("rate limit") {
			Self::TooMany
		} else {
			Self::Failed(GitError::Refused(outcome))
		}
	}
}

impl Display for Unanswered {
	fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
		formatter.write_str(match self {
			Self::Missing => "Gooey talks to GitHub through the gh tool, which isn't installed. Run this in Terminal:",
			Self::LoggedOut(_) => "Gooey talks to GitHub through the gh tool, which isn't logged in. Run this in Terminal:",
			Self::SignOn(Some(_)) => {
				"This organization requires single sign-on. Open this URL in your browser, then try again."
			}
			Self::SignOn(None) => "This organization requires single sign-on. Run this in Terminal, then try again.",
			Self::Restricted => "This organization hasn't approved the gh tool. One of its owners can do that on GitHub.",
			Self::TooMany => "You've hit GitHub's rate limit. Try again later.",
			Self::Failed(error) => return error.fmt(formatter),
		})
	}
}

/// the order that the repositories of an owner stand in, which github puts them in
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum HostedOrder {
	/// from a to z, in any case
	#[default]
	Name,
	/// the one that was pushed to last first
	LastPushed,
}

impl HostedOrder {
	pub const ALL: [Self; 2] = [Self::Name, Self::LastPushed];

	/// how github is asked for it, with the direction said, because each page has to go on where the one before
	/// it ended
	fn sort(self) -> &'static str {
		match self {
			Self::Name => "sort=full_name&direction=asc",
			Self::LastPushed => "sort=pushed&direction=desc",
		}
	}

	/// whether a repository stands before another one, for what a search finds, which github hands over in an
	/// order of its own
	pub fn puts_before(self, one: &HostedRepository, other: &HostedRepository) -> bool {
		let [one_name, other_name] = [one, other].map(|named| named.name.chars().flat_map(char::to_lowercase));
		match self {
			Self::Name => one_name.lt(other_name),
			// one that was never pushed to has no date and comes last
			Self::LastPushed => one.pushed > other.pushed,
		}
	}
}

impl Display for HostedOrder {
	fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
		formatter.write_str(match self {
			Self::Name => "Name",
			Self::LastPushed => "Last Pushed",
		})
	}
}

/// my account or an organization as github names it
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Account {
	#[serde(rename = "login")]
	pub name: String,
	/// where github says that its picture is
	#[serde(rename = "avatar_url")]
	picture: Option<String>,
}

impl Account {
	/// the only place that a picture is ever asked for
	const PICTURES: &'static str = "https://avatars.githubusercontent.com/";
	/// how many points wide and high a picture is shown
	pub const SIDE: f32 = 30.;

	/// where the picture is, in the size that a sharp screen needs, and nothing where github names none or
	/// another place than its own for pictures
	pub fn picture(&self) -> Option<String> {
		let address = self.picture.as_deref()?;
		let is_plain = address.bytes().all(|sign| sign.is_ascii_graphic());
		let joint = if address.contains('?') { '&' } else { '?' };
		let pixels = 2. * Self::SIDE;
		(address.starts_with(Self::PICTURES) && is_plain).then(|| format!("{address}{joint}s={pixels}"))
	}

	/// a name becomes a part of an address and of a search, and github gives out none with any other sign
	fn is_name(name: &str) -> bool {
		let is_plain = |sign: u8| sign.is_ascii_alphanumeric() || b"-_".contains(&sign);
		!name.is_empty() && name.bytes().all(is_plain)
	}
}

/// whose repositories are listed
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Owner {
	/// my own account
	Me,
	Organization(String),
	/// other people who let me work on what is theirs
	Others,
}

impl Owner {
	/// where github lists a page of the repositories
	fn address(&self, order: HostedOrder, page: usize) -> String {
		let list = match self {
			Self::Me => String::from("user/repos?affiliation=owner"),
			Self::Organization(name) => format!("orgs/{name}/repos?type=all"),
			Self::Others => String::from("user/repos?affiliation=collaborator"),
		};
		let size = HostedRepository::PAGE;
		format!("{list}&{}&per_page={size}&page={page}", order.sort())
	}

	/// a search for words among the repositories, and nothing where there is no word in them or where github has no
	/// way to look only there
	/// of what was typed only letters, digits and the signs of a name get in, all of them small, or a colon, a
	/// dash or a word like NOT would tell github something else than to look for it
	pub fn question(&self, words: &str) -> Option<String> {
		let place = match self {
			Self::Me => String::from("user:@me"),
			Self::Organization(name) => format!("org:{name}"),
			Self::Others => return None,
		};
		let words = words.to_lowercase();
		let words = words
			.split(|sign: char| !sign.is_alphanumeric() && !"-_.".contains(sign))
			.map(|word| word.trim_start_matches('-'))
			.filter(|word| word.contains(char::is_alphanumeric));
		let words = words.collect::<Vec<_>>().join(" ");
		// github leaves forks out of a search unless they are asked for
		(!words.is_empty()).then(|| format!("{words} in:name,description fork:true {place}"))
	}
}

impl Display for Owner {
	fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
		formatter.write_str(match self {
			Self::Me => "My Account",
			Self::Organization(name) => name,
			Self::Others => "Shared With Me",
		})
	}
}

/// a repository on github that my account can get at
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostedRepository {
	/// the owner, a slash and the name
	#[serde(rename = "full_name")]
	pub name: String,
	#[serde(rename = "private")]
	pub is_private: bool,
	pub description: Option<String>,
	#[serde(rename = "clone_url")]
	pub address: String,
	/// when it was pushed to last, as github writes a moment, and nothing where it never was
	#[serde(rename = "pushed_at", default)]
	pub pushed: Option<String>,
}

impl HostedRepository {
	/// how many of them github is asked for at once
	pub const PAGE: usize = 50;

	fn parse(output: &[u8]) -> Result<Vec<Self>, Unanswered> {
		let repositories = GitHub::parse::<Vec<Self>>(output)?.into_iter();
		Ok(repositories.map(Self::for_a_row).collect())
	}

	/// the texts from github without line feeds and other control characters
	fn for_a_row(self) -> Self {
		let one_line = |text: String| text.replace(char::is_control, " ");
		Self { name: one_line(self.name), description: self.description.map(one_line), ..self }
	}

	/// whether one with the same address is among these
	pub fn is_among(&self, repositories: &[Self]) -> bool {
		let mut addresses = repositories.iter().map(|known| &known.address);
		addresses.any(|address| *address == self.address)
	}

	/// whether it belongs to one of these organizations
	pub fn is_of(&self, organizations: &[Owner]) -> bool {
		let owner = self.name.split('/').next();
		organizations.iter().any(|organization| match organization {
			Owner::Organization(name) => owner == Some(name),
			Owner::Me | Owner::Others => false,
		})
	}

	/// the repositories that have every one of these words in their name or description, in any case
	/// the closest one stands first, and where none has them, those that come near are there instead, which is said
	pub fn search<'list>(repositories: impl Iterator<Item = &'list Self>, words: &Query) -> (Vec<&'list Self>, bool) {
		words.among(repositories, |repository| &repository.name, Self::text)
	}

	fn text(&self) -> String {
		let description = self.description.as_deref().unwrap_or_default();
		format!("{} {description}", self.name)
	}
}

/// what was read of the repositories of one owner
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Read {
	pub repositories: Vec<HostedRepository>,
	/// how many pages they came on, which is none as long as nothing is known
	pub pages: usize,
	/// whether github has more of them, and nothing as long as that is not known for sure
	pub goes_on: Option<bool>,
	/// the order that they were asked for in
	pub order: HostedOrder,
}

impl Read {
	/// takes pages that follow each other, in the place of all that was read or behind it
	pub fn take(&mut self, pages: Vec<Vec<HostedRepository>>, order: HostedOrder, anew: bool) {
		let Some(last) = pages.last().map(Vec::len) else {
			return;
		};
		if anew {
			*self = Self::default();
		}
		self.order = order;
		self.pages += pages.len();
		for page in pages {
			// a push between two pages moves a repository from one to the other
			let known = self.repositories.len();
			for repository in page {
				if !repository.is_among(&self.repositories[..known]) {
					self.repositories.push(repository);
				}
			}
		}
		let is_full = last == HostedRepository::PAGE;
		// one that came twice was pushed down by another one, which may have gone to a page read before
		let count = (self.pages - 1) * HostedRepository::PAGE + last;
		let is_whole = self.repositories.len() == count;
		self.goes_on = (is_full || is_whole).then_some(is_full);
	}
}

/// what a search on github found, of which it hands over a page at a time
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
pub struct Found {
	#[serde(rename = "total_count")]
	pub total: usize,
	pub items: Vec<HostedRepository>,
}

impl Found {
	/// how many of them github hands over at most, however many pages are asked for
	pub const MOST: usize = 1000;
}

impl GitHub {
	/// only the fields that are shown, because a whole answer can hold tokens for cloning
	const LIST: &'static str = "map({full_name, private, description, clone_url, pushed_at})";
	const FOUND: &'static str =
		"{total_count, items: (.items | map({full_name, private, description, clone_url, pushed_at}))}";
	const ACCOUNT: &'static str = "{login, avatar_url}";
	const ACCOUNTS: &'static str = "map({login, avatar_url})";

	pub fn new(runner: Arc<Runner>) -> Self {
		Self { runner }
	}

	/// the account that gh is logged in with, which is the one that every other answer is about
	pub async fn account(&self) -> Result<Account, Unanswered> {
		Self::parse(&self.ask(Self::account_question()).await?)
	}

	fn account_question() -> Invocation {
		Invocation::github(Self::ACCOUNT, "user")
	}

	/// whether gh is there and logged in, for the one look at it when the app starts, and nothing where gh takes
	/// longer over it than a short question may, because nothing is known then
	pub async fn check(&self) -> Option<Result<(), Unanswered>> {
		let failure = match self.runner.answer_in_time(Self::account_question()).await {
			Ok(outcome) if outcome.succeeded() => return Some(Ok(())),
			Ok(outcome) => GitError::Refused(outcome),
			Err(BinaryError::Run(error)) => GitError::Run(error),
			Err(_) => return None,
		};
		Some(Err(Unanswered::from(failure)))
	}

	/// the organizations that my account is in, by their names
	pub async fn organizations(&self) -> Result<Vec<Account>, Unanswered> {
		let asked = Invocation::github(Self::ACCOUNTS, "user/orgs?per_page=100");
		let mut organizations = Self::parse::<Vec<Account>>(&self.ask(asked).await?)?;
		let mut names = organizations.iter().map(|named| &named.name);
		if !names.all(|name| Account::is_name(name)) {
			return Err(Self::unreadable());
		}
		organizations.sort_by_key(|named| named.name.to_lowercase());
		Ok(organizations)
	}

	/// one page of what an owner has, where the first one is number 1 and one that is not full is the last
	pub async fn repositories(
		&self,
		owner: &Owner,
		order: HostedOrder,
		page: usize,
	) -> Result<Vec<HostedRepository>, Unanswered> {
		let asked = Invocation::github(Self::LIST, &owner.address(order, page));
		HostedRepository::parse(&self.ask(asked).await?)
	}

	/// one page of the repositories that github finds for a question of an owner, the best ones first
	pub async fn search(&self, question: &str, page: usize) -> Result<Found, Unanswered> {
		let size = HostedRepository::PAGE;
		let address = format!("search/repositories?per_page={size}&page={page}");
		// gh puts the value into the address itself, so no sign in it can end it early
		let asked = Invocation::github(Self::FOUND, &address).option("--raw-field", format!("q={question}"));
		let found = Self::parse::<Found>(&self.ask(asked).await?)?;
		let items = found.items.into_iter().map(HostedRepository::for_a_row);
		Ok(Found { items: items.collect(), ..found })
	}

	fn parse<Answer: DeserializeOwned>(output: &[u8]) -> Result<Answer, Unanswered> {
		serde_json::from_slice(output).map_err(|_| Self::unreadable())
	}

	fn unreadable() -> Unanswered {
		Unanswered::Failed(GitError::Unreadable(Unreadable::Repositories))
	}

	async fn ask(&self, asked: Invocation) -> Result<Vec<u8>, Unanswered> {
		Ok(Repository::read(&self.runner, asked, Warnings::AreBesideThePoint).await?)
	}
}

#[cfg(test)]
mod tests {
	use {
		super::{Account, GitHub, HostedOrder, HostedRepository, Owner, Read, Unanswered},
		crate::{
			command::{Effect, RunError},
			git::GitError,
			query::Query,
			sandbox::{Random, Sandbox},
		},
		std::{
			fs::{self, Permissions},
			io::ErrorKind,
			ops::Range,
			os::unix::fs::PermissionsExt,
			slice,
		},
	};

	impl Sandbox {
		/// github behind a script that stands in for gh, or behind no gh at all
		fn github(&self, gh: Option<&str>) -> GitHub {
			GitHub::new(self.searching(&self.programs(gh)))
		}

		/// what comes of an answer that is only these words of gh
		fn refused(&self, words: &str) -> Unanswered {
			fs::write(self.root().join("words"), format!("{words}\n")).expect("written");
			let github = self.github(Some("cat words >&2; exit 1"));
			let answer = smol::block_on(github.repositories(&Owner::Me, HostedOrder::Name, 1));
			answer.expect_err("gh said that it failed")
		}
	}

	impl HostedRepository {
		pub fn sample(name: &str, description: Option<&str>) -> Self {
			Self {
				name: String::from(name),
				is_private: false,
				description: description.map(String::from),
				address: format!("https://github.com/{name}.git"),
				pushed: None,
			}
		}

		/// a page of the list as gh prints it
		fn page(repositories: &[Self]) -> String {
			let entries = repositories.iter().map(|repository| {
				serde_json::json!({
					"clone_url": repository.address,
					"description": repository.description,
					"full_name": repository.name,
					"private": repository.is_private,
					"pushed_at": repository.pushed,
				})
			});
			format!("{}\n", serde_json::Value::from_iter(entries))
		}

		fn found(repositories: &[Self], words: &str) -> Vec<String> {
			let (found, is_similar) = Self::search(repositories.iter(), &Query::new(words));
			let found = found.iter().filter(|_| !is_similar);
			found.map(|repository| repository.name.clone()).collect()
		}
	}

	impl Account {
		/// what gh prints for accounts of these names, none of which has a picture
		fn answer(names: &[&str]) -> serde_json::Value {
			let accounts = names.iter();
			accounts.map(|name| serde_json::json!({"login": name, "avatar_url": null})).collect()
		}
	}

	#[test]
	fn repositories_test_missing_gh_and_a_lost_login_each_name_the_command_that_fixes_it() {
		let sandbox = Sandbox::new();
		let failure = smol::block_on(sandbox.github(None).repositories(&Owner::Me, HostedOrder::Name, 1));
		assert_eq!(failure, Err(Unanswered::Missing));
		assert_eq!(Unanswered::Missing.remedy(), Some("brew install gh"));

		// no login, a stored one and one from the environment that github rejects, and one that can't be renewed
		for words in [
			"To get started with GitHub CLI, please run:  gh auth login\nAlternatively, populate the GH_TOKEN environment variable with a GitHub API authentication token.",
			"gh: Bad credentials (HTTP 401)",
			"You are not logged into any accounts on github.com",
			"Failed to log in to github.com account me (keyring)\n  - Error: unexpected HTTP 401 for GET https://api.github.com/",
			"Failed to log in to github.com using token (GH_TOKEN)\n  - Error: non-200 OK status code: 401 Unauthorized",
			"Refresh token for github.com account me was rejected",
		] {
			let failure = Sandbox::new().refused(words);
			assert_eq!(failure.remedy(), Some("gh auth login --hostname github.com"), "{words}");
			let Unanswered::LoggedOut(outcome) = failure else { panic!("{words}: {failure:?}") };
			assert_eq!(outcome.errors, format!("{words}\n").into_bytes());
		}
	}

	#[test]
	fn repositories_test_lost_network_is_not_called_logged_out() {
		// gh calls the token invalid without having asked github about it, and an account can have any number in it
		for words in [
			"Timeout trying to log in to github.com account me (keyring)",
			"Failed to log in to github.com account me401 (keyring)\n  - The token in keyring is invalid.\n  - Error: Get \"https://api.github.com/\": connection refused",
			"error connecting to api.github.com\ncheck your internet connection or https://githubstatus.com",
			"Get \"https://api.github.com/orgs/SAML/repos\": connection refused",
		] {
			let failure = Sandbox::new().refused(words);
			assert!(matches!(failure, Unanswered::Failed(GitError::Refused(_))), "{failure:?}");
			assert_eq!(failure.to_string(), words);
		}
	}

	#[test]
	fn repositories_test_what_an_organization_or_the_minute_refuses_is_told_apart() {
		for (words, expected, remedy) in [
			(
				"gh: Resource protected by organization SAML enforcement. You must grant your OAuth token access to this organization. (HTTP 403)",
				Unanswered::SignOn(None),
				Some("gh auth refresh --hostname github.com"),
			),
			(
				"gh: Resource protected by organization SAML enforcement. (HTTP 403)\nAuthorize in your web browser: https://github.com/orgs/x/sso?authorization_request=AB12",
				Unanswered::SignOn(Some(String::from("https://github.com/orgs/x/sso?authorization_request=AB12"))),
				Some("https://github.com/orgs/x/sso?authorization_request=AB12"),
			),
			(
				"gh: Although you appear to have the correct authorization credentials, the `x` organization has enabled OAuth App access restrictions (HTTP 403)",
				Unanswered::Restricted,
				None,
			),
			("gh: API rate limit exceeded for user ID 1. (HTTP 403)", Unanswered::TooMany, None),
			("gh: You have exceeded a secondary rate limit. (HTTP 403)", Unanswered::TooMany, None),
		] {
			let failure = Sandbox::new().refused(words);
			assert_eq!((failure.remedy(), &failure), (remedy, &expected), "{words}");
		}
	}

	#[test]
	fn repositories_test_gh_that_breaks_is_not_called_missing_or_logged_out() {
		let sandbox = Sandbox::new();
		let github = sandbox.github(Some("kill -9 $$"));
		let killed = smol::block_on(github.repositories(&Owner::Me, HostedOrder::Name, 1));
		let Err(Unanswered::Failed(GitError::Refused(outcome))) = killed else { panic!("{killed:?}") };
		assert_eq!(outcome.exit, None);
		assert_eq!(GitError::Refused(outcome).to_string(), "The command was killed before it finished");

		let sandbox = Sandbox::new();
		let github = sandbox.github(Some("true"));
		let gh = sandbox.root().join("programs/gh");
		fs::set_permissions(gh, Permissions::from_mode(0o600)).expect("no program anymore");
		assert_eq!(
			smol::block_on(github.repositories(&Owner::Me, HostedOrder::Name, 1)),
			Err(Unanswered::Failed(GitError::Run(RunError::Start(ErrorKind::PermissionDenied))))
		);
	}

	#[test]
	fn repositories_test_gh_is_only_asked_to_read_and_never_for_a_token() {
		let sandbox = Sandbox::new();
		let github = sandbox.github(Some("echo '[]'"));
		assert_eq!(smol::block_on(github.organizations()), Ok(Vec::new()));
		let organization = Owner::Organization(String::from("an-organization"));
		// each page goes on where the one before it ended only if the direction is said with the order
		for (owner, order, page) in [
			(Owner::Me, HostedOrder::Name, 1),
			(organization.clone(), HostedOrder::Name, 2),
			(Owner::Others, HostedOrder::Name, 3),
			(Owner::Me, HostedOrder::LastPushed, 1),
			(organization, HostedOrder::LastPushed, 2),
			(Owner::Others, HostedOrder::LastPushed, 3),
		] {
			assert_eq!(smol::block_on(github.repositories(&owner, order, page)), Ok(Vec::new()));
		}
		// an empty list is no answer to a search or to who i am, and what was asked is in the log all the same
		smol::block_on(github.search("goo's $HOME user:@me", 3)).expect_err("no answer");
		smol::block_on(github.account()).expect_err("no answer");
		let entries = sandbox.entries();
		assert!(entries.iter().all(|entry| entry.effect == Effect::Reads));
		let commands = entries.iter().map(|entry| entry.command.as_str());
		let api = "gh api --hostname github.com --method GET --jq";
		let list = format!("{api} 'map({{full_name, private, description, clone_url, pushed_at}})'");
		let (by_name, by_push) = ("sort=full_name&direction=asc&per_page=50", "sort=pushed&direction=desc&per_page=50");
		assert_eq!(
			commands.collect::<Vec<_>>(),
			[
				format!("{api} 'map({{login, avatar_url}})' 'user/orgs?per_page=100'"),
				format!("{list} 'user/repos?affiliation=owner&{by_name}&page=1'"),
				format!("{list} 'orgs/an-organization/repos?type=all&{by_name}&page=2'"),
				format!("{list} 'user/repos?affiliation=collaborator&{by_name}&page=3'"),
				format!("{list} 'user/repos?affiliation=owner&{by_push}&page=1'"),
				format!("{list} 'orgs/an-organization/repos?type=all&{by_push}&page=2'"),
				format!("{list} 'user/repos?affiliation=collaborator&{by_push}&page=3'"),
				format!(
					"{api} '{{total_count, items: (.items | map({{full_name, private, description, clone_url, pushed_at}}))}}' 'search/repositories?per_page=50&page=3' --raw-field 'q=goo'\\''s $HOME user:@me'"
				),
				format!("{api} '{{login, avatar_url}}' user"),
			]
		);
	}

	#[test]
	fn verification_test_gh_is_asked_to_read_one_commit_and_hands_over_only_the_verdict() {
		let sandbox = Sandbox::new();
		// a whole answer has the signature, the message and the people of the commit in it
		let github = sandbox.github(Some(r#"echo '{"verified":true,"reason":"valid"}'"#));
		let commit = "0123456789abcdef0123456789abcdef01234567";
		let said = smol::block_on(github.verification("owner/.dotfiles", commit));
		assert_eq!(said.expect("an answer").to_string(), "Verified on GitHub");
		let entries = sandbox.entries();
		assert_eq!(entries.len(), 1);
		assert_eq!(entries[0].effect, Effect::Reads);
		assert_eq!(
			entries[0].command,
			format!(
				"gh api --hostname github.com --method GET --jq '.commit.verification | {{verified, reason}}' repos/owner/.dotfiles/commits/{commit}"
			)
		);
	}

	#[test]
	fn verification_test_every_reason_is_said_in_plain_letters_and_no_answer_is_no_verdict() {
		let said = |answer: &str| {
			let sandbox = Sandbox::new();
			fs::write(sandbox.root().join("answer"), answer).expect("written");
			let github = sandbox.github(Some("cat answer"));
			let said = smol::block_on(github.verification("owner/name", "abc"));
			said.map(|said| said.to_string())
		};
		for (answer, expected) in [
			(r#"{"verified":true,"reason":"valid"}"#, "Verified on GitHub"),
			(r#"{"verified":false,"reason":"unknown_key"}"#, "Not verified on GitHub (unknown key)"),
			(r#"{"verified":false,"reason":"unsigned"}"#, "Not verified on GitHub (unsigned)"),
			// a reason that is no word of github shows nothing that could pass for another line
			(r#"{"verified":false,"reason":"bad\n\u001b[31mVerified\u202e"}"#, "Not verified on GitHub (bad   31mVerified)"),
		] {
			assert_eq!(said(answer).as_deref(), Ok(expected), "{answer}");
		}
		for answer in [
			"",
			"null",
			"[]",
			r#"{"verified":true}"#,
			r#"{"verified":"yes","reason":"valid"}"#,
			r#"{"verified":true,"reason":"valid""#,
		] {
			assert_eq!(said(answer), Err(GitHub::unreadable()), "{answer}");
		}
		// a commit that was not pushed yet
		let sandbox = Sandbox::new();
		let unknown = "gh: No commit found for SHA: abc (HTTP 422)";
		let github = sandbox.github(Some(&format!("echo '{unknown}' >&2; exit 1")));
		let said = smol::block_on(github.verification("owner/name", "abc"));
		let Err(Unanswered::Failed(GitError::Refused(outcome))) = said else { panic!("{said:?}") };
		assert_eq!(outcome.errors, format!("{unknown}\n").into_bytes());
	}

	#[test]
	fn check_test_missing_gh_and_a_lost_login_are_told_apart_from_a_gh_that_answers() {
		let logged_out = "echo 'You are not logged into any accounts on github.com' >&2; exit 1";
		let offline = "echo 'error connecting to api.github.com' >&2; exit 1";
		let check = |gh: Option<&str>| {
			let sandbox = Sandbox::new();
			let answer = smol::block_on(sandbox.github(gh).check());
			// one question, which only reads, for nothing but the name and the picture, and it is in the log
			let asked = sandbox.entries().into_iter();
			let asked = asked.map(|entry| (entry.command, entry.effect));
			assert_eq!(
				asked.collect::<Vec<_>>(),
				[(String::from("gh api --hostname github.com --method GET --jq '{login, avatar_url}' user"), Effect::Reads)]
			);
			answer
		};
		assert_eq!(check(None), Some(Err(Unanswered::Missing)));
		assert_eq!(check(Some(r#"echo '{"login":"me"}'"#)), Some(Ok(())));
		let Some(Err(Unanswered::LoggedOut(outcome))) = check(Some(logged_out)) else {
			panic!("a gh without a login was not called logged out")
		};
		assert_eq!(outcome.errors, b"You are not logged into any accounts on github.com\n");
		// without a network nothing is known about the login, and gh's own words say why
		let Some(Err(Unanswered::Failed(failure))) = check(Some(offline)) else {
			panic!("a lost network was taken for an answer about gh")
		};
		assert_eq!(failure.to_string(), "error connecting to api.github.com");
	}

	#[test]
	fn check_test_gh_that_takes_too_long_counts_as_no_answer_whatever_it_says_in_the_end() {
		let late = "sleep 12; echo 'You are not logged into any accounts on github.com' >&2; exit 1";
		let sandbox = Sandbox::new();
		assert_eq!(smol::block_on(sandbox.github(Some(late)).check()), None);
	}

	#[test]
	fn organizations_test_names_come_in_the_order_of_the_alphabet_in_any_case() {
		let sandbox = Sandbox::new();
		let answer = Account::answer(&["zed", "Apple", "banana", "under_score"]);
		let github = sandbox.github(Some(&format!("echo '{answer}'")));
		let organizations = smol::block_on(github.organizations()).expect("an answer");
		let names = organizations.iter().map(|named| named.name.as_str());
		assert_eq!(names.collect::<Vec<_>>(), ["Apple", "banana", "under_score", "zed"]);
	}

	#[test]
	fn organizations_test_name_that_would_change_an_address_or_a_search_is_not_used() {
		for name in ["", "a/b", "../user", "a?type=x", "a b", "a&b", "x user:y", "%2e", "\u{e9}"] {
			let sandbox = Sandbox::new();
			let answer = Account::answer(&["fine", name]);
			let github = sandbox.github(Some(&format!("echo '{answer}'")));
			assert_eq!(smol::block_on(github.organizations()), Err(GitHub::unreadable()), "{name:?}");
		}
	}

	#[test]
	fn account_test_login_is_read_and_an_answer_without_one_is_no_account() {
		let sandbox = Sandbox::new();
		let answer = r#"{"login":"me","avatar_url":"https://avatars.githubusercontent.com/u/7?v=4"}"#;
		let github = sandbox.github(Some(&format!("echo '{answer}'")));
		let account = smol::block_on(github.account()).expect("an answer");
		assert_eq!(account.name, "me");
		assert_eq!(account.picture().as_deref(), Some("https://avatars.githubusercontent.com/u/7?v=4&s=60"));
		for answer in ["{}", "[]", r#"{"login":null}"#, r#"{"avatar_url":"x"}"#, ""] {
			let sandbox = Sandbox::new();
			let github = sandbox.github(Some(&format!("echo '{answer}'")));
			assert_eq!(smol::block_on(github.account()), Err(GitHub::unreadable()), "{answer}");
		}
	}

	#[test]
	fn picture_test_only_an_address_of_the_pictures_of_github_is_ever_asked_for() {
		let pictures = "https://avatars.githubusercontent.com/";
		for (address, expected) in [
			(Some(format!("{pictures}u/7?v=4")), Some(format!("{pictures}u/7?v=4&s=60"))),
			(Some(format!("{pictures}u/7")), Some(format!("{pictures}u/7?s=60"))),
			(None, None),
			(Some(String::new()), None),
			(Some(String::from("http://avatars.githubusercontent.com/u/7")), None),
			(Some(String::from("https://avatars.githubusercontent.com.example.org/u/7")), None),
			(Some(String::from("https://avatars.githubusercontent.com")), None),
			(Some(String::from("https://example.org/https://avatars.githubusercontent.com/")), None),
			(Some(String::from(" https://avatars.githubusercontent.com/u/7")), None),
			(Some(String::from("file:///etc/passwd")), None),
			(Some(String::from("-o/tmp/x")), None),
			// nothing that curl or a shell could read as more than one address
			(Some(format!("{pictures}u/7 --output x")), None),
			(Some(format!("{pictures}u/7\n{pictures}u/8")), None),
			(Some(format!("{pictures}u/\u{e9}")), None),
		] {
			let account = Account { name: String::from("me"), picture: address.clone() };
			assert_eq!(account.picture(), expected, "{address:?}");
		}
	}

	#[test]
	fn puts_before_test_names_stand_in_any_case_and_what_was_never_pushed_to_comes_last() {
		let pushed = |name: &str, pushed: Option<&str>| HostedRepository {
			pushed: pushed.map(String::from),
			..HostedRepository::sample(name, None)
		};
		let (git, upper, hub) = (
			pushed("me/git", Some("2026-01-02T00:00:00Z")),
			pushed("me/Git", Some("2025-12-31T23:59:59Z")),
			pushed("me/Hub", None),
		);
		let name = HostedOrder::Name;
		// neither of two that differ only in their case goes before the other, so they stay side by side
		assert!(!name.puts_before(&git, &upper) && !name.puts_before(&upper, &git));
		assert!(name.puts_before(&upper, &hub) && name.puts_before(&git, &hub));
		assert!(!name.puts_before(&hub, &git) && !name.puts_before(&hub, &upper));
		let last = HostedOrder::LastPushed;
		assert!(last.puts_before(&git, &upper) && !last.puts_before(&upper, &git));
		assert!(last.puts_before(&upper, &hub) && !last.puts_before(&hub, &upper));
		assert!(!last.puts_before(&hub, &hub) && !last.puts_before(&git, &git));
	}

	#[test]
	fn take_test_next_page_stands_below_all_that_was_there_and_a_page_that_moved_is_marked() {
		let numbered = |numbers: Range<usize>| {
			let page = numbers.map(|number| HostedRepository::sample(&format!("me/{number}"), None));
			page.collect::<Vec<_>>()
		};
		let mut read = Read::default();
		assert_eq!((read.pages, read.goes_on), (0, None));
		read.take(vec![numbered(0..50)], HostedOrder::LastPushed, true);
		assert_eq!((read.pages, read.goes_on), (1, Some(true)));
		assert_eq!(read.order, HostedOrder::LastPushed);
		// a push moved number 49 to the second page, where it does not stand again
		read.take(vec![numbered(49..99)], HostedOrder::LastPushed, false);
		assert_eq!(read.repositories, numbered(0..99));
		assert_eq!((read.pages, read.goes_on), (2, Some(true)));
		// the last page has nothing twice, and the list is not called whole all the same
		read.take(vec![numbered(99..100)], HostedOrder::LastPushed, false);
		assert_eq!(read.repositories, numbered(0..100));
		assert_eq!((read.pages, read.goes_on), (3, None));
		// read anew, every row that is gone on github goes, in whatever order it is now
		read.take(vec![numbered(0..50), numbered(60..70)], HostedOrder::Name, true);
		let expected = numbered(0..50).into_iter().chain(numbered(60..70));
		assert_eq!(read.repositories, expected.collect::<Vec<_>>());
		assert_eq!((read.pages, read.goes_on), (2, Some(false)));
		assert_eq!(read.order, HostedOrder::Name);
		// no page is no answer
		let before = read.clone();
		read.take(Vec::new(), HostedOrder::LastPushed, true);
		assert_eq!(read, before);
		// a last page that is empty ends a list of full ones
		read.take(vec![numbered(0..50), Vec::new()], HostedOrder::Name, true);
		assert_eq!((read.pages, read.goes_on), (2, Some(false)));
		assert_eq!(read.repositories.len(), 50);
	}

	#[test]
	fn repositories_test_private_ones_and_ones_without_a_description_count() {
		let private =
			HostedRepository { is_private: true, ..HostedRepository::sample("me/secret", Some("caf\u{e9} \u{1f980}")) };
		let expected = [HostedRepository::sample("me/plain", None), private];
		let sandbox = Sandbox::new();
		let page = HostedRepository::page(&expected);
		fs::write(sandbox.root().join("answer"), page).expect("written");
		let github = sandbox.github(Some("cat answer"));
		assert_eq!(smol::block_on(github.repositories(&Owner::Me, HostedOrder::Name, 1)), Ok(Vec::from(expected)));
	}

	#[test]
	fn repositories_test_failure_after_an_answer_is_no_shorter_list() {
		let page = HostedRepository::page(&[HostedRepository::sample("me/first", None)]);
		// a page and then a lost network, and an error of github where a list was asked for
		for (answer, words) in [
			(page.as_str(), "error connecting to api.github.com"),
			("{\"message\":\"Not Found\"}", "gh: Not Found (HTTP 404)"),
		] {
			let sandbox = Sandbox::new();
			fs::write(sandbox.root().join("answer"), answer).expect("written");
			let script = format!("cat answer; echo '{words}' >&2; exit 1");
			let github = sandbox.github(Some(&script));
			let failure =
				smol::block_on(github.repositories(&Owner::Me, HostedOrder::Name, 1)).expect_err("gh said that it failed");
			assert_eq!(failure.to_string(), words);
		}
	}

	#[test]
	fn repositories_test_answer_that_is_no_list_and_one_that_the_log_does_not_hold() {
		let sandbox = Sandbox::new();
		let github = sandbox.github(Some("echo '{\"message\":\"Not Found\"}'"));
		assert_eq!(smol::block_on(github.repositories(&Owner::Me, HostedOrder::Name, 1)), Err(GitHub::unreadable()));

		let sandbox = Sandbox::new();
		let github = sandbox.github(Some("rm -f log/*; chmod 500 log; echo '[]'"));
		let unlogged = smol::block_on(github.repositories(&Owner::Me, HostedOrder::Name, 1));
		fs::set_permissions(sandbox.root().join("log"), Permissions::from_mode(0o700)).expect("writable again for cleanup");
		assert!(matches!(unlogged, Err(Unanswered::Failed(GitError::Unlogged(_)))), "{unlogged:?}");
	}

	#[test]
	fn question_test_what_is_typed_stays_words_and_never_steers_the_search() {
		let of_mine = " in:name,description fork:true user:@me";
		for (typed, expected) in [
			("gooey", Some("gooey")),
			("  Goo   EY ", Some("goo ey")),
			("web-site_2.0", Some("web-site_2.0")),
			("caf\u{c9}", Some("caf\u{e9}")),
			("user:torvalds", Some("user torvalds")),
			("org:x private", Some("org x private")),
			("user\u{ff1a}x", Some("user x")),
			("-secret --jq", Some("secret jq")),
			("a NOT b OR c", Some("a not b or c")),
			("\"open", Some("open")),
			("a&page=2#x\nb", Some("a page 2 x b")),
			("@me stars:>5", Some("me stars 5")),
			("", None),
			(" .. - _ :\" ", None),
		] {
			assert_eq!(Owner::Me.question(typed), expected.map(|words| format!("{words}{of_mine}")), "{typed:?}");
		}
		let organization = Owner::Organization(String::from("an-organization"));
		assert_eq!(
			organization.question("goo"),
			Some(String::from("goo in:name,description fork:true org:an-organization"))
		);
		// github can't look only among those
		assert_eq!(Owner::Others.question("goo"), None);
	}

	#[test]
	fn search_test_answer_of_github_says_how_many_there_are_beyond_the_ones_it_holds() {
		let sandbox = Sandbox::new();
		let hostile = HostedRepository::sample("me/a\nb", Some("two\nlines"));
		let page = HostedRepository::page(&[hostile]);
		let answer = format!("{{\"total_count\":70,\"items\":{page}}}");
		fs::write(sandbox.root().join("answer"), answer).expect("written");
		let github = sandbox.github(Some("cat answer"));
		let found = smol::block_on(github.search("goo user:@me", 1)).expect("an answer");
		assert_eq!((found.total, found.items.len()), (70, 1));
		assert_eq!(found.items[0].name, "me/a b");
		assert_eq!(found.items[0].description.as_deref(), Some("two lines"));
	}

	#[test]
	fn is_of_test_only_the_owner_before_the_slash_counts() {
		let organizations = [Owner::Organization(String::from("team"))];
		for (name, expected) in [("team/one", true), ("teammate/one", false), ("someone/team", false), ("team", true)] {
			let repository = HostedRepository::sample(name, None);
			assert_eq!(repository.is_of(&organizations), expected, "{name}");
		}
	}

	#[test]
	fn parse_test_answer_that_is_cut_off_anywhere_is_never_taken_for_the_whole_list() {
		let first = [HostedRepository::sample("me/one", Some("]} \" \\ [{")), HostedRepository::sample("me/two", None)];
		let page = HostedRepository::page(&first);
		for cut in 0..page.len() - 2 {
			assert_eq!(HostedRepository::parse(&page.as_bytes()[..cut]), Err(GitHub::unreadable()), "cut at {cut}");
		}
		assert_eq!(HostedRepository::parse(page.as_bytes()), Ok(Vec::from(first)));
	}

	#[test]
	fn parse_test_control_characters_stay_out_of_what_is_shown() {
		let hostile = HostedRepository::sample("me/a\nb", Some("one\r\ntwo\tthree \u{1b}[31mred\u{0}\u{7f}\u{85}end"));
		let page = HostedRepository::page(slice::from_ref(&hostile));
		let parsed = HostedRepository::parse(page.as_bytes()).expect("a list");
		assert_eq!(parsed.len(), 1);
		assert_eq!(parsed[0].name, "me/a b");
		assert_eq!(parsed[0].description.as_deref(), Some("one  two three  [31mred   end"));
		// the address is what git gets, and it stays what github said
		assert_eq!(parsed[0].address, hostile.address);
	}

	#[test]
	fn parse_test_malformed_and_random_answers_never_panic() {
		for answer in [
			&b""[..],
			b" \n",
			b"null",
			b"[null]",
			b"[{}]",
			b"[{\"full_name\":1,\"private\":true,\"clone_url\":\"x\"}]",
			b"[{\"full_name\":\"\\ud800\",\"private\":true,\"clone_url\":\"x\"}]",
			b"[{\"full_name\":\"\xFF\",\"private\":true,\"clone_url\":\"x\"}]",
			b"[] and more",
			b"<html>",
		] {
			assert_eq!(HostedRepository::parse(answer), Err(GitHub::unreadable()), "{}", String::from_utf8_lossy(answer));
		}
		// deeper than any stack
		assert_eq!(HostedRepository::parse(&b"[".repeat(1_000_000)), Err(GitHub::unreadable()));
		let mut random = Random(0x6117);
		for _ in 0..3000 {
			let length = random.next() as usize % 200;
			let answer = random.bytes(b"[]{}\",:\\ntrue full_name\xFF\x00", length);
			HostedRepository::parse(&answer).ok();
		}
	}

	#[test]
	fn search_test_words_in_any_case_and_order_in_the_name_or_the_description() {
		let list = [
			HostedRepository::sample("me/Gooey", Some("A Git app, caf\u{c9} (beta)")),
			HostedRepository::sample("an-organization/website", None),
			HostedRepository::sample("me/website.old", Some("Goo.*")),
		];
		let nothing = [""; 0];
		for (words, expected) in [
			("", &["me/Gooey", "an-organization/website", "me/website.old"][..]),
			("gooEY", &["me/Gooey"]),
			("caf\u{e9}", &["me/Gooey"]),
			("  app   me/ ", &["me/Gooey"]),
			("website", &["an-organization/website", "me/website.old"]),
			("website goo", &["me/website.old"]),
			// signs are signs and no pattern
			(".*", &["me/website.old"]),
			("(beta", &["me/Gooey"]),
			// the name and the description don't grow together
			("gooeya", &nothing),
			("website gone", &nothing),
		] {
			assert_eq!(HostedRepository::found(&list, words), expected, "{words:?}");
		}
	}

	#[test]
	fn search_test_thousands_of_repositories_are_all_listed_and_the_last_one_is_found() {
		let all = (0..20_000)
			.map(|number| HostedRepository::sample(&format!("me/repository-{number}-"), Some("the same")))
			.collect::<Vec<_>>();
		let parsed = HostedRepository::parse(HostedRepository::page(&all).as_bytes());
		let parsed = parsed.expect("a list");
		assert!(parsed == all, "the list is not the one that was sent");
		assert_eq!(HostedRepository::found(&parsed, "-19999-"), ["me/repository-19999-"]);
	}
}
