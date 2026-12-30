use std::fmt::{self, Display, Formatter};

/// bytes that are safe to show, and whether a password or token was taken out of them
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Redacted {
	pub bytes: Vec<u8>,
	pub removed: bool,
}

/// what is left as text, for a window
impl Display for Redacted {
	fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
		formatter.write_str(&String::from_utf8_lossy(&self.bytes))
	}
}

impl Redacted {
	pub const MARKER: &[u8] = b"[removed]";

	/// for text such as output, where white space ends a url
	pub fn from_bytes(input: &[u8]) -> Self {
		Scanner::run(input, |byte| byte.is_ascii_whitespace() || byte.is_ascii_control())
	}

	/// for arguments joined by zero bytes, where a space can be part of a password
	pub fn from_arguments(joined: &[u8]) -> Self {
		Scanner::run(joined, |byte| byte.is_ascii_control())
	}

	fn keep(&mut self, bytes: &[u8]) {
		self.bytes.extend_from_slice(bytes);
	}

	fn remove(&mut self) {
		self.bytes.extend_from_slice(Self::MARKER);
		self.removed = true;
	}
}

/// the part of one record in git's list of settings: a zero byte, the name, a line feed, the value, a zero byte
enum Listed {
	/// with the place of the line feed that ends it
	Name(usize),
	Value,
}

/// the text around the last url that was looked at, remembered so that a long line of them stays fast
#[derive(Clone, Copy)]
struct Url {
	end: usize,
	last_at: Option<usize>,
}

struct Scanner<'input> {
	input: &'input [u8],
	position: usize,
	url: Option<Url>,
	ends_url: fn(u8) -> bool,
	redacted: Redacted,
}

impl Scanner<'_> {
	const TOKEN_PREFIXES: [&'static [u8]; 7] = [b"ghp_", b"gho_", b"ghu_", b"ghs_", b"ghr_", b"github_pat_", b"glpat-"];
	/// what a url starts with after its scheme, plain and with the slashes escaped as json does
	const URL_STARTS: [&'static [u8]; 2] = [b"://", b":\\/\\/"];
	/// words that name a secret, wherever they stand in a longer name
	const SECRET_WORDS: [&'static [u8]; 10] = [
		b"passphrase",
		b"password",
		b"passwd",
		b"secret",
		b"token",
		b"credential",
		b"authorization",
		b"api_key",
		b"apikey",
		b"api-key",
	];
	/// the first word of an authorization value that says how to read the rest and is no secret itself
	const SCHEMES: [&'static [u8]; 5] = [b"basic", b"bearer", b"digest", b"negotiate", b"token"];
	const KEY_BEGIN: &'static [u8] = b"-----BEGIN ";
	const KEY_END: &'static [u8] = b"-----END ";
	const KEY_KIND: &'static [u8] = b"PRIVATE KEY";
	const DASHES: &'static [u8] = b"-----";
	// a real header line is far shorter, and the limit keeps a long line of fake headers fast
	const KEY_HEADER_LIMIT: usize = 100;
	const NAME_LIMIT: usize = 100;
	/// the name of a setting can hold an address, which makes it longer than other names
	const SETTING_LIMIT: usize = 500;
	const TOKEN_BODY: usize = 20;
	// longer than any user name seen in a url, shorter than the tokens that hosts hand out
	const OPAQUE_USER: usize = 24;

	fn run(input: &[u8], ends_url: fn(u8) -> bool) -> Redacted {
		let mut scanner = Scanner { input, position: 0, url: None, ends_url, redacted: Redacted::default() };
		while scanner.position < input.len() {
			scanner.step();
		}
		scanner.redacted
	}

	fn step(&mut self) {
		let input = self.input;
		let rest = &input[self.position..];
		let consumed = self
			.private_key(rest)
			.or_else(|| self.url_credentials(rest))
			.or_else(|| self.token(rest))
			.or_else(|| self.named_secret(rest))
			.or_else(|| self.query_secret(rest));
		match consumed {
			Some(consumed) => self.position += consumed,
			None => {
				self.redacted.bytes.push(rest[0]);
				self.position += 1;
			}
		}
	}

	fn private_key(&mut self, rest: &[u8]) -> Option<usize> {
		if !rest.starts_with(Self::KEY_BEGIN) {
			return None;
		}
		let limit = rest.len().min(Self::KEY_HEADER_LIMIT);
		let kind = Self::find(&rest[..limit], Self::KEY_KIND)? + Self::KEY_KIND.len();
		// the header ends with the dashes after the kind, whatever words stand between, as in a pgp key block
		let header = kind + Self::find(&rest[kind..limit], Self::DASHES)? + Self::DASHES.len();
		self.redacted.keep(&rest[..header]);
		self.redacted.remove();
		// without an end marker everything that follows may be key material
		let Some(end) = Self::find(&rest[header..], Self::KEY_END) else {
			return Some(rest.len());
		};
		Some(header + end)
	}

	fn url_credentials(&mut self, rest: &[u8]) -> Option<usize> {
		let start_length = Self::URL_STARTS.iter().find(|start| rest.starts_with(start))?.len();
		let after_scheme = &rest[start_length..];
		let start = self.position + start_length;
		let url = match self.url {
			Some(url) if url.end >= start => url,
			_ => {
				// a listed setting ends at its zero byte alone and its name at the line feed, so a password in
				// either can hold a space
				let ends_url = match self.listed(rest) {
					Some(Listed::Value) => |byte| byte == 0,
					Some(Listed::Name(_)) => |byte| matches!(byte, 0 | b'\n'),
					None => self.ends_url,
				};
				let ended_by = |ends_url: fn(u8) -> bool| {
					let length = after_scheme.iter().position(|byte| ends_url(*byte));
					let length = length.unwrap_or(after_scheme.len());
					let last_at = after_scheme[..length].iter().rposition(|byte| *byte == b'@');
					Url { end: start + length, last_at: last_at.map(|at| start + at) }
				};
				let url = ended_by(ends_url);
				// a password can hold a space, and git prints an address on a line of its own without a zero byte
				// after it, so where more than a port follows the host the at sign may stand further on in the line
				let spaced = url.last_at.is_none() && Self::has_password(&self.input[start..url.end]);
				*self.url.insert(if spaced { ended_by(|byte| byte.is_ascii_control()) } else { url })
			}
		};
		// a password may hold a raw slash or at sign, so everything up to the last at sign of the url is suspect
		let before_at = &after_scheme[..url.last_at?.checked_sub(start)?];
		let colon = before_at.iter().position(|byte| *byte == b':');
		let name = &before_at[..colon.unwrap_or(before_at.len())];
		let last_part = name.rsplit(|byte| *byte == b'/').next().unwrap_or_default();
		let kept = match colon {
			// a token in place of the user name is a secret with or without a password after it
			_ if Self::is_opaque(last_part) => 0,
			Some(colon) => colon + 1,
			None => return None,
		};
		if before_at.len() <= kept {
			return None;
		}
		// what stands in front of the colon is no password, but where the at sign belongs to a later word it is
		// the path of an address, which can hold a secret of another kind
		self.redacted.keep(&rest[..start_length]);
		self.redacted.keep(&Self::run(&after_scheme[..kept], self.ends_url).bytes);
		self.redacted.remove();
		Some(start_length + before_at.len())
	}

	fn token(&mut self, rest: &[u8]) -> Option<usize> {
		let prefix = Self::TOKEN_PREFIXES.iter().find(|prefix| rest.starts_with(prefix))?;
		let is_part = |byte: &u8| Self::is_word(*byte) || *byte == b'-';
		let first = rest.iter().position(|byte| !is_part(byte));
		if first.unwrap_or(rest.len()) < prefix.len() + Self::TOKEN_BODY {
			return None;
		}
		// some hosts put dots into a token, and the dot that ends a sentence behind one is not its own
		// nor is the last part of the name of a setting, which stands behind a dot as well
		let rest = match self.listed(rest) {
			Some(Listed::Name(end)) if self.names_a_setting(end) => {
				let last = rest[..end].iter().rposition(|byte| *byte == b'.');
				&rest[..last.unwrap_or(end)]
			}
			_ => rest,
		};
		let end = rest.iter().position(|byte| !is_part(byte) && *byte != b'.').unwrap_or(rest.len());
		let length = rest[..end].iter().rposition(is_part)? + 1;
		self.redacted.remove();
		Some(length)
	}

	/// a name that holds a secret word, then `=` or `:`, then the value, as in a config file, a header or json
	/// git's own list of settings writes it differently: a zero byte, the name, a line feed, the value, a zero byte
	fn named_secret(&mut self, rest: &[u8]) -> Option<usize> {
		let word = Self::SECRET_WORDS
			.iter()
			.find(|word| rest.get(..word.len()).is_some_and(|start| start.eq_ignore_ascii_case(word)))?;
		// a real name is short, and the limit keeps a long run of letters fast
		let is_name = |byte: &u8| Self::is_word(*byte) || *byte == b'-';
		let name_end = rest.iter().take(Self::NAME_LIMIT).position(|byte| !is_name(byte))?;
		// the name of a listed setting can hold anything, an address for one, and ends at its line feed
		let listed = match self.listed(rest) {
			Some(Listed::Name(end)) => Some(end),
			_ => None,
		};
		let quote = usize::from(rest.get(name_end).is_some_and(|byte| matches!(byte, b'"' | b'\'')));
		let separator = name_end + quote + Self::spaces(&rest[name_end + quote..]);
		// white space alone is too little to go by
		if listed.is_none() && !matches!(rest.get(separator), Some(b'=' | b':')) {
			return None;
		}
		// the sign in front of the whole name says whether the value is one of several in a query
		let before = &self.input[self.position.saturating_sub(Self::NAME_LIMIT)..self.position];
		let opener = before.iter().rev().find(|byte| !is_name(byte));
		let value_start = match listed {
			Some(name_end) => name_end + 1,
			None => separator + 1 + Self::spaces(&rest[separator + 1..]),
		};
		let value = &rest[value_start..];
		// in a query string the next parameter is no secret, and everywhere else the value runs to the end of the
		// line, because a password can hold a space
		let in_query = matches!(opener, Some(b'?' | b'&'));
		let ends_value: &dyn Fn(u8) -> bool = if listed.is_some() {
			&|byte| byte == 0
		} else if in_query {
			&|byte| (self.ends_url)(byte) || byte == b'&'
		} else {
			&|byte| matches!(byte, b'\r' | b'\n' | 0)
		};
		let length = value.iter().position(|byte| ends_value(*byte)).unwrap_or(value.len());
		let value = &value[..length];
		let scheme = if word.eq_ignore_ascii_case(b"authorization") { Self::scheme(value) } else { 0 };
		if value[scheme..].trim_ascii().is_empty() {
			return None;
		}
		// a name can hold a token, and the name of a listed setting also an address with a password of its own,
		// before the host or in what follows the question mark
		let (begin, mut kept) = (self.position, 0);
		while kept < value_start + scheme {
			self.position = begin + kept;
			let secret = self
				.url_credentials(&rest[kept..])
				.or_else(|| self.token(&rest[kept..]))
				.or_else(|| listed.and_then(|_| self.query_secret(&rest[kept..])));
			kept += secret.unwrap_or_else(|| {
				self.redacted.bytes.push(rest[kept]);
				1
			});
		}
		self.position = begin;
		self.redacted.remove();
		Some(value_start + length)
	}

	/// the value of a secret in a query, as in `?access_token=…`, seen from its equals sign, in the name of a listed
	/// setting
	fn query_secret(&mut self, rest: &[u8]) -> Option<usize> {
		if rest.first() != Some(&b'=') {
			return None;
		}
		let before = &self.input[self.position.saturating_sub(Self::NAME_LIMIT)..self.position];
		let name_start = before.iter().rposition(|byte| !Self::is_word(*byte) && *byte != b'-')?;
		if !matches!(before[name_start], b'?' | b'&') || !Self::names_a_secret(&before[name_start + 1..]) {
			return None;
		}
		let end = rest.iter().position(|byte| matches!(byte, b'&' | b'\n' | 0)).unwrap_or(rest.len());
		if rest[1..end].trim_ascii().is_empty() {
			return None;
		}
		self.redacted.keep(b"=");
		self.redacted.remove();
		Some(end)
	}

	/// which part of one record of git's list of settings a position stands in: the name runs from the zero byte
	/// before the record to its first line feed, and a zero byte stands somewhere after the value
	/// other answers of git have zero bytes between their parts too, as the list of commits has, so what ends at a
	/// zero byte before any line feed is no name, which also keeps a setting without a value from hiding the next one
	fn listed(&self, rest: &[u8]) -> Option<Listed> {
		let before = &self.input[self.position.saturating_sub(Self::SETTING_LIMIT)..self.position];
		let record = &before[before.iter().rposition(|byte| *byte == 0)? + 1..];
		if record.contains(&b'\n') {
			return rest.contains(&0).then_some(Listed::Value);
		}
		let name_end = rest.iter().position(|byte| matches!(byte, 0 | b'\n'))?;
		(rest[name_end] == b'\n' && rest[name_end..].contains(&0)).then_some(Listed::Name(name_end))
	}

	/// whether the line from the last zero byte to a line feed so far ahead can be the name of a setting, whose first and
	/// last part git makes of letters, digits and dashes alone, which few lines of a message do
	fn names_a_setting(&self, end: usize) -> bool {
		let mut before = self.input[..self.position].rsplit(|byte| *byte == 0);
		let start = self.position - before.next().unwrap_or_default().len();
		let mut parts = self.input[start..self.position + end].split(|byte| *byte == b'.');
		let is_plain = |part: &[u8]| {
			let mut bytes = part.iter();
			bytes.all(|byte| byte.is_ascii_alphanumeric() || *byte == b'-')
		};
		parts.next().is_some_and(is_plain) && parts.next_back().is_some_and(is_plain)
	}

	/// how much of an authorization value is a known scheme word with its quote and space, such as `Bearer `
	fn scheme(value: &[u8]) -> usize {
		let quote = usize::from(value.first().is_some_and(|byte| matches!(byte, b'"' | b'\'')));
		let word_end = quote + value[quote..].iter().position(|byte| *byte == b' ').unwrap_or(0);
		let known = Self::SCHEMES.iter().any(|scheme| value[quote..word_end].eq_ignore_ascii_case(scheme));
		if known { word_end + 1 } else { 0 }
	}

	fn spaces(bytes: &[u8]) -> usize {
		bytes.iter().take_while(|byte| matches!(byte, b' ' | b'\t')).count()
	}

	/// whether the part of an address that names its host has a colon with more behind it than the digits of a port
	fn has_password(address: &[u8]) -> bool {
		let host = address.split(|byte| matches!(byte, b'/' | b'?' | b'#')).next().unwrap_or_default();
		host.iter().position(|byte| *byte == b':').is_some_and(|colon| !host[colon + 1..].iter().all(u8::is_ascii_digit))
	}

	fn is_opaque(user: &[u8]) -> bool {
		user.len() >= Self::OPAQUE_USER || Self::TOKEN_PREFIXES.iter().any(|prefix| user.starts_with(prefix))
	}

	fn names_a_secret(name: &[u8]) -> bool {
		let name = name.to_ascii_lowercase();
		Self::SECRET_WORDS.iter().any(|word| Self::find(&name, word).is_some())
	}

	fn is_word(byte: u8) -> bool {
		byte.is_ascii_alphanumeric() || byte == b'_'
	}

	fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
		haystack.windows(needle.len()).position(|window| window == needle)
	}
}

#[cfg(test)]
mod tests {
	use {super::Redacted, crate::sandbox::Random, std::time::Instant};

	impl Redacted {
		fn of(input: &str) -> (String, bool) {
			let redacted = Self::from_bytes(input.as_bytes());
			(String::from_utf8_lossy(&redacted.bytes).into_owned(), redacted.removed)
		}

		fn holds(&self, secret: &[u8]) -> bool {
			self.bytes.windows(secret.len()).any(|window| window == secret)
		}
	}

	#[test]
	fn from_bytes_test_password_in_a_remote_url() {
		let (text, removed) = Redacted::of("https://dominik:hunter2@github.com/owner/repo.git");
		assert_eq!(text, "https://dominik:[removed]@github.com/owner/repo.git");
		assert!(removed);
	}

	#[test]
	fn from_bytes_test_token_as_the_only_user_part() {
		let (text, removed) = Redacted::of("https://ghp_16C7e42F292c6912E7710c838347Ae178B4a@github.com/owner/repo.git");
		assert_eq!(text, "https://[removed]@github.com/owner/repo.git");
		assert!(removed);
	}

	#[test]
	fn from_bytes_test_opaque_token_without_a_known_prefix() {
		let token = "j3ktq5mfx7uw2n4yd6ra8szc9vb1ehgp0lioqwertyuiopasdfgh";
		let (text, removed) =
			Redacted::of(&format!("fatal: unable to access 'https://{token}@dev.azure.com/org/_git/repo/'"));
		assert!(!text.contains(token), "{text}");
		assert!(text.contains("dev.azure.com/org/_git/repo"), "{text}");
		assert!(removed);
	}

	#[test]
	fn from_bytes_test_a_plain_user_name_is_not_a_secret() {
		for harmless in [
			"https://dominikwilkowski@github.com/dominikwilkowski/gooey.git",
			"git@github.com:owner/repo.git",
			"ssh://git@github.com:22/owner/repo.git",
			"From https://github.com/owner/repo\n * [new branch] main -> origin/main",
		] {
			assert_eq!(Redacted::of(harmless), (String::from(harmless), false));
		}
	}

	#[test]
	fn from_bytes_test_password_that_looks_like_a_port() {
		for (input, expected) in [
			("https://user:12/34@host/r.git", "https://user:[removed]@host/r.git"),
			("https://user:12#34@host/r.git", "https://user:[removed]@host/r.git"),
			("https://user:1234?x@host/r.git", "https://user:[removed]@host/r.git"),
			("https://user:/abc@host/r", "https://user:[removed]@host/r"),
			// hiding a harmless path is the price for never showing such a password
			("https://example.com:8443/path@v2/file", "https://example.com:[removed]@v2/file"),
			("http://[::1]:8080/name@host", "http://[:[removed]@host"),
		] {
			assert_eq!(Redacted::of(input), (String::from(expected), true));
		}
		let harmless = "https://example.com:8443/path/file and mail to user@example.com";
		assert_eq!(Redacted::of(harmless), (String::from(harmless), false));
	}

	#[test]
	fn from_arguments_test_password_with_a_space() {
		let redacted = Redacted::from_arguments(b"clone\0https://user:pa ss word@host/r.git\0target folder");
		assert_eq!(redacted.bytes, b"clone\0https://user:[removed]@host/r.git\0target folder");
		assert!(redacted.removed);
		let untouched = Redacted::from_arguments(b"commit\0-m\0see https://host:8080/x and mail a@b\0--\0file");
		assert_eq!(String::from_utf8_lossy(&untouched.bytes), "commit\0-m\0see https://host:[removed]@b\0--\0file");
	}

	#[test]
	fn from_bytes_test_password_with_a_raw_slash_and_at_sign() {
		let (text, removed) = Redacted::of("git clone https://user:p@ss/w0rd@host.example/repo.git target");
		assert_eq!(text, "git clone https://user:[removed]@host.example/repo.git target");
		assert!(removed);
	}

	#[test]
	fn from_bytes_test_token_in_the_middle_of_output() {
		let (text, removed) =
			Redacted::of("remote: github_pat_11ABCDEFG0aBcDeFgHiJkL_mNoPqRsTuVwXyZ0123456789 is not valid\n");
		assert_eq!(text, "remote: [removed] is not valid\n");
		assert!(removed);
	}

	#[test]
	fn from_bytes_test_authorization_header_in_any_case() {
		for (header, expected) in [
			(
				"git -c http.extraHeader=\"Authorization: Basic c2VjcmV0\" fetch origin",
				"git -c http.extraHeader=\"Authorization: Basic [removed]",
			),
			("Authorization: Basic ZG9taW5pazpodW50ZXIy\r\nHost: x", "Authorization: Basic [removed]\r\nHost: x"),
			("AUTHORIZATION: bearer abc.def.ghi", "AUTHORIZATION: bearer [removed]"),
			("http.extraheader=authorization:c2VjcmV0", "http.extraheader=authorization:[removed]"),
		] {
			assert_eq!(Redacted::of(header), (String::from(expected), true));
		}
	}

	#[test]
	fn from_bytes_test_password_line_sent_to_a_command() {
		let (text, removed) = Redacted::of("protocol=https\nhost=github.com\nusername=dominik\npassword=s3cr3t value\n");
		assert_eq!(text, "protocol=https\nhost=github.com\nusername=dominik\npassword=[removed]\n");
		assert!(removed);
	}

	#[test]
	fn from_bytes_test_token_in_a_query_string() {
		let (text, removed) = Redacted::of("GET /api?private_token=abcdef123456&page=2 and ?Access_Token=zzz");
		assert_eq!(text, "GET /api?private_token=[removed]&page=2 and ?Access_Token=[removed]");
		assert!(removed);
	}

	#[test]
	fn from_bytes_test_private_key_in_a_diff() {
		let key = "+-----BEGIN OPENSSH PRIVATE KEY-----\n+b3BlbnNzaC1rZXktdjEAAAAA\n+QyNTUxOQAAACD\n+-----END OPENSSH PRIVATE KEY-----\n context";
		let (text, removed) = Redacted::of(key);
		assert_eq!(text, "+-----BEGIN OPENSSH PRIVATE KEY-----[removed]-----END OPENSSH PRIVATE KEY-----\n context");
		assert!(removed);
	}

	#[test]
	fn from_bytes_test_private_key_cut_off_before_its_end() {
		let (text, removed) = Redacted::of("-----BEGIN RSA PRIVATE KEY-----\nMIIEpAIBAAKCAQEA\nmore");
		assert_eq!(text, "-----BEGIN RSA PRIVATE KEY-----[removed]");
		assert!(removed);
	}

	#[test]
	fn from_bytes_test_public_material_is_kept() {
		let certificate = "-----BEGIN CERTIFICATE-----\nMIIB\n-----END CERTIFICATE-----\n";
		assert_eq!(Redacted::of(certificate), (String::from(certificate), false));
	}

	#[test]
	fn from_bytes_test_token_with_dots_goes_to_its_last_part() {
		let part = "eyJhbGciOiJSUzI1NiIsInR5cCI6IkpXVCJ9";
		for token in [
			format!("ghs_1234567_{part}.{part}.kFJ-dBj_ftJeZ4CVP"),
			format!("ghu_{part}.{part}.-_-"),
			format!("glpat-{part}.01.0z1234567"),
		] {
			for (before, after) in [
				("", ""),
				("the token is ", ". Next"),
				("the token is ", "."),
				("really ", "..."),
				("\"", "\","),
				("'", "'"),
				("", ", and more"),
				("GH_ENTERPRISE=", "\nPATH=/bin"),
				("GET https://api.example/", "/user"),
				("GET https://api.example/r?key=", "&page=2"),
				("https://", "@github.com/o/r.git"),
				("https://x-access-token:", "@github.com/o/r.git"),
			] {
				assert_eq!(Redacted::of(&format!("{before}{token}{after}")), (format!("{before}[removed]{after}"), true));
			}
			let words = [&b"push"[..], token.as_bytes(), b"main"].join(&0);
			assert_eq!(Redacted::from_arguments(&words).bytes, b"push\0[removed]\0main");
		}
	}

	#[test]
	fn from_bytes_test_name_with_dots_that_only_begins_like_a_token_is_kept() {
		for text in ["ghp_notes.with.a.long.name.txt", "ghs_.................."] {
			assert_eq!(Redacted::of(text), (String::from(text), false));
		}
	}

	#[test]
	fn from_bytes_test_every_secret_in_one_text_is_removed() {
		let (text, removed) =
			Redacted::of("a https://u:one@h/x b https://u:two@h/y c ghp_ABCDEFGHIJKLMNOPQRSTUVWXYZ012345 d password=three");
		for secret in ["one", "two", "ghp_ABCDEFGHIJKLMNOPQRSTUVWXYZ012345", "three"] {
			assert!(!text.contains(secret), "{secret} survived in {text}");
		}
		assert!(removed);
	}

	#[test]
	fn from_bytes_test_secret_as_the_very_last_bytes() {
		for (input, secret) in [
			("https://u:lastsecret@", "lastsecret"),
			("x ghs_ABCDEFGHIJKLMNOPQRSTUVWXYZ", "ghs_ABCDEFGHIJKLMNOPQRSTUVWXYZ"),
			("password=tail", "tail"),
			("Authorization: Bearer tail", "tail"),
		] {
			let (text, removed) = Redacted::of(input);
			assert!(!text.contains(secret) && removed, "{input} became {text}");
		}
	}

	#[test]
	fn from_bytes_test_bytes_without_secrets_come_back_unchanged() {
		let every_byte = (0..=255).collect::<Vec<u8>>();
		let invalid_text = b"caf\xE9 \xFF\xFE :// @ : ghp_short password=\nauthorization:\ntoken the word alone".to_vec();
		for input in [every_byte, invalid_text, Vec::new()] {
			assert_eq!(Redacted::from_bytes(&input), Redacted { bytes: input, removed: false });
		}
	}

	#[test]
	fn from_bytes_test_secret_between_invalid_text() {
		let redacted = Redacted::from_bytes(b"\xFF\xFEhttps://user:s\xE9cret@host\xFF/path\xC3");
		assert_eq!(redacted.bytes, b"\xFF\xFEhttps://user:[removed]@host\xFF/path\xC3");
		assert!(redacted.removed);
	}

	#[test]
	fn from_bytes_test_running_twice_changes_nothing_more() {
		let secrets = ["urlsecret", "aGVhZGVy", "linesecret", "ghp_ABCDEFGHIJKLMNOPQRSTUVWXYZ"];
		let input =
			"https://u:urlsecret@h Authorization: Basic aGVhZGVy\npassword=linesecret\nghp_ABCDEFGHIJKLMNOPQRSTUVWXYZ";
		let once = Redacted::from_bytes(input.as_bytes());
		for secret in secrets {
			assert!(!once.holds(secret.as_bytes()), "{secret} survived");
		}
		assert_eq!(Redacted::from_bytes(&once.bytes).bytes, once.bytes);
	}

	#[test]
	fn from_bytes_test_token_as_user_name_followed_by_a_colon() {
		let classic = "ghp_16C7e42F292c6912E7710c838347Ae178B4a";
		let opaque = "j3ktq5mfx7uw2n4yd6ra8szc9vb1ehgp0lioqwertyuiopasdfgh";
		for (input, expected) in [
			(format!("https://{classic}:x-oauth-basic@github.com/o/r.git"), "https://[removed]@github.com/o/r.git"),
			(format!("https://{opaque}:@dev.azure.com/o/r"), "https://[removed]@dev.azure.com/o/r"),
			(format!("https://{opaque}:p@ss/word@host/r"), "https://[removed]@host/r"),
		] {
			assert_eq!(Redacted::of(&input), (String::from(expected), true));
		}
	}

	#[test]
	fn from_bytes_test_password_with_spaces_on_its_own_line() {
		for (input, expected) in [
			("password=correct horse battery\nnext", "password=[removed]\nnext"),
			("username=dominik\npassword=correct horse\r\n", "username=dominik\npassword=[removed]\r\n"),
			("store\0password=a b c\0after", "store\0password=[removed]\0after"),
		] {
			assert_eq!(Redacted::of(input), (String::from(expected), true));
		}
	}

	#[test]
	fn from_bytes_test_planted_secret_in_random_noise_never_survives() {
		let halves = [&b"PLANTED"[..], b"SECRET"];
		let mut random = Random(0x9E37_79B9_7F4A_7C15);
		for round in 0..3000 {
			let before = random.next() as usize % 40;
			let after = random.next() as usize % 40;
			let mut input = random.bytes(b"ab:/@.? \n'=-_", before);
			input.extend_from_slice(b"https://user:");
			input.extend_from_slice(&halves.join(&b"'\"<>"[..]));
			input.extend_from_slice(b"@host.example/repo");
			input.extend(random.bytes(b"ab:/@.? \n'=-_", after));
			let redacted = Redacted::from_bytes(&input);
			for half in halves {
				assert!(!redacted.holds(half), "round {round}: {:?}", String::from_utf8_lossy(&input));
			}
		}
	}

	#[test]
	fn from_bytes_test_password_with_quotes_and_brackets() {
		for delimiter in ["'", "\"", "<", ">", "`", "(", "|", "\\"] {
			let (text, removed) = Redacted::of(&format!("fatal: 'https://user:before{delimiter}after@host/r.git' failed"));
			assert_eq!((text.as_str(), removed), ("fatal: 'https://user:[removed]@host/r.git' failed", true), "{delimiter}");
			let (text, removed) = Redacted::of(&format!("GET https://host/r?token=before{delimiter}after done"));
			assert_eq!((text.as_str(), removed), ("GET https://host/r?token=[removed] done", true), "{delimiter}");
		}
	}

	#[test]
	fn from_bytes_test_random_bytes_never_panic() {
		let mut random = Random(42);
		let alphabet = b":/@-=_ \n\r\0ghpaut horizn:PRIVATE KEY-----BEGIN END password=token=";
		for _ in 0..3000 {
			let length = random.next() as usize % 200;
			Redacted::from_bytes(&random.bytes(alphabet, length));
			Redacted::from_bytes(&random.bytes(&(0..=255).collect::<Vec<u8>>(), length));
		}
	}

	#[test]
	fn from_bytes_test_hostile_repetition_stays_fast() {
		let size = 2_000_000;
		for pattern in [
			"://",
			"://a:b@",
			"-----BEGIN ",
			"-----BEGIN PRIVATE KEY-----",
			"ghp_",
			"ghs_ABCDEFGHIJKLMNOPQRSTUVWXYZ. ",
			"\0ghs_ABCDEFGHIJKLMNOPQRSTUVWXYZ.",
			"authorization:",
			"password=",
			"token",
			"secret-",
			"api_key\"",
			":\\/\\/",
			"password",
			"a",
			"password and ",
			"password x\n",
			"a password b ",
			"<password>",
			"<password ",
			"<a>",
			">",
			"\0a://b",
			"://a?token=b:c@d ",
			"\0a\n://",
			"\0a\n://b:c d@e ",
			"://a:b ",
			"://a:b c\n",
			"@@ ",
			"@@ password a\n",
		] {
			let input = pattern.repeat(size / pattern.len());
			let started = Instant::now();
			Redacted::from_bytes(input.as_bytes());
			// quadratic work on two megabytes would take minutes, so this bound is far from a timing test
			assert!(started.elapsed().as_secs() < 20, "{pattern} took {:?}", started.elapsed());
		}
	}

	impl Redacted {
		/// the inputs whose secret is still there after everything secret was taken out
		fn survivors<'input>(inputs: &[(&'input str, &str)]) -> Vec<&'input str> {
			inputs
				.iter()
				.filter(|(input, secret)| {
					assert!(input.contains(secret), "{input} never held {secret}");
					Self::from_bytes(input.as_bytes()).holds(secret.as_bytes())
						|| Self::from_arguments(input.as_bytes()).holds(secret.as_bytes())
				})
				.map(|(input, _)| *input)
				.collect()
		}
	}

	#[test]
	fn from_bytes_test_authorization_without_a_scheme_and_with_text_after_it() {
		let survivors = Redacted::survivors(&[
			("curl -H 'Authorization: HUNTER2' https://host.example", "HUNTER2"),
			("+Authorization: HUNTER2 # my token", "HUNTER2"),
			("+  \"Authorization\": \"Bearer HUNTER2\",", "HUNTER2"),
		]);
		assert_eq!(survivors, [""; 0]);
	}

	#[test]
	fn from_bytes_test_secret_in_the_list_of_settings_that_git_prints() {
		// the scope, a zero byte, the name, a line feed, the value, a zero byte
		let listing = "local\0core.bare\nfalse\0local\0service.token\nHUNTER2\0local\0secrets.api.value\nline one\nHUNTER3\0local\0user.name\nSomebody\0";
		let redacted = Redacted::from_bytes(listing.as_bytes());
		assert!(
			!redacted.holds(b"HUNTER2") && !redacted.holds(b"HUNTER3"),
			"{:?}",
			String::from_utf8_lossy(&redacted.bytes)
		);
		// what is no secret stays, with the names of the secret settings
		for kept in ["core.bare\nfalse", "service.token\n", "secrets.api.value\n", "user.name\nSomebody"] {
			assert!(redacted.holds(kept.as_bytes()), "{kept:?} is gone");
		}
		assert!(redacted.removed);
		// the middle of a name can hold anything
		for name in [
			"token.https://api.example.com.value",
			"secret.a b.value",
			"my.password/x.y",
			"token.caf\u{e9}.value",
			"http.https://token.example.com/.proxy",
		] {
			let listing = format!("local\0{name}\nHUNTER4\0local\0core.bare\nfalse\0");
			let redacted = Redacted::from_bytes(listing.as_bytes());
			assert!(!redacted.holds(b"HUNTER4"), "{name}: {:?}", String::from_utf8_lossy(&redacted.bytes));
			assert!(redacted.holds(b"core.bare\nfalse"), "{name}");
		}
		// an address in the name of a setting can hold a password of its own
		let listing = "local\0credential.https://alice:HUNTER5@host.example.helper\nosxkeychain\0local\0core.bare\nfalse\0";
		let redacted = Redacted::from_bytes(listing.as_bytes());
		assert!(!redacted.holds(b"HUNTER5"), "{:?}", String::from_utf8_lossy(&redacted.bytes));
		for kept in ["credential.https://alice:", "@host.example.helper\n", "core.bare\nfalse"] {
			assert!(redacted.holds(kept.as_bytes()), "{kept:?} is gone");
		}
		// and so can what follows the question mark of such an address
		let listing = "local\0credential.https://host.example/?page=2&access_token=HUNTER6&kind=x.helper\nosxkeychain\0local\0core.bare\nfalse\0";
		let redacted = Redacted::from_bytes(listing.as_bytes());
		assert!(!redacted.holds(b"HUNTER6"), "{:?}", String::from_utf8_lossy(&redacted.bytes));
		for kept in ["?page=2&access_token=", "&kind=x.helper\n", "core.bare\nfalse"] {
			assert!(redacted.holds(kept.as_bytes()), "{kept:?} is gone");
		}
		// also where no secret word stands in front of the address, and where the setting has no value
		for listing in [
			"local\0http.https://host.example/?access_token=HUNTER7.proxy\nvalue\0local\0core.bare\nfalse\0",
			"local\0credential.https://host.example/?token=HUNTER8.helper\n\0local\0core.bare\nfalse\0",
		] {
			let redacted = Redacted::from_bytes(listing.as_bytes());
			assert!(!redacted.holds(b"HUNTER"), "{:?}", String::from_utf8_lossy(&redacted.bytes));
			assert!(redacted.holds(b"core.bare\nfalse"), "{listing:?}");
		}
		// a secret setting without a value hides nothing of the setting after it
		let valueless = "local\0service.token\0local\0core.bare\nfalse\0";
		assert_eq!(Redacted::from_bytes(valueless.as_bytes()).bytes, valueless.as_bytes());
		// a file name with a line feed in a list of paths is no setting
		let paths = "docs/token\nnotes\0other\0";
		assert_eq!(Redacted::from_bytes(paths.as_bytes()).bytes, paths.as_bytes());
	}

	#[test]
	fn from_bytes_test_passphrase_of_a_key() {
		let survivors =
			Redacted::survivors(&[("passphrase: HUNTER2", "HUNTER2"), ("+KEY_PASSPHRASE=HUNTER2\n", "HUNTER2")]);
		assert_eq!(survivors, [""; 0]);
	}

	#[test]
	fn from_bytes_test_other_header_that_carries_a_token() {
		let survivors = Redacted::survivors(&[
			("http.extraHeader=PRIVATE-TOKEN: HUNTER2", "HUNTER2"),
			("http.extraHeader=X-Auth-Token: HUNTER2", "HUNTER2"),
		]);
		assert_eq!(survivors, [""; 0]);
	}

	#[test]
	fn from_bytes_test_secret_attributes_of_the_git_credential_format() {
		let survivors = Redacted::survivors(&[
			("protocol=https\nhost=host.example\noauth_refresh_token=HUNTER2\n", "HUNTER2"),
			("protocol=https\nhost=host.example\nauthtype=Bearer\ncredential=HUNTER2\n", "HUNTER2"),
		]);
		assert_eq!(survivors, [""; 0]);
	}

	#[test]
	fn from_bytes_test_password_under_a_longer_name_in_a_diff() {
		let survivors = Redacted::survivors(&[
			("+DB_PASSWORD=HUNTER2\n", "HUNTER2"),
			("+GITHUB_TOKEN=HUNTER2\n", "HUNTER2"),
			("+//registry.npmjs.org/:_authToken=HUNTER2\n", "HUNTER2"),
		]);
		assert_eq!(survivors, [""; 0]);
	}

	#[test]
	fn from_bytes_test_password_that_is_assigned_in_another_syntax_in_a_diff() {
		let survivors = Redacted::survivors(&[
			("+  \"password\": \"HUNTER2\",\n", "HUNTER2"),
			("+password: HUNTER2\n", "HUNTER2"),
			("+password = HUNTER2\n", "HUNTER2"),
		]);
		assert_eq!(survivors, [""; 0]);
	}

	#[test]
	fn from_bytes_test_password_line_with_spaces_inside_a_diff() {
		let survivors = Redacted::survivors(&[
			("+password=correct horse BATTERY\n", "BATTERY"),
			(" password=correct horse BATTERY\n", "BATTERY"),
			("+password=\"correct horse BATTERY\"\n", "BATTERY"),
		]);
		assert_eq!(survivors, [""; 0]);
	}

	#[test]
	fn from_bytes_test_token_right_after_a_letter_or_digit() {
		let token = "ghp_16C7e42F292c6912E7710c838347Ae178B4a";
		let escaped = format!("+  \"env\": \"USER=dominik\\n{token}\"");
		let encoded = format!("GET /login?next=x%3Dtoken%3D{token}");
		let survivors = Redacted::survivors(&[(&escaped, token), (&encoded, token)]);
		assert_eq!(survivors, [""; 0]);
	}

	#[test]
	fn from_bytes_test_private_key_of_pgp_in_a_diff() {
		let survivors = Redacted::survivors(&[(
			"+-----BEGIN PGP PRIVATE KEY BLOCK-----\n+\n+lQOYBGHUNTER2\n+-----END PGP PRIVATE KEY BLOCK-----\n",
			"HUNTER2",
		)]);
		assert_eq!(survivors, [""; 0]);
	}

	#[test]
	fn from_bytes_test_raw_slash_before_the_password_of_a_url() {
		let survivors = Redacted::survivors(&[
			("https://company/dominik:HUNTER2@host.example/r.git", "HUNTER2"),
			("https://ab/HUNTER2cdefghijklmnopqrstuvwxyz0123456789+x==@host.example/r.git", "HUNTER2"),
		]);
		assert_eq!(survivors, [""; 0]);
	}

	#[test]
	fn from_bytes_test_url_with_escaped_slashes_in_a_diff() {
		let survivors =
			Redacted::survivors(&[("+  \"url\": \"https:\\/\\/dominik:HUNTER2@host.example\\/r.git\"", "HUNTER2")]);
		assert_eq!(survivors, [""; 0]);
	}

	#[test]
	fn from_bytes_test_password_with_a_space_in_the_list_of_settings() {
		let survivors = Redacted::survivors(&[
			("local\0remote.origin.url\nhttps://dominik:correct HUNTER2@host.example/r.git\0", "HUNTER2"),
			// the name of a setting can hold an address too
			("local\0http.https://dominik:correct HUNTER2@host.example/.proxy\nx\0", "HUNTER2"),
		]);
		assert_eq!(survivors, [""; 0]);
	}

	#[test]
	fn from_bytes_test_known_token_in_the_name_of_a_listed_credential_setting() {
		let token = "ghp_012345678901234567890123456789012345";
		// the first name holds no secret word, which shows that only the second one shields the token
		for (name, value) in [("http", "helper"), ("credential", "[removed]")] {
			let listing =
				format!("local\0{name}.https://host.example/?key={token}.helper\nhelper\0local\0core.bare\nfalse\0");
			let expected =
				format!("local\0{name}.https://host.example/?key=[removed].helper\n{value}\0local\0core.bare\nfalse\0");
			assert_eq!(Redacted::of(&listing), (expected, true), "{name}");
		}
	}

	#[test]
	fn from_bytes_test_known_token_in_a_name_that_holds_a_secret_word() {
		let token = "ghp_012345678901234567890123456789012345";
		for (input, expected) in [
			(format!("+token-{token}=value\n"), "+token-[removed]=[removed]\n"),
			(format!("+secret_{token}: value\n"), "+secret_[removed]: [removed]\n"),
			(format!("+<token-{token}>value\n"), "+<token-[removed]>value\n"),
			(format!("+token-{token} value\n"), "+token-[removed] value\n"),
		] {
			assert_eq!(Redacted::of(&input), (String::from(expected), true));
		}
	}

	#[test]
	fn from_bytes_test_word_after_the_name_of_a_secret_that_is_no_value() {
		for harmless in [
			// a sentence, in a message of git and in a file
			"Password for 'https://host.example': \n",
			"+the token is read from the keychain\n",
			// the next part of an answer that git splits at zero bytes, as in the list of commits
			"fix token handling\x001700000000\nrename the password field\x001700000000\n",
			// a message of several lines that git shows last, where no zero byte ends a record of settings
			"1700000000\0title\n\nsee https://host.example:8443/x and mail to me@host.example\n",
			// no white space at all
			"+\t\"hint\": \"your password\",\n",
			// a secret word without a sign after it, in code and in prose
			"+\ttoken->next = other\n",
			"+\tif (token>limit) {\n",
			"echo token > file\n",
			"+\tif (a < token && b > c) {\n",
			"+\t<input type=\"password\" name=\"pw\">text\n",
			"+\tlet map: HashMap<String, Token> = new();\n",
			// the last word of a line, in what git says and in a file
			"[main 1234567] Fix the password prompt\n",
			"fatal: token expired\n",
			"Reset the token cache\n",
			"+\tlet token parse\n",
			"+login to reset mypassword quickly\n",
			"+machine passwords are kept elsewhere\n",
			"+login to refresh the token cache\n",
			// a sign right after the word
			"+login with your password, then go on\n",
			"@@ -5,5 +5,5 @@ fn password prompt\n",
			"@@ -5,5 +5,5 @@\n+the password prompt\n",
		] {
			assert_eq!(Redacted::of(harmless), (String::from(harmless), false));
		}
		let arguments = b"commit\0--message\0Add a password prompt";
		assert_eq!(Redacted::from_arguments(arguments), Redacted { bytes: arguments.to_vec(), removed: false });
	}

	#[test]
	fn from_bytes_test_text_of_a_file_without_a_sign_after_the_word_is_kept() {
		for harmless in [
			"+fn f(x: Option<Token>) -> x\n",
			"+\t<password>hunter</password>\n",
			"+\t<db.password type=\"plain\">hunter</db.password>\n",
			"+machine host.example login dominik password hunter\n",
			"++machine host.example login dominik password hunter\n",
			"+  password hunter # note\n",
			"@@ -5,5 +5,5 @@ machine host.example password hunter\n",
		] {
			assert_eq!(Redacted::of(harmless), (String::from(harmless), false));
		}
	}

	#[test]
	fn from_bytes_test_password_with_a_space_in_an_address_that_git_prints_on_a_line() {
		// what `remote get-url` answers, where no zero byte says how far the address goes
		for (input, expected) in [
			("https://d:correct HUNTER2@h.example/r\n", "https://d:[removed]@h.example/r\n"),
			(
				"https://d:correct HUNTER2@h.example/r\nhttps://h.example/r\n",
				"https://d:[removed]@h.example/r\nhttps://h.example/r\n",
			),
			("origin\thttps://d:correct HUNTER2@h.example/r (push)\n", "origin\thttps://d:[removed]@h.example/r (push)\n"),
			// an address that has its at sign ends where it always did
			(
				"https://d:HUNTER2@h.example/r and mail to me@h.example\n",
				"https://d:[removed]@h.example/r and mail to me@h.example\n",
			),
		] {
			assert_eq!(Redacted::of(input), (String::from(expected), true));
		}
		// a port, nothing at all behind the colon, or a colon further on than the host is no start of a password
		for harmless in [
			"see https://h.example:8443 and mail to me@h.example\n",
			"see https://h.example: it mails me@h.example\n",
			"fatal: unable to access 'https://h.example/r.git/': asked by me@h.example\n",
			"https://h.example:8443/x\nme@h.example\n",
			"https://h.example/image:latest pulled by me@h.example\n",
		] {
			assert_eq!(Redacted::of(harmless), (String::from(harmless), false));
		}
	}

	#[test]
	fn from_bytes_test_token_in_the_fragment_of_an_address() {
		let survivors = Redacted::survivors(&[
			("https://host.example/r.git#access_token=HUNTER2", "HUNTER2"),
			("https://host.example/r.git?access%5Ftoken=HUNTER2", "HUNTER2"),
		]);
		assert_eq!(survivors, [""; 0]);
	}

	#[test]
	fn from_bytes_test_secret_in_a_query_with_an_at_sign_further_on_in_the_same_record() {
		let survivors = Redacted::survivors(&[
			// one record of the list of commits
			("1f\0e2\0A\0a@h.example\0see https://h.example/r?token=HUNTER2 cc: me@h.example\x001700000000\n", "HUNTER2"),
			(
				"1f\0e2\0A\0a@h.example\0see https://h.example/ghp_012345678901234567890123456789012345/x cc: me@h.example\x001700000000\n",
				"ghp_012345678901234567890123456789012345",
			),
			// one record of the list of settings
			("local\0alias.x\n!curl https://h.example/r?token=HUNTER2 -u a:b@c\0", "HUNTER2"),
		]);
		assert_eq!(survivors, [""; 0]);
	}

	#[test]
	fn from_bytes_test_subject_with_a_port_and_a_mail_address_in_the_list_of_commits() {
		// the same words are kept where no zero byte stands around them
		let listed = "1f\0e2\0A\0a@h.example\0see https://h.example:8443/x and mail to me@h.example\x001700000000\n";
		assert_eq!(Redacted::of(listed), (String::from(listed), false));
	}

	#[test]
	fn from_bytes_test_token_with_dots_in_the_first_line_of_a_text_between_zero_bytes_goes_whole() {
		let part = "eyJhbGciOiJSUzI1NiIsInR5cCI6IkpXVCJ9";
		let token = format!("ghs_1234567_{part}.{part}.kFJ-dBj_ftJeZ4CVP");
		// a message on the command line, and one in a list of commits, where the line feed ends no name
		let words = format!("commit\0--message\0Drop {token} from the script\n\nIt expired\0--");
		assert_eq!(
			String::from_utf8_lossy(&Redacted::from_arguments(words.as_bytes()).bytes),
			"commit\0--message\0Drop [removed] from the script\n\nIt expired\0--"
		);
		let list = format!("1234\0Drop {token}\n\nIt expired\0");
		assert_eq!(Redacted::of(&list), (String::from("1234\0Drop [removed]\n\nIt expired\0"), true));
	}
}
